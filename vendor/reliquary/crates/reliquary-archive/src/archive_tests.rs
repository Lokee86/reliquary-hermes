use super::*;
use crate::codec::encode_turn;
use crate::{ProjectRepositoryRef, ProjectRevisionRef};
use reliquary_container::{ContainerIdentity, ReliquaryScope};
use std::{
    fs,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new() -> Self {
        let suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(".test-tmp")
            .join(format!("archive-{}-{suffix}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn turn(id: &str, parent_id: Option<&str>, timestamp_ns: i64, content: &str) -> TurnInput {
    TurnInput {
        id: id.into(),
        conversation_id: "conversation-1".into(),
        parent_id: parent_id.map(str::to_owned),
        role: if id.starts_with("user") {
            "user"
        } else {
            "assistant"
        }
        .into(),
        principal_id: Some("principal-7".into()),
        timestamp_ns,
        content: content.to_owned(),
        attachments: Vec::new(),
        project_attachments: Vec::new(),
    }
}

#[test]
fn leased_archive_reads_only_verified_turn_and_attachment_ranges() {
    let temp = TestDirectory::new();
    let path = temp.file("archive-leased.rel");
    let mut container = Container::create(
        &path,
        ContainerIdentity::reliquary(ReliquaryScope::Project),
        [0xBE; 16],
    )
    .unwrap();
    let mut archive = Archive::open_leased(&container).unwrap();
    let mut first_turn = turn("user1", None, 70, "first");
    first_turn.attachments.push(AttachmentInput {
        filename: "evidence.txt".into(),
        mime_type: None,
        bytes: b"source attachment".to_vec(),
    });
    let first = archive
        .accept_turn(&mut container, first_turn.clone())
        .unwrap();
    assert!(
        !archive
            .accept_turn(&mut container, first_turn)
            .unwrap()
            .inserted
    );
    let reserved = container.reserve_version(Some(71)).unwrap();
    let second = archive
        .accept_turn_at(
            &mut container,
            turn("assistant1", Some("user1"), 72, "other"),
            Some(ArchivePublicationCoordinate {
                archive_version: 2,
                global_version: reserved,
                transaction_time_ns: Some(71),
                bound_reservation: true,
            }),
        )
        .unwrap();
    assert!(matches!(
        archive.content[&second.value.content_id],
        Payload::Leased(_)
    ));
    assert!(
        archive
            .file_content
            .values()
            .all(|bytes| matches!(bytes, Payload::Leased(_)))
    );
    let expected = Archive::open(&container).unwrap().history_at(2).unwrap();
    let serialized_turns = serde_json::to_vec(&archive.turns).unwrap();
    archive.turns = serde_json::from_slice(&serialized_turns).unwrap();
    assert_eq!(archive.history_at(2).unwrap(), expected);
    drop(container);
    assert!(matches!(
        archive.resolved_turn("conversation-1", "user1"),
        Err(ArchiveError::Container(ContainerError::UnstableSnapshot)),
    ));

    let mut container = Container::open_writer_as(&path, FileKind::Reliquary).unwrap();
    let mut archive = Archive::open_leased(&container).unwrap();
    assert_eq!(archive.history_at(2).unwrap(), expected);
    let Payload::Leased(range) = archive.content[&second.value.content_id] else {
        panic!("enveloped content was retained in memory");
    };
    archive
        .content
        .insert(first.value.content_id, Payload::Leased(range));
    assert!(matches!(
        archive.bounded_resolved_turn("conversation-1", "user1", 4),
        Err(ArchiveError::EvidenceLimitExceeded),
    ));
    assert!(matches!(
        archive.bounded_resolved_turn("conversation-1", "user1", 5),
        Err(ArchiveError::Container(
            ContainerError::InvalidFrameReference
        )),
    ));
    assert!(matches!(
        container.append(b"AFTERBAD"),
        Err(ContainerError::WriteRecoveryRequired),
    ));
}

#[test]
fn leased_branch_history_reads_only_verified_revisions_at_the_cut() {
    let temp = TestDirectory::new();
    let path = temp.file("leased-branch-history.rel");
    let mut container = Container::create(
        &path,
        ContainerIdentity::reliquary(ReliquaryScope::Project),
        [0xB8; 16],
    )
    .unwrap();
    let mut writer = Archive::open_leased(&container).unwrap();
    writer
        .accept_turn(&mut container, turn("user1", None, 1, "first"))
        .unwrap();
    let first = Branch {
        id: "main".into(),
        conversation_id: "conversation-1".into(),
        leaf_node_id: "user1".into(),
        canonical: true,
    };
    writer.put_branch(&mut container, first.clone()).unwrap();
    writer
        .accept_turn(&mut container, turn("user2", Some("user1"), 2, "second"))
        .unwrap();
    let second = Branch {
        leaf_node_id: "user2".into(),
        ..first
    };
    let reserved = container.reserve_version(Some(3)).unwrap();
    writer
        .put_branch_at(
            &mut container,
            second.clone(),
            Some(ArchivePublicationCoordinate {
                archive_version: 4,
                global_version: reserved,
                transaction_time_ns: Some(3),
                bound_reservation: true,
            }),
        )
        .unwrap();
    let detached = Archive::open(&container).unwrap();
    let earlier = detached.history_at(2).unwrap();
    let latest = detached.history_at(4).unwrap();
    assert_eq!(writer.history_at(2).unwrap(), earlier);
    assert_eq!(writer.history_at(4).unwrap(), latest);
    assert!(
        writer
            .branch_history
            .iter()
            .all(|(_, revision)| matches!(revision, BranchRevision::Leased(..)))
    );
    assert!(
        detached
            .branch_history
            .iter()
            .all(|(_, revision)| matches!(revision, BranchRevision::Resident(_)))
    );

    let mut replay = Archive::open_leased(&container).unwrap();
    let encoded = serde_json::to_vec(&replay.branch_history).unwrap();
    replay.branch_history = serde_json::from_slice(&encoded).unwrap();
    assert_eq!(replay.history_at(2).unwrap(), earlier);
    assert_eq!(replay.history_at(4).unwrap(), latest);

    let BranchRevision::Leased(first_range, _) = replay.branch_history[0].1 else {
        panic!("replayed branch revision was materialized");
    };
    let BranchRevision::Leased(_, second_digest) = replay.branch_history[1].1 else {
        panic!("replayed branch revision was materialized");
    };
    replay.branch_history[1].1 = BranchRevision::Leased(first_range, second_digest);
    assert_eq!(replay.history_at(2).unwrap(), earlier);
    assert_eq!(replay.branch("conversation-1", "main"), Some(&second));
    assert!(matches!(
        replay.history_at(4),
        Err(ArchiveError::Container(
            ContainerError::InvalidFrameReference
        ))
    ));
    assert!(matches!(
        container.append(b"AFTERBAD"),
        Err(ContainerError::WriteRecoveryRequired)
    ));
    drop(container);
    assert_eq!(detached.history_at(4).unwrap(), latest);
}

#[test]
fn file_identity_matches_f03_reference_vector() {
    let id = super::file_id("report.txt", Some("text/plain"), ContentId([0x10; 32]), 123);
    let actual: String = id.iter().map(|byte| format!("{byte:02x}")).collect();
    assert_eq!(
        actual,
        "f88c8992a4741a09f22417bc8fe4ca378ba21ab9d66ae19caeab0e552f6c7a88"
    );
}

#[test]
fn historical_projection_preserves_branch_cuts_tombstones_and_pruned_unavailability() {
    let temp = TestDirectory::new();
    let path = temp.file("archive-history.rel");
    let mut container = Container::create(
        &path,
        ContainerIdentity::reliquary(ReliquaryScope::Project),
        [0xB4; 16],
    )
    .unwrap();
    let mut archive = Archive::empty();
    archive
        .accept_turn(&mut container, turn("user1", None, 1, "first"))
        .unwrap();
    archive
        .put_branch(
            &mut container,
            Branch {
                id: "main".into(),
                conversation_id: "conversation-1".into(),
                leaf_node_id: "user1".into(),
                canonical: true,
            },
        )
        .unwrap();
    archive
        .accept_turn(
            &mut container,
            turn("assistant1", Some("user1"), 2, "second"),
        )
        .unwrap();
    archive
        .put_branch(
            &mut container,
            Branch {
                id: "main".into(),
                conversation_id: "conversation-1".into(),
                leaf_node_id: "assistant1".into(),
                canonical: true,
            },
        )
        .unwrap();
    archive
        .tombstone_conversation(&mut container, "conversation-1")
        .unwrap();

    assert_eq!(archive.history_at(1).unwrap().turns.len(), 1);
    assert!(archive.history_at(1).unwrap().branches.is_empty());
    assert_eq!(
        archive.history_at(2).unwrap().branches[0].leaf_node_id,
        "user1"
    );
    assert_eq!(archive.history_at(3).unwrap().turns.len(), 2);
    assert_eq!(
        archive.history_at(4).unwrap().branches[0].leaf_node_id,
        "assistant1"
    );
    assert!(
        archive
            .history_at(4)
            .unwrap()
            .conversation_tombstones
            .is_empty()
    );
    assert_eq!(
        archive.history_at(5).unwrap().conversation_tombstones.len(),
        1
    );
    assert!(archive.history_at(6).is_err());

    let frames = container.read_frames().unwrap();
    drop(container);
    let copy_path = temp.file("archive-history-pruned.rel");
    let mut copy = Container::create(
        &copy_path,
        ContainerIdentity::reliquary(ReliquaryScope::Project),
        [0xB4; 16],
    )
    .unwrap();
    for frame in frames {
        let transformed = crate::prune_turn_frame(&frame.payload, [0x44; 32])
            .unwrap()
            .filter(|(_, node)| node.id == "user1")
            .map_or(frame.payload, |(bytes, _)| bytes);
        copy.append(&transformed).unwrap();
    }
    copy.sync().unwrap();
    drop(copy);
    let container = Container::open_read_only(&copy_path).unwrap();
    let reopened = Archive::open(&container).unwrap();
    let early = reopened.history_at(1).unwrap();
    assert_eq!(early.turns.len(), 1);
    assert!(early.turns[0].content.is_none());
}

#[test]
fn archive_version_tracks_new_turn_branch_and_episode_across_reopen() {
    let temp = TestDirectory::new();
    let mut container = Container::create(
        temp.file("archive-version.rel"),
        ContainerIdentity::reliquary(ReliquaryScope::Project),
        [0xA6; 16],
    )
    .unwrap();
    let mut archive = Archive::empty();
    let first = turn("user1", None, 1, "question");
    archive.accept_turn(&mut container, first.clone()).unwrap();
    assert_eq!(archive.archive_version(), 1);
    assert_eq!(
        archive.node_archive_version("conversation-1", "user1"),
        Some(1)
    );
    assert!(!archive.accept_turn(&mut container, first).unwrap().inserted);
    assert_eq!(archive.archive_version(), 1);
    archive
        .accept_turn(
            &mut container,
            turn("assistant1", Some("user1"), 2, "answer"),
        )
        .unwrap();
    assert_eq!(archive.archive_version(), 2);
    assert_eq!(
        archive.node_archive_version("conversation-1", "assistant1"),
        Some(2)
    );
    archive
        .put_branch(
            &mut container,
            Branch {
                id: "main".into(),
                conversation_id: "conversation-1".into(),
                leaf_node_id: "assistant1".into(),
                canonical: true,
            },
        )
        .unwrap();
    assert_eq!(archive.archive_version(), 3);
    archive
        .put_episode(
            &mut container,
            "conversation-1",
            "user1",
            "assistant1",
            EpisodeOrigin::Import,
            EpisodeBoundary::ImportEnd,
            2,
        )
        .unwrap();
    assert_eq!(archive.archive_version(), 4);
    container.sync().unwrap();
    let reopened = Archive::open(&container).unwrap();
    assert_eq!(reopened.archive_version(), 4);
    assert_eq!(
        reopened.node_archive_version("conversation-1", "user1"),
        Some(1)
    );
}

#[test]
fn fragment_definitions_are_durable_cut_proofs_and_old_tail_survives_extension() {
    let temp = TestDirectory::new();
    let owner = [0xB6; 16];
    let mut container = Container::create(
        temp.file("fragment-definitions.rel"),
        ContainerIdentity::reliquary(ReliquaryScope::Project),
        owner,
    )
    .unwrap();
    let mut archive = Archive::empty();
    for (id, parent) in [("user1", None), ("assistant1", Some("user1"))] {
        archive
            .accept_turn(&mut container, turn(id, parent, 1, id))
            .unwrap();
    }
    archive
        .put_branch(
            &mut container,
            Branch {
                id: "main".into(),
                conversation_id: "conversation-1".into(),
                leaf_node_id: "assistant1".into(),
                canonical: true,
            },
        )
        .unwrap();
    let config = crate::FragmentConfig {
        turns: 2,
        overlap: 1,
    };
    let published = archive
        .define_branch_fragments(&mut container, "conversation-1", "main", config, true)
        .unwrap();
    assert_eq!(published.len(), 1);
    let definition = published[0].clone();
    assert_eq!(definition.archive_cut, 3);
    let frame_count = container.latest_version();
    assert_eq!(
        archive
            .define_branch_fragments(&mut container, "conversation-1", "main", config, true)
            .unwrap(),
        published
    );
    assert_eq!(container.latest_version(), frame_count);

    archive
        .accept_turn(
            &mut container,
            turn("user2", Some("assistant1"), 2, "later"),
        )
        .unwrap();
    archive
        .put_branch(
            &mut container,
            Branch {
                id: "main".into(),
                conversation_id: "conversation-1".into(),
                leaf_node_id: "user2".into(),
                canonical: true,
            },
        )
        .unwrap();
    container.sync().unwrap();
    let reopened = Archive::open(&container).unwrap();
    assert_eq!(
        reopened.fragment_definition(definition.fragment.id),
        Some(&definition)
    );
}

#[test]
fn leased_replay_proves_multiple_passages_of_one_source_turn() {
    let temp = TestDirectory::new();
    let mut container = Container::create(
        temp.file("fragment-passages.rel"),
        ContainerIdentity::reliquary(ReliquaryScope::Project),
        [0xB7; 16],
    )
    .unwrap();
    let mut archive = Archive::empty();
    let source = "é水".repeat(5_000);
    archive
        .accept_turn(&mut container, turn("user1", None, 1, &source))
        .unwrap();
    archive
        .put_branch(
            &mut container,
            Branch {
                id: "main".into(),
                conversation_id: "conversation-1".into(),
                leaf_node_id: "user1".into(),
                canonical: true,
            },
        )
        .unwrap();
    let parent = archive
        .define_branch_fragments(
            &mut container,
            "conversation-1",
            "main",
            crate::FragmentConfig {
                turns: 1,
                overlap: 0,
            },
            true,
        )
        .unwrap();
    assert_eq!(parent.len(), 1);
    assert!(
        archive
            .define_fragment_passages(&mut container, &[parent[0].fragment.id])
            .unwrap()
            > 1
    );

    let reopened = Archive::open_leased(&container).unwrap();
    assert_eq!(
        reopened.fragment_definitions(),
        archive.fragment_definitions()
    );
}

#[test]
fn import_receipt_binds_source_mapping_to_archive_nodes_branches_and_files() {
    let temp = TestDirectory::new();
    let owner = [0xA7; 16];
    let mut container = Container::create(
        temp.file("archive-import-receipt.rel"),
        ContainerIdentity::reliquary(ReliquaryScope::Project),
        owner,
    )
    .unwrap();
    let mut archive = Archive::open_leased(&container).unwrap();
    let mut source_turn = turn("native-node", None, 1, "private source body");
    source_turn.attachments.push(crate::AttachmentInput {
        filename: "note.txt".into(),
        mime_type: Some("text/plain".into()),
        bytes: b"artifact bytes".to_vec(),
    });
    archive.accept_turn(&mut container, source_turn).unwrap();
    let branch = Branch {
        id: "native-branch".into(),
        conversation_id: "conversation-1".into(),
        leaf_node_id: "native-node".into(),
        canonical: true,
    };
    archive.put_branch(&mut container, branch).unwrap();
    let attachment = archive
        .files_for_source("conversation-1", "native-node")
        .unwrap()[0]
        .clone();
    let receipt = crate::ImportReceipt {
        copied_source_phy: None,
        schema_version: 1,
        owner_uuid: owner,
        import_key: [0x11; 32],
        source_namespace: "provider/account".into(),
        source_format: "schema-1".into(),
        source_digest: [0x11; 32],
        conversations: vec![crate::ImportedConversation {
            source_id: "conversation-source".into(),
            conversation_id: "conversation-1".into(),
            title: Some("Imported title".into()),
            messages: vec![crate::ImportedMessage {
                source_author: None,
                source_id: "message-source".into(),
                revision: "revision-1".into(),
                source_parent_id: None,
                replaces: None,
                deleted: false,
                node_id: Some("native-node".into()),
                fingerprint: [0x22; 32],
                artifacts: vec![crate::ImportedArtifact {
                    source_id: "artifact-source".into(),
                    source_ref: "export/attachment".into(),
                    sha256: attachment.content_id.0,
                    file_id: attachment.id,
                }],
            }],
            branches: vec![crate::ImportedBranch {
                source_id: "branch-source".into(),
                branch_id: "native-branch".into(),
                leaf_node_id: Some("native-node".into()),
                canonical: true,
            }],
        }],
        receipt_digest: [0; 32],
    };
    let accepted = archive
        .put_import_receipt(&mut container, receipt.clone())
        .unwrap();
    assert_ne!(accepted.receipt_digest, [0; 32]);
    assert!(archive.history_at(2).unwrap().import_receipts.is_empty());
    let imported_cut = archive.history_at(3).unwrap();
    assert_eq!(imported_cut.turns[0].node.id, "native-node");
    assert_eq!(imported_cut.branches[0].leaf_node_id, "native-node");
    assert_eq!(imported_cut.import_receipts, vec![accepted.clone()]);
    assert_eq!(
        archive
            .put_import_receipt(&mut container, receipt.clone())
            .unwrap(),
        accepted
    );
    let mut conflicting = receipt.clone();
    conflicting.conversations[0].messages[0].revision = "revision-2".into();
    assert!(matches!(
        archive.put_import_receipt(&mut container, conflicting),
        Err(ArchiveError::ConflictingImportReceipt)
    ));
    let mut invalid = receipt;
    invalid.conversations[0].messages[0].node_id = Some("missing-node".into());
    invalid.import_key = [0x33; 32];
    invalid.source_digest = [0x33; 32];
    assert!(archive.put_import_receipt(&mut container, invalid).is_err());
    container.sync().unwrap();
    let reopened = Archive::open(&container).unwrap();
    assert_eq!(
        reopened.import_receipt(&accepted.import_key).unwrap(),
        Some(Cow::Borrowed(&accepted))
    );
    assert_eq!(reopened.history_at(3).unwrap(), imported_cut);
    assert!(matches!(
        archive.import_receipt(&accepted.import_key).unwrap(),
        Some(Cow::Owned(receipt)) if receipt == accepted
    ));
    let encoded = encode_import_receipt(&accepted).unwrap();
    container.append(&encoded).unwrap();
    let mut wrapped = accepted.clone();
    wrapped.import_key = [0x44; 32];
    wrapped.source_digest = wrapped.import_key;
    wrapped.receipt_digest = import_receipt_digest(&wrapped).unwrap();
    let body = encode_import_receipt(&wrapped).unwrap();
    let global = container.reserve_version(None).unwrap();
    container
        .append_bound_publication_envelope(
            global,
            &crate::publication::encode(4, crate::publication::Body::Applying(&body)),
        )
        .unwrap();
    container.sync().unwrap();

    let mut leased = Archive::open_leased(&container).unwrap();
    assert_eq!(leased.import_receipt_count(), 2);
    assert_eq!(
        leased.import_receipt_archive_version(&accepted.import_key),
        Some(3)
    );
    assert_eq!(
        leased.import_receipts().unwrap(),
        [accepted.clone(), wrapped.clone()]
    );
    assert_eq!(leased.history_at(3).unwrap(), imported_cut);
    assert!(leased.import_receipt_covers_conversation("conversation-1"));
    assert_eq!(
        leased.conversation_title("conversation-1"),
        Some("Imported title")
    );
    let reference = leased
        .imported_turn_reference("conversation-1", "native-node")
        .unwrap()
        .unwrap();
    assert_eq!(reference.get().2.source_id, "message-source");
    drop(reference);

    let slot = leased.import_receipts.remove(&wrapped.import_key).unwrap();
    let projection = serde_json::to_string(&slot).unwrap();
    assert!(!projection.contains("message-source"));
    let slot = serde_json::from_str(&projection).unwrap();
    leased.import_receipts.insert(wrapped.import_key, slot);
    assert!(matches!(
        leased.import_receipt(&wrapped.import_key).unwrap(),
        Some(Cow::Owned(receipt)) if receipt == wrapped
    ));

    let slot = leased.import_receipts.remove(&wrapped.import_key).unwrap();
    leased.import_receipts.insert([0x77; 32], slot);
    assert!(matches!(
        leased.import_receipt(&[0x77; 32]),
        Err(ArchiveError::CorruptRecord(
            "import receipt backing mismatch"
        ))
    ));
    assert!(matches!(
        container.append(b"AFTERBAD"),
        Err(ContainerError::WriteRecoveryRequired)
    ));
}

#[test]
fn rewind_replays_the_copied_branch_without_removing_shared_branch_evidence() {
    let temp = TestDirectory::new();
    let owner = [0x44; 16];
    let mut container = Container::create(
        temp.file("rewind.rel"),
        ContainerIdentity::reliquary(ReliquaryScope::Project),
        owner,
    )
    .unwrap();
    let mut archive = Archive::open(&container).unwrap();
    let conversation = "conversation-1";
    for (id, parent) in [
        ("root", None),
        ("shared", Some("root")),
        ("removed", Some("shared")),
        ("independent", Some("shared")),
    ] {
        archive
            .accept_turn(&mut container, turn(id, parent, 1, id))
            .unwrap();
    }
    for (id, leaf, canonical) in [("main", "removed", true), ("fork", "independent", false)] {
        archive
            .put_branch(
                &mut container,
                Branch {
                    id: id.into(),
                    conversation_id: conversation.into(),
                    leaf_node_id: leaf.into(),
                    canonical,
                },
            )
            .unwrap();
    }
    let source_sha256 = [0x11; 32];
    archive
        .put_import_receipt(
            &mut container,
            ImportReceipt {
                copied_source_phy: None,
                schema_version: 1,
                owner_uuid: owner,
                import_key: source_sha256,
                source_namespace: "copy/principal".into(),
                source_format: crate::HERMES_COPIED_SOURCE_FORMAT.into(),
                source_digest: source_sha256,
                conversations: vec![crate::ImportedConversation {
                    source_id: "test-source".into(),
                    conversation_id: conversation.into(),
                    title: None,
                    messages: ["root", "shared", "removed"]
                        .into_iter()
                        .map(|uid| crate::ImportedMessage {
                            source_author: None,
                            source_id: uid.into(),
                            revision: "import".into(),
                            source_parent_id: None,
                            replaces: None,
                            deleted: false,
                            node_id: Some(uid.into()),
                            fingerprint: [0x22; 32],
                            artifacts: Vec::new(),
                        })
                        .collect(),
                    branches: vec![crate::ImportedBranch {
                        source_id: "main".into(),
                        branch_id: "main".into(),
                        leaf_node_id: Some("removed".into()),
                        canonical: true,
                    }],
                }],
                receipt_digest: [0; 32],
            },
        )
        .unwrap();

    let prior_version = archive.archive_version();
    let request = crate::CopiedSourceChangeRequest {
        namespace: "copy/principal".into(),
        source_id: "test-source".into(),
        conversation_id: conversation.into(),
        source_sha256,
        event_id: "rewind".into(),
        change: crate::CopiedSourceChange::Rewind {
            last_surviving_message_uid: Some("root".into()),
        },
    };
    let receipt = archive
        .publish_copied_source_change(&mut container, request.clone())
        .unwrap();
    assert_eq!(receipt.archive_version, prior_version + 1);
    assert_eq!(
        archive
            .publish_copied_source_change(&mut container, request)
            .unwrap(),
        receipt
    );

    let reopened = Archive::open(&container).unwrap();
    assert!(!reopened.source_removed_at(conversation, "removed", prior_version));
    assert!(reopened.source_removed_at(conversation, "removed", receipt.archive_version));
    assert!(!reopened.source_removed(conversation, "shared"));
    assert_eq!(
        reopened.branch(conversation, "main").unwrap().leaf_node_id,
        "root"
    );
    assert_eq!(
        reopened.branch(conversation, "fork").unwrap().leaf_node_id,
        "independent"
    );
    assert_eq!(
        reopened.branch_turns(conversation, "fork").unwrap().len(),
        3
    );
    assert!(
        reopened
            .bounded_search(Some(conversation), "removed", 1, None)
            .unwrap()
            .turns
            .is_empty()
    );
    assert_eq!(
        reopened
            .history_at(prior_version)
            .unwrap()
            .import_receipts
            .len(),
        1
    );
}

#[test]
fn bounded_episode_and_conversation_range_are_complete_and_size_limited() {
    let temp = TestDirectory::new();
    let mut container = Container::create(
        temp.file("bounded-evidence.rel"),
        ContainerIdentity::reliquary(ReliquaryScope::Project),
        [0xA5; 16],
    )
    .unwrap();
    let mut archive = Archive::empty();
    for (id, parent, time, content) in [
        ("u1", None, 10, "first evidence"),
        ("a1", Some("u1"), 20, "second evidence"),
        ("u2", Some("a1"), 30, "third evidence"),
    ] {
        archive
            .accept_turn(&mut container, turn(id, parent, time, content))
            .unwrap();
    }
    let episode = archive
        .put_episode(
            &mut container,
            "conversation-1",
            "u1",
            "a1",
            EpisodeOrigin::Live,
            EpisodeBoundary::Explicit,
            21,
        )
        .unwrap();

    let turns = archive
        .bounded_episode_turns(episode, 2, 128)
        .unwrap()
        .unwrap();
    assert_eq!(
        turns
            .iter()
            .map(|turn| turn.content.as_str())
            .collect::<Vec<_>>(),
        ["first evidence", "second evidence",]
    );
    assert!(matches!(
        archive.bounded_episode_turns(episode, 1, 128),
        Err(ArchiveError::EvidenceLimitExceeded)
    ));
    assert!(matches!(
        archive.bounded_episode_turns(episode, 2, 10),
        Err(ArchiveError::EvidenceLimitExceeded)
    ));
    let range = archive
        .bounded_conversation_range("conversation-1", "a1", "u2", 2, 128)
        .unwrap();
    assert_eq!(range.len(), 2);
    assert_eq!(range[0].node_id, "a1");
    assert_eq!(range[1].node_id, "u2");
    assert!(matches!(
        archive.bounded_conversation_range("conversation-1", "u2", "a1", 2, 128),
        Err(ArchiveError::InvalidEpisodeRange)
    ));
}

#[test]
fn insomnia_reads_large_imported_single_turn_with_full_text() {
    let temp = TestDirectory::new();
    let mut container = Container::create(
        temp.file("large-insomnia-episode.rel"),
        ContainerIdentity::reliquary(ReliquaryScope::Project),
        [0xA5; 16],
    )
    .unwrap();
    let mut archive = Archive::empty();
    let content = "x".repeat(crate::MAX_IMPORT_TURN_BYTES);
    archive
        .accept_turn(&mut container, turn("large", None, 10, &content))
        .unwrap();
    archive
        .accept_turn(&mut container, turn("next", Some("large"), 20, "next turn"))
        .unwrap();
    let episode = archive
        .put_episode(
            &mut container,
            "conversation-1",
            "large",
            "large",
            EpisodeOrigin::Import,
            EpisodeBoundary::ImportEnd,
            10,
        )
        .unwrap();
    let multi = archive
        .put_episode(
            &mut container,
            "conversation-1",
            "large",
            "next",
            EpisodeOrigin::Import,
            EpisodeBoundary::ImportEnd,
            20,
        )
        .unwrap();

    let exact = archive.insomnia_episode_turns(episode).unwrap().unwrap();
    assert_eq!(exact.len(), 1);
    assert_eq!(exact[0].content, content);
    assert!(matches!(
        archive.bounded_episode_turns(episode, MAX_EVIDENCE_TURNS, MAX_EVIDENCE_RESULT_BYTES),
        Err(ArchiveError::EvidenceLimitExceeded)
    ));
    assert!(matches!(
        archive.insomnia_episode_turns(multi),
        Err(ArchiveError::EvidenceLimitExceeded)
    ));
}

#[test]
fn bounded_archive_search_respects_owner_conversation_cutoff_and_result_bounds() {
    let temp = TestDirectory::new();
    let mut container = Container::create(
        temp.file("bounded-search.rel"),
        ContainerIdentity::reliquary(ReliquaryScope::Project),
        [0xA5; 16],
    )
    .unwrap();
    let mut archive = Archive::empty();
    archive
        .accept_turn(&mut container, turn("u1", None, 10, "needle in first"))
        .unwrap();
    archive
        .accept_turn(
            &mut container,
            turn("a1", Some("u1"), 20, "needle in future"),
        )
        .unwrap();
    let mut other = turn("other", None, 5, "needle in another conversation");
    other.conversation_id = "conversation-2".into();
    archive.accept_turn(&mut container, other).unwrap();

    let historical = archive
        .bounded_search(Some("conversation-1"), "needle", 5, Some(15))
        .unwrap();
    assert_eq!(historical.turns.len(), 1);
    assert_eq!(historical.turns[0].0, "conversation-1");
    assert_eq!(historical.turns[0].1.node_id, "u1");
    assert!(!historical.truncated);

    let limited = archive
        .bounded_search(Some("conversation-1"), "needle", 1, None)
        .unwrap();
    assert_eq!(limited.turns.len(), 1);
    assert!(limited.truncated);
    assert!(matches!(
        archive.bounded_search(None, "needle", MAX_EVIDENCE_SEARCH_RESULTS + 1, None),
        Err(ArchiveError::InvalidField("evidence search"))
    ));
    let before_first = archive.bounded_search(None, "needle", 1, Some(4)).unwrap();
    assert!(before_first.turns.is_empty());
    assert!(!before_first.truncated);
}

#[test]
fn bounded_archive_search_does_not_return_over_budget_text() {
    let temp = TestDirectory::new();
    let mut container = Container::create(
        temp.file("bounded-search-size.rel"),
        ContainerIdentity::reliquary(ReliquaryScope::Project),
        [0xA5; 16],
    )
    .unwrap();
    let mut archive = Archive::empty();
    let content = format!("needle{}", "x".repeat(MAX_EVIDENCE_RESULT_BYTES));
    archive
        .accept_turn(&mut container, turn("u1", None, 10, &content))
        .unwrap();

    let result = archive.bounded_search(None, "needle", 1, None).unwrap();
    assert!(result.turns.is_empty());
    assert!(result.truncated);
}

#[test]
fn accepted_turns_branches_episodes_and_owner_identity_reopen_exactly() {
    let temp = TestDirectory::new();
    let path = temp.file("archive.rel");
    let mut container = Container::create(
        &path,
        ContainerIdentity::reliquary(ReliquaryScope::Project),
        [0xA5; 16],
    )
    .unwrap();
    let owner_id = container.owner_id();
    let mut archive = Archive::empty();

    assert!(
        archive
            .accept_turn(&mut container, turn("user-root", None, 10, "prompt\0bytes"))
            .unwrap()
            .inserted
    );
    assert!(
        archive
            .accept_turn(
                &mut container,
                turn("assistant-left", Some("user-root"), 20, "left reply"),
            )
            .unwrap()
            .inserted
    );
    assert!(
        archive
            .accept_turn(
                &mut container,
                turn("assistant-right", Some("user-root"), 30, "right reply"),
            )
            .unwrap()
            .inserted
    );
    let mut non_turn = turn("tool-event", Some("user-root"), 35, "tool evidence");
    non_turn.role = "tool".into();
    let non_turn = archive.accept_turn(&mut container, non_turn).unwrap();
    assert_eq!(non_turn.activity_position, None);
    assert_eq!(non_turn.rel_turn_count, 3);
    assert!(
        archive
            .accept_turn(
                &mut container,
                turn("user-followup", Some("assistant-left"), 40, "follow up"),
            )
            .unwrap()
            .inserted
    );

    assert_eq!(archive.rel_turn_count(), 4);
    assert_eq!(
        archive
            .accepted_turn_sources()
            .iter()
            .map(|source| (source.node_id.as_str(), source.activity_position))
            .collect::<Vec<_>>(),
        [
            ("user-root", Some(1)),
            ("assistant-left", Some(2)),
            ("assistant-right", Some(3)),
            ("tool-event", None),
            ("user-followup", Some(4)),
        ]
    );
    assert_eq!(
        archive.activity_position_for_turn("conversation-1", "assistant-right"),
        Some(3)
    );
    let retry = archive
        .accept_turn(&mut container, turn("user-root", None, 10, "prompt\0bytes"))
        .unwrap();
    assert!(!retry.inserted);
    assert_eq!(retry.activity_position, Some(1));
    assert_eq!(retry.rel_turn_count, 4);

    assert!(
        archive
            .put_branch(
                &mut container,
                Branch {
                    id: "main".into(),
                    conversation_id: "conversation-1".into(),
                    leaf_node_id: "assistant-left".into(),
                    canonical: true,
                },
            )
            .unwrap()
    );
    assert!(
        archive
            .put_branch(
                &mut container,
                Branch {
                    id: "alternate".into(),
                    conversation_id: "conversation-1".into(),
                    leaf_node_id: "assistant-right".into(),
                    canonical: false,
                },
            )
            .unwrap()
    );
    assert!(
        archive
            .put_branch(
                &mut container,
                Branch {
                    id: "main".into(),
                    conversation_id: "conversation-1".into(),
                    leaf_node_id: "user-followup".into(),
                    canonical: true,
                },
            )
            .unwrap()
    );
    let episode_id = archive
        .put_episode(
            &mut container,
            "conversation-1",
            "assistant-left",
            "user-followup",
            EpisodeOrigin::Live,
            EpisodeBoundary::Explicit,
            50,
        )
        .unwrap();
    container.sync().unwrap();
    drop(archive);
    drop(container);

    let reopened_container = Container::open_read_only_as(&path, FileKind::Reliquary).unwrap();
    assert_eq!(reopened_container.owner_id(), owner_id);
    let reopened = Archive::open(&reopened_container).unwrap();
    assert_eq!(reopened.owner_id(), Some(owner_id));
    assert_eq!(reopened.node_count(), 5);
    assert_eq!(reopened.rel_turn_count(), 4);
    assert_eq!(
        reopened.activity_position_for_turn("conversation-1", "user-followup"),
        Some(4)
    );
    assert_eq!(
        reopened
            .accepted_turn_sources()
            .iter()
            .map(|source| (source.node_id.as_str(), source.activity_position))
            .collect::<Vec<_>>(),
        [
            ("user-root", Some(1)),
            ("assistant-left", Some(2)),
            ("assistant-right", Some(3)),
            ("tool-event", None),
            ("user-followup", Some(4)),
        ]
    );
    assert_eq!(reopened.branches().len(), 2);
    let fragments = reopened
        .branch_fragment_windows(
            "conversation-1",
            "main",
            crate::FragmentConfig {
                turns: 2,
                overlap: 1,
            },
            true,
        )
        .unwrap();
    assert_eq!(
        fragments
            .iter()
            .map(|f| (f.start_node_id.as_str(), f.end_node_id.as_str()))
            .collect::<Vec<_>>(),
        [
            ("user-root", "assistant-left"),
            ("assistant-left", "user-followup")
        ]
    );
    assert_eq!(reopened.episodes().len(), 1);
    assert_eq!(reopened.episode(episode_id).unwrap().finalized_at_ns, 50);
    let episode_turns = reopened.episode_turns(episode_id).unwrap().unwrap();
    assert_eq!(
        episode_turns
            .iter()
            .map(|turn| turn.node_id.as_str())
            .collect::<Vec<_>>(),
        ["assistant-left", "user-followup"]
    );
    assert_eq!(episode_turns[0].content, "left reply");

    let main = reopened.branch_turns("conversation-1", "main").unwrap();
    assert_eq!(
        main.iter()
            .map(|turn| turn.node_id.as_str())
            .collect::<Vec<_>>(),
        ["user-root", "assistant-left", "user-followup"]
    );
    assert_eq!(main[0].content, "prompt\0bytes");
    assert_eq!(main[1].role, "assistant");
    assert_eq!(main[1].principal_id.as_deref(), Some("principal-7"));
    assert_eq!(main[2].timestamp_ns, 40);
    let alternate = reopened
        .branch_turns("conversation-1", "alternate")
        .unwrap();
    assert_eq!(
        alternate
            .iter()
            .map(|turn| turn.node_id.as_str())
            .collect::<Vec<_>>(),
        ["user-root", "assistant-right"]
    );
    assert_eq!(alternate[1].content, "right reply");
}

#[test]
fn accepted_source_attachments_and_source_timestamp_survive_reopen() {
    let temp = TestDirectory::new();
    let path = temp.file("source-attachments.rel");
    let mut container = Container::create(
        &path,
        ContainerIdentity::reliquary(ReliquaryScope::Project),
        [0xA6; 16],
    )
    .unwrap();
    let mut archive = Archive::empty();
    let mut input = turn("user-with-file", None, -123, "message");
    input.attachments.push(AttachmentInput {
        filename: "evidence.bin".into(),
        mime_type: Some("application/octet-stream".into()),
        bytes: vec![0, 1, 2, 255],
    });
    let accepted = archive.accept_turn(&mut container, input.clone()).unwrap();
    assert!(accepted.inserted);
    let files = archive
        .files_for_source("conversation-1", "user-with-file")
        .unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].filename, "evidence.bin");
    assert_eq!(
        files[0].mime_type.as_deref(),
        Some("application/octet-stream")
    );
    assert_eq!(files[0].bytes, vec![0, 1, 2, 255]);
    assert_eq!(
        archive.accept_turn(&mut container, input).unwrap().inserted,
        false
    );

    let reopened = Archive::open(&container).unwrap();
    assert_eq!(
        reopened
            .files_for_source("conversation-1", "user-with-file")
            .unwrap(),
        files
    );
    assert_eq!(
        reopened
            .node("conversation-1", "user-with-file")
            .unwrap()
            .timestamp_ns,
        -123
    );
}

#[test]
fn duplicate_source_attachment_rejected_before_append() {
    let temp = TestDirectory::new();
    let path = temp.file("duplicate-source-attachments.rel");
    let mut container = Container::create(
        &path,
        ContainerIdentity::reliquary(ReliquaryScope::Project),
        [0xA7; 16],
    )
    .unwrap();
    let mut archive = Archive::empty();
    let mut input = turn("user-duplicate-file", None, 1, "message");
    let attachment = AttachmentInput {
        filename: "same.bin".into(),
        mime_type: None,
        bytes: vec![7, 8],
    };
    input.attachments = vec![attachment.clone(), attachment];
    let before = container.read_frames().unwrap().len();
    assert!(matches!(
        archive.accept_turn(&mut container, input),
        Err(ArchiveError::DuplicateAttachment)
    ));
    assert_eq!(container.read_frames().unwrap().len(), before);
}

#[test]
fn attachment_content_is_published_once_and_shared_by_source_links() {
    let temp = TestDirectory::new();
    let path = temp.file("deduplicated-source-attachments.rel");
    let mut container = Container::create(
        &path,
        ContainerIdentity::reliquary(ReliquaryScope::Project),
        [0xA8; 16],
    )
    .unwrap();
    let mut archive = Archive::empty();
    let bytes = vec![4, 5, 6];
    let mut first = turn("user-file-a", None, 1, "first");
    first.attachments.push(AttachmentInput {
        filename: "shared.bin".into(),
        mime_type: None,
        bytes: bytes.clone(),
    });
    archive.accept_turn(&mut container, first).unwrap();
    let mut second = turn("user-file-b", Some("user-file-a"), 2, "second");
    second.attachments.push(AttachmentInput {
        filename: "shared.bin".into(),
        mime_type: None,
        bytes: bytes.clone(),
    });
    archive.accept_turn(&mut container, second).unwrap();
    let blob_count = container
        .read_frames()
        .unwrap()
        .iter()
        .filter(|frame| frame.payload.starts_with(b"RELFILE1"))
        .count();
    assert_eq!(blob_count, 1);
    let reopened = Archive::open(&container).unwrap();
    assert_eq!(
        reopened
            .files_for_source("conversation-1", "user-file-a")
            .unwrap()[0]
            .bytes,
        bytes
    );
    assert_eq!(
        reopened
            .files_for_source("conversation-1", "user-file-b")
            .unwrap()[0]
            .bytes,
        bytes
    );
}

#[test]
fn project_attachment_preserves_immutable_provenance_without_copying_vcs_bytes() {
    let temp = TestDirectory::new();
    let path = temp.file("project-source-attachment.rel");
    let mut container = Container::create(
        &path,
        ContainerIdentity::reliquary(ReliquaryScope::Project),
        [0xA9; 16],
    )
    .unwrap();
    let mut archive = Archive::empty();
    let content_id = ContentId([0x42; 32]);
    let reference = ProjectFileRef {
        revision: ProjectRevisionRef {
            repository: ProjectRepositoryRef {
                kind: ProjectRepositoryKind::Git,
                repository_id: "repo-17".into(),
                project_path: "workspace/app".into(),
            },
            revision: "a1b2c3d4".into(),
        },
        path: "workspace/app/src/main.rs".into(),
        content_hash: Some(content_id.0),
    };
    let mut input = turn("user-project-file", None, 51, "review this");
    input.project_attachments.push(ProjectAttachmentInput {
        filename: "main.rs".into(),
        mime_type: Some("text/rust".into()),
        content_id,
        byte_length: 31,
        reference: reference.clone(),
    });
    archive.accept_turn(&mut container, input).unwrap();
    let attached = archive
        .files_for_source("conversation-1", "user-project-file")
        .unwrap();
    assert_eq!(attached.len(), 1);
    assert_eq!(attached[0].project_reference.as_ref(), Some(&reference));
    assert!(attached[0].bytes.is_empty());

    let reopened = Archive::open(&container).unwrap();
    let attached = reopened
        .files_for_source("conversation-1", "user-project-file")
        .unwrap();
    assert_eq!(attached.len(), 1);
    assert_eq!(attached[0].project_reference.as_ref(), Some(&reference));
    assert!(attached[0].bytes.is_empty());
}

#[test]
fn retained_project_backing_uses_its_physical_global_cut() {
    let temp = TestDirectory::new();
    let path = temp.file("retained-project-backing.rel");
    let wrong_cut_path = temp.file("wrong-project-backing-cut.rel");
    let wrapped_path = temp.file("wrapped-project-backing.rel");
    let mut container = Container::create(
        &path,
        ContainerIdentity::reliquary(ReliquaryScope::Project),
        [0xA9; 16],
    )
    .unwrap();
    let mut archive = Archive::empty();
    let content_id = ContentId([42; 32]);
    let reference = ProjectFileRef {
        revision: ProjectRevisionRef {
            repository: ProjectRepositoryRef {
                kind: ProjectRepositoryKind::Git,
                repository_id: "repo-17".into(),
                project_path: "project".into(),
            },
            revision: "a1b2c3d4".into(),
        },
        path: "project/file.txt".into(),
        content_hash: Some(content_id.0),
    };
    let mut input = turn("user-project-file", None, 51, "review this");
    input.project_attachments.push(ProjectAttachmentInput {
        filename: "file.txt".into(),
        mime_type: None,
        content_id,
        byte_length: 31,
        reference: reference.clone(),
    });
    archive
        .accept_turn_at(
            &mut container,
            input,
            Some(ArchivePublicationCoordinate {
                archive_version: 1,
                global_version: 1,
                transaction_time_ns: Some(51),
                bound_reservation: false,
            }),
        )
        .unwrap();
    let attachment = archive
        .files_for_source("conversation-1", "user-project-file")
        .unwrap()[0]
        .clone();
    assert_eq!(container.reserve_version(Some(63)).unwrap(), 2);
    container.sync().unwrap();
    drop(container);
    std::fs::copy(&path, &wrong_cut_path).unwrap();
    std::fs::copy(&path, &wrapped_path).unwrap();
    let body_at = |version: u64| {
        [
            crate::PROJECT_BACKING_MARKER.as_slice(),
            &version.to_le_bytes(),
            &attachment.id,
            &content_id.0,
        ]
        .concat()
    };

    let mut container = Container::open_writer_as(&path, FileKind::Reliquary).unwrap();
    let body = body_at(2);
    container.append(&body).unwrap();
    let archive = Archive::open(&container).unwrap();
    let binding = crate::ProjectBackingBinding {
        global_version: 2,
        attachment_id: attachment.id,
        content_id,
    };
    assert_eq!(archive.project_backing_bindings(), &[binding]);
    assert_eq!(
        archive.project_backing_at_global_cut(attachment.id, 1),
        None
    );
    assert_eq!(
        archive.project_backing_at_global_cut(attachment.id, 2),
        Some(&binding)
    );
    let head = archive
        .files_for_source("conversation-1", "user-project-file")
        .unwrap();
    assert_eq!(head[0].project_reference.as_ref(), Some(&reference));
    assert!(head[0].bytes.is_empty());
    container.append(&body).unwrap();
    assert!(matches!(
        Archive::open(&container),
        Err(ArchiveError::CorruptRecord(
            "duplicate project backing record"
        ))
    ));

    let mut wrong = Container::open_writer_as(&wrong_cut_path, FileKind::Reliquary).unwrap();
    wrong.append(&body_at(3)).unwrap();
    assert_eq!(wrong.reserve_version(None).unwrap(), 3);
    assert!(matches!(
        Archive::open(&wrong),
        Err(ArchiveError::CorruptRecord(
            "project backing does not match the physical global frontier"
        ))
    ));

    let mut wrapped = Container::open_writer_as(&wrapped_path, FileKind::Reliquary).unwrap();
    wrapped
        .append_publication_envelope(&body_at(3), None)
        .unwrap();
    assert!(matches!(
        Archive::open(&wrapped),
        Err(ArchiveError::CorruptRecord(
            "wrapped project backing record"
        ))
    ));
}

#[test]
fn project_attachment_must_stay_within_project_subtree() {
    let temp = TestDirectory::new();
    let path = temp.file("invalid-project-source-attachment.rel");
    let mut container = Container::create(
        &path,
        ContainerIdentity::reliquary(ReliquaryScope::Project),
        [0xAA; 16],
    )
    .unwrap();
    let mut archive = Archive::empty();
    let mut input = turn("user-outside-project", None, 52, "review this");
    input.project_attachments.push(ProjectAttachmentInput {
        filename: "outside.rs".into(),
        mime_type: None,
        content_id: ContentId([0x43; 32]),
        byte_length: 9,
        reference: ProjectFileRef {
            revision: ProjectRevisionRef {
                repository: ProjectRepositoryRef {
                    kind: ProjectRepositoryKind::Lore,
                    repository_id: "repo-18".into(),
                    project_path: "workspace/app".into(),
                },
                revision: "rev-1".into(),
            },
            path: "other/outside.rs".into(),
            content_hash: None,
        },
    });
    let before = container.read_frames().unwrap().len();
    assert!(matches!(
        archive.accept_turn(&mut container, input),
        Err(ArchiveError::InvalidField(_))
    ));
    assert_eq!(container.read_frames().unwrap().len(), before);
}

#[test]
fn retries_are_idempotent_and_conflicts_do_not_publish() {
    let temp = TestDirectory::new();
    let path = temp.file("idempotency.rel");
    let mut container = Container::create(
        &path,
        ContainerIdentity::reliquary(ReliquaryScope::Project),
        [0xB6; 16],
    )
    .unwrap();
    let mut archive = Archive::empty();
    let root = turn("root", None, 1, "accepted");
    assert!(
        archive
            .accept_turn(&mut container, root.clone())
            .unwrap()
            .inserted
    );
    let frame_count = container.read_frames().unwrap().len();
    assert!(!archive.accept_turn(&mut container, root).unwrap().inserted);
    assert_eq!(container.read_frames().unwrap().len(), frame_count);

    let conflict = archive.accept_turn(&mut container, turn("root", None, 1, "changed"));
    assert!(matches!(conflict, Err(ArchiveError::ConflictingNode)));
    let missing_parent = archive.accept_turn(
        &mut container,
        turn("orphan", Some("missing"), 2, "not accepted"),
    );
    assert!(matches!(missing_parent, Err(ArchiveError::MissingParent)));
    assert_eq!(container.read_frames().unwrap().len(), frame_count);
}

#[test]
fn archive_state_cannot_be_written_to_a_different_container_owner() {
    let temp = TestDirectory::new();
    let first_path = temp.file("first.rel");
    let second_path = temp.file("second.rel");
    let mut first = Container::create(
        &first_path,
        ContainerIdentity::reliquary(ReliquaryScope::Project),
        [0xC7; 16],
    )
    .unwrap();
    let mut archive = Archive::empty();
    archive
        .accept_turn(&mut first, turn("root", None, 1, "owner one"))
        .unwrap();
    let mut second = Container::create(
        &second_path,
        ContainerIdentity::reliquary(ReliquaryScope::Project),
        [0xD8; 16],
    )
    .unwrap();

    assert!(matches!(
        archive.accept_turn(&mut second, turn("child", Some("root"), 2, "wrong owner")),
        Err(ArchiveError::WrongOwner)
    ));
    assert!(second.read_frames().unwrap().is_empty());
}

#[test]
fn fresh_projection_replays_existing_history_before_accepting() {
    let temp = TestDirectory::new();
    let path = temp.file("existing.rel");
    let mut container = Container::create(
        &path,
        ContainerIdentity::reliquary(ReliquaryScope::Project),
        [0xE1; 16],
    )
    .unwrap();
    let mut first = Archive::empty();
    first
        .accept_turn(&mut container, turn("root", None, 1, "original"))
        .unwrap();
    let before = container.read_frames().unwrap().len();
    let mut fresh = Archive::empty();
    assert!(matches!(
        fresh.accept_turn(&mut container, turn("root", None, 1, "conflict")),
        Err(ArchiveError::ConflictingNode)
    ));
    assert_eq!(container.read_frames().unwrap().len(), before);
    let accepted = fresh
        .accept_turn(&mut container, turn("child", Some("root"), 2, "next"))
        .unwrap();
    assert_eq!(accepted.activity_position, Some(2));
    assert_eq!(Archive::open(&container).unwrap().node_count(), 2);
}

#[test]
fn archive_rejects_other_rel_scope_with_same_owner_id() {
    let temp = TestDirectory::new();
    let mut first = Container::create(
        &temp.file("project.rel"),
        ContainerIdentity::reliquary(ReliquaryScope::Project),
        [0xED; 16],
    )
    .unwrap();
    let mut archive = Archive::empty();
    archive
        .accept_turn(&mut first, turn("root", None, 1, "first"))
        .unwrap();
    let mut other = Container::create(
        &temp.file("organization.rel"),
        ContainerIdentity::reliquary(ReliquaryScope::Organization),
        [0xED; 16],
    )
    .unwrap();
    assert!(matches!(
        archive.accept_turn(&mut other, turn("other", None, 2, "wrong")),
        Err(ArchiveError::WrongOwner)
    ));
    assert!(matches!(
        archive.validate_owner(&other),
        Err(ArchiveError::WrongOwner)
    ));
    assert!(other.read_frames().unwrap().is_empty());
}

#[test]
fn archive_replay_has_no_binding_for_versioned_turn_envelopes() {
    let temp = TestDirectory::new();
    let owner = ContainerIdentity::reliquary(ReliquaryScope::Project);
    let node = Node {
        id: "user1".into(),
        conversation_id: "conversation-1".into(),
        parent_id: None,
        role: "user".into(),
        principal_id: None,
        timestamp_ns: 9,
        content_id: ContentId(Sha256::digest(b"body").into()),
    };
    let body = encode_turn(&node, "body", &[]).unwrap();
    for global in [1, 2] {
        let path = temp.file(&format!("archive-binding-{global}.rel"));
        let mut writer = Container::create(&path, owner, [0xB4; 16]).unwrap();
        assert_eq!(writer.reserve_version(Some(5)).unwrap(), 1);
        assert_eq!(writer.reserve_version(Some(7)).unwrap(), 2);
        let object = writer
            .append_bound_publication_envelope(global, &body)
            .unwrap();
        writer.sync().unwrap();
        drop(writer);

        let reader = Container::open_read_only(&path).unwrap();
        let frame = reader
            .read_frames()
            .unwrap()
            .into_iter()
            .find(|frame| frame.object == object)
            .unwrap();
        let envelope = reliquary_container::decode_publication(&frame.payload)
            .unwrap()
            .unwrap();
        assert_eq!(envelope.version, global);
        assert_eq!(envelope.body, body);
        let archive = Archive::open(&reader).unwrap();
        assert_eq!(archive.archive_version(), 0);
        assert!(archive.node("conversation-1", "user1").is_none());
    }

    let path = temp.file("plain-archive-turn.rel");
    let mut writer = Container::create(&path, owner, [0xB4; 16]).unwrap();
    writer.append(&body).unwrap();
    writer.sync().unwrap();
    drop(writer);
    let reader = Container::open_read_only(&path).unwrap();
    let archive = Archive::open(&reader).unwrap();
    assert_eq!(archive.archive_version(), 1);
    assert_eq!(archive.node("conversation-1", "user1"), Some(&node));
}

#[test]
fn current_archive_replay_refuses_a_repeat_without_an_accepted_origin() {
    use crate::publication::{Body, encode};

    let temp = TestDirectory::new();
    let path = temp.file("forged-archive-origin.rel");
    let mut writer = Container::create(
        &path,
        ContainerIdentity::reliquary(ReliquaryScope::Project),
        [0xB4; 16],
    )
    .unwrap();
    let mut archive = Archive::empty();
    archive
        .accept_turn(&mut writer, turn("user1", None, 1, "plain turn"))
        .unwrap();
    let version = writer.reserve_version(Some(-7)).unwrap();
    // The reservation is valid physically; a plain turn has no bound origin.
    writer
        .append_bound_publication_envelope(version, &encode(2, Body::Repeat(1)))
        .unwrap();
    writer.sync().unwrap();
    drop(writer);

    let reopened = Container::open_read_only(&path).unwrap();
    assert_eq!(reopened.transaction_time_ns(version), Some(-7));
    assert!(matches!(
        Archive::open(&reopened),
        Err(ArchiveError::CorruptRecord(
            "invalid Archive publication coordinate"
        ))
    ));
}
