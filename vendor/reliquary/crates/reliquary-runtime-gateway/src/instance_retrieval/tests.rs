use super::*;
use reliquary_application::{RetrievalAction, RetrievalConfig};
use reliquary_container::{Container, ReliquaryScope};
use reliquary_freshness_store::FreshnessStore;
use reliquary_memory_core::{MemoryDraft, MemoryStore};
use reliquary_switchboard::{DecisionEndpoint, DecisionEndpointError};
use serde_json::{Value, json};
use std::sync::Mutex;

struct Fixture {
    path: std::path::PathBuf,
    gateway: Gateway,
    owner: OwnerId,
}
impl Fixture {
    fn new() -> Self {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join(".test-tmp");
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join(format!("retrieval-{}.rel", Uuid::new_v4()));
        let raw = [133; 16];
        drop(RelWriter::create_path(&path, ReliquaryScope::Project, raw).unwrap());
        {
            let mut container = Container::open_writer(&path).unwrap();
            let mut memories = MemoryStore::open(&container).unwrap();
            let mut freshness = FreshnessStore::open(&container).unwrap();
            for (name, content, source_time_ns) in [
                ("one", "needle first exact body", 100),
                ("two", "other second exact body", 200),
            ] {
                let published = memories
                    .publish_versioned_creation(
                        &mut container,
                        MemoryDraft {
                            title: name.into(),
                            content: content.into(),
                            category: "fact".into(),
                            memory_type: "semantic".into(),
                            authority_kind: "user".into(),
                            temporal_status: "current".into(),
                            scope: "project".into(),
                            lifecycle_state: "accepted".into(),
                            archived: false,
                            parent_id: None,
                            superseded_by: None,
                            source_node_id: None,
                            content_source_conversation_id: None,
                            content_source_node_id: None,
                            grounding_source_conversation_id: None,
                            grounding_source_node_id: None,
                            source_episode_id: None,
                            source_ref: None,
                            source_time_ns: Some(source_time_ns),
                            temporal_inference: None,
                            mutation_id: format!("fixture-{name}"),
                            created_at_ns: 1,
                            updated_at_ns: 1,
                        },
                        1,
                    )
                    .unwrap();
                freshness
                    .create_birth(
                        &mut container,
                        FreshnessMemoryId(published.revision.record.id.0),
                        0,
                        false,
                    )
                    .unwrap();
            }
        }
        let gateway = Gateway::new();
        let owner = gateway
            .mount_writable_reliquary(
                &path,
                &GraphAdmission::for_replay(raw, [], [], [], [], []),
                [],
                [],
            )
            .unwrap();
        Self {
            path,
            gateway,
            owner,
        }
    }
    fn alice(&self) -> Instance {
        self.gateway.instance("alice", [self.owner], []).unwrap()
    }
}

struct Approve;
impl DecisionEndpoint for Approve {
    fn model(&self) -> &str {
        "fixture"
    }
    fn evaluate(&self, state: &Value, _: &Value) -> Result<Value, DecisionEndpointError> {
        Ok(
            json!({"version":1,"approved":state["candidates"].as_array().unwrap().iter().map(|m|m["memory"].clone()).collect::<Vec<_>>()}),
        )
    }
}
fn route() -> MemoryRetrievalRoute {
    MemoryRetrievalRoute(Arc::new(Approve))
}
fn connect(gateway: &Gateway, host: Arc<dyn TrustedHostAdapter>) -> CapabilityRouter {
    TrustedHostAdmission::new([])
        .install(gateway)
        .unwrap()
        .0
        .connect_runtime_host(host)
}

