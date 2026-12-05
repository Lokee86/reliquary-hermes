use super::*;
use reliquary_vector_store::{ArchiveFragmentId, PackedVectorView};
use std::sync::Arc;

mod archive_hybrid;
pub(super) use archive_hybrid::ArchiveHybridCache;
pub use archive_hybrid::{
    ArchiveHybridView, ArchiveLexicalIndexInput, PreparedArchiveLexicalIndex,
};

/// One exact cosine match from an accepted Archive vector generation.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ArchiveVectorHit {
    pub fragment_id: [u8; 32],
    pub ordinal: usize,
    pub score: f64,
}

/// Exact matches and the owner cut from which their source fragments came.
#[derive(Clone, Debug, PartialEq)]
pub struct ArchiveVectorSearch {
    pub profile_id: CompatibilityProfileId,
    pub generation_id: [u8; 32],
    pub source_archive_version: u64,
    pub hits: Vec<ArchiveVectorHit>,
}

/// The accepted Archive cut captured for a single search.
pub struct ArchiveVectorView {
    generation: VectorGeneration,
    dimensions: usize,
    fragments: Arc<[ArchiveFragmentId]>,
    eligible: Option<Box<[bool]>>,
    source_removal_version: u64,
    vectors: PackedVectorView,
}

impl ArchiveVectorView {
    pub fn dimensions(&self) -> usize {
        self.dimensions
    }

    pub fn source_removal_version(&self) -> u64 {
        self.source_removal_version
    }

    fn source_eligible(&self, ordinal: usize) -> bool {
        self.eligible
            .as_ref()
            .is_none_or(|rows| rows.get(ordinal).copied() == Some(true))
    }

    pub fn search(
        &self,
        query: &[f32],
        limit: usize,
    ) -> Result<ArchiveVectorSearch, OwnerSessionError> {
        let skipped = self
            .eligible
            .as_ref()
            .map_or(0, |rows| rows.iter().filter(|&&valid| !valid).count());
        let hits = self
            .vectors
            .search_cosine(query, limit.saturating_add(skipped))?;
        Ok(ArchiveVectorSearch {
            profile_id: self.generation.compatibility_profile_id,
            generation_id: self.generation.id.0,
            source_archive_version: self.generation.source_archive_version,
            hits: hits
                .into_iter()
                .filter(|hit| self.source_eligible(hit.index))
                .take(limit)
                .map(|hit| ArchiveVectorHit {
                    fragment_id: self.fragments[hit.index].0,
                    ordinal: hit.index,
                    score: hit.score,
                })
                .collect(),
        })
    }
}

impl RelSession {
    /// Replay all currently composable REL domains. Graph closure, accepted
    /// Episode order, and Dream first-cycle population remain explicit inputs.
    pub fn open(
        container: &Container,
        graph_admission: &GraphAdmission,
        accepted_episodes: impl IntoIterator<Item = AcceptedEpisodeOrder>,
        dream_admissions: impl IntoIterator<Item = DreamBeginAdmission>,
    ) -> Result<Self, OwnerSessionError> {
        Self::replay_current(
            container,
            graph_admission,
            accepted_episodes,
            dream_admissions,
            false,
        )
    }

