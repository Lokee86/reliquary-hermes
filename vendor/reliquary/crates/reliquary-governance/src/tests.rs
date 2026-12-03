use super::*;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::Instant;

const PROFILE: ProfileId = ProfileId::from_bytes([1; 16]);
const OWNER: MemberId = MemberId::from_bytes([2; 16]);
const DELEGATE: MemberId = MemberId::from_bytes([3; 16]);
const MEMBER: MemberId = MemberId::from_bytes([4; 16]);
const PROJECT: ScopeId = ScopeId::from_bytes([5; 16]);
const OTHER_PROJECT: ScopeId = ScopeId::from_bytes([6; 16]);
const PROJECT_REL: RelOwnerId = RelOwnerId::from_bytes([7; 16]);
const OTHER_REL: RelOwnerId = RelOwnerId::from_bytes([8; 16]);
const MEMBER_PHY: PhyOwnerId = PhyOwnerId::from_bytes([9; 16]);
const OWNER_PHY: PhyOwnerId = PhyOwnerId::from_bytes([10; 16]);
const ADMIN: RoleId = RoleId::from_bytes([11; 16]);
const VIEWER: RoleId = RoleId::from_bytes([12; 16]);
const EDITOR: RoleId = RoleId::from_bytes([13; 16]);
const ISSUER: &str = "https://login.test";
const OTHER_ISSUER: &str = "https://standalone.test";

#[test]
fn service_processing_requires_a_current_rel_scope_and_exact_registered_phy() {
    let fixture = Fixture::new();
    fixture.seed(&[], RoleLimit::Permissions(BTreeSet::new()));
    let recovery = fixture.catalog.trusted_recovery_actor().unwrap();
    assert!(
        fixture
            .catalog
            .with_registered_processing(&recovery, PROJECT_REL, Some(MEMBER_PHY), || true)
            .unwrap()
    );
    assert!(
        fixture
            .catalog
            .with_registered_processing(
                &recovery,
                PROJECT_REL,
                Some(PhyOwnerId::from_bytes([45; 16])),
                || unreachable!(),
            )
            .is_err()
    );
    assert!(
        fixture
            .catalog
            .with_registered_processing(
                &fixture.owner,
                PROJECT_REL,
                Some(MEMBER_PHY),
                || unreachable!(),
            )
            .is_err()
    );
    fixture.save(vec![PolicyChange::SetTeamsEnabled(false)]);
    assert!(fixture.catalog.with_registered_processing(
        &recovery, PROJECT_REL, Some(MEMBER_PHY), || unreachable!(),
    ).is_err());
    assert!(
        fixture
            .catalog
            .with_registered_processing(&recovery, PROJECT_REL, None, || true,)
            .unwrap()
    );
    fixture.save(vec![PolicyChange::WithdrawRel { owner: PROJECT_REL }]);
    assert!(
        fixture
            .catalog
            .with_registered_processing(&recovery, PROJECT_REL, None, || unreachable!(),)
            .is_err()
    );
}

#[test]
fn copied_catalog_gates_admission_until_a_new_incarnation_is_reviewed() {
    let fixture = Fixture::new();
    let backup_path = fixture.directory.join("backup.sqlite");
    let revision = fixture.catalog.backup_to(&backup_path).unwrap();
    assert!(fixture.catalog.backup_to(&backup_path).is_err());
    let restored = PolicyCatalog::open(&backup_path, PROFILE).unwrap();
    let recovery = restored.trusted_recovery_actor().unwrap();
    let gate = PolicyMutation {
        request_id: RequestId::new(),
        expected_revision: revision,
        changes: vec![PolicyChange::SetRecoveryReview(true)],
    };
    assert!(matches!(
        restored.apply(&fixture.owner, &gate),
        Err(PolicyError::Denied)
    ));
    let pending = restored.apply(&recovery, &gate).unwrap().revision;
    assert!(matches!(
        restored.resolve_identity(&claims("owner"), None),
        Err(PolicyError::Denied)
    ));
    assert!(matches!(
        restored.resolve_teams_identity(&claims("owner"), None),
        Err(PolicyError::Denied)
    ));
    let recovery = restored.trusted_recovery_actor().unwrap();
    assert!(
        restored
            .snapshot(&recovery)
            .unwrap()
            .recovery_review_required
    );
    let approve = PolicyMutation {
        request_id: RequestId::new(),
        expected_revision: pending,
        changes: vec![PolicyChange::SetRecoveryReview(false)],
    };
    restored.apply(&recovery, &approve).unwrap();
    assert!(restored.session_revision(&fixture.owner).is_err());
    assert!(restored.resolve_identity(&claims("owner"), None).is_ok());
    assert!(fixture.catalog.session_revision(&fixture.owner).is_ok());
}

