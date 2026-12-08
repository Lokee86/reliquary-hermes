//! Admit fixed Dream records using the same live and import writer fences.
use super::dream_pairs::fixed::{Change, Record};
use super::*;
use crate::DreamMemoryCut;

fn matches_revision(memories: &MemoryStore, cut: DreamMemoryCut) -> bool {
    memories
        .revision_record(cut.id, None)
        .is_ok_and(|row| row.revision == cut.revision && row.body_id == cut.body_id)
}

pub(super) fn has_revision(memories: &MemoryStore, cut: DreamMemoryCut, head: u64) -> bool {
    memories
        .revision_record(cut.id, Some(cut.revision))
        .is_ok_and(|row| row.memory_version <= head && row.body_id == cut.body_id)
}

fn validate_change(
    common: &CommonState,
    change: &Change,
    eligible: impl Fn(DreamMemoryCut) -> bool,
) -> Result<(), OwnerSessionError> {
    let valid = match change {
        Change::Begin(capture) => {
            common.graph.graph_version() == capture.graph
                && common.memories.memory_version() == capture.memory
                && common.profiles.get_active(capture.profile).is_some()
                && capture.sources.iter().all(|row| {
                    eligible(row.cut)
                        && (row.pass.is_empty() || common.dreams.first_pass(row.cut.id).is_none())
                })
                && capture.pairs.iter().all(|pair| {
                    let [a, b] = pair.input.ends;
                    eligible(a) && eligible(b) && !common.dream_pairs.contains(a.id, b.id)
                })
        }
        Change::Save(..) => true,
        Change::Finish(_) => common.dream_pairs.fixed.as_ref().is_some_and(|capture| {
            capture.sources.iter().all(|row| {
                row.pass.is_empty()
                    || common.dreams.initial_settlement(&row.pass).is_some()
                    || !common
                        .memories
                        .revision_record(row.cut.id, None)
                        .is_ok_and(|record| {
                            !externally_archived(common, row.cut.id, record)
                                && eligible(DreamMemoryCut {
                                    id: record.id,
                                    revision: record.revision,
                                    body_id: record.body_id,
                                })
                        })
            })
        }),
    };
    if valid {
        Ok(())
    } else {
        Err(OwnerSessionError::StaleDreamCut)
    }
}

pub(super) fn externally_archived(
    common: &CommonState,
    source: MemoryId,
    record: &reliquary_memory_core::MemoryRecord,
) -> bool {
    record.archived
        && common
            .dreams
            .first_pass(source)
            .and_then(|(pass, _)| common.dreams.begun(pass))
            .is_none_or(|begin| {
                !common
                    .dream_pairs
                    .archival_origin(source, begin.graph_version_before)
            })
}

fn validate_scope(common: &CommonState, scope: &FixedDreamScope) -> Result<(), OwnerSessionError> {
    let maintenance = common.dream_pairs.pending_maintenance();
    let compatible = match scope {
        FixedDreamScope::Maintenance { pass, .. } => {
            maintenance.is_some_and(|row| row.pass == *pass)
        }
        _ => true,
    };
    if compatible {
        Ok(())
    } else {
        Err(OwnerSessionError::StaleDreamCut)
    }
}

