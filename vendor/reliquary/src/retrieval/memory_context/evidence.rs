use super::{
    ContextAnswer, ContextEvidenceKind, MemoryContextClock, MemoryContextFollowUp, locked,
    new_reference, stale, validate_dependencies,
};
use crate::retrieval::{ChatRetrieval, RetrievalSession, retrieval_error};
use crate::{
    ArchiveSearchOptions, ChatMemoryResult, ConfiguredRuntime, GraphNode, InspectionItem,
    InspectionQuery, Instance, MemoryId, ObservationCitation, OwnerId, OwnerKind, ProductError,
    RelDependencyScope, RetrievalMemoryReference, RetrievalPreview, RetrievalRankedHit,
    TemporalBasis,
};
use reliquary_application::memory_context::{ContextEvidence, ContextLookup, ContextLookupResult};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

const LOOKUP_LIMIT: usize = 10;

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum Binding {
    Memory {
        exact: RetrievalMemoryReference,
        generation: [u8; 32],
    },
    Observation {
        citation: ObservationCitation,
    },
    Archive {
        owner: OwnerId,
        generation: [u8; 32],
        archive_version: u64,
        conversation: String,
        start: String,
        end: String,
    },
}

impl Binding {
    fn owner(&self) -> Result<OwnerId, ProductError> {
        match self {
            Self::Memory { exact, .. } => exact.owner_id.parse(),
            Self::Observation { citation } => Ok(OwnerId::from_bytes(citation.owner_id)),
            Self::Archive { owner, .. } => Ok(*owner),
        }
    }

    fn kind(&self) -> ContextEvidenceKind {
        match self {
            Self::Memory { .. } => ContextEvidenceKind::Memory,
            Self::Observation { .. } => ContextEvidenceKind::Observation,
            Self::Archive { .. } => ContextEvidenceKind::Archive,
        }
    }

    pub(super) fn descriptor(&self, reference: &str) -> Value {
        match self {
            Self::Memory { exact, .. } => {
                json!({"reference": reference, "kind": self.kind(), "memory": exact})
            }
            Self::Observation { citation } => {
                json!({"reference": reference, "kind": self.kind(), "citation": citation})
            }
            Self::Archive {
                owner,
                conversation,
                start,
                end,
                ..
            } => json!({
                "reference": reference, "kind": self.kind(), "owner_id": owner,
                "conversation": conversation, "start_node": start, "end_node": end,
            }),
        }
    }
}

pub(super) struct ExactEvidence<'a> {
    instance: &'a Instance,
    session: &'a RetrievalSession,
    knowledge: &'a BTreeMap<OwnerId, ChatRetrieval>,
}

impl<'a> ExactEvidence<'a> {
    pub(super) fn new(
        instance: &'a Instance,
        session: &'a RetrievalSession,
        knowledge: &'a BTreeMap<OwnerId, ChatRetrieval>,
    ) -> Self {
        Self {
            instance,
            session,
            knowledge,
        }
    }

    pub(super) fn session_for(
        &self,
        owner: OwnerId,
    ) -> Result<(&RetrievalSession, OwnerKind), ProductError> {
        if self.session.phy_owner() == Some(owner) {
            Ok((self.session, OwnerKind::Phylactery))
        } else if self.session.rel_owner() == Some(owner) {
            Ok((self.session, OwnerKind::Rel))
        } else {
            self.knowledge
                .get(&owner)
                .map(|chat| (chat.session(), OwnerKind::Rel))
                .ok_or_else(locked)
        }
    }

    pub(super) fn allows(&self, binding: &Binding) -> bool {
        binding
            .owner()
            .and_then(|owner| self.session_for(owner))
            .is_ok()
    }

    pub(super) fn memory(
        &self,
        owner: OwnerId,
        id: MemoryId,
    ) -> Result<(Binding, Value), ProductError> {
        let (session, kind) = self.session_for(owner)?;
        let page = self.instance.inspect_owner(
            owner,
            kind,
            &InspectionQuery::Memory { id, revision: None },
            None,
            1,
        )?;
        let [InspectionItem::Memory(memory)] = page.items.as_slice() else {
            return Err(stale());
        };
        if memory.archived || !memory.payload_available {
            return Err(stale());
        }
        let reference = RetrievalMemoryReference {
            owner_id: owner.to_string(),
            memory_id: memory.id.clone(),
            revision: memory.revision,
            body_id: memory.body_id.clone(),
        };
        self.instance
            .inner
            .validate_context_memory(&session.inner, page.cut.generation, &reference)
            .map_err(retrieval_error)?;
        let binding = Binding::Memory {
            exact: reference,
            generation: page.cut.generation,
        };
        Ok((
            binding,
            json!({"title": memory.title, "content": memory.content}),
        ))
    }

