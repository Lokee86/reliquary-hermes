use super::*;

/// Hard ceilings for owner-authorized evidence reads. Search reports whether
/// its bounded prefix may have omitted later matches.
pub const MAX_EVIDENCE_SEARCH_SCAN: usize = 4096;
pub const MAX_EVIDENCE_SEARCH_BYTES: usize = 1 << 20;
pub const MAX_EVIDENCE_TURNS: usize = 64;
pub const MAX_EVIDENCE_RESULT_BYTES: usize = 128 << 10;
pub const MAX_EVIDENCE_SEARCH_RESULTS: usize = 5;
/// Text limit for one turn admitted by native file import.
pub const MAX_IMPORT_TURN_BYTES: usize = 256 << 10;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ArchiveSearchResult {
    pub turns: Vec<(String, ResolvedTurn)>,
    pub truncated: bool,
}

impl Archive {
    /// Read the whole accepted Episode for Insomnia. Native imports can put
    /// one large turn in its own Episode up to the import admission limit.
    pub fn insomnia_episode_turns(
        &self,
        id: EpisodeId,
    ) -> Result<Option<Vec<ResolvedTurn>>, ArchiveError> {
        let Some(episode) = self.episodes.get(&id) else {
            return Ok(None);
        };
        if episode.origin != EpisodeOrigin::Import || episode.start_node_id != episode.end_node_id {
            return self.bounded_episode_turns(id, MAX_EVIDENCE_TURNS, MAX_EVIDENCE_RESULT_BYTES);
        }
        if self.source_range_removed(
            &episode.conversation_id,
            &episode.start_node_id,
            &episode.end_node_id,
        ) {
            return Ok(None);
        }
        let node = self.require_node(&episode.conversation_id, &episode.start_node_id)?;
        self.validate_evidence_nodes(&[node], 1, MAX_IMPORT_TURN_BYTES)?;
        self.resolve_path(vec![node]).map(Some)
    }

    /// Rehydrate an Episode only when both its turn and text budgets fit.
    /// Nothing is silently omitted from an Episode range.
    pub fn bounded_episode_turns(
        &self,
        id: EpisodeId,
        max_turns: usize,
        max_bytes: usize,
    ) -> Result<Option<Vec<ResolvedTurn>>, ArchiveError> {
        let Some(episode) = self.episodes.get(&id) else {
            return Ok(None);
        };
        if self.source_range_removed(
            &episode.conversation_id,
            &episode.start_node_id,
            &episode.end_node_id,
        ) {
            return Ok(None);
        }
        let selected = self.bounded_ancestor_range(
            &episode.conversation_id,
            &episode.start_node_id,
            &episode.end_node_id,
            max_turns,
            max_bytes,
        )?;
        self.resolve_path(selected).map(Some)
    }

    /// Rehydrate an exact ancestor-to-descendant node range in one conversation.
    pub fn bounded_conversation_range(
        &self,
        conversation_id: &str,
        start_node_id: &str,
        end_node_id: &str,
        max_turns: usize,
        max_bytes: usize,
    ) -> Result<Vec<ResolvedTurn>, ArchiveError> {
        if self.source_range_removed(conversation_id, start_node_id, end_node_id) {
            return Err(ArchiveError::MissingContent);
        }
        let selected = self.bounded_ancestor_range(
            conversation_id,
            start_node_id,
            end_node_id,
            max_turns,
            max_bytes,
        )?;
        self.resolve_path(selected)
    }

    /// Pin the readable content IDs and text of an accepted fragment.
    pub fn bounded_fragment_index_text(
        &self,
        fragment: &crate::Fragment,
    ) -> Result<Vec<(ContentId, Arc<String>)>, ArchiveError> {
        Ok(self
            .fragment_source_text(fragment, MAX_EVIDENCE_RESULT_BYTES)?
            .into_iter()
            .map(|(node, text)| (node.content_id, text))
            .collect())
    }

    /// Resolve an accepted fragment's exact passage without loading a full turn
    /// into the result when only a byte span is part of the fragment.
    pub fn bounded_fragment_turns(
        &self,
        fragment: &crate::Fragment,
    ) -> Result<Vec<ResolvedTurn>, ArchiveError> {
        Ok(self
            .fragment_source_text(fragment, MAX_EVIDENCE_RESULT_BYTES)?
            .into_iter()
            .map(|(node, text)| ResolvedTurn {
                node_id: node.id.clone(),
                role: node.role.clone(),
                principal_id: node.principal_id.clone(),
                timestamp_ns: node.timestamp_ns,
                content: text.as_ref().clone(),
            })
            .collect())
    }