struct Fixture {
    directory: PathBuf,
    catalog: PolicyCatalog,
    owner: PolicyActor,
}

impl Fixture {
    fn new() -> Self {
        let directory = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.test-tmp")
            .join(format!("governance-{}", RequestId::new()));
        fs::create_dir_all(&directory).unwrap();
        let catalog = PolicyCatalog::create(
            directory.join("policy.sqlite"),
            ProfileConfig {
                id: PROFILE,
                owner: OWNER,
                owner_identity: claims("owner"),
                trusted_issuers: [ISSUER.to_owned(), OTHER_ISSUER.to_owned()].into(),
                teams_enabled: true,
            },
        )
        .unwrap();
        let owner = catalog.resolve_identity(&claims("owner"), None).unwrap();
        Self {
            directory,
            catalog,
            owner,
        }
    }

    fn reopen(&self) -> PolicyCatalog {
        PolicyCatalog::open(self.directory.join("policy.sqlite"), PROFILE).unwrap()
    }

    fn seed(&self, admin_permissions: &[Permission], limit: RoleLimit) {
        self.save(vec![
            PolicyChange::AddMember {
                member: DELEGATE,
                source: MembershipSource::Standalone,
                identity: claims("project-admin"),
            },
            PolicyChange::AddMember {
                member: MEMBER,
                source: MembershipSource::Teams,
                identity: claims("member"),
            },
            PolicyChange::LinkIdentity {
                member: MEMBER,
                identity: VerifiedIdentity::from_verified_claims(OTHER_ISSUER, "alternate-member"),
            },
            PolicyChange::RegisterPhy {
                member: MEMBER,
                owner: MEMBER_PHY,
            },
            PolicyChange::RegisterPhy {
                member: OWNER,
                owner: OWNER_PHY,
            },
            PolicyChange::RegisterRel { owner: PROJECT_REL },
            PolicyChange::RegisterRel { owner: OTHER_REL },
            scope(PROJECT, PROJECT_REL),
            scope(OTHER_PROJECT, OTHER_REL),
            PolicyChange::CreateRole {
                role: ADMIN,
                definition: role(100, &[PROJECT], admin_permissions),
            },
            PolicyChange::CreateRole {
                role: VIEWER,
                definition: role(10, &[PROJECT, OTHER_PROJECT], &[Permission::Access]),
            },
            PolicyChange::AssignRole(Assignment {
                member: DELEGATE,
                role: ADMIN,
                scope: PROJECT,
            }),
            PolicyChange::SetDelegation {
                member: DELEGATE,
                scope: PROJECT,
                limit: Some(DelegationLimit {
                    exclusive_tier: 90,
                    roles: limit,
                }),
            },
        ]);
    }

    fn save(&self, changes: Vec<PolicyChange>) -> AuditReceipt {
        self.catalog
            .apply(&self.owner_actor(), &self.mutation(changes))
            .unwrap()
    }

    fn owner_actor(&self) -> PolicyActor {
        self.catalog
            .resolve_identity(&claims("owner"), None)
            .unwrap()
    }

    fn mutation(&self, changes: Vec<PolicyChange>) -> PolicyMutation {
        PolicyMutation {
            request_id: RequestId::new(),
            expected_revision: self.catalog.revision().unwrap(),
            changes,
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.directory);
    }
}

fn claims(subject: &str) -> VerifiedIdentity {
    VerifiedIdentity::from_verified_claims(ISSUER, subject)
}

fn role(tier: u16, scopes: &[ScopeId], permissions: &[Permission]) -> RoleDefinition {
    RoleDefinition {
        name: "Fixture role".to_owned(),
        tier,
        permissions: permissions.iter().cloned().collect(),
        scopes: scopes.iter().copied().collect(),
    }
}

fn scope(scope: ScopeId, owner: RelOwnerId) -> PolicyChange {
    PolicyChange::SetScope {
        scope,
        definition: ScopeDefinition {
            name: format!("Project {scope}"),
            kind: ScopeKind::Project,
            rels: [owner].into(),
        },
    }
}

fn assignment(role: RoleId) -> Assignment {
    Assignment {
        member: MEMBER,
        role,
        scope: PROJECT,
    }
}

fn rel_request(scope: ScopeId, owner: RelOwnerId, permission: Permission) -> AccessRequest {
    AccessRequest::Rel {
        scope,
        owner,
        permission,
    }
}

fn project_browse() -> AccessRequest {
    rel_request(PROJECT, PROJECT_REL, Permission::Browse)
}