    pub(super) fn read(&self, binding: &Binding, echo: bool) -> Result<Value, ProductError> {
        let (session, kind) = self.session_for(binding.owner()?)?;
        self.instance.validate_retrieval(session)?;
        let value = match binding {
            Binding::Memory { exact, .. } if !echo => {
                let (current, body) =
                    self.memory(exact.owner_id.parse()?, memory_id(&exact.memory_id)?)?;
                if &current != binding {
                    return Err(stale());
                }
                body
            }
            Binding::Observation { citation } if !echo => {
                let claim = self
                    .instance
                    .inner
                    .read_context_observation(&session.inner, citation)
                    .map_err(retrieval_error)?;
                json!(claim)
            }
            Binding::Archive {
                generation,
                archive_version,
                conversation,
                start,
                end,
                ..
            } if kind == OwnerKind::Rel => self
                .instance
                .inner
                .read_context_archive(
                    &session.inner,
                    *generation,
                    *archive_version,
                    conversation,
                    start,
                    end,
                    echo,
                )
                .map_err(retrieval_error)?,
            _ => return Err(locked()),
        };
        self.instance.validate_retrieval(session)?;
        Ok(value)
    }

    fn neighbors(&self, seed: &Binding, inspect: bool) -> Result<Neighbors, ProductError> {
        let Binding::Memory { exact, generation } = seed else {
            return Err(ProductError::invalid(
                "traversal requires an exact Memory reference",
            ));
        };
        self.read(seed, false)?;
        let owner: OwnerId = exact.owner_id.parse()?;
        let id = memory_id(&exact.memory_id)?;
        let anchor = GraphNode::Memory(id.0);
        let (session, kind) = self.session_for(owner)?;
        let query = if inspect {
            InspectionQuery::GraphNeighbors { anchor }
        } else {
            InspectionQuery::Neighbors { anchor }
        };
        let graph = self
            .instance
            .inspect_owner(owner, kind, &query, None, LOOKUP_LIMIT)?;
        if &graph.cut.generation != generation {
            return Err(stale());
        }
        let mut neighbors = BTreeMap::new();
        let mut edges = Vec::new();
        let mut historical = Vec::new();
        for item in graph.items {
            let InspectionItem::Edge(edge) = item else {
                continue;
            };
            if !edge.active {
                continue;
            }
            let peer = if edge.source == anchor {
                edge.target
            } else {
                edge.source
            };
            if let GraphNode::Memory(id) = peer {
                match self.memory(owner, MemoryId(id)) {
                    Ok((binding, mut body)) => {
                        if inspect && let Binding::Memory { exact, .. } = &binding {
                            body["memory_id"] = json!(exact.memory_id);
                        }
                        neighbors.insert(binding, body);
                    }
                    Err(_) if inspect => {
                        let page = self.instance.inspect_owner(
                            owner,
                            kind,
                            &InspectionQuery::Memory {
                                id: MemoryId(id),
                                revision: None,
                            },
                            None,
                            1,
                        )?;
                        if page.cut != graph.cut {
                            return Err(stale());
                        }
                        let [InspectionItem::Memory(memory)] = page.items.as_slice() else {
                            continue;
                        };
                        if !memory.archived || !memory.payload_available {
                            continue;
                        }
                        historical.push(json!({
                            "memory_id": memory.id, "revision": memory.revision,
                            "title": memory.title, "content": memory.content, "archived": true,
                        }));
                    }
                    Err(_) => continue,
                }
            }
            edges.push(edge);
        }
        if self.instance.semantic_graph_inspection_cut(owner, kind)? != graph.cut {
            return Err(stale());
        }
        self.instance.validate_retrieval(session)?;
        let mut details =
            json!({"edges": edges, "has_more": graph.next.is_some() || graph.truncated});
        if inspect {
            details["historical_memories"] = json!(historical);
        }
        Ok(Neighbors {
            edges: details,
            memories: neighbors,
        })
    }

