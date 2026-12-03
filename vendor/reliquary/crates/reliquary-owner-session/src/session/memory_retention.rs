use super::*;
use reliquary_insomnia_store::{
    InsomniaWorkState, MemoryRetention, MemoryRetentionOutcome, RetainedMemory,
};
use reliquary_memory_core::{MemoryRecord, MemoryStore};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MemoryRetentionBinding {
    pub request_id: [u8; 32],
    pub owner: [u8; 16],
    pub history_generation: [u8; 32],
    pub phy: Option<[u8; 16]>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum MemoryRetentionStatus {
    Queued,
    Held,
    Saved { memory: RetainedMemory },
    Unresolved,
    Unavailable { reason: &'static str },
}

fn binding_conflict() -> OwnerSessionError {
    OwnerSessionError::Record("explicit Memory request does not match its source binding".into())
}

fn matches_anchor(record: &MemoryRecord, episode: [u8; 32], node: &str) -> bool {
    record.authority_kind == "retention"
        && record.source_episode_id == Some(episode)
        && record.source_node_id.as_deref() == Some(node)
        && !record.archived
        && record.superseded_by.is_none()
}

// Dream and other lifecycle work can advance the revision without changing
// the Memory body or its original authority. Keep the receipt's exact revision.
fn available_retained_revision<'a>(
    store: &'a MemoryStore,
    memory: &RetainedMemory,
) -> Option<&'a MemoryRecord> {
    let id = MemoryId(memory.id);
    let accepted = store.revision_record(id, Some(memory.revision)).ok()?;
    let current = store.revision_record(id, None).ok()?;
    (!current.archived
        && current.superseded_by.is_none()
        && current.body_id == accepted.body_id
        && current.authority_kind == accepted.authority_kind
        && current.source_ref == accepted.source_ref
        && current.source_episode_id == accepted.source_episode_id
        && current.source_node_id == accepted.source_node_id)
        .then_some(accepted)
}

impl PhySession {
    pub fn retained_memory_available(&self, memory: &RetainedMemory) -> bool {
        self.owner_id == memory.owner
            && available_retained_revision(&self.common.memories, memory).is_some()
    }
}

impl PhyWriter {
    pub fn retained_memory_available(&self, memory: &RetainedMemory) -> bool {
        self.owner_id == memory.owner
            && available_retained_revision(&self.common.memories, memory).is_some()
    }
}

impl RelSession {
    pub fn memory_retention_binding(
        &self,
        request_id: [u8; 32],
        phy: Option<[u8; 16]>,
    ) -> MemoryRetentionBinding {
        MemoryRetentionBinding {
            request_id,
            owner: self.owner_id(),
            history_generation: self.history_generation,
            phy,
        }
    }

    pub fn require_memory_retention_binding(
        &self,
        request: &MemoryRetention,
    ) -> Result<(), OwnerSessionError> {
        if self
            .insomnia
            .retention_work(request.request_id)
            .is_some_and(|work| work.retention.as_ref() != Some(request))
        {
            return Err(binding_conflict());
        }
        Ok(())
    }

