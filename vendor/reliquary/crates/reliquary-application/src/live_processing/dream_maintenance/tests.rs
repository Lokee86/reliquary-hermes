use super::*;
use reliquary_container::Container;
use reliquary_memory_core::{MemoryDraft, MemoryStore};
use reliquary_owner_session::{GraphAdmission, MemoryVectorRow, RelWriter};
use reliquary_switchboard::GeneralEndpointError;
use reliquary_vector_store::{
    CompatibilityProbeReference, CompatibilityProfile, EmbeddingMode, VectorNormalization,
    profile::compatibility_profile_id,
};
use serde_json::{Value, json};
use std::{
    fs,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering},
    },
};

const DAY: i64 = INTERVAL_NS / 30;
const OWNER: [u8; 16] = [87; 16];
const RULE: &str = "Production handbook entry Q91 requires storing operational request records in the protected retention vault.";
const WAIVER: &str = "Under the Q91 investigation waiver, production trials approved by compliance may leave the locked retention vault empty.";
static NEXT: AtomicU32 = AtomicU32::new(0);

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(".test-tmp");
        fs::create_dir_all(&root).unwrap();
        Self(root.join(format!(
            "dream-maintenance-{}-{}.rel",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        )))
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

#[derive(Clone, Default)]
struct Scripted(Arc<Mutex<Vec<bool>>>);
impl GeneralEndpoint for Scripted {
    fn model(&self) -> &str {
        "synthetic-dream"
    }

    fn complete_json(
        &self,
        _: &str,
        request: &str,
        schema: &str,
        _: &Value,
    ) -> Result<Value, GeneralEndpointError> {
        assert_eq!(schema, "dream_pair_classification");
        let request: Value = serde_json::from_str(request).unwrap();
        let a = request["a"]["title"].as_str().unwrap();
        let b = request["b"]["title"].as_str().unwrap();
        let waiver = (a == "waiver" && b == "rule") || (b == "waiver" && a == "rule");
        self.0.lock().unwrap().push(waiver);
        Ok(if waiver {
            json!({
                "relation":"factual",
                "direction": if a == "waiver" { "a_to_b" } else { "b_to_a" },
                "evidence": [
                    {"side":"a","quote":request["a"]["content"]},
                    {"side":"b","quote":request["b"]["content"]},
                ]
            })
        } else {
            json!({"relation":"none","direction":"none","evidence":[]})
        })
    }
}

fn fixture(
    lookalikes: usize,
    include_q91: bool,
) -> (Temp, RelWriter, CompatibilityProfileId, Vec<MemoryId>) {
    let path = Temp::new();
    drop(RelWriter::create_current_path(&path.0, OWNER).unwrap());
    let mut container = Container::open_writer(&path.0).unwrap();
    let mut memories = MemoryStore::open(&container).unwrap();
    let mut rows = Vec::new();
    for index in 0..lookalikes + if include_q91 { 2 } else { 0 } {
        let (title, text, vector) = if index == lookalikes {
            ("rule".into(), RULE.into(), vec![1.0, 0.0])
        } else if index == lookalikes + 1 {
            ("waiver".into(), WAIVER.into(), vec![0.8, 0.6])
        } else {
            (
                format!("sandbox {index}"),
                format!(
                    "Policy unit 0. Training simulation {index} uses the production handbook mock-up, a protected locked retention vault, operational request records, and trials approved for investigation. Sandbox scope only."
                ),
                vec![0.9_f32.sqrt(), 0.1_f32.sqrt()],
            )
        };
        let at = (index as i64 + 1) * DAY;
        let record = memories
            .publish(
                &mut container,
                None,
                0,
                MemoryDraft {
                    title: title.clone(),
                    content: text,
                    category: "fact".into(),
                    memory_type: "project".into(),
                    authority_kind: "direct".into(),
                    temporal_status: "current".into(),
                    scope: "project".into(),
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
                    source_ref: None,
                    source_time_ns: Some(at),
                    temporal_inference: None,
                    mutation_id: title,
                    created_at_ns: at,
                    updated_at_ns: at,
                },
            )
            .unwrap()
            .revision
            .record;
        rows.push(MemoryVectorRow {
            memory_id: record.id,
            revision: record.revision,
            body_id: record.body_id,
            vector,
        });
    }
    container.sync().unwrap();
    drop(container);
    let mut writer = RelWriter::open_path_current(&path.0).unwrap();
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
    let profile = writer.publish_compatibility_profile(profile).unwrap();
    for page in rows.chunks(32) {
        writer.publish_memory_vectors(profile, page).unwrap();
    }
    (
        path,
        writer,
        profile,
        rows.into_iter().map(|row| row.memory_id).collect(),
    )
}

