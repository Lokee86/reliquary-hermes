use super::instance_owner::RelMount;
use super::*;
use crate::instance_observation_reads::{
    ObservationReadCut, observation_retrieval_candidates, observation_retrieval_id,
    observations_are_current,
};
use crate::instance_passive_retrieval::capture_memory_snapshot;
use reliquary_application::{
    RetrievalAction, RetrievalEvaluation, RetrievalTurn,
    evaluate_snapshot_retrieval_with_observations,
};
use reliquary_application::{TemporalEvidence, TemporalFilter};
use reliquary_owner_session::observation::{ObservationCitation, ObservationSource};
use reliquary_owner_session::{
    FreshnessEventProof, FreshnessMemoryId,
    model::{CompatibilityProfileId, MemoryId},
};
use reliquary_switchboard::{
    DecisionConsumer, DecisionEndpoint, DecisionEndpointError, GeneralEndpoint,
    ModelSwitchboardConfig, resolve_decision_endpoint,
};
use serde::Deserialize;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

const MAX_AGENTIC_OBSERVATIONS: usize = reliquary_application::MAX_AGENTIC_CANDIDATES;

/// Opaque proposal bound to one authenticated Instance, REL, turn, and exact
/// body revisions. It grants no delivery or Freshness authority by itself.
pub struct PreparedMemoryDelivery {
    pub(super) instance_id: Uuid,
    pub(super) principal: String,
    pub(super) owner: OwnerId,
    pub(super) turn_id: String,
    pub(super) controller_id: Uuid,
    pub(super) generation: u64,
    pub(super) use_id: String,
    pub(super) digest: [u8; 32],
    pub(super) payload: Vec<u8>,
    pub(super) evaluation: RetrievalEvaluation,
    pub(super) proof: FreshnessEventProof,
    pub(super) accepted_turn: u64,
    pub(super) profile: Option<CompatibilityProfileId>,
    pub(super) preview: RetrievalPreview,
    pub(super) removal_cut: u64,
    pub(super) phy_generation: Option<[u8; 32]>,
    pub(super) phy_graph: Option<u64>,
    pub(super) phy_memories: Vec<RetrievalMemoryReference>,
    pub(super) dependency_graphs: BTreeMap<OwnerId, u64>,
    pub(super) body_bindings: Vec<(
        reliquary_owner_session::model::MemoryId,
        u64,
        reliquary_owner_session::model::MemoryBodyId,
    )>,
}

impl PreparedMemoryDelivery {
    /// Stable trusted-host operation key for reconciliation and recovery.
    /// The opaque result remains the only authority to deliver its contents.
    pub fn stable_id(&self) -> &str {
        &self.use_id
    }

    pub fn has_rel_memories(&self) -> bool {
        !self.body_bindings.is_empty()
    }
}

/// Result of completing trusted delivery for one exact prepared selection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RetrievalDeliveryOutcome {
    /// The pending selection completed. Observation-only delivery has no
    /// Memory use to record.
    Confirmed { recorded_memory_use: bool },
    /// Exact delivery had already been confirmed.
    Replay,
}

impl RetrievalDeliveryOutcome {
    /// Whether this invocation added a durable Memory-use receipt.
    pub fn recorded_memory_use(self) -> bool {
        matches!(
            self,
            Self::Confirmed {
                recorded_memory_use: true
            }
        )
    }
}

pub struct RetrievalOutcome {
    pub prepared: Option<PreparedMemoryDelivery>,
    pub preview: Option<RetrievalPreview>,
    pub already_provided: BTreeSet<reliquary_owner_session::model::MemoryId>,
    pub anchors: Vec<reliquary_application::RetrievalAnchorReport>,
}

/// The composed MemoryRetrieval route. Resolution follows the existing
/// dedicated, shared decision, adapted general, then unavailable hierarchy.
pub struct MemoryRetrievalRoute(Arc<dyn DecisionEndpoint>);

/// The one query embedding with each owner's independently matched profile.
pub struct MemoryQueryEmbedding {
    pub rel_profile: Option<CompatibilityProfileId>,
    pub phy_profile: Option<CompatibilityProfileId>,
    pub dependencies: BTreeMap<OwnerId, CompatibilityProfileId>,
    pub vector: Vec<f32>,
}
impl MemoryRetrievalRoute {
    /// Bind the endpoint already resolved by the configured runtime.
    pub fn from_endpoint(endpoint: Arc<dyn DecisionEndpoint>) -> Self {
        Self(endpoint)
    }