    pub fn memory_retention_status(
        &self,
        id: [u8; 32],
        principal: &str,
        conversation: Option<&str>,
    ) -> Option<MemoryRetentionStatus> {
        use MemoryRetentionStatus::*;
        let work = self.insomnia.retention_work(id)?;
        let request = work.retention.as_ref()?;
        let episode = self.episode(reliquary_archive::EpisodeId(work.episode_id.0))?;
        if conversation.is_some_and(|id| id != episode.conversation_id) {
            return None;
        }
        if request.history_generation != self.history_generation
            || self.archive_source_removed(&episode.conversation_id, &request.node_id)
            || !self
                .archive
                .node(&episode.conversation_id, &request.node_id)
                .is_some_and(|node| {
                    node.role == "user" && node.principal_id.as_deref() == Some(principal)
                })
        {
            return Some(Unavailable {
                reason: "source_unavailable",
            });
        }
        if let Some(digest) = request.copied_source
            && self.native_import_receipt_digest(&digest).is_none()
        {
            return None;
        }
        Some(match work.state {
            InsomniaWorkState::Complete => {
                let receipt = self.insomnia.receipt(work.episode_id, work.attempt_count)?;
                let saved = match &receipt.retention {
                    Some(outcome) => outcome.saved.clone(),
                    None => {
                        let key = (work.episode_id, work.attempt_count);
                        self.grouped_completions
                            .get(&key)
                            .and_then(|stored| self.load_grouped_completion(key, stored).ok())
                            .and_then(|completion| {
                                completion.memory_records.iter().find_map(|bytes| {
                                    let record =
                                        reliquary_memory_core::decode_grouped_creation(bytes)
                                            .ok()?;
                                    matches_anchor(&record, episode.id.0, &request.node_id)
                                        .then_some(RetainedMemory {
                                            owner: self.owner_id(),
                                            id: record.id.0,
                                            revision: record.revision,
                                        })
                                })
                            })
                    }
                };
                match saved {
                    Some(memory) if memory.owner == self.owner_id() => {
                        let eligible = available_retained_revision(&self.common.memories, &memory)
                            .is_some_and(|record| {
                                self.source_eligibility().allows(record)
                                    && matches_anchor(record, episode.id.0, &request.node_id)
                            });
                        if eligible {
                            Saved { memory }
                        } else {
                            Unavailable {
                                reason: "memory_unavailable",
                            }
                        }
                    }
                    Some(memory) => Saved { memory },
                    None => Unresolved,
                }
            }
            InsomniaWorkState::Held => Held,
            InsomniaWorkState::Terminal => Unresolved,
            InsomniaWorkState::Pending
            | InsomniaWorkState::Processing
            | InsomniaWorkState::Failed => Queued,
        })
    }

    pub(super) fn retention_completion(
        &self,
        episode: &reliquary_archive::Episode,
        completion: &GroupedInsomniaCompletion,
        routed: &[RoutedUserMemoryReceipt],
    ) -> Result<Option<MemoryRetentionOutcome>, OwnerSessionError> {
        let Some(request) = self
            .insomnia
            .work(WorkEpisodeId(episode.id.0))
            .and_then(|work| work.retention.as_ref())
        else {
            return Ok(None);
        };
        if self.history_generation != request.history_generation
            || self.archive_source_removed(&episode.conversation_id, &request.node_id)
        {
            return Err(binding_conflict());
        }
        let memory = |record: &MemoryRecord| {
            matches_anchor(record, episode.id.0, &request.node_id).then_some(RetainedMemory {
                owner: self.owner_id(),
                id: record.id.0,
                revision: record.revision,
            })
        };

        let mut saved = None;
        for bytes in &completion.memory_records {
            let record = reliquary_memory_core::decode_grouped_creation(bytes)?;
            if let Some(witness) = memory(&record) {
                saved = Some(witness);
                break;
            }
        }
        if saved.is_none() {
            saved = completion.memory_ids.iter().find_map(|id| {
                self.current_memory(MemoryId(*id))
                    .ok()
                    .filter(|current| {
                        self.memory_revision_source_eligible(MemoryId(*id), current.record.revision)
                    })
                    .and_then(|current| memory(&current.record))
            });
        }
        if saved.is_none() {
            saved = routed.iter().find_map(|receipt| {
                let draft = &receipt.published_draft;
                (request.phy == Some(receipt.destination_owner_id)
                    && draft.authority_kind == "retention"
                    && draft.source_ref.as_ref().is_some_and(|source| {
                        source.source_episode_id == episode.id.0
                            && source.source_node_id == request.node_id
                    }))
                .then_some(RetainedMemory {
                    owner: receipt.destination_owner_id,
                    id: receipt.memory_id.0,
                    revision: receipt.memory_revision,
                })
            });
        }
        Ok(Some(MemoryRetentionOutcome {
            request_id: request.request_id,
            saved,
        }))
    }
}

