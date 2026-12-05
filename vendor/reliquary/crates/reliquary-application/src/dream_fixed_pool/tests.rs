use super::*;
use reliquary_dream::{DreamClassifier, DreamVerifier};
use reliquary_owner_session::model::{CompatibilityProfile, NodeRef};
use reliquary_switchboard::{GeneralEndpoint, GeneralEndpointError};
use reliquary_vector_store::{
    CompatibilityProbeReference, EmbeddingMode, VectorNormalization,
    profile::compatibility_profile_id,
};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

pub(crate) fn profile() -> CompatibilityProfile {
    let mut profile = CompatibilityProfile {
        id: CompatibilityProfileId([0; 32]),
        dimensions: 2,
        normalization: VectorNormalization::L2,
        probe_suite_version: 1,
        compatibility_policy_version: 2,
        references: [
            (EmbeddingMode::Query, vec![1.0, 0.0]),
            (EmbeddingMode::Query, vec![0.0, 1.0]),
            (EmbeddingMode::Document, vec![-1.0, 0.0]),
            (EmbeddingMode::Document, vec![0.0, -1.0]),
        ]
        .into_iter()
        .map(|(mode, vector)| CompatibilityProbeReference { mode, vector })
        .collect(),
    };
    profile.id = compatibility_profile_id(&profile);
    profile
}

#[derive(Clone, Default)]
pub(crate) struct Script {
    calls: Arc<[AtomicUsize; 2]>,
    pub(crate) supersede: bool,
}

impl Script {
    pub(crate) fn calls(&self) -> [usize; 2] {
        self.calls.each_ref().map(|v| v.load(Ordering::Relaxed))
    }
}

impl GeneralEndpoint for Script {
    fn model(&self) -> &str {
        "fixed-dream-restart-fixture"
    }

    fn complete_json(
        &self,
        _: &str,
        payload: &str,
        schema: &str,
        _: &Value,
    ) -> Result<Value, GeneralEndpointError> {
        if schema == "dream_pair_verification" {
            self.calls[1].fetch_add(1, Ordering::Relaxed);
            let verdict = if self.supersede { "yes" } else { "no" };
            return Ok(
                json!({"relation_supported":verdict,"direction_supported":verdict,"evidence_supported":verdict}),
            );
        }
        assert_eq!(schema, "dream_pair_classification");
        self.calls[0].fetch_add(1, Ordering::Relaxed);
        let input: Value = serde_json::from_str(payload).unwrap();
        let (relation, direction) = if self.supersede {
            (
                "supersedes",
                if input["a"]["title"] == "Replacement" {
                    "a_to_b"
                } else {
                    "b_to_a"
                },
            )
        } else {
            ("duplicate_of", "undirected")
        };
        Ok(
            json!({"relation":relation, "direction":direction,"evidence":[
                {"side":"a","quote":input["a"]["content"]},
                {"side":"b","quote":input["b"]["content"]},
            ]}),
        )
    }
}

pub(crate) fn evaluate_step(
    writer: &mut DreamOwnerWriter<'_>,
    run: &FixedDreamRun<'_>,
    ids: &[MemoryId],
    script: &Script,
) {
    let FixedDreamNext::Evaluate(work) =
        prepare_fixed_dream(writer, run, ids, &BTreeSet::new()).unwrap()
    else {
        panic!("expected one pending synthetic inference stage");
    };
    work.evaluate(
        &DreamClassifier::new(script.clone()),
        &DreamVerifier::new(script.clone()),
        8,
        || false,
        |id, rows| save_fixed_dream(writer, id, rows),
    )
    .unwrap()
    .unwrap();
}

pub(crate) fn publish_step(
    writer: &mut DreamOwnerWriter<'_>,
    run: &FixedDreamRun<'_>,
    ids: &[MemoryId],
) -> [u8; 32] {
    let excluded = BTreeSet::new();
    let FixedDreamNext::Publish { capture, .. } =
        prepare_fixed_dream(writer, run, ids, &excluded).unwrap()
    else {
        panic!("durably completed comparisons should go straight to publication");
    };
    assert!(publish_fixed_dream(writer, capture, &excluded, 100).unwrap());
    capture
}

