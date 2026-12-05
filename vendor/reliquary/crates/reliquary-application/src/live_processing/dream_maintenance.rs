//! Discover unexamined active pairs on the original provenance-based cadence.
use crate::{
    DreamClassifier, DreamOrganizationDraft, DreamOwnerWriter, DreamVerificationPolicy,
    DreamVerifier, DreamWorkflowError, EntityOwnerSession,
    dream_batch_workflow::{
        PreparedDreamBatch, map_dream_owner_write, prepare_dream_batch, prepare_dream_batch_cut,
    },
    dream_candidates::{already_related, ranked_owner_dream_candidates_filtered},
};
use reliquary_chronos::{ProcessingCadence, cadence_elapsed, epoch_has_advanced, processing_epoch};
use reliquary_owner_session::{
    DreamBatchCut, DreamMaintenanceClock, DreamMaintenanceMemory, DreamMaintenancePass,
    ManagementRead,
    model::{CompatibilityProfileId, MemoryId, NodeRef, PayloadState, RelationKind},
};
use reliquary_switchboard::GeneralEndpoint;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

const INTERVAL_NS: i64 = 30 * 24 * 60 * 60 * 1_000_000_000;
const CADENCE: ProcessingCadence = ProcessingCadence::new(INTERVAL_NS).unwrap();
const EXACT_REFERENCES: usize = 4;

#[cfg(test)]
mod tests;

fn clock(source_time_ns: Option<i64>, now_ns: i64) -> DreamMaintenanceClock {
    DreamMaintenanceClock {
        source_time_ns,
        epoch: source_time_ns.map(|anchor| processing_epoch(anchor, now_ns, CADENCE)),
        completed_at_ns: now_ns,
    }
}

fn satisfied_epoch(anchor: i64, prior: DreamMaintenanceClock) -> u64 {
    match (prior.source_time_ns, prior.epoch) {
        (Some(previous), Some(epoch)) if previous == anchor => epoch,
        _ => processing_epoch(anchor, prior.completed_at_ns, CADENCE),
    }
}

pub fn dream_maintenance_due(memory: DreamMaintenanceMemory, now_ns: i64) -> bool {
    let Some(prior) = memory.clock else {
        return false;
    };
    match memory.source_time_ns {
        Some(anchor) => {
            epoch_has_advanced(anchor, satisfied_epoch(anchor, prior), now_ns, CADENCE).is_some()
        }
        None => cadence_elapsed(prior.completed_at_ns, now_ns, CADENCE),
    }
}

pub fn dream_maintenance_next_due(memory: DreamMaintenanceMemory) -> Option<i64> {
    let prior = memory.clock?;
    let deadline = match memory.source_time_ns {
        Some(anchor) => {
            i128::from(anchor)
                + (i128::from(satisfied_epoch(anchor, prior)) + 1) * i128::from(INTERVAL_NS)
        }
        None => i128::from(prior.completed_at_ns) + i128::from(INTERVAL_NS),
    };
    i64::try_from(deadline).ok()
}

pub fn enroll_dream_maintenance(
    writer: &mut DreamOwnerWriter<'_>,
    rows: &[DreamMaintenanceMemory],
    now_ns: i64,
) -> Result<(), DreamWorkflowError> {
    let seeds: Vec<_> = rows
        .iter()
        .filter(|row| row.clock.is_none())
        .map(|row| (row.id, clock(row.source_time_ns, now_ns)))
        .collect();
    if seeds.is_empty() {
        return Ok(());
    }
    match writer {
        DreamOwnerWriter::Rel(w) => w.enroll_dream_maintenance(seeds),
        DreamOwnerWriter::Phy(w) => w.enroll_dream_maintenance(seeds),
    }
    .map_err(map_dream_owner_write)
}

pub fn enroll_settled_memory(
    writer: &mut DreamOwnerWriter<'_>,
    source: MemoryId,
    now_ns: i64,
) -> Result<(), DreamWorkflowError> {
    let read = management_read(writer)?;
    if read
        .first_dream_pass(source)
        .is_some_and(|(_, settled)| settled)
        && let Some(row) = read.dream_maintenance_memory(source)
    {
        enroll_dream_maintenance(writer, &[row], now_ns)?;
    }
    Ok(())
}