impl RelWriter {
    pub fn queue_memory_retention(
        &mut self,
        episode_id: reliquary_archive::EpisodeId,
        request: MemoryRetention,
        principal: &str,
        now: i64,
    ) -> Result<(), OwnerSessionError> {
        let session = &self.session;
        let episode = session.episode(episode_id).ok_or_else(binding_conflict)?;
        let order = session
            .insomnia
            .accepted_order(WorkEpisodeId(episode_id.0))
            .cloned()
            .ok_or_else(binding_conflict)?;
        if session.history_generation != request.history_generation
            || session.archive_source_removed(&episode.conversation_id, &request.node_id)
            || !session
                .archive
                .node(&episode.conversation_id, &request.node_id)
                .is_some_and(|node| {
                    node.role == "user" && node.principal_id.as_deref() == Some(principal)
                })
            || !session
                .archive
                .episode_node_ids(episode_id)?
                .is_some_and(|nodes| nodes.contains(&request.node_id.as_str()))
        {
            return Err(binding_conflict());
        }
        let queued = self.session.insomnia.queue_with_retention(
            &mut self.container,
            order,
            InsomniaPriority::ImmediateLive,
            now,
            Some(request),
        );
        self.finish_insomnia_write(queued)?;
        self.session.writer_lease_proof = self.container.writer_lease_proof();
        Ok(())
    }

    pub fn admit_native_memory_retention(
        &mut self,
        binding: MemoryRetentionBinding,
        conversation: &str,
        branch: &str,
        node_id: &str,
        principal: &str,
    ) -> Result<(), OwnerSessionError> {
        self.ensure_write_ready()?;
        let session = &self.session;
        if session.memory_retention_binding(binding.request_id, binding.phy) != binding
            || binding.request_id == [0; 32]
            || !session
                .archive
                .node(conversation, node_id)
                .is_some_and(|node| {
                    node.role == "user" && node.principal_id.as_deref() == Some(principal)
                })
            || session.archive_source_removed(conversation, node_id)
        {
            return Err(binding_conflict());
        }
        let request = MemoryRetention {
            request_id: binding.request_id,
            history_generation: binding.history_generation,
            node_id: node_id.to_owned(),
            phy: binding.phy,
            copied_source: None,
            native_branch: Some(branch.to_owned()),
        };
        session.require_memory_retention_binding(&request)?;
        if let Some(existing) = session.insomnia.retention_work(binding.request_id) {
            if session
                .episode(reliquary_archive::EpisodeId(existing.episode_id.0))
                .is_none_or(|episode| episode.conversation_id != conversation)
            {
                return Err(binding_conflict());
            }
            return Ok(());
        }
        if session
            .archive
            .branch(conversation, branch)
            .is_none_or(|path| path.leaf_node_id != node_id)
        {
            return Err(binding_conflict());
        }
        let mut covered = std::collections::BTreeSet::new();
        let mut covering = None;
        for episode in session
            .archive
            .episodes()
            .into_iter()
            .filter(|episode| episode.conversation_id == conversation)
        {
            if let Some(nodes) = session.archive.episode_node_ids(episode.id)? {
                if nodes.contains(&node_id) {
                    covering = Some(episode);
                    break;
                }
                covered.extend(nodes);
            }
        }
        let now = std::time::SystemTime::UNIX_EPOCH
            .elapsed()
            .ok()
            .and_then(|elapsed| i64::try_from(elapsed.as_nanos()).ok())
            .ok_or_else(binding_conflict)?;
        let episode = match covering {
            Some(episode) if episode.origin == reliquary_archive::EpisodeOrigin::Live => episode.id,
            Some(_) => return Err(binding_conflict()),
            None => {
                let mut first = node_id;
                while let Some(parent) = session
                    .archive
                    .node(conversation, first)
                    .and_then(|node| node.parent_id.as_deref())
                    .filter(|parent| !covered.contains(parent))
                {
                    first = parent;
                }
                let first = first.to_owned();
                let time = now.max(
                    session
                        .archive
                        .node(conversation, node_id)
                        .map_or(now, |node| node.timestamp_ns),
                );
                self.finalize_episode(
                    conversation,
                    &first,
                    node_id,
                    reliquary_archive::EpisodeOrigin::Live,
                    reliquary_archive::EpisodeBoundary::CreateMemory,
                    time,
                )?
            }
        };
        self.queue_memory_retention(episode, request, principal, now)
    }
}