    pub fn resolve(
        config: &ModelSwitchboardConfig,
        dedicated: Option<Arc<dyn DecisionEndpoint>>,
        shared: Option<Arc<dyn DecisionEndpoint>>,
        general: Option<Arc<dyn GeneralEndpoint>>,
    ) -> Result<Option<Self>, DecisionEndpointError> {
        Ok(resolve_decision_endpoint(
            config,
            DecisionConsumer::MemoryRetrieval,
            dedicated,
            shared,
            general,
        )?
        .map(Self))
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum RetrievalMode {
    #[default]
    Inspect,
    Deliver,
}

pub(super) struct TurnState {
    pub(super) turn: reliquary_application::RetrievalTurn,
    pub(super) generation: u64,
    pub(super) provided_observations: BTreeSet<ObservationCitation>,
    pub(super) pending_use_id: Option<String>,
    pub(super) pending_profile: Option<CompatibilityProfileId>,
    pub(super) handoff_checked: bool,
    pub(super) consumption_confirmed: bool,
    pub(super) profile: Option<CompatibilityProfileId>,
}

/// Host-owned local state for one external conversational turn. It is opaque,
/// bound to the creating Instance, and drops without Gateway-side registration.
pub struct MemoryRetrievalTurn {
    pub(super) instance_id: Uuid,
    pub(super) principal: String,
    pub(super) owner: OwnerId,
    pub(super) turn_id: String,
    pub(super) controller_id: Uuid,
    pub(super) state: std::sync::Mutex<TurnState>,
    mount: Option<RelMount>,
    phy: Option<scoped::PhyRecallBinding>,
    dependencies: Option<scoped::DependencyRecallBinding>,
    mode: RetrievalMode,
    delivery: Mutex<()>,
}

impl MemoryRetrievalTurn {
    pub fn dependency_owners(&self) -> impl Iterator<Item = OwnerId> + '_ {
        self.dependencies
            .iter()
            .flat_map(scoped::DependencyRecallBinding::owners)
    }
}

#[derive(Serialize)]
struct DeliveredMemory<'a> {
    pub(super) owner_id: String,
    pub(super) memory_id: String,
    pub(super) revision: u64,
    pub(super) body_id: String,
    pub(super) title: &'a str,
    pub(super) content: &'a str,
}
#[derive(Serialize)]
struct DeliveryPayload<'a> {
    pub(super) principal: &'a str,
    pub(super) owner_id: String,
    pub(super) turn_id: &'a str,
    pub(super) accepted_turn: u64,
    pub(super) graph_version: u64,
    pub(super) community_generation: Option<u64>,
    pub(super) community_graph_version: Option<u64>,
    pub(super) query: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) temporal_filter: Option<TemporalFilter>,
    pub(super) searched_ids: Vec<String>,
    pub(super) selected_ids: Vec<String>,
    pub(super) memories: Vec<DeliveredMemory<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) selected_observations: Vec<ObservationCitation>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) observations: Vec<&'a ObservationClaim>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) phy_generation: Option<[u8; 32]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) phy_graph: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) phy_owner_id: Option<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) dependency_graphs: BTreeMap<String, u64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) ranked: Vec<RetrievalRankedHit>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DeliveryManifest {
    pub(super) principal: String,
    pub(super) owner_id: String,
    pub(super) turn_id: String,
    pub(super) accepted_turn: u64,
    pub(super) graph_version: u64,
    pub(super) community_generation: Option<u64>,
    pub(super) community_graph_version: Option<u64>,
    pub(super) query: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) temporal_filter: Option<TemporalFilter>,
    pub(super) searched_ids: Vec<String>,
    pub(super) selected_ids: Vec<String>,
    pub(super) memories: Vec<ManifestMemory>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) selected_observations: Vec<ObservationCitation>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) observations: Vec<ObservationClaim>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) phy_generation: Option<[u8; 32]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) phy_graph: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) phy_owner_id: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) dependency_graphs: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) ranked: Vec<RetrievalRankedHit>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ManifestMemory {
    pub(super) owner_id: String,
    pub(super) memory_id: String,
    pub(super) revision: u64,
    pub(super) body_id: String,
    pub(super) title: String,
    pub(super) content: String,
}