#[derive(Default)]
struct Host {
    operations: Mutex<HashMap<String, MemoryDeliveryOperation>>,
    pending: AtomicBool,
    forged: AtomicBool,
    rejected: AtomicBool,
    calls: std::sync::atomic::AtomicUsize,
    revoke: Mutex<Option<Arc<AtomicBool>>>,
}
impl TrustedHostAdapter for Host {
    fn configured_capabilities(&self) -> BTreeSet<RuntimeCapability> {
        [RuntimeCapability::MemoryDelivery].into()
    }
    fn connect(&self) -> Result<HostConnection, String> {
        Ok(HostConnection {
            capabilities: [(
                RuntimeCapability::MemoryDelivery,
                HostCapabilityContract::pending_queue(
                    self.queue_guarantees(RuntimeCapability::MemoryDelivery),
                ),
            )]
            .into(),
        })
    }
    fn queue_guarantees(&self, _: RuntimeCapability) -> HostQueueGuarantees {
        HostQueueGuarantees {
            durable_acceptance: true,
            stable_submission_ids: true,
            linearizable_cancel_dequeue: true,
            queryable_operation_status: true,
            idempotent_handoff: true,
        }
    }
    fn reconcile(&self, _: RuntimeCapability) -> Result<HostReconcileStatus, String> {
        Ok(HostReconcileStatus::NoOutstandingWork)
    }
    fn handoff(&self, _: RuntimeCapability, _: &HostOperation) -> Result<HandoffReceipt, String> {
        Err("not a conversation host".into())
    }
    fn status(&self, _: RuntimeCapability, _: &str) -> Result<HostOperationStatus, String> {
        Ok(HostOperationStatus::Unknown)
    }
    fn cancel(&self, _: RuntimeCapability, _: &str) -> Result<HostCancelOutcome, String> {
        Ok(HostCancelOutcome::Unknown)
    }
    fn deliver_memory(
        &self,
        operation: &MemoryDeliveryOperation,
    ) -> Result<MemoryDeliveryReceipt, String> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.operations
            .lock()
            .unwrap()
            .insert(operation.stable_id.clone(), operation.clone());
        if let Some(active) = self.revoke.lock().unwrap().as_ref() {
            active.store(false, Ordering::Release);
        }
        Ok(MemoryDeliveryReceipt {
            stable_id: operation.stable_id.clone(),
            payload_digest: if self.forged.load(Ordering::Relaxed) {
                [0; 32]
            } else {
                operation.payload_digest
            },
            confirmed_consumption: !self.pending.load(Ordering::Relaxed),
        })
    }
    fn memory_delivery_status(&self, id: &str) -> Result<MemoryDeliveryStatus, String> {
        if self.rejected.load(Ordering::Relaxed) {
            return Ok(MemoryDeliveryStatus::Rejected);
        }
        Ok(match self.operations.lock().unwrap().get(id) {
            Some(_) if self.pending.load(Ordering::Relaxed) => MemoryDeliveryStatus::Pending,
            Some(operation) => MemoryDeliveryStatus::Confirmed(operation.clone()),
            None => MemoryDeliveryStatus::NotFound,
        })
    }
}

#[test]
fn selected_dependency_delivery_recovers_without_project_credit() {
    let fixture = Fixture::new();
    let gateway = &fixture.gateway;
    gateway.quiesce_owner(fixture.owner).unwrap();
    let project = gateway.mount_reliquary_current(&fixture.path).unwrap();
    let private_path = fixture.path.with_extension("phy");
    let primary_path = fixture.path.with_extension("primary.rel");
    drop(PhyWriter::create_path(&private_path, [134; 16]).unwrap());
    drop(RelWriter::create_current_path(&primary_path, [135; 16]).unwrap());
    let private = gateway.mount_phylactery_current(&private_path).unwrap();
    let primary = gateway
        .mount_writable_reliquary_current(&primary_path)
        .unwrap();
    let agent = gateway
        .instance("agent", [primary, project], [private])
        .unwrap();
    agent
        .replace_rel_dependencies(primary, 0, vec![project.as_bytes()])
        .unwrap();
    let host = connect(gateway, Arc::new(Host::default()));
    let create_turn = |scope| {
        agent
            .begin_scoped_memory_retrieval_with_dependencies(
                primary,
                ActivePhyRecall::new(private),
                "project-turn",
                RetrievalMode::Deliver,
                scope,
            )
            .unwrap()
    };
    let scope = RelDependencyScope::Project(project);
    let turn = create_turn(scope);
    let prepared = agent
        .prepare_agentic_memory_delivery(
            &turn,
            &route(),
            RetrievalAction::Query("needle".into()),
            None,
            None,
        )
        .unwrap()
        .prepared
        .unwrap();
    let preview = agent
        .preview_agentic_memory_delivery(&turn, &prepared)
        .unwrap();
    assert_eq!(preview.memories.len(), 1);
    assert_eq!(preview.memories[0].owner_id, hex(&project.as_bytes()));
    assert!(!prepared.has_rel_memories());
    assert_eq!(
        agent
            .deliver_agentic_memory_confirmed(&turn, &prepared, &host)
            .unwrap(),
        RetrievalDeliveryOutcome::Confirmed {
            recorded_memory_use: false
        }
    );
    let recovered = create_turn(scope);
    assert!(
        !agent
            .recover_agentic_memory_delivery(&recovered, prepared.stable_id(), &host)
            .unwrap()
    );
    assert!(
        agent
            .recover_agentic_memory_delivery(
                &create_turn(RelDependencyScope::PrimaryOnly),
                prepared.stable_id(),
                &host
            )
            .is_err()
    );
    assert!(
        agent
            .with_reliquary(primary, |rel| rel
                .accepted_external_use(prepared.stable_id())
                .is_none())
            .unwrap()
    );
}

