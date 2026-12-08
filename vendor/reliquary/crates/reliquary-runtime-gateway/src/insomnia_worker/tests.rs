use super::*;
use crate::{
    FinalizeCapture, GraphAdmission, MountedOwner, PhySession, PhyWriter, RelSession, RelWriter,
    SubmissionId,
};
use reliquary_application::{
    NativeInsomniaExtraction, extract_native_insomnia, prepare_routed_user_proofs,
    resolve_native_insomnia_evidence,
};
use reliquary_container::ReliquaryScope;
use reliquary_owner_session::model::{EpisodeBoundary, InsomniaEpisodeId, MemoryId};
use reliquary_owner_session::{MemoryRetentionStatus, RetainedMemory};
use serde_json::json;

struct Endpoint;

impl GeneralEndpoint for Endpoint {
    fn model(&self) -> &str {
        "v01-fixture"
    }

    fn complete_json(
        &self,
        _prompt: &str,
        payload: &str,
        schema_name: &str,
        _schema: &Value,
    ) -> Result<Value, GeneralEndpointError> {
        match schema_name {
            "insomnia_authority_disposition_ledger" => {
                let input: Value = serde_json::from_str(payload).unwrap();
                let episode = input.get("authoritative_episode").unwrap_or(&input);
                let explicit = episode["explicit_retention"]["source_node_id"] == "accepted";
                let evidence_available = payload.contains("read_only_archive_evidence");
                let requests = if evidence_available {
                    assert!(payload.contains("Private project notes are the designated records."));
                    json!([])
                } else {
                    json!([{"kind":"turn","conversation_id":"reference","node_id":"prior",
                        "start_node_id":"","end_node_id":"","query":"","limit":1}])
                };
                Ok(json!({"turns":{"accepted":[
                    {"disposition":"retain","authority_kind":"direct","category":"preference","type":"communication",
                    "lifecycle":"current","proposition":"The user prefers concise answers.",
                    "authority_source_node_id":"","grounding_source_node_id":"","reason":"direct assertion"},
                    {"disposition":"retain","authority_kind":if explicit {"retention"} else {"direct"},"category":"instruction","type":"project",
                    "lifecycle":"current","proposition":"Keep the project notes private.",
                    "authority_source_node_id":"","grounding_source_node_id":
                    if evidence_available { "prior" } else { "" },"reason":"durable project instruction"}
                ]},"evidence_requests":requests}))
            }
            "insomnia_memory_ownership" => {
                Ok(json!({"ownership":{"g000":"user","g001":"project"}}))
            }
            "insomnia_memory_wording" => {
                let input: Value = serde_json::from_str(payload).unwrap();
                let project_kind = input["synthesis_groups"][1]["authority_kind"]
                    .as_str()
                    .unwrap();
                Ok(json!({"candidates":[
                    {"authority_kind":"direct","category":"preference","memory_type":"communication","temporal_status":"current",
                    "ownership":"user","title":"Concise answers","content":"The user prefers concise answers.",
                    "source_node_id":"accepted","source_quote":"I prefer concise answers.","authority_source":null,
                    "grounding_source":null,"routing_mentions":[]},
                    {"authority_kind":project_kind,"category":"instruction","memory_type":"project","temporal_status":"current",
                    "ownership":"project","title":"Private project notes","content":"Keep the project notes private.",
                    "source_node_id":"accepted","source_quote":if project_kind == "retention" {
                        "Remember that the project notes must stay private."
                    } else { "Keep those project notes private." },"authority_source":null,
                    "grounding_source":{"conversation_id":"reference","node_id":"prior","quote":"Private project notes are the designated records."},"routing_mentions":[]}
                ]}))
            }
            _ => panic!("unexpected endpoint call {schema_name}"),
        }
    }
}

struct NoInference;

impl GeneralEndpoint for NoInference {
    fn model(&self) -> &str {
        panic!("retry must reuse the synced extraction checkpoint")
    }