fn exact_references(text: &str) -> BTreeSet<&str> {
    text.split(|ch: char| !(ch.is_alphanumeric() || ch == '-' || ch == '_'))
        .filter(|token| {
            let letters = token.bytes().take_while(u8::is_ascii_uppercase).count();
            let digits = token.len().saturating_sub(letters);
            (1..=8).contains(&letters)
                && (1..=8).contains(&digits)
                && token[letters..].bytes().all(|byte| byte.is_ascii_digit())
        })
        .collect()
}

fn maintenance_candidates(
    owner: &EntityOwnerSession<'_>,
    read: &ManagementRead<'_>,
    source: MemoryId,
    profile: CompatibilityProfileId,
    eligible: impl Fn(MemoryId) -> bool,
) -> Result<Vec<MemoryId>, DreamWorkflowError> {
    let eligible = |id| eligible(id) && read.dream_maintenance_memory(id).is_some();
    ranked_with_exact_reference(owner, read, source, profile, eligible)
}

pub(crate) fn ranked_with_exact_reference(
    owner: &EntityOwnerSession<'_>,
    read: &ManagementRead<'_>,
    source: MemoryId,
    profile: CompatibilityProfileId,
    eligible: impl Fn(MemoryId) -> bool,
) -> Result<Vec<MemoryId>, DreamWorkflowError> {
    let (mut candidates, _) = ranked_owner_dream_candidates_filtered(
        owner,
        owner.owner_id(),
        source,
        profile,
        Default::default(),
        &eligible,
    )?;
    let source_body = owner
        .current_memory(source)
        .map_err(map_dream_owner_write)?
        .payload;
    let PayloadState::Available(body) = source_body else {
        return Err(DreamWorkflowError::StaleSnapshot);
    };
    let exact = exact_references(&body.content)
        .into_iter()
        .take(EXACT_REFERENCES)
        .find_map(|reference| {
            let postings = read.dream_reference_postings(reference);
            if postings.len() > 4 {
                return None;
            }
            postings.into_iter().find(|&id| {
                id != source
                    && eligible(id)
                    && !owner.dream_pair_evaluated(source, id)
                    && !already_related(owner, source, id)
                    && owner.current_memory(id).is_ok_and(|memory| {
                        matches!(memory.payload, PayloadState::Available(body)
                            if exact_references(&body.content).contains(reference))
                    })
            })
        });
    if let Some(exact) = exact.filter(|id| !candidates.contains(id)) {
        candidates.truncate(reliquary_dream::DEFAULT_DREAM_CANDIDATE_LIMIT - 1);
        candidates.push(exact);
    }
    Ok(candidates)
}

pub struct PreparedDreamMaintenance {
    pass: DreamMaintenancePass,
    batch: PreparedDreamBatch,
    endpoints: Vec<MemoryId>,
}

pub struct EvaluatedDreamMaintenance {
    pass: DreamMaintenancePass,
    draft: DreamOrganizationDraft,
}

impl PreparedDreamMaintenance {
    pub fn endpoints(&self) -> &[MemoryId] {
        &self.endpoints
    }

    pub fn evaluate<E: GeneralEndpoint + Clone>(
        self,
        endpoint: E,
    ) -> Result<EvaluatedDreamMaintenance, DreamWorkflowError> {
        let classifier = DreamClassifier::new(endpoint.clone());
        let verifier = DreamVerifier::new(endpoint);
        Ok(EvaluatedDreamMaintenance {
            pass: self.pass,
            draft: self.batch.evaluate_for_processing(
                &classifier,
                &verifier,
                DreamVerificationPolicy::default(),
            )?,
        })
    }
}

impl EvaluatedDreamMaintenance {
    pub fn observed_memories(&self) -> impl Iterator<Item = MemoryId> + '_ {
        self.draft.observed_memories.iter().map(|row| row.memory_id)
    }
}

fn management_read<'a>(
    writer: &'a DreamOwnerWriter<'_>,
) -> Result<ManagementRead<'a>, DreamWorkflowError> {
    match writer {
        DreamOwnerWriter::Rel(w) => Ok(w.read_session().management_read()),
        DreamOwnerWriter::Phy(w) => w.management_read().map_err(map_dream_owner_write),
    }
}