    pub(super) fn follow_up(
        &self,
        follow_up: MemoryContextFollowUp,
        reference: &str,
        binding: Binding,
    ) -> Result<(Value, BTreeMap<String, Binding>, BTreeSet<String>), ProductError> {
        let mut bindings = BTreeMap::new();
        let mut used_memories = BTreeSet::new();
        let result = match follow_up {
            MemoryContextFollowUp::Memory if binding.kind() != ContextEvidenceKind::Archive => {
                if binding.kind() == ContextEvidenceKind::Memory {
                    used_memories.insert(reference.to_owned());
                }
                json!({"evidence": binding.descriptor(reference), "data": self.read(&binding, false)?})
            }
            MemoryContextFollowUp::Archive | MemoryContextFollowUp::Echo
                if binding.kind() == ContextEvidenceKind::Archive =>
            {
                json!({
                    "evidence": binding.descriptor(reference),
                    "data": self.read(&binding, matches!(follow_up, MemoryContextFollowUp::Echo))?,
                })
            }
            MemoryContextFollowUp::Traverse => {
                let neighbors = self.neighbors(&binding, false)?;
                let mut rows = Vec::new();
                for (binding, data) in neighbors.memories {
                    let key = new_reference();
                    rows.push(json!({"evidence": binding.descriptor(&key), "data": data}));
                    used_memories.insert(key.clone());
                    bindings.insert(key, binding);
                }
                json!({"body": neighbors.edges, "seed": binding.descriptor(reference), "memories": rows})
            }
            _ => {
                return Err(ProductError::invalid(
                    "exact reference has the wrong evidence type",
                ));
            }
        };
        Ok((result, bindings, used_memories))
    }
}

struct Neighbors {
    edges: Value,
    memories: BTreeMap<Binding, Value>,
}

pub(super) struct ContextInvestigation<'a> {
    instance: &'a Instance,
    chat: &'a mut ChatRetrieval,
    knowledge: &'a mut BTreeMap<OwnerId, ChatRetrieval>,
    scope: Option<(OwnerId, RelDependencyScope)>,
    runtime: &'a ConfiguredRuntime,
    clock: MemoryContextClock<'a>,
    bindings: BTreeMap<String, Binding>,
    reverse: BTreeMap<Binding, String>,
    last_search: BTreeMap<Option<OwnerId>, String>,
}

impl<'a> ContextInvestigation<'a> {
    pub(super) fn new(
        instance: &'a Instance,
        chat: &'a mut ChatRetrieval,
        knowledge: &'a mut BTreeMap<OwnerId, ChatRetrieval>,
        scope: Option<(OwnerId, RelDependencyScope)>,
        runtime: &'a ConfiguredRuntime,
        clock: MemoryContextClock<'a>,
    ) -> Self {
        Self {
            instance,
            chat,
            knowledge,
            scope,
            runtime,
            clock,
            bindings: BTreeMap::new(),
            reverse: BTreeMap::new(),
            last_search: BTreeMap::new(),
        }
    }