    fn complete_json(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &Value,
    ) -> Result<Value, GeneralEndpointError> {
        panic!("retry must reuse the synced extraction checkpoint")
    }
}

#[test]
fn explicit_memory_native_reopens_and_reuses_phy_write_after_interruption() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(".test-tmp")
        .join(uuid::Uuid::new_v4().to_string());
    std::fs::create_dir_all(&root).unwrap();
    let rel_path = root.join("owner.rel");
    let phy_path = root.join("owner.phy");
    let rel_id = [81; 16];
    let phy_id = [82; 16];
    let rel_admission = GraphAdmission::for_replay(rel_id, [], [], [], [], []);
    let phy_admission = GraphAdmission::for_replay(phy_id, [], [], [], [], []);
    drop(RelWriter::create_path(&rel_path, ReliquaryScope::Project, rel_id).unwrap());
    drop(PhyWriter::create_path(&phy_path, phy_id).unwrap());

    let gateway = Gateway::new();
    let owner = gateway
        .mount_writable_reliquary(&rel_path, &rel_admission, [], [])
        .unwrap();
    let phy_owner = gateway
        .mount_writable_phylactery(&phy_path, &phy_admission, [])
        .unwrap();
    let instance = gateway.instance("alice", [owner], [phy_owner]).unwrap();
    let mut queue = instance
        .open_conversation_queue(&root.join("queue"), owner)
        .unwrap();
    for (conversation, node, text, timestamp) in [
        (
            "reference",
            "prior",
            "Private project notes are the designated records.",
            10,
        ),
        (
            "native",
            "accepted",
            "I prefer concise answers. Remember that the project notes must stay private.",
            20,
        ),
        (
            "withdrawn",
            "withdraw",
            "Remember that the build uses a local cache.",
            19,
        ),
    ] {
        let submission = SubmissionId::new(node).unwrap();
        let id = crate::ConversationSubmissionId::new(conversation, submission.clone()).unwrap();
        let revision = queue.conversation_revision(conversation);
        instance
            .submit_conversation(&mut queue, conversation, submission, text, revision)
            .unwrap();
        let revision = queue.conversation_revision(conversation);
        instance
            .finalize_conversation_submission(
                &mut queue,
                &id,
                revision,
                FinalizeCapture {
                    branch_id: "main".into(),
                    parent_node_id: None,
                    committed_timestamp_ns: i64::try_from(timestamp).unwrap(),
                    verified_principal_id: "alice".into(),
                },
            )
            .unwrap();
    }
    let binding = instance
        .prepare_memory_retention(owner, [22; 32], Some(phy_owner))
        .unwrap();
    for _ in 0..2 {
        instance
            .admit_native_memory_retention(owner, binding, "native", "main", "accepted")
            .unwrap();
    }
    assert!(
        instance
            .admit_native_memory_retention(owner, binding, "native", "other", "accepted")
            .is_err()
    );
    assert_eq!(
        instance
            .memory_retention_status(owner, binding.request_id, None)
            .unwrap(),
        Some(MemoryRetentionStatus::Queued)
    );
    let withdrawn = instance
        .prepare_memory_retention(owner, [21; 32], None)
        .unwrap();
    instance
        .admit_native_memory_retention(owner, withdrawn, "withdrawn", "main", "withdraw")
        .unwrap();
    instance
        .with_rel_writer(owner, |writer| writer.tombstone_conversation("withdrawn"))
        .unwrap()
        .unwrap();
    assert_eq!(
        instance
            .memory_retention_status(owner, withdrawn.request_id, None)
            .unwrap(),
        Some(MemoryRetentionStatus::Unavailable {
            reason: "source_unavailable"
        }),
    );
    let claim = instance
        .claim_next_insomnia_input(owner, "interrupted", 30, 100, 8)
        .unwrap()
        .unwrap();
    let episode = claim.episode.id;
    assert_eq!(claim.episode.boundary, EpisodeBoundary::CreateMemory);
    assert_eq!(claim.episode.end_node_id, "accepted");
    assert_eq!(
        claim.work.priority,
        reliquary_owner_session::model::InsomniaPriority::ImmediateLive
    );
    let extracted = extract_native_insomnia(
        SharedEndpoint(Arc::new(Endpoint)),
        &claim,
        Some(phy_id),
        |requests| {
            instance
                .with_writable_reliquary(owner, |rel| {
                    resolve_native_insomnia_evidence(rel, &claim, requests)
                })
                .unwrap()
        },
    )
    .unwrap();
    let checkpoint = extracted.checkpoint(&claim).unwrap();
    assert!(
        NativeInsomniaExtraction::reopen_checkpoint(&claim, Some([99; 16]), &checkpoint).is_err()
    );
    let mut active_claim = claim.clone();
    active_claim.work = instance
        .checkpoint_insomnia_claim(owner, &claim, 31, checkpoint)
        .unwrap();
    let prepared = instance
        .with_writable_reliquary(owner, |rel| extracted.prepare(rel, &claim))
        .unwrap()
        .unwrap();
    assert_eq!(prepared.user_memories().count(), 1);
    assert_eq!(prepared.project_memories().count(), 1);
    let untouched_phy = std::fs::metadata(&phy_path).unwrap().len();
    let no_phy_grant = gateway.instance("alice", [owner], []).unwrap();
    assert!(matches!(
        no_phy_grant.commit_routed_insomnia_claim(
            owner,
            phy_owner,
            &active_claim,
            &prepared,
            "v01-fixture",
            "v3-4",
            32
        ),
        Err(GatewayError::UnauthorizedPhy { .. })
    ));
    let wrong_principal = gateway.instance("bob", [owner], [phy_owner]).unwrap();
    assert!(matches!(
        wrong_principal.commit_routed_insomnia_claim(
            owner,
            phy_owner,
            &active_claim,
            &prepared,
            "v01-fixture",
            "v3-4",
            32
        ),
        Err(GatewayError::RoutedMemory(_))
    ));
    assert!(matches!(
        instance.commit_routed_insomnia_claim(
            owner,
            phy_owner,
            &active_claim,
            &prepared,
            "v01-fixture",
            "v3-4",
            130
        ),
        Err(GatewayError::OwnerSession(_))
    ));
    assert_eq!(std::fs::metadata(&phy_path).unwrap().len(), untouched_phy);
    let phy_memory = {
        let owners = gateway.owners.read().unwrap();
        let MountedOwner::PhyWriter(mount) = owners.get(&phy_owner).unwrap() else {
            panic!("missing PHY writer")
        };
        let mut writer = mount.write().unwrap();
        let mut proofs = instance
            .with_writable_reliquary(owner, |rel| {
                prepare_routed_user_proofs(rel, &writer, &prepared, "alice")
            })
            .unwrap()
            .unwrap();
        writer
            .publish_routed_user_memory(proofs.pop().unwrap())
            .unwrap()
            .0
            .record
            .id
    };

    // Simulate process interruption immediately after the durable PHY write.
    drop(no_phy_grant);
    drop(wrong_principal);
    drop(queue);
    drop(instance);
    drop(gateway);
    let rel = RelSession::open_path(&rel_path, &rel_admission, [], []).unwrap();
    assert!(
        rel.insomnia_receipt(InsomniaEpisodeId(episode.0), 1)
            .is_none()
    );
    drop(rel);

    let gateway = Gateway::new();
    let owner = gateway
        .mount_writable_reliquary(&rel_path, &rel_admission, [], [])
        .unwrap();
    let phy_owner = gateway
        .mount_writable_phylactery(&phy_path, &phy_admission, [])
        .unwrap();
    let instance = Arc::new(gateway.instance("alice", [owner], [phy_owner]).unwrap());
    let mut worker = gateway
        .start_insomnia_workers(
            instance.clone(),
            owner,
            Arc::new(NoInference),
            InsomniaWorkerConfig {
                destination_phy_owner: Some(phy_owner),
                idle_poll: Duration::from_millis(5),
                ..Default::default()
            },
        )
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !instance
        .with_writable_reliquary(owner, |rel| {
            rel.insomnia_receipt(InsomniaEpisodeId(episode.0), 2)
                .is_some()
        })
        .unwrap()
        && std::time::Instant::now() < deadline
    {
        thread::sleep(Duration::from_millis(5));
    }
    worker.stop().unwrap();
    drop(worker);
    drop(instance);
    drop(gateway);

    let rel = RelSession::open_path(&rel_path, &rel_admission, [], []).unwrap();
    let receipt = rel
        .insomnia_receipt(InsomniaEpisodeId(episode.0), 2)
        .unwrap();
    assert_eq!(
        rel.memory_retention_status(binding.request_id, "alice", Some("native")),
        Some(MemoryRetentionStatus::Saved {
            memory: RetainedMemory {
                owner: rel_id,
                id: receipt.memory_ids[0].0,
                revision: 1,
            }
        })
    );
    assert_eq!(receipt.memory_ids.len(), 1);
    assert_eq!(receipt.external_memory_refs.len(), 1);
    assert_eq!(receipt.external_memory_refs[0].memory_id.0, phy_memory.0);
    assert_eq!(
        receipt.external_memory_refs[0].owner_id,
        crate::hex(&phy_id)
    );
    let local = rel
        .memory_history(MemoryId(receipt.memory_ids[0].0))
        .unwrap()
        .unwrap();
    assert_eq!(
        local.revisions[0]
            .record
            .grounding_source_node_id
            .as_deref(),
        Some("prior")
    );
    let phy = PhySession::open_path(&phy_path, &phy_admission, []).unwrap();
    let history = phy.memory_history(phy_memory).unwrap().unwrap();
    assert_eq!(history.revisions.len(), 1);
    let record = &history.revisions[0].record;
    assert!(record.source_episode_id.is_none() && record.source_node_id.is_none());
    assert_eq!(
        record.source_ref.as_ref().unwrap().source_episode_id,
        episode.0
    );
    assert_eq!(record.source_time_ns, Some(20));
    drop(phy);
    drop(rel);
    std::fs::remove_file(rel_path).unwrap();
    std::fs::remove_file(phy_path).unwrap();
}

