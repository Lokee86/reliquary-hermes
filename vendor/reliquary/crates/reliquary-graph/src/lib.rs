//! Owner-local typed Graph and Community persistence.
//!
//! Endpoint IDs are supplied by the owning stores. This crate never discovers
//! foreign records; callers provide an exact admission closure for writes and replay.

use reliquary_container::{Container, ContainerError, ContainerIdentity};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

mod association;
mod community_names;
mod community_scan_merge;
mod community_scan_merge_plan;
mod community_scan_merge_reduce;
mod community_scan_merge_workers;
mod history;
mod partial_community;
mod publication;
pub use association::{
    AssociationEndpoint, USER_ASSOCIATION_MAGIC, UserAssociation, user_association_in_frame,
};
pub use community_names::{
    CommunityRename, CommunityRenameReceipt, rename_graph_version_in_frame, validate_community_name,
};
pub use community_scan_merge::{CommunityGraph, CommunityPartition};
pub use publication::{ClockedGraphPublication, clocked_graph_in_frame, encode_clocked_graph_body};
use std::fmt;

type Id = [u8; 32];
const GRAPH_MAGIC: &[u8; 8] = b"RELGRF01";
const COMMUNITY_MAGIC: &[u8; 8] = b"RELCOM01";
const PARTIAL_COMMUNITY_MAGIC: &[u8; 8] = b"RELCMP01";
const RETAINED_COMMUNITY_MAGIC: &[u8; 8] = b"RELCOM02";

fn graph_replay_frame(prefix: &[u8]) -> bool {
    if prefix.starts_with(b"RELPUB") {
        // Keep malformed and future envelopes for the ordinary decoder to reject.
        return match reliquary_container::decode_publication(prefix) {
            Ok(Some(publication)) => publication.body.starts_with(b"RELGPB"),
            _ => true,
        };
    }
    [
        b"RELGRF".as_slice(),
        b"RELASC",
        b"RELGPB",
        b"RELDRB",
        b"RELMCOR",
        b"RELDRG",
        b"RELDRS",
    ]
    .iter()
    .any(|marker| prefix.starts_with(marker))
}

fn community_replay_frame(prefix: &[u8]) -> bool {
    [
        COMMUNITY_MAGIC.as_slice(),
        PARTIAL_COMMUNITY_MAGIC,
        RETAINED_COMMUNITY_MAGIC,
        b"RELCMN01",
    ]
    .iter()
    .any(|marker| prefix.starts_with(*marker))
}

#[derive(
    Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, serde::Serialize, serde::Deserialize,
)]
pub enum NodeRef {
    Memory(Id),
    Entity(Id),
}

#[derive(
    Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, serde::Serialize, serde::Deserialize,
)]
pub enum RelationKind {
    Topical,
    Factual,
    Causal,
    Recurrent,
    References,
    DuplicateOf,
    Supersedes,
    StructuralParent,
    EntityAssociation,
    PrincipalAssociation,
}

#[derive(
    Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, serde::Serialize, serde::Deserialize,
)]
pub enum RelationOrigin {
    Dream,
    User,
    Perception,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RelationChange {
    pub source: NodeRef,
    pub target: NodeRef,
    pub kind: RelationKind,
    pub active: bool,
    pub origin: RelationOrigin,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Relation {
    pub source: NodeRef,
    pub target: NodeRef,
    pub kind: RelationKind,
    pub active: bool,
    pub origin: RelationOrigin,
    pub graph_version: u64,
}

#[derive(Clone, Debug, Default)]
pub struct GraphAdmission {
    owner_id: Option<[u8; 16]>,
    memories: BTreeSet<Id>,
    historical_memories: BTreeSet<Id>,
    entities: BTreeSet<Id>,
    historical_entities: BTreeSet<Id>,
    principal_entities: BTreeSet<Id>,
}

impl GraphAdmission {
    pub fn for_changes(
        owner_id: [u8; 16],
        memories: impl IntoIterator<Item = Id>,
        entities: impl IntoIterator<Item = (Id, bool)>,
    ) -> Self {
        let mut value = Self {
            owner_id: Some(owner_id),
            memories: memories.into_iter().collect(),
            ..Self::default()
        };
        for (id, principal) in entities {
            value.entities.insert(id);
            if principal {
                value.principal_entities.insert(id);
            }
        }
        value
    }
    pub fn for_replay(
        owner_id: [u8; 16],
        memories: impl IntoIterator<Item = Id>,
        historical_memories: impl IntoIterator<Item = Id>,
        entities: impl IntoIterator<Item = (Id, bool)>,
        historical_entities: impl IntoIterator<Item = Id>,
        historical_principals: impl IntoIterator<Item = Id>,
    ) -> Self {
        let mut value = Self::for_changes(owner_id, memories, entities);
        value.historical_memories.extend(historical_memories);
        value.historical_entities.extend(historical_entities);
        value.principal_entities.extend(historical_principals);
        value
    }
    pub fn owner_id(&self) -> Option<[u8; 16]> {
        self.owner_id
    }
    fn contains(&self, node: NodeRef, replay: bool) -> bool {
        match node {
            NodeRef::Memory(id) => {
                self.memories.contains(&id) || (replay && self.historical_memories.contains(&id))
            }
            NodeRef::Entity(id) => {
                self.entities.contains(&id) || (replay && self.historical_entities.contains(&id))
            }
        }
    }
}

#[derive(
    Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, serde::Serialize, serde::Deserialize,
)]
pub struct CommunityId(pub Id);

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Community {
    pub id: CommunityId,
    pub members: Vec<Id>,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CommunitySnapshot {
    pub generation: u64,
    pub graph_version: u64,
    pub communities: Vec<Community>,
}

/// Exact algorithm inputs and result quality carried by an imported Community generation.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CommunityDerivation {
    pub algorithm_version: u32,
    pub seed: u64,
    pub resolution_bits: u64,
    pub quality_bits: u64,
}

#[derive(Debug)]
pub enum GraphError {
    Container(ContainerError),
    WrongOwner,
    CorruptRecord(&'static str),
    InvalidClosure(&'static str),
    InvalidRelation(&'static str),
    InvalidCommunity(&'static str),
    Leiden(String),
    StaleCommunity,
    UnknownCommunity,
    CommunityRequestConflict,
    VersionExhausted,
}
impl fmt::Display for GraphError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Container(e) => e.fmt(f),
            Self::WrongOwner => f.write_str("Graph record belongs to another owner"),
            Self::CorruptRecord(s) => write!(f, "corrupt Graph record: {s}"),
            Self::InvalidClosure(s) => write!(f, "Graph endpoint closure rejected: {s}"),
            Self::InvalidRelation(s) => write!(f, "invalid Graph relation: {s}"),
            Self::InvalidCommunity(s) => write!(f, "invalid Community snapshot: {s}"),
            Self::Leiden(s) => write!(f, "Leiden calculation failed: {s}"),
            Self::StaleCommunity => f.write_str("Community rename cut is stale"),
            Self::UnknownCommunity => f.write_str("Community does not exist at the accepted cut"),
            Self::CommunityRequestConflict => {
                f.write_str("Community rename request conflicts with its accepted receipt")
            }
            Self::VersionExhausted => f.write_str("Graph version exhausted"),
        }
    }
}
impl std::error::Error for GraphError {}
impl From<ContainerError> for GraphError {
    fn from(value: ContainerError) -> Self {
        Self::Container(value)
    }
}

#[derive(
    Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, serde::Serialize, serde::Deserialize,
)]
struct Key {
    source: NodeRef,
    target: NodeRef,
    kind: RelationKind,
}

impl Key {
    fn for_relation(relation: &Relation) -> Self {
        Self {
            source: relation.source,
            target: relation.target,
            kind: relation.kind,
        }
    }
}

#[derive(Clone)]
pub struct GraphStore {
    owner: [u8; 16],
    identity: ContainerIdentity,
    graph_version: u64,
    user_associations: BTreeMap<[u8; 32], UserAssociation>,
    states: BTreeMap<Key, Relation>,
    history: Vec<Relation>,
    outgoing: BTreeMap<NodeRef, BTreeSet<Key>>,
    incoming: BTreeMap<NodeRef, BTreeSet<Key>>,
    duplicate_incident: BTreeMap<NodeRef, BTreeSet<Key>>,
}

