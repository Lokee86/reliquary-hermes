//! Native conversation Archive persistence over the physical REL Container.
//!
//! Archive owns accepted-turn, branch, and Episode semantics. Container owns
//! framing and bytes; Archive has no dependency on application or other owners.

mod archive;
mod codec;
mod embedding_redaction;
pub use embedding_redaction::redact_embedding_text;
mod echo_codec;
mod echo_model;
mod echo_store;
mod fragment;
mod lexical;
mod model;
mod publication;
mod retained;

pub use retained::{
    ConversationPolicy, PROJECT_BACKING_MARKER, PROJECT_CORRELATION_MARKER, ProjectBackingBinding,
    ProjectCorrelation, RepositoryManagement, RetainedArchivePublication, RetainedArchiveValue,
};

pub use archive::{
    Archive, ArchiveReplayFrame, ArchiveSearchResult, ImportReceiptIdentity, ImportedTurnReference,
    MAX_EVIDENCE_RESULT_BYTES, MAX_EVIDENCE_SEARCH_BYTES, MAX_EVIDENCE_SEARCH_RESULTS,
    MAX_EVIDENCE_SEARCH_SCAN, MAX_EVIDENCE_TURNS, MAX_IMPORT_TURN_BYTES,
};
pub use echo_model::{EchoError, EchoEvent, EchoEventKind};
pub use echo_store::EchoStore;
pub use fragment::{
    Fragment, FragmentConfig, FragmentDefinition, FragmentId, FragmentPassage, fragment_id,
    path_fragment_windows,
};
pub use lexical::{
    FragmentLexicalIndex, FragmentLexicalIndexStats, LEXICAL_FREQUENCY_CAP, LexicalMatchCounts,
    lexical_terms,
};
pub use model::{
    AcceptedTurnSource, ArchiveError, ArchiveHistorySnapshot, ArchivePublicationBinding,
    ArchivePublicationCoordinate, AttachmentInput, Branch, ContentId, ConversationTitle,
    ConversationTombstone, Episode, EpisodeBoundary, EpisodeId, EpisodeOrigin,
    HERMES_COPIED_SOURCE_FORMAT, HistoricalArchiveBranch, HistoricalArchiveTurn, ImportReceipt,
    ImportedArtifact, ImportedBranch, ImportedConversation, ImportedMessage, ImportedSourceAuthor,
    Node, ProjectAttachmentInput, ProjectFileRef, ProjectRepositoryKind, ProjectRepositoryRef,
    ProjectRevisionRef, ResolvedTurn, SourceAttachment, TurnAcceptance, TurnInput,
};

pub use codec::{archive_turn_prune_marker, prune_turn_frame};
pub use publication::MARKER as ARCHIVE_PUBLICATION_MARKER;

/// Check whether an already admitted current owner payload carries Archive coordinates.
pub fn is_archive_publication_body(payload: &[u8]) -> Result<bool, ArchiveError> {
    Ok(publication::decode_body(payload)?.is_some())
}

fn applying_archive_payload(payload: &[u8]) -> Result<Option<&[u8]>, ArchiveError> {
    let body = if payload.starts_with(b"RELPUB") {
        let Some(publication) = publication::in_frame(payload)? else {
            return Ok(None);
        };
        Some(publication.body)
    } else {
        publication::decode_body(payload)?.map(|(_, body)| body)
    };
    Ok(match body {
        Some(publication::Body::Applying(record)) => Some(record),
        Some(publication::Body::Repeat(_)) => None,
        None => Some(payload),
    })
}

pub use archive::copied_source::{
    AcceptedCopiedSourceChange, CopiedSourceChange, CopiedSourceChangeReceipt,
    CopiedSourceChangeRequest, CopiedSourceHead,
};
pub use archive::file_id_from_bytes;
pub use archive::validate_project_file_reference;

/// Identify an import receipt at its physical position during owner replay.
pub fn import_receipt_in_frame(payload: &[u8]) -> Result<Option<ImportReceipt>, ArchiveError> {
    let Some(payload) = applying_archive_payload(payload)? else {
        return Ok(None);
    };
    if !payload.starts_with(b"CVAIMPT1") {
        return Ok(None);
    }
    match codec::decode_record(payload)? {
        Some(codec::Record::Import(receipt)) => Ok(Some(receipt)),
        _ => Err(ArchiveError::CorruptRecord("invalid import receipt frame")),
    }
}

