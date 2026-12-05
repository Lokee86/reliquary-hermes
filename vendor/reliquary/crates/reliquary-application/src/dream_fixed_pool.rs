//! Shared fixed-pool Dream preparation, evaluation and durable publication.
use crate::{
    DreamOwnerWriter, DreamWorkflowError, EntityOwnerSession,
    dream_batch_workflow::map_dream_owner_write,
    dream_candidates::already_related,
    dream_workflow::{DREAM_GRAPH_KINDS, prepare_dream_organization},
    live_processing::{dream, dream_maintenance::ranked_with_exact_reference},
};
use reliquary_dream::{
    DREAM_CLASSIFIER_CONTRACT_VERSION, DREAM_VERIFIER_CONTRACT_VERSION, DreamMemory,
};
use reliquary_owner_session::{
    DreamMemoryCut, FIXED_DREAM_SOURCES, FIXED_DREAM_UPDATES, FixedDreamCapture, FixedDreamInput,
    FixedDreamPair, FixedDreamPhase, FixedDreamResult, FixedDreamScope, FixedDreamSource,
    FixedDreamUpdate, ManagementRead, RelWriter,
    model::{CompatibilityProfileId, MemoryId, MemoryRecord, NodeRef, RelationKind},
};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

mod evaluation;
mod publication;
#[cfg(test)]
pub(crate) mod tests;
pub use evaluation::{FIXED_DREAM_WORKERS, FixedDreamEvaluation};
use evaluation::{Job, SavedEvaluation};
pub use publication::{publish_fixed_dream, settle_fixed_dream};

pub struct FixedDreamRun<'a> {
    pub scope: FixedDreamScope,
    pub profile: CompatibilityProfileId,
    pub model: &'a str,
    pub route_policy: [u8; 32],
}

impl FixedDreamRun<'_> {
    pub fn live_scope(
        origin: [u8; 16],
        import: Option<&str>,
        model: &str,
        policy: [u8; 32],
    ) -> FixedDreamScope {
        let mut digest = Sha256::new();
        digest.update(policy);
        if import.is_none() {
            digest.update(model.as_bytes());
        }
        FixedDreamScope::Live {
            origin,
            import: import.map(str::to_owned),
            binding: digest.finalize().into(),
        }
    }

    fn pass(&self, owner: [u8; 16], source: MemoryId) -> String {
        match &self.scope {
            FixedDreamScope::Import(id) => RelWriter::native_import_dream_identity(id, source).0,
            FixedDreamScope::Live { .. } => {
                dream::identity(owner, source, self.profile, self.model, self.route_policy).0
            }
            FixedDreamScope::Maintenance { .. } => String::new(),
        }
    }
}

pub enum FixedDreamNext {
    Complete,
    Legacy(MemoryId),
    Evaluate(FixedDreamEvaluation),
    Publish {
        capture: [u8; 32],
        endpoints: Vec<MemoryId>,
    },
}

fn contract() -> [u8; 32] {
    let mut digest = Sha256::new();
    digest.update(b"reliquary-fixed-dream-v1-default-policy\0");
    digest.update(DREAM_CLASSIFIER_CONTRACT_VERSION);
    digest.update(DREAM_VERIFIER_CONTRACT_VERSION);
    digest.finalize().into()
}

fn read<'a>(writer: &'a DreamOwnerWriter<'_>) -> Result<ManagementRead<'a>, DreamWorkflowError> {
    match writer {
        DreamOwnerWriter::Rel(w) => Ok(w.read_session().management_read()),
        DreamOwnerWriter::Phy(w) => w.management_read().map_err(map_dream_owner_write),
    }
}

fn view<'a>(writer: &'a DreamOwnerWriter<'_>) -> EntityOwnerSession<'a> {
    match writer {
        DreamOwnerWriter::Rel(w) => EntityOwnerSession::Rel(w.read_session()),
        DreamOwnerWriter::Phy(w) => EntityOwnerSession::MountedPhy(w),
    }
}