impl GraphStore {
    fn empty(owner: [u8; 16], identity: ContainerIdentity) -> Self {
        Self {
            owner,
            identity,
            graph_version: 0,
            user_associations: BTreeMap::new(),
            states: BTreeMap::new(),
            history: Vec::new(),
            outgoing: BTreeMap::new(),
            incoming: BTreeMap::new(),
            duplicate_incident: BTreeMap::new(),
        }
    }

    pub fn open(container: &Container, admission: &GraphAdmission) -> Result<Self, GraphError> {
        Self::open_with_grouped_dream(container, admission, |_| Ok(None))
    }

    /// Owner-session supplies the decoder for its atomic Dream carrier. Bare
    /// Graph readers fail closed rather than silently dropping grouped effects.
    pub fn open_with_grouped_dream(
        container: &Container,
        admission: &GraphAdmission,
        grouped: impl FnMut(&[u8]) -> Result<Option<Relation>, GraphError>,
    ) -> Result<Self, GraphError> {
        Self::open_with_dream_batches(container, admission, grouped, |_, _| {
            Err(GraphError::CorruptRecord(
                "Dream batch requires owner replay",
            ))
        })
    }
    /// The batch decoder applies its effects to the unpublished Graph. A
    /// replay error discards that Graph, including any partial batch effects.
    pub fn open_with_dream_batches(
        container: &Container,
        admission: &GraphAdmission,
        mut grouped: impl FnMut(&[u8]) -> Result<Option<Relation>, GraphError>,
        mut batch: impl FnMut(&[u8], &mut Self) -> Result<(), GraphError>,
    ) -> Result<Self, GraphError> {
        if admission.owner_id != Some(container.owner_id()) {
            return Err(GraphError::InvalidClosure(
                "admission belongs to another owner",
            ));
        }
        let mut store = Self::empty(container.owner_id(), container.identity());
        let mut frames = container.scan_matching_frames(graph_replay_frame)?;
        while let Some(frame) = frames.next_frame()? {
            if let Some(publication) = clocked_graph_in_frame(frame.payload)? {
                store.replay_clocked(publication, admission)?;
            } else if frame.payload.starts_with(b"RELDRB") {
                batch(frame.payload, &mut store)?;
            } else if let Some((owner, relation)) = decode_graph(frame.payload)? {
                if owner != store.owner {
                    return Err(GraphError::WrongOwner);
                }
                store.apply_replay(relation, admission)?;
            } else if let Some((owner, effect)) = user_association_in_frame(frame.payload)? {
                if owner != store.owner {
                    return Err(GraphError::WrongOwner);
                }
                store.replay_user_association(admission, effect)?;
            } else if frame.payload.starts_with(b"RELMCOR") {
                let relation = grouped(frame.payload)?.ok_or(GraphError::CorruptRecord(
                    "grouped correction requires owner replay",
                ))?;
                store.apply_management_supersession(admission, relation)?;
            } else if frame.payload.starts_with(b"RELDRG") || frame.payload.starts_with(b"RELDRS") {
                let relation = grouped(frame.payload)?.ok_or(GraphError::CorruptRecord(
                    "grouped Dream requires owner replay",
                ))?;
                store.validate_grouped_relation(admission, relation)?;
                store.apply_replay(relation, admission)?;
            }
        }
        Ok(store)
    }
    /// Validate a caller-owned, already-encoded relation before its grouped
    /// physical commit; the owner-session holds the writer lease.
    pub fn validate_grouped_relation(
        &self,
        admission: &GraphAdmission,
        relation: Relation,
    ) -> Result<(), GraphError> {
        if admission.owner_id != Some(self.owner) {
            return Err(GraphError::WrongOwner);
        }
        validate_change(
            admission,
            RelationChange {
                source: relation.source,
                target: relation.target,
                kind: relation.kind,
                active: relation.active,
                origin: relation.origin,
            },
            false,
        )?;
        if !relation.active || relation.origin != RelationOrigin::Dream {
            return Err(GraphError::InvalidRelation(
                "grouped Dream effect must be active Dream",
            ));
        }
        if relation.graph_version
            != self
                .graph_version
                .checked_add(1)
                .ok_or(GraphError::VersionExhausted)?
        {
            return Err(GraphError::CorruptRecord(
                "stale grouped Dream Graph version",
            ));
        }
        if self
            .relation(relation.source, relation.target, relation.kind)
            .is_some_and(|existing| existing.origin == RelationOrigin::User)
        {
            return Err(GraphError::InvalidRelation(
                "Dream cannot replace user-origin relation",
            ));
        }
        Ok(())
    }
    /// Apply only after owner-session has synced the complete grouped carrier.
    pub fn apply_grouped_relation(
        &mut self,
        admission: &GraphAdmission,
        relation: Relation,
    ) -> Result<(), GraphError> {
        self.validate_grouped_relation(admission, relation)?;
        self.apply_relation(relation)
    }
    /// Admit the exact user-origin supersession from the grouped correction carrier.
    pub fn validate_management_supersession(
        &self,
        admission: &GraphAdmission,
        relation: Relation,
    ) -> Result<(), GraphError> {
        if admission.owner_id != Some(self.owner) {
            return Err(GraphError::WrongOwner);
        }
        if !relation.active
            || relation.origin != RelationOrigin::User
            || relation.kind != RelationKind::Supersedes
            || relation.graph_version
                != self
                    .graph_version
                    .checked_add(1)
                    .ok_or(GraphError::VersionExhausted)?
            || self
                .relation(relation.source, relation.target, relation.kind)
                .is_some()
        {
            return Err(GraphError::InvalidRelation(
                "invalid grouped user supersession",
            ));
        }
        validate_change(
            admission,
            RelationChange {
                source: relation.source,
                target: relation.target,
                kind: relation.kind,
                active: relation.active,
                origin: relation.origin,
            },
            true,
        )
    }

    pub fn apply_management_supersession(
        &mut self,
        admission: &GraphAdmission,
        relation: Relation,
    ) -> Result<(), GraphError> {
        self.validate_management_supersession(admission, relation)?;
        self.apply_relation(relation)
    }

    pub fn graph_version(&self) -> u64 {
        self.graph_version
    }
    pub fn owner_id(&self) -> [u8; 16] {
        self.owner
    }
    /// Accepted relation history for owner-session closure validation.
    pub fn history(&self) -> impl Iterator<Item = &Relation> {
        self.history.iter()
    }
    pub fn active_relations(&self) -> impl Iterator<Item = &Relation> {
        self.states.values().filter(|relation| relation.active)
    }

    pub fn relation_state_count(&self) -> usize {
        self.states.len()
    }