pub(super) fn validate_publication(
    common: &CommonState,
    id: [u8; 32],
    cut: &DreamBatchCut,
) -> Result<(), OwnerSessionError> {
    let capture = common
        .dream_pairs
        .fixed
        .as_ref()
        .filter(|capture| capture.id == id)
        .ok_or(OwnerSessionError::StaleDreamCut)?;
    let source = cut
        .observed
        .first()
        .ok_or(OwnerSessionError::StaleDreamCut)?
        .id;
    if !capture.sources.iter().any(|row| {
        row.cut.id == source && (row.pass.is_empty() || common.dreams.begun(&row.pass).is_some())
    }) || !capture.has_publication(source, cut.publication_id)
        || cut.pairs.iter().any(|pair| {
            pair.source != source
                || !capture.pairs.iter().any(|job| {
                    let [a, b] = job.input.ends;
                    a.id == source
                        && b.id == pair.candidate
                        && matches!(job.result, FixedDreamResult::Complete { kind, .. }
                        if kind == pair.kind || (pair.rejected && pair.kind.is_none()))
                        && job.input.ends.iter().all(|input| {
                            cut.observed
                                .iter()
                                .any(|o| o.id == input.id && o.body_id == input.body_id)
                        })
                })
        })
        || cut.observed.iter().any(|row| {
            !common
                .memories
                .revision_record(row.id, None)
                .is_ok_and(|r| r.body_id == row.body_id && r.revision == row.revision)
        })
        || cut.pairs.iter().any(|pair| {
            [pair.source, pair.candidate].into_iter().any(|id| {
                !common.memories.revision_record(id, None).is_ok_and(|r| {
                    !r.archived
                        && r.superseded_by.is_none()
                        && (super::dream_maintenance::active_for_dream(r)
                            || (r.lifecycle_state == "extracted"
                                && capture.sources.iter().any(|s| s.cut.id == id)))
                })
            })
        })
    {
        return Err(OwnerSessionError::StaleDreamCut);
    }
    let seeds: Vec<_> = cut
        .observed
        .iter()
        .filter(|row| {
            row.id == source
                || capture.pairs.iter().any(|job| {
                    let [a, b] = job.input.ends;
                    a.id == source
                        && b.id == row.id
                        && matches!(job.result, FixedDreamResult::Complete { .. })
                })
        })
        .map(|row| row.id.0)
        .collect();
    if seeds.len() < cut.observed.len() {
        let (component, _) = common.graph.duplicate_context(&seeds, 128)?;
        if cut
            .observed
            .iter()
            .any(|row| !component.contains(&row.id.0))
        {
            return Err(OwnerSessionError::StaleDreamCut);
        }
    }
    Ok(())
}

impl RelWriter {
    pub fn begin_fixed_dream(
        &mut self,
        capture: FixedDreamCapture,
    ) -> Result<(), OwnerSessionError> {
        if let FixedDreamScope::Import(import) = &capture.scope {
            self.verify_native_import_dream_cohort(import)?;
            if self.pending_native_import_dream_source(import).is_some() {
                return Err(OwnerSessionError::StaleDreamCut);
            }
            for source in &capture.sources {
                self.validate_native_import_memory(import, source.cut.id)?;
            }
        }
        self.append_fixed_dream(Change::Begin(capture))
    }

    pub fn save_fixed_dream(
        &mut self,
        id: [u8; 32],
        rows: Vec<FixedDreamUpdate>,
    ) -> Result<(), OwnerSessionError> {
        self.append_fixed_dream(Change::Save(id, rows))
    }

    pub fn finish_fixed_dream(&mut self, id: [u8; 32]) -> Result<(), OwnerSessionError> {
        self.append_fixed_dream(Change::Finish(id))
    }

    pub fn commit_fixed_dream(
        &mut self,
        id: [u8; 32],
        cut: DreamBatchCut,
    ) -> Result<bool, OwnerSessionError> {
        let capture = self
            .session
            .common
            .dream_pairs
            .fixed
            .as_ref()
            .ok_or(OwnerSessionError::StaleDreamCut)?;
        self.check_fixed_scope(&capture.scope)?;
        validate_publication(&self.session.common, id, &cut)?;
        self.commit_dream_batch_after_fence(cut)
    }

    fn check_fixed_scope(&self, scope: &FixedDreamScope) -> Result<(), OwnerSessionError> {
        match scope {
            FixedDreamScope::Import(id) => self.ensure_import_scope(id),
            FixedDreamScope::Live {
                origin,
                import: None,
                ..
            } if *origin == self.session.owner_id => self.ensure_write_ready(),
            FixedDreamScope::Maintenance { .. } => self.ensure_write_ready(),
            _ => Err(OwnerSessionError::StaleDreamCut),
        }
    }