#[test]
fn verified_identity_and_explicit_owner_bindings_survive_reopen() {
    let fixture = Fixture::new();
    fixture.seed(
        &[Permission::AssignRoles],
        RoleLimit::Roles([VIEWER].into()),
    );
    fixture.save(vec![PolicyChange::AssignRole(assignment(VIEWER))]);

    let policy = fixture.reopen();
    let hosted = policy
        .resolve_teams_registered_identity(&claims("member"))
        .unwrap();
    let standalone = policy
        .resolve_registered_identity(&VerifiedIdentity::from_verified_claims(
            OTHER_ISSUER,
            "alternate-member",
        ))
        .unwrap();
    assert_eq!(hosted, standalone);
    assert_eq!(hosted.member(), MEMBER);
    assert_eq!(hosted.phy(), Some(MEMBER_PHY));
    assert!(matches!(
        policy.resolve_identity(
            &VerifiedIdentity::from_verified_claims("https://foreign.test", "member"),
            None
        ),
        Err(PolicyError::Denied)
    ));
    assert!(matches!(
        policy.resolve_identity(
            &VerifiedIdentity::from_verified_claims(OTHER_ISSUER, "member"),
            None
        ),
        Err(PolicyError::Denied)
    ));
    assert!(matches!(
        policy.resolve_identity(&claims("member"), Some(OWNER_PHY)),
        Err(PolicyError::Denied)
    ));
    assert!(matches!(
        PolicyCatalog::open(fixture.directory.join("policy.sqlite"), ProfileId::new()),
        Err(PolicyError::WrongProfile)
    ));
    assert!(matches!(
        policy.session_revision(&fixture.owner),
        Err(PolicyError::Denied)
    ));
    assert!(policy.authorize(&hosted, &[project_browse()]).is_ok());
    for denied in [
        rel_request(OTHER_PROJECT, OTHER_REL, Permission::Browse),
        rel_request(PROJECT, OTHER_REL, Permission::Browse),
        rel_request(OTHER_PROJECT, PROJECT_REL, Permission::Browse),
        rel_request(PROJECT, PROJECT_REL, Permission::CreateMemory),
        rel_request(PROJECT, PROJECT_REL, Permission::StageCapture),
        AccessRequest::Phy {
            owner: OWNER_PHY,
            permission: Permission::ReadPhy,
        },
        AccessRequest::Scope {
            scope: PROJECT,
            permission: Permission::Browse,
        },
    ] {
        assert!(matches!(
            policy.authorize(&hosted, &[project_browse(), denied]),
            Err(PolicyError::Denied)
        ));
    }
    assert!(
        policy
            .authorize(
                &hosted,
                &[
                    AccessRequest::Phy {
                        owner: MEMBER_PHY,
                        permission: Permission::ReadPhy
                    },
                    rel_request(PROJECT, PROJECT_REL, Permission::CaptureTurn),
                ]
            )
            .is_ok()
    );
    let teams_only = policy
        .resolve_teams_identity(&claims("member"), None)
        .unwrap();
    let session_access = AccessRequest::Scope {
        scope: PROJECT,
        permission: Permission::UseSession,
    };
    assert!(
        policy
            .authorize(&teams_only, std::slice::from_ref(&session_access))
            .is_ok()
    );
    assert!(matches!(
        policy.authorize(&teams_only, &[project_browse()]),
        Err(PolicyError::Denied)
    ));

    fixture.save(vec![PolicyChange::SetFineGrainedReads(true)]);
    assert!(matches!(
        policy.authorize(&hosted, &[project_browse()]),
        Err(PolicyError::Denied)
    ));
    assert!(policy.authorize(&hosted, &[session_access]).is_ok());
    fixture.save(vec![PolicyChange::EditRole {
        role: VIEWER,
        definition: role(
            10,
            &[PROJECT, OTHER_PROJECT],
            &[Permission::Access, Permission::Browse],
        ),
    }]);
    assert!(policy.authorize(&hosted, &[project_browse()]).is_ok());
    assert!(matches!(
        policy.authorize(
            &hosted,
            &[rel_request(PROJECT, PROJECT_REL, Permission::ReadArchive)]
        ),
        Err(PolicyError::Denied)
    ));
}

#[test]
fn profile_owner_needs_explicit_scoped_operation_grants() {
    let fixture = Fixture::new();
    fixture.seed(
        &[Permission::AssignRoles],
        RoleLimit::Roles([VIEWER].into()),
    );
    let policy = fixture.reopen();
    let owner = policy
        .resolve_registered_identity(&claims("owner"))
        .unwrap();
    let export = rel_request(PROJECT, PROJECT_REL, Permission::ExportOwner);
    assert!(matches!(
        policy.authorize(&owner, &[project_browse()]),
        Err(PolicyError::Denied)
    ));
    fixture.save(vec![PolicyChange::AssignRole(Assignment {
        member: OWNER,
        role: VIEWER,
        scope: PROJECT,
    })]);
    assert!(policy.authorize(&owner, &[project_browse()]).is_ok());
    assert!(matches!(
        policy.authorize(&owner, std::slice::from_ref(&export)),
        Err(PolicyError::Denied)
    ));
    let exporter = RoleId::new();
    fixture.save(vec![
        PolicyChange::CreateRole {
            role: exporter,
            definition: role(10, &[PROJECT], &[Permission::ExportOwner]),
        },
        PolicyChange::AssignRole(Assignment {
            member: OWNER,
            role: exporter,
            scope: PROJECT,
        }),
    ]);
    assert!(policy.authorize(&owner, &[export]).is_ok());
}