#[test]
fn passive_reads_and_preparation_never_credit_and_confirmed_retry_does_once() {
    let fixture = Fixture::new();
    let alice = fixture.alice();
    let turn = alice
        .begin_memory_retrieval_turn(fixture.owner, "turn-1")
        .unwrap();
    let route = route();
    let snapshot = alice.retrieval_snapshot(fixture.owner, None).unwrap();
    let rank = alice
        .rank_rel_memories(
            fixture.owner,
            "needle",
            None,
            None,
            RetrievalConfig::default(),
        )
        .unwrap();
    assert_eq!(rank.selected[0].body.content, "needle first exact body");
    let outcome = alice
        .prepare_agentic_memory_delivery(
            &turn,
            &route,
            RetrievalAction::Query("needle".into()),
            None,
            None,
        )
        .unwrap();
    assert_eq!(
        snapshot,
        alice.retrieval_snapshot(fixture.owner, None).unwrap()
    );
    let token = outcome.prepared.unwrap();
    let host = Arc::new(Host::default());
    host.pending.store(true, Ordering::Relaxed);
    let router = connect(&fixture.gateway, host.clone());
    assert!(
        alice
            .deliver_agentic_memory(&turn, &token, &router)
            .is_err()
    );
    assert_eq!(
        snapshot,
        alice.retrieval_snapshot(fixture.owner, None).unwrap()
    );
    host.pending.store(false, Ordering::Relaxed);
    assert!(
        alice
            .deliver_agentic_memory(&turn, &token, &router)
            .unwrap()
    );
    assert!(
        !alice
            .deliver_agentic_memory(&turn, &token, &router)
            .unwrap()
    );
    let operation = host
        .operations
        .lock()
        .unwrap()
        .values()
        .next()
        .unwrap()
        .clone();
    let manifest: Value = serde_json::from_slice(&operation.payload).unwrap();
    assert_eq!(
        manifest["memories"][0]["content"],
        "needle first exact body"
    );
    assert_eq!(manifest["memories"][0]["revision"], 1);
    assert!(manifest.get("temporal_filter").is_none());
    assert_eq!(host.calls.load(Ordering::Relaxed), 1);
    assert!(
        !alice
            .recover_agentic_memory_delivery(&turn, &operation.stable_id, &router)
            .unwrap()
    );
    let again = alice
        .prepare_agentic_memory_delivery(
            &turn,
            &route,
            RetrievalAction::Query("needle".into()),
            None,
            None,
        )
        .unwrap();
    assert!(again.prepared.is_none());
    assert_eq!(again.already_provided.len(), 1);
    let second = alice
        .prepare_agentic_memory_delivery(
            &turn,
            &route,
            RetrievalAction::Query("other".into()),
            None,
            None,
        )
        .unwrap()
        .prepared
        .unwrap();
    assert!(
        alice
            .deliver_agentic_memory(&turn, &second, &router)
            .unwrap()
    );
    assert_eq!(host.operations.lock().unwrap().len(), 2);
    assert!(
        !alice
            .recover_agentic_memory_delivery(&turn, &operation.stable_id, &router)
            .unwrap()
    );
    {
        let state = turn.state.lock().unwrap();
        let state = &state.turn;
        assert_eq!(state.query(), Some("other"));
        assert_eq!(state.searched().len(), 1);
        assert_eq!(state.selected().len(), 2);
    }
    let other = alice
        .prepare_agentic_memory_delivery(
            &turn,
            &route,
            RetrievalAction::Query("other".into()),
            None,
            None,
        )
        .unwrap();
    assert!(other.prepared.is_none());
    assert_eq!(other.already_provided.len(), 1);
    drop(alice);
    drop(router);
    let owner = fixture.owner;
    let path = fixture.path.clone();
    drop(fixture);
    let reopened = Gateway::new();
    reopened
        .mount_writable_reliquary(
            &path,
            &GraphAdmission::for_replay(owner.as_bytes(), [], [], [], [], []),
            [],
            [],
        )
        .unwrap();
    let alice = reopened.instance("alice", [owner], []).unwrap();
    let turn = alice.begin_memory_retrieval_turn(owner, "turn-1").unwrap();
    let router = connect(&reopened, host.clone());
    assert!(
        !alice
            .recover_agentic_memory_delivery(&turn, &operation.stable_id, &router)
            .unwrap()
    );
    assert_eq!(host.calls.load(Ordering::Relaxed), 2);
}