struct CopiedEndpoint {
    extract: bool,
}

impl GeneralEndpoint for CopiedEndpoint {
    fn model(&self) -> &str {
        Endpoint.model()
    }

    fn complete_json(
        &self,
        prompt: &str,
        payload: &str,
        schema_name: &str,
        schema: &Value,
    ) -> Result<Value, GeneralEndpointError> {
        assert!(self.extract, "resume must use the durable extraction");
        let mut answer = Endpoint.complete_json(prompt, payload, schema_name, schema)?;
        match schema_name {
            "insomnia_authority_disposition_ledger" => {
                assert!(payload.contains(r#""principal_id":"alice""#));
                let input: Value = serde_json::from_str(payload).unwrap();
                assert_eq!(input["explicit_retention"]["source_node_id"], "accepted");
                answer["turns"]["accepted"][0]["authority_kind"] = json!("retention");
                answer["turns"]["accepted"][1]["authority_kind"] = json!("direct");
                answer["evidence_requests"] = json!([]);
            }
            "insomnia_memory_wording" => {
                answer["candidates"][0]["authority_kind"] = json!("retention");
                answer["candidates"][0]["source_quote"] =
                    json!("Remember that I prefer concise answers.");
                answer["candidates"][1]["authority_kind"] = json!("direct");
                answer["candidates"][1]["source_quote"] =
                    json!("Keep those project notes private.");
                answer["candidates"][1]["grounding_source"] = Value::Null;
            }
            _ => {}
        }
        Ok(answer)
    }
}

#[test]
fn explicit_memory_copy_reopens_after_phy_write_and_requires_the_admitted_owner() {
    use crate::{HostCredentialBinding, InsomniaRunOptions, TrustedHostAdmission};
    use reliquary_application::native_import_source::{
        HermesCopiedAuthor, HermesCopiedMessage, HermesCopiedRole, HermesCopiedSnapshot,
        HermesCopyScope, NativeImportPlan,
    };
    use std::sync::atomic::AtomicBool;

    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(".test-tmp")
        .join(uuid::Uuid::new_v4().to_string());
    std::fs::create_dir_all(&root).unwrap();
    let rel_path = root.join("shared.rel");
    let alice_path = root.join("alice.phy");
    let bob_path = root.join("bob.phy");
    let rel_id = [83; 16];
    let alice_id = [84; 16];
    let bob_id = [85; 16];
    drop(RelWriter::create_path(&rel_path, ReliquaryScope::Project, rel_id).unwrap());
    drop(PhyWriter::create_path(&alice_path, alice_id).unwrap());
    drop(PhyWriter::create_path(&bob_path, bob_id).unwrap());
    let mount = || {
        let gateway = Gateway::new();
        let owner = gateway
            .mount_writable_reliquary(
                &rel_path,
                &GraphAdmission::for_replay(rel_id, [], [], [], [], []),
                [],
                [],
            )
            .unwrap();
        let alice = gateway
            .mount_writable_phylactery(
                &alice_path,
                &GraphAdmission::for_replay(alice_id, [], [], [], [], []),
                [],
            )
            .unwrap();
        let bob = gateway
            .mount_writable_phylactery(
                &bob_path,
                &GraphAdmission::for_replay(bob_id, [], [], [], [], []),
                [],
            )
            .unwrap();
        (gateway, owner, alice, bob)
    };

    let scope = HermesCopyScope::new("profile-alice".into(), "chat".into()).unwrap();
    let plan = |binding| {
        NativeImportPlan::from_hermes_copy(HermesCopiedSnapshot {
            scope: scope.clone(),
            branch_id: None,
            source_revision: None,
            messages: vec![
                HermesCopiedMessage {
                    message_uid: "accepted".into(),
                    role: HermesCopiedRole::User,
                    timestamp_ns: 20,
                    content:
                        "Remember that I prefer concise answers. Keep those project notes private."
                            .into(),
                    author: Some(HermesCopiedAuthor {
                        id: Some("alice".into()),
                        is_bot: Some(false),
                    }),
                },
                HermesCopiedMessage {
                    message_uid: "after".into(),
                    role: HermesCopiedRole::Assistant,
                    timestamp_ns: 21,
                    content: "I will keep that in mind.".into(),
                    author: None,
                },
            ],
        })
        .unwrap()
        .bind_hermes_live_source(alice_id, Some("accepted".into()))
        .unwrap()
        .bind_memory_retention(binding, "accepted".into())
        .unwrap()
    };

    let (gateway, owner, alice, bob) = mount();
    let token = "copied-automatic-phy-test-worker";
    let (admission, control) =
        TrustedHostAdmission::new([HostCredentialBinding::new("alice", token, [owner], [alice])])
            .install(&gateway)
            .unwrap();
    let actor = admission.authenticate(token).unwrap();
    let binding = actor
        .prepare_memory_retention(owner, [23; 32], Some(alice))
        .unwrap();
    let hold_view_only = gateway.instance("alice", [owner], []).unwrap();
    assert!(matches!(
        hold_view_only.stage_native_import(owner, plan(binding)),
        Err(GatewayError::UnauthorizedPhy { .. })
    ));
    drop(hold_view_only);
    let staged = actor.stage_native_import(owner, plan(binding)).unwrap();
    assert_eq!(staged.episode_ids.len(), 2);
    assert_eq!(
        actor
            .memory_retention_status(owner, binding.request_id, None)
            .unwrap(),
        Some(MemoryRetentionStatus::Queued)
    );
    actor
        .with_writable_reliquary(owner, |rel| {
            let first = rel
                .episode(reliquary_owner_session::model::EpisodeId(
                    staged.episode_ids[0],
                ))
                .unwrap();
            let next = rel
                .episode(reliquary_owner_session::model::EpisodeId(
                    staged.episode_ids[1],
                ))
                .unwrap();
            assert_eq!(first.boundary, EpisodeBoundary::CreateMemory);
            assert_eq!(first.end_node_id, "accepted");
            assert_eq!(next.boundary, EpisodeBoundary::ImportEnd);
            assert_eq!(next.start_node_id, "after");
        })
        .unwrap();
    let id = staged.import_id.as_str();
    let episode = reliquary_owner_session::model::EpisodeId(staged.episode_ids[0]);
    let claim = actor
        .with_rel_writer(owner, |writer| {
            writer.claim_native_import_episode(id, episode, "interrupted", 30, 100)
        })
        .unwrap()
        .unwrap();
    assert_eq!(claim.turns[0].principal_id.as_deref(), Some("alice"));

    let extraction = extract_native_insomnia(
        SharedEndpoint(Arc::new(CopiedEndpoint { extract: true })),
        &claim,
        Some(alice_id),
        |_| panic!("the copied fixture requires no extra evidence"),
    )
    .unwrap();
    let checkpoint = extraction.checkpoint(&claim).unwrap();
    let prepared = actor
        .with_writable_reliquary(owner, |rel| extraction.prepare(rel, &claim))
        .unwrap()
        .unwrap();
    let mut claim = claim;
    claim.work = actor
        .with_rel_writer(owner, |writer| {
            writer.checkpoint_native_import_claim(id, &claim, 31, checkpoint)
        })
        .unwrap()
        .unwrap();

    control.revoke(token).unwrap();
    assert!(matches!(
        actor.commit_scoped_routed_insomnia_claim(
            owner,
            alice,
            &claim,
            &prepared,
            Endpoint.model(),
            "v3-4",
            || 32,
            Some(id),
        ),
        Err(GatewayError::CredentialRevoked)
    ));
    let alice_actor = gateway.instance("alice", [owner], [alice]).unwrap();
    let memory = alice_actor
        .with_entity_phy_writer(alice, |phy| {
            let mut proofs = alice_actor
                .with_writable_reliquary(owner, |rel| {
                    prepare_routed_user_proofs(rel, phy, &prepared, "alice")
                })
                .unwrap()
                .unwrap();
            phy.publish_routed_user_memory(proofs.pop().unwrap())
                .unwrap()
                .0
                .record
                .id
        })
        .unwrap();
    drop(alice_actor);
    drop(actor);
    drop(admission);
    drop(gateway);

    let (gateway, owner, alice, bob_after_restart) = mount();
    assert_eq!(bob, bob_after_restart);
    let other = gateway.instance("bob", [owner], [bob]).unwrap();
    assert_eq!(
        other
            .memory_retention_status(owner, binding.request_id, None)
            .unwrap(),
        Some(MemoryRetentionStatus::Unavailable {
            reason: "source_unavailable"
        })
    );
    let endpoint = Arc::new(CopiedEndpoint { extract: false });
    let options = |destination| InsomniaRunOptions {
        import_id: Some(id.to_owned()),
        destination,
        max_episodes: 1,
        lease_duration_ns: 120_000_000_000,
        live_selection: Default::default(),
        import_target: reliquary_application::processing_plan::ImportProcessingTarget::Ready,
    };
    let stop = AtomicBool::new(false);
    assert!(
        other
            .drain_insomnia(owner, endpoint.clone(), None, &options(Some(bob)), &stop)
            .is_err()
    );
    assert!(
        other
            .drain_insomnia(owner, endpoint.clone(), None, &options(None), &stop)
            .is_err()
    );
    let actor = gateway.instance("alice", [owner], [alice]).unwrap();
    let replay = actor.stage_native_import(owner, plan(binding)).unwrap();
    assert_eq!(replay.episode_ids, staged.episode_ids);
    assert_eq!(
        actor
            .memory_retention_status(owner, binding.request_id, None)
            .unwrap(),
        Some(MemoryRetentionStatus::Queued)
    );
    let progress = actor
        .drain_insomnia(owner, endpoint, None, &options(Some(alice)), &stop)
        .unwrap();
    assert_eq!(
        (
            progress.complete,
            progress.rel_memories,
            progress.phy_memories
        ),
        (1, 1, 1)
    );
    assert_eq!(
        actor
            .memory_retention_status(owner, binding.request_id, None)
            .unwrap(),
        Some(MemoryRetentionStatus::Saved {
            memory: RetainedMemory {
                owner: alice_id,
                id: memory.0,
                revision: 1,
            }
        })
    );
    drop(actor);
    drop(other);
    drop(gateway);
    let alice = PhySession::open_path(
        &alice_path,
        &GraphAdmission::for_replay(alice_id, [], [], [], [], []),
        [],
    )
    .unwrap();
    let bob = PhySession::open_path(
        &bob_path,
        &GraphAdmission::for_replay(bob_id, [], [], [], [], []),
        [],
    )
    .unwrap();
    let routed = alice.memory_history(memory).unwrap().unwrap();
    assert_eq!(routed.revisions.len(), 1);
    assert_eq!(
        routed.revisions[0]
            .record
            .source_ref
            .as_ref()
            .unwrap()
            .principal_id
            .as_deref(),
        Some("alice")
    );
    assert!(bob.memory_history(memory).unwrap().is_none());
}

#[test]
fn explicit_memory_copy_without_grounded_evidence_stays_unresolved() {
    use crate::InsomniaRunOptions;
    use reliquary_application::native_import_source::{
        HermesCopiedAuthor, HermesCopiedMessage, HermesCopiedRole, HermesCopiedSnapshot,
        HermesCopyScope, NativeImportPlan,
    };

    struct Unresolved;
    impl GeneralEndpoint for Unresolved {
        fn model(&self) -> &str {
            "unresolved-retention"
        }
        fn complete_json(
            &self,
            _: &str,
            payload: &str,
            schema_name: &str,
            _: &Value,
        ) -> Result<Value, GeneralEndpointError> {
            assert_eq!(schema_name, "insomnia_authority_disposition_ledger");
            let input: Value = serde_json::from_str(payload).unwrap();
            assert_eq!(input["explicit_retention"]["source_node_id"], "accepted");
            Ok(
                json!({"turns":{"accepted":[{"disposition":"omit","authority_kind":"none",
                "category":"none","type":"none","lifecycle":"none","proposition":"",
                "authority_source_node_id":"","grounding_source_node_id":"",
                "reason":"No identified referent"}]}, "evidence_requests":[]}),
            )
        }
    }

    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(".test-tmp")
        .join(uuid::Uuid::new_v4().to_string());
    std::fs::create_dir_all(&root).unwrap();
    let rel_path = root.join("request.rel");
    let rel_id = [87; 16];
    drop(RelWriter::create_path(&rel_path, ReliquaryScope::Project, rel_id).unwrap());
    let gateway = Gateway::new();
    let owner = gateway
        .mount_writable_reliquary(
            &rel_path,
            &GraphAdmission::for_replay(rel_id, [], [], [], [], []),
            [],
            [],
        )
        .unwrap();
    let actor = gateway.instance("alice", [owner], []).unwrap();
    let binding = actor
        .prepare_memory_retention(owner, [24; 32], None)
        .unwrap();
    let scope = HermesCopyScope::new("profile-alice".into(), "chat".into()).unwrap();
    let plan = NativeImportPlan::from_hermes_copy(HermesCopiedSnapshot {
        scope: scope.clone(),
        branch_id: None,
        source_revision: None,
        messages: vec![HermesCopiedMessage {
            message_uid: "accepted".into(),
            role: HermesCopiedRole::User,
            timestamp_ns: 20,
            content: "Remember that.".into(),
            author: Some(HermesCopiedAuthor {
                id: Some("alice".into()),
                is_bot: Some(false),
            }),
        }],
    })
    .unwrap()
    .bind_memory_retention(binding, "accepted".into())
    .unwrap();
    let staged = actor.stage_native_import(owner, plan).unwrap();
    let status = || {
        actor
            .memory_retention_status(owner, binding.request_id, None)
            .unwrap()
    };
    assert_eq!(status(), Some(MemoryRetentionStatus::Queued));
    let completed = actor
        .drain_insomnia(
            owner,
            Arc::new(Unresolved),
            None,
            &InsomniaRunOptions {
                import_id: Some(staged.import_id),
                max_episodes: 1,
                destination: None,
                lease_duration_ns: 120_000_000_000,
                live_selection: Default::default(),
                import_target:
                    reliquary_application::processing_plan::ImportProcessingTarget::Ready,
            },
            &AtomicBool::new(false),
        )
        .unwrap();
    assert_eq!((completed.complete, completed.rel_memories), (1, 0));
    assert_eq!(status(), Some(MemoryRetentionStatus::Unresolved));
    drop(actor);
    drop(gateway);
    std::fs::remove_file(rel_path).unwrap();
}

#[test]
fn insomnia_workers_acquire_owner_lease_and_block_quiescence_until_stopped() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(".test-tmp")
        .join(uuid::Uuid::new_v4().to_string());
    std::fs::create_dir_all(&root).unwrap();
    let rel_path = root.join("lease.rel");
    let owner_bytes = [55; 16];
    drop(RelWriter::create_current_path(&rel_path, owner_bytes).unwrap());
    let gateway = Gateway::new();
    let owner = gateway
        .mount_writable_reliquary(
            &rel_path,
            &GraphAdmission::for_replay(owner_bytes, [], [], [], [], []),
            [],
            [],
        )
        .unwrap();
    let actor = Arc::new(gateway.instance("operator", [owner], []).unwrap());

    struct IdleEndpoint;
    impl GeneralEndpoint for IdleEndpoint {
        fn model(&self) -> &str {
            "idle-fixture"
        }
        fn complete_json(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &Value,
        ) -> Result<Value, GeneralEndpointError> {
            Ok(json!({}))
        }
    }

    let config = InsomniaWorkerConfig {
        workers: 1,
        idle_poll: Duration::from_secs(30),
        ..InsomniaWorkerConfig::default()
    };
    let mut handle = gateway
        .start_insomnia_workers(
            Arc::clone(&actor),
            owner,
            Arc::new(IdleEndpoint),
            config.clone(),
        )
        .unwrap();
    // Duplicate worker pool and owner quiescence must both be rejected while running.
    assert!(
        gateway
            .start_insomnia_workers(Arc::clone(&actor), owner, Arc::new(IdleEndpoint), config)
            .is_err()
    );
    assert!(gateway.quiesce_owner(owner).is_err());

    // Stop must wake the idle condvar promptly (well below the 30s idle_poll) and release the lease.
    let started = std::time::Instant::now();
    handle.stop().unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "stop stalled for {:?}",
        started.elapsed()
    );
    assert!(gateway.quiesce_owner(owner).is_ok());
    drop(actor);
    drop(gateway);
    let _ = std::fs::remove_dir_all(&root);
}