#[test]
fn independent_administration_and_resulting_delegation_survive_retry() {
    let fixture = Fixture::new();
    let permissions = [Permission::Access, Permission::CreateMemory];
    fixture.seed(
        &[Permission::CreateRoles, Permission::AssignRoles],
        RoleLimit::Permissions(permissions.clone().into()),
    );
    let catalog = fixture.reopen();
    let delegate = catalog
        .resolve_identity(&claims("project-admin"), None)
        .unwrap();
    let member = catalog
        .resolve_registered_identity(&claims("member"))
        .unwrap();
    let allowed = vec![
        PolicyChange::CreateRole {
            role: EDITOR,
            definition: role(10, &[PROJECT], &permissions),
        },
        PolicyChange::AssignRole(assignment(EDITOR)),
    ];
    let mutation = fixture.mutation(allowed);
    let receipt = catalog.apply(&delegate, &mutation).unwrap();
    assert_eq!(receipt.revision.0, mutation.expected_revision.0 + 1);
    assert_eq!(receipt.changes[1].scopes, [PROJECT].into());
    assert_eq!(
        fixture.reopen().apply(&delegate, &mutation).unwrap(),
        receipt
    );
    assert_eq!(catalog.revision().unwrap(), receipt.revision);
    let changed = PolicyMutation {
        changes: vec![PolicyChange::RevokeAssignment(assignment(EDITOR))],
        ..mutation.clone()
    };
    assert!(matches!(
        catalog.apply(&delegate, &changed),
        Err(PolicyError::RequestConflict)
    ));
    let memory = rel_request(PROJECT, PROJECT_REL, Permission::CreateMemory);
    assert!(catalog.authorize(&member, &[memory]).is_ok());

    let rejected = [
        PolicyChange::EditRole {
            role: EDITOR,
            definition: role(9, &[PROJECT], &permissions),
        },
        PolicyChange::AssignRole(Assignment {
            member: DELEGATE,
            ..assignment(EDITOR)
        }),
        PolicyChange::RevokeAssignment(Assignment {
            member: DELEGATE,
            ..assignment(ADMIN)
        }),
        PolicyChange::CreateRole {
            role: RoleId::new(),
            definition: role(90, &[PROJECT], &permissions),
        },
        PolicyChange::CreateRole {
            role: RoleId::new(),
            definition: role(1, &[OTHER_PROJECT], &permissions),
        },
        PolicyChange::CreateRole {
            role: RoleId::new(),
            definition: role(5, &[PROJECT], &[Permission::AssignRoles]),
        },
    ];
    for change in rejected {
        let mutation = fixture.mutation(vec![PolicyChange::AssignRole(assignment(VIEWER)), change]);
        assert!(matches!(
            catalog.apply(&delegate, &mutation),
            Err(PolicyError::Denied)
        ));
        assert_eq!(catalog.revision().unwrap(), receipt.revision);
    }
    let policy = catalog.scope_policy(&delegate, PROJECT).unwrap();
    assert_eq!(
        policy.assignments,
        [
            assignment(EDITOR),
            Assignment {
                member: DELEGATE,
                ..assignment(ADMIN)
            }
        ]
        .into()
    );
    assert!(matches!(
        catalog.scope_policy(&delegate, OTHER_PROJECT),
        Err(PolicyError::Denied)
    ));
    fixture.save(vec![PolicyChange::RevokeAssignment(Assignment {
        member: DELEGATE,
        ..assignment(ADMIN)
    })]);
    assert!(matches!(
        catalog.apply(&delegate, &mutation),
        Err(PolicyError::Denied)
    ));
    assert_eq!(
        catalog
            .audit_since(&fixture.owner_actor(), PolicyRevision(0), 10)
            .unwrap()
            .len(),
        3
    );
}

