//! Work selection and progress projection shared by owner processing callers.
use reliquary_owner_session::{
    InsomniaWorkState, OwnerSessionError, RelSession, model::EpisodeId, records::ImportEpochStatus,
};
use serde::Serialize;
use sha2::{Digest, Sha256};

pub const MAX_PROCESS_EPISODES: usize = 1024;
const MAX_STATUS_IDS: usize = 128;

/// Retry a bounded model decision without replaying other validated work.
pub(crate) fn retry_model_decision<T>(
    mut evaluate: impl FnMut() -> T,
    retry: impl Fn(&T) -> bool,
) -> T {
    let mut result = evaluate();
    for _ in 0..2 {
        if !retry(&result) {
            break;
        }
        result = evaluate();
    }
    result
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportStage {
    EntityExtraction,
    Entity,
    Relationship,
    Vectors,
    Dream,
    HistoricalFreshness,
}

// Exact spans are available at the Dream boundary. Entity Resolution can
// then use the settled Memory graph and historical Freshness seals the import.
pub const IMPORT_POSTPROCESSING: [ImportStage; 6] = [
    ImportStage::EntityExtraction,
    ImportStage::Vectors,
    ImportStage::Dream,
    ImportStage::Entity,
    ImportStage::Relationship,
    ImportStage::HistoricalFreshness,
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ImportProcessingTarget {
    Ready,
    EntityResolution,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StageState {
    Pending,
    Executed,
    NotConfigured,
    Unsupported,
    Deferred,
    Held,
    Failed,
    Complete,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct StageProgress {
    pub stage: ImportStage,
    pub state: StageState,
    pub required: bool,
    pub completed: usize,
}

pub fn import_stages(target: ImportProcessingTarget) -> Vec<StageProgress> {
    let stages: &[ImportStage] = match target {
        ImportProcessingTarget::Ready => &IMPORT_POSTPROCESSING,
        ImportProcessingTarget::EntityResolution => &IMPORT_POSTPROCESSING[..4],
    };
    stages
        .iter()
        .copied()
        .map(|stage| StageProgress {
            stage,
            state: StageState::Pending,
            required: stage != ImportStage::Relationship,
            completed: 0,
        })
        .collect()
}

pub fn import_plan_identity(routes: [u8; 32]) -> [u8; 32] {
    let mut identity = Sha256::new();
    identity.update(b"reliquary-import-processing-policy-v1\0");
    identity.update(routes);
    identity.update(
        serde_json::to_vec(&import_stages(ImportProcessingTarget::Ready))
            .expect("static stage policy is serializable"),
    );
    identity.finalize().into()
}

pub enum ImportStageOutcome {
    Complete(usize),
    NotConfigured,
    Deferred(usize),
    Held,
}

pub enum ImportStageRun {
    Ready,
    Incomplete,
    Deferred,
    Held,
    Stopped,
}

/// Advance only after the current stage's durable operation has completed.
pub fn coordinate_import_stages<E>(
    target: ImportProcessingTarget,
    stopped: impl Fn() -> bool,
    mut run: impl FnMut(ImportStage) -> Result<ImportStageOutcome, E>,
    mut report: impl FnMut(ImportStage, StageState, usize),
) -> Result<ImportStageRun, E> {
    for stage in import_stages(target) {
        if stopped() {
            return Ok(ImportStageRun::Stopped);
        }
        report(stage.stage, StageState::Executed, 0);
        match run(stage.stage) {
            Ok(ImportStageOutcome::Complete(count)) => {
                if stopped() && stage.stage != ImportStage::HistoricalFreshness {
                    return Ok(ImportStageRun::Stopped);
                }
                report(stage.stage, StageState::Complete, count);
            }
            Ok(ImportStageOutcome::NotConfigured) => {
                report(stage.stage, StageState::NotConfigured, 0);
                if stage.required {
                    return Ok(ImportStageRun::Incomplete);
                }
            }
            Ok(ImportStageOutcome::Held) => {
                report(stage.stage, StageState::Held, 0);
                return Ok(ImportStageRun::Held);
            }
            Ok(ImportStageOutcome::Deferred(count)) => {
                report(stage.stage, StageState::Deferred, count);
                return Ok(ImportStageRun::Deferred);
            }
            Err(error) => {
                report(stage.stage, StageState::Failed, 0);
                return Err(error);
            }
        }
    }
    Ok(match target {
        ImportProcessingTarget::Ready => ImportStageRun::Ready,
        ImportProcessingTarget::EntityResolution => ImportStageRun::Incomplete,
    })
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct InsomniaProgress {
    pub pending: usize,
    pub processing: usize,
    #[serde(skip_serializing_if = "is_zero")]
    pub retrying: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_retry_ms: Option<u64>,
    pub held: usize,
    pub failed: usize,
    pub complete: usize,
    pub rel_memories: usize,
    pub phy_memories: usize,
    pub phy_counts_visible: bool,
    pub rejected: u64,
    pub incomplete_ids: Vec<String>,
    pub import_complete: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub personal_attribution_held: bool,
}

pub const PERSONAL_ATTRIBUTION_REQUIRED: &str =
    "Insomnia personal Memory lacks verified source user attribution";

impl InsomniaProgress {
    pub fn unfinished(&self) -> usize {
        self.pending + self.processing + self.retrying + self.held + self.failed
    }
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}

pub fn inspect_insomnia_work(
    owner: &RelSession,
    import_id: Option<&str>,
    now_ns: i64,
    max_due: usize,
) -> Result<(InsomniaProgress, Vec<EpisodeId>), OwnerSessionError> {
    if max_due > MAX_PROCESS_EPISODES {
        return Err(OwnerSessionError::Record(
            "processing bound exceeded".into(),
        ));
    }
    let mut progress = InsomniaProgress {
        import_complete: import_id.is_some_and(|id| {
            matches!(
                owner.import_status(id),
                Some(ImportEpochStatus::Completed { .. })
            )
        }),
        ..InsomniaProgress::default()
    };
    let mut due = Vec::new();
    owner.scoped_insomnia_status(import_id, now_ns, |episode| {
        match episode.state {
            InsomniaWorkState::Pending => progress.pending += 1,
            InsomniaWorkState::Processing => progress.processing += 1,
            InsomniaWorkState::Held => {
                progress.held += 1;
                progress.personal_attribution_held |=
                    episode.last_error.as_deref() == Some(PERSONAL_ATTRIBUTION_REQUIRED);
            }
            InsomniaWorkState::Failed => progress.retrying += 1,
            InsomniaWorkState::Terminal => progress.failed += 1,
            InsomniaWorkState::Complete => progress.complete += 1,
        }
        if matches!(
            episode.state,
            InsomniaWorkState::Failed | InsomniaWorkState::Processing
        ) && let Some(retry) = episode.retry_after_ns
        {
            let wait = retry.saturating_sub(now_ns).max(0) as u64;
            let delay = wait.div_ceil(1_000_000);
            progress.next_retry_ms = Some(
                progress
                    .next_retry_ms
                    .map_or(delay, |current| current.min(delay)),
            );
        }
        progress.rel_memories += episode.rel_memories;
        progress.phy_memories += episode.phy_memories;
        progress.rejected += u64::from(episode.rejected);
        if episode.state != InsomniaWorkState::Complete
            && progress.incomplete_ids.len() < MAX_STATUS_IDS
        {
            progress
                .incomplete_ids
                .push(episode.id.0.iter().map(|b| format!("{b:02x}")).collect());
        }
        if episode.due && due.len() < max_due {
            due.push(episode.id);
        }
    })?;
    Ok((progress, due))
}