    /// Search accepted turns in first-accept order with a fixed scan and output
    /// budget. Results are restricted to the requested conversation when set.
    pub fn bounded_search(
        &self,
        conversation_id: Option<&str>,
        query: &str,
        limit: usize,
        through_timestamp_ns: Option<i64>,
    ) -> Result<ArchiveSearchResult, ArchiveError> {
        if query.trim().is_empty()
            || query.len() > 512
            || limit == 0
            || limit > MAX_EVIDENCE_SEARCH_RESULTS
            || conversation_id.is_some_and(|id| id.trim().is_empty())
        {
            return Err(ArchiveError::InvalidField("evidence search"));
        }
        let query = query.to_lowercase();
        let mut turns = Vec::new();
        let mut scanned = 0usize;
        let mut scanned_bytes = 0usize;
        let mut returned_bytes = 0usize;
        let mut truncated = false;
        for turn in self.turns.iter() {
            if scanned == MAX_EVIDENCE_SEARCH_SCAN {
                truncated = true;
                break;
            }
            scanned += 1;
            let node = &turn.node;
            if conversation_id.is_some_and(|id| id != node.conversation_id)
                || self.source_removed(&node.conversation_id, &node.id)
            {
                continue;
            }
            if through_timestamp_ns.is_some_and(|cutoff| node.timestamp_ns > cutoff) {
                continue;
            }
            let content_len = self
                .text_length(node.content_id)
                .ok_or(ArchiveError::MissingContent)?;
            let next_scan_bytes = scanned_bytes
                .checked_add(content_len)
                .ok_or(ArchiveError::EvidenceLimitExceeded)?;
            if next_scan_bytes > MAX_EVIDENCE_SEARCH_BYTES {
                truncated = true;
                break;
            }
            scanned_bytes = next_scan_bytes;
            let content = self
                .read_text(node.content_id)?
                .ok_or(ArchiveError::MissingContent)?;
            if !content.to_lowercase().contains(&query) {
                continue;
            }
            if turns.len() == limit {
                truncated = true;
                break;
            }
            let next_returned_bytes = returned_bytes
                .checked_add(content.len())
                .ok_or(ArchiveError::EvidenceLimitExceeded)?;
            if next_returned_bytes > MAX_EVIDENCE_RESULT_BYTES {
                truncated = true;
                break;
            }
            returned_bytes = next_returned_bytes;
            turns.push((
                node.conversation_id.clone(),
                ResolvedTurn {
                    node_id: node.id.clone(),
                    role: node.role.clone(),
                    principal_id: node.principal_id.clone(),
                    timestamp_ns: node.timestamp_ns,
                    content: content.as_ref().clone(),
                },
            ));
        }
        Ok(ArchiveSearchResult { turns, truncated })
    }

    /// Resolve one accepted turn only when its content fits the caller's byte budget.
    pub fn bounded_resolved_turn(
        &self,
        conversation_id: &str,
        node_id: &str,
        max_bytes: usize,
    ) -> Result<Option<ResolvedTurn>, ArchiveError> {
        if self.source_removed(conversation_id, node_id) {
            return Ok(None);
        }
        let Some(node) = self.node(conversation_id, node_id) else {
            return Ok(None);
        };
        if max_bytes > MAX_EVIDENCE_RESULT_BYTES {
            return Err(ArchiveError::EvidenceLimitExceeded);
        }
        if self
            .text_length(node.content_id)
            .ok_or(ArchiveError::MissingContent)?
            > max_bytes
        {
            return Err(ArchiveError::EvidenceLimitExceeded);
        }
        let content = self
            .read_text(node.content_id)?
            .ok_or(ArchiveError::MissingContent)?;
        Ok(Some(ResolvedTurn {
            node_id: node.id.clone(),
            role: node.role.clone(),
            principal_id: node.principal_id.clone(),
            timestamp_ns: node.timestamp_ns,
            content: content.as_ref().clone(),
        }))
    }

    fn bounded_ancestor_range(
        &self,
        conversation_id: &str,
        start_node_id: &str,
        end_node_id: &str,
        max_turns: usize,
        max_bytes: usize,
    ) -> Result<Vec<&Node>, ArchiveError> {
        if max_turns > MAX_EVIDENCE_TURNS || max_bytes > MAX_EVIDENCE_RESULT_BYTES {
            return Err(ArchiveError::EvidenceLimitExceeded);
        }
        let nodes = self.ancestor_range(conversation_id, start_node_id, end_node_id, max_turns)?;
        self.validate_evidence_nodes(&nodes, max_turns, max_bytes)?;
        Ok(nodes)
    }

    pub(super) fn ancestor_range(
        &self,
        conversation_id: &str,
        start_node_id: &str,
        end_node_id: &str,
        max_turns: usize,
    ) -> Result<Vec<&Node>, ArchiveError> {
        let mut reverse = Vec::with_capacity(max_turns.min(8));
        let mut current = Some(end_node_id);
        while let Some(node_id) = current {
            let node = self.require_node(conversation_id, node_id)?;
            reverse.push(node);
            if node.id == start_node_id {
                reverse.reverse();
                if reverse.len() > max_turns {
                    return Err(ArchiveError::EvidenceLimitExceeded);
                }
                return Ok(reverse);
            }
            if reverse.len() > max_turns {
                return Err(ArchiveError::EvidenceLimitExceeded);
            }
            current = node.parent_id.as_deref();
        }
        Err(ArchiveError::InvalidEpisodeRange)
    }

    fn validate_evidence_nodes(
        &self,
        nodes: &[&Node],
        max_turns: usize,
        max_bytes: usize,
    ) -> Result<(), ArchiveError> {
        if nodes.len() > max_turns {
            return Err(ArchiveError::EvidenceLimitExceeded);
        }
        let mut bytes = 0usize;
        for node in nodes {
            let len = self
                .text_length(node.content_id)
                .ok_or(ArchiveError::MissingContent)?;
            bytes = bytes
                .checked_add(len)
                .ok_or(ArchiveError::EvidenceLimitExceeded)?;
            if bytes > max_bytes {
                return Err(ArchiveError::EvidenceLimitExceeded);
            }
        }
        Ok(())
    }
}
