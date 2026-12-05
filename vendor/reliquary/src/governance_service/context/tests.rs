use super::*;
use crate::governance_keys::{RecoverySecret, TestKeyStore};
use crate::{
    ContextSourceReference, EmbeddingEndpoint, EmbeddingEndpointError, EmbeddingNormalization,
    GeneralEndpoint, GeneralEndpointError, HostedEmbeddingInputSemantics, HostedInferenceIdentity,
    Phylactery, StandaloneScope, SwitchboardEmbeddingMode,
};
use reliquary_governance::{
    Assignment, MemberId, PolicyChange, PolicyMutation, ProfileConfig, RequestId, RoleDefinition,
    RoleId, ScopeDefinition, ScopeKind, VerifiedIdentity,
};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};

struct PausedContext {
    wait: Mutex<Option<(SyncSender<()>, Receiver<()>)>>,
}

impl GeneralEndpoint for PausedContext {
    fn model(&self) -> &str {
        "paused-context"
    }

    fn complete_json(
        &self,
        _prompt: &str,
        _payload: &str,
        schema: &str,
        definition: &Value,
    ) -> Result<Value, GeneralEndpointError> {
        if schema == "memory_context_response" {
            return Ok(serde_json::json!({
                "claims": [],
                "gaps": ["The review provided no evidence."],
                "follow_up": [],
            }));
        }
        if let Some((entered, resume)) = self.wait.lock().unwrap().take() {
            entered.send(()).unwrap();
            resume.recv_timeout(Duration::from_secs(20)).unwrap();
        }
        if !definition["properties"]["action"]["enum"]
            .as_array()
            .unwrap()
            .contains(&Value::from("declare"))
        {
            return Ok(serde_json::json!({
                "action": "look_up",
                "lookups": [{"tool": "search_archive", "value": "the review", "time_basis": null}],
                "memories": [],
                "gaps": [],
                "check_current": false,
            }));
        }
        Ok(serde_json::json!({
            "action": "declare", "lookups": [], "memories": [], "gaps": [], "check_current": false,
        }))
    }
}

impl EmbeddingEndpoint for PausedContext {
    fn model(&self) -> Option<&str> {
        Some("unused-embedding")
    }

    fn dimensions(&self) -> u32 {
        2
    }

    fn normalization(&self) -> EmbeddingNormalization {
        EmbeddingNormalization::L2
    }

    fn embed(
        &self,
        _mode: SwitchboardEmbeddingMode,
        _inputs: &[String],
    ) -> Result<Vec<Vec<f32>>, EmbeddingEndpointError> {
        unreachable!("the scripted Context uses the lexical Archive")
    }
}

#[test]
fn context_requires_host_confirmation_and_current_source_grants() {
    use crate::governance_service::tests::Storage;
    for mode in [Storage::Managed, Storage::Plain, Storage::Portable] {
        verify_context_admission(mode);
    }
}

