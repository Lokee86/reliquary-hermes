use super::*;

use crate::{
    ConversationSubmissionId, EpisodeBoundary, FinalizeCapture, HandoffReceipt, HostCancelOutcome,
    HostCapabilityContract, HostConnection, HostOperation, HostOperationStatus,
    HostQueueGuarantees, HostReconcileStatus, ImportStage, LiveProcessingSelection,
    MemoryDeliveryOperation, MemoryDeliveryReceipt, RetrievalDeliveryOutcome, RetrievalMode,
    RetrievalRankedHit, RuntimeCapability, StageState, SubmissionId, TrustedHostAdapter,
};
use reliquary_owner_session::{
    model::MemoryTextField,
    observation::{
        ObservationBatch, ObservationCitation, ObservationDraft, ObservationId,
        ObservationOperation, ObservationPolicy, ObservationProfile, ObservationReceptor,
        ObservationReceptorKind, ObservationSource, ObservationStatus, ObservationTimeScope,
    },
};
use std::{
    collections::BTreeSet,
    path::PathBuf,
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    time::{Duration, Instant},
};

struct RecallSamples {
    started: Instant,
    finished: Instant,
    query_ns: Vec<u64>,
    ranked: Vec<RetrievalRankedHit>,
}

const SAMPLES: usize = 20;
const WAIT: Duration = Duration::from_secs(30);
const QUERY: &str = "quasar";
const DREAM_SOURCE: &str = "Cobalt forms require an amber stamp.";
const DREAM_CANDIDATE: &str = "An amber stamp is issued for Cobalt forms.";

struct FixtureDir(PathBuf);

impl Drop for FixtureDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct LocalEmbedding;

impl EmbeddingEndpoint for LocalEmbedding {
    fn model(&self) -> Option<&str> {
        Some("local-performance-embedding")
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
        mode: SwitchboardEmbeddingMode,
        inputs: &[String],
        _: usize,
    ) -> Result<Vec<Vec<f32>>, EmbeddingEndpointError> {
        self.embed(mode, inputs)
    }

    fn embed(
        &self,
        _: SwitchboardEmbeddingMode,
        inputs: &[String],
    ) -> Result<Vec<Vec<f32>>, EmbeddingEndpointError> {
        Ok(inputs
            .iter()
            .map(|input| {
                if input.to_ascii_lowercase().contains(QUERY) {
                    vec![1.0, 0.0]
                } else {
                    vec![0.0, 1.0]
                }
            })
            .collect())
    }
}

struct LocalWork {
    recall: Script,
    entered: Sender<Instant>,
    release: Mutex<Receiver<()>>,
    completed: Sender<Instant>,
    classifications: AtomicUsize,
}

impl GeneralEndpoint for LocalWork {
    fn model(&self) -> &str {
        self.recall.model()
    }