    /// Inspect a single indexed neighborhood in outgoing-then-incoming order.
    pub fn incident_relations(&self, node: NodeRef) -> impl Iterator<Item = &Relation> {
        let outgoing = self.outgoing.get(&node).into_iter().flatten();
        let incoming = self
            .incoming
            .get(&node)
            .into_iter()
            .flatten()
            .filter(move |key| key.source != node);
        outgoing
            .chain(incoming)
            .filter_map(move |key| self.states.get(key))
            .filter(|relation| relation.active)
    }
    pub fn relation(
        &self,
        source: NodeRef,
        target: NodeRef,
        kind: RelationKind,
    ) -> Option<&Relation> {
        self.states.get(&Key {
            source,
            target,
            kind,
        })
    }
    pub fn outgoing(&self, node: NodeRef) -> Vec<Relation> {
        self.outgoing
            .get(&node)
            .into_iter()
            .flatten()
            .filter_map(|key| self.states.get(key).copied())
            .filter(|relation| relation.kind != RelationKind::PrincipalAssociation)
            .collect()
    }
    pub fn incoming(&self, node: NodeRef) -> Vec<Relation> {
        self.incoming
            .get(&node)
            .into_iter()
            .flatten()
            .filter_map(|key| self.states.get(key).copied())
            .filter(|relation| relation.kind != RelationKind::PrincipalAssociation)
            .collect()
    }
    pub fn active_memory_nodes(&self) -> BTreeSet<Id> {
        self.states
            .values()
            .filter(|r| r.active && r.kind != RelationKind::PrincipalAssociation)
            .flat_map(|r| [r.source, r.target])
            .filter_map(|n| {
                if let NodeRef::Memory(id) = n {
                    Some(id)
                } else {
                    None
                }
            })
            .collect()
    }
    fn active_memory_nodes_at(&self, version: u64) -> Result<BTreeSet<Id>, GraphError> {
        if version == self.graph_version {
            return Ok(self.active_memory_nodes());
        }
        if version > self.graph_version {
            return Err(GraphError::InvalidCommunity("snapshot is ahead of Graph"));
        }
        let mut state = BTreeMap::<Key, Relation>::new();
        for relation in self.history.iter().filter(|r| r.graph_version <= version) {
            state.insert(
                Key {
                    source: relation.source,
                    target: relation.target,
                    kind: relation.kind,
                },
                *relation,
            );
        }
        Ok(state
            .values()
            .filter(|r| r.active && r.kind != RelationKind::PrincipalAssociation)
            .flat_map(|r| [r.source, r.target])
            .filter_map(|n| {
                if let NodeRef::Memory(id) = n {
                    Some(id)
                } else {
                    None
                }
            })
            .collect())
    }
    pub fn put(
        &mut self,
        container: &mut Container,
        admission: &GraphAdmission,
        changes: &[RelationChange],
    ) -> Result<(), GraphError> {
        self.check_owner(container)?;
        if admission.owner_id != Some(self.owner) {
            return Err(GraphError::InvalidClosure(
                "admission belongs to another owner",
            ));
        }
        if changes.is_empty() {
            return Err(GraphError::InvalidRelation("empty transaction"));
        }
        let mut version = self.graph_version;
        for change in changes {
            validate_change(admission, *change, false)?;
            version = version.checked_add(1).ok_or(GraphError::VersionExhausted)?;
        }
        for change in changes {
            let graph_version = self
                .graph_version
                .checked_add(1)
                .ok_or(GraphError::VersionExhausted)?;
            let relation = Relation {
                source: change.source,
                target: change.target,
                kind: change.kind,
                active: change.active,
                origin: change.origin,
                graph_version,
            };
            let bytes = encode_graph(self.owner, relation);
            container.append(&bytes)?;
            container.sync()?;
            self.apply_relation(relation)?;
        }
        Ok(())
    }
    fn apply_replay(
        &mut self,
        relation: Relation,
        admission: &GraphAdmission,
    ) -> Result<(), GraphError> {
        validate_relation(
            relation.source,
            relation.target,
            relation.kind,
            relation.origin,
        )?;
        validate_endpoints(admission, relation.source, relation.target, true)?;
        let expected = self
            .graph_version
            .checked_add(1)
            .ok_or(GraphError::VersionExhausted)?;
        if relation.graph_version != expected {
            return Err(GraphError::CorruptRecord("noncontiguous graph version"));
        }
        if relation.kind == RelationKind::PrincipalAssociation {
            let NodeRef::Entity(id) = relation.target else {
                unreachable!()
            };
            if !admission.principal_entities.contains(&id) {
                return Err(GraphError::InvalidClosure(
                    "principal identity does not match endpoint",
                ));
            }
        }
        self.apply_relation(relation)
    }
    fn apply_relation(&mut self, relation: Relation) -> Result<(), GraphError> {
        let key = Key::for_relation(&relation);
        if let Some(previous) = self.states.get(&key).copied() {
            self.remove_index(key, previous);
        }
        self.states.insert(key, relation);
        self.index_active_relation(key, &relation);
        self.history.push(relation);
        self.graph_version = relation.graph_version;
        Ok(())
    }
    fn index_active_relation(&mut self, key: Key, relation: &Relation) {
        if relation.active {
            if relation.kind == RelationKind::DuplicateOf {
                self.duplicate_incident
                    .entry(relation.source)
                    .or_default()
                    .insert(key);
                self.duplicate_incident
                    .entry(relation.target)
                    .or_default()
                    .insert(key);
            }
            self.outgoing
                .entry(relation.source)
                .or_default()
                .insert(key);
            self.incoming
                .entry(relation.target)
                .or_default()
                .insert(key);
        }
    }
    fn remove_index(&mut self, key: Key, relation: Relation) {
        if relation.active {
            if relation.kind == RelationKind::DuplicateOf {
                remove_key(&mut self.duplicate_incident, relation.source, key);
                remove_key(&mut self.duplicate_incident, relation.target, key);
            }
            remove_key(&mut self.outgoing, relation.source, key);
            remove_key(&mut self.incoming, relation.target, key);
        }
    }
    fn check_owner(&self, container: &Container) -> Result<(), GraphError> {
        if container.owner_id() == self.owner && container.identity() == self.identity {
            Ok(())
        } else {
            Err(GraphError::WrongOwner)
        }
    }
}