fn seed(writer: &mut RelWriter, now: i64) {
    let (rows, _) = writer
        .read_session()
        .management_read()
        .dream_maintenance_page(None);
    enroll_dream_maintenance(&mut DreamOwnerWriter::Rel(writer), &rows, now).unwrap();
}

#[test]
fn q91_backfill_recovers_both_misses_inside_twelve_comparisons() {
    use crate::dream_fixed_pool::{
        FixedDreamNext, FixedDreamRun, prepare_fixed_dream, publish_fixed_dream, save_fixed_dream,
        settle_fixed_dream,
    };
    use reliquary_owner_session::FixedDreamScope;
    for lookalikes in [12, 16] {
        let (path, mut writer, profile, ids) = fixture(lookalikes, true);
        let rule = ids[lookalikes];
        let waiver = ids[lookalikes + 1];
        for (source, missing) in [(rule, waiver), (waiver, rule)] {
            let ranked = ranked_owner_dream_candidates_filtered(
                &EntityOwnerSession::Rel(writer.read_session()),
                OWNER,
                source,
                profile,
                Default::default(),
                |_| true,
            )
            .unwrap()
            .0;
            assert_eq!(ranked.len(), 12);
            assert!(!ranked.contains(&missing));
        }
        seed(&mut writer, 45 * DAY);
        // Leave a checkpoint at the seed cut. The raw writer below publishes
        // without refreshing it, so reopen can replay the maintenance suffix.
        drop(writer);
        let mut writer = RelWriter::open_path(
            &path.0,
            GraphAdmission::for_replay(OWNER, [], [], [], [], []),
            [],
            [],
        )
        .unwrap();
        let endpoint = Scripted::default();
        let now = 100 * DAY;
        let mut owner = DreamOwnerWriter::Rel(&mut writer);
        let pass = begin_fixed_maintenance(&mut owner, waiver, now)
            .unwrap()
            .unwrap();
        let run = FixedDreamRun {
            scope: FixedDreamScope::Maintenance {
                pass,
                binding: [0; 32],
            },
            profile,
            model: endpoint.model(),
            route_policy: [0; 32],
        };
        let excluded = BTreeSet::new();
        let FixedDreamNext::Evaluate(work) =
            prepare_fixed_dream(&mut owner, &run, &[waiver], &excluded).unwrap()
        else {
            panic!("waiver should capture unresolved pairs");
        };
        assert_eq!(work.endpoints.len(), 13);
        assert!(work.endpoints.contains(&rule));
        let capture = work.capture;
        work.evaluate(
            &DreamClassifier::new(endpoint.clone()),
            &DreamVerifier::new(endpoint.clone()),
            8,
            || false,
            |id, rows| save_fixed_dream(&mut owner, id, rows),
        )
        .unwrap()
        .unwrap();
        assert_eq!(endpoint.0.lock().unwrap().len(), 12);
        // Interrupt after the accepted graph batch but before the epoch checkpoint.
        assert!(publish_fixed_dream(&mut owner, capture, &excluded, now).unwrap());
        drop(writer);
        let mut writer = RelWriter::open_path_current(&path.0).unwrap();
        let mut owner = DreamOwnerWriter::Rel(&mut writer);
        assert!(publish_fixed_dream(&mut owner, capture, &excluded, now).unwrap());
        settle_fixed_dream(&mut owner, capture, now).unwrap();
        assert!(!recover_dream_maintenance(&mut DreamOwnerWriter::Rel(&mut writer)).unwrap());
        let row = writer
            .read_session()
            .management_read()
            .dream_maintenance_memory(waiver)
            .unwrap();
        assert!(!dream_maintenance_due(row, now));
        assert!(
            writer
                .read_session()
                .graph_relation(
                    NodeRef::Memory(waiver.0),
                    NodeRef::Memory(rule.0),
                    RelationKind::Factual,
                )
                .is_some_and(|edge| edge.active)
        );
        let prepared = prepare_dream_maintenance(
            &mut DreamOwnerWriter::Rel(&mut writer),
            rule,
            profile,
            now,
            |_| true,
        )
        .unwrap()
        .unwrap();
        assert!(prepared.endpoints().len() <= 13);
        assert!(!prepared.endpoints().contains(&waiver));
        let other = prepared.evaluate(endpoint.clone()).unwrap();
        commit_dream_maintenance(&mut DreamOwnerWriter::Rel(&mut writer), &other, now).unwrap();
        assert_eq!(
            endpoint
                .0
                .lock()
                .unwrap()
                .iter()
                .filter(|&&hit| hit)
                .count(),
            1
        );
    }
}

