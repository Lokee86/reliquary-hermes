use super::*;
use crate::session::{RelWriter, UserMemoryCorrection};
use reliquary_archive::{ArchivePublicationCoordinate, TurnInput};
use reliquary_freshness_store::{FreshnessEventProof, FreshnessMemoryId};
use reliquary_graph::GraphAdmission;
use reliquary_memory_core::{MemoryDraft, PayloadState};
use std::fs::{self, OpenOptions};
use std::io::{Seek, SeekFrom};

const OWNER: [u8; 16] = [23; 16];

fn admit(
    owner: &Path,
    slot: &Path,
    writable: bool,
) -> Result<(Container, RelSession, Option<WriterCheckpoint>), OwnerSessionError> {
    let lease =
        Container::prepare_checkpoint_open(owner, writable, FileKind::Reliquary, Some(OWNER))?;
    let extent = lease.extent();
    let (container, session, mut checkpoint, _, _) =
        open_leased(lease, Some(slot.to_path_buf()), extent, writable)?;
    if let Some(checkpoint) = &mut checkpoint
        && checkpoint.attempted_extent.is_none()
    {
        checkpoint.refresh(&container, &session, true);
    }
    Ok((container, session, checkpoint))
}

#[test]
fn failed_checkpoint_publish_keeps_the_verified_prefix_on_the_lease() {
    let directory = tempfile::tempdir().unwrap();
    let owner = directory.path().join("owner.rel");
    let cache = directory.path().join("private");
    let slot = cache.join("owner.checkpoint");
    let mut writer = RelWriter::create_current_path(&owner, OWNER).unwrap();
    let first = writer.container.extent().unwrap();
    let mut checkpoint = WriterCheckpoint::new(slot.clone(), None, first, &writer.session);

    checkpoint.refresh(&writer.container, &writer.session, true);
    assert!(!slot.exists());
    assert_eq!(checkpoint.prefix.as_ref().unwrap().covered_end(), first);

    writer.container.reserve_version(None).unwrap();
    writer.container.sync().unwrap();
    writer.session.writer_lease_proof = writer.container.writer_lease_proof();
    private_cache::test_directory(&cache).unwrap();
    checkpoint.refresh(&writer.container, &writer.session, true);

    let covered = writer.container.extent().unwrap();
    assert!(covered > first);
    assert_eq!(checkpoint.prefix.as_ref().unwrap().covered_end(), covered);
    let mut entry = Entry::open(&slot, None).unwrap();
    assert_eq!(entry.manifest.physical.covered_end, covered);
    assert!(entry.session().is_ok());
    drop(writer);
    let lease = Container::prepare_checkpoint_open(&owner, false, FileKind::Reliquary, Some(OWNER))
        .unwrap();
    let (_, verified) = lease.finish(Some(entry.manifest.physical)).unwrap();
    assert_eq!(verified.unwrap().covered_end(), covered);
}

pub(super) fn draft() -> MemoryDraft {
    MemoryDraft {
        title: "Owner history".into(),
        content: "Retained body from before the checkpoint.".into(),
        category: "fact".into(),
        memory_type: "semantic".into(),
        authority_kind: "user".into(),
        temporal_status: "current".into(),
        scope: "local".into(),
        lifecycle_state: "extracted".into(),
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
        source_time_ns: None,
        temporal_inference: None,
        mutation_id: "checkpoint-source".into(),
        created_at_ns: 1,
        updated_at_ns: 1,
    }
}