#[path = "instance_retrieval_preview.rs"]
pub(crate) mod preview;
pub use preview::{
    RetrievalCut, RetrievalMemory, RetrievalMemoryReference, RetrievalPreview, RetrievalRankedHit,
    RetrievalSource,
};

#[path = "instance_retrieval_scoped.rs"]
mod scoped;
pub use scoped::ActivePhyRecall;

#[path = "instance_context_delivery.rs"]
mod context;
pub use context::{ConfirmedContextDelivery, ContextDeliveryStatus};
#[path = "instance_retrieval_delivery.rs"]
mod delivery;
#[path = "instance_retrieval_prepare.rs"]
mod prepare;
#[path = "instance_retrieval_recovery.rs"]
mod recovery;
#[cfg(test)]
#[path = "instance_retrieval/tests.rs"]
mod tests;
pub(super) fn validate_prepared(
    instance: &Instance,
    turn: &MemoryRetrievalTurn,
    prepared: &PreparedMemoryDelivery,
) -> Result<(), GatewayError> {
    validate_turn_binding(instance, turn, prepared.owner, &prepared.turn_id)?;
    if turn.mode != RetrievalMode::Deliver {
        return Err(GatewayError::InvalidPreparedRetrieval);
    }
    if prepared.instance_id != instance.instance_id
        || prepared.principal != instance.principal.as_ref()
        || prepared.controller_id != turn.controller_id
    {
        return Err(GatewayError::InvalidPreparedRetrieval);
    }
    Ok(())
}
pub(super) fn validate_turn_binding(
    instance: &Instance,
    turn: &MemoryRetrievalTurn,
    owner: OwnerId,
    turn_id: &str,
) -> Result<(), GatewayError> {
    validate_turn_controller(instance, turn, owner, turn_id)?;
    instance.ensure_credential_active()?;
    if let Some(previous) = &turn.mount {
        instance.authorize_rel_access(owner)?;
        let mount = RelMount::capture(instance, owner).map_err(|error| match error {
            GatewayError::UnknownOwner(_) | GatewayError::WrongOwnerKind(_) => {
                GatewayError::StaleRetrieval
            }
            other => other,
        })?;
        if *previous != mount {
            return Err(GatewayError::StaleRetrieval);
        }
    }
    if let Some(phy) = &turn.phy {
        phy.validate(instance)?;
    }
    Ok(())
}
pub(super) fn validate_turn_controller(
    instance: &Instance,
    turn: &MemoryRetrievalTurn,
    owner: OwnerId,
    turn_id: &str,
) -> Result<(), GatewayError> {
    if turn.instance_id != instance.instance_id
        || turn.principal != instance.principal.as_ref()
        || turn.owner != owner
        || turn.turn_id != turn_id
    {
        return Err(GatewayError::InvalidPreparedRetrieval);
    }
    Ok(())
}
pub(super) fn validate_turn_id(turn_id: &str) -> Result<(), GatewayError> {
    if turn_id.trim().is_empty() || turn_id.len() > 512 || turn_id.chars().any(char::is_control) {
        Err(GatewayError::InvalidPreparedRetrieval)
    } else {
        Ok(())
    }
}
pub(super) fn parse_memory_id(value: &str) -> Result<MemoryId, GatewayError> {
    if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(GatewayError::InvalidHandoffReceipt);
    }
    let mut id = [0u8; 32];
    for (index, pair) in value.as_bytes().chunks_exact(2).enumerate() {
        let hex = |byte: u8| match byte {
            b'0'..=b'9' => byte - b'0',
            b'a'..=b'f' => byte - b'a' + 10,
            b'A'..=b'F' => byte - b'A' + 10,
            _ => 255,
        };
        let high = hex(pair[0]);
        let low = hex(pair[1]);
        if high > 15 || low > 15 {
            return Err(GatewayError::InvalidHandoffReceipt);
        }
        id[index] = (high << 4) | low;
    }
    Ok(MemoryId(id))
}
pub(super) fn stable_memory_use_id(
    owner: OwnerId,
    principal: &str,
    turn: &str,
    digest: [u8; 32],
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(owner.as_bytes());
    hasher.update((principal.len() as u64).to_le_bytes());
    hasher.update(principal.as_bytes());
    hasher.update((turn.len() as u64).to_le_bytes());
    hasher.update(turn.as_bytes());
    hasher.update(digest);
    format!("agentic-use-{}", hex(&hasher.finalize()))
}