pub fn prepare_dream_maintenance(
    writer: &mut DreamOwnerWriter<'_>,
    source: MemoryId,
    profile: CompatibilityProfileId,
    now_ns: i64,
    eligible: impl Fn(MemoryId) -> bool,
) -> Result<Option<PreparedDreamMaintenance>, DreamWorkflowError> {
    prepare(writer, source, Some(profile), now_ns, eligible)
}

pub fn finish_empty_dream_maintenance(
    writer: &mut DreamOwnerWriter<'_>,
    source: MemoryId,
    now_ns: i64,
) -> Result<bool, DreamWorkflowError> {
    match prepare(writer, source, None, now_ns, |_| true) {
        Err(DreamWorkflowError::MissingSourceVector) => Ok(false),
        result => result.map(|prepared| prepared.is_none()),
    }
}

fn prepare(
    writer: &mut DreamOwnerWriter<'_>,
    source: MemoryId,
    profile: Option<CompatibilityProfileId>,
    now_ns: i64,
    eligible: impl Fn(MemoryId) -> bool,
) -> Result<Option<PreparedDreamMaintenance>, DreamWorkflowError> {
    let owner_id = writer.owner_id();
    let read = management_read(writer)?;
    let Some(row) = read
        .dream_maintenance_memory(source)
        .filter(|row| eligible(row.id) && dream_maintenance_due(*row, now_ns))
    else {
        return Ok(None);
    };
    let epoch = clock(row.source_time_ns, now_ns).epoch;
    let pending = read.pending_dream_maintenance();
    if pending.is_some_and(|pending| pending.published_at_ns.is_some()) {
        return Err(DreamWorkflowError::IncompleteFrontier);
    }
    let matching = pending.map(|pending| pending.pass).filter(|pass| {
        pass.source == source && pass.source_time_ns == row.source_time_ns && pass.epoch == epoch
    });
    let pass = matching.unwrap_or_else(|| maintenance_pass(owner_id, row, now_ns));
    let owner = match &*writer {
        DreamOwnerWriter::Rel(w) => EntityOwnerSession::Rel(w.read_session()),
        DreamOwnerWriter::Phy(w) => EntityOwnerSession::MountedPhy(w),
    };
    let candidates = if let Some(profile) = profile {
        maintenance_candidates(&owner, &read, source, profile, eligible)?
    } else {
        if read
            .small_dream_maintenance_cohort()
            .is_none_or(|mut peers| {
                peers.any(|id| {
                    id != source
                        && !owner.dream_pair_evaluated(source, id)
                        && !already_related(&owner, source, id)
                })
            })
        {
            return Err(DreamWorkflowError::MissingSourceVector);
        }
        Vec::new()
    };
    let batch = if candidates.is_empty() {
        None
    } else {
        Some(prepare_dream_batch(&owner, owner_id, source, &candidates)?)
    };
    if matching.is_none() {
        match writer {
            DreamOwnerWriter::Rel(w) => w.begin_dream_maintenance(pass),
            DreamOwnerWriter::Phy(w) => w.begin_dream_maintenance(pass),
        }
        .map_err(map_dream_owner_write)?;
    }
    if let Some(batch) = batch {
        let endpoints = std::iter::once(source).chain(candidates).collect();
        Ok(Some(PreparedDreamMaintenance {
            pass,
            batch,
            endpoints,
        }))
    } else {
        complete(writer, pass, now_ns)?;
        Ok(None)
    }
}

pub fn recover_dream_maintenance(
    writer: &mut DreamOwnerWriter<'_>,
) -> Result<bool, DreamWorkflowError> {
    let Some(pending) = management_read(writer)?.pending_dream_maintenance() else {
        return Ok(false);
    };
    if let Some(published_at_ns) = pending.published_at_ns {
        complete(writer, pending.pass, published_at_ns)?;
        Ok(true)
    } else {
        Ok(false)
    }
}