/// Conservative physical-prefix test for an Archive import receipt. Callers
/// must pass the complete frame to `import_receipt_in_frame` for validation.
/// Uncertain or malformed Archive headers stay selected for that validation.
pub fn import_receipt_candidate(prefix: &[u8]) -> bool {
    match applying_archive_payload(prefix) {
        Ok(Some(payload)) => payload.starts_with(b"CVAIMPT1"),
        Ok(None) => false,
        Err(_) => true,
    }
}

#[cfg(test)]
mod import_receipt_candidate_tests {
    use super::*;

    #[test]
    fn recognizes_nested_timed_receipt_without_decoding_its_record() {
        let mut frame = b"RELPUB01".to_vec();
        frame.extend_from_slice(&1u64.to_le_bytes());
        frame.push(1);
        frame.extend_from_slice(&0i64.to_le_bytes());
        frame.extend_from_slice(b"RELAPB01");
        frame.extend_from_slice(&1u64.to_le_bytes());
        frame.push(0);
        frame.extend_from_slice(b"CVAIMPT1");
        frame.resize(80, 0);
        assert!(import_receipt_candidate(&frame[..64]));
        frame[42..50].copy_from_slice(b"RELTURN2");
        assert!(!import_receipt_candidate(&frame[..64]));
        frame[16] = 9;
        assert!(import_receipt_candidate(&frame[..64]));
    }
}

/// Select payloads carrying accepted Archive semantics during physical replay.
pub fn archive_replay_frame(prefix: &[u8]) -> bool {
    archive::archive_replay_frame(prefix)
}

/// Owner-session source facts needed to validate a physical Archive prefix.
pub enum SourcePublication {
    Turn {
        conversation_id: String,
        node_id: String,
        counts_activity: bool,
    },
    Episode(EpisodeId),
}

/// Whether an owner payload begins with an Archive source record marker.
/// The caller still needs `source_publication` to validate the complete record.
pub fn is_source_publication_marker(payload: &[u8]) -> bool {
    [b"RELEPIS1", b"RELTURN2", b"RELTPR01"]
        .iter()
        .any(|marker| payload.starts_with(*marker))
}

/// Identify accepted source publications without exposing the Archive codec.
pub fn source_publication(payload: &[u8]) -> Result<Option<SourcePublication>, ArchiveError> {
    let Some(payload) = applying_archive_payload(payload)? else {
        return Ok(None);
    };
    if !is_source_publication_marker(payload) {
        return Ok(None);
    }
    match codec::decode_record(payload)? {
        Some(codec::Record::Episode(episode)) => Ok(Some(SourcePublication::Episode(episode.id))),
        Some(codec::Record::Turn(node, _, _) | codec::Record::PrunedTurn(node, _, _)) => {
            Ok(Some(SourcePublication::Turn {
                conversation_id: node.conversation_id,
                node_id: node.id,
                counts_activity: matches!(node.role.as_str(), "user" | "assistant"),
            }))
        }
        _ => Ok(None),
    }
}

/// A turn or branch publication has only Archive-local effects. Episode and retained
/// proof records are admitted through the coordinated owner replay.
pub fn is_turn_or_branch_publication(payload: &[u8]) -> Result<bool, ArchiveError> {
    Ok(applying_archive_payload(payload)?
        .is_some_and(|body| body.starts_with(b"RELTURN2") || body.starts_with(b"RELBRCH1")))
}

/// Identify a copied-source change on a physical record prefix.
pub fn copied_source_change_candidate(prefix: &[u8]) -> bool {
    match applying_archive_payload(prefix) {
        Ok(Some(payload)) => payload.starts_with(archive::copied_source::MARKER),
        Ok(None) => false,
        Err(_) => true,
    }
}

pub fn copied_source_change_in_frame(
    payload: &[u8],
) -> Result<Option<AcceptedCopiedSourceChange>, ArchiveError> {
    let Some(body) = applying_archive_payload(payload)? else {
        return Ok(None);
    };
    if !body.starts_with(archive::copied_source::MARKER) {
        return Ok(None);
    }
    archive::copied_source::decode(body).map(Some)
}

/// Identify the source removal carriers that can replay against the Archive checkpoint.
pub fn is_source_removal_publication(payload: &[u8]) -> Result<bool, ArchiveError> {
    Ok(applying_archive_payload(payload)?.is_some_and(|body| {
        body.starts_with(b"RELCTM01") || body.starts_with(archive::copied_source::MARKER)
    }))
}

#[cfg(test)]
#[path = "echo_tests.rs"]
mod echo_tests;