    fn replay_current(
        container: &Container,
        graph_admission: &GraphAdmission,
        accepted_episodes: impl IntoIterator<Item = AcceptedEpisodeOrder>,
        dream_admissions: impl IntoIterator<Item = DreamBeginAdmission>,
        leased: bool,
    ) -> Result<Self, OwnerSessionError> {
        require_kind(container, FileKind::Reliquary)?;
        let (archive, archive_cuts) = super::observations::open_archive(container, leased)?;
        let observation_archive_cuts = archive_cuts.observations;
        let echo = if leased {
            reliquary_archive::EchoStore::open_leased(container)
        } else {
            reliquary_archive::EchoStore::open(container)
        }
        .map_err(echo_error)?;
        let accepted_episodes = accepted_episodes.into_iter().collect::<Vec<_>>();
        for order in &accepted_episodes {
            let episode = archive
                .episode(reliquary_archive::EpisodeId(order.episode_id.0))
                .ok_or(OwnerSessionError::Insomnia(
                    InsomniaError::UnacceptedEpisode,
                ))?;
            if order.source_through_ns != episode.source_through_ns
                || order.conversation_id != episode.conversation_id
                || order.start_node_id != episode.start_node_id
            {
                return Err(OwnerSessionError::Insomnia(
                    InsomniaError::UnacceptedEpisode,
                ));
            }
        }
        // Archive is the durable authority for accepted Episodes. Rebuild
        // the scheduling admission from it so reopen does not depend on a
        // caller retaining a separate list of work candidates.
        let accepted_episodes = archive
            .episodes()
            .into_iter()
            .map(|episode| AcceptedEpisodeOrder {
                episode_id: WorkEpisodeId(episode.id.0),
                source_through_ns: episode.source_through_ns,
                conversation_id: episode.conversation_id,
                start_node_id: episode.start_node_id,
            })
            .collect::<Vec<_>>();
        let replay = validate_rel_replay_admission(
            container,
            &archive,
            &archive_cuts.grouped_publications,
            leased,
        )?;
        let grouped_completions = replay.completions;
        let local_owner_id: String = container
            .owner_id()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        if grouped_completions.values().any(|completion| {
            completion
                .external_memory_refs
                .iter()
                .any(|reference| reference.owner_id == local_owner_id)
        }) {
            return Err(OwnerSessionError::Record(
                "external Memory reference points to the local REL owner".into(),
            ));
        }
        let history_generation = owner_history_generation_from_container(container)
            .map_err(OwnerSessionError::Record)?;
        let (common, identity_history, identity_separation_history, observations) =
            super::replay::open_common_replaying(
                container,
                graph_admission.owner_id().ok_or(GraphError::WrongOwner)?,
                dream_admissions,
                true,
                if leased {
                    reliquary_memory_core::MemoryReplayStart::Leased
                } else {
                    reliquary_memory_core::MemoryReplayStart::Detached
                },
                (replay.has_identity_history || !observation_archive_cuts.is_empty())
                    .then_some(history_generation),
                Some((&archive, &observation_archive_cuts)),
                Some(super::replay_prefix::DreamArchivePrefix {
                    archive: &archive,
                    cuts: &archive_cuts.grouped_publications,
                }),
            )?;
        if archive
            .project_correlations()
            .iter()
            .any(|value| value.memory_version > common.memories.memory_version())
        {
            return Err(OwnerSessionError::Record(
                "project correlation exceeds the Memory head".into(),
            ));
        }
        for completion in grouped_completions.values() {
            if completion
                .memory_ids
                .iter()
                .any(|id| !common.memories.contains_memory(MemoryId(*id)))
            {
                return Err(OwnerSessionError::Record(
                    "grouped completion references an absent owner Memory".into(),
                ));
            }
        }
        let freshness = FreshnessStore::open_with_grouped_dream(
            container,
            |payload| {
                let completion = GroupedInsomniaCompletion::decode(payload)?;
                if !payload.starts_with(b"RELINSC8") && !completion.routing_metadata.is_empty() {
                    return Err("grouped routing metadata replay is unsupported".into());
                }
                match (
                    completion.freshness_birth_turn,
                    completion.freshness_policy_version,
                ) {
                    (Some(turn), Some(policy)) => Ok(Some((
                        turn,
                        policy,
                        completion
                            .freshness_birth_memory_ids
                            .into_iter()
                            .map(FreshnessMemoryId)
                            .collect(),
                    ))),
                    (None, None) => Ok(None),
                    _ => Err("incomplete grouped Freshness proof".into()),
                }
            },
            |payload, freshness| {
                let record = crate::records::dream_empty::InitialDreamSettlement::decode(payload)?
                    .ok_or("missing Dream settlement")?;
                super::dream_empty::validate_rel_freshness(
                    &common,
                    container.owner_id(),
                    freshness,
                    &record,
                )?;
                Ok(record.freshness_effects)
            },
        )
        .map_err(OwnerSessionError::Record)?;
        let observation_scores = super::observations::restore_scores(
            &archive,
            &common.memories,
            &freshness,
            &observations,
        )?;
        let insomnia =
            InsomniaStore::open_with_grouped_completion(container, accepted_episodes, |payload| {
                let completion = GroupedInsomniaCompletion::decode(payload)
                    .map_err(|_| InsomniaError::CorruptRecord("grouped completion"))?;
                let episode_id = WorkEpisodeId(completion.episode_id);
                completion
                    .validate_replay_episode_layout(episode_id.0, payload.starts_with(b"RELINSC8"))
                    .map_err(|_| InsomniaError::CorruptRecord("grouped completion proof"))?;
                Ok(Some(AcceptedCompletionState {
                    episode_id,
                    attempt: completion.attempt,
                    started_at_ns: completion.started_at_ns,
                    completed_at_ns: completion.completed_at_ns,
                    extractor_model: completion.extractor_model,
                    extractor_version: completion.extractor_version,
                    memory_ids: completion
                        .memory_ids
                        .into_iter()
                        .map(WorkMemoryId)
                        .collect(),
                    external_memory_refs: completion
                        .external_memory_refs
                        .into_iter()
                        .map(|reference| reliquary_insomnia_store::ExternalMemoryRef {
                            owner_id: reference.owner_id,
                            memory_id: WorkMemoryId(reference.memory_id),
                        })
                        .collect(),
                    rejected_count: completion.rejected_count,
                    retention: completion.retention,
                }))
            })?;
        if freshness
            .retained_import_authority()
            .is_some_and(|authority| {
                authority.global_version > container.latest_version()
                    || authority.archive_version > archive.archive_version()
                    || authority.graph_version > common.graph.graph_version()
            })
        {
            return Err(OwnerSessionError::Record(
                "retained Freshness authority exceeds the owner cut".into(),
            ));
        }
        let imports = ImportEpochStore::open(container).map_err(OwnerSessionError::Record)?;
        super::native_import::validate_native_import_receipts(
            container,
            &imports,
            &archive,
            &archive_cuts.import_receipts,
        )?;
        let archive_vectors = ArchiveVectorStore::open(container, &common.packed_vectors)?;
        let generations =
            VectorGenerationStore::open(container, &common.profiles, &archive_vectors)?;
        super::archive_prune::validate_archive_prune(&archive, &common.maintenance)?;
        super::retired_profile_prune::validate_archive_profile_prune(
            &common.profiles,
            &common.packed_vectors,
            &common.memory_vectors,
            &archive_vectors,
            &generations,
            &common.maintenance,
        )?;
        super::archive_vector_publication::validate_generation_sources(
            &archive,
            &common,
            &archive_vectors,
            &generations,
        )?;
        let archive_lexical_indexes = if replay.has_archive_lexical_indexes {
            super::archive_lexical::open_archive_lexical_indexes(
                container,
                &common.profiles,
                &generations,
                &archive_vectors,
            )?
        } else {
            BTreeMap::new()
        };
        let external_index =
            ExternalIndexStore::open(container).map_err(OwnerSessionError::Record)?;
        let external_references =
            ExternalReferenceStore::open(container).map_err(OwnerSessionError::Record)?;
        let external_memories = ExternalMemoryStore::open(container, &common.memories)
            .map_err(OwnerSessionError::Record)?;
        let container_path = canonical_container_path(container)?;
        let container_file_identity = container.physical_file_identity()?;
        let writer_lease_proof = container.writer_lease_proof();
        Ok(Self {
            owner_id: container.owner_id(),
            rel_dependencies: replay.dependencies,
            identity_history,
            identity_separation_history,
            observations,
            observation_scores,
            archive,
            echo,
            common,
            freshness,
            insomnia,
            imports,
            active_import_source: Default::default(),
            archive_vectors,
            generations,
            archive_hybrid_cache: ArchiveHybridCache::default(),
            archive_lexical_indexes,
            external_index,
            external_references,
            external_memories,
            grouped_completions,
            grouped_completion_reader: leased
                .then(|| container.leased_frame_reader())
                .transpose()?,
            native_import_grouped_epochs: replay.import_epochs,
            write_poisoned: false,
            container_identity: container.identity(),
            container_path,
            history_generation,
            container_file_identity,
            writer_lease_proof,
            #[cfg(test)]
            fail_after_grouped_sync: false,
        })
    }

