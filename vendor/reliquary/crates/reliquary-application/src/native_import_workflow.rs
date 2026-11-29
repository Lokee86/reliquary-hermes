//! Resumable normalized import composition. Provider decoding is intentionally
//! outside this workflow; source-to-native mappings remain Archive-owned.

use reliquary_owner_session::{
    OwnerSessionError, RelWriter,
    model::{Branch, EpisodeBoundary, EpisodeId, ImportReceipt, TurnInput},
    records::{ImportEpochStatus, import_id},
};
use sha2::{Digest, Sha256};

#[path = "native_import_workflow/dream.rs"]
mod dream;
pub use dream::{
    EvaluatedNativeImportDream, NativeImportDreamCandidates, PreparedNativeImportDream,
    commit_native_import_dream, prepare_native_import_dream, settle_native_import_initial_dream,
};

#[path = "native_import_workflow/freshness.rs"]
mod freshness;
pub use freshness::{rescore_completed_native_import_freshness, settle_native_import};

#[path = "native_import_workflow/postprocessing.rs"]
mod postprocessing;
pub use postprocessing::*;

#[derive(Clone, Debug)]
pub struct NativeImportEpisode {
    pub conversation_id: String,
    pub start_node_id: String,
    pub end_node_id: String,
    pub finalized_at_ns: i64,
}

#[derive(Clone, Debug)]
pub struct NativeImportBatch {
    pub source: ImportReceipt,
    pub turns: Vec<(TurnInput, Branch)>,
    pub episodes: Vec<NativeImportEpisode>,
    pub started_at_ns: i64,
}

#[derive(Clone, Debug)]
pub struct StagedNativeImport {
    pub import_id: String,
    pub receipt: ImportReceipt,
    pub episodes: Vec<EpisodeId>,
    pub already_completed: bool,
}

/// Stage canonical source turns, episodes and their checked mapping receipt.
/// Every mutation is epoch-scoped and idempotent; an interruption may be
/// recovered by reopening the owner and supplying the identical source.
pub fn stage_native_import(
    writer: &mut RelWriter,
    batch: NativeImportBatch,
) -> Result<StagedNativeImport, OwnerSessionError> {
    stage_native_import_with_admission(writer, batch, Vec::new(), None, || Ok(()))
}

pub(super) fn stage_native_import_with_admission(
    writer: &mut RelWriter,
    batch: NativeImportBatch,
    echo: Vec<reliquary_owner_session::model::EchoEvent>,
    retention: Option<(reliquary_owner_session::MemoryRetention, &str)>,
    check_admission: impl Fn() -> Result<(), OwnerSessionError>,
) -> Result<StagedNativeImport, OwnerSessionError> {
    let owner = writer.owner_id();
    let key = batch
        .source
        .import_key
        .iter()
        .map(|value| format!("{value:02x}"))
        .collect::<String>();
    if batch.source.owner_uuid != owner || batch.source.source_digest != batch.source.import_key {
        return Err(OwnerSessionError::Record(
            "native import source identity differs from its REL owner".into(),
        ));
    }
    let id = import_id(owner, &key);
    check_admission()?;
    let status = writer.start_native_import(
        &key,
        &batch.source.source_namespace,
        &batch.source.source_format,
        batch.started_at_ns,
    )?;
    if matches!(status, ImportEpochStatus::Completed { .. }) {
        return confirm_staged_retry(writer, &batch, &echo, id, true);
    }
    if writer
        .read_session()
        .native_import_receipt_digest(&batch.source.import_key)
        .is_some()
    {
        // The receipt closes staging, including a crash after settlement.
        return confirm_staged_retry(writer, &batch, &echo, id, false);
    }
    for (turn, branch) in batch.turns {
        check_admission()?;
        writer.accept_native_import_turn(&id, turn, branch)?;
    }
    for event in echo {
        check_admission()?;
        writer.accept_native_import_echo(&id, event)?;
    }
    let mut episodes = Vec::with_capacity(batch.episodes.len());
    for episode in batch.episodes {
        check_admission()?;
        let request = retention
            .as_ref()
            .filter(|(retention, _)| retention.node_id == episode.end_node_id);
        let episode_id = writer.finalize_native_import_episode_with_boundary(
            &id,
            &episode.conversation_id,
            &episode.start_node_id,
            &episode.end_node_id,
            episode.finalized_at_ns,
            if request.is_some() {
                EpisodeBoundary::CreateMemory
            } else {
                EpisodeBoundary::ImportEnd
            },
        )?;
        if let Some((retention, principal)) = request {
            writer.queue_memory_retention(
                episode_id,
                retention.clone(),
                principal,
                episode.finalized_at_ns,
            )?;
        }
        episodes.push(episode_id);
    }
    check_admission()?;
    let receipt = writer.commit_native_import_receipt(&id, batch.source)?;
    Ok(StagedNativeImport {
        import_id: id,
        receipt,
        episodes,
        already_completed: false,
    })
}

