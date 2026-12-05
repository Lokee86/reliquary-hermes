//! Ordered owner publication of already checked comparisons.
use super::*;
use crate::{
    dream_batch_workflow::{prepare_dream_batch, prepare_dream_batch_cut},
    dream_workflow::pair_decision,
    live_processing::dream_maintenance::{
        complete, enroll_settled_memory, recover_dream_maintenance,
    },
    native_import_workflow::settle_native_import_initial_dream,
};
use reliquary_owner_session::{DreamBatchCut, model::NodeRef};

fn capture(
    writer: &DreamOwnerWriter<'_>,
    id: [u8; 32],
) -> Result<FixedDreamCapture, DreamWorkflowError> {
    read(writer)?
        .fixed_dream_capture()
        .filter(|c| c.id == id)
        .cloned()
        .ok_or(DreamWorkflowError::StaleSnapshot)
}

fn pair_phase(kind: Option<RelationKind>) -> FixedDreamPhase {
    match kind {
        Some(RelationKind::Supersedes) => FixedDreamPhase::Supersession,
        Some(RelationKind::DuplicateOf) => FixedDreamPhase::Duplicate,
        _ => FixedDreamPhase::Links,
    }
}

/// Publish lifecycle decisions before incidental edges. Each source's slot
/// derives its identity from the durable capture, so replay can skip a write
/// even if the process stopped before it received the acknowledgement.
pub fn publish_fixed_dream(
    writer: &mut DreamOwnerWriter<'_>,
    id: [u8; 32],
    excluded: &BTreeSet<MemoryId>,
    now: i64,
) -> Result<bool, DreamWorkflowError> {
    let capture = capture(writer, id)?;
    let (updates, jobs) = unfinished(writer, &capture, excluded)?;
    for page in updates.chunks(FIXED_DREAM_UPDATES) {
        save_fixed_dream(writer, id, page.to_vec())?;
    }
    if !jobs.is_empty() {
        return Ok(false);
    }
    let capture = self::capture(writer, id)?;
    let maintenance = matches!(capture.scope, FixedDreamScope::Maintenance { .. });
    let phases: &[FixedDreamPhase] = if maintenance {
        &[FixedDreamPhase::Links]
    } else {
        &FixedDreamPhase::ORDER
    };
    let ready = capture.sources.iter().map(|s| s.cut.id).collect();
    let mut by_source = BTreeMap::<MemoryId, Vec<&FixedDreamPair>>::new();
    for job in &capture.pairs {
        by_source.entry(job.input.ends[0].id).or_default().push(job);
    }
    for &phase in phases {
        for row in &capture.sources {
            let source = row.cut.id;
            let publication = capture.publication(source, phase);
            if match writer {
                DreamOwnerWriter::Rel(w) => w.dream_batch_published(publication),
                DreamOwnerWriter::Phy(w) => w.dream_batch_published(publication),
            } {
                continue;
            }
            let state = read(writer)?;
            if !eligible(&state, source, &ready, excluded) {
                continue;
            }
            let owner = view(writer);
            let mut selected = Vec::new();
            let mut classifications = Vec::new();
            let mut verifications = Vec::new();
            let mut decisions = Vec::new();
            let mut skipped = Vec::new();
            for pair in by_source.get(&source).into_iter().flatten() {
                let other = pair.input.ends[1].id;
                let FixedDreamResult::Complete { kind, evidence } = &pair.result else {
                    continue;
                };
                if (!maintenance && pair_phase(*kind) != phase)
                    || owner.dream_pair_evaluated(source, other)
                    || !eligible(&state, other, &ready, excluded)
                    || already_related(&owner, source, other)
                {
                    continue;
                }
                let saved = SavedEvaluation::read(evidence)?;
                if saved.accepted_kind() != *kind {
                    return Err(DreamWorkflowError::StaleSnapshot);
                }
                selected.push(other);
                if let Some(classification) = saved.classification {
                    let key = (classification.a, classification.b);
                    if key != (source.min(other), source.max(other)) {
                        return Err(DreamWorkflowError::StaleSnapshot);
                    }
                    if kind.is_some() {
                        decisions.push(pair_decision(&classification));
                    } else if classification.relation != reliquary_dream::DreamRelationKind::None {
                        skipped.push(other);
                    }
                    classifications.push(classification);
                    verifications.extend(saved.verification);
                } else {
                    skipped.push(other);
                }
            }
            if selected.is_empty() && phase != FixedDreamPhase::Duplicate {
                continue;
            }
            let mut draft = prepare_dream_batch(&owner, owner.owner_id(), source, &selected)?
                .reduce_saved(classifications, verifications, decisions, skipped)?;
            // The first-cycle settlement owns ordinary promotion. Keep the
            // organizer's canonical and retirement effects with their links.
            draft.plan.lifecycle_intents.retain(|intent| {
                intent.lifecycle_state != "knowledge"
                    && (phase != FixedDreamPhase::Supersession
                        || (intent.archived && intent.superseded_by.is_some()))
            });
            if selected.is_empty() && draft.plan.lifecycle_intents.is_empty() {
                continue;
            }
            let mut cut = prepare_dream_batch_cut(owner.owner_id(), publication, &draft, now)?;
            retain_archival_edges(&mut cut, &state);
            if cut.pairs.is_empty() && cut.changes.is_empty() && cut.lifecycles.is_empty() {
                continue;
            }
            match writer {
                DreamOwnerWriter::Rel(w) => w.commit_fixed_dream(id, cut),
                DreamOwnerWriter::Phy(w) => w.commit_fixed_dream(id, cut),
            }
            .map_err(map_dream_owner_write)?;
        }
    }
    // A lifecycle publication may have retired an endpoint of another saved
    // decision. Close only its pending work, leaving the judged-pair ledger intact.
    let (updates, jobs) = unfinished(writer, &capture, excluded)?;
    for page in updates.chunks(FIXED_DREAM_UPDATES) {
        save_fixed_dream(writer, id, page.to_vec())?;
    }
    Ok(jobs.is_empty())
}