    pub fn open_path(
        path: impl AsRef<Path>,
        graph_admission: &GraphAdmission,
        accepted_episodes: impl IntoIterator<Item = AcceptedEpisodeOrder>,
        dream_admissions: impl IntoIterator<Item = DreamBeginAdmission>,
    ) -> Result<Self, OwnerSessionError> {
        let container = Container::open_read_only_as(path, FileKind::Reliquary)?;
        Self::open(
            &container,
            graph_admission,
            accepted_episodes,
            dream_admissions,
        )
    }

    /// Open and fully admit one current-format REL from durable owner evidence.
    ///
    /// Graph closure, accepted Episodes, and current Dream Begin populations are
    /// reconstructed inside owner-session. Callers cannot weaken replay by
    /// supplying an empty or partial admission set.
    pub fn open_path_current(path: impl AsRef<Path>) -> Result<Self, OwnerSessionError> {
        Self::open_path_for_owner(path, None)
    }

    pub fn open_path_for_owner(
        path: impl AsRef<Path>,
        expected: Option<[u8; 16]>,
    ) -> Result<Self, OwnerSessionError> {
        trace_full_replay("rel", || {
            let container = Container::open_read_only_for(path, FileKind::Reliquary, expected)?;
            Self::open_current(&container)
        })
    }

