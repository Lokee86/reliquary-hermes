//! Bind the initial candidate frontier before any model calls start.
use super::dream_empty::InitialDreamBirth;
use super::*;
use crate::DreamMemoryCut;
use crate::records::dream::StoredAdmission;
fn validate(
    common: &CommonState,
    source: DreamMemoryCut,
    candidates: &[DreamMemoryCut],
) -> Result<(), OwnerSessionError> {
    if candidates.len() > 16 {
        return Err(OwnerSessionError::StaleDreamCut);
    }
    super::dream_no_link::validate_memory(common, source)?;
    for c in candidates {
        super::dream_no_link::validate_memory(common, *c)?;
        if common.dream_pairs.contains(source.id, c.id) {
            return Err(OwnerSessionError::StaleDreamCut);
        }
    }
    Ok(())
}
impl RelWriter {
    pub fn pending_native_import_dream_source(&self, import: &str) -> Option<MemoryId> {
        self.session
            .common
            .dreams
            .pending_frontier_source(&super::native_import::native_import_dream_prefix(import))
    }

    pub fn begin_initial_dream_frontier(
        &mut self,
        pass: String,
        source: DreamMemoryCut,
        candidates: Vec<DreamMemoryCut>,
        turn: u64,
    ) -> Result<DreamBeginAdmission, OwnerSessionError> {
        self.ensure_write_ready()?;
        self.begin_initial_dream_frontier_after_fence(pass, source, candidates, turn, None)
            .map(|admission| admission.to_admission())
    }

    pub fn begin_native_import_dream_frontier(
        &mut self,
        import_id: &str,
        pass: String,
        source: DreamMemoryCut,
        candidates: Vec<DreamMemoryCut>,
        turn: u64,
    ) -> Result<DreamBeginAdmission, OwnerSessionError> {
        self.publish_native_import_dream_frontier(import_id, pass, source, candidates, turn)
            .map(|admission| admission.to_admission())
    }

    /// Bind a native import frontier for processing without expanding its historical population.
    pub fn bind_native_import_dream_frontier(
        &mut self,
        import_id: &str,
        pass: String,
        source: DreamMemoryCut,
        candidates: Vec<DreamMemoryCut>,
        turn: u64,
    ) -> Result<(), OwnerSessionError> {
        self.publish_native_import_dream_frontier(import_id, pass, source, candidates, turn)
            .map(|_| ())
    }

    fn publish_native_import_dream_frontier(
        &mut self,
        import_id: &str,
        pass: String,
        source: DreamMemoryCut,
        candidates: Vec<DreamMemoryCut>,
        turn: u64,
    ) -> Result<StoredAdmission, OwnerSessionError> {
        let birth_version = self.native_import_memory_birth_version(import_id, source.id)?;
        self.verify_native_import_dream_cohort(import_id)?;
        if turn != self.session.archive.rel_turn_count()
            || pass != Self::native_import_dream_identity(import_id, source.id).0
            || (self.session.common.dreams.has_other_pending_frontier(
                &super::native_import::native_import_dream_prefix(import_id),
                &pass,
            ) && !(candidates.is_empty()
                && self
                    .session
                    .common
                    .dream_pairs
                    .fixed
                    .as_ref()
                    .is_some_and(|capture| capture.native_frontier(import_id, source.id, &pass))))
        {
            return Err(OwnerSessionError::StaleDreamCut);
        }
        if self.initial_dream_frontier(&pass).is_none()
            && candidates
                .iter()
                .any(|candidate| !self.native_import_dream_candidate_ready(import_id, candidate.id))
        {
            return Err(OwnerSessionError::StaleDreamCut);
        }
        let native_birth = birth_version
            .map(|birth| {
                self.native_dream_birth_population(import_id, birth)
                    .map(|population| (birth, population))
            })
            .transpose()?;
        self.begin_initial_dream_frontier_after_fence(pass, source, candidates, turn, native_birth)
    }

