use super::*;
use crate::governance_keys::{RecoverySecret, TestKeyStore};
use crate::{
    GeneralEndpoint, GeneralEndpointError, HermesCopiedRole, HostedInferenceIdentity,
    SourceProcessingAction, SourceProcessingRequest,
};
use reliquary_governance::{
    Assignment, MemberId, PolicyChange, PolicyMutation, ProfileConfig, RequestId, RoleDefinition,
    RoleId, ScopeDefinition, ScopeKind, VerifiedIdentity,
};
use reliquary_switchboard::{
    EmbeddingEndpoint, EmbeddingEndpointError, EmbeddingMode, EmbeddingNormalization,
    HostedEmbeddingInputSemantics,
};
use std::sync::mpsc;
use std::time::Duration;

struct LocalScript(mpsc::SyncSender<()>);

impl GeneralEndpoint for LocalScript {
    fn model(&self) -> &str {
        "fixture"
    }

    fn complete_json(
        &self,
        _: &str,
        _: &str,
        phase: &str,
        schema: &Value,
    ) -> Result<Value, GeneralEndpointError> {
        if phase != "insomnia_authority_disposition_ledger" {
            return Err(GeneralEndpointError::Failure(format!(
                "unexpected fixture phase {phase}"
            )));
        }
        let _ = self.0.try_send(());
        let mut turns = serde_json::Map::new();
        for id in schema["properties"]["turns"]["required"]
            .as_array()
            .unwrap()
        {
            turns.insert(
                id.as_str().unwrap().to_owned(),
                serde_json::json!([{
                    "disposition": "omit",
                    "authority_kind": "none",
                    "category": "none",
                    "type": "none",
                    "lifecycle": "none",
                    "proposition": "",
                    "authority_source_node_id": "",
                    "grounding_source_node_id": "",
                    "reason": "temporary fixture exchange",
                }]),
            );
        }
        Ok(serde_json::json!({"turns":turns,"evidence_requests":[]}))
    }
}

struct LocalEmbedding;

impl EmbeddingEndpoint for LocalEmbedding {
    fn model(&self) -> Option<&str> {
        Some("fixture")
    }

    fn dimensions(&self) -> u32 {
        2
    }

    fn normalization(&self) -> EmbeddingNormalization {
        EmbeddingNormalization::L2
    }

    fn supports_bounded_embedding(&self) -> bool {
        true
    }

    fn embed_bounded(
        &self,
        mode: EmbeddingMode,
        inputs: &[String],
        max_response_bytes: usize,
    ) -> Result<Vec<Vec<f32>>, EmbeddingEndpointError> {
        assert!(inputs.len() <= max_response_bytes / (2 * size_of::<f32>()));
        self.embed(mode, inputs)
    }

    fn embed(
        &self,
        _: EmbeddingMode,
        inputs: &[String],
    ) -> Result<Vec<Vec<f32>>, EmbeddingEndpointError> {
        Ok(vec![vec![1.0, 0.0]; inputs.len()])
    }
}