#[test]
fn owner_instance_and_registered_host_bindings_are_enforced() {
    assert!(
        MemoryRetrievalRoute::resolve(&ModelSwitchboardConfig::default(), None, None, None)
            .unwrap()
            .is_none()
    );
    let fixture = Fixture::new();
    let alice = fixture.alice();
    let turn = alice
        .begin_memory_retrieval_turn(fixture.owner, "turn")
        .unwrap();
    let route = route();
    let denied = fixture.gateway.instance("alice", [], []).unwrap();
    assert!(matches!(
        denied.begin_memory_retrieval_turn(fixture.owner, "denied"),
        Err(GatewayError::UnauthorizedRel { .. })
    ));
    let token = alice
        .prepare_agentic_memory_delivery(
            &turn,
            &route,
            RetrievalAction::Query("needle".into()),
            None,
            None,
        )
        .unwrap()
        .prepared
        .unwrap();
    let host = Arc::new(Host::default());
    let router = connect(&fixture.gateway, host.clone());
    let other = fixture.alice();
    assert!(
        other
            .deliver_agentic_memory(&turn, &token, &router)
            .is_err()
    );
    let another_turn = alice
        .begin_memory_retrieval_turn(fixture.owner, "turn")
        .unwrap();
    assert!(
        alice
            .deliver_agentic_memory(&another_turn, &token, &router)
            .is_err()
    );
    let unrelated = connect(&Gateway::new(), host.clone());
    assert!(
        alice
            .deliver_agentic_memory(&turn, &token, &unrelated)
            .is_err()
    );
    assert_eq!(host.calls.load(Ordering::Relaxed), 0);
    host.forged.store(true, Ordering::Relaxed);
    assert!(
        alice
            .deliver_agentic_memory(&turn, &token, &router)
            .is_err()
    );
    let operation = host
        .operations
        .lock()
        .unwrap()
        .values()
        .next()
        .unwrap()
        .clone();
    assert!(
        alice
            .with_writable_reliquary(fixture.owner, |rel| rel
                .accepted_external_use(&operation.stable_id)
                .is_none())
            .unwrap()
    );
    assert!(
        alice
            .deliver_agentic_memory(&turn, &token, &router)
            .unwrap()
    );
    assert_eq!(host.calls.load(Ordering::Relaxed), 1);
}

#[test]
fn authorization_is_rechecked_after_model_and_after_host_confirmation() {
    struct Revoke(Arc<AtomicBool>);
    impl DecisionEndpoint for Revoke {
        fn model(&self) -> &str {
            "revoke"
        }
        fn evaluate(
            &self,
            state: &Value,
            questions: &Value,
        ) -> Result<Value, DecisionEndpointError> {
            self.0.store(false, Ordering::Release);
            Approve.evaluate(state, questions)
        }
    }
    let fixture = Fixture::new();
    let token = "a".repeat(32);
    let (admission, _) = TrustedHostAdmission::new([HostCredentialBinding::new(
        "alice",
        &token,
        [fixture.owner],
        [],
    )])
    .install(&fixture.gateway)
    .unwrap();
    let alice = admission.authenticate(&token).unwrap();
    let turn = alice
        .begin_memory_retrieval_turn(fixture.owner, "model-revoke")
        .unwrap();
    let revoke_route =
        MemoryRetrievalRoute(Arc::new(Revoke(alice.credential_active.clone().unwrap())));
    assert!(matches!(
        alice.prepare_agentic_memory_delivery(
            &turn,
            &revoke_route,
            RetrievalAction::Query("needle".into()),
            None,
            None
        ),
        Err(GatewayError::CredentialRevoked)
    ));
    drop(alice);
    drop(admission);

    let token = "b".repeat(32);
    let (admission, _) = TrustedHostAdmission::new([HostCredentialBinding::new(
        "alice",
        &token,
        [fixture.owner],
        [],
    )])
    .install(&fixture.gateway)
    .unwrap();
    let alice = admission.authenticate(&token).unwrap();
    let turn = alice
        .begin_memory_retrieval_turn(fixture.owner, "host-revoke")
        .unwrap();
    let prepared = alice
        .prepare_agentic_memory_delivery(
            &turn,
            &route(),
            RetrievalAction::Query("needle".into()),
            None,
            None,
        )
        .unwrap()
        .prepared
        .unwrap();
    let host = Arc::new(Host::default());
    *host.revoke.lock().unwrap() = alice.credential_active.clone();
    let router = admission.connect_runtime_host(host.clone());
    assert!(matches!(
        alice.deliver_agentic_memory(&turn, &prepared, &router),
        Err(GatewayError::CredentialRevoked)
    ));
    let operation = host
        .operations
        .lock()
        .unwrap()
        .values()
        .next()
        .unwrap()
        .clone();
    let replacement = fixture.alice();
    assert!(
        replacement
            .with_writable_reliquary(fixture.owner, |rel| rel
                .accepted_external_use(&operation.stable_id)
                .is_none())
            .unwrap()
    );
    let path = fixture.path.clone();
    let owner = fixture.owner;
    drop(replacement);
    drop(alice);
    drop(admission);
    drop(router);
    drop(fixture);
    let reopened = Gateway::new();
    reopened
        .mount_writable_reliquary(
            &path,
            &GraphAdmission::for_replay(owner.as_bytes(), [], [], [], [], []),
            [],
            [],
        )
        .unwrap();
    let replacement = reopened.instance("alice", [owner], []).unwrap();
    let turn = replacement
        .begin_memory_retrieval_turn(owner, "host-revoke")
        .unwrap();
    let router = connect(&reopened, host.clone());
    assert!(
        replacement
            .recover_agentic_memory_delivery(&turn, &operation.stable_id, &router)
            .unwrap()
    );
    assert!(
        !replacement
            .recover_agentic_memory_delivery(&turn, &operation.stable_id, &router)
            .unwrap()
    );
    assert_eq!(host.calls.load(Ordering::Relaxed), 1);
}