fn observation(record: &MemoryRecord) -> DreamMemoryCut {
    DreamMemoryCut {
        id: record.id,
        revision: record.revision,
        body_id: record.body_id,
    }
}

fn eligible(
    read: &ManagementRead<'_>,
    id: MemoryId,
    ready: &BTreeSet<MemoryId>,
    excluded: &BTreeSet<MemoryId>,
) -> bool {
    !excluded.contains(&id)
        && read.memory_is_readable(id)
        && read.memory_record(id, None).is_ok_and(|record| {
            !record.archived
                && record.superseded_by.is_none()
                && match record.lifecycle_state.as_str() {
                    "knowledge" | "canonical" => true,
                    "extracted" => ready.contains(&id),
                    _ => false,
                }
        })
}

fn prepare_pair(
    owner: &EntityOwnerSession<'_>,
    read: &ManagementRead<'_>,
    ids: [MemoryId; 2],
    contexts: &mut BTreeMap<MemoryId, Arc<DreamMemory>>,
) -> Result<(FixedDreamInput, [Arc<DreamMemory>; 2]), DreamWorkflowError> {
    let [a, b] = ids;
    let nodes = ids.map(|id| NodeRef::Memory(id.0));
    let related = DREAM_GRAPH_KINDS.into_iter().any(|kind| {
        owner.graph_relation(nodes[0], nodes[1], kind).is_some()
            || owner.graph_relation(nodes[1], nodes[0], kind).is_some()
    });
    let memories = if related {
        let [a, b]: [DreamMemory; 2] =
            prepare_dream_organization(owner, owner.owner_id(), a, &[b])?
                .into_contexts()
                .try_into()
                .map_err(|_| DreamWorkflowError::StaleSnapshot)?;
        [Arc::new(a), Arc::new(b)]
    } else {
        // Most admitted pairs have no prior direct relation. Share their
        // immutable bodies instead of copying them into every worker job.
        let mut context = |id| -> Result<Arc<DreamMemory>, DreamWorkflowError> {
            use std::collections::btree_map::Entry;
            let value = match contexts.entry(id) {
                Entry::Occupied(row) => row.into_mut(),
                Entry::Vacant(row) => {
                    let memory = prepare_dream_organization(owner, owner.owner_id(), id, &[])?
                        .into_contexts()
                        .pop()
                        .ok_or(DreamWorkflowError::StaleSnapshot)?;
                    row.insert(Arc::new(memory))
                }
            };
            Ok(value.clone())
        };
        [context(a)?, context(b)?]
    };
    let cuts = [
        observation(
            read.memory_record(a, None)
                .map_err(|e| map_dream_owner_write(e.into()))?,
        ),
        observation(
            read.memory_record(b, None)
                .map_err(|e| map_dream_owner_write(e.into()))?,
        ),
    ];
    Ok((
        FixedDreamInput {
            ends: cuts,
            fingerprint: fingerprint(&memories)?,
        },
        memories,
    ))
}

fn fingerprint(memories: &[Arc<DreamMemory>; 2]) -> Result<[u8; 32], DreamWorkflowError> {
    // Body identity binds the text. Hash the remaining fields sent to the
    // evaluator, including inactive direct graph facts and temporal scope.
    let facts = memories.each_ref().map(|m| {
        (
            m.body_id,
            &m.category,
            &m.memory_type,
            &m.lifecycle_state,
            m.source_timestamp_ns,
            &m.temporal,
            &m.graph_relations,
        )
    });
    let bytes =
        serde_json::to_vec(&facts).map_err(|e| DreamWorkflowError::OwnerRead(e.to_string()))?;
    Ok(Sha256::digest(bytes).into())
}