    pub(super) fn open_current(container: &Container) -> Result<Self, OwnerSessionError> {
        require_kind(container, FileKind::Reliquary)?;
        // This value conveys only the already-opened Container owner identity.
        // `open_common` reconstructs the actual Graph closure and Dream
        // populations from the durable semantic owners before admission.
        let owner_identity = GraphAdmission::for_changes(container.owner_id(), [], []);
        Self::open(container, &owner_identity, [], [])
    }

    pub(super) fn open_leased_current(container: &Container) -> Result<Self, OwnerSessionError> {
        let owner_identity = GraphAdmission::for_changes(container.owner_id(), [], []);
        Self::replay_current(container, &owner_identity, [], [], true)
    }

    /// Use a shared lease solely for the duration of a local read operation.
    pub fn with_scoped_read<T>(
        path: impl AsRef<Path>,
        read: impl FnOnce(&Self) -> T,
    ) -> Result<T, OwnerSessionError> {
        let (_lease, session, _) = super::checkpoint::open(path.as_ref(), false, None)?;
        Ok(read(&session))
    }

    pub fn with_protected_scoped_read<T>(
        path: impl AsRef<Path>,
        owner: ProtectedOwner,
        key: &ProtectionKey,
        read: impl FnOnce(&Self) -> T,
    ) -> Result<T, OwnerSessionError> {
        let (_lease, session, _) =
            super::checkpoint::open_protected(path.as_ref(), false, owner, key)?;
        Ok(read(&session))
    }

    pub fn open_protected_path(
        path: impl AsRef<Path>,
        owner: ProtectedOwner,
        key: &ProtectionKey,
    ) -> Result<Self, OwnerSessionError> {
        let (container, _) =
            Container::prepare_protected_checkpoint_open(path, false, owner, key)?.finish(None)?;
        Self::open_current(&container)
    }

    pub(super) fn bind_checkpoint_reader(
        &mut self,
        container: &Container,
    ) -> Result<(), OwnerSessionError> {
        self.container_path = canonical_container_path(container)?;
        self.writer_lease_proof = container.writer_lease_proof();
        self.archive.bind_read_lease(container)?;
        self.echo.bind_read_lease(container).map_err(echo_error)?;
        self.common.packed_vectors.bind_read_lease(container)?;
        self.common.memories.bind_checkpoint_reader(container)?;
        self.grouped_completion_reader = Some(container.leased_frame_reader()?);
        Ok(())
    }