    fn exact(&self) -> ExactEvidence<'_> {
        ExactEvidence::new(self.instance, self.chat.session(), self.knowledge)
    }

    pub(super) fn reopen(
        &mut self,
        reference: String,
        binding: Binding,
    ) -> Result<ContextEvidence, ProductError> {
        validate_dependencies(self.instance, self.scope, self.knowledge)?;
        let data = self.exact().read(&binding, false)?;
        Ok(self.offer(binding, data, Some(reference)))
    }

    pub(super) fn lookup(
        &mut self,
        lookup: ContextLookup,
    ) -> Result<ContextLookupResult, ProductError> {
        validate_dependencies(self.instance, self.scope, self.knowledge)?;
        let result = match lookup {
            ContextLookup::SearchMemories { query } => self.search_memories(&query, false),
            ContextLookup::RefineMemories { query } => self.search_memories(&query, true),
            ContextLookup::SearchArchive { query, time_basis } => self.archive(&query, time_basis),
            ContextLookup::Read { reference } => self.read(&reference, false),
            ContextLookup::ReadEcho { reference } => self.read(&reference, true),
            ContextLookup::Traverse { reference } => self.traverse(&reference),
            ContextLookup::GraphNeighbors { reference } => {
                let binding = self.bindings.get(&reference).ok_or_else(locked)?;
                let start = self.exact().neighbors(binding, true)?;
                let evidence = start
                    .memories
                    .into_iter()
                    .map(|(binding, data)| self.offer(binding, data, None))
                    .collect();
                Ok(ContextLookupResult {
                    evidence,
                    details: Some(start.edges),
                })
            }
        }?;
        validate_dependencies(self.instance, self.scope, self.knowledge)?;
        Ok(result)
    }

    fn traverse(&mut self, reference: &str) -> Result<ContextLookupResult, ProductError> {
        let binding = self.bindings.get(reference).ok_or_else(locked)?;
        let Binding::Memory { exact, .. } = binding else {
            return Err(ProductError::invalid(
                "traversal requires an exact Memory reference",
            ));
        };
        self.exact().read(binding, false)?;
        let owner = exact.owner_id.parse()?;
        let chat = if self.chat.session().rel_owner() == Some(owner)
            || self.chat.session().phy_owner() == Some(owner)
        {
            &mut *self.chat
        } else {
            self.knowledge.get_mut(&owner).ok_or_else(locked)?
        };
        let result = chat.traverse_disclosed_memory(exact, self.runtime)?;
        let rel = chat.session().rel_owner();
        let Some(preview) = Self::accept_preview(chat, result)? else {
            return Ok(ContextLookupResult::default());
        };
        self.exact().read(binding, false)?;
        let evidence = self.memory_evidence(rel, preview)?;
        Ok(self.combine(vec![evidence]))
    }

    fn read(&self, reference: &str, echo: bool) -> Result<ContextLookupResult, ProductError> {
        let binding = self.bindings.get(reference).ok_or_else(locked)?;
        let data = self.exact().read(binding, echo)?;
        Ok(ContextLookupResult {
            evidence: vec![ContextEvidence {
                reference: reference.to_owned(),
                kind: binding.kind(),
                data,
            }],
            details: Some(if echo {
                json!({"read": "echo"})
            } else {
                json!({"read": "exact"})
            }),
        })
    }

    fn search_memories(
        &mut self,
        query: &str,
        refine: bool,
    ) -> Result<ContextLookupResult, ProductError> {
        if refine && self.last_search.is_empty() {
            return Err(ProductError::invalid("run a Memory search first"));
        }
        let mut previews = Vec::new();
        for chat in std::iter::once(&mut *self.chat).chain(self.knowledge.values_mut()) {
            let owner = chat.session().rel_owner();
            let result = if refine {
                let Some(search) = self.last_search.get(&owner) else {
                    continue;
                };
                chat.refine_memory(search, &[], query, self.runtime)?
            } else {
                chat.query_memory(query, self.runtime)?
            };
            let search_id = result.search_id.clone();
            if let Some(preview) = Self::accept_preview(chat, result)? {
                self.last_search.insert(owner, search_id);
                previews.push((owner, preview));
            }
        }
        let mut evidence = Vec::new();
        for (owner, preview) in previews {
            evidence.push(self.memory_evidence(owner, preview)?);
        }
        Ok(self.combine(evidence))
    }

    fn accept_preview(
        chat: &mut ChatRetrieval,
        result: ChatMemoryResult,
    ) -> Result<Option<RetrievalPreview>, ProductError> {
        let Some(preview) = result.preview else {
            return Ok(None);
        };
        let memories: Vec<_> = preview
            .memories
            .iter()
            .map(|memory| memory.reference())
            .collect();
        let citations: Vec<_> = preview
            .observations
            .iter()
            .map(|row| row.claim.citation)
            .collect();
        if chat.session().phy_owner().is_some() {
            chat.accept_scoped_memory_result(&result.result_id, &memories, &citations)?;
        } else {
            let ids: Vec<_> = memories
                .iter()
                .map(|memory| memory.memory_id.clone())
                .collect();
            chat.accept_typed_memory_result(&result.result_id, &ids, &citations)?;
        }
        Ok(Some(preview))
    }

    fn memory_evidence(
        &mut self,
        rel: Option<OwnerId>,
        preview: RetrievalPreview,
    ) -> Result<Vec<ContextEvidence>, ProductError> {
        let mut rows = Vec::new();
        let mut ranked = preview.ranked;
        if ranked.is_empty() {
            ranked.extend(
                preview
                    .memories
                    .iter()
                    .map(|memory| RetrievalRankedHit::Memory {
                        reference: memory.reference(),
                    }),
            );
            ranked.extend(
                preview
                    .observations
                    .iter()
                    .map(|row| RetrievalRankedHit::Observation {
                        citation: row.claim.citation,
                    }),
            );
        }
        for ranked_hit in ranked {
            match ranked_hit {
                RetrievalRankedHit::Memory { reference } => {
                    let owner: OwnerId = reference.owner_id.parse()?;
                    let kind = self.exact().session_for(owner)?.1;
                    let cut = self.instance.semantic_graph_inspection_cut(owner, kind)?;
                    let Some(row) = preview
                        .memories
                        .iter()
                        .find(|row| row.reference() == reference)
                    else {
                        continue;
                    };
                    let binding = Binding::Memory {
                        exact: reference.clone(),
                        generation: cut.generation,
                    };
                    rows.push(self.offer(binding, json!({
                        "memory": reference, "title": row.title, "content": row.content, "source": row.source, "truncated": row.truncated,
                    }), None));
                    let source_rel = if self.scope.is_none() {
                        rel
                    } else {
                        row.source
                            .owner_id
                            .as_deref()
                            .and_then(|id| id.parse().ok())
                            .or(rel.filter(|&rel| rel == owner))
                            .filter(|&source| {
                                self.exact()
                                    .session_for(source)
                                    .is_ok_and(|(_, kind)| kind == OwnerKind::Rel)
                            })
                    };
                    if let Some(rel) = source_rel {
                        let version = self
                            .instance
                            .semantic_graph_inspection_cut(rel, OwnerKind::Rel)?;
                        for (conversation, node) in [
                            (
                                &row.source.content_conversation_id,
                                &row.source.content_node_id,
                            ),
                            (
                                &row.source.grounding_conversation_id,
                                &row.source.grounding_node_id,
                            ),
                        ] {
                            if let (Some(conversation), Some(node), Some(archive_version)) =
                                (conversation, node, version.archive)
                            {
                                let binding = Binding::Archive {
                                    owner: rel,
                                    generation: version.generation,
                                    archive_version,
                                    conversation: conversation.clone(),
                                    start: node.clone(),
                                    end: node.clone(),
                                };
                                if !self.reverse.contains_key(&binding)
                                    && self.exact().read(&binding, false).is_ok()
                                {
                                    rows.push(ContextEvidence {
                                        kind: ContextEvidenceKind::ArchiveReference,
                                        ..self.offer(
                                            binding,
                                            json!({"source_for_memory": row.memory_id}),
                                            None,
                                        )
                                    });
                                }
                            }
                        }
                    }
                }
                RetrievalRankedHit::Observation { citation } => {
                    if let Some(row) = preview
                        .observations
                        .iter()
                        .find(|row| row.claim.citation == citation)
                    {
                        rows.push(self.offer(
                            Binding::Observation { citation },
                            json!(row.claim),
                            None,
                        ));
                    }
                }
            }
        }
        Ok(rows)
    }

    fn archive(
        &mut self,
        query: &str,
        basis: Option<TemporalBasis>,
    ) -> Result<ContextLookupResult, ProductError> {
        let owner = self
            .chat
            .session()
            .rel_owner()
            .ok_or_else(|| super::unavailable("Archive requires an active REL"))?;
        let owners = std::iter::once(owner)
            .chain(self.knowledge.keys().copied())
            .collect::<Vec<_>>();
        let mut evidence = Vec::new();
        for owner in owners {
            if self.scope.is_some()
                && self
                    .instance
                    .inner
                    .archive_embedding_profiles(owner.into())
                    .map_err(retrieval_error)?
                    .is_empty()
            {
                continue;
            }
            evidence.push(self.archive_at(owner, query, basis)?);
        }
        Ok(self.combine(evidence))
    }

    fn archive_at(
        &mut self,
        owner: OwnerId,
        query: &str,
        basis: Option<TemporalBasis>,
    ) -> Result<Vec<ContextEvidence>, ProductError> {
        let before = self
            .instance
            .semantic_graph_inspection_cut(owner, OwnerKind::Rel)?;
        let options = ArchiveSearchOptions {
            limit: Some(LOOKUP_LIMIT),
            embedding_route: None,
        };
        let temporal = basis
            .map(|basis| {
                self.instance.search_archive_for_query(
                    owner,
                    query,
                    basis,
                    options.clone(),
                    self.runtime,
                    self.clock.request_time_ns,
                    self.clock.calendar_zone,
                )
            })
            .transpose()?;
        let ordinary;
        let (search, temporal_evidence) = if let Some(temporal) = &temporal {
            (&temporal.search, Some(&temporal.temporal_evidence))
        } else {
            ordinary = self
                .instance
                .search_archive(owner, query, options, self.runtime)?;
            (&ordinary, None)
        };
        if self
            .instance
            .semantic_graph_inspection_cut(owner, OwnerKind::Rel)?
            != before
        {
            return Err(stale());
        }
        let mut evidence = Vec::new();
        for hit in &search.hits {
            let pieces = if let Some(temporal_evidence) = temporal_evidence {
                let Some(time) = temporal_evidence
                    .iter()
                    .find(|row| row.fragment_id == hit.fragment_id)
                else {
                    continue;
                };
                if time.partial {
                    time.turns
                        .iter()
                        .map(|turn| (turn.node_id.as_str(), turn.node_id.as_str()))
                        .collect()
                } else {
                    vec![(hit.start_node_id.as_str(), hit.end_node_id.as_str())]
                }
            } else {
                vec![(hit.start_node_id.as_str(), hit.end_node_id.as_str())]
            };
            for (start, end) in pieces {
                let binding = Binding::Archive {
                    owner,
                    generation: before.generation,
                    archive_version: search.source_archive_version,
                    conversation: hit.conversation_id.clone(),
                    start: start.to_owned(),
                    end: end.to_owned(),
                };
                if let Ok(data) = self.exact().read(&binding, false) {
                    evidence.push(self.offer(binding, data, None));
                    if evidence.len() == LOOKUP_LIMIT {
                        return Ok(evidence);
                    }
                }
            }
        }
        Ok(evidence)
    }

    fn combine(&self, batches: Vec<Vec<ContextEvidence>>) -> ContextLookupResult {
        if self.knowledge.is_empty() {
            return ContextLookupResult {
                evidence: batches.into_iter().flatten().collect(),
                details: None,
            };
        }
        let mut evidence = Vec::new();
        let mut batches = batches.into_iter().map(Vec::into_iter).collect::<Vec<_>>();
        while evidence.len() < LOOKUP_LIMIT && !batches.is_empty() {
            for batch in &mut batches {
                if let Some(row) = batch.next() {
                    evidence.push(row);
                    if evidence.len() == LOOKUP_LIMIT {
                        break;
                    }
                }
            }
            batches.retain(|batch| !batch.as_slice().is_empty());
        }
        ContextLookupResult {
            evidence,
            details: None,
        }
    }

    fn offer(
        &mut self,
        binding: Binding,
        data: Value,
        preferred: Option<String>,
    ) -> ContextEvidence {
        let reference = self
            .reverse
            .entry(binding.clone())
            .or_insert_with(|| {
                let reference = preferred.unwrap_or_else(new_reference);
                self.bindings.insert(reference.clone(), binding.clone());
                reference
            })
            .clone();
        ContextEvidence {
            reference,
            kind: binding.kind(),
            data,
        }
    }

    pub(super) fn answer_bindings(
        &self,
        answer: &ContextAnswer,
    ) -> Result<(BTreeMap<String, Binding>, BTreeSet<String>), ProductError> {
        let cited: BTreeSet<_> = answer
            .claims
            .iter()
            .flat_map(|claim| &claim.references)
            .cloned()
            .collect();
        let mut selections = BTreeMap::new();
        let mut memory_uses = BTreeSet::new();
        for reference in answer
            .follow_up
            .iter()
            .cloned()
            .chain(cited.iter().cloned())
            .collect::<BTreeSet<_>>()
        {
            let binding = self.bindings.get(&reference).ok_or_else(stale)?;
            self.exact().read(binding, false)?;
            if binding.kind() == ContextEvidenceKind::Memory && cited.contains(&reference) {
                memory_uses.insert(reference.clone());
            }
            selections.insert(reference, binding.clone());
        }
        Ok((selections, memory_uses))
    }
}

pub(super) fn memory_id(id: &str) -> Result<MemoryId, ProductError> {
    if id.len() != 64 {
        return Err(stale());
    }
    let mut out = [0u8; 32];
    for (index, byte) in out.iter_mut().enumerate() {
        let chunk = id.get(index * 2..index * 2 + 2).ok_or_else(stale)?;
        *byte = u8::from_str_radix(chunk, 16).map_err(|_| stale())?;
    }
    Ok(MemoryId(out))
}
