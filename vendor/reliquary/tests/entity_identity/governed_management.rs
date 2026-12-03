use super::*;
use reliquary_governance::{
    Assignment, MemberId, Permission, PhyOwnerId, PolicyCatalog, PolicyChange, PolicyMutation,
    ProfileConfig, ProfileId, RelOwnerId, RequestId, RoleDefinition, RoleId, ScopeDefinition,
    ScopeId, ScopeKind, VerifiedIdentity,
};
use reliquary_memory::{
    GovernedEntityPair, GovernedManagementOperation as Operation, GovernedRelOperation,
    GovernedRelTarget, GovernedService, HostHandoffKey, IdentitySeparationRequest,
};

#[test]
fn governed_management_rechecks_peer_and_requires_same_admission_review() {
    let dir = Directory::new();
    let profile = ProfileId::new();
    let member = MemberId::new();
    let left_scope = ScopeId::new();
    let right_scope = ScopeId::new();
    let left_role = RoleId::new();
    let right_role = RoleId::new();
    let issuer = "https://fixture.invalid";
    let subject = "profile-operator";
    let owner = |byte| RelOwnerId::from_bytes([byte; 16]);
    let catalog_path = dir.0.join("policy.sqlite");
    let catalog = PolicyCatalog::create(
        &catalog_path,
        ProfileConfig {
            id: profile,
            owner: member,
            owner_identity: VerifiedIdentity::from_verified_claims(issuer, subject),
            trusted_issuers: [issuer.to_owned()].into(),
            teams_enabled: true,
        },
    )
    .unwrap();
    let recovery = catalog.trusted_recovery_actor().unwrap();
    let save = |changes| {
        catalog
            .apply(
                &recovery,
                &PolicyMutation {
                    request_id: RequestId::new(),
                    expected_revision: catalog.revision().unwrap(),
                    changes,
                },
            )
            .unwrap()
    };
    let role = |scope, permissions: &[Permission]| RoleDefinition {
        name: format!("Fixture {scope}"),
        tier: 1,
        permissions: permissions.iter().cloned().collect(),
        scopes: [scope].into(),
    };
    let assign = |role, scope| Assignment {
        member,
        role,
        scope,
    };
    let scoped = |scope, byte| PolicyChange::SetScope {
        scope,
        definition: ScopeDefinition {
            name: format!("Owner {byte}"),
            kind: ScopeKind::Project,
            rels: [owner(byte)].into(),
        },
    };
    save(vec![
        PolicyChange::RegisterPhy {
            member,
            owner: PhyOwnerId::from_bytes([3; 16]),
        },
        PolicyChange::RegisterRel { owner: owner(1) },
        PolicyChange::RegisterRel { owner: owner(2) },
        scoped(left_scope, 1),
        scoped(right_scope, 2),
        PolicyChange::CreateRole {
            role: left_role,
            definition: role(
                left_scope,
                &[
                    Permission::Browse,
                    Permission::ReadMemory,
                    Permission::RecordIdentityDecision,
                    Permission::ConfirmIdentityDecision,
                    Permission::RecomputeCommunities,
                ],
            ),
        },
        PolicyChange::CreateRole {
            role: right_role,
            definition: role(right_scope, &[Permission::Browse, Permission::ReadMemory]),
        },
        PolicyChange::AssignRole(assign(left_role, left_scope)),
        PolicyChange::AssignRole(assign(right_role, right_scope)),
    ]);

    let script = Arc::new(Script::default());
    let signer = HostHandoffKey::from_bytes([7; 32]);
    let service = GovernedService::open_fixture(
        &catalog_path,
        &dir.0,
        profile,
        HostHandoffKey::from_bytes([7; 32]),
    )
    .unwrap()
    .with_runtime(runtime(script.clone()));
    let custody = dir.0.join("custody");
    let left_path = custody.join("left.rel");
    let right_path = custody.join("right.rel");
    let (left_entity, left_contract) = seed(&left_path, [1; 16]);
    let (right_entity, right_contract) = seed_short_names(&right_path, [2; 16], "Alex");
    let left_owner = OwnerId::from_bytes([1; 16]);
    let right_owner = OwnerId::from_bytes([2; 16]);
    {
        let gateway = Gateway::new();
        let a = Rel::open(&left_path).unwrap();
        let b = Rel::open(&right_path).unwrap();
        gateway.mount_rel(&a, true).unwrap();
        gateway.mount_rel(&b, true).unwrap();
        let token = "governed-pair-fixture-author-0000000000000000";
        let (admission, _) = TrustedHostAdmission::new([HostCredentialBinding::new(
            "author",
            token,
            [
                OwnerGrant::ManageRel(left_owner),
                OwnerGrant::ManageRel(right_owner),
            ],
        )])
        .install(&gateway)
        .unwrap();
        let instance = admission.authenticate(token).unwrap();
        evidence(
            &instance.workspace_management(left_owner).unwrap(),
            left_entity,
            left_contract,
        );
        evidence(
            &instance.workspace_management(right_owner).unwrap(),
            right_entity,
            right_contract,
        );
    }
    service.convert_rel_in_custody(left_path).unwrap();
    service.convert_rel_in_custody(right_path).unwrap();
    let admit = |login| {
        let challenge = service.begin_host_handoff().unwrap();
        let proof = signer
            .sign_verified_identity(challenge, [login; 16], issuer.into(), subject.into())
            .unwrap();
        service.exchange_host_handoff(proof).unwrap()
    };
    let session = admit(1);
    let target = GovernedRelTarget {
        scope: left_scope,
        owner: left_owner,
    };
    let peer = GovernedRelTarget {
        scope: right_scope,
        owner: right_owner,
    };
    let pair = GovernedEntityPair {
        local: left_entity,
        peer,
        peer_entity: right_entity,
    };
    let operate = |session, operation| {
        let request = serde_json::to_value(GovernedRelOperation::Management(operation)).unwrap();
        let operation = serde_json::from_value(request).unwrap();
        service.operate_rel(session, target, operation, |value| value)
    };

    let page = operate(
        &session,
        Operation::Observations {
            cursor: None,
            limit: 4,
        },
    )
    .unwrap();
    assert_eq!(page["items"], json!([]));
    assert!(operate(&session, Operation::PreviewCommunities).unwrap()["generation"].is_null());
    assert!(operate(&session, Operation::RecomputeCommunities).unwrap()["generation"].is_u64());

    script.pause();
    let result = std::thread::scope(|scope| {
        let running = scope.spawn(|| operate(&session, Operation::CompareIdentity { pair }));
        script.entered(1);
        let updated = catalog.apply(
            &recovery,
            &PolicyMutation {
                request_id: RequestId::new(),
                expected_revision: catalog.revision().unwrap(),
                changes: vec![PolicyChange::RevokeAssignment(assign(
                    right_role,
                    right_scope,
                ))],
            },
        );
        script.release();
        updated.unwrap();
        running.join().unwrap()
    });
    assert_eq!(result.unwrap_err().kind(), ProductErrorKind::Revoked);
    assert_eq!(
        operate(
            &session,
            Operation::InspectIdentity {
                pair,
                revision: None
            }
        )
        .unwrap_err()
        .kind(),
        ProductErrorKind::Unauthorized
    );
    save(vec![PolicyChange::AssignRole(assign(
        right_role,
        right_scope,
    ))]);
    assert!(
        operate(
            &session,
            Operation::InspectIdentity {
                pair,
                revision: None
            }
        )
        .unwrap()
        .is_null()
    );
    let receipt = operate(&session, Operation::CompareIdentity { pair }).unwrap();
    assert_eq!(receipt["revision"], 1);

    let prepared = operate(
        &session,
        Operation::PrepareSeparation {
            pair,
            action: IdentitySeparationRequest::Confirm,
        },
    )
    .unwrap();
    let review_id = serde_json::from_value(prepared["review_id"].clone()).unwrap();
    let other_admission = admit(2);
    assert_eq!(
        operate(&other_admission, Operation::CommitSeparation { review_id })
            .unwrap_err()
            .kind(),
        ProductErrorKind::Unauthorized
    );
    let committed = operate(&session, Operation::CommitSeparation { review_id }).unwrap();
    assert_eq!(committed["state"], "Applies");
    assert_eq!(
        operate(&session, Operation::CommitSeparation { review_id }).unwrap(),
        committed
    );
    let action_id = serde_json::from_value(prepared["preview"]["action_id"].clone()).unwrap();
    assert_eq!(
        operate(
            &other_admission,
            Operation::RecoverSeparation {
                pair,
                action: IdentitySeparationRequest::Confirm,
                action_id,
            }
        )
        .unwrap(),
        committed
    );
}