#[test]
fn live_rel_and_phy_resume_the_verification_and_graph_receipts() {
    use reliquary_container::Container;
    use reliquary_memory_core::{MemoryDraft, MemoryStore};
    use reliquary_owner_session::{
        MemoryVectorRow, PhyWriter,
        model::{Branch, TurnInput},
    };
    use std::{fs, path::PathBuf};

    enum Owner {
        Rel(RelWriter),
        Phy(PhyWriter),
    }
    impl Owner {
        fn writer(&mut self) -> DreamOwnerWriter<'_> {
            match self {
                Owner::Rel(w) => DreamOwnerWriter::Rel(w),
                Owner::Phy(w) => DreamOwnerWriter::Phy(w),
            }
        }
    }
    for phy in [false, true] {
        let base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(".test-tmp");
        fs::create_dir_all(&base).unwrap();
        let path = base.join(format!("fixed-live-{}-{phy}.owner", std::process::id()));
        let _ = fs::remove_file(&path);
        let owner_id = [0x9b; 16];
        if phy {
            drop(PhyWriter::create_path(&path, owner_id).unwrap());
        } else {
            let mut rel = RelWriter::create_current_path(&path, owner_id).unwrap();
            rel.accept_turn_and_advance_branch(
                TurnInput {
                    id: "first".into(),
                    conversation_id: "chat".into(),
                    parent_id: None,
                    role: "user".into(),
                    principal_id: Some("fixture".into()),
                    timestamp_ns: 1,
                    content: "A rollout rule is established.".into(),
                    attachments: Vec::new(),
                    project_attachments: Vec::new(),
                },
                Branch {
                    id: "main".into(),
                    conversation_id: "chat".into(),
                    leaf_node_id: "first".into(),
                    canonical: true,
                },
            )
            .unwrap();
        }
        let mut container = Container::open_writer(&path).unwrap();
        let mut store = MemoryStore::open(&container).unwrap();
        let rows: Vec<_> = [
            ("Original", "Use the earlier rollout rule."),
            ("Replacement", "This replaces the earlier rollout rule."),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, (title, text))| {
            let time = i as i64 + 1;
            let record = store
                .publish_versioned_creation(
                    &mut container,
                    MemoryDraft {
                        title: title.into(),
                        content: text.into(),
                        mutation_id: title.into(),
                        category: "fact".into(),
                        memory_type: "semantic".into(),
                        authority_kind: "user".into(),
                        temporal_status: "current".into(),
                        scope: if phy { "user" } else { "project" }.into(),
                        lifecycle_state: if i == 0 { "knowledge" } else { "extracted" }.into(),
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
                        source_time_ns: Some(time),
                        temporal_inference: None,
                        created_at_ns: time,
                        updated_at_ns: time,
                    },
                    time,
                )
                .unwrap()
                .revision
                .record;
            MemoryVectorRow {
                memory_id: record.id,
                revision: record.revision,
                body_id: record.body_id,
                vector: vec![1.0, 0.0],
            }
        })
        .collect();
        container.sync().unwrap();
        drop(container);
        let open = || {
            if phy {
                Owner::Phy(PhyWriter::open_path_current(&path).unwrap())
            } else {
                Owner::Rel(RelWriter::open_path_current(&path).unwrap())
            }
        };
        let mut owner = open();
        let profile = match owner.writer() {
            DreamOwnerWriter::Rel(w) => {
                let id = w.publish_compatibility_profile(profile()).unwrap();
                w.publish_memory_vectors(id, &rows).unwrap();
                id
            }
            DreamOwnerWriter::Phy(w) => {
                let id = w.publish_compatibility_profile(profile()).unwrap();
                w.publish_memory_vectors(id, &rows).unwrap();
                id
            }
        };
        let script = Script {
            supersede: true,
            ..Default::default()
        };
        let old = rows[0].memory_id;
        let source = rows[1].memory_id;
        let run = FixedDreamRun {
            scope: FixedDreamRun::live_scope(owner_id, None, script.model(), [0; 32]),
            profile,
            model: script.model(),
            route_policy: [0; 32],
        };
        evaluate_step(&mut owner.writer(), &run, &[source], &script);
        assert_eq!(script.calls(), [1, 0]);
        drop(owner);
        let mut owner = open();
        evaluate_step(&mut owner.writer(), &run, &[source], &script);
        assert_eq!(script.calls(), [1, 1]);
        let capture = publish_step(&mut owner.writer(), &run, &[source]);
        drop(owner);
        let mut owner = open();
        assert_eq!(publish_step(&mut owner.writer(), &run, &[source]), capture);
        settle_fixed_dream(&mut owner.writer(), capture, 40).unwrap();
        drop(owner);
        let mut owner = open();
        let writer = owner.writer();
        let read = read(&writer).unwrap();
        assert!(read.fixed_dream_capture().is_none());
        assert!(read.first_dream_pass(source).unwrap().1);
        assert_eq!(
            read.memory_record(old, None).unwrap().superseded_by,
            Some(source)
        );
        let owner_view = view(&writer);
        assert_eq!(owner_view.graph_version(), 1);
        assert!(
            owner_view
                .graph_relation(
                    NodeRef::Memory(source.0),
                    NodeRef::Memory(old.0),
                    RelationKind::Supersedes
                )
                .is_some_and(|edge| edge.active)
        );
        assert_eq!(script.calls(), [1, 1]);
        drop(owner);
        fs::remove_file(path).unwrap();
    }
}