fn confirm_staged_retry(
    writer: &RelWriter,
    batch: &NativeImportBatch,
    echo: &[reliquary_owner_session::model::EchoEvent],
    import_id: String,
    already_completed: bool,
) -> Result<StagedNativeImport, OwnerSessionError> {
    let session = writer.read_session();
    let receipt = session
        .native_import_receipt(&batch.source.import_key)?
        .ok_or_else(|| {
            OwnerSessionError::Record("import retry lacks its durable source receipt".into())
        })?
        .into_owned();
    if receipt.conversations != batch.source.conversations
        || receipt.source_namespace != batch.source.source_namespace
        || receipt.source_format != batch.source.source_format
        || receipt.copied_source_phy != batch.source.copied_source_phy
    {
        return Err(OwnerSessionError::Record(
            "import retry source mapping changed".into(),
        ));
    }
    for (input, branch) in &batch.turns {
        let stored = session
            .resolved_archive_turn(&input.conversation_id, &input.id)?
            .ok_or_else(|| {
                OwnerSessionError::Record("import retry source turn is missing".into())
            })?;
        let node = session
            .archive_node(&input.conversation_id, &input.id)
            .ok_or_else(|| {
                OwnerSessionError::Record("import retry Archive node is missing".into())
            })?;
        if stored.content != input.content
            || stored.role != input.role
            || stored.principal_id != input.principal_id
            || stored.timestamp_ns != input.timestamp_ns
            || node.parent_id != input.parent_id
            || branch.conversation_id != input.conversation_id
            || branch.leaf_node_id != input.id
        {
            return Err(OwnerSessionError::Record(
                "import retry turn evidence differs from the accepted Archive".into(),
            ));
        }
    }
    for group in echo.chunk_by(|left, right| {
        left.conversation_id == right.conversation_id && left.message_id == right.message_id
    }) {
        let first = &group[0];
        if session
            .echo_for_turn(&first.conversation_id, &first.message_id)?
            .as_slice()
            != group
        {
            return Err(OwnerSessionError::Record(
                "import retry Echo evidence differs from the accepted source".into(),
            ));
        }
    }
    let mut episodes = Vec::with_capacity(batch.episodes.len());
    for spec in &batch.episodes {
        let mut hash = Sha256::new();
        for part in [
            &spec.conversation_id,
            &spec.start_node_id,
            &spec.end_node_id,
        ] {
            hash.update((part.len() as u64).to_le_bytes());
            hash.update(part.as_bytes());
        }
        let id = EpisodeId(hash.finalize().into());
        let episode = session
            .episode(id)
            .ok_or_else(|| OwnerSessionError::Record("import retry Episode is missing".into()))?;
        if episode.conversation_id != spec.conversation_id
            || episode.start_node_id != spec.start_node_id
            || episode.end_node_id != spec.end_node_id
            || episode.finalized_at_ns != spec.finalized_at_ns
            || episode.origin != reliquary_owner_session::model::EpisodeOrigin::Import
        {
            return Err(OwnerSessionError::Record(
                "import retry Episode differs from accepted source".into(),
            ));
        }
        episodes.push(id);
    }
    Ok(StagedNativeImport {
        import_id,
        receipt,
        episodes,
        already_completed,
    })
}

#[cfg(test)]
#[path = "native_import_workflow/publication_tests.rs"]
mod publication_tests;
#[cfg(test)]
#[path = "native_import_workflow/tests.rs"]
mod tests;