#[test]
fn a_role_allowlist_cannot_expand_grants_or_edit_held_roles() {
    let fixture = Fixture::new();
    fixture.seed(
        &[Permission::EditRoles, Permission::AssignRoles],
        RoleLimit::Roles([VIEWER, ADMIN].into()),
    );
    let delegate = fixture
        .catalog
        .resolve_identity(&claims("project-admin"), None)
        .unwrap();
    fixture.save(vec![
        PolicyChange::EditRole {
            role: VIEWER,
            definition: role(10, &[PROJECT], &[Permission::Access]),
        },
        PolicyChange::SetDelegation {
            member: DELEGATE,
            scope: PROJECT,
            limit: Some(DelegationLimit {
                exclusive_tier: 200,
                roles: RoleLimit::Roles([ADMIN, VIEWER].into()),
            }),
        },
    ]);
    for change in [
        PolicyChange::CreateRole {
            role: EDITOR,
            definition: role(1, &[PROJECT], &[]),
        },
        PolicyChange::EditRole {
            role: ADMIN,
            definition: role(2, &[PROJECT], &[]),
        },
        PolicyChange::EditRole {
            role: VIEWER,
            definition: role(1, &[PROJECT], &[Permission::CreateMemory]),
        },
        PolicyChange::EditRole {
            role: VIEWER,
            definition: role(100, &[PROJECT], &[Permission::Access]),
        },
    ] {
        let mutation = fixture.mutation(vec![change]);
        assert!(matches!(
            fixture.catalog.apply(&delegate, &mutation),
            Err(PolicyError::Denied)
        ));
    }
    fixture
        .catalog
        .apply(
            &delegate,
            &fixture.mutation(vec![PolicyChange::AssignRole(assignment(VIEWER))]),
        )
        .unwrap();
    fixture
        .catalog
        .apply(
            &delegate,
            &fixture.mutation(vec![PolicyChange::RetireRole { role: VIEWER }]),
        )
        .unwrap();
    let snapshot = fixture.catalog.snapshot(&fixture.owner_actor()).unwrap();
    assert!(!snapshot.roles.contains_key(&VIEWER));
    assert!(!snapshot.assignments.contains(&assignment(VIEWER)));
}

#[test]
fn teams_and_full_member_revocation_are_enforced_across_login_routes() {
    let fixture = Fixture::new();
    fixture.seed(
        &[Permission::AssignRoles],
        RoleLimit::Roles([VIEWER].into()),
    );
    fixture.save(vec![PolicyChange::AssignRole(assignment(VIEWER))]);
    let catalog = fixture.reopen();
    let member = catalog
        .resolve_registered_identity(&claims("member"))
        .unwrap();
    let standalone = catalog
        .resolve_identity(&claims("project-admin"), None)
        .unwrap();
    let hosted = catalog
        .resolve_teams_identity(&claims("project-admin"), None)
        .unwrap();

    fixture.save(vec![PolicyChange::SetTeamsEnabled(false)]);
    assert!(matches!(
        catalog.authorize(&member, &[project_browse()]),
        Err(PolicyError::Denied)
    ));
    assert!(matches!(
        catalog.resolve_registered_identity(&claims("member")),
        Err(PolicyError::Denied)
    ));
    assert!(matches!(
        catalog.resolve_teams_identity(&claims("project-admin"), None),
        Err(PolicyError::Denied)
    ));
    assert!(matches!(
        catalog.session_revision(&hosted),
        Err(PolicyError::Denied)
    ));
    assert!(catalog.session_revision(&standalone).is_ok());

    let recovery = catalog.trusted_recovery_actor().unwrap();
    let reenable = fixture.mutation(vec![PolicyChange::SetTeamsEnabled(true)]);
    catalog.apply(&recovery, &reenable).unwrap();
    let new_member = catalog
        .resolve_registered_identity(&claims("member"))
        .unwrap();
    assert!(matches!(
        catalog.session_revision(&member),
        Err(PolicyError::Denied)
    ));
    assert!(catalog.authorize(&new_member, &[project_browse()]).is_ok());
    fixture.save(vec![PolicyChange::RevokeMember { member: MEMBER }]);
    assert!(matches!(
        catalog.resolve_teams_registered_identity(&claims("member")),
        Err(PolicyError::Denied)
    ));
    assert!(matches!(
        catalog.resolve_identity(&claims("member"), None),
        Err(PolicyError::Denied)
    ));
    assert!(matches!(
        catalog.session_revision(&new_member),
        Err(PolicyError::Denied)
    ));
}

