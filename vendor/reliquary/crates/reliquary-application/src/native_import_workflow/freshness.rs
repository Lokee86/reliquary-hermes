//! Historical Freshness for staged and completed native imports.

use reliquary_freshness::historical_planner::{HistoricalSource, HistoricalTimeline, SourceKey};
use reliquary_freshness::{
    historical_dream::historical_dream_event_id,
    historical_import::{HistoricalImportGraph, score_historical_import},
    historical_planner::MemoryAvailability,
    historical_propagation::{HistoricalPropagationEvent, HistoricalPropagationKind},
    historical_scorer::HistoricalScoreEvent,
};
use reliquary_owner_session::{
    NativeImportMemoryAvailability, OwnerSessionError, RelWriter,
    records::{ImportEpochStatus, ImportFreshnessSettlement},
};

/// Validate the accepted Archive clock before freezing the import settlement.
/// Use accepted positions so an import cannot move previously credited turns.
pub fn settle_native_import(
    writer: &mut RelWriter,
    import_id: &str,
) -> Result<ImportFreshnessSettlement, OwnerSessionError> {
    if writer
        .read_session()
        .native_import_settlement(import_id)
        .is_some()
    {
        return writer.settle_native_import(import_id);
    }
    if !writer
        .read_session()
        .has_native_import_historical_freshness(import_id)
    {
        publish_historical_freshness(writer, import_id)?;
    }
    writer.settle_native_import(import_id)
}

/// Correct the historical score projection at a completed import's original
/// owner cut. The import completion and accepted semantic work remain durable.
pub fn rescore_completed_native_import_freshness(
    writer: &mut RelWriter,
    import_id: &str,
) -> Result<bool, OwnerSessionError> {
    if !matches!(
        writer.read_session().import_status(import_id),
        Some(ImportEpochStatus::Completed { .. })
    ) {
        return Err(OwnerSessionError::Record(
            "historical Freshness correction requires a completed import".into(),
        ));
    }
    if writer
        .read_session()
        .has_archive_timeline_freshness(import_id)
    {
        return Ok(false);
    }
    publish_historical_freshness(writer, import_id)
}

fn publish_historical_freshness(
    writer: &mut RelWriter,
    import_id: &str,
) -> Result<bool, OwnerSessionError> {
    import_timeline(writer)?;
    let input = writer.native_import_freshness_input(import_id)?;
    let events = input
        .historical_events
        .iter()
        .map(|event| {
            (
                historical_dream_event_id(input.owner_id, input.import_digest, event.source),
                HistoricalPropagationEvent {
                    kind: HistoricalPropagationKind::FirstCycleDream,
                    position: event.position,
                    roots: event.roots.clone(),
                    credit_excluded: event.credit_excluded.clone(),
                },
            )
        })
        .collect::<Vec<_>>();
    let retained = input
        .retained_events
        .iter()
        .map(|event| HistoricalScoreEvent {
            recipient: event.recipient,
            position: event.position,
            event_id: event.event_id,
            amount: event.amount,
        })
        .collect::<Vec<_>>();
    let availability = input
        .availability
        .iter()
        .map(|(id, value)| {
            let value = match value {
                NativeImportMemoryAvailability::Supported { position } => {
                    MemoryAvailability::Supported {
                        position: *position,
                    }
                }
                NativeImportMemoryAvailability::Unsupported => MemoryAvailability::Unsupported,
                NativeImportMemoryAvailability::CreditExcluded => {
                    MemoryAvailability::CreditExcluded
                }
            };
            (*id, value)
        })
        .collect();
    let records = score_historical_import(
        &input.initial_records,
        &events,
        &retained,
        HistoricalImportGraph {
            adjacency: &input.adjacency,
            memberships: &input.memberships,
            authorized: &input.authorized,
            availability: &availability,
        },
        input.settlement_cut,
        &writer.read_session().freshness_policy(),
    )
    .map_err(OwnerSessionError::Record)?;
    writer.publish_native_import_historical_freshness(import_id, input.evidence_digest, records)
}

pub(super) fn import_timeline(writer: &RelWriter) -> Result<HistoricalTimeline, OwnerSessionError> {
    let owner = writer.read_session();
    let accepted = owner.accepted_turn_sources();
    let mut sources = Vec::with_capacity(accepted.len());
    let mut positions = std::collections::BTreeMap::new();
    for source in accepted {
        let node = owner
            .archive_node(&source.conversation_id, &source.node_id)
            .ok_or_else(|| OwnerSessionError::Record("accepted Archive node is missing".into()))?;
        let key = SourceKey {
            conversation_id: source.conversation_id,
            node_id: source.node_id,
        };
        if let Some(position) = source.activity_position {
            positions.insert(key.clone(), position);
        }
        sources.push(HistoricalSource {
            key,
            parent_id: node.parent_id.clone(),
            role: node.role.clone(),
            timestamp_ns: node.timestamp_ns,
        });
    }
    HistoricalTimeline::from_accepted_archive(sources, &positions, owner.rel_turn_count())
        .map_err(|error| OwnerSessionError::Record(error.to_string()))
}