    fn append_fixed_dream(&mut self, change: Change) -> Result<(), OwnerSessionError> {
        let scope = match &change {
            Change::Begin(capture) => &capture.scope,
            _ => {
                &self
                    .session
                    .common
                    .dream_pairs
                    .fixed
                    .as_ref()
                    .ok_or(OwnerSessionError::StaleDreamCut)?
                    .scope
            }
        };
        self.check_fixed_scope(scope)?;
        let owner = self.owner_id();
        if self.container.writer_lease_proof().is_none()
            || self.container.writer_lease_proof() != self.session.writer_lease_proof
        {
            return Err(OwnerSessionError::StaleDreamCut);
        }
        if !matches!(change, Change::Finish(_)) {
            validate_scope(&self.session.common, scope)?;
        }
        validate_change(&self.session.common, &change, |row| {
            matches_revision(&self.session.common.memories, row)
                && self
                    .session
                    .memory_revision_source_eligible(row.id, row.revision)
        })?;
        let common = &mut self.session.common;
        let result =
            common
                .dream_pairs
                .append_fixed(&mut self.container, Record { owner, change }, |row| {
                    has_revision(&common.memories, row, common.memories.memory_version())
                });
        if matches!(result, Err(OwnerSessionError::Container(_))) {
            self.session.write_poisoned = true;
        }
        if result.is_ok() {
            self.session.writer_lease_proof = self.container.writer_lease_proof();
        }
        result
    }
}

impl PhyWriter {
    pub fn begin_fixed_dream(
        &mut self,
        capture: FixedDreamCapture,
    ) -> Result<(), OwnerSessionError> {
        self.append_fixed_dream(Change::Begin(capture))
    }

    pub fn save_fixed_dream(
        &mut self,
        id: [u8; 32],
        rows: Vec<FixedDreamUpdate>,
    ) -> Result<(), OwnerSessionError> {
        self.append_fixed_dream(Change::Save(id, rows))
    }

    pub fn finish_fixed_dream(&mut self, id: [u8; 32]) -> Result<(), OwnerSessionError> {
        self.append_fixed_dream(Change::Finish(id))
    }

    pub fn commit_fixed_dream(
        &mut self,
        id: [u8; 32],
        cut: DreamBatchCut,
    ) -> Result<bool, OwnerSessionError> {
        validate_publication(&self.common, id, &cut)?;
        self.commit_dream_batch(cut)
    }

    fn append_fixed_dream(&mut self, change: Change) -> Result<(), OwnerSessionError> {
        let scope = match &change {
            Change::Begin(capture) => &capture.scope,
            _ => {
                &self
                    .common
                    .dream_pairs
                    .fixed
                    .as_ref()
                    .ok_or(OwnerSessionError::StaleDreamCut)?
                    .scope
            }
        };
        if self.poisoned
            || matches!(scope, FixedDreamScope::Import(_))
            || self.container.writer_lease_proof().is_none()
            || self.container.writer_lease_proof() != self.writer_lease_proof
        {
            return Err(OwnerSessionError::StaleDreamCut);
        }
        if !matches!(change, Change::Finish(_)) {
            validate_scope(&self.common, scope)?;
        }
        validate_change(&self.common, &change, |row| {
            matches_revision(&self.common.memories, row)
                && self.common.memories.current(row.id).is_ok()
        })?;
        let common = &mut self.common;
        let result = common.dream_pairs.append_fixed(
            &mut self.container,
            Record {
                owner: self.owner_id,
                change,
            },
            |row| has_revision(&common.memories, row, common.memories.memory_version()),
        );
        if matches!(result, Err(OwnerSessionError::Container(_))) {
            self.poisoned = true;
        }
        self.writer_lease_proof = self.container.writer_lease_proof();
        result
    }
}