#[test]
fn stale_and_invalid_saves_leave_policy_and_audit_unchanged() {
    let fixture = Fixture::new();
    let stale = fixture.mutation(vec![PolicyChange::SetTeamsEnabled(false)]);
    let catalog = fixture.reopen();
    let committed = fixture.save(vec![PolicyChange::SetFineGrainedReads(true)]);
    assert!(matches!(
        catalog.apply(&fixture.owner, &stale),
        Err(PolicyError::StaleRevision { .. })
    ));
    let invalid = fixture.mutation(vec![
        PolicyChange::SetTeamsEnabled(false),
        scope(PROJECT, PROJECT_REL),
    ]);
    assert!(matches!(
        catalog.apply(&fixture.owner, &invalid),
        Err(PolicyError::Invalid(_))
    ));
    let snapshot = catalog.snapshot(&fixture.owner).unwrap();
    assert!(snapshot.teams_enabled);
    assert!(snapshot.scopes.is_empty());
    assert_eq!(snapshot.revision, committed.revision);
    assert_eq!(
        catalog
            .audit_since(&fixture.owner, PolicyRevision(0), 10)
            .unwrap(),
        [committed]
    );
}

const CHILD_FIXTURE_DIRECTORY: &str = "RELIQUARY_TEST_POLICY_CHILD_DIRECTORY";