fn retain_archival_edges(cut: &mut DreamBatchCut, read: &ManagementRead<'_>) {
    let retired: BTreeMap<_, _> = cut
        .lifecycles
        .iter()
        .filter(|intent| intent.archived)
        .map(|intent| (intent.memory_id, intent.superseded_by))
        .collect();
    cut.changes.retain(|change| {
        let (NodeRef::Memory(a), NodeRef::Memory(b)) = (change.source, change.target) else {
            return false;
        };
        let (a, b) = (MemoryId(a), MemoryId(b));
        if [a, b]
            .into_iter()
            .any(|id| read.memory_record(id, None).is_ok_and(|m| m.archived))
        {
            return false;
        }
        match change.kind {
            RelationKind::Supersedes if change.active && retired.get(&b) == Some(&Some(a)) => true,
            RelationKind::DuplicateOf
                if change.active
                    && !retired.get(&a).is_some_and(Option::is_some)
                    && !retired.get(&b).is_some_and(Option::is_some) =>
            {
                true
            }
            _ => !retired.contains_key(&a) && !retired.contains_key(&b),
        }
    });
    cut.pairs.retain(|pair| {
        !retired.contains_key(&pair.source) && !retired.contains_key(&pair.candidate)
            || match pair.kind {
                Some(RelationKind::Supersedes) => true,
                Some(RelationKind::DuplicateOf) => [pair.source, pair.candidate]
                    .into_iter()
                    .all(|id| !retired.get(&id).is_some_and(Option::is_some)),
                _ => false,
            }
    });
}

pub fn settle_fixed_dream(
    writer: &mut DreamOwnerWriter<'_>,
    id: [u8; 32],
    now: i64,
) -> Result<(), DreamWorkflowError> {
    let capture = capture(writer, id)?;
    if let FixedDreamScope::Maintenance { pass, .. } = &capture.scope {
        if read(writer)?.pending_dream_maintenance().is_some()
            && !recover_dream_maintenance(writer)?
        {
            if read(writer)?
                .dream_maintenance_memory(pass.source)
                .is_some()
            {
                complete(writer, *pass, now)?;
            } else {
                match writer {
                    DreamOwnerWriter::Rel(w) => {
                        w.cancel_retired_dream_maintenance(pass.publication)
                    }
                    DreamOwnerWriter::Phy(w) => {
                        w.cancel_retired_dream_maintenance(pass.publication)
                    }
                }
                .map_err(map_dream_owner_write)?;
            }
        }
    } else {
        for source in &capture.sources {
            let read = read(writer)?;
            if read.dream_source_withdrawn(source.cut.id)
                || read
                    .first_dream_pass(source.cut.id)
                    .is_some_and(|(_, settled)| settled)
            {
                continue;
            }
            match (&capture.scope, &mut *writer) {
                (FixedDreamScope::Import(import), DreamOwnerWriter::Rel(w)) => {
                    settle_native_import_initial_dream(w, import, source.cut.id)?;
                }
                _ => {
                    dream::settle(writer, &source.pass)?;
                    enroll_settled_memory(writer, source.cut.id, now)?;
                }
            }
        }
    }
    match writer {
        DreamOwnerWriter::Rel(w) => w.finish_fixed_dream(id),
        DreamOwnerWriter::Phy(w) => w.finish_fixed_dream(id),
    }
    .map_err(map_dream_owner_write)
}
