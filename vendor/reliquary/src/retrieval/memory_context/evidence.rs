use super::{
    ContextAnswer, ContextEvidenceKind, MemoryContextClock, MemoryContextFollowUp, locked,
    new_reference, stale,
};
use crate::retrieval::{ChatRetrieval, RetrievalSession, retrieval_error};
use crate::{
    ArchiveSearchOptions, ChatMemoryResult, ConfiguredRuntime, GraphNode, InspectionItem,
    InspectionQuery, Instance, MemoryId, ObservationCitation, OwnerId, OwnerKind, ProductError,
    RetrievalMemoryReference, RetrievalRankedHit, TemporalBasis,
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
}

impl<'a> ExactEvidence<'a> {
    pub(super) fn new(instance: &'a Instance, session: &'a RetrievalSession) -> Self {
        Self { instance, session }
    }

    fn owner_kind(&self, owner: OwnerId) -> Result<OwnerKind, ProductError> {
        if self.session.rel_owner() == Some(owner) {
            Ok(OwnerKind::Rel)
        } else if self.session.phy_owner() == Some(owner) {
            Ok(OwnerKind::Phylactery)
        } else {
            Err(locked())
        }
    }

    fn memory(&self, owner: OwnerId, id: MemoryId) -> Result<(Binding, Value), ProductError> {
        let page = self.instance.inspect_owner(
            owner,
            self.owner_kind(owner)?,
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
        let binding = Binding::Memory {
            exact: RetrievalMemoryReference {
                owner_id: owner.to_string(),
                memory_id: memory.id.clone(),
                revision: memory.revision,
                body_id: memory.body_id.clone(),
            },
            generation: page.cut.generation,
        };
        Ok((
            binding,
            json!({"title": memory.title, "content": memory.content}),
        ))
    }

    pub(super) fn read(&self, binding: &Binding, echo: bool) -> Result<Value, ProductError> {
        self.instance.validate_retrieval(self.session)?;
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
                    .read_context_observation(&self.session.inner, citation)
                    .map_err(retrieval_error)?;
                json!(claim)
            }
            Binding::Archive {
                owner,
                generation,
                archive_version,
                conversation,
                start,
                end,
            } if Some(*owner) == self.session.rel_owner() => self
                .instance
                .inner
                .read_context_archive(
                    &self.session.inner,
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
        self.instance.validate_retrieval(self.session)?;
        Ok(value)
    }

    fn neighbors(&self, seed: &Binding) -> Result<Neighbors, ProductError> {
        let Binding::Memory { exact, generation } = seed else {
            return Err(ProductError::invalid(
                "traversal requires an exact Memory reference",
            ));
        };
        self.read(seed, false)?;
        let owner: OwnerId = exact.owner_id.parse()?;
        let id = memory_id(&exact.memory_id)?;
        let anchor = GraphNode::Memory(id.0);
        let kind = self.owner_kind(owner)?;
        let graph = self.instance.inspect_owner(
            owner,
            kind,
            &InspectionQuery::Neighbors { anchor },
            None,
            LOOKUP_LIMIT,
        )?;
        if &graph.cut.generation != generation {
            return Err(stale());
        }
        let mut neighbors = BTreeMap::new();
        let mut edges = Vec::new();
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
                let Ok((binding, body)) = self.memory(owner, MemoryId(id)) else {
                    continue;
                };
                neighbors.insert(binding, body);
            }
            edges.push(edge);
        }
        if self.instance.semantic_graph_inspection_cut(owner, kind)? != graph.cut {
            return Err(stale());
        }
        Ok(Neighbors {
            edges: json!({"edges": edges, "has_more": graph.next.is_some() || graph.truncated}),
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
                let neighbors = self.neighbors(&binding)?;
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
    runtime: &'a ConfiguredRuntime,
    clock: MemoryContextClock<'a>,
    bindings: BTreeMap<String, Binding>,
    reverse: BTreeMap<Binding, String>,
    last_search: Option<String>,
}

impl<'a> ContextInvestigation<'a> {
    pub(super) fn new(
        instance: &'a Instance,
        chat: &'a mut ChatRetrieval,
        runtime: &'a ConfiguredRuntime,
        clock: MemoryContextClock<'a>,
    ) -> Self {
        Self {
            instance,
            chat,
            runtime,
            clock,
            bindings: BTreeMap::new(),
            reverse: BTreeMap::new(),
            last_search: None,
        }
    }

    fn exact(&self) -> ExactEvidence<'_> {
        ExactEvidence::new(self.instance, self.chat.session())
    }

    pub(super) fn reopen(
        &mut self,
        reference: String,
        binding: Binding,
    ) -> Result<ContextEvidence, ProductError> {
        let data = self.exact().read(&binding, false)?;
        Ok(self.offer(binding, data, Some(reference)))
    }

    pub(super) fn lookup(
        &mut self,
        lookup: ContextLookup,
    ) -> Result<ContextLookupResult, ProductError> {
        match lookup {
            ContextLookup::SearchMemories { query } => {
                let result = self.chat.query_memory(&query, self.runtime)?;
                self.memory_result(result)
            }
            ContextLookup::RefineMemories { query } => {
                let search = self
                    .last_search
                    .as_ref()
                    .ok_or_else(|| ProductError::invalid("run a Memory search first"))?;
                let result = self.chat.refine_memory(search, &[], &query, self.runtime)?;
                self.memory_result(result)
            }
            ContextLookup::SearchArchive { query, time_basis } => self.archive(&query, time_basis),
            ContextLookup::Read { reference } => self.read(&reference, false),
            ContextLookup::ReadEcho { reference } => self.read(&reference, true),
            ContextLookup::Traverse { reference } => {
                let binding = self.bindings.get(&reference).ok_or_else(locked)?;
                let start = self.exact().neighbors(binding)?;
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
        }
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

    fn memory_result(
        &mut self,
        result: ChatMemoryResult,
    ) -> Result<ContextLookupResult, ProductError> {
        let Some(preview) = result.preview else {
            return Ok(ContextLookupResult::default());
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
        if self.chat.session().phy_owner().is_some() {
            self.chat
                .accept_scoped_memory_result(&result.result_id, &memories, &citations)?;
        } else {
            let ids: Vec<_> = memories
                .iter()
                .map(|memory| memory.memory_id.clone())
                .collect();
            self.chat
                .accept_typed_memory_result(&result.result_id, &ids, &citations)?;
        }
        self.last_search = Some(result.search_id);
        let mut rows = Vec::new();
        let mut ranked = preview.ranked;
        if ranked.is_empty() {
            ranked.extend(
                memories
                    .iter()
                    .cloned()
                    .map(|reference| RetrievalRankedHit::Memory { reference }),
            );
            ranked.extend(
                citations
                    .into_iter()
                    .map(|citation| RetrievalRankedHit::Observation { citation }),
            );
        }
        for ranked_hit in ranked {
            match ranked_hit {
                RetrievalRankedHit::Memory { reference } => {
                    let owner: OwnerId = reference.owner_id.parse()?;
                    let kind = self.exact().owner_kind(owner)?;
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
                    if let Some(rel) = self.chat.session().rel_owner() {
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
                                    rows.push(self.offer(
                                        binding,
                                        json!({"source_for_memory": row.memory_id}),
                                        None,
                                    ));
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
        Ok(ContextLookupResult {
            evidence: rows,
            details: None,
        })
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
                        return Ok(ContextLookupResult {
                            evidence,
                            details: None,
                        });
                    }
                }
            }
        }
        Ok(ContextLookupResult {
            evidence,
            details: None,
        })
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

fn memory_id(id: &str) -> Result<MemoryId, ProductError> {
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