fn verify_context_admission(mode: crate::governance_service::tests::Storage) {
    use crate::governance_service::tests::Storage;
    fs::create_dir_all(".test-tmp").unwrap();
    let directory = tempfile::tempdir_in(".test-tmp").unwrap();
    let profile = ProfileId::new();
    let member = MemberId::new();
    let scope = ScopeId::new();
    let role = RoleId::new();
    let rel = RelOwnerId::from_bytes([3; 16]);
    let issuer = "https://context-fixture.test";
    let subject = "context-fixture-owner";
    let identity = VerifiedIdentity::from_verified_claims(issuer, subject);
    let catalog = PolicyCatalog::create(
        directory.path().join("profile.sqlite"),
        ProfileConfig {
            id: profile,
            owner: member,
            owner_identity: identity.clone(),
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
            .unwrap();
    };
    let phy_path = directory.path().join("private.phy");
    let phy = Phylactery::create(&phy_path).unwrap().owner_id();
    save(vec![
        PolicyChange::RegisterPhy {
            member,
            owner: PhyOwnerId::from_bytes(phy.as_bytes()),
        },
        PolicyChange::RegisterRel { owner: rel },
        PolicyChange::SetScope {
            scope,
            definition: ScopeDefinition {
                name: "Context project".into(),
                kind: ScopeKind::Project,
                rels: [rel].into(),
            },
        },
        PolicyChange::CreateRole {
            role,
            definition: RoleDefinition {
                name: "Use Context".into(),
                tier: 1,
                permissions: [Permission::Access, Permission::Recall].into(),
                scopes: [scope].into(),
            },
        },
        PolicyChange::AssignRole(Assignment {
            member,
            role,
            scope,
        }),
    ]);

    let keys = ProfileKeys::with_store(
        directory.path(),
        profile.as_bytes(),
        Arc::new(TestKeyStore::default()),
    )
    .unwrap();
    if mode != Storage::Plain {
        keys.provision(&RecoverySecret::generate().unwrap())
            .unwrap();
    }
    let signer = HostHandoffKey::from_bytes([9; 32]);
    let (entered, wait_for_entry) = sync_channel(0);
    let (resume, wait_for_resume) = sync_channel(0);
    let model = Arc::new(PausedContext {
        wait: Mutex::new(Some((entered, wait_for_resume))),
    });
    let runtime = ConfiguredRuntime::hosted(
        model.clone(),
        model,
        HostedInferenceIdentity::new(
            "test",
            "paused-context",
            "test",
            "unused-embedding",
            2,
            HostedEmbeddingInputSemantics::Shared,
            EmbeddingNormalization::L2,
        )
        .unwrap(),
    )
    .unwrap();
    let service = GovernedService::with_keys(
        directory.path().canonicalize().unwrap(),
        catalog.clone(),
        keys,
        HostHandoffKey::from_bytes([9; 32]),
    )
    .unwrap()
    .with_runtime(runtime);
    let owner = OwnerId::from_bytes(rel.as_bytes());
    match mode {
        Storage::Plain => service.create_plain_rel(owner).unwrap(),
        Storage::Managed => service.create_protected_rel(owner).unwrap(),
        Storage::Portable => {
            let source = service.directory.join("custody/context.rel");
            let passphrase = "portable Context fixture passphrase";
            let protection =
                reliquary_owner_session::PassphraseProtection::create(owner.as_bytes(), passphrase)
                    .unwrap();
            drop(
                reliquary_owner_session::RelWriter::create_passphrase_path(&source, &protection)
                    .unwrap(),
            );
            service
                .enroll_rel_in_custody(&source, Some(passphrase))
                .unwrap();
        }
    }
    service.mount_phylactery(phy, &phy_path).unwrap();
    let target = GovernedRelTarget { owner, scope };

    let standalone = service.admit_standalone(&identity).unwrap();
    assert!(
        service
            .begin_context(&standalone, target, "conversation", "turn")
            .is_err()
    );
    let private = CreateMemoryRequest {
        request_id: "standalone-governed-private-fixture".into(),
        title: "Private fixture note".into(),
        content: "This evidence belongs to the admitted private owner.".into(),
        category: "fact".into(),
        memory_type: "note".into(),
        created_at_ns: 42,
    };
    let operate = |operation| {
        service.operate_rel(
            &standalone,
            target,
            GovernedRelOperation::Standalone(operation),
            |value| value,
        )
    };
    let saved = operate(StandaloneOperation::Save {
        scope: StandaloneScope::Phy,
        request: private.clone(),
    })
    .unwrap();
    assert_eq!(saved["created"], true);
    let exact = |owner_id| StandaloneOperation::Exact {
        kind: MemoryContextFollowUp::Memory,
        reference: ContextSourceReference::Memory {
            owner_id,
            memory_id: saved["memory"]["id"].as_str().unwrap().into(),
            revision: 1,
            body_id: None,
            generation: None,
        },
    };
    assert!(
        operate(exact(phy))
            .unwrap()
            .to_string()
            .contains(&private.content)
    );
    assert_eq!(
        operate(exact(OwnerId::from_bytes([7; 16])))
            .unwrap_err()
            .kind(),
        ProductErrorKind::Unauthorized
    );

    let challenge = service.begin_host_handoff().unwrap();
    let proof = signer
        .sign_verified_identity(challenge, [8; 16], issuer.into(), subject.into())
        .unwrap();
    let hosted = service.exchange_host_handoff(proof).unwrap();
    let mut context = service
        .begin_context(&hosted, target, "conversation", "turn")
        .unwrap();
    assert!(
        !context
            .has_exact_tools(&service, |enabled| enabled)
            .unwrap()
    );
    assert!(
        context
            .exact(
                &service,
                MemoryContextFollowUp::Memory,
                "unconfirmed",
                |_| unreachable!()
            )
            .is_err()
    );
    let unprepared = MemoryDeliveryReceipt {
        stable_id: "unprepared".into(),
        payload_digest: [1; 32],
        confirmed_consumption: true,
    };
    assert!(
        context
            .resolve(&service, &unprepared, |_| unreachable!())
            .is_err()
    );
    let invalid_retained = MemoryDeliveryOperation {
        stable_id: unprepared.stable_id.clone(),
        payload_digest: unprepared.payload_digest,
        payload: vec![],
    };
    assert!(
        context
            .restore_confirmed(&service, &invalid_retained, &unprepared, |_| unreachable!())
            .is_err()
    );

    let source = b"protected Context source text";
    let operation = MemoryDeliveryOperation {
        stable_id: format!("agentic-use-{}", "e".repeat(64)),
        payload_digest: ring::digest::digest(&ring::digest::SHA256, source)
            .as_ref()
            .try_into()
            .unwrap(),
        payload: source.to_vec(),
    };
    let sealed = context.seal_delivery(&service, operation.clone()).unwrap();
    assert_eq!(
        service
            .directory
            .join(crate::governance_service::storage::CONTEXT_KEY_FILE)
            .is_file(),
        mode != Storage::Managed,
    );
    assert_eq!(sealed.stable_id, operation.stable_id);
    assert_eq!(sealed.payload_digest, operation.payload_digest);
    assert_eq!(
        context.seal_delivery(&service, operation.clone()).unwrap(),
        sealed
    );
    assert!(
        !sealed
            .payload
            .windows(source.len())
            .any(|part| part == source)
    );
    assert_eq!(
        context.open_delivery(&service, sealed.clone()).unwrap(),
        operation
    );
    let mut foreign_digest = sealed.clone();
    foreign_digest.payload_digest[0] ^= 1;
    assert!(context.open_delivery(&service, foreign_digest).is_err());
    let mut tampered = sealed.clone();
    *tampered.payload.last_mut().unwrap() ^= 1;
    assert!(context.open_delivery(&service, tampered).is_err());

    std::thread::scope(|threads| {
        let in_flight = threads.spawn(|| {
            service.operate_rel(
                &standalone,
                target,
                GovernedRelOperation::Standalone(StandaloneOperation::Context {
                    question: "Are there any relevant memories?".into(),
                    earlier: vec![],
                    unavailable_packages: 0,
                    request_time_ns: 42,
                    calendar_zone: "UTC".into(),
                }),
                |_| panic!("revoked Context reached the publication callback"),
            )
        });
        wait_for_entry
            .recv_timeout(Duration::from_secs(20))
            .unwrap();
        save(vec![PolicyChange::SetFineGrainedReads(true)]);
        resume.send(()).unwrap();
        let error = in_flight.join().unwrap().unwrap_err();
        assert!(matches!(
            error.kind(),
            ProductErrorKind::Unauthorized | ProductErrorKind::Revoked
        ));
    });
    assert!(context.open_delivery(&service, sealed).is_err());
    assert!(
        context
            .has_exact_tools(&service, |_| unreachable!())
            .is_err()
    );
    assert!(
        service
            .begin_context(&hosted, target, "conversation", "turn")
            .is_err()
    );
    assert!(
        service
            .authorized_recall_scope(&hosted, target, &[Permission::Recall])
            .is_ok()
    );
}