#[test]
fn exact_host_ops_delegate_without_expanding_access() {
    let cancel = Permission::Host(HostAction::new("mercury.cancel_turn").unwrap());
    let delete = Permission::Host(HostAction::new("mercury.delete_session").unwrap());
    let encoded = serde_json::to_string(&cancel).unwrap();
    assert_eq!(encoded, r#"{"host":"mercury.cancel_turn"}"#);
    assert_eq!(
        serde_json::from_str::<Permission>(&encoded).unwrap(),
        cancel
    );
    for bad in [
        "mercury",
        ".cancel",
        "mercury..cancel",
        "Mercury.cancel",
        "mercury.cancel/*",
    ] {
        assert!(HostAction::new(bad).is_err());
        let value = serde_json::json!({"host": bad});
        assert!(serde_json::from_value::<Permission>(value).is_err());
    }

    let fixture = Fixture::new();
    fixture.seed(
        &[Permission::CreateRoles, Permission::AssignRoles],
        RoleLimit::Permissions([cancel.clone()].into()),
    );
    fixture.save(vec![PolicyChange::AssignRole(assignment(VIEWER))]);
    let catalog = fixture.reopen();
    let delegate = catalog
        .resolve_identity(&claims("project-admin"), None)
        .unwrap();
    let member = catalog.resolve_identity(&claims("member"), None).unwrap();
    let request = |permission| AccessRequest::Scope {
        scope: PROJECT,
        permission,
    };
    assert!(
        catalog
            .authorize(
                &member,
                &[
                    request(Permission::CreateSession),
                    request(Permission::ViewSession),
                    request(Permission::UseSession),
                ]
            )
            .is_ok()
    );
    assert!(matches!(
        catalog.authorize(&member, &[request(cancel.clone())]),
        Err(PolicyError::Denied)
    ));
    assert!(matches!(
        catalog.apply(
            &delegate,
            &fixture.mutation(vec![PolicyChange::CreateRole {
                role: EDITOR,
                definition: role(10, &[PROJECT], std::slice::from_ref(&delete)),
            }])
        ),
        Err(PolicyError::Denied)
    ));
    catalog
        .apply(
            &delegate,
            &fixture.mutation(vec![
                PolicyChange::CreateRole {
                    role: EDITOR,
                    definition: role(10, &[PROJECT], std::slice::from_ref(&cancel)),
                },
                PolicyChange::AssignRole(assignment(EDITOR)),
            ]),
        )
        .unwrap();
    assert!(
        fixture
            .reopen()
            .authorize(&member, &[request(cancel.clone())])
            .is_ok()
    );
    assert!(matches!(
        catalog.authorize(&member, &[request(delete)]),
        Err(PolicyError::Denied)
    ));
    assert!(matches!(
        catalog.authorize(
            &member,
            &[AccessRequest::Scope {
                scope: OTHER_PROJECT,
                permission: cancel
            }]
        ),
        Err(PolicyError::Denied)
    ));
}

#[test]
fn scoped_enrollment_phy_and_removal_are_independent_and_tier_checked() {
    let fixture = Fixture::new();
    fixture.seed(
        &[Permission::EnrollMembers],
        RoleLimit::Roles([VIEWER].into()),
    );
    let catalog = fixture.reopen();
    let delegate = catalog
        .resolve_teams_identity(&claims("project-admin"), None)
        .unwrap();
    let new_member = MemberId::new();
    let new_phy = PhyOwnerId::from_bytes([21; 16]);
    let mutate = |changes| catalog.apply(&delegate, &fixture.mutation(changes));
    assert!(matches!(
        mutate(vec![PolicyChange::EnrollMember {
            member: new_member,
            scope: OTHER_PROJECT,
            identity: claims("new-member"),
        }]),
        Err(PolicyError::Denied)
    ));
    mutate(vec![PolicyChange::EnrollMember {
        member: new_member,
        scope: PROJECT,
        identity: claims("new-member"),
    }])
    .unwrap();
    let scope_policy = catalog.scope_policy(&delegate, PROJECT).unwrap();
    assert_eq!(
        scope_policy.members[&new_member].enrollment_scope,
        Some(PROJECT)
    );
    assert!(scope_policy.members[&new_member].phy.is_none());
    assert!(matches!(
        mutate(vec![PolicyChange::RegisterPhy {
            member: new_member,
            owner: new_phy
        }]),
        Err(PolicyError::Denied)
    ));
    assert!(matches!(
        mutate(vec![PolicyChange::RevokeMember { member: new_member }]),
        Err(PolicyError::Denied)
    ));

    let enrolled_grants = [
        Permission::EnrollMembers,
        Permission::BindPhy,
        Permission::RemoveMembers,
    ];
    fixture.save(vec![
        PolicyChange::EditRole {
            role: ADMIN,
            definition: role(100, &[PROJECT], &enrolled_grants),
        },
        PolicyChange::AssignRole(Assignment {
            member: MEMBER,
            role: VIEWER,
            scope: OTHER_PROJECT,
        }),
        PolicyChange::CreateRole {
            role: EDITOR,
            definition: role(100, &[PROJECT], &[Permission::Access]),
        },
        PolicyChange::AssignRole(Assignment {
            member: new_member,
            role: EDITOR,
            scope: PROJECT,
        }),
    ]);
    for change in [
        PolicyChange::RegisterPhy {
            member: DELEGATE,
            owner: new_phy,
        },
        PolicyChange::RegisterPhy {
            member: OWNER,
            owner: new_phy,
        },
        PolicyChange::WithdrawPhy { member: MEMBER },
        PolicyChange::RegisterPhy {
            member: new_member,
            owner: new_phy,
        },
        PolicyChange::RevokeMember { member: DELEGATE },
        PolicyChange::RevokeMember { member: MEMBER },
        PolicyChange::RevokeMember { member: new_member },
        PolicyChange::SetTeamsEnabled(false),
        PolicyChange::RemoveScope { scope: PROJECT },
    ] {
        assert!(matches!(mutate(vec![change]), Err(PolicyError::Denied)));
    }

    fixture.save(vec![PolicyChange::RevokeAssignment(Assignment {
        member: new_member,
        role: EDITOR,
        scope: PROJECT,
    })]);
    mutate(vec![PolicyChange::RegisterPhy {
        member: new_member,
        owner: new_phy,
    }])
    .unwrap();
    let enrolled = catalog
        .resolve_teams_registered_identity(&claims("new-member"))
        .unwrap();
    assert_eq!(enrolled.phy(), Some(new_phy));
    let revoke = fixture.mutation(vec![PolicyChange::RevokeMember { member: new_member }]);
    let receipt = catalog.apply(&delegate, &revoke).unwrap();
    assert_eq!(catalog.apply(&delegate, &revoke).unwrap(), receipt);
    assert!(matches!(
        catalog.session_revision(&enrolled),
        Err(PolicyError::Denied)
    ));
    fixture.save(vec![PolicyChange::EditRole {
        role: ADMIN,
        definition: role(
            100,
            &[PROJECT],
            &[Permission::EnrollMembers, Permission::BindPhy],
        ),
    }]);
    assert!(matches!(
        catalog.apply(&delegate, &revoke),
        Err(PolicyError::Denied)
    ));
}

#[test]
fn scope_binding_and_scoped_audit_preserve_registered_authority() {
    let fixture = Fixture::new();
    fixture.seed(
        &[Permission::BindScope, Permission::ReadAudit],
        RoleLimit::Roles([VIEWER].into()),
    );
    let catalog = fixture.reopen();
    let delegate = catalog
        .resolve_teams_identity(&claims("project-admin"), None)
        .unwrap();
    assert_eq!(
        PolicyCatalog::profile_at(fixture.directory.join("policy.sqlite")).unwrap(),
        PROFILE
    );
    let binding = || PolicyChange::BindRelScope {
        scope: PROJECT,
        owner: OTHER_REL,
    };
    let mutate = |change| catalog.apply(&delegate, &fixture.mutation(vec![change]));
    assert_eq!(
        catalog
            .administration_scopes(&delegate)
            .unwrap()
            .into_keys()
            .collect::<Vec<_>>(),
        [PROJECT]
    );
    assert!(matches!(mutate(binding()), Err(PolicyError::Denied)));
    let other_role = RoleId::new();
    fixture.save(vec![
        PolicyChange::CreateRole {
            role: other_role,
            definition: role(20, &[OTHER_PROJECT], &[Permission::BindScope]),
        },
        PolicyChange::AssignRole(Assignment {
            member: DELEGATE,
            role: other_role,
            scope: OTHER_PROJECT,
        }),
    ]);
    mutate(binding()).unwrap();
    assert!(
        catalog
            .scope_policy(&delegate, PROJECT)
            .unwrap()
            .definition
            .rels
            .contains(&OTHER_REL)
    );

    fixture.save(vec![PolicyChange::EditRole {
        role: ADMIN,
        definition: role(
            100,
            &[PROJECT],
            &[
                Permission::BindScope,
                Permission::ReadAudit,
                Permission::Access,
            ],
        ),
    }]);
    assert!(matches!(
        mutate(PolicyChange::UnbindRelScope {
            scope: PROJECT,
            owner: OTHER_REL
        }),
        Err(PolicyError::Denied)
    ));
    assert!(matches!(
        catalog.audit_for_scope_since(&delegate, OTHER_PROJECT, PolicyRevision(0), 10),
        Err(PolicyError::Denied)
    ));
    let captured = catalog.session_revision(&delegate).unwrap();
    let audit = catalog
        .audit_for_scope_since(&delegate, PROJECT, PolicyRevision(0), 10)
        .unwrap();
    assert_eq!(audit.len(), 3);
    assert!(
        audit
            .iter()
            .flat_map(|receipt| &receipt.changes)
            .all(|change| change.scopes == [PROJECT].into())
    );
    assert_eq!(audit[1].changes[0].kind, ChangeKind::BindRelScope);
    assert!(matches!(
        catalog.with_authorized_publication(&delegate, &[], |_| panic!()),
        Err(PolicyError::Denied)
    ));

    fixture.save(vec![PolicyChange::EditRole {
        role: ADMIN,
        definition: role(
            100,
            &[PROJECT],
            &[Permission::BindScope, Permission::Access],
        ),
    }]);
    assert!(matches!(
        catalog.audit_for_scope_since(&delegate, PROJECT, PolicyRevision(0), 10),
        Err(PolicyError::Denied)
    ));
    assert!(
        !catalog
            .with_admitted_publication(&delegate, |current| current == captured)
            .unwrap()
    );
}

#[test]
fn publication_fence_serializes_another_process_before_revocation() {
    let fixture = Fixture::new();
    fixture.seed(
        &[Permission::AssignRoles],
        RoleLimit::Roles([VIEWER].into()),
    );
    fixture.save(vec![PolicyChange::AssignRole(assignment(VIEWER))]);
    let second_handle = fixture.reopen();
    let member = second_handle
        .resolve_registered_identity(&claims("member"))
        .unwrap();
    let ready = fixture.directory.join("writer-blocked");
    let admitted = second_handle
        .authorize(&member, &[project_browse()])
        .unwrap();
    let mut child = second_handle
        .with_authorized_publication(&member, &[project_browse()], |revision| {
            assert_eq!(revision, admitted);
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--ignored",
                    "--exact",
                    "tests::publication_child",
                    "--nocapture",
                ])
                .env(CHILD_FIXTURE_DIRECTORY, &fixture.directory)
                .spawn()
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(4);
            while !ready.exists() {
                assert_eq!(child.try_wait().unwrap(), None);
                assert!(
                    Instant::now() < deadline,
                    "child did not encounter the held publication fence"
                );
                thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(child.try_wait().unwrap(), None);
            child
        })
        .unwrap();
    assert!(child.wait().unwrap().success());
    assert_eq!(second_handle.revision().unwrap().0, admitted.0 + 1);
    assert!(matches!(
        second_handle.with_authorized_publication(&member, &[project_browse()], |_| panic!(
            "revoked effect"
        )),
        Err(PolicyError::Denied)
    ));
}

#[test]
#[ignore = "invoked by the separate-process publication fence test"]
fn publication_child() {
    let directory = PathBuf::from(std::env::var_os(CHILD_FIXTURE_DIRECTORY).unwrap());
    let catalog = PolicyCatalog::open(directory.join("policy.sqlite"), PROFILE).unwrap();
    let owner = catalog.resolve_identity(&claims("owner"), None).unwrap();
    let probe = catalog.connect(OpenFlags::empty()).unwrap();
    probe.busy_timeout(Duration::ZERO).unwrap();
    let error = probe.execute_batch("BEGIN IMMEDIATE").unwrap_err();
    assert_eq!(
        error.sqlite_error_code(),
        Some(rusqlite::ErrorCode::DatabaseBusy)
    );
    fs::write(directory.join("writer-blocked"), []).unwrap();
    catalog
        .apply(
            &owner,
            &PolicyMutation {
                request_id: RequestId::new(),
                expected_revision: catalog.revision().unwrap(),
                changes: vec![PolicyChange::RevokeAssignment(assignment(VIEWER))],
            },
        )
        .unwrap();
}