#[test]
fn readonly_preparation_cannot_deliver_and_terminal_rejection_releases_turn() {
    let fixture = Fixture::new();
    let alice = fixture.alice();
    let turn = alice
        .begin_memory_retrieval_turn(fixture.owner, "turn")
        .unwrap();
    let host = Arc::new(Host::default());
    let router = connect(&fixture.gateway, host.clone());
    let prepared = alice
        .prepare_agentic_memory_delivery(
            &turn,
            &route(),
            RetrievalAction::Query("needle".into()),
            None,
            None,
        )
        .unwrap()
        .prepared
        .unwrap();
    host.rejected.store(true, Ordering::Relaxed);
    assert!(
        alice
            .deliver_agentic_memory(&turn, &prepared, &router)
            .is_err()
    );
    let next = alice
        .prepare_agentic_memory_delivery(
            &turn,
            &route(),
            RetrievalAction::Query("other".into()),
            None,
            None,
        )
        .unwrap();
    assert!(next.prepared.is_some());
    assert_eq!(host.calls.load(Ordering::Relaxed), 0);
    let path = fixture.path.clone();
    let owner = fixture.owner;
    drop(alice);
    drop(router);
    drop(fixture);
    let gateway = Gateway::new();
    gateway
        .mount_reliquary(
            &path,
            &GraphAdmission::for_replay(owner.as_bytes(), [], [], [], [], []),
            [],
            [],
        )
        .unwrap();
    let alice = gateway.instance("alice", [owner], []).unwrap();
    let turn = alice
        .begin_memory_retrieval_turn(owner, "read-only")
        .unwrap();
    assert_eq!(
        alice
            .rank_rel_memories(owner, "needle", None, None, RetrievalConfig::default())
            .unwrap()
            .selected
            .len(),
        1
    );
    let prepared = alice
        .prepare_agentic_memory_delivery(
            &turn,
            &route(),
            RetrievalAction::Query("needle".into()),
            None,
            None,
        )
        .unwrap()
        .prepared
        .unwrap();
    let router = connect(&gateway, host.clone());
    assert!(matches!(
        alice.deliver_agentic_memory(&turn, &prepared, &router),
        Err(GatewayError::WriterUnavailable)
    ));
    assert_eq!(host.calls.load(Ordering::Relaxed), 0);
}

#[path = "inspection_tests.rs"]
mod inspection_tests;
#[path = "observation_checks/tests.rs"]
mod observation_tests;

#[test]
fn temporal_manifest_recovery_restores_its_window_and_preserves_a_newer_frontier() {
    use reliquary_application::TemporalBasis;

    let fixture = Fixture::new();
    let alice = fixture.alice();
    let turn_id = "temporal-replay";
    let turn = alice
        .begin_memory_retrieval_turn(fixture.owner, turn_id)
        .unwrap();
    let filter = TemporalFilter::new(TemporalBasis::Source, 100, 101).unwrap();
    let snapshot = alice.retrieval_snapshot(fixture.owner, None).unwrap();
    let prepared = alice
        .evaluate_agentic_memory_with_filter(
            &turn,
            &route(),
            RetrievalAction::Query("needle".into()),
            Some(filter),
            || Ok(None),
        )
        .unwrap()
        .prepared
        .unwrap();
    let preview = alice
        .preview_agentic_memory_delivery(&turn, &prepared)
        .unwrap();
    assert_eq!(preview.temporal_filter, Some(filter));
    assert_eq!(
        preview.temporal_evidence.unwrap()[&preview.memories[0].memory_id],
        [TemporalEvidence::Source {
            source_time_ns: 100
        }]
    );
    assert_eq!(
        snapshot,
        alice.retrieval_snapshot(fixture.owner, None).unwrap()
    );
    let operation = MemoryDeliveryOperation {
        stable_id: prepared.use_id.clone(),
        payload_digest: prepared.digest,
        payload: prepared.payload.clone(),
    };
    let manifest: DeliveryManifest = serde_json::from_slice(&operation.payload).unwrap();
    assert_eq!(manifest.temporal_filter, Some(filter));

    let host = Arc::new(Host::default());
    let router = connect(&fixture.gateway, host.clone());
    host.deliver_memory(&operation).unwrap();
    let rebuilt = fixture.alice();
    let rebuilt_turn = rebuilt
        .begin_memory_retrieval_turn(fixture.owner, turn_id)
        .unwrap();
    let recover =
        || rebuilt.recover_agentic_memory_delivery(&rebuilt_turn, &operation.stable_id, &router);
    assert!(recover().unwrap());
    {
        let state = rebuilt_turn.state.lock().unwrap();
        assert_eq!(state.turn.query(), Some("needle"));
        assert_eq!(state.turn.temporal_filter(), Some(filter));
        assert_eq!(state.turn.selected().len(), 1);
    }

    let newer_filter = TemporalFilter::new(TemporalBasis::Source, 101, 200).unwrap();
    let newer = rebuilt
        .evaluate_agentic_memory_with_filter(
            &rebuilt_turn,
            &route(),
            RetrievalAction::Query("other".into()),
            Some(newer_filter),
            || Ok(None),
        )
        .unwrap();
    let preview = newer.preview.unwrap();
    assert_eq!(preview.temporal_filter, Some(newer_filter));
    assert!(preview.memories.is_empty());
    assert!(preview.temporal_evidence.unwrap().is_empty());
    assert!(!recover().unwrap());
    let state = rebuilt_turn.state.lock().unwrap();
    assert_eq!(state.turn.temporal_filter(), Some(newer_filter));
    assert_eq!(state.turn.query(), Some("other"));
    assert!(state.turn.searched().is_empty());
    assert_eq!(state.turn.selected().len(), 1);
    assert_eq!(host.calls.load(Ordering::Relaxed), 1);
}