    fn begin_initial_dream_frontier_after_fence(
        &mut self,
        pass: String,
        source: DreamMemoryCut,
        candidates: Vec<DreamMemoryCut>,
        turn: u64,
        native_birth: Option<(u64, crate::records::dream::Population)>,
    ) -> Result<StoredAdmission, OwnerSessionError> {
        if self.container.writer_lease_proof().is_none()
            || self.container.writer_lease_proof() != self.session.writer_lease_proof
        {
            return Err(OwnerSessionError::StaleDreamCut);
        }
        if self.session.common.dreams.initial_frontier(&pass).is_none() {
            if std::iter::once(&source).chain(&candidates).any(|row| {
                !self
                    .session
                    .memory_revision_source_eligible(row.id, row.revision)
            }) {
                return Err(OwnerSessionError::StaleDreamCut);
            }
            validate(&self.session.common, source, &candidates)?;
        }
        let (birth_version, birth) = match native_birth {
            Some((version, population)) => {
                (Some(version), InitialDreamBirth::NativeFrontier(population))
            }
            None => (None, InitialDreamBirth::Physical),
        };
        let admission = super::dream_empty::initial_stored_admission(
            &self.container,
            &self.session.common,
            source,
            pass,
            turn,
            birth,
        )?;
        let result = self.session.common.dreams.append_frontier(
            &mut self.container,
            admission,
            source,
            candidates,
            self.session.common.graph.graph_version(),
            self.session.common.memories.memory_version(),
            birth_version,
        );
        match result {
            Ok(value) => {
                self.session.writer_lease_proof = self.container.writer_lease_proof();
                Ok(value)
            }
            Err(e) => {
                self.session.write_poisoned = true;
                Err(OwnerSessionError::Record(e))
            }
        }
    }
}
impl PhyWriter {
    pub fn begin_initial_dream_frontier(
        &mut self,
        pass: String,
        source: DreamMemoryCut,
        candidates: Vec<DreamMemoryCut>,
        turn: u64,
    ) -> Result<DreamBeginAdmission, OwnerSessionError> {
        if self.poisoned
            || self.container.writer_lease_proof().is_none()
            || self.container.writer_lease_proof() != self.writer_lease_proof
        {
            return Err(OwnerSessionError::StaleDreamCut);
        }
        if self.common.dreams.initial_frontier(&pass).is_none() {
            validate(&self.common, source, &candidates)?;
        }
        let admission = super::dream_empty::initial_stored_admission(
            &self.container,
            &self.common,
            source,
            pass,
            turn,
            InitialDreamBirth::Physical,
        )?;
        let result = self.common.dreams.append_frontier(
            &mut self.container,
            admission,
            source,
            candidates,
            self.common.graph.graph_version(),
            self.common.memories.memory_version(),
            None,
        );
        match result {
            Ok(value) => {
                self.writer_lease_proof = self.container.writer_lease_proof();
                Ok(value.to_admission())
            }
            Err(e) => {
                self.poisoned = true;
                Err(OwnerSessionError::Record(e))
            }
        }
    }
}

impl RelWriter {
    pub fn initial_dream_frontier(&self, pass: &str) -> Option<crate::InitialDreamFrontier> {
        self.session.common.dreams.initial_frontier(pass)
    }
    pub fn dream_graph_version(&self) -> u64 {
        self.session.common.graph.graph_version()
    }

    /// True when the pinned frontier has a terminal receipt for every pair.
    pub fn initial_dream_frontier_evaluated(&self, pass: &str) -> bool {
        self.initial_dream_frontier(pass).is_some_and(|frontier| {
            frontier.candidates.iter().all(|candidate| {
                self.session
                    .common
                    .dream_pairs
                    .contains(frontier.source.id, candidate.id)
            })
        })
    }

    pub fn dream_batch_published(&self, publication_id: [u8; 32]) -> bool {
        self.session
            .common
            .dream_pairs
            .batch_fingerprint(publication_id)
            .is_some()
    }

    pub fn initial_dream_settled(&self, pass: &str) -> bool {
        self.session
            .common
            .dreams
            .initial_settlement(pass)
            .is_some()
    }
}
impl PhyWriter {
    pub fn dream_batch_published(&self, publication_id: [u8; 32]) -> bool {
        self.common
            .dream_pairs
            .batch_fingerprint(publication_id)
            .is_some()
    }
    pub fn dream_graph_version(&self) -> u64 {
        self.common.graph.graph_version()
    }
}