fn start_capture(
    writer: &mut DreamOwnerWriter<'_>,
    run: &FixedDreamRun<'_>,
    ids: &[MemoryId],
    excluded: &BTreeSet<MemoryId>,
) -> Result<(), DreamWorkflowError> {
    let read = read(writer)?;
    let owner = view(writer);
    let sources: Vec<_> = ids
        .iter()
        .copied()
        .take(FIXED_DREAM_SOURCES)
        .map(|id| {
            let record = read
                .memory_record(id, None)
                .map_err(|e| map_dream_owner_write(e.into()))?;
            Ok(FixedDreamSource {
                cut: observation(record),
                pass: run.pass(owner.owner_id(), id),
            })
        })
        .collect::<Result<_, DreamWorkflowError>>()?;
    let ready: BTreeSet<_> = sources.iter().map(|row| row.cut.id).collect();
    let mut seen = BTreeMap::<_, usize>::new();
    let mut pairs: Vec<FixedDreamPair> = Vec::new();
    let mut contexts = BTreeMap::new();
    for source in sources.iter().rev() {
        let id = source.cut.id;
        let candidates =
            ranked_with_exact_reference(&owner, &read, id, run.profile, |candidate| {
                eligible(&read, candidate, &ready, excluded)
                    && match (&run.scope, &*writer) {
                        (FixedDreamScope::Import(import), DreamOwnerWriter::Rel(w)) => {
                            ready.contains(&candidate)
                                || w.native_import_dream_candidate_ready(import, candidate)
                        }
                        (FixedDreamScope::Maintenance { .. }, _) => {
                            read.dream_maintenance_memory(candidate).is_some()
                        }
                        _ => true,
                    }
            })?;
        for other in candidates {
            let key = (id.min(other), id.max(other));
            if let Some(&index) = seen.get(&key) {
                pairs[index].reciprocal = true;
            } else {
                let (input, _) = prepare_pair(&owner, &read, [id, other], &mut contexts)?;
                seen.insert(key, pairs.len());
                pairs.push(FixedDreamPair {
                    input,
                    reciprocal: false,
                    result: FixedDreamResult::Pending,
                });
            }
        }
    }
    let order: BTreeMap<_, _> = sources
        .iter()
        .enumerate()
        .map(|(n, s)| (s.cut.id, n))
        .collect();
    pairs.sort_by_key(|job| (order[&job.input.ends[0].id], job.input.ends[1].id));
    let mut capture = FixedDreamCapture {
        id: [0; 32],
        scope: run.scope.clone(),
        profile: run.profile,
        contract: contract(),
        graph: owner.graph_version(),
        memory: owner.memory_version(),
        sources,
        pairs,
    };
    capture.id = capture
        .identity(owner.owner_id())
        .map_err(map_dream_owner_write)?;
    match writer {
        DreamOwnerWriter::Rel(w) => w.begin_fixed_dream(capture),
        DreamOwnerWriter::Phy(w) => w.begin_fixed_dream(capture),
    }
    .map_err(map_dream_owner_write)
}

fn bind_sources(
    writer: &mut DreamOwnerWriter<'_>,
    capture: &FixedDreamCapture,
) -> Result<(), DreamWorkflowError> {
    for source in &capture.sources {
        if source.pass.is_empty() {
            continue; // Maintenance has a separate cadence receipt.
        }
        let state = read(writer)?;
        if state.first_dream_pass(source.cut.id).is_some()
            || state.dream_source_withdrawn(source.cut.id)
        {
            continue;
        }
        let current = observation(
            state
                .memory_record(source.cut.id, None)
                .map_err(|e| map_dream_owner_write(e.into()))?,
        );
        match (&capture.scope, &mut *writer) {
            (FixedDreamScope::Import(id), DreamOwnerWriter::Rel(w)) => w
                .bind_native_import_dream_frontier(
                    id,
                    source.pass.clone(),
                    current,
                    Vec::new(),
                    w.read_session().rel_turn_count(),
                ),
            (_, DreamOwnerWriter::Rel(w)) => w
                .begin_initial_dream_frontier(
                    source.pass.clone(),
                    current,
                    Vec::new(),
                    w.read_session().rel_turn_count(),
                )
                .map(|_| ()),
            (_, DreamOwnerWriter::Phy(w)) => w
                .begin_initial_dream_frontier(source.pass.clone(), current, Vec::new(), 1)
                .map(|_| ()),
        }
        .map_err(map_dream_owner_write)?;
    }
    Ok(())
}