#[test]
fn cooldown_boundaries_and_reference_free_control() {
    let dated = DreamMaintenanceMemory {
        id: MemoryId([1; 32]),
        source_time_ns: Some(0),
        clock: Some(clock(Some(0), 45 * DAY)),
    };
    assert_eq!(dream_maintenance_next_due(dated), Some(60 * DAY));
    assert!(!dream_maintenance_due(dated, 60 * DAY - 1));
    assert!(dream_maintenance_due(dated, 60 * DAY));
    let undated = DreamMaintenanceMemory {
        source_time_ns: None,
        clock: Some(clock(None, 45 * DAY)),
        ..dated
    };
    assert!(!dream_maintenance_due(undated, 75 * DAY - 1));
    assert!(dream_maintenance_due(undated, 75 * DAY));
    assert_eq!(
        exact_references("Q91 Q910 XQ91 [Q91] Q91-2 q91 2026"),
        BTreeSet::from(["Q91", "Q910", "XQ91"])
    );

    let (_path, mut writer, profile, ids) = fixture(128, false);
    seed(&mut writer, 200 * DAY);
    let session = writer.read_session();
    let owner = EntityOwnerSession::Rel(session);
    let plain = ranked_owner_dream_candidates_filtered(
        &owner,
        OWNER,
        ids[0],
        profile,
        Default::default(),
        |_| true,
    )
    .unwrap()
    .0;
    let maintenance =
        maintenance_candidates(&owner, &session.management_read(), ids[0], profile, |_| {
            true
        })
        .unwrap();
    assert_eq!(plain, maintenance);
}

#[test]
fn a_retired_endpoint_cannot_publish_after_capture() {
    use crate::dream_fixed_pool::{
        FixedDreamNext, FixedDreamRun, prepare_fixed_dream, publish_fixed_dream, save_fixed_dream,
        settle_fixed_dream,
    };
    use reliquary_owner_session::FixedDreamScope;
    let (path, mut writer, profile, ids) = fixture(1, true);
    let (unaffected, rule, waiver) = (ids[0], ids[1], ids[2]);
    seed(&mut writer, 45 * DAY);
    let now = 100 * DAY;
    let endpoint = Scripted::default();
    let mut owner = DreamOwnerWriter::Rel(&mut writer);
    let pass = begin_fixed_maintenance(&mut owner, waiver, now)
        .unwrap()
        .unwrap();
    let run = FixedDreamRun {
        scope: FixedDreamScope::Maintenance {
            pass,
            binding: [0; 32],
        },
        profile,
        model: endpoint.model(),
        route_policy: [0; 32],
    };
    let excluded = BTreeSet::new();
    let FixedDreamNext::Evaluate(work) =
        prepare_fixed_dream(&mut owner, &run, &[waiver], &excluded).unwrap()
    else {
        panic!("missing maintenance comparisons");
    };
    work.evaluate(
        &DreamClassifier::new(endpoint.clone()),
        &DreamVerifier::new(endpoint.clone()),
        8,
        || false,
        |id, rows| save_fixed_dream(&mut owner, id, rows),
    )
    .unwrap()
    .unwrap();
    assert_eq!(endpoint.0.lock().unwrap().len(), 2);
    drop(writer);
    let mut container = Container::open_writer(&path.0).unwrap();
    let mut memories = MemoryStore::open(&container).unwrap();
    memories.tombstone(&mut container, rule, 1).unwrap();
    container.sync().unwrap();
    drop(container);
    let mut writer = RelWriter::open_path_current(&path.0).unwrap();
    let mut owner = DreamOwnerWriter::Rel(&mut writer);
    let FixedDreamNext::Publish { capture, .. } =
        prepare_fixed_dream(&mut owner, &run, &[waiver], &excluded).unwrap()
    else {
        panic!("the other saved comparison should stay usable");
    };
    assert!(publish_fixed_dream(&mut owner, capture, &excluded, now).unwrap());
    settle_fixed_dream(&mut owner, capture, now).unwrap();
    assert_eq!(endpoint.0.lock().unwrap().len(), 2);
    assert!(
        writer
            .read_session()
            .dream_pair_evaluated(unaffected, waiver)
    );
    assert!(!writer.read_session().dream_pair_evaluated(rule, waiver));
}