#[test]
fn protected_checkpoint_is_encrypted_verified_and_falls_back_after_damage() {
    let directory = tempfile::tempdir().unwrap();
    let owner_path = directory.path().join("owner.rel");
    let cache = directory.path().join("private");
    private_cache::test_directory(&cache).unwrap();
    let slot = cache.join("owner.checkpoint");
    let owner = ProtectedOwner {
        owner_id: OWNER,
        profile_id: [1; 16],
        key_id: [2; 16],
    };
    let key = ProtectionKey::from_bytes([7; 32]);
    let plain = directory.path().join("plain.rel");
    let mut source = RelWriter::create_current_path(&plain, OWNER).unwrap();
    let memory = source
        .session
        .common
        .memories
        .publish(&mut source.container, None, 0, draft())
        .unwrap()
        .revision;
    source.container.sync().unwrap();
    source.session.writer_lease_proof = source.container.writer_lease_proof();
    let witness = source
        .write_protected_copy(&owner_path, owner, &key)
        .unwrap();
    assert_eq!(witness.logical_extent, source.container.extent().unwrap());
    drop(source);
    let (container, session, _) = open_protected(&owner_path, true, owner, &key).unwrap();
    let mut checkpoint =
        WriterCheckpoint::new(slot.clone(), None, container.extent().unwrap(), &session);
    checkpoint.publish(&container, &session).unwrap();
    drop((container, session));

    let mut encrypted = fs::read(&slot).unwrap();
    assert!(encrypted.starts_with(PROTECTED_MAGIC));
    assert!(
        !encrypted
            .windows(b"Owner history".len())
            .any(|bytes| bytes == b"Owner history")
    );
    assert!(Entry::open(&slot, None).is_err());

    let open = || {
        let lease =
            Container::prepare_protected_checkpoint_open(&owner_path, false, owner, &key).unwrap();
        let extent = lease.extent();
        open_leased(lease, Some(slot.clone()), extent, false).unwrap()
    };
    let (container, projected, _, mode, status) = open();
    assert_eq!((mode, status), ("exact_checkpoint", "accepted"));
    assert_eq!(projected.current_memory(memory.record.id).unwrap(), memory);
    drop((container, projected));

    encrypted[STATE_START as usize + CHECKPOINT_SEAL_BYTES + 1] ^= 1;
    fs::write(&slot, encrypted).unwrap();
    let (_container, projected, _, mode, status) = open();
    assert_eq!((mode, status), ("full_replay", "rejected"));
    assert_eq!(projected.current_memory(memory.record.id).unwrap(), memory);
}