/// Begin the cadence receipt for a new fixed-pool maintenance capture.
pub fn begin_fixed_maintenance(
    writer: &mut DreamOwnerWriter<'_>,
    source: MemoryId,
    now_ns: i64,
) -> Result<Option<DreamMaintenancePass>, DreamWorkflowError> {
    let read = management_read(writer)?;
    let Some(row) = read
        .dream_maintenance_memory(source)
        .filter(|row| dream_maintenance_due(*row, now_ns))
    else {
        return Ok(None);
    };
    let pass = maintenance_pass(writer.owner_id(), row, now_ns);
    match writer {
        DreamOwnerWriter::Rel(w) => w.begin_dream_maintenance(pass),
        DreamOwnerWriter::Phy(w) => w.begin_dream_maintenance(pass),
    }
    .map_err(map_dream_owner_write)?;
    Ok(Some(pass))
}

fn maintenance_pass(
    owner: [u8; 16],
    row: DreamMaintenanceMemory,
    now_ns: i64,
) -> DreamMaintenancePass {
    let mut digest = Sha256::new();
    digest.update(b"reliquary-dream-maintenance-v1");
    digest.update(owner);
    digest.update(row.id.0);
    digest.update(now_ns.to_le_bytes());
    DreamMaintenancePass {
        source: row.id,
        source_time_ns: row.source_time_ns,
        epoch: clock(row.source_time_ns, now_ns).epoch,
        publication: digest.finalize().into(),
    }
}

pub(crate) fn complete(
    writer: &mut DreamOwnerWriter<'_>,
    pass: DreamMaintenancePass,
    now_ns: i64,
) -> Result<(), DreamWorkflowError> {
    let clock = clock(pass.source_time_ns, now_ns);
    match writer {
        DreamOwnerWriter::Rel(w) => w.complete_dream_maintenance(pass.publication, clock),
        DreamOwnerWriter::Phy(w) => w.complete_dream_maintenance(pass.publication, clock),
    }
    .map_err(map_dream_owner_write)
}

pub fn commit_dream_maintenance(
    writer: &mut DreamOwnerWriter<'_>,
    evaluated: &EvaluatedDreamMaintenance,
    now_ns: i64,
) -> Result<(), DreamWorkflowError> {
    let pass = evaluated.pass;
    let pending = management_read(writer)?
        .pending_dream_maintenance()
        .filter(|pending| pending.pass == pass)
        .ok_or(DreamWorkflowError::StaleSnapshot)?;
    if let Some(accepted_at) = pending.published_at_ns {
        return complete(writer, pass, accepted_at);
    }
    let cut = maintenance_cut(writer.owner_id(), evaluated, now_ns)?;
    match writer {
        DreamOwnerWriter::Rel(w) => w.commit_dream_batch(cut),
        DreamOwnerWriter::Phy(w) => w.commit_dream_batch(cut),
    }
    .map_err(map_dream_owner_write)?;
    complete(writer, pass, now_ns)
}

fn maintenance_cut(
    owner: [u8; 16],
    evaluated: &EvaluatedDreamMaintenance,
    now_ns: i64,
) -> Result<DreamBatchCut, DreamWorkflowError> {
    let mut cut =
        prepare_dream_batch_cut(owner, evaluated.pass.publication, &evaluated.draft, now_ns)?;
    let archived: BTreeMap<_, _> = cut
        .lifecycles
        .iter()
        .filter(|intent| intent.archived)
        .map(|intent| (intent.memory_id, intent.superseded_by))
        .collect();
    if archived.is_empty() {
        return Ok(cut);
    }
    cut.changes.retain(|change| {
        let (NodeRef::Memory(source), NodeRef::Memory(target)) = (change.source, change.target)
        else {
            return true;
        };
        let (source, target) = (MemoryId(source), MemoryId(target));
        (!archived.contains_key(&source) && !archived.contains_key(&target))
            || (change.active
                && change.kind == RelationKind::Supersedes
                && archived.get(&target) == Some(&Some(source)))
    });
    for pair in &mut cut.pairs {
        if pair.kind != Some(RelationKind::Supersedes)
            && (archived.contains_key(&pair.source) || archived.contains_key(&pair.candidate))
        {
            pair.kind = None;
            pair.rejected = true;
        }
    }
    Ok(cut)
}