fn remove_key(map: &mut BTreeMap<NodeRef, BTreeSet<Key>>, node: NodeRef, key: Key) {
    if let Some(keys) = map.get_mut(&node) {
        keys.remove(&key);
        if keys.is_empty() {
            map.remove(&node);
        }
    }
}
fn validate_change(
    admission: &GraphAdmission,
    c: RelationChange,
    replay: bool,
) -> Result<(), GraphError> {
    validate_relation(c.source, c.target, c.kind, c.origin)?;
    validate_endpoints(admission, c.source, c.target, replay)?;
    if c.kind == RelationKind::PrincipalAssociation {
        let NodeRef::Entity(id) = c.target else {
            unreachable!()
        };
        if !admission.principal_entities.contains(&id) {
            return Err(GraphError::InvalidClosure(
                "principal identity does not match endpoint",
            ));
        }
    }
    Ok(())
}
fn validate_endpoints(
    a: &GraphAdmission,
    s: NodeRef,
    t: NodeRef,
    replay: bool,
) -> Result<(), GraphError> {
    for node in [s, t] {
        if !a.contains(node, replay) {
            return Err(GraphError::InvalidClosure(
                "endpoint is outside admitted owner snapshot",
            ));
        }
    }
    Ok(())
}
fn validate_relation(
    s: NodeRef,
    t: NodeRef,
    kind: RelationKind,
    origin: RelationOrigin,
) -> Result<(), GraphError> {
    if s == t {
        return Err(GraphError::InvalidRelation("self relation"));
    }
    match kind {
        RelationKind::EntityAssociation | RelationKind::PrincipalAssociation => {
            if !matches!((s, t), (NodeRef::Memory(_), NodeRef::Entity(_)))
                || origin == RelationOrigin::Dream
            {
                return Err(GraphError::InvalidRelation("association shape or origin"));
            }
        }
        _ => {
            if !matches!((s, t), (NodeRef::Memory(_), NodeRef::Memory(_)))
                || origin == RelationOrigin::Perception
            {
                return Err(GraphError::InvalidRelation(
                    "memory relation shape or origin",
                ));
            }
        }
    }
    Ok(())
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct CommunityStore {
    owner: [u8; 16],
    identity: ContainerIdentity,
    current: Option<CommunitySnapshot>,
    partial_coverage: bool,
    history: Vec<CommunitySnapshot>,
    names: community_names::CommunityNames,
    derivations: BTreeMap<u64, CommunityDerivation>,
}
impl CommunityStore {
    pub fn open(container: &Container, graph: &GraphStore) -> Result<Self, GraphError> {
        graph.check_owner(container)?;
        let mut store = Self {
            owner: container.owner_id(),
            identity: container.identity(),
            current: None,
            partial_coverage: false,
            history: Vec::new(),
            names: community_names::CommunityNames::default(),
            derivations: BTreeMap::new(),
        };
        let mut frames = container.scan_matching_frames(community_replay_frame)?;
        while let Some(frame) = frames.next_frame()? {
            if let Some((owner, snapshot, coverage)) = decode_community(frame.payload)? {
                if owner != store.owner {
                    return Err(GraphError::WrongOwner);
                }
                store.validate(&snapshot, graph, coverage)?;
                let expected = store.current.as_ref().map_or(1, |s: &CommunitySnapshot| {
                    s.generation.checked_add(1).unwrap_or(0)
                });
                if snapshot.generation != expected || expected == 0 {
                    return Err(GraphError::CorruptRecord("Community generation sequence"));
                }
                if store
                    .current
                    .as_ref()
                    .is_some_and(|current| snapshot.graph_version < current.graph_version)
                {
                    return Err(GraphError::CorruptRecord(
                        "Community graph version regressed",
                    ));
                }
                if let CommunityCoverage::Retained(derivation) = coverage {
                    store.derivations.insert(snapshot.generation, derivation);
                }
                store.history.push(snapshot.clone());
                store.current = Some(snapshot);
                store.partial_coverage = matches!(coverage, CommunityCoverage::Partial);
            } else if let Some((owner, request, generation)) =
                community_names::decode(frame.payload)?
            {
                store.replay_rename(owner, request, generation)?;
            }
        }
        Ok(store)
    }
    pub fn current(&self) -> Option<&CommunitySnapshot> {
        self.current.as_ref()
    }
    /// Whether the current generation is stored as a subset of the Graph closure.
    pub fn has_partial_coverage(&self) -> bool {
        self.partial_coverage
    }
    pub fn retained_derivation(&self, generation: u64) -> Option<CommunityDerivation> {
        self.derivations.get(&generation).copied()
    }
    pub fn at_graph_version(&self, graph_version: u64) -> Option<&CommunitySnapshot> {
        self.history
            .iter()
            .rev()
            .find(|snapshot| snapshot.graph_version <= graph_version)
    }
    /// Return every accepted Community generation whose Graph authority is at
    /// or before the selected cut.
    pub fn history_at_graph_version(&self, graph_version: u64) -> Vec<CommunitySnapshot> {
        self.history
            .iter()
            .take_while(|snapshot| snapshot.graph_version <= graph_version)
            .cloned()
            .collect()
    }
    pub fn publish(
        &mut self,
        container: &mut Container,
        graph: &GraphStore,
        snapshot: CommunitySnapshot,
    ) -> Result<(), GraphError> {
        self.publish_snapshot(container, graph, snapshot, false)
    }
    fn publish_snapshot(
        &mut self,
        container: &mut Container,
        graph: &GraphStore,
        snapshot: CommunitySnapshot,
        partial: bool,
    ) -> Result<(), GraphError> {
        if container.owner_id() != self.owner || container.identity() != self.identity {
            return Err(GraphError::WrongOwner);
        };
        graph.check_owner(container)?;
        let expected = self
            .current
            .as_ref()
            .map_or(1, |s| s.generation.checked_add(1).unwrap_or(0));
        if snapshot.generation != expected || expected == 0 {
            return Err(GraphError::InvalidCommunity("generation is not next"));
        };
        if self
            .current
            .as_ref()
            .is_some_and(|current| snapshot.graph_version < current.graph_version)
        {
            return Err(GraphError::InvalidCommunity("graph version regressed"));
        }
        let coverage = if partial {
            CommunityCoverage::Partial
        } else {
            CommunityCoverage::Full
        };
        self.validate(&snapshot, graph, coverage)?;
        let mut bytes = encode_community(self.owner, &snapshot)?;
        if partial {
            bytes[..8].copy_from_slice(PARTIAL_COMMUNITY_MAGIC);
        }
        container.append(&bytes)?;
        container.sync()?;
        self.history.push(snapshot.clone());
        self.current = Some(snapshot);
        self.partial_coverage = partial;
        Ok(())
    }
    fn validate(
        &self,
        snapshot: &CommunitySnapshot,
        graph: &GraphStore,
        coverage: CommunityCoverage,
    ) -> Result<(), GraphError> {
        let closure = graph.active_memory_nodes_at(snapshot.graph_version)?;
        let mut seen = BTreeSet::new();
        let mut ids = BTreeSet::new();
        let mut previous = None;
        for community in &snapshot.communities {
            if community.members.is_empty() || !ids.insert(community.id) {
                return Err(GraphError::InvalidCommunity("empty or duplicate community"));
            };
            if previous.is_some_and(|id| id >= community.id) {
                return Err(GraphError::InvalidCommunity("community order"));
            }
            previous = Some(community.id);
            if community.members.windows(2).any(|w| w[0] >= w[1]) {
                return Err(GraphError::InvalidCommunity(
                    "members must be sorted and unique",
                ));
            };
            for id in &community.members {
                if !seen.insert(*id) {
                    return Err(GraphError::InvalidCommunity(
                        "memory appears in multiple communities",
                    ));
                }
            }
            if community.id != community_id(self.owner, &community.members) {
                return Err(GraphError::InvalidCommunity("community identity"));
            }
        }
        let valid = match coverage {
            CommunityCoverage::Full => seen == closure,
            CommunityCoverage::Partial => seen.is_subset(&closure),
            CommunityCoverage::Retained(_) => {
                // Retained partitions can include registered Memory nodes
                // without an active relation at the selected Graph cut.
                let historical: BTreeSet<_> = graph
                    .history()
                    .flat_map(|relation| [relation.source, relation.target])
                    .filter_map(|node| match node {
                        NodeRef::Memory(id) => Some(id),
                        NodeRef::Entity(_) => None,
                    })
                    .collect();
                if !closure.is_subset(&seen) || !seen.is_subset(&historical) {
                    return Err(GraphError::InvalidCommunity(
                        "retained snapshot memory closure",
                    ));
                }
                true
            }
        };
        if !valid {
            return Err(GraphError::InvalidCommunity(
                "snapshot does not cover active graph memory closure",
            ));
        }
        Ok(())
    }
}

pub fn community_id(owner: [u8; 16], members: &[[u8; 32]]) -> CommunityId {
    let mut hash = Sha256::new();
    hash.update(b"reliquary-community-v1\0");
    hash.update(owner);
    hash.update((members.len() as u64).to_le_bytes());
    for id in members {
        hash.update(id);
    }
    CommunityId(hash.finalize().into())
}

fn encode_graph(owner: [u8; 16], r: Relation) -> Vec<u8> {
    let mut o = GRAPH_MAGIC.to_vec();
    o.extend_from_slice(&owner);
    o.extend_from_slice(&r.graph_version.to_le_bytes());
    put_node(&mut o, r.source);
    put_node(&mut o, r.target);
    o.extend_from_slice(&kind_code(r.kind).to_le_bytes());
    o.push(u8::from(r.active));
    o.push(origin_code(r.origin));
    o
}
fn decode_graph(b: &[u8]) -> Result<Option<([u8; 16], Relation)>, GraphError> {
    if b.get(..8) != Some(GRAPH_MAGIC.as_slice()) {
        return Ok(None);
    };
    if b.len() != 8 + 16 + 8 + 66 + 4 {
        return Err(GraphError::CorruptRecord("graph event length"));
    };
    let mut p = 8;
    let owner = take::<16>(b, &mut p)?;
    let graph_version = u64::from_le_bytes(take::<8>(b, &mut p)?);
    let source = get_node(b, &mut p)?;
    let target = get_node(b, &mut p)?;
    let kind = decode_kind(u16::from_le_bytes(take::<2>(b, &mut p)?))?;
    let active = match take::<1>(b, &mut p)?[0] {
        0 => false,
        1 => true,
        _ => return Err(GraphError::CorruptRecord("active flag")),
    };
    let origin = decode_origin(take::<1>(b, &mut p)?[0])?;
    Ok(Some((
        owner,
        Relation {
            source,
            target,
            kind,
            active,
            origin,
            graph_version,
        },
    )))
}

/// Read a Graph relation from a physical frame for owner-prefix validation.
pub fn relation_in_frame(payload: &[u8]) -> Result<Option<Relation>, GraphError> {
    if let Some((_, effect)) = user_association_in_frame(payload)? {
        return Ok(Some(effect.relation()));
    }
    Ok(decode_graph(payload)?.map(|(_, relation)| relation))
}
fn encode_community(owner: [u8; 16], s: &CommunitySnapshot) -> Result<Vec<u8>, GraphError> {
    let mut o = COMMUNITY_MAGIC.to_vec();
    o.extend_from_slice(&owner);
    o.extend_from_slice(&s.generation.to_le_bytes());
    o.extend_from_slice(&s.graph_version.to_le_bytes());
    o.extend_from_slice(
        &u32::try_from(s.communities.len())
            .map_err(|_| GraphError::InvalidCommunity("too many communities"))?
            .to_le_bytes(),
    );
    for c in &s.communities {
        o.extend_from_slice(&c.id.0);
        o.extend_from_slice(
            &u32::try_from(c.members.len())
                .map_err(|_| GraphError::InvalidCommunity("too many members"))?
                .to_le_bytes(),
        );
        for id in &c.members {
            o.extend_from_slice(id)
        }
    }
    Ok(o)
}
#[derive(Clone, Copy)]
enum CommunityCoverage {
    Full,
    Partial,
    Retained(CommunityDerivation),
}

type DecodedCommunity = ([u8; 16], CommunitySnapshot, CommunityCoverage);

fn decode_community(b: &[u8]) -> Result<Option<DecodedCommunity>, GraphError> {
    let magic = match b.first_chunk::<8>() {
        Some(magic)
            if matches!(
                magic,
                COMMUNITY_MAGIC | PARTIAL_COMMUNITY_MAGIC | RETAINED_COMMUNITY_MAGIC
            ) =>
        {
            magic
        }
        _ => return Ok(None),
    };
    let mut p = 8;
    let owner = take::<16>(b, &mut p)?;
    let generation = u64::from_le_bytes(take::<8>(b, &mut p)?);
    let graph_version = u64::from_le_bytes(take::<8>(b, &mut p)?);
    let coverage = if magic == RETAINED_COMMUNITY_MAGIC {
        let value = CommunityDerivation {
            algorithm_version: u32::from_le_bytes(take::<4>(b, &mut p)?),
            seed: u64::from_le_bytes(take::<8>(b, &mut p)?),
            resolution_bits: u64::from_le_bytes(take::<8>(b, &mut p)?),
            quality_bits: u64::from_le_bytes(take::<8>(b, &mut p)?),
        };
        let resolution = f64::from_bits(value.resolution_bits);
        if !matches!(value.algorithm_version, 1 | 2)
            || !resolution.is_finite()
            || resolution <= 0.0
            || !f64::from_bits(value.quality_bits).is_finite()
        {
            return Err(GraphError::InvalidCommunity("retained derivation"));
        }
        CommunityCoverage::Retained(value)
    } else if magic == PARTIAL_COMMUNITY_MAGIC {
        CommunityCoverage::Partial
    } else {
        CommunityCoverage::Full
    };
    let count = u32::from_le_bytes(take::<4>(b, &mut p)?) as usize;
    if count > (b.len() - p) / 36 {
        return Err(GraphError::CorruptRecord("Community count"));
    }
    let mut communities = Vec::with_capacity(count);
    for _ in 0..count {
        let id = CommunityId(take::<32>(b, &mut p)?);
        let n = u32::from_le_bytes(take::<4>(b, &mut p)?) as usize;
        if n > (b.len() - p) / 32 {
            return Err(GraphError::CorruptRecord("Community member count"));
        }
        let mut members = Vec::with_capacity(n);
        for _ in 0..n {
            members.push(take::<32>(b, &mut p)?)
        }
        communities.push(Community { id, members })
    }
    if p != b.len() {
        return Err(GraphError::CorruptRecord("Community trailing bytes"));
    }
    Ok(Some((
        owner,
        CommunitySnapshot {
            generation,
            graph_version,
            communities,
        },
        coverage,
    )))
}

/// Read a Community's source Graph cut for physical-prefix validation.
pub fn community_graph_version_in_frame(payload: &[u8]) -> Result<Option<u64>, GraphError> {
    if let Some((_, snapshot, _)) = decode_community(payload)? {
        return Ok(Some(snapshot.graph_version));
    }
    Ok(
        community_names::decode(payload)?.and_then(|(_, request, generation)| {
            (generation != request.expected_generation).then_some(request.graph_version)
        }),
    )
}
fn put_node(o: &mut Vec<u8>, n: NodeRef) {
    match n {
        NodeRef::Memory(id) => {
            o.push(1);
            o.extend_from_slice(&id)
        }
        NodeRef::Entity(id) => {
            o.push(2);
            o.extend_from_slice(&id)
        }
    }
}
fn get_node(b: &[u8], p: &mut usize) -> Result<NodeRef, GraphError> {
    let kind = take::<1>(b, p)?[0];
    let id = take::<32>(b, p)?;
    match kind {
        1 => Ok(NodeRef::Memory(id)),
        2 => Ok(NodeRef::Entity(id)),
        _ => Err(GraphError::CorruptRecord("node kind")),
    }
}
fn kind_code(k: RelationKind) -> u16 {
    match k {
        RelationKind::Topical => 1,
        RelationKind::Factual => 2,
        RelationKind::Causal => 3,
        RelationKind::Recurrent => 4,
        RelationKind::References => 5,
        RelationKind::DuplicateOf => 6,
        RelationKind::Supersedes => 7,
        RelationKind::StructuralParent => 8,
        RelationKind::EntityAssociation => 100,
        RelationKind::PrincipalAssociation => 101,
    }
}
fn decode_kind(c: u16) -> Result<RelationKind, GraphError> {
    match c {
        1 => Ok(RelationKind::Topical),
        2 => Ok(RelationKind::Factual),
        3 => Ok(RelationKind::Causal),
        4 => Ok(RelationKind::Recurrent),
        5 => Ok(RelationKind::References),
        6 => Ok(RelationKind::DuplicateOf),
        7 => Ok(RelationKind::Supersedes),
        8 => Ok(RelationKind::StructuralParent),
        100 => Ok(RelationKind::EntityAssociation),
        101 => Ok(RelationKind::PrincipalAssociation),
        _ => Err(GraphError::CorruptRecord("relation kind")),
    }
}
fn origin_code(o: RelationOrigin) -> u8 {
    match o {
        RelationOrigin::Dream => 1,
        RelationOrigin::User => 2,
        RelationOrigin::Perception => 3,
    }
}
fn decode_origin(c: u8) -> Result<RelationOrigin, GraphError> {
    match c {
        1 => Ok(RelationOrigin::Dream),
        2 => Ok(RelationOrigin::User),
        3 => Ok(RelationOrigin::Perception),
        _ => Err(GraphError::CorruptRecord("relation origin")),
    }
}
fn take<const N: usize>(b: &[u8], p: &mut usize) -> Result<[u8; N], GraphError> {
    let end = p
        .checked_add(N)
        .ok_or(GraphError::CorruptRecord("length overflow"))?;
    let s = b
        .get(*p..end)
        .ok_or(GraphError::CorruptRecord("truncated record"))?;
    *p = end;
    Ok(s.try_into().unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;
    use reliquary_container::{ContainerIdentity, ReliquaryScope};
    use std::{
        fs,
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    };
    static NEXT: AtomicU64 = AtomicU64::new(1);
    struct Temp(PathBuf);
    impl Temp {
        fn new() -> Self {
            let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(".graph-test-tmp");
            fs::create_dir_all(&dir).unwrap();
            Self(dir.join(format!(
                "graph-{}-{}.rel",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            )))
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
            if let Some(p) = self.0.parent() {
                let _ = fs::remove_dir(p);
            }
        }
    }
    fn container(path: &PathBuf, owner: u8) -> Container {
        let mut id = [0; 16];
        id[0] = owner;
        Container::create(
            path,
            ContainerIdentity::reliquary(ReliquaryScope::Project),
            id,
        )
        .unwrap()
    }

    #[test]
    fn duplicate_history_matches_snapshot_across_edge_changes() {
        let path = Temp::new();
        let container = container(&path.0, 12);
        let [a, b, c, d] = [[1; 32], [2; 32], [3; 32], [4; 32]];
        let admission = GraphAdmission::for_changes(container.owner_id(), [a, b, c, d], []);
        let mut graph = GraphStore::open(&container, &admission).unwrap();
        for (version, source, target, kind, active) in [
            (1, a, b, RelationKind::DuplicateOf, true),
            (2, c, b, RelationKind::DuplicateOf, true),
            (2, c, d, RelationKind::Topical, true),
            (3, a, b, RelationKind::DuplicateOf, false),
            (4, b, a, RelationKind::DuplicateOf, true),
            (5, c, b, RelationKind::DuplicateOf, false),
        ] {
            graph
                .apply_relation(Relation {
                    source: NodeRef::Memory(source),
                    target: NodeRef::Memory(target),
                    kind,
                    active,
                    origin: RelationOrigin::Dream,
                    graph_version: version,
                })
                .unwrap();
        }
        let mut history = graph.duplicate_history();
        for version in [0, 1, 2, 2, 3, 4, 5, 1, 5] {
            let snapshot = graph.snapshot_at(version).unwrap();
            for seeds in [&[a][..], &[c, a], &[]] {
                let (reachable, edges) = snapshot.duplicate_context(seeds, 4).unwrap();
                assert_eq!(
                    history.context_at(version, seeds, 4).unwrap(),
                    (reachable.clone(), edges)
                );
                for recipient in [a, b, c, d] {
                    assert_eq!(
                        history
                            .covers_at(version, seeds.iter().copied(), [recipient])
                            .unwrap(),
                        reachable.contains(&recipient)
                    );
                }
            }
        }
        assert!(matches!(
            history.context_at(2, &[a], 2),
            Err(GraphError::InvalidClosure("duplicate component limit"))
        ));
        assert!(matches!(
            history.context_at(6, &[], 4),
            Err(GraphError::CorruptRecord("Graph snapshot ahead of owner"))
        ));
    }

    #[test]
    fn duplicate_history_checks_explicit_recipients_in_large_components() {
        let path = Temp::new();
        let container = container(&path.0, 12);
        let members: Vec<_> = (0..130).map(|byte| [byte; 32]).collect();
        let outside = [130; 32];
        let admission = GraphAdmission::for_changes(
            container.owner_id(),
            members.iter().copied().chain([outside]),
            [],
        );
        let mut graph = GraphStore::open(&container, &admission).unwrap();
        for (version, pair) in (1..).zip(members.windows(2)) {
            graph
                .apply_relation(Relation {
                    source: NodeRef::Memory(pair[0]),
                    target: NodeRef::Memory(pair[1]),
                    kind: RelationKind::DuplicateOf,
                    active: true,
                    origin: RelationOrigin::Dream,
                    graph_version: version,
                })
                .unwrap();
        }
        let first = members[0];
        let last = members[129];
        let mut history = graph.duplicate_history();
        assert!(matches!(
            history.context_at(129, &[first], 128),
            Err(GraphError::InvalidClosure("duplicate component limit"))
        ));
        assert!(history.covers_at(129, [first], [last]).unwrap());
        assert!(!history.covers_at(129, [first], [last, outside]).unwrap());
        assert!(!history.covers_at(128, [first], [last]).unwrap());
    }

    #[test]
    fn user_association_cannot_replace_dream_topical_edge() {
        let path = Temp::new();
        let mut container = container(&path.0, 10);
        let source = [1; 32];
        let target = [2; 32];
        let admission = GraphAdmission::for_changes(container.owner_id(), [source, target], []);
        let mut graph = GraphStore::open(&container, &admission).unwrap();
        graph
            .put(
                &mut container,
                &admission,
                &[RelationChange {
                    source: NodeRef::Memory(source),
                    target: NodeRef::Memory(target),
                    kind: RelationKind::Topical,
                    active: true,
                    origin: RelationOrigin::Dream,
                }],
            )
            .unwrap();
        let before = container.read_frames().unwrap().len();
        for active in [false, true] {
            let effect = UserAssociation {
                request_key: [3; 32],
                fingerprint: [4; 32],
                source: AssociationEndpoint {
                    id: source,
                    revision: 1,
                    body: [5; 32],
                },
                target: AssociationEndpoint {
                    id: target,
                    revision: 1,
                    body: [6; 32],
                },
                graph_version: 1,
                expected_edge_revision: Some(1),
                active,
            };
            assert!(matches!(
                graph.put_user_association(&mut container, &admission, effect),
                Err(GraphError::InvalidRelation(
                    "user association would replace a non-user edge"
                ))
            ));
        }
        assert_eq!(container.read_frames().unwrap().len(), before);
        let relation = graph
            .relation(
                NodeRef::Memory(source),
                NodeRef::Memory(target),
                RelationKind::Topical,
            )
            .unwrap();
        assert!(relation.active);
        assert_eq!(relation.origin, RelationOrigin::Dream);
    }

    #[test]
    fn bound_graph_batch_reopens_as_one_local_cut() {
        let path = Temp::new();
        let mut writer = container(&path.0, 31);
        let owner = writer.owner_id();
        let [a, b, c] = [[1; 32], [2; 32], [3; 32]];
        let admission = GraphAdmission::for_changes(owner, [a, b, c], []);
        let changes = [
            RelationChange {
                source: NodeRef::Memory(a),
                target: NodeRef::Memory(b),
                kind: RelationKind::Topical,
                active: true,
                origin: RelationOrigin::Dream,
            },
            RelationChange {
                source: NodeRef::Memory(c),
                target: NodeRef::Memory(b),
                kind: RelationKind::Causal,
                active: true,
                origin: RelationOrigin::User,
            },
        ];
        assert!(encode_clocked_graph_body(owner, 1, &[changes[0], changes[0]]).is_err());
        let body = encode_clocked_graph_body(owner, 1, &changes).unwrap();
        let version = writer.reserve_version(Some(-17)).unwrap();
        writer.reserve_version(None).unwrap();
        writer
            .append_bound_publication_envelope(version, &body)
            .unwrap();
        writer.sync().unwrap();
        drop(writer);

        let reader = Container::open_read_only(&path.0).unwrap();
        let frames = reader.read_frames().unwrap();
        let publication = clocked_graph_in_frame(&frames[2].payload).unwrap().unwrap();
        assert_eq!(publication.graph_version, 1);
        assert_eq!(publication.global_version, 1);
        assert!(publication.bound_reservation);
        assert_eq!(
            reader.transaction_time_ns(publication.global_version),
            Some(-17)
        );
        assert_eq!(reader.latest_version(), 2);
        assert_eq!(publication.relations.len(), 2);
        let graph = GraphStore::open(&reader, &admission).unwrap();
        assert!(graph.history_at(0).unwrap().is_empty());
        assert_eq!(graph.history_at(1).unwrap(), publication.relations);
        assert!(graph.history_at(2).is_err());
        assert!(
            GraphStore::open(&reader, &GraphAdmission::for_changes(owner, [a, b], [])).is_err()
        );
    }

    #[test]
    fn community_rejects_graph_from_another_owner_before_writing() {
        let first_path = Temp::new();
        let second_path = Temp::new();
        let mut first = container(&first_path.0, 10);
        let second = container(&second_path.0, 11);
        let first_admission = GraphAdmission::for_changes(first.owner_id(), [], []);
        let second_admission = GraphAdmission::for_changes(second.owner_id(), [], []);
        let first_graph = GraphStore::open(&first, &first_admission).unwrap();
        let second_graph = GraphStore::open(&second, &second_admission).unwrap();
        let mut communities = CommunityStore::open(&first, &first_graph).unwrap();
        let before = first.read_frames().unwrap().len();
        assert!(matches!(
            communities.publish(
                &mut first,
                &second_graph,
                CommunitySnapshot {
                    generation: 1,
                    graph_version: 0,
                    communities: vec![],
                }
            ),
            Err(GraphError::WrongOwner)
        ));
        assert_eq!(first.read_frames().unwrap().len(), before);
        assert!(
            CommunityStore::open(&first, &first_graph)
                .unwrap()
                .current()
                .is_none()
        );
        let phy_path = Temp::new();
        let phy = Container::create(
            &phy_path.0,
            ContainerIdentity::phylactery(),
            first.owner_id(),
        )
        .unwrap();
        assert!(matches!(
            CommunityStore::open(&phy, &first_graph),
            Err(GraphError::WrongOwner)
        ));
    }

    #[test]
    fn graph_replays_exact_typed_endpoints_and_rebuilds_indexes() {
        let path = Temp::new();
        let m1 = [1; 32];
        let m2 = [2; 32];
        let e = [1; 32];
        let mut c = container(&path.0, 1);
        let admission = GraphAdmission::for_changes(c.owner_id(), [m1, m2], [(e, false)]);
        {
            let mut g = GraphStore::open(&c, &admission).unwrap();
            g.put(
                &mut c,
                &admission,
                &[
                    RelationChange {
                        source: NodeRef::Memory(m1),
                        target: NodeRef::Memory(m2),
                        kind: RelationKind::Topical,
                        active: true,
                        origin: RelationOrigin::User,
                    },
                    RelationChange {
                        source: NodeRef::Memory(m1),
                        target: NodeRef::Entity(e),
                        kind: RelationKind::EntityAssociation,
                        active: true,
                        origin: RelationOrigin::Perception,
                    },
                ],
            )
            .unwrap();
            assert_eq!(g.outgoing(NodeRef::Memory(m1)).len(), 2);
        }
        drop(c);
        let c = Container::open_read_only(&path.0).unwrap();
        let g = GraphStore::open(
            &c,
            &GraphAdmission::for_replay(c.owner_id(), [m1, m2], [], [(e, false)], [], []),
        )
        .unwrap();
        assert_eq!(g.graph_version(), 2);
        assert_eq!(g.outgoing(NodeRef::Memory(m1)).len(), 2);
        assert!(g.outgoing(NodeRef::Entity(e)).is_empty());
    }

    #[test]
    fn graph_history_projects_active_state_at_each_version() {
        let path = Temp::new();
        let left = [0x21; 32];
        let right = [0x22; 32];
        let mut container = container(&path.0, 0x23);
        let admission = GraphAdmission::for_changes(container.owner_id(), [left, right], []);
        let mut graph = GraphStore::open(&container, &admission).unwrap();
        let change = |active| RelationChange {
            source: NodeRef::Memory(left),
            target: NodeRef::Memory(right),
            kind: RelationKind::Topical,
            active,
            origin: RelationOrigin::User,
        };
        graph
            .put(&mut container, &admission, &[change(true)])
            .unwrap();
        graph
            .put(&mut container, &admission, &[change(false)])
            .unwrap();

        assert!(graph.relations_at(0).unwrap().is_empty());
        assert_eq!(graph.relations_at(1).unwrap().len(), 1);
        assert!(graph.relations_at(2).unwrap().is_empty());
        assert!(graph.relations_at(3).is_err());
    }

    #[test]
    fn owner_and_endpoint_closure_are_enforced() {
        let path = Temp::new();
        let mut c = container(&path.0, 2);
        let good = GraphAdmission::for_changes(c.owner_id(), [[1; 32], [2; 32]], []);
        let mut g = GraphStore::open(&c, &good).unwrap();
        assert!(matches!(
            g.put(
                &mut c,
                &good,
                &[RelationChange {
                    source: NodeRef::Memory([1; 32]),
                    target: NodeRef::Memory([9; 32]),
                    kind: RelationKind::Topical,
                    active: true,
                    origin: RelationOrigin::User
                }]
            ),
            Err(GraphError::InvalidClosure(_))
        ));
        let other_path = Temp::new();
        let mut other = container(&other_path.0, 3);
        assert!(matches!(
            g.put(
                &mut other,
                &good,
                &[RelationChange {
                    source: NodeRef::Memory([1; 32]),
                    target: NodeRef::Memory([2; 32]),
                    kind: RelationKind::Topical,
                    active: true,
                    origin: RelationOrigin::User
                }]
            ),
            Err(GraphError::WrongOwner)
        ));
    }

    #[test]
    fn community_rename_replays_its_exact_request_and_keeps_the_membership() {
        let path = Temp::new();
        let members = [[1; 32], [2; 32]];
        let mut file = container(&path.0, 21);
        let owner = file.owner_id();
        let admission = GraphAdmission::for_changes(owner, members, []);
        let mut graph = GraphStore::open(&file, &admission).unwrap();
        graph
            .put(
                &mut file,
                &admission,
                &[RelationChange {
                    source: NodeRef::Memory(members[0]),
                    target: NodeRef::Memory(members[1]),
                    kind: RelationKind::References,
                    active: true,
                    origin: RelationOrigin::User,
                }],
            )
            .unwrap();
        let id = community_id(owner, &members);
        let mut store = CommunityStore::open(&file, &graph).unwrap();
        store
            .publish(
                &mut file,
                &graph,
                CommunitySnapshot {
                    generation: 1,
                    graph_version: 1,
                    communities: vec![Community {
                        id,
                        members: members.to_vec(),
                    }],
                },
            )
            .unwrap();
        let request = CommunityRename {
            request_key: [7; 32],
            cut_digest: [8; 32],
            id,
            expected_generation: 1,
            graph_version: 1,
            name: "Verified name".into(),
        };
        let renamed = store.rename(&mut file, &graph, request.clone()).unwrap();
        assert!(renamed.changed());
        assert_eq!(renamed.generation, 2);
        assert_eq!(store.current().unwrap().communities[0].members, members);
        drop(file);
        let mut file =
            Container::open_writer_as(&path.0, reliquary_container::FileKind::Reliquary).unwrap();
        let mut reopened = CommunityStore::open(&file, &graph).unwrap();
        assert_eq!(reopened.user_name(id), Some("Verified name"));
        let count = file.read_frames().unwrap().len();
        assert_eq!(
            reopened.rename(&mut file, &graph, request.clone()).unwrap(),
            renamed
        );
        assert_eq!(file.read_frames().unwrap().len(), count);
        let mut changed_cut = request;
        changed_cut.cut_digest = [9; 32];
        assert!(matches!(
            reopened.rename(&mut file, &graph, changed_cut),
            Err(GraphError::CommunityRequestConflict)
        ));
        let replacement = CommunitySnapshot {
            generation: 3,
            ..reopened.current().unwrap().clone()
        };
        reopened.publish(&mut file, &graph, replacement).unwrap();
        assert_eq!(reopened.user_name(id), Some("Verified name"));
    }

    #[test]
    fn retained_community_derivation_reopens_without_changing_native_generation() {
        let path = Temp::new();
        let mut c = container(&path.0, 4);
        let owner = c.owner_id();
        let admission = GraphAdmission::for_changes(owner, [], []);
        let mut retained = RETAINED_COMMUNITY_MAGIC.to_vec();
        retained.extend_from_slice(&owner);
        retained.extend_from_slice(&1u64.to_le_bytes());
        retained.extend_from_slice(&0u64.to_le_bytes());
        retained.extend_from_slice(&2u32.to_le_bytes());
        retained.extend_from_slice(&37u64.to_le_bytes());
        retained.extend_from_slice(&1.25f64.to_bits().to_le_bytes());
        retained.extend_from_slice(&(-0.0f64).to_bits().to_le_bytes());
        retained.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(
            community_graph_version_in_frame(&retained).unwrap(),
            Some(0)
        );
        let mut invalid = retained.clone();
        invalid[52..60].copy_from_slice(&f64::NAN.to_bits().to_le_bytes());
        assert!(matches!(
            decode_community(&invalid),
            Err(GraphError::InvalidCommunity(_))
        ));

        c.append(&retained).unwrap();
        drop(c);
        let c = Container::open_read_only(&path.0).unwrap();
        let graph = GraphStore::open(&c, &admission).unwrap();
        let communities = CommunityStore::open(&c, &graph).unwrap();
        assert_eq!(communities.current().unwrap().generation, 1);
        assert_eq!(
            communities.retained_derivation(1),
            Some(CommunityDerivation {
                algorithm_version: 2,
                seed: 37,
                resolution_bits: 1.25f64.to_bits(),
                quality_bits: (-0.0f64).to_bits(),
            })
        );
        assert_eq!(communities.retained_derivation(2), None);
    }

    #[test]
    fn retained_community_can_include_historical_inactive_memory_members() {
        let path = Temp::new();
        let mut c = container(&path.0, 4);
        let owner = c.owner_id();
        let members = [[1; 32], [2; 32]];
        let admission = GraphAdmission::for_changes(owner, members, []);
        let mut graph = GraphStore::open(&c, &admission).unwrap();
        let active = RelationChange {
            source: NodeRef::Memory(members[0]),
            target: NodeRef::Memory(members[1]),
            kind: RelationKind::References,
            active: true,
            origin: RelationOrigin::User,
        };
        graph.put(&mut c, &admission, &[active]).unwrap();
        graph
            .put(
                &mut c,
                &admission,
                &[RelationChange {
                    active: false,
                    ..active
                }],
            )
            .unwrap();
        let mut communities = CommunityStore::open(&c, &graph).unwrap();
        let snapshot = CommunitySnapshot {
            generation: 1,
            graph_version: 2,
            communities: vec![Community {
                id: community_id(owner, &members),
                members: members.to_vec(),
            }],
        };
        assert!(
            communities
                .publish(&mut c, &graph, snapshot.clone())
                .is_err()
        );
        let mut raw = encode_community(owner, &snapshot).unwrap();
        raw[..8].copy_from_slice(RETAINED_COMMUNITY_MAGIC);
        let evidence = [
            1u32.to_le_bytes().as_slice(),
            &1u64.to_le_bytes(),
            &1.0f64.to_bits().to_le_bytes(),
            &0.0f64.to_bits().to_le_bytes(),
        ]
        .concat();
        raw.splice(40..40, evidence);
        c.append(&raw).unwrap();
        drop(c);
        let c = Container::open_read_only(&path.0).unwrap();
        let graph = GraphStore::open(&c, &admission).unwrap();
        let communities = CommunityStore::open(&c, &graph).unwrap();
        assert_eq!(communities.current(), Some(&snapshot));
    }

    #[test]
    fn community_snapshot_must_exactly_cover_active_memory_closure() {
        let path = Temp::new();
        let m1 = [1; 32];
        let m2 = [2; 32];
        let mut c = container(&path.0, 4);
        let owner = c.owner_id();
        let admission = GraphAdmission::for_changes(owner, [m1, m2], []);
        let mut graph = GraphStore::open(&c, &admission).unwrap();
        graph
            .put(
                &mut c,
                &admission,
                &[RelationChange {
                    source: NodeRef::Memory(m1),
                    target: NodeRef::Memory(m2),
                    kind: RelationKind::References,
                    active: true,
                    origin: RelationOrigin::User,
                }],
            )
            .unwrap();
        let mut communities = CommunityStore::open(&c, &graph).unwrap();
        let incomplete = CommunitySnapshot {
            generation: 1,
            graph_version: 1,
            communities: vec![Community {
                id: community_id(owner, &[m1]),
                members: vec![m1],
            }],
        };
        assert!(matches!(
            communities.publish(&mut c, &graph, incomplete),
            Err(GraphError::InvalidCommunity(_))
        ));
        let complete = CommunitySnapshot {
            generation: 1,
            graph_version: 1,
            communities: vec![Community {
                id: community_id(owner, &[m1, m2]),
                members: vec![m1, m2],
            }],
        };
        communities.publish(&mut c, &graph, complete).unwrap();
        drop(c);
        let c = Container::open_read_only(&path.0).unwrap();
        let graph = GraphStore::open(&c, &admission).unwrap();
        let communities = CommunityStore::open(&c, &graph).unwrap();
        assert_eq!(
            communities.current().unwrap().communities[0].members,
            vec![m1, m2]
        );
    }

    #[test]
    fn historical_community_snapshot_must_cover_its_graph_version_closure() {
        let path = Temp::new();
        let m1 = [1; 32];
        let m2 = [2; 32];
        let m3 = [3; 32];
        let mut c = container(&path.0, 5);
        let owner = c.owner_id();
        let admission = GraphAdmission::for_changes(owner, [m1, m2, m3], []);
        let mut graph = GraphStore::open(&c, &admission).unwrap();
        graph
            .put(
                &mut c,
                &admission,
                &[RelationChange {
                    source: NodeRef::Memory(m1),
                    target: NodeRef::Memory(m2),
                    kind: RelationKind::References,
                    active: true,
                    origin: RelationOrigin::User,
                }],
            )
            .unwrap();
        let mut communities = CommunityStore::open(&c, &graph).unwrap();
        graph
            .put(
                &mut c,
                &admission,
                &[RelationChange {
                    source: NodeRef::Memory(m2),
                    target: NodeRef::Memory(m3),
                    kind: RelationKind::References,
                    active: true,
                    origin: RelationOrigin::User,
                }],
            )
            .unwrap();

        let before = c.read_frames().unwrap().len();
        let incomplete = CommunitySnapshot {
            generation: 1,
            graph_version: 1,
            communities: vec![Community {
                id: community_id(owner, &[m1]),
                members: vec![m1],
            }],
        };
        assert!(matches!(
            communities.publish(&mut c, &graph, incomplete),
            Err(GraphError::InvalidCommunity(_))
        ));
        assert_eq!(c.read_frames().unwrap().len(), before);
    }

    #[test]
    fn community_graph_version_cannot_regress_in_generation_history() {
        let path = Temp::new();
        let m1 = [1; 32];
        let m2 = [2; 32];
        let m3 = [3; 32];
        let mut c = container(&path.0, 6);
        let owner = c.owner_id();
        let admission = GraphAdmission::for_changes(owner, [m1, m2, m3], []);
        let mut graph = GraphStore::open(&c, &admission).unwrap();
        graph
            .put(
                &mut c,
                &admission,
                &[RelationChange {
                    source: NodeRef::Memory(m1),
                    target: NodeRef::Memory(m2),
                    kind: RelationKind::References,
                    active: true,
                    origin: RelationOrigin::User,
                }],
            )
            .unwrap();
        graph
            .put(
                &mut c,
                &admission,
                &[RelationChange {
                    source: NodeRef::Memory(m2),
                    target: NodeRef::Memory(m3),
                    kind: RelationKind::References,
                    active: true,
                    origin: RelationOrigin::User,
                }],
            )
            .unwrap();
        let mut communities = CommunityStore::open(&c, &graph).unwrap();
        let current = CommunitySnapshot {
            generation: 1,
            graph_version: 2,
            communities: vec![Community {
                id: community_id(owner, &[m1, m2, m3]),
                members: vec![m1, m2, m3],
            }],
        };
        communities.publish(&mut c, &graph, current).unwrap();
        let stale = CommunitySnapshot {
            generation: 2,
            graph_version: 1,
            communities: vec![Community {
                id: community_id(owner, &[m1, m2]),
                members: vec![m1, m2],
            }],
        };
        let before = c.read_frames().unwrap().len();
        assert!(matches!(
            communities.publish(&mut c, &graph, stale.clone()),
            Err(GraphError::InvalidCommunity("graph version regressed"))
        ));
        assert_eq!(c.read_frames().unwrap().len(), before);

        c.append(&encode_community(owner, &stale).unwrap()).unwrap();
        c.sync().unwrap();
        drop(communities);
        drop(c);
        let c = Container::open_read_only(&path.0).unwrap();
        assert!(matches!(
            CommunityStore::open(&c, &graph),
            Err(GraphError::CorruptRecord(
                "Community graph version regressed"
            ))
        ));
    }
}

#[path = "dream_batch.rs"]
mod dream_batch;

pub use dream_batch::dream_relation_in_frame;

#[path = "duplicate_context.rs"]
mod duplicate_context;
mod duplicate_membership;
pub use duplicate_context::DuplicateHistory;
mod checkpoint;