    #[cfg(feature = "d02-observation")]
    pub(super) fn verification_history_generation(&self) -> [u8; 32] {
        self.history_generation
    }

    pub fn owner_id(&self) -> [u8; 16] {
        self.owner_id
    }

    pub fn scope(&self) -> OwnerScope {
        self.container_identity.scope.into()
    }

    pub fn archive_node(&self, conversation: &str, node: &str) -> Option<&Node> {
        self.archive.node(conversation, node)
    }
    pub fn archive_node_version(&self, conversation: &str, node: &str) -> Option<u64> {
        self.archive.node_archive_version(conversation, node)
    }

    pub fn imported_archive_source(
        &self,
        conversation: &str,
        node: &str,
    ) -> Result<Option<reliquary_archive::ImportedTurnReference<'_>>, OwnerSessionError> {
        Ok(self.archive.imported_turn_reference(conversation, node)?)
    }

    pub fn archive_branch(
        &self,
        conversation: &str,
        branch: &str,
    ) -> Option<&reliquary_archive::Branch> {
        self.archive.branch(conversation, branch)
    }
    pub fn retained_archive_publications(
        &self,
    ) -> &[reliquary_archive::RetainedArchivePublication] {
        self.archive.retained_publications()
    }

    pub fn project_revision_correlations(&self) -> &[reliquary_archive::ProjectCorrelation] {
        self.archive.project_correlations()
    }

    pub fn archive_version(&self) -> u64 {
        self.archive.archive_version()
    }
    /// Accepted Archive publications with their validated current physical bindings.
    pub fn archive_publication_bindings(&self) -> &[reliquary_archive::ArchivePublicationBinding] {
        self.archive.publication_bindings()
    }

    pub fn conversation_tombstone(
        &self,
        conversation: &str,
    ) -> Option<&reliquary_archive::ConversationTombstone> {
        self.archive.conversation_tombstone(conversation)
    }
    pub fn archive_source_removal_version(&self) -> u64 {
        self.archive.source_removal_version()
    }

    pub fn archive_source_removed(&self, conversation_id: &str, node_id: &str) -> bool {
        self.archive.source_removed(conversation_id, node_id)
    }

    pub fn archive_source_range_removed(
        &self,
        conversation_id: &str,
        start_node_id: &str,
        end_node_id: &str,
        archive_version: u64,
    ) -> bool {
        self.archive.source_range_removed_at(
            conversation_id,
            start_node_id,
            end_node_id,
            archive_version,
            self.archive_version(),
        )
    }

    pub fn copied_source_head(
        &self,
        namespace: &str,
        source_id: &str,
        conversation_id: &str,
        source_sha256: &[u8; 32],
    ) -> Result<Option<crate::model::CopiedSourceHead>, OwnerSessionError> {
        if self.native_import_receipt_digest(source_sha256).is_some() {
            let key = source_sha256
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>();
            let id = crate::records::import_id(self.owner_id(), &key);
            if !matches!(
                self.import_status(&id),
                Some(ImportEpochStatus::Completed { .. })
            ) {
                return Ok(None);
            }
        }
        Ok(self
            .archive
            .copied_source_head(namespace, source_id, conversation_id, source_sha256)?)
    }

    pub fn copied_source_head_is_current(
        &self,
        conversation_id: &str,
        head: &crate::model::CopiedSourceHead,
    ) -> bool {
        self.archive
            .copied_source_head_is_current(conversation_id, head)
    }

    /// Read currently eligible Echo evidence for one exact conversation/message source.
    pub fn echo_for_turn(
        &self,
        conversation: &str,
        message: &str,
    ) -> Result<Vec<reliquary_archive::EchoEvent>, OwnerSessionError> {
        if self.archive_source_removed(conversation, message) {
            return Ok(Vec::new());
        }
        self.echo
            .for_turn(conversation, message)
            .map_err(echo_error)
    }
    /// Read currently eligible Echo evidence for one conversation in deterministic order.
    pub fn echo_for_conversation(
        &self,
        conversation: &str,
    ) -> Result<Vec<reliquary_archive::EchoEvent>, OwnerSessionError> {
        let mut events = self
            .echo
            .for_conversation(conversation)
            .map_err(echo_error)?;
        events.retain(|event| !self.archive_source_removed(conversation, &event.message_id));
        Ok(events)
    }
    pub fn archive_source_attachments(
        &self,
        conversation: &str,
        node: &str,
    ) -> Result<Vec<reliquary_archive::SourceAttachment>, OwnerSessionError> {
        if self.archive_source_removed(conversation, node) {
            return Ok(Vec::new());
        }
        Ok(self.archive.files_for_source(conversation, node)?)
    }
    pub fn episode(&self, id: reliquary_archive::EpisodeId) -> Option<&reliquary_archive::Episode> {
        self.archive.episode(id)
    }
    pub fn rel_turn_count(&self) -> u64 {
        self.archive.rel_turn_count()
    }
    pub fn accepted_turn_sources(&self) -> Vec<reliquary_archive::AcceptedTurnSource> {
        self.archive.accepted_turn_sources()
    }
    pub fn freshness_record(
        &self,
        id: FreshnessMemoryId,
    ) -> Result<Option<FreshnessRecord>, OwnerSessionError> {
        self.freshness
            .record_at(id, u64::MAX)
            .map_err(OwnerSessionError::Record)
    }
    pub fn freshness_record_at(
        &self,
        id: FreshnessMemoryId,
        turn: u64,
    ) -> Result<Option<FreshnessRecord>, OwnerSessionError> {
        self.freshness
            .record_at(id, turn)
            .map_err(OwnerSessionError::Record)
    }
    pub fn freshness_record_through_turn(
        &self,
        id: FreshnessMemoryId,
        turn: u64,
    ) -> Result<Option<FreshnessRecord>, OwnerSessionError> {
        Ok(self
            .freshness
            .records_through_turn(turn)
            .map_err(OwnerSessionError::Record)?
            .get(&id)
            .copied())
    }
    pub fn retained_freshness_import(
        &self,
    ) -> Option<(
        &reliquary_freshness_store::RetainedFreshnessAuthority,
        &reliquary_freshness_store::HistoricalFreshnessSnapshot,
    )> {
        let authority = self.freshness.retained_import_authority()?;
        Some((
            authority,
            self.freshness.historical_snapshot(&authority.import_id)?,
        ))
    }

    pub fn freshness_policy(&self) -> reliquary_freshness_store::FreshnessPolicy {
        self.freshness.policy()
    }
    pub fn insomnia_work(&self, id: WorkEpisodeId) -> Option<&InsomniaWork> {
        self.insomnia.work(id)
    }
    pub fn insomnia_receipt(
        &self,
        id: WorkEpisodeId,
        attempt: u32,
    ) -> Option<&AcceptedCompletionState> {
        self.insomnia.receipt(id, attempt)
    }

    /// Commit one authenticated, same-owner grouped Insomnia completion.
    /// Candidate extraction and external-owner routing remain workflow-owned.

    pub fn import_status(&self, import_id: &str) -> Option<ImportEpochStatus> {
        self.imports.status(import_id)
    }
    /// Pin the active Archive generation and its validated matrix and row mapping.
    pub fn archive_vector_view(
        &self,
        profile_id: CompatibilityProfileId,
    ) -> Result<Option<ArchiveVectorView>, OwnerSessionError> {
        let Some(profile) = self.active_compatibility_profile(profile_id) else {
            return Ok(None);
        };
        let Some(generation) = self.generations.current_generation(profile_id) else {
            return Ok(None);
        };
        let (packed_id, fragments) = self
            .archive_vectors
            .row_mapping(generation.archive_vector_id)?;
        let source_removal_version = self.archive_source_removal_version();
        let eligible = if source_removal_version == 0 {
            None
        } else {
            Some(
                fragments
                    .iter()
                    .map(|id| {
                        let (fragment, _) = self
                            .archive
                            .fragment_vector_source(
                                reliquary_archive::FragmentId(id.0),
                                generation.source_archive_version,
                            )
                            .ok_or_else(|| {
                                OwnerSessionError::Record(
                                    "active Archive vector has no fragment at its source cut"
                                        .into(),
                                )
                            })?;
                        Ok(!self.archive_source_range_removed(
                            &fragment.conversation_id,
                            &fragment.start_node_id,
                            &fragment.end_node_id,
                            generation.source_archive_version,
                        ))
                    })
                    .collect::<Result<Box<[_]>, OwnerSessionError>>()?,
            )
        };
        Ok(Some(ArchiveVectorView {
            generation,
            dimensions: profile.dimensions as usize,
            fragments,
            eligible,
            source_removal_version,
            vectors: self.common.packed_vectors.view(packed_id)?,
        }))
    }

    pub fn archive_embedding_profiles(&self) -> Vec<CompatibilityProfile> {
        self.generations
            .current_generations()
            .filter_map(|g| {
                self.active_compatibility_profile(g.compatibility_profile_id)
                    .cloned()
            })
            .collect()
    }

    pub fn current_archive_vector_generations(&self) -> Vec<VectorGeneration> {
        let cut = self.archive_version();
        self.generations
            .current_generations()
            .filter(|generation| {
                generation.source_archive_version == cut
                    && self
                        .active_compatibility_profile(generation.compatibility_profile_id)
                        .is_some()
            })
            .collect()
    }

    pub fn archive_vector_infos(&self) -> Vec<ArchiveVectorInfo> {
        self.archive_vectors.infos()
    }
    pub fn has_active_archive_vectors(&self) -> bool {
        self.generations.current_generations().any(|generation| {
            self.active_compatibility_profile(generation.compatibility_profile_id)
                .is_some()
        })
    }
    pub fn vector_generation(&self, id: VectorGenerationId) -> Option<VectorGeneration> {
        self.generations.generation(id)
    }
    pub fn external_source_index(&self, namespace: &str) -> Option<&SourceState> {
        self.external_index.sources.get(namespace)
    }

    /// Read the latest reference-only host manifest admitted for this exact
    /// namespace and authorizing principal.
    pub fn external_reference_snapshot(
        &self,
        namespace: &str,
        principal: &str,
    ) -> Option<&ExternalReferenceSnapshotReceipt> {
        self.external_references.get(namespace, principal)
    }

    #[cfg(test)]
    pub(crate) fn inject_grouped_projection_failure(&mut self) {
        self.fail_after_grouped_sync = true;
    }
}