    fn complete_json(
        &self,
        prompt: &str,
        payload: &str,
        schema: &str,
        specification: &Value,
    ) -> Result<Value, GeneralEndpointError> {
        const TITLE: &str = "Cobalt form stamp";
        let answer = match schema {
            "insomnia_authority_disposition_ledger" => json!({
                "turns": {"dream-source": [{
                    "disposition": "retain", "authority_kind": "direct",
                    "category": "fact", "type": "project", "lifecycle": "current",
                    "proposition": DREAM_SOURCE, "authority_source_node_id": "",
                    "grounding_source_node_id": "", "reason": "direct source statement"
                }]},
                "evidence_requests": []
            }),
            "insomnia_memory_ownership" => json!({"ownership": {"g000": "project"}}),
            "insomnia_memory_wording" => json!({"candidates": [{
                "authority_kind": "direct", "category": "fact", "memory_type": "project",
                "temporal_status": "current", "ownership": "project", "title": TITLE,
                "content": DREAM_SOURCE, "source_node_id": "dream-source",
                "source_quote": DREAM_SOURCE, "authority_source": null,
                "grounding_source": null, "routing_mentions": []
            }]}),
            "insomnia_memory_entity_mentions" => {
                let input: Value = serde_json::from_str(payload).unwrap();
                let memories = input["memories"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|row| {
                        let key = row["memory_key"].as_str().unwrap().to_owned();
                        (key, json!({"entity_mentions": []}))
                    })
                    .collect::<serde_json::Map<_, _>>();
                json!({"memories": memories})
            }
            "dream_pair_classification" => {
                let pair: Value = serde_json::from_str(payload).unwrap();
                let contents = [pair["a"]["content"].as_str(), pair["b"]["content"].as_str()];
                assert!(contents.contains(&Some(DREAM_SOURCE)));
                if self.classifications.fetch_add(1, Ordering::Relaxed) == 0 {
                    self.entered.send(Instant::now()).unwrap();
                    self.release
                        .lock()
                        .unwrap()
                        .recv_timeout(WAIT)
                        .map_err(|_| {
                            GeneralEndpointError::Failure(
                                "timed out waiting for local recall".into(),
                            )
                        })?;
                    self.completed.send(Instant::now()).unwrap();
                }
                if contents.contains(&Some(DREAM_CANDIDATE)) {
                    json!({
                        "relation": "topical", "direction": "undirected",
                        "evidence": [
                            {"side": "a", "quote": pair["a"]["title"]},
                            {"side": "b", "quote": pair["b"]["title"]}
                        ]
                    })
                } else {
                    json!({"relation": "none", "direction": "none", "evidence": []})
                }
            }
            "dream_pair_verification" => json!({
                "relation_supported": "yes", "direction_supported": "yes",
                "evidence_supported": "yes"
            }),
            "decision_response" => {
                return self
                    .recall
                    .complete_json(prompt, payload, schema, specification);
            }
            _ => {
                return Err(GeneralEndpointError::InvalidResponse(
                    "unexpected local-work schema",
                ));
            }
        };
        Ok(answer)
    }
}

#[derive(Default)]
struct ConfirmedDelivery(Mutex<BTreeMap<String, MemoryDeliveryOperation>>);

impl TrustedHostAdapter for ConfirmedDelivery {
    fn configured_capabilities(&self) -> BTreeSet<RuntimeCapability> {
        [RuntimeCapability::MemoryDelivery].into()
    }

