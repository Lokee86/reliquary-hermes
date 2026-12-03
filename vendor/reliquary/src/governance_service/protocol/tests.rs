use super::super::tests::{ISSUER, identity, service};
use super::*;
use crate::governance_keys::{RecoverySecret, TestKeyStore};
use reliquary_governance::{
    Assignment, MemberId, MembershipSource, PhyOwnerId, PolicyChange, PolicyMutation,
    ProfileConfig, RequestId, RoleDefinition, RoleId, ScopeDefinition, ScopeKind,
};
use std::sync::{Arc, Barrier};

const MEMBERS: [&str; 2] = ["first-member", "second-member"];

struct ProfileFixture {
    directory: tempfile::TempDir,
    catalog: PolicyCatalog,
    store: Arc<TestKeyStore>,
    target: GovernedRelTarget,
}

impl ProfileFixture {
    fn new() -> Self {
        fs::create_dir_all(".test-tmp").unwrap();
        let directory = tempfile::tempdir_in(".test-tmp").unwrap();
        let catalog = PolicyCatalog::create(
            directory.path().join("policy.sqlite"),
            ProfileConfig {
                id: ProfileId::new(),
                owner: MemberId::new(),
                owner_identity: identity("profile-owner"),
                trusted_issuers: [ISSUER.to_owned()].into(),
                teams_enabled: true,
            },
        )
        .unwrap();
        let owner = OwnerId::from_bytes(*Uuid::new_v4().as_bytes());
        let rel = RelOwnerId::from_bytes(owner.as_bytes());
        let scope = ScopeId::new();
        let role = RoleId::new();
        let mut changes = vec![
            PolicyChange::RegisterRel { owner: rel },
            PolicyChange::SetScope {
                scope,
                definition: ScopeDefinition {
                    name: "General".into(),
                    kind: ScopeKind::General,
                    rels: [rel].into(),
                },
            },
            PolicyChange::CreateRole {
                role,
                definition: RoleDefinition {
                    name: "Writer".into(),
                    tier: 1,
                    permissions: [
                        Permission::Access,
                        Permission::Browse,
                        Permission::CreateMemory,
                    ]
                    .into(),
                    scopes: [scope].into(),
                },
            },
        ];
        for subject in MEMBERS {
            let member = MemberId::new();
            changes.extend([
                PolicyChange::AddMember {
                    member,
                    source: MembershipSource::Teams,
                    identity: identity(subject),
                },
                PolicyChange::RegisterPhy {
                    member,
                    owner: PhyOwnerId::from_bytes(*Uuid::new_v4().as_bytes()),
                },
                PolicyChange::AssignRole(Assignment {
                    member,
                    scope,
                    role,
                }),
            ]);
        }
        catalog
            .apply(
                &catalog.trusted_recovery_actor().unwrap(),
                &PolicyMutation {
                    request_id: RequestId::new(),
                    expected_revision: catalog.revision().unwrap(),
                    changes,
                },
            )
            .unwrap();
        let fixture = Self {
            directory,
            catalog,
            store: Arc::new(TestKeyStore::default()),
            target: GovernedRelTarget { scope, owner },
        };
        let server = fixture.open();
        server
            .keys
            .provision(&RecoverySecret::generate().unwrap())
            .unwrap();
        server.create_protected_rel(owner).unwrap();
        fixture
    }

    fn open(&self) -> GovernedService {
        service(&self.catalog, self.directory.path(), self.store.clone())
    }
}

#[test]
fn concurrent_profile_writers_replay_once_and_reopen_independently() {
    const WRITERS: usize = 12;
    let fixtures = [ProfileFixture::new(), ProfileFixture::new()];
    let servers = fixtures.each_ref().map(ProfileFixture::open);
    let sessions = servers
        .each_ref()
        .map(|server| MEMBERS.map(|subject| server.admit_standalone(&identity(subject)).unwrap()));
    assert!(
        servers[1]
            .operate_rel(
                &sessions[0][0],
                fixtures[1].target,
                GovernedRelOperation::Info,
                |_| { panic!("foreign session published a result") }
            )
            .is_err()
    );
    let start = Barrier::new(WRITERS * fixtures.len());
    let receipts = thread::scope(|scope| {
        let mut pending = Vec::new();
        for (profile, (fixture, server)) in fixtures.iter().zip(&servers).enumerate() {
            for writer in 0..WRITERS {
                let session = &sessions[profile][writer % MEMBERS.len()];
                let start = &start;
                pending.push(scope.spawn(move || {
                    let request = CreateMemoryRequest {
                        request_id: format!("request-{}", writer / MEMBERS.len()),
                        title: format!("Parallel note {writer}"),
                        content: format!("Durable note for profile {profile}, writer {writer}"),
                        category: "fact".into(),
                        memory_type: "note".into(),
                        created_at_ns: writer as i64 + 1,
                    };
                    let write = || {
                        server.operate_rel(
                            session,
                            fixture.target,
                            GovernedRelOperation::CreateMemory(request.clone()),
                            |value| value,
                        )
                    };
                    start.wait();
                    let first: crate::MemorySummary =
                        serde_json::from_value(write().unwrap()).unwrap();
                    let retry: crate::MemorySummary =
                        serde_json::from_value(write().unwrap()).unwrap();
                    assert_eq!(first.id, retry.id);
                    assert_eq!(first.revision, retry.revision);
                    (profile, first.id)
                }));
            }
        }
        pending
            .into_iter()
            .map(|job| job.join().unwrap())
            .collect::<Vec<_>>()
    });
    drop(servers);

    for (profile, fixture) in fixtures.iter().enumerate() {
        let server = fixture.open();
        let session = server.admit_standalone(&identity(MEMBERS[0])).unwrap();
        let info = server
            .operate_rel(
                &session,
                fixture.target,
                GovernedRelOperation::Info,
                |value| value,
            )
            .unwrap();
        assert_eq!(info["owner_id"], fixture.target.owner.to_string());
        assert_eq!(info["memory_count"], WRITERS);
        let ids = receipts
            .iter()
            .filter(|(owner, _)| *owner == profile)
            .map(|(_, id)| id)
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(ids.len(), WRITERS);
    }
}

#[test]
fn session_capacity_is_profile_local() {
    let fixture = ProfileFixture::new();
    let daemon = GovernedDaemon::new(fixture.open());
    let session = daemon
        .service
        .admit_standalone(&identity(MEMBERS[0]))
        .unwrap();
    let mut sessions = daemon.sessions.lock().unwrap();
    for index in 0..MAX_SESSIONS - 1 {
        let key = *blake3::hash(&index.to_le_bytes()).as_bytes();
        sessions.insert(key, session.clone());
    }
    drop(sessions);
    let login: Login = serde_json::from_value(daemon.register(session.clone()).unwrap()).unwrap();
    assert_eq!(daemon.sessions.lock().unwrap().len(), MAX_SESSIONS);
    assert_eq!(
        daemon.register(session.clone()).unwrap_err().kind(),
        ProductErrorKind::Unavailable
    );
    let other_fixture = ProfileFixture::new();
    let other = GovernedDaemon::new(other_fixture.open());
    let other_session = other
        .service
        .admit_standalone(&identity(MEMBERS[0]))
        .unwrap();
    assert!(other.register(other_session).is_ok());
    assert!(
        daemon
            .respond(Request::Check { token: login.token })
            .is_ok()
    );
}