pub fn save_fixed_dream(
    writer: &mut DreamOwnerWriter<'_>,
    id: [u8; 32],
    mut rows: Vec<FixedDreamUpdate>,
) -> Result<(), DreamWorkflowError> {
    let owner = view(writer);
    rows.retain(|row| {
        let [a, b] = row.input.ends;
        !owner.dream_pair_evaluated(a.id, b.id)
    });
    if rows.is_empty() {
        return Ok(());
    }
    match writer {
        DreamOwnerWriter::Rel(w) => w.save_fixed_dream(id, rows),
        DreamOwnerWriter::Phy(w) => w.save_fixed_dream(id, rows),
    }
    .map_err(map_dream_owner_write)
}

fn endpoints(capture: &FixedDreamCapture) -> Vec<MemoryId> {
    let ids: BTreeSet<_> = capture
        .sources
        .iter()
        .map(|s| s.cut.id)
        .chain(
            capture
                .pairs
                .iter()
                .flat_map(|job| job.input.ends.map(|cut| cut.id)),
        )
        .collect();
    ids.into_iter().collect()
}

pub fn prepare_fixed_dream(
    writer: &mut DreamOwnerWriter<'_>,
    run: &FixedDreamRun<'_>,
    sources: &[MemoryId],
    excluded: &BTreeSet<MemoryId>,
) -> Result<FixedDreamNext, DreamWorkflowError> {
    let state = read(writer)?;
    if state.fixed_dream_capture().is_none() {
        if let (FixedDreamScope::Import(import), DreamOwnerWriter::Rel(w)) = (&run.scope, &*writer)
            && let Some(source) = w.pending_native_import_dream_source(import)
        {
            return Ok(FixedDreamNext::Legacy(source));
        }
        let mut ready = BTreeSet::new();
        let mut order = Vec::new();
        for &id in sources {
            if !matches!(run.scope, FixedDreamScope::Maintenance { .. }) {
                match state.first_dream_pass(id) {
                    Some((_, true)) => continue,
                    Some((_, false)) => return Ok(FixedDreamNext::Legacy(id)),
                    None => (),
                }
            }
            if ready.len() < FIXED_DREAM_SOURCES && ready.insert(id) {
                order.push(id);
            }
        }
        order.retain(|&id| eligible(&state, id, &ready, excluded));
        if order.is_empty() {
            return Ok(FixedDreamNext::Complete);
        }
        start_capture(writer, run, &order, excluded)?;
    }
    let capture = read(writer)?
        .fixed_dream_capture()
        .cloned()
        .ok_or(DreamWorkflowError::StaleSnapshot)?;
    if capture.scope != run.scope
        || capture.profile != run.profile
        || capture.contract != contract()
    {
        return Err(DreamWorkflowError::IncompleteFrontier);
    }
    bind_sources(writer, &capture)?;
    let (updates, jobs) = unfinished(writer, &capture, excluded)?;
    for page in updates.chunks(FIXED_DREAM_UPDATES) {
        save_fixed_dream(writer, capture.id, page.to_vec())?;
    }
    let endpoints = endpoints(&capture);
    if jobs.is_empty() {
        Ok(FixedDreamNext::Publish {
            capture: capture.id,
            endpoints,
        })
    } else {
        Ok(FixedDreamNext::Evaluate(FixedDreamEvaluation {
            capture: capture.id,
            endpoints,
            jobs,
        }))
    }
}