    fn connect(&self) -> Result<HostConnection, String> {
        let capability = RuntimeCapability::MemoryDelivery;
        Ok(HostConnection {
            capabilities: [(
                capability,
                HostCapabilityContract::pending_queue(self.queue_guarantees(capability)),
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
        Err("this fixture only confirms Memory delivery".into())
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
        assert!(
            self.0
                .lock()
                .unwrap()
                .insert(operation.stable_id.clone(), operation.clone())
                .is_none()
        );
        Ok(MemoryDeliveryReceipt {
            stable_id: operation.stable_id.clone(),
            payload_digest: operation.payload_digest,
            confirmed_consumption: true,
        })
    }

    fn memory_delivery_status(&self, id: &str) -> Result<MemoryDeliveryStatus, String> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .get(id)
            .map_or(MemoryDeliveryStatus::NotFound, |operation| {
                MemoryDeliveryStatus::Confirmed(operation.clone())
            }))
    }
}

fn seed_observation(path: &Path, memory: MemoryId) -> (ObservationId, ObservationCitation, String) {
    let mut writer = RelWriter::open_path_current(path).unwrap();
    let session = writer.read_session();
    let revision = session.current_memory(memory).unwrap();
    let crate::PayloadState::Available(body) = revision.payload else {
        panic!("fixture Memory body must be readable");
    };
    let citation = ObservationCitation {
        owner_id: writer.owner_id(),
        history_generation: session.management_read().history_generation,
        source: ObservationSource::Memory(memory.0),
        revision: revision.record.revision,
        body_id: revision.record.body_id.0,
        field: MemoryTextField::Content,
        start_byte: 0,
        end_byte: body.content.len() as u32,
    };
    let receipt = writer
        .publish_observation_batch(ObservationBatch {
            owner_id: citation.owner_id,
            history_generation: citation.history_generation,
            policy: ObservationPolicy {
                version: 1,
                general_route: [2; 32],
                decision_route: [3; 32],
            },
            input_fingerprint: [10; 32],
            operations: vec![ObservationOperation::Create {
                draft: ObservationDraft {
                    proposition: "Quasar packets require the outbound flag.".into(),
                    profile: ObservationProfile::Ordinary,
                    status: ObservationStatus::Observed,
                    time_scope: ObservationTimeScope::Current,
                    validity: None,
                    citations: vec![citation],
                    reviewed: Vec::new(),
                    receptors: [
                        ObservationReceptorKind::Support,
                        ObservationReceptorKind::Challenge,
                        ObservationReceptorKind::Qualification,
                        ObservationReceptorKind::Change,
                    ]
                    .into_iter()
                    .map(|kind| ObservationReceptor {
                        kind,
                        description: "Quasar packet flag".into(),
                        embedding_profile: [45; 32],
                        vector: vec![1.0],
                    })
                    .collect(),
                },
            }],
            progress: None,
        })
        .unwrap();
    (receipt.revisions[0].0, citation, body.content)
}

fn seed_live_dream(
    dir: &Path,
    instance: &Instance,
    owner: crate::OwnerId,
    runtime: &ConfiguredRuntime,
) -> String {
    let work = instance.workspace_management(owner).unwrap();
    let candidate = work
        .create_memory(
            "Cobalt stamp issuance".into(),
            DREAM_CANDIDATE.into(),
            "fact".into(),
            "project".into(),
            EARLY,
        )
        .unwrap();
    let mut queue = instance
        .open_conversation_queue(dir.join("queue"), owner)
        .unwrap();
    let conversation = "dream-unrelated";
    let submission = SubmissionId::new("dream-source").unwrap();
    instance
        .submit_conversation(
            &mut queue,
            conversation,
            submission.clone(),
            DREAM_SOURCE,
            0,
        )
        .unwrap();
    let revision = instance
        .conversation_revision(&queue, conversation)
        .unwrap();
    instance
        .finalize_conversation_submission(
            &mut queue,
            &ConversationSubmissionId::new(conversation, submission).unwrap(),
            revision,
            FinalizeCapture {
                branch_id: "main".into(),
                parent_node_id: None,
                committed_timestamp_ns: NOW,
                verified_principal_id: "context-fixture".into(),
            },
        )
        .unwrap();
    instance
        .finalize_conversation_episode(
            owner,
            conversation,
            "dream-source",
            "dream-source",
            EpisodeBoundary::Explicit,
            NOW + 1,
        )
        .unwrap();
    drop(queue);
    let extraction = instance
        .start_live_processing_stage(owner, runtime, None, 1, LiveProcessingSelection::Insomnia)
        .unwrap()
        .join()
        .unwrap();
    assert_eq!(extraction.insomnia.rel_memories, 1);
    assert_eq!(
        instance
            .live_stage_status(owner, None, ImportStage::Dream)
            .unwrap()
            .pending,
        1
    );
    instance.build_vectors(owner, runtime, 32).unwrap();
    candidate.id
}

#[test]
#[ignore = "opt-in local performance measurement using authored REL/PHY fixtures and in-process endpoints"]
fn local_performance_recall_during_dream() {
    let dir = FixtureDir(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(".test-tmp")
            .join(format!("recall-during-dream-{}", uuid::Uuid::new_v4())),
    );
    fs::create_dir_all(&dir.0).unwrap();
    let rel_path = dir.0.join("recall.rel");
    let phy_path = dir.0.join("recall.phy");
    let (rel, phy, first, _) = seed(&rel_path, &phy_path);
    let (observation, support, text) = seed_observation(&rel_path, first);
    let before_phy = fs::read(&phy_path).unwrap();
    let owner = rel.owner_id();
    let active = ActivePhyRecall::new(phy.owner_id());
    let (gateway, admission, instance) = mount(&rel, &phy);
    let (entered, at_classification) = mpsc::channel();
    let (resume, release) = mpsc::channel();
    let (completed, after_classification_wait) = mpsc::channel();
    let script = Arc::new(LocalWork {
        recall: Script {
            rel: owner.to_string(),
            rounds: Mutex::new(BTreeMap::new()),
        },
        entered,
        release: Mutex::new(release),
        completed,
        classifications: AtomicUsize::new(0),
    });
    let runtime = ConfiguredRuntime::hosted(
        script.clone(),
        Arc::new(LocalEmbedding),
        HostedInferenceIdentity::new(
            "test",
            "context-fixture",
            "test",
            "local-performance-embedding",
            2,
            HostedEmbeddingInputSemantics::Shared,
            EmbeddingNormalization::L2,
        )
        .unwrap(),
    )
    .unwrap();
    let candidate = seed_live_dream(&dir.0, &instance, owner, &runtime);
    let work = instance.workspace_management(owner).unwrap();
    let claim = work
        .inspect_observation(observation, None)
        .unwrap()
        .unwrap()
        .claim;
    let score = || work.memory(first).unwrap().freshness.unwrap();
    let first_id = work.memory(first).unwrap().id;
    let expected_memories = [
        (owner.to_string(), first_id.clone()),
        (phy.owner_id().to_string(), first_id),
    ]
    .into();
    let check = |preview: &crate::RetrievalPreview| {
        let found: BTreeSet<_> = preview
            .memories
            .iter()
            .map(|hit| (hit.owner_id.clone(), hit.memory_id.clone()))
            .collect();
        assert_eq!(found, expected_memories);
        assert_eq!(preview.observations.len(), 1);
        assert_eq!(preview.observations[0].claim.citation, claim.citation);
        assert_eq!(preview.observations[0].claim.support, vec![support]);
        assert_eq!(
            work.inspect_observation_evidence(observation, claim.citation.revision, support)
                .unwrap()
                .as_deref(),
            Some(text.as_str())
        );
        preview.ranked.clone()
    };
    let start = Instant::now();
    let samples = |condition: &str| {
        let started = Instant::now();
        let mut rows = Vec::with_capacity(SAMPLES);
        let mut ranked: Option<Vec<RetrievalRankedHit>> = None;
        for i in 0..SAMPLES {
            let begin = Instant::now();
            let session = instance
                .begin_scoped_retrieval(
                    Some(owner),
                    active.clone(),
                    &format!("{condition}-{i}"),
                    RetrievalMode::Inspect,
                )
                .unwrap();
            let result = instance
                .memory_query_limited(&session, QUERY, &runtime, 3)
                .unwrap();
            rows.push(begin.elapsed().as_nanos() as u64);
            let found = check(&result.preview.unwrap());
            if let Some(expected) = &ranked {
                assert_eq!(&found, expected);
            } else {
                ranked = Some(found);
            }
        }
        RecallSamples {
            started,
            finished: Instant::now(),
            query_ns: rows,
            ranked: ranked.unwrap(),
        }
    };
    let initial_score = score();
    let idle = samples("idle");
    assert_eq!(score(), initial_score);

    let run_dream = || {
        instance
            .start_live_processing_stage(owner, &runtime, None, 1, LiveProcessingSelection::Dream)
            .unwrap()
    };
    let dream_started = Instant::now();
    let job = run_dream();
    let entered = at_classification
        .recv_timeout(WAIT)
        .unwrap_or_else(|error| {
            panic!(
                "Dream must reach classification: {error}; status: {:?}",
                job.poll()
            )
        });
    let loaded = samples("active_dream");
    assert_eq!(idle.ranked, loaded.ranked);
    assert_eq!(score(), initial_score);

    let host = Arc::new(ConfirmedDelivery::default());
    let router = admission.connect_runtime_host(host.clone());
    let delivery = instance
        .begin_scoped_retrieval(
            Some(owner),
            active,
            "confirmed-local-recall",
            RetrievalMode::Deliver,
        )
        .unwrap();
    let result = instance
        .memory_query_limited(&delivery, QUERY, &runtime, 3)
        .unwrap();
    let prepared = result.prepared.unwrap();
    assert_eq!(
        check(&instance.preview_retrieval(&delivery, &prepared).unwrap()),
        idle.ranked
    );
    let delivery_started = Instant::now();
    assert_eq!(
        instance
            .deliver_retrieval_confirmed(&delivery, &prepared, &router)
            .unwrap(),
        RetrievalDeliveryOutcome::Confirmed {
            recorded_memory_use: true
        },
    );
    let delivery_ns = delivery_started.elapsed().as_nanos() as u64;
    let after_delivery = fs::metadata(&rel_path).unwrap().len();
    assert_eq!(
        instance
            .deliver_retrieval_confirmed(&delivery, &prepared, &router)
            .unwrap(),
        RetrievalDeliveryOutcome::Replay,
    );
    assert_eq!(fs::metadata(&rel_path).unwrap().len(), after_delivery);
    assert_eq!(host.0.lock().unwrap().len(), 1);
    assert_eq!(score(), initial_score + 1);
    let delivery_id = prepared.stable_id().to_owned();

    assert!(!job.is_finished());
    resume.send(()).unwrap();
    let released = after_classification_wait.recv_timeout(WAIT).unwrap();
    assert!(
        idle.finished <= entered
            && entered <= loaded.started
            && loaded.finished <= delivery_started
    );
    assert!(delivery_started + Duration::from_nanos(delivery_ns) <= released);
    let report = job.join().unwrap();
    let dream_finished = Instant::now();
    let stage = report.live_stages.last().unwrap();
    assert_eq!(stage.stage, ImportStage::Dream);
    assert_eq!(stage.state, StageState::Complete);
    assert_eq!((stage.completed, stage.pending, stage.failed), (1, 0, 0));
    let classifications = script.classifications.load(Ordering::Relaxed);
    assert!(classifications > 0);
    // The writer lease blocks detached file reads on Windows. A duplicate
    // Dream pass must leave the append extent unchanged.
    let before_retry = fs::metadata(&rel_path).unwrap().len();
    assert_eq!(
        run_dream()
            .join()
            .unwrap()
            .live_stages
            .last()
            .unwrap()
            .completed,
        1
    );
    assert_eq!(
        script.classifications.load(Ordering::Relaxed),
        classifications
    );
    assert_eq!(fs::metadata(&rel_path).unwrap().len(), before_retry);

    drop((delivery, work, instance, admission, gateway));
    let writer = RelWriter::open_path_current(&rel_path).unwrap();
    let session = writer.read_session();
    assert_eq!(
        session.accepted_external_use(&delivery_id).unwrap().sources,
        vec![FreshnessMemoryId(first.0)]
    );
    let mut sources = Vec::new();
    session.visit_live_outputs(None, |output| sources.extend(output.local));
    assert_eq!(sources.len(), 1);
    let read = session.management_read();
    let (pass, settled) = read.first_dream_pass(sources[0]).unwrap();
    assert!(settled);
    let decode = |value: &str| {
        assert_eq!(value.len(), 64);
        std::array::from_fn(|i| u8::from_str_radix(&value[2 * i..2 * i + 2], 16).unwrap())
    };
    let publication = decode(pass.strip_prefix("live-dream:").unwrap());
    assert!(writer.dream_batch_published(publication));
    assert!(writer.initial_dream_frontier_evaluated(pass));
    assert!(session.dream_pair_evaluated(sources[0], MemoryId(decode(&candidate))));
    drop(writer);
    assert_eq!(fs::read(&phy_path).unwrap(), before_phy);

    let offset = |point: Instant| (point - start).as_nanos() as u64;
    for (condition, samples) in [("idle", idle), ("active_dream", loaded)] {
        let overlap = condition == "active_dream";
        let row = json!({
            "lane": "ordinary_recall",
            "condition": condition,
            "samples": SAMPLES,
            "query_ns": samples.query_ns,
            "recall_started_ns": offset(samples.started),
            "recall_finished_ns": offset(samples.finished),
            "dream_started_ns": overlap.then(|| offset(dream_started)),
            "dream_finished_ns": overlap.then(|| offset(dream_finished)),
            "dream_classification_entered_ns": overlap.then(|| offset(entered)),
            "dream_classification_released_ns": overlap.then(|| offset(released)),
            "dream_classifications": overlap.then_some(classifications),
            "dream_overlap_phase": overlap.then_some("classification_wait"),
            "dream_commits": overlap.then_some(1),
            "confirmed_delivery_ns": overlap.then_some(delivery_ns),
            "freshness_awards": overlap.then_some(1),
            "memory_hits": 2,
            "observation_hits": 1,
            "citations_verified": true,
            "results_match": true,
        });
        println!("RELIQUARY_PERF {row}");
    }
}
