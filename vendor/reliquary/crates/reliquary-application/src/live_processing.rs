//! LIVE stage order and exact post-extraction work selection.
pub(crate) mod dream;
pub(crate) mod dream_maintenance;
pub use dream::{PreparedLiveDream, commit_live_dream, prepare_live_dream};
pub use dream_maintenance::{
    EvaluatedDreamMaintenance, PreparedDreamMaintenance, begin_fixed_maintenance,
    commit_dream_maintenance, dream_maintenance_due, dream_maintenance_next_due,
    enroll_dream_maintenance, enroll_settled_memory, finish_empty_dream_maintenance,
    prepare_dream_maintenance, recover_dream_maintenance,
};

use crate::processing_plan::{ImportStage, StageState};
use reliquary_owner_session::{ManagementRead, model::MemoryId};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum LiveProcessingSelection {
    #[default]
    All,
    Insomnia,
    Entity,
    Dream,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct LiveStageProgress {
    pub stage: ImportStage,
    pub state: StageState,
    pub pending: usize,
    pub held: usize,
    pub failed: usize,
    pub completed: usize,
    pub unsupported: usize,
    pub work_ids: Vec<String>,
}

impl LiveStageProgress {
    pub fn new(stage: ImportStage) -> Self {
        Self {
            stage,
            state: StageState::Pending,
            pending: 0,
            held: 0,
            failed: 0,
            completed: 0,
            unsupported: 0,
            work_ids: Vec::new(),
        }
    }

    pub fn pending_work(&mut self, id: String) {
        self.pending += 1;
        if self.work_ids.len() < 128 {
            self.work_ids.push(id);
        }
    }

    pub fn finish_status(&mut self) {
        self.state = if self.held > 0 {
            StageState::Held
        } else if self.pending > 0 {
            StageState::Pending
        } else if self.unsupported > 0 {
            StageState::Unsupported
        } else {
            StageState::Complete
        };
    }
}

impl LiveProcessingSelection {
    pub fn drains_insomnia(self) -> bool {
        matches!(self, Self::All | Self::Insomnia)
    }

    pub fn stages(self) -> &'static [ImportStage] {
        use ImportStage::*;
        match self {
            Self::Insomnia => &[],
            Self::Entity => &[EntityExtraction, Vectors, Dream, Entity],
            Self::Dream => &[EntityExtraction, Vectors, Dream],
            Self::All => &[EntityExtraction, Vectors, Dream, Entity, Relationship],
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum LiveDreamState {
    Started,
    Pending,
    Complete,
    Unavailable,
}

pub fn live_dream_state(read: &ManagementRead<'_>, source: MemoryId) -> LiveDreamState {
    match read.first_dream_pass(source) {
        Some((_, true)) => LiveDreamState::Complete,
        Some((_, false)) if !read.dream_source_withdrawn(source) => LiveDreamState::Started,
        Some((_, false)) => LiveDreamState::Unavailable,
        None => match read.memory_record(source, None) {
            Ok(record) if !record.archived && read.memory_is_readable(source) => {
                LiveDreamState::Pending
            }
            _ => LiveDreamState::Unavailable,
        },
    }
}