fn unfinished(
    writer: &DreamOwnerWriter<'_>,
    capture: &FixedDreamCapture,
    excluded: &BTreeSet<MemoryId>,
) -> Result<(Vec<FixedDreamUpdate>, Vec<Job>), DreamWorkflowError> {
    let state = read(writer)?;
    let owner = view(writer);
    let ready = capture.sources.iter().map(|s| s.cut.id).collect();
    let mut updates = Vec::new();
    let mut jobs = Vec::new();
    let mut contexts = BTreeMap::new();
    for (index, pair) in capture.pairs.iter().enumerate() {
        let ids @ [a, b] = pair.input.ends.map(|end| end.id);
        if owner.dream_pair_evaluated(a, b) || pair.result == FixedDreamResult::Ineligible {
            continue;
        }
        if !ids
            .into_iter()
            .all(|id| eligible(&state, id, &ready, excluded))
            || already_related(&owner, a, b)
        {
            updates.push(FixedDreamUpdate {
                index,
                input: pair.input,
                result: FixedDreamResult::Ineligible,
            });
            continue;
        }
        if matches!(pair.result, FixedDreamResult::Complete { .. })
            && capture.graph == owner.graph_version()
            && capture.memory == owner.memory_version()
        {
            continue;
        }
        let (current, memories) = prepare_pair(&owner, &state, ids, &mut contexts)?;
        let mut normalized = None;
        let same = current == pair.input || {
            let mut prior_context = memories.clone();
            let reusable = same_capture_revisions(
                &owner,
                &state,
                capture,
                pair.input,
                current,
                &mut prior_context,
            )? && fingerprint(&prior_context)? == pair.input.fingerprint;
            if reusable {
                normalized = Some(prior_context);
            }
            reusable
        };
        let result = if same {
            &pair.result
        } else {
            updates.push(FixedDreamUpdate {
                index,
                input: current,
                result: FixedDreamResult::Pending,
            });
            &FixedDreamResult::Pending
        };
        let saved = match result {
            FixedDreamResult::Pending => None,
            FixedDreamResult::Classified(bytes) => Some(SavedEvaluation::read(bytes)?),
            _ => continue,
        };
        jobs.push(Job {
            index,
            input: if same { pair.input } else { current },
            memories: normalized.unwrap_or(memories),
            saved,
        });
    }
    Ok((updates, jobs))
}

fn same_capture_revisions(
    owner: &EntityOwnerSession<'_>,
    state: &ManagementRead<'_>,
    capture: &FixedDreamCapture,
    prior: FixedDreamInput,
    current: FixedDreamInput,
    contexts: &mut [Arc<DreamMemory>; 2],
) -> Result<bool, DreamWorkflowError> {
    for ((prior, current), context) in prior.ends.into_iter().zip(current.ends).zip(contexts) {
        if current == prior {
            continue;
        }
        if current.body_id != prior.body_id || current.revision < prior.revision {
            return Ok(false);
        }
        let history = owner
            .memory_history(prior.id)
            .map_err(map_dream_owner_write)?
            .ok_or(DreamWorkflowError::StaleSnapshot)?;
        let same_capture = history
            .revisions
            .iter()
            .filter(|r| r.record.revision > prior.revision)
            .all(|r| {
                let Some(id) = r
                    .record
                    .mutation_id
                    .strip_prefix("dream-batch:")
                    .and_then(|suffix| suffix.split(':').next())
                else {
                    return false;
                };
                capture.sources.iter().any(|s| {
                    FixedDreamPhase::ORDER
                        .into_iter()
                        .any(|phase| hex(&capture.publication(s.cut.id, phase)) == id)
                })
            });
        if !same_capture {
            return Ok(false);
        }
        Arc::make_mut(context).lifecycle_state = state
            .memory_record(prior.id, Some(prior.revision))
            .map_err(|e| map_dream_owner_write(e.into()))?
            .lifecycle_state
            .clone();
    }
    Ok(true)
}

fn hex(digest: &[u8; 32]) -> String {
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}
