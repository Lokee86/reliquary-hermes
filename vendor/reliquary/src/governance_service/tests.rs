use super::*;
use crate::Rel;
use crate::governance_keys::RecoverySecret;
use crate::governance_keys::TestKeyStore;
use reliquary_governance::{
    Assignment, MemberId, MembershipSource, PhyOwnerId, PolicyChange, PolicyMutation,
    ProfileConfig, RequestId, RoleDefinition, RoleId, ScopeDefinition, ScopeKind, VerifiedIdentity,
};
use reliquary_owner_session::RelWriter;
use std::sync::Arc;

pub(super) const ISSUER: &str = "https://issuer.test";
const HANDOFF: [u8; 32] = [11; 32];

pub(super) fn identity(subject: &str) -> VerifiedIdentity {
    VerifiedIdentity::from_verified_claims(ISSUER, subject)
}

pub(super) fn service(
    catalog: &PolicyCatalog,
    path: &Path,
    store: Arc<TestKeyStore>,
) -> GovernedService {
    let keys = ProfileKeys::with_store(path, catalog.profile().as_bytes(), store).unwrap();
    GovernedService::with_keys(
        path.canonicalize().unwrap(),
        catalog.clone(),
        keys,
        HostHandoffKey::from_bytes(HANDOFF),
    )
    .unwrap()
}