#[test]
fn recovery_replays_a_legacy_manifest_without_a_temporal_field() {
    let fixture = Fixture::new();
    let alice = fixture.alice();
    let turn_id = "legacy-replay";
    let snapshot = alice.retrieval_snapshot(fixture.owner, None).unwrap();
    let record = &snapshot
        .memories
        .iter()
        .find(|memory| memory.revision.record.source_time_ns == Some(100))
        .unwrap()
        .revision
        .record;
    let owner_id = hex(&fixture.owner.as_bytes());
    let memory_id = hex(&record.id.0);
    let body_id = hex(&record.body_id.0);
    let accepted_turn = snapshot.rel_turn;
    let graph_version = snapshot.graph_version;
    assert!(snapshot.community.is_none());

    // This is the exact old field order and shape, independent of either current
    // serializer. The legacy operation had no temporal field, including no null.
    let payload = format!(
        concat!(
            r#"{{"principal":"alice","owner_id":"{}","turn_id":"{}","accepted_turn":{},"graph_version":{},"community_generation":null,"community_graph_version":null,"query":"needle","searched_ids":["{}"],"selected_ids":[],"memories":["#,
            r#"{{"owner_id":"{}","memory_id":"{}","revision":1,"body_id":"{}","title":"one","content":"needle first exact body"}}]}}"#
        ),
        owner_id, turn_id, accepted_turn, graph_version, memory_id, owner_id, memory_id, body_id,
    )
    .into_bytes();
    let payload_digest: [u8; 32] = Sha256::digest(&payload).into();
    let stable_key = Sha256::new()
        .chain_update(fixture.owner.as_bytes())
        .chain_update(5u64.to_le_bytes())
        .chain_update(b"alice")
        .chain_update((turn_id.len() as u64).to_le_bytes())
        .chain_update(turn_id.as_bytes())
        .chain_update(payload_digest)
        .finalize();
    let operation = MemoryDeliveryOperation {
        stable_id: format!("agentic-use-{}", hex(&stable_key)),
        payload_digest,
        payload,
    };
    let turn = alice
        .begin_memory_retrieval_turn(fixture.owner, turn_id)
        .unwrap();
    let prepared = alice
        .prepare_agentic_memory_delivery(
            &turn,
            &route(),
            RetrievalAction::Query("needle".into()),
            None,
            None,
        )
        .unwrap()
        .prepared
        .unwrap();
    assert_eq!(prepared.payload, operation.payload);
    assert_eq!(prepared.digest, operation.payload_digest);
    assert_eq!(prepared.stable_id(), operation.stable_id);

    let host = Arc::new(Host::default());
    let router = connect(&fixture.gateway, host.clone());
    host.deliver_memory(&operation).unwrap();
    let rebuilt = fixture.alice();
    let rebuilt_turn = rebuilt
        .begin_memory_retrieval_turn(fixture.owner, turn_id)
        .unwrap();
    assert!(
        rebuilt
            .recover_agentic_memory_delivery(&rebuilt_turn, &operation.stable_id, &router)
            .unwrap()
    );
    let state = rebuilt_turn.state.lock().unwrap();
    assert_eq!(state.turn.query(), Some("needle"));
    assert_eq!(state.turn.temporal_filter(), None);
    assert!(state.turn.searched().contains(&record.id));
    assert!(state.turn.selected().contains(&record.id));
}