#[test]
fn resumes_the_exact_encrypted_capture_after_service_reopen() {
    fs::create_dir_all(".test-tmp").unwrap();
    let temp = tempfile::tempdir_in(".test-tmp").unwrap();
    let directory = temp.path().canonicalize().unwrap();
    let profile = ProfileId::new();
    let member = MemberId::new();
    let owner = RelOwnerId::from_bytes([3; 16]);
    let scope = ScopeId::new();
    let role = RoleId::new();
    let issuer = "https://processing-fixture.test";
    let subject = "operator";
    let catalog = PolicyCatalog::create(
        directory.join("policy.sqlite"),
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
    catalog
        .apply(
            &recovery,
            &PolicyMutation {
                request_id: RequestId::new(),
                expected_revision: catalog.revision().unwrap(),
                changes: vec![
                    PolicyChange::RegisterPhy {
                        member,
                        owner: PhyOwnerId::from_bytes([4; 16]),
                    },
                    PolicyChange::RegisterRel { owner },
                    PolicyChange::SetScope {
                        scope,
                        definition: ScopeDefinition {
                            name: "Processing fixture".into(),
                            kind: ScopeKind::Project,
                            rels: [owner].into(),
                        },
                    },
                    PolicyChange::CreateRole {
                        role,
                        definition: RoleDefinition {
                            name: "Fixture operator".into(),
                            tier: 1,
                            permissions: [
                                Permission::Access,
                                Permission::ViewWork,
                                Permission::PauseWork,
                                Permission::ResumeWork,
                                Permission::WithdrawSource,
                            ]
                            .into(),
                            scopes: [scope].into(),
                        },
                    },
                    PolicyChange::AssignRole(Assignment {
                        member,
                        role,
                        scope,
                    }),
                ],
            },
        )
        .unwrap();

    let store = Arc::new(TestKeyStore::default());
    let keys = || ProfileKeys::with_store(&directory, profile.as_bytes(), store.clone()).unwrap();
    keys()
        .provision(&RecoverySecret::generate().unwrap())
        .unwrap();
    let handoff_key = || HostHandoffKey::from_bytes([5; 32]);
    let open = || {
        GovernedService::with_keys(directory.clone(), catalog.clone(), keys(), handoff_key())
            .unwrap()
    };
    let service = open();
    let owner = OwnerId::from_bytes(owner.as_bytes());
    service.create_protected_rel(owner).unwrap();
    let proof = handoff_key()
        .sign_verified_identity(
            service.begin_host_handoff().unwrap(),
            [6; 16],
            issuer.into(),
            subject.into(),
        )
        .unwrap();
    let session = service.exchange_host_handoff(proof).unwrap();
    let target = GovernedRelTarget { owner, scope };
    let captured = service
        .operate_rel(
            &session,
            target,
            GovernedRelOperation::Capture {
                source_identity: None,
                conversation: "fixture-turn".into(),
                source_revision: None,
                previous: None,
                messages: vec![
                    HermesCopiedMessage {
                        message_uid: "prompt".into(),
                        role: HermesCopiedRole::User,
                        timestamp_ns: 10,
                        content: "protected processing fixture source".into(),
                        author: None,
                    },
                    HermesCopiedMessage {
                        message_uid: "reply".into(),
                        role: HermesCopiedRole::Assistant,
                        timestamp_ns: 11,
                        content: "acknowledged".into(),
                        author: None,
                    },
                ],
                echo: Vec::new(),
                verified_user_message: None,
            },
            |value| value,
        )
        .unwrap();
    let id = captured["import_id"].as_str().unwrap();
    assert!(service.processing.0.lock().unwrap().is_empty());
    let control = |request_id: &str, expected_revision, action| GovernedRelOperation::ControlWork {
        source_identity: None,
        request: SourceProcessingRequest {
            request_id: request_id.into(),
            expected_revision,
            action,
        },
    };
    let paused = service
        .operate_rel(
            &session,
            target,
            control("pause", 0, SourceProcessingAction::Pause),
            |value| value,
        )
        .unwrap();
    assert_eq!(paused["outcome"], "pause_accepted");
    drop(service);

    let (called, worker) = mpsc::sync_channel(1);
    let runtime = ConfiguredRuntime::hosted(
        Arc::new(LocalScript(called)),
        Arc::new(LocalEmbedding),
        HostedInferenceIdentity::new(
            "fixture",
            "fixture",
            "fixture",
            "fixture",
            2,
            HostedEmbeddingInputSemantics::Shared,
            EmbeddingNormalization::L2,
        )
        .unwrap(),
    )
    .unwrap();
    let service = open().with_runtime(runtime);
    service.resume_registered_imports();
    assert!(service.processing.0.lock().unwrap().is_empty());
    assert!(worker.try_recv().is_err());
    let proof = handoff_key()
        .sign_verified_identity(
            service.begin_host_handoff().unwrap(),
            [7; 16],
            issuer.into(),
            subject.into(),
        )
        .unwrap();
    let session = service.exchange_host_handoff(proof).unwrap();
    let status = service
        .operate_rel(
            &session,
            target,
            GovernedRelOperation::WorkControls,
            |value| value,
        )
        .unwrap();
    assert_eq!(status["disposition"], "paused");
    let resumed = service
        .operate_rel(
            &session,
            target,
            control("resume", 1, SourceProcessingAction::Resume),
            |value| value,
        )
        .unwrap();
    assert_eq!(resumed["outcome"], "resumed");
    assert_eq!(service.processing.0.lock().unwrap()[&owner].import_id, id);
    worker.recv_timeout(Duration::from_secs(15)).unwrap();
    let job = service
        .processing
        .0
        .lock()
        .unwrap()
        .remove(&owner)
        .unwrap()
        .job;
    assert_eq!(job.join().unwrap().state, crate::ProcessingState::Ready);
    let head = serde_json::from_value(captured["source_sha256"].clone()).unwrap();
    let read = || GovernedRelOperation::ReadCopiedSource {
        source_identity: None,
        conversation: "fixture-turn".into(),
        source_head: head,
        start_message: "prompt".into(),
        end_message: "reply".into(),
    };
    let found = service
        .operate_rel(&session, target, read(), |value| value)
        .unwrap();
    assert_eq!(found.as_array().unwrap().len(), 2);
    service
        .operate_rel(
            &session,
            target,
            GovernedRelOperation::ChangeSource {
                source_identity: None,
                conversation: "fixture-turn".into(),
                preceding_head: head,
                event_id: "fixture-delete".into(),
                last_surviving_message: None,
                delete: true,
            },
            |_| (),
        )
        .unwrap();
    assert!(
        service
            .operate_rel(&session, target, read(), |value| value)
            .unwrap()
            .is_null()
    );
    let bytes = fs::read(service.owner_path(owner)).unwrap();
    assert!(
        !bytes
            .windows(b"protected processing fixture source".len())
            .any(|window| window == b"protected processing fixture source")
    );
}
