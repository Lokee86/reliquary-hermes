//! Independent bounded one-hop retrieval for each supplied anchor.

use super::*;
use reliquary_owner_session::model::NodeRef;
use reliquary_retrieval::agentic::MAX_AGENTIC_CANDIDATES;

pub(super) fn evaluate(
    endpoint: &dyn DecisionEndpoint,
    owner: [u8; 16],
    turn: &RetrievalTurn,
    relations: &[Relation],
    anchors: &[MemoryId],
    by_id: BTreeMap<MemoryId, &AgenticMemory>,
    temporal: Option<&TemporalOffer>,
    eligibility: Option<&AgenticScope<'_>>,
) -> Result<RetrievalEvaluation, String> {
    struct PreparedAnchor {
        report: RetrievalAnchorReport,
        offered: Vec<MemoryId>,
    }

    let mut prepared = Vec::with_capacity(anchors.len());
    for anchor in anchors {
        let mut evidence = BTreeSet::new();
        for edge in relations.iter().filter(|edge| edge.active) {
            let (NodeRef::Memory(source), NodeRef::Memory(target)) = (edge.source, edge.target)
            else {
                continue;
            };
            let (source, target) = (MemoryId(source), MemoryId(target));
            let (neighbor, direction) = if source == *anchor {
                (target, RetrievalDirection::Outgoing)
            } else if target == *anchor {
                (source, RetrievalDirection::Incoming)
            } else {
                continue;
            };
            if neighbor != *anchor && by_id.contains_key(&neighbor) {
                evidence.insert(RetrievalRelationEvidence {
                    neighbor,
                    kind: edge.kind,
                    direction,
                });
            }
        }

        let neighbors = evidence
            .iter()
            .map(|edge| edge.neighbor)
            .collect::<BTreeSet<_>>();
        let declined_neighbors = neighbors
            .iter()
            .filter(|id| turn.searched().contains(id) && !turn.selected().contains(id))
            .count();
        let unseen = neighbors
            .into_iter()
            .filter(|id| !turn.searched().contains(id) && !turn.selected().contains(id))
            .collect::<Vec<_>>();
        let unseen_neighbors = unseen.len();
        let mut ranked = unseen
            .into_iter()
            .map(|id| (id, by_id[&id].freshness))
            .collect::<Vec<_>>();
        ranked.sort_by(|(a_id, a), (b_id, b)| b.cmp(a).then_with(|| a_id.cmp(b_id)));
        ranked.truncate(MAX_AGENTIC_CANDIDATES);
        let offered = ranked.iter().map(|(id, _)| *id).collect::<Vec<_>>();
        let report = RetrievalAnchorReport {
            anchor: *anchor,
            unseen_neighbors,
            declined_neighbors,
            relations: evidence.into_iter().collect(),
            approved: BTreeSet::new(),
        };
        prepared.push(PreparedAnchor { report, offered });
    }

    // Each anchor owns an independent one-hop evaluation. Bound concurrent OS
    // threads while preserving deterministic anchor order in the collected results.
    const MAX_TRAVERSAL_WORKERS: usize = 8;
    let total = prepared.len();
    let worker_count = total.min(MAX_TRAVERSAL_WORKERS);
    let results = if worker_count == 0 {
        Vec::new()
    } else {
        let query = turn.query().unwrap();
        let next = std::sync::atomic::AtomicUsize::new(0);
        let prepared = &prepared;
        let by_id = &by_id;
        let mut ordered: Vec<Option<Result<(RetrievalAnchorReport, Vec<MemoryId>), String>>> =
            (0..total).map(|_| None).collect();
        let worker_results = std::thread::scope(|scope| {
            let handles = (0..worker_count)
                .map(|_| {
                    scope.spawn(|| {
                        let mut local = Vec::new();
                        loop {
                            let index = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            let Some(anchor) = prepared.get(index) else {
                                break;
                            };
                            let outcome = if anchor.offered.is_empty() {
                                Ok(BTreeSet::new())
                            } else {
                                super::decide(
                                    endpoint,
                                    owner,
                                    "traverse_graph",
                                    query,
                                    &anchor.offered,
                                    by_id,
                                    temporal,
                                    eligibility,
                                )
                            }
                            .map(|approved| {
                                let mut report = anchor.report.clone();
                                report.approved = approved;
                                (report, anchor.offered.clone())
                            });
                            local.push((index, outcome));
                        }
                        local
                    })
                })
                .collect::<Vec<_>>();
            handles
                .into_iter()
                .map(|handle| {
                    handle.join().unwrap_or_else(|_| {
                        vec![(usize::MAX, Err("traversal anchor worker panicked".into()))]
                    })
                })
                .collect::<Vec<_>>()
        });
        for batch in worker_results {
            for (index, outcome) in batch {
                if index == usize::MAX {
                    return Err(outcome.unwrap_err());
                }
                ordered[index] = Some(outcome);
            }
        }
        ordered
            .into_iter()
            .map(|entry| entry.unwrap_or_else(|| Err("traversal anchor result missing".into())))
            .collect::<Vec<_>>()
    };
    let mut completed = Vec::with_capacity(results.len());
    for result in results {
        completed.push(result?);
    }
    let mut evaluated_union = BTreeSet::new();
    let mut approved_union = BTreeSet::new();
    let mut reports = Vec::with_capacity(completed.len());
    for (report, offered) in completed {
        evaluated_union.extend(offered);
        approved_union.extend(report.approved.iter().copied());
        reports.push(report);
    }
    let mut staged = turn.clone();
    staged.record_evaluated(evaluated_union);
    let limit = eligibility.map_or(usize::MAX, |scope| {
        scope.ranking.result_limit.min(MAX_AGENTIC_CANDIDATES)
    });
    Ok(RetrievalEvaluation {
        next: staged,
        memories: approved_union
            .into_iter()
            .take(limit)
            .filter_map(|id| by_id.get(&id).map(|memory| (*memory).clone()))
            .collect(),
        already_provided: BTreeSet::new(),
        anchors: reports,
        temporal_evidence: BTreeMap::new(),
        temporal_evidence_truncated: BTreeSet::new(),
        scores: BTreeMap::new(),
    })
}