#[test]
fn temporal_recovery_rejects_a_manifest_without_an_exact_memory_revision_and_body() {
    use reliquary_application::TemporalBasis;

    let fixture = Fixture::new();
    let alice = fixture.alice();
    let turn_id = "temporal-stale-replay";
    let turn = alice
        .begin_memory_retrieval_turn(fixture.owner, turn_id)
        .unwrap();
    let filter = TemporalFilter::new(TemporalBasis::Source, 100, 101).unwrap();
    let prepared = alice
        .evaluate_agentic_memory_with_filter(
            &turn,
            &route(),
            RetrievalAction::Query("needle".into()),
            Some(filter),
            || Ok(None),
        )
        .unwrap()
        .prepared
        .unwrap();
    let host = Arc::new(Host::default());
    let router = connect(&fixture.gateway, host.clone());
    let rebuilt = fixture.alice();
    let rebuilt_turn = rebuilt
        .begin_memory_retrieval_turn(fixture.owner, turn_id)
        .unwrap();
    let before = rebuilt.retrieval_snapshot(fixture.owner, None).unwrap();

    for wrong_revision in [true, false] {
        let mut manifest: DeliveryManifest = serde_json::from_slice(&prepared.payload).unwrap();
        let memory = &mut manifest.memories[0];
        if wrong_revision {
            memory.revision += 1;
        } else {
            memory.body_id = hex(&[0; 32]);
            memory.content = "different content".into();
        }
        let payload = serde_json::to_vec(&manifest).unwrap();
        let payload_digest: [u8; 32] = Sha256::digest(&payload).into();
        let stable_id = stable_memory_use_id(fixture.owner, "alice", turn_id, payload_digest);
        host.deliver_memory(&MemoryDeliveryOperation {
            stable_id: stable_id.clone(),
            payload_digest,
            payload,
        })
        .unwrap();
        assert!(matches!(
            rebuilt.recover_agentic_memory_delivery(&rebuilt_turn, &stable_id, &router),
            Err(GatewayError::StaleRetrieval)
        ));
    }
    assert_eq!(
        before,
        rebuilt.retrieval_snapshot(fixture.owner, None).unwrap()
    );
    let state = rebuilt_turn.state.lock().unwrap();
    assert_eq!(state.turn.query(), None);
    assert!(state.turn.selected().is_empty());
}