#[test]
fn copied_rewind_is_admitted_as_a_verified_checkpoint_suffix() {
    use crate::model::{
        Branch, CopiedSourceChange, CopiedSourceChangeRequest, HERMES_COPIED_SOURCE_FORMAT,
        ImportReceipt, ImportedBranch, ImportedConversation, ImportedMessage,
    };
    use crate::records::{GroupedInsomniaCompletion, ImportEpochStatus};

    let directory = tempfile::tempdir().unwrap();
    let owner = directory.path().join("owner.rel");
    let cache = directory.path().join("private");
    private_cache::test_directory(&cache).unwrap();
    let slot = cache.join("owner.checkpoint");
    let namespace = "fixture/copied";
    let conversation = "copied";
    let source = "message";
    let digest = [0x11; 32];

    let mut writer = RelWriter::create_current_path(&owner, OWNER).unwrap();
    let ImportEpochStatus::Open(start) = writer
        .start_native_import(&"11".repeat(32), namespace, HERMES_COPIED_SOURCE_FORMAT, 1)
        .unwrap()
    else {
        panic!("new import must be open")
    };
    let id = &start.import_id;
    writer
        .accept_native_import_turn(
            id,
            TurnInput {
                id: source.into(),
                conversation_id: conversation.into(),
                parent_id: None,
                role: "assistant".into(),
                principal_id: None,
                timestamp_ns: 1,
                content: "copied suffix".into(),
                attachments: vec![],
                project_attachments: vec![],
            },
            Branch {
                id: "branch".into(),
                conversation_id: conversation.into(),
                leaf_node_id: source.into(),
                canonical: true,
            },
        )
        .unwrap();
    let episode = writer
        .finalize_native_import_episode(id, conversation, source, source, 2)
        .unwrap();
    writer
        .commit_native_import_receipt(
            id,
            ImportReceipt {
                copied_source_phy: None,
                schema_version: 1,
                owner_uuid: OWNER,
                import_key: digest,
                source_namespace: namespace.into(),
                source_format: HERMES_COPIED_SOURCE_FORMAT.into(),
                source_digest: digest,
                conversations: vec![ImportedConversation {
                    source_id: "source-id".into(),
                    conversation_id: conversation.into(),
                    title: None,
                    messages: vec![ImportedMessage {
                        source_author: None,
                        source_id: source.into(),
                        revision: "v1".into(),
                        source_parent_id: None,
                        replaces: None,
                        deleted: false,
                        node_id: Some(source.into()),
                        fingerprint: [0x22; 32],
                        artifacts: vec![],
                    }],
                    branches: vec![ImportedBranch {
                        source_id: "branch".into(),
                        branch_id: "branch".into(),
                        leaf_node_id: Some(source.into()),
                        canonical: true,
                    }],
                }],
                receipt_digest: [0; 32],
            },
        )
        .unwrap();
    let claim = writer
        .claim_native_import_episode(id, episode, "fixture", 3, 100)
        .unwrap();
    writer
        .commit_native_import_completion_with_routed_receipts(
            id,
            claim.work.lease_token.unwrap(),
            GroupedInsomniaCompletion {
                episode_id: episode.0,
                attempt: claim.work.attempt_count,
                started_at_ns: 3,
                completed_at_ns: 4,
                transaction_time_ns: 4,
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
            4,
            &[],
        )
        .unwrap();
    writer.complete_native_import(id, 5).unwrap();
    drop(writer);

    let (_, before, _) = admit(&owner, &slot, true).unwrap();
    assert!(!before.archive_source_removed(conversation, source));
    let mut checkpoint = Entry::open(&slot, None).unwrap();
    let physical = checkpoint.manifest.physical.clone();
    let mut seeded = checkpoint.session().unwrap();
    assert_eq!(seeded.archive_version(), before.archive_version());

    let mut writer =
        RelWriter::open_path(&owner, GraphAdmission::for_changes(OWNER, [], []), [], []).unwrap();
    let request = CopiedSourceChangeRequest {
        namespace: namespace.into(),
        source_id: "source-id".into(),
        conversation_id: conversation.into(),
        source_sha256: digest,
        event_id: "rewind-1".into(),
        change: CopiedSourceChange::Rewind {
            last_surviving_message_uid: None,
        },
    };
    let receipt = writer.publish_copied_source_change(request).unwrap();
    drop(writer);

    let lease = Container::prepare_checkpoint_open(&owner, false, FileKind::Reliquary, Some(OWNER))
        .unwrap();
    let extent = lease.extent();
    let (container, accepted_prefix) = lease.finish(Some(physical.clone())).unwrap();
    assert!(accepted_prefix.is_some());
    seeded.bind_checkpoint_reader(&container).unwrap();
    assert!(suffix::replay(&mut seeded, &container, &physical, extent).unwrap());
    assert!(seeded.archive_source_removed(conversation, source));
    assert_eq!(
        seeded.archive_source_removal_version(),
        receipt.archive_version
    );
    assert!(seeded.archive_branch(conversation, "branch").is_none());

    let cold = RelSession::open_current(&container).unwrap();
    let cut = cold.current_historical_cut();
    assert_eq!(seeded.current_historical_cut(), cut);
    assert_eq!(
        seeded.historical_proof(OWNER, &cut).unwrap(),
        cold.historical_proof(OWNER, &cut).unwrap()
    );
}

#[test]
fn restores_a_verified_cut_and_replays_a_bound_turn_and_grouped_correction() {
    let directory = tempfile::tempdir().unwrap();
    let owner = directory.path().join("owner.rel");
    let cache = directory.path().join("private");
    private_cache::test_directory(&cache).unwrap();
    let slot = cache.join("owner.checkpoint");

    let mut initial = RelWriter::create_current_path(&owner, OWNER).unwrap();
    let created = initial
        .session
        .common
        .memories
        .publish(&mut initial.container, None, 0, draft())
        .unwrap()
        .revision;
    let freshness_id = FreshnessMemoryId(created.record.id.0);
    initial
        .session
        .freshness
        .create_birth(&mut initial.container, freshness_id, 0, false)
        .unwrap();
    initial.session.writer_lease_proof = initial.container.writer_lease_proof();
    let use_id = "checkpoint-accepted-use";
    assert!(
        initial
            .record_external_accepted_use(
                use_id,
                vec![freshness_id],
                0,
                FreshnessEventProof {
                    graph_version: 0,
                    community_generation: None,
                    community_graph_version: None,
                },
            )
            .unwrap()
    );
    let accepted_use = initial
        .session
        .accepted_external_use(use_id)
        .unwrap()
        .clone();
    let accepted_events = initial.session.freshness.accepted_events();
    let accepted_cut = initial.session.freshness.cut_through_turn(0);
    assert_eq!(accepted_events.len(), 1);
    let reserved = initial.container.reserve_version(Some(-13)).unwrap();
    let untimed = initial.container.reserve_version(None).unwrap();
    let rows = (0..20)
        .map(|row| vec![row as f32; 1100])
        .collect::<Vec<_>>();
    let matrix = initial
        .session
        .common
        .packed_vectors
        .put_f32_rows(&mut initial.container, &rows)
        .unwrap();
    initial.container.sync().unwrap();
    drop(initial);

    let (lease, projected, checkpoint) = admit(&owner, &slot, true).unwrap();
    let covered = lease.extent().unwrap();
    assert_eq!(checkpoint.unwrap().attempted_extent, Some(covered));
    assert_eq!(
        projected.current_memory(created.record.id).unwrap(),
        created
    );
    let manifest = Entry::open(&slot, None).unwrap().manifest;
    assert_eq!(manifest.physical.covered_end, covered);
    drop((projected, lease));

    let mut writer =
        RelWriter::open_path(&owner, GraphAdmission::for_changes(OWNER, [], []), [], []).unwrap();
    writer
        .session
        .archive
        .accept_turn_at(
            &mut writer.container,
            TurnInput {
                id: "source".into(),
                conversation_id: "history".into(),
                parent_id: None,
                role: "user".into(),
                principal_id: Some("alice".into()),
                timestamp_ns: 2,
                content: "Exact Archive payload in the reserved publication.".into(),
                attachments: Vec::new(),
                project_attachments: Vec::new(),
            },
            Some(ArchivePublicationCoordinate {
                archive_version: 1,
                global_version: reserved,
                transaction_time_ns: Some(-13),
                bound_reservation: true,
            }),
        )
        .unwrap();
    writer.session.writer_lease_proof = writer.container.writer_lease_proof();
    let next = writer
        .correct_user_memory(
            "alice",
            format!("management:{}", "aa".repeat(32)),
            [4; 32],
            UserMemoryCorrection {
                id: created.record.id,
                revision: created.record.revision,
                body: created.record.body_id,
                title: "Correction".into(),
                content: "One grouped revision and supersession.".into(),
                created_at_ns: 3,
            },
        )
        .unwrap()
        .replacement;
    drop(writer);

    let (lease, warm, checkpoint) = admit(&owner, &slot, true).unwrap();
    assert_eq!(checkpoint.unwrap().attempted_extent, Some(covered));
    assert_eq!(lease.transaction_time_ns(reserved), Some(-13));
    assert!(!lease.has_unbound_version_reservation(reserved));
    assert!(lease.has_unbound_version_reservation(untimed));
    assert_eq!(lease.transaction_time_ns(untimed), None);
    assert_eq!(warm.current_memory(next.record.id).unwrap(), next);
    assert_eq!(
        warm.freshness
            .memory_changes_after(0, 1, 1)
            .collect::<Vec<_>>(),
        [(1, freshness_id)]
    );
    let freshness_cut = warm.freshness.cut_through_turn(0);
    assert_eq!(freshness_cut, accepted_cut);
    assert_eq!(warm.accepted_external_use(use_id), Some(&accepted_use));
    assert_eq!(warm.freshness.accepted_events(), accepted_events);
    assert!(warm.freshness.is_authoritative_cut(&freshness_cut));
    assert_eq!(
        warm.freshness
            .records_for_memories_at(&freshness_cut, [freshness_id])
            .unwrap(),
        warm.freshness.records_at(&freshness_cut).unwrap(),
    );
    // This row straddles two verified packed pages.
    assert_eq!(
        warm.common.packed_vectors.read_f32_row(matrix, 14).unwrap(),
        rows[14]
    );
    let old = warm
        .memory_history_at_cut(created.record.id, 1)
        .unwrap()
        .unwrap();
    assert_eq!(old.revisions, [created]);
    assert!(matches!(
        &old.revisions[0].payload,
        PayloadState::Available(_)
    ));
    let turn = warm
        .management_source_turn("history", "source", 4096, false)
        .unwrap()
        .unwrap();
    assert_eq!(
        turn.content.as_deref(),
        Some("Exact Archive payload in the reserved publication.")
    );
    let current_cut = warm.current_historical_cut();
    let proof = warm.historical_proof(OWNER, &current_cut).unwrap();
    drop((warm, lease));

    let full = RelSession::open_path_current(&owner).unwrap();
    assert_eq!(proof, full.historical_proof(OWNER, &current_cut).unwrap());

    // An incomplete staged replacement leaves the prior generation usable.
    let mut staging = tempfile::NamedTempFile::new_in(&cache).unwrap();
    staging.write_all(MAGIC).unwrap();
    staging.as_file().sync_all().unwrap();
    assert_eq!(
        Entry::open(&slot, None)
            .unwrap()
            .manifest
            .physical
            .covered_end,
        covered
    );
    drop(staging);

    // Damage in a state page falls through to complete native admission.
    let mut file = OpenOptions::new().write(true).open(&slot).unwrap();
    file.seek(SeekFrom::Start(STATE_START + 32)).unwrap();
    file.write_all(b"\xff").unwrap();
    drop(file);
    let (lease, restored, checkpoint) = admit(&owner, &slot, true).unwrap();
    assert_eq!(
        checkpoint.unwrap().attempted_extent,
        Some(lease.extent().unwrap())
    );
    assert_eq!(
        proof,
        restored.historical_proof(OWNER, &current_cut).unwrap()
    );
    drop((lease, restored));

    // An identical owner copied to a different file has no usable checkpoint.
    let copy = directory.path().join("copy.rel");
    fs::copy(&owner, &copy).unwrap();
    let (lease, restored, _) = admit(&copy, &slot, false).unwrap();
    assert_eq!(
        proof,
        restored.historical_proof(OWNER, &current_cut).unwrap()
    );
    drop((restored, lease));

    let mut file = OpenOptions::new().append(true).open(&owner).unwrap();
    file.write_all(b"x").unwrap();
    drop(file);
    assert!(admit(&owner, &slot, true).is_err());
}

#[test]
fn identity_receipts_restore_from_exact_checkpoint_and_validate_the_suffix() {
    use super::super::identity_receipt::tests::{fixture_entity, unresolved};

    let directory = tempfile::tempdir().unwrap();
    let owner = directory.path().join("identity.rel");
    let cache = directory.path().join("private");
    private_cache::test_directory(&cache).unwrap();
    let slot = cache.join("identity.checkpoint");
    let mut writer = RelWriter::create_current_path(&owner, OWNER).unwrap();
    let entity = fixture_entity(&mut writer, "Mira");
    let first = unresolved(OWNER, &entity);
    writer.publish_identity_receipt(first.clone()).unwrap();
    drop(writer);

    let (lease, cold, _) = admit(&owner, &slot, true).unwrap();
    let first_extent = lease.extent().unwrap();
    let first_cut = cold.current_historical_cut();
    let first_proof = cold.historical_proof(OWNER, &first_cut).unwrap();
    assert_eq!(Entry::open(&slot, None).unwrap().manifest.identity_cut, 1);
    drop((lease, cold));

    let (lease, warm, _) = admit(&owner, &slot, false).unwrap();
    assert_eq!(warm.identity_receipt(&first.pair, None), Some(&first));
    assert_eq!(
        warm.historical_proof(OWNER, &first_cut).unwrap(),
        first_proof
    );
    drop((lease, warm));

    let second = reliquary_perception_store::identity::IdentityReceipt {
        revision: 2,
        predecessor: Some(1),
        fingerprint: [2; 32],
        ..first.clone()
    };
    let mut writer =
        RelWriter::open_path(&owner, GraphAdmission::for_changes(OWNER, [], []), [], []).unwrap();
    writer.publish_identity_receipt(second.clone()).unwrap();
    drop(writer);

    let (lease, restored, refresh) = admit(&owner, &slot, true).unwrap();
    assert!(lease.extent().unwrap() > first_extent);
    assert_eq!(restored.identity_receipt(&first.pair, None), Some(&second));
    assert_eq!(
        refresh.unwrap().attempted_extent,
        Some(lease.extent().unwrap())
    );
    let manifest = Entry::open(&slot, None).unwrap().manifest;
    assert_eq!(manifest.physical.covered_end, lease.extent().unwrap());
    assert_eq!(manifest.identity_cut, 2);
    assert_eq!(
        restored.identity_receipt(&first.pair, Some(1)),
        Some(&first)
    );
    assert_eq!(
        restored.historical_proof(OWNER, &first_cut).unwrap(),
        first_proof
    );
}

#[path = "tests_identity_separation.rs"]
mod tests_identity_separation;
