use super::*;
use crate::{
    DreamOwnerWriter, commit_prepared_native_import_with_routed_receipts,
    commit_prepared_native_ingest,
    dream_fixed_pool::{
        FixedDreamRun, settle_fixed_dream,
        tests::{Script, evaluate_step, profile, publish_step},
    },
    prepare_native_ingest_from_claim,
};
use reliquary_insomnia::{InsomniaCandidate, InsomniaExtraction, InsomniaOwnership};
use reliquary_owner_session::{
    CompletionCheck, FixedDreamScope, GraphAdmission, MemoryVectorRow, RelSession,
    model::{ImportedBranch, ImportedConversation, ImportedMessage, InsomniaEpisodeId},
};
use reliquary_switchboard::GeneralEndpoint;
use std::{
    fs,
    sync::atomic::{AtomicU64, Ordering},
};
static NEXT: AtomicU64 = AtomicU64::new(1);

#[test]
fn prepared_real_import_publication_keeps_epoch_fence_and_reopens() {
    let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(".test-tmp");
    fs::create_dir_all(&root).unwrap();
    let path = root.join(format!(
        "prepared-import-{}-{}.rel",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let owner = [0x6f; 16];
    let rollout = "The release uses a staged rollout.";
    let rollback = "A rollback can be triggered from the dashboard.";
    let text = format!("{rollout} {rollback}");
    let mut writer = RelWriter::create_current_path(&path, owner).unwrap();
    let source = ImportReceipt {
        copied_source_phy: None,
        schema_version: 1,
        owner_uuid: owner,
        import_key: [0x72; 32],
        source_namespace: "test/source".into(),
        source_format: "normalized-v1".into(),
        source_digest: [0x72; 32],
        receipt_digest: [0; 32],
        conversations: vec![ImportedConversation {
            source_id: "c".into(),
            conversation_id: "c".into(),
            title: None,
            messages: vec![ImportedMessage {
                source_author: None,
                source_id: "n".into(),
                revision: "1".into(),
                source_parent_id: None,
                replaces: None,
                deleted: false,
                node_id: Some("n".into()),
                fingerprint: [0x73; 32],
                artifacts: vec![],
            }],
            branches: vec![ImportedBranch {
                source_id: "main".into(),
                branch_id: "main".into(),
                leaf_node_id: Some("n".into()),
                canonical: true,
            }],
        }],
    };
    let mut batch = NativeImportBatch {
        source,
        started_at_ns: 10,
        turns: vec![(
            TurnInput {
                id: "n".into(),
                conversation_id: "c".into(),
                parent_id: None,
                role: "user".into(),
                principal_id: Some("alice".into()),
                timestamp_ns: 1,
                content: text,
                attachments: vec![],
                project_attachments: vec![],
            },
            Branch {
                id: "main".into(),
                conversation_id: "c".into(),
                leaf_node_id: "n".into(),
                canonical: true,
            },
        )],
        episodes: vec![NativeImportEpisode {
            conversation_id: "c".into(),
            start_node_id: "n".into(),
            end_node_id: "n".into(),
            finalized_at_ns: 11,
        }],
    };
    for position in 2..=25 {
        let (mut turn, mut branch) = batch.turns.last().unwrap().clone();
        let parent = turn.id;
        turn.id = format!("n-{position}");
        turn.parent_id = Some(parent.clone());
        turn.timestamp_ns = position;
        branch.leaf_node_id = turn.id.clone();
        batch.source.conversations[0]
            .messages
            .push(ImportedMessage {
                source_author: None,
                source_id: turn.id.clone(),
                revision: "1".into(),
                source_parent_id: Some(parent),
                replaces: None,
                deleted: false,
                node_id: Some(turn.id.clone()),
                fingerprint: [position as u8; 32],
                artifacts: vec![],
            });
        batch.turns.push((turn, branch));
    }
    batch.source.conversations[0].branches[0].leaf_node_id = Some("n-25".into());
    batch.episodes[0].end_node_id = "n-2".into();
    batch.episodes[0].finalized_at_ns = 26;
    batch.episodes.push(NativeImportEpisode {
        conversation_id: "c".into(),
        start_node_id: "n-3".into(),
        end_node_id: "n-25".into(),
        finalized_at_ns: 26,
    });
    let staged = stage_native_import(&mut writer, batch).unwrap();
    let episode = staged.episodes[0];
    let tail_claim = writer
        .claim_native_import_episode(&staged.import_id, staged.episodes[1], "worker", 30, 1000)
        .unwrap();
    let tail = prepare_native_ingest_from_claim(
        &tail_claim,
        InsomniaExtraction {
            candidates: vec![],
            rejected: vec![],
        },
    )
    .unwrap();
    commit_prepared_native_import_with_routed_receipts(
        &mut writer,
        &staged.import_id,
        &tail,
        &tail_claim.work,
        "test",
        "v1",
        31,
        &[],
    )
    .unwrap();
    let claim = writer
        .claim_native_import_episode(&staged.import_id, episode, "worker", 30, 1000)
        .unwrap();
    let prepared = prepare_native_ingest_from_claim(
        &claim,
        InsomniaExtraction {
            candidates: [("Release rollout", rollout), ("Release rollback", rollback)]
                .into_iter()
                .map(|(title, content)| InsomniaCandidate {
                    authority_kind: "direct".into(),
                    category: "fact".into(),
                    memory_type: "project".into(),
                    temporal_status: "current".into(),
                    ownership: InsomniaOwnership::Project,
                    title: title.into(),
                    content: content.into(),
                    source_node_id: "n".into(),
                    source_quote: content.into(),
                    authority_source: None,
                    grounding_source: None,
                    routing_mentions: vec![],
                })
                .collect(),
            rejected: vec![],
        },
    )
    .unwrap();
    assert_eq!(prepared.project_memories().count(), 2);
    drop(writer);
    let before = fs::read(&path).unwrap();
    writer = RelWriter::open_path_current(&path).unwrap();
    assert!(
        commit_prepared_native_ingest(&mut writer, &prepared, &claim.work, "test", "v1", 21)
            .is_err()
    );
    assert!(
        commit_prepared_native_import_with_routed_receipts(
            &mut writer,
            "wrong-import",
            &prepared,
            &claim.work,
            "test",
            "v1",
            31,
            &[]
        )
        .is_err()
    );
    drop(writer);
    assert_eq!(fs::read(&path).unwrap(), before);
    writer = RelWriter::open_path_current(&path).unwrap();
    assert_eq!(
        commit_prepared_native_import_with_routed_receipts(
            &mut writer,
            &staged.import_id,
            &prepared,
            &claim.work,
            "test",
            "v1",
            31,
            &[]
        )
        .unwrap(),
        CompletionCheck::Apply
    );
    drop(writer);
    let accepted = fs::read(&path).unwrap();
    writer = RelWriter::open_path_current(&path).unwrap();
    assert!(
        commit_prepared_native_import_with_routed_receipts(
            &mut writer,
            "wrong-import",
            &prepared,
            &claim.work,
            "test",
            "v1",
            31,
            &[]
        )
        .is_err()
    );
    drop(writer);
    assert_eq!(fs::read(&path).unwrap(), accepted);
    writer = RelWriter::open_path_current(&path).unwrap();
    assert_eq!(
        commit_prepared_native_import_with_routed_receipts(
            &mut writer,
            &staged.import_id,
            &prepared,
            &claim.work,
            "test",
            "v1",
            31,
            &[]
        )
        .unwrap(),
        CompletionCheck::AlreadyAccepted
    );
    drop(writer);
    assert_eq!(fs::read(&path).unwrap(), accepted);
    writer = RelWriter::open_path_current(&path).unwrap();
    let ids = writer.native_import_memory_ids(&staged.import_id).unwrap();
    assert_eq!(ids.len(), 2);
    let turn = writer.read_session().rel_turn_count();
    assert_eq!(turn, 25);
    let profile = writer
        .publish_native_import_profile(&staged.import_id, profile())
        .unwrap();
    let rows: Vec<_> = ids
        .iter()
        .map(|&id| {
            let record = writer.read_session().current_memory(id).unwrap().record;
            MemoryVectorRow {
                memory_id: record.id,
                revision: record.revision,
                body_id: record.body_id,
                vector: vec![1.0, 0.0],
            }
        })
        .collect();
    writer
        .publish_native_import_memory_vectors(&staged.import_id, profile, &rows)
        .unwrap();
    let script = Script::default();
    let run = FixedDreamRun {
        scope: FixedDreamScope::Import(staged.import_id.clone()),
        profile,
        model: script.model(),
        route_policy: [0; 32],
    };
    evaluate_step(&mut DreamOwnerWriter::Rel(&mut writer), &run, &ids, &script);
    assert_eq!(script.calls(), [1, 0]);
    drop(writer);
    writer = RelWriter::open_path_current(&path).unwrap();
    evaluate_step(&mut DreamOwnerWriter::Rel(&mut writer), &run, &ids, &script);
    assert_eq!(script.calls(), [1, 1]);
    for row in &rows {
        let cut = reliquary_owner_session::DreamMemoryCut {
            id: row.memory_id,
            revision: row.revision,
            body_id: row.body_id,
        };
        let pass = RelWriter::native_import_dream_identity(&staged.import_id, row.memory_id).0;
        let admission = writer
            .begin_native_import_dream_frontier(&staged.import_id, pass.clone(), cut, vec![], turn)
            .unwrap();
        // The second sibling has a higher version in the same birth frame.
        // Its historical population must still exclude both siblings.
        assert!(admission.preexisting_ids.is_empty());
    }
    let capture = publish_step(&mut DreamOwnerWriter::Rel(&mut writer), &run, &ids);
    drop(writer);
    writer = RelWriter::open_path_current(&path).unwrap();
    assert_eq!(
        publish_step(&mut DreamOwnerWriter::Rel(&mut writer), &run, &ids),
        capture
    );
    settle_fixed_dream(&mut DreamOwnerWriter::Rel(&mut writer), capture, 31).unwrap();
    assert_eq!(script.calls(), [1, 1]);
    let input = writer
        .native_import_freshness_input(&staged.import_id)
        .unwrap();
    assert_eq!(
        input
            .historical_events
            .iter()
            .map(|event| event.position)
            .collect::<Vec<_>>(),
        vec![2, 2]
    );
    settle_native_import(&mut writer, &staged.import_id).unwrap();
    writer
        .complete_native_import(&staged.import_id, 32)
        .unwrap();
    drop(writer);
    let grant = GraphAdmission::for_replay(owner, [], [], [], [], []);
    let reopened = RelSession::open_path(&path, &grant, [], []).unwrap();
    let receipt = reopened
        .insomnia_receipt(InsomniaEpisodeId(episode.0), claim.work.attempt_count)
        .unwrap();
    assert_eq!(receipt.memory_ids.len(), 2);
    assert!(matches!(
        reopened.import_status(&staged.import_id),
        Some(reliquary_owner_session::records::ImportEpochStatus::Completed { .. })
    ));
    assert!(reopened.has_archive_timeline_freshness(&staged.import_id));
    for id in ids {
        let record = reopened
            .freshness_record_through_turn(reliquary_owner_session::FreshnessMemoryId(id.0), turn)
            .unwrap()
            .unwrap();
        assert_eq!(record.admitted_at_turn, Some(2));
        assert_eq!(record.accounted_turn, Some(22));
        assert_eq!(record.score, 98);
    }
    drop(reopened);
    fs::remove_file(path).unwrap();
}