#[test]
fn scoped_recall_excludes_rewound_phy_memory_before_ranking() {
    use reliquary_application::native_import_source::{
        HermesCopiedMessage, HermesCopiedRole, HermesCopiedSnapshot, HermesCopyScope,
        HermesCopySourceChange, NativeImportPlan,
    };
    use reliquary_application::native_import_workflow::settle_native_import;
    use reliquary_owner_session::{
        model::{EpisodeId, MemorySourceRef},
        records::GroupedInsomniaCompletion,
    };

    let fixture = Fixture::new();
    let phy_path = fixture.path.with_extension("phy");
    let scope = HermesCopyScope::new("recall-fixture".into(), "chat".into()).unwrap();
    let sources = [
        (
            "kept",
            "Earlier needle preference",
            "I prefer a brief needle update.",
        ),
        (
            "rewound",
            "Needle target",
            "My needle target is the long version.",
        ),
    ];
    let plan = NativeImportPlan::from_hermes_copy(HermesCopiedSnapshot {
        scope: scope.clone(),
        branch_id: None,
        source_revision: None,
        messages: sources
            .iter()
            .enumerate()
            .map(|(index, (node, _, content))| HermesCopiedMessage {
                message_uid: (*node).into(),
                role: HermesCopiedRole::User,
                timestamp_ns: index as i64 + 1,
                content: (*content).into(),
                author: None,
            })
            .collect(),
    })
    .unwrap();
    let actor = fixture.alice();
    let staged = actor.stage_native_import(fixture.owner, plan).unwrap();
    let [episode] = staged.episode_ids.as_slice() else {
        panic!("both copied turns should be in one Episode");
    };
    let at = actor
        .native_import_status(fixture.owner, &staged.import_id)
        .unwrap()
        .unwrap()
        .started_at_ns;
    actor
        .with_rel_writer(fixture.owner, |writer| {
            let claim = writer
                .claim_native_import_episode(
                    &staged.import_id,
                    EpisodeId(*episode),
                    "recall-fixture",
                    at,
                    100,
                )
                .unwrap();
            writer
                .commit_native_import_completion_with_routed_receipts(
                    &staged.import_id,
                    claim.work.lease_token.unwrap(),
                    GroupedInsomniaCompletion {
                        episode_id: *episode,
                        attempt: claim.work.attempt_count,
                        started_at_ns: claim.started_at_ns,
                        completed_at_ns: at + 1,
                        transaction_time_ns: at + 1,
                        extractor_model: "fixture".into(),
                        extractor_version: "v1".into(),
                        rejected_count: 0,
                        memory_ids: vec![],
                        external_memory_refs: vec![],
                        global_version_start: writer.next_global_version().unwrap(),
                        bodies: vec![],
                        memory_records: vec![],
                        routing_metadata: vec![],
                        freshness_birth_turn: None,
                        freshness_policy_version: None,
                        freshness_birth_memory_ids: vec![],
                        retention: None,
                    },
                    at + 1,
                    &[],
                )
                .unwrap();
            settle_native_import(writer, &staged.import_id).unwrap();
            writer
                .complete_native_import(&staged.import_id, at + 2)
                .unwrap();
        })
        .unwrap();

    drop(PhyWriter::create_path(&phy_path, [134; 16]).unwrap());
    let [kept, rewound] = {
        let mut container = Container::open_writer(&phy_path).unwrap();
        let mut memories = MemoryStore::open(&container).unwrap();
        sources.map(|(node, title, content)| {
            memories
                .publish_versioned_creation(
                    &mut container,
                    MemoryDraft {
                        title: title.into(),
                        content: content.into(),
                        category: "fact".into(),
                        memory_type: "semantic".into(),
                        authority_kind: "direct".into(),
                        temporal_status: "current".into(),
                        scope: "user".into(),
                        lifecycle_state: "knowledge".into(),
                        archived: false,
                        parent_id: None,
                        superseded_by: None,
                        source_node_id: None,
                        content_source_conversation_id: None,
                        content_source_node_id: None,
                        grounding_source_conversation_id: None,
                        grounding_source_node_id: None,
                        source_episode_id: None,
                        source_ref: Some(MemorySourceRef {
                            owner_id: hex(&fixture.owner.as_bytes()),
                            principal_id: None,
                            source_episode_id: *episode,
                            source_node_id: node.into(),
                            content_source_conversation_id: None,
                            content_source_node_id: None,
                            grounding_source_conversation_id: None,
                            grounding_source_node_id: None,
                        }),
                        source_time_ns: None,
                        temporal_inference: None,
                        mutation_id: format!("retained-{node}"),
                        created_at_ns: 3,
                        updated_at_ns: 3,
                    },
                    3,
                )
                .unwrap()
                .revision
                .record
                .id
        })
    };
    let phy = fixture
        .gateway
        .mount_writable_phylactery_current(&phy_path)
        .unwrap();
    let instance = fixture
        .gateway
        .instance("alice", [fixture.owner], [phy])
        .unwrap();
    let active = ActivePhyRecall::new(phy);
    let start = |owner, id, mode| {
        instance
            .begin_scoped_memory_retrieval(owner, active.clone(), id, mode)
            .unwrap()
    };
    let query = |turn: &MemoryRetrievalTurn, limit| {
        instance
            .evaluate_agentic_memory_with_policy(
                turn,
                &route(),
                RetrievalAction::Query("needle target".into()),
                None,
                RetrievalConfig {
                    result_limit: limit,
                    ..RetrievalConfig::default()
                },
                || Ok(None),
            )
            .unwrap()
    };
    let before = query(
        &start(Some(fixture.owner), "before", RetrievalMode::Inspect),
        2,
    )
    .preview
    .unwrap();
    assert!(
        before
            .memories
            .iter()
            .any(|row| row.memory_id == hex(&rewound.0))
    );
    let prior = start(None, "prepared-before-rewind", RetrievalMode::Deliver);
    let prepared = query(&prior, 2).prepared.unwrap();

    instance
        .apply_hermes_copy_source_change(
            fixture.owner,
            &scope,
            staged.source_sha256,
            "rewind",
            HermesCopySourceChange::Rewind {
                last_surviving_message_uid: Some("kept".into()),
            },
        )
        .unwrap();

    let after = query(
        &start(Some(fixture.owner), "after", RetrievalMode::Inspect),
        2,
    )
    .preview
    .unwrap();
    let rel_id = hex(&fixture.owner.as_bytes());
    let phy_id = hex(&phy.as_bytes());
    assert_eq!(after.ranked.len(), 2);
    assert_eq!(after.memories.len(), 2);
    assert!(
        after
            .memories
            .iter()
            .any(|row| { row.owner_id == rel_id && row.content == "needle first exact body" })
    );
    assert!(
        after
            .memories
            .iter()
            .any(|row| { row.owner_id == phy_id && row.memory_id == hex(&kept.0) })
    );
    assert!(matches!(
        instance.preview_agentic_memory_delivery(&prior, &prepared),
        Err(GatewayError::StaleRetrieval)
    ));
}