impl RelSession {
    /// Rehydrate the immutable turn range from the accepted Archive Episode.
    pub fn episode_turns(
        &self,
        id: reliquary_archive::EpisodeId,
    ) -> Result<Option<Vec<reliquary_archive::ResolvedTurn>>, OwnerSessionError> {
        if self.archive.episode(id).is_some_and(|episode| {
            self.archive.source_range_removed(
                &episode.conversation_id,
                &episode.start_node_id,
                &episode.end_node_id,
            )
        }) {
            return Ok(None);
        }
        self.archive
            .episode_turns(id)
            .map_err(|error| OwnerSessionError::Record(error.to_string()))
    }

    /// Rehydrate one accepted source turn from this owner's Archive.
    pub fn resolved_archive_turn(
        &self,
        conversation_id: &str,
        node_id: &str,
    ) -> Result<Option<reliquary_archive::ResolvedTurn>, OwnerSessionError> {
        if self.archive_source_removed(conversation_id, node_id) {
            return Err(reliquary_archive::ArchiveError::MissingContent.into());
        }
        self.archive
            .resolved_turn(conversation_id, node_id)
            .map_err(|error| OwnerSessionError::Record(error.to_string()))
    }

    pub fn prove_routed_user_memory(
        &self,
        destination: &PhyWriter,
        draft: &MemoryDraft,
        source_quote: &str,
        authority_quote: Option<&str>,
    ) -> Result<RoutedUserMemoryProof, OwnerSessionError> {
        // This constructor trusts Application to supply a semantically
        // validated candidate. It independently checks the owner-local
        // Archive identity, principal, quote and PHY privacy boundary.
        let source = draft.source_ref.as_ref().ok_or_else(|| {
            OwnerSessionError::Record("routed Memory lacks owner-qualified source proof".into())
        })?;
        let episode_id = reliquary_archive::EpisodeId(source.source_episode_id);
        let episode_turns = self.archive_evidence_episode(episode_id)?.ok_or_else(|| {
            OwnerSessionError::Record("routed Memory source Episode is unavailable".into())
        })?;
        let source_turn = episode_turns
            .iter()
            .find(|turn| turn.node_id == source.source_node_id)
            .ok_or_else(|| {
                OwnerSessionError::Record("routed Memory source turn is unavailable".into())
            })?;
        let expected_source_time_ns = if let Some(quote) = authority_quote {
            if !matches!(draft.authority_kind.as_str(), "adoption" | "retention")
                || quote.trim().is_empty()
            {
                return Err(OwnerSessionError::Record(
                    "invalid assistant authority quote".into(),
                ));
            }
            let (Some(conversation_id), Some(node_id)) = (
                source.content_source_conversation_id.as_deref(),
                source.content_source_node_id.as_deref(),
            ) else {
                return Err(OwnerSessionError::Record(
                    "adoption Memory lacks its assistant authority source".into(),
                ));
            };
            let authority_turn = self
                .archive_evidence_turn(conversation_id, node_id)?
                .ok_or_else(|| {
                    OwnerSessionError::Record(
                        "adoption assistant authority turn is unavailable".into(),
                    )
                })?;
            if authority_turn.role != "assistant"
                || authority_turn.timestamp_ns > source_turn.timestamp_ns
                || !authority_turn.content.contains(quote)
            {
                return Err(OwnerSessionError::Record(
                    "adoption authority source is not an earlier accepted assistant turn".into(),
                ));
            }
            authority_turn.timestamp_ns
        } else {
            if draft.authority_kind == "adoption"
                || source.content_source_conversation_id.is_some()
                || source.content_source_node_id.is_some()
            {
                return Err(OwnerSessionError::Record(
                    "routed Memory lacks its assistant authority quote".into(),
                ));
            }
            source_turn.timestamp_ns
        };
        let owner_hex: String = self
            .owner_id
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let destination_owner_id = destination.owner_id;
        let privacy_valid = draft.scope == "user"
            && draft.source_node_id.is_none()
            && draft.content_source_conversation_id.is_none()
            && draft.content_source_node_id.is_none()
            && draft.grounding_source_conversation_id.is_none()
            && draft.grounding_source_node_id.is_none()
            && draft.source_episode_id.is_none();
        if destination_owner_id == self.owner_id
            || source.owner_id != owner_hex
            || source.principal_id.as_deref().is_none_or(str::is_empty)
            || source.principal_id != source_turn.principal_id
            || source_turn.role != "user"
            || source_turn.principal_id.is_none()
            || draft.source_time_ns != Some(expected_source_time_ns)
            || source_quote.trim().is_empty()
            || !source_turn.content.contains(source_quote)
            || !privacy_valid
            || draft.mutation_id.trim().is_empty()
        {
            return Err(OwnerSessionError::Record(
                "routed Memory does not match authenticated user Archive evidence".into(),
            ));
        }
        Ok(RoutedUserMemoryProof {
            source_owner_id: self.owner_id,
            destination_owner_id,
            source_episode_id: episode_id.0,
            draft: draft.clone(),
        })
    }
}

fn echo_error(error: reliquary_archive::EchoError) -> OwnerSessionError {
    match error {
        reliquary_archive::EchoError::Container(error) => error.into(),
        error => OwnerSessionError::Record(error.to_string()),
    }
}