#[test]
fn reconciles_prepared_history_and_fences_both_login_routes() {
    for mode in [Storage::Managed, Storage::Plain, Storage::Portable] {
        verify_governed_storage(mode);
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Storage {
    Managed,
    Plain,
    Portable,
}

fn verify_governed_storage(mode: Storage) {
    const PASSPHRASE: &str = "portable fixture passphrase";
    fs::create_dir_all(".test-tmp").unwrap();
    let temp = tempfile::tempdir_in(".test-tmp").unwrap();
    let profile = ProfileId::new();
    let owner = MemberId::new();
    let member = MemberId::new();
    let phy = PhyOwnerId::from_bytes([23; 16]);
    let allowed = ScopeId::new();
    let denied_scope = ScopeId::new();
    let role = RoleId::new();
    let catalog = PolicyCatalog::create(
        temp.path().join("policy.sqlite"),
        ProfileConfig {
            id: profile,
            owner,
            owner_identity: identity("owner"),
            trusted_issuers: [ISSUER.to_string()].into(),
            teams_enabled: true,
        },
    )
    .unwrap();
    let operator = catalog.trusted_recovery_actor().unwrap();
    let save = |changes| {
        catalog
            .apply(
                &operator,
                &PolicyMutation {
                    request_id: RequestId::new(),
                    expected_revision: catalog.revision().unwrap(),
                    changes,
                },
            )
            .unwrap()
    };

    let store = Arc::new(TestKeyStore::default());
    let server = service(&catalog, temp.path(), store.clone());
    if mode != Storage::Plain {
        let secret = RecoverySecret::generate().unwrap();
        server.keys.provision(&secret).unwrap();
    }
    let source = server.directory.join("custody/history.rel");
    let rel = Rel::create(&source).unwrap();
    let rel_owner = rel.owner_id();
    drop(rel);

    {
        let plain = Gateway::new();
        plain
            .mount_owner_path(&source, OwnerKind::Rel, true, Some(rel_owner))
            .unwrap();
        let token = Uuid::new_v4().to_string();
        let (adapter, _) = TrustedHostAdmission::new([HostCredentialBinding::new(
            "fixture",
            &token,
            [OwnerGrant::ManageRel(rel_owner)],
        )])
        .install(&plain)
        .unwrap();
        adapter
            .authenticate_request(&token)
            .unwrap()
            .workspace_management(rel_owner)
            .unwrap()
            .create_memory(
                "Prior note".into(),
                "fixture history survives".into(),
                "fact".into(),
                "note".into(),
                11,
            )
            .unwrap();
    }

    let rel_id = RelOwnerId::from_bytes(rel_owner.as_bytes());
    let scope = |name: &str| ScopeDefinition {
        name: name.into(),
        kind: ScopeKind::Project,
        rels: [rel_id].into(),
    };
    save(vec![
        PolicyChange::AddMember {
            member,
            source: MembershipSource::Teams,
            identity: identity("member"),
        },
        PolicyChange::RegisterPhy { member, owner: phy },
        PolicyChange::RegisterRel { owner: rel_id },
        PolicyChange::SetScope {
            scope: allowed,
            definition: scope("accessible"),
        },
        PolicyChange::SetScope {
            scope: denied_scope,
            definition: scope("restricted"),
        },
        PolicyChange::CreateRole {
            role,
            definition: RoleDefinition {
                name: "Member".into(),
                tier: 1,
                permissions: [
                    Permission::Access,
                    Permission::CreateMemory,
                    Permission::CopyOwner,
                ]
                .into(),
                scopes: [allowed].into(),
            },
        },
        PolicyChange::AssignRole(Assignment {
            member,
            role,
            scope: allowed,
        }),
    ]);

    match mode {
        Storage::Managed => {
            let writer = RelWriter::open_path_current(&source).unwrap();
            let witness = writer.protected_source_witness().unwrap();
            let (reserved, key) = server.prepare_install(rel_owner, Some(&witness)).unwrap();
            writer
                .write_protected_copy(server.stage_path(rel_owner), reserved.header, &key)
                .unwrap();
            assert!(!server.owner_path(rel_owner).exists());
        }
        Storage::Plain => {
            assert_eq!(
                server.enroll_rel_in_custody(&source, None).unwrap(),
                rel_owner
            );
        }
        Storage::Portable => {
            let portable = server.directory.join("custody/portable.rel");
            let encrypted = Rel::encrypt_copy(&source, &portable, PASSPHRASE).unwrap();
            assert_eq!(encrypted.owner_id(), rel_owner);
            assert_eq!(
                server
                    .enroll_rel_in_custody(&portable, Some(PASSPHRASE))
                    .unwrap(),
                rel_owner,
            );
        }
    }
    drop(server);

    let server = service(&catalog, temp.path(), store.clone());
    let standalone = server.admit_standalone(&identity("member")).unwrap();
    let signer = HostHandoffKey::from_bytes(HANDOFF);
    let proof = signer
        .sign_verified_identity(
            server.begin_host_handoff().unwrap(),
            [12; 16],
            ISSUER.into(),
            "member".into(),
        )
        .unwrap();
    let team = server.exchange_host_handoff(proof).unwrap();
    assert_eq!(team.phy(), standalone.phy());
    let target = GovernedRelTarget {
        scope: allowed,
        owner: rel_owner,
    };
    let info = server
        .operate_rel(&standalone, target, GovernedRelOperation::Info, |value| {
            value
        })
        .unwrap();
    assert_eq!(info["owner_id"], rel_owner.to_string());
    let path = server.owner_path(rel_owner);
    assert!(Rel::open(&path).is_err());
    assert!(Rel::open(&source).is_ok());

    let new = CreateMemoryRequest {
        request_id: "governed-write-1".into(),
        title: "Operator note".into(),
        content: "governed fixture copy test".into(),
        category: "fact".into(),
        memory_type: "note".into(),
        created_at_ns: 42,
    };
    let denied_target = GovernedRelTarget {
        scope: denied_scope,
        ..target
    };
    assert!(
        server
            .operate_rel(
                &team,
                denied_target,
                GovernedRelOperation::CreateMemory(new.clone()),
                |_| panic!()
            )
            .is_err()
    );
    server
        .operate_rel(
            &team,
            target,
            GovernedRelOperation::CreateMemory(new.clone()),
            |_| (),
        )
        .unwrap();
    assert!(
        server
            .operate_rel(&team, denied_target, GovernedRelOperation::Copy, |_| ())
            .is_err()
    );
    let copy = server
        .operate_rel(&team, target, GovernedRelOperation::Copy, |value| value)
        .unwrap();
    let artifact = Uuid::parse_str(copy["artifact_id"].as_str().unwrap()).unwrap();
    let copy = server
        .directory
        .join("artifacts")
        .join(format!("{artifact}.rel"));
    drop(server);
    let owner_bytes = fs::read(&path).unwrap();
    assert_eq!(fs::read(copy).unwrap(), owner_bytes);
    let plaintext = owner_bytes
        .windows(new.content.len())
        .any(|bytes| bytes == new.content.as_bytes());
    assert_eq!(plaintext, mode == Storage::Plain);
    if mode == Storage::Portable {
        let local = Rel::open_with_passphrase(&path, PASSPHRASE).unwrap();
        assert_eq!(local.info().unwrap().memory_count, 2);
    }
    if mode == Storage::Plain {
        assert!(
            !temp
                .path()
                .join(crate::governance_keys::CATALOG_NAME)
                .exists()
        );
    }
    let server = service(&catalog, temp.path(), store);
    assert!(
        server
            .operate_rel(
                &standalone,
                target,
                GovernedRelOperation::Info,
                |_| panic!()
            )
            .is_err()
    );
    let standalone = server.admit_standalone(&identity("member")).unwrap();
    let info = server
        .operate_rel(&standalone, target, GovernedRelOperation::Info, |value| {
            value
        })
        .unwrap();
    assert_eq!(info["memory_count"], 2);

    let endpoint = crate::GovernanceIpcEndpoint::for_profile(&server.directory, profile).unwrap();
    let listener = crate::governance_ipc::GovernanceIpcListener::bind(&endpoint).unwrap();
    let client = GovernedClient::for_profile(&server.directory, profile).unwrap();
    let daemon = GovernedDaemon::new(server);
    let worker = std::thread::spawn(move || daemon.serve_test_requests(listener, 4));
    let remote = client
        .authenticate_host(&signer, [13; 16], ISSUER, "member")
        .unwrap();
    assert_eq!(remote.phy(), OwnerId::from_bytes(phy.as_bytes()));
    let redeployed = client
        .operate_rel(&remote, target, GovernedRelOperation::Info)
        .unwrap();
    assert_eq!(redeployed["memory_count"], 2);
    save(vec![PolicyChange::SetTeamsEnabled(false)]);
    let error = client
        .operate_rel(&remote, target, GovernedRelOperation::CreateMemory(new))
        .unwrap_err();
    assert_eq!(error.kind(), ProductErrorKind::Revoked);
    worker.join().unwrap().unwrap();
}
