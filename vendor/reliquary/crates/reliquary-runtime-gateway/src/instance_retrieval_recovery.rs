use super::*;

impl Instance {
    /// Recover an already host-confirmed exact manifest after Instance/process
    /// reconstruction. The host supplies the retained operation; callers cannot
    /// provide content or a consumption receipt.
    pub fn recover_agentic_memory_delivery(
        &self,
        turn: &MemoryRetrievalTurn,
        stable_id: &str,
        router: &CapabilityRouter,
    ) -> Result<bool, GatewayError> {
        self.recover_agentic_memory_delivery_with_authority(turn, stable_id, router, true)
    }

    pub fn recover_agentic_memory_delivery_with_authority(
        &self,
        turn: &MemoryRetrievalTurn,
        stable_id: &str,
        router: &CapabilityRouter,
        can_record_rel: bool,
    ) -> Result<bool, GatewayError> {
        validate_turn_binding(self, turn, turn.owner, &turn.turn_id)?;
        if turn.mode != RetrievalMode::Deliver {
            return Err(GatewayError::InvalidPreparedRetrieval);
        }
        let _delivery = turn
            .delivery
            .try_lock()
            .map_err(|_| GatewayError::HostStatusUnknown)?;
        let owner = turn.owner;
        if turn.phy.is_none() {
            self.with_rel_writer(owner, |_| ())?;
        }
        {
            let state = turn
                .state
                .lock()
                .map_err(|_| GatewayError::RegistryPoisoned)?;
            if state
                .pending_use_id
                .as_deref()
                .is_some_and(|pending| pending != stable_id)
            {
                return Err(GatewayError::InvalidPreparedRetrieval);
            }
        }
        crate::host_memory_delivery::require_delivery_contract(router, self.gateway_binding())?;
        {
            let mut state = turn
                .state
                .lock()
                .map_err(|_| GatewayError::RegistryPoisoned)?;
            state.handoff_checked |= state.pending_use_id.is_some();
        }
        let status = router
            .adapter()
            .memory_delivery_status(stable_id)
            .map_err(GatewayError::HostAdapter)?;
        validate_turn_binding(self, turn, owner, &turn.turn_id)?;
        let operation = match status {
            MemoryDeliveryStatus::Confirmed(operation) => operation,
            MemoryDeliveryStatus::Rejected => {
                let mut state = turn
                    .state
                    .lock()
                    .map_err(|_| GatewayError::RegistryPoisoned)?;
                if state.pending_use_id.as_deref() == Some(stable_id) {
                    if state.consumption_confirmed {
                        return Err(GatewayError::HostStatusUnknown);
                    }
                    state.pending_use_id = None;
                    state.pending_profile = None;
                    state.handoff_checked = false;
                    state.generation = state.generation.saturating_add(1);
                }
                return Err(GatewayError::InvalidHandoffReceipt);
            }
            _ => return Err(GatewayError::HostStatusUnknown),
        };
        let actual_digest: [u8; 32] = Sha256::digest(&operation.payload).into();
        if operation.stable_id != stable_id || actual_digest != operation.payload_digest {
            return Err(GatewayError::InvalidHandoffReceipt);
        }
        let manifest: DeliveryManifest = serde_json::from_slice(&operation.payload)
            .map_err(|_| GatewayError::InvalidHandoffReceipt)?;
        if serde_json::to_vec(&manifest).map_err(|_| GatewayError::InvalidHandoffReceipt)?
            != operation.payload
            || manifest.principal != self.principal.as_ref()
            || manifest.owner_id != hex(&owner.as_bytes())
            || manifest.turn_id != turn.turn_id
            || manifest.turn_id.trim().is_empty()
            || (manifest.temporal_filter.is_some() && manifest.query.is_none())
            || stable_memory_use_id(
                owner,
                &manifest.principal,
                &manifest.turn_id,
                operation.payload_digest,
            ) != stable_id
        {
            return Err(GatewayError::InvalidHandoffReceipt);
        }
        let use_id = stable_id.to_owned();
        let phy = turn.phy.as_ref();
        let phy_owner = phy.map(|binding| binding.owner().as_bytes());
        let phy_owner_text = phy_owner.as_ref().map(|owner| hex(owner));
        let dependencies = turn
            .dependency_owners()
            .map(|id| (hex(&id.as_bytes()), id))
            .collect::<BTreeMap<_, _>>();
        let dependency_ids = dependencies
            .values()
            .map(|id| id.as_bytes())
            .collect::<BTreeSet<_>>();
        let is_phy_memory =
            |memory: &ManifestMemory| phy_owner_text.as_ref() == Some(&memory.owner_id);
        if manifest.phy_generation != phy.map(scoped::PhyRecallBinding::history_generation)
            || manifest.phy_owner_id != phy_owner_text
            || (phy.is_none() && (!manifest.ranked.is_empty() || manifest.phy_graph.is_some()))
            || manifest.memories.iter().any(|memory| {
                !is_phy_memory(memory)
                    && !dependencies.contains_key(&memory.owner_id)
                    && (turn.mount.is_none() || memory.owner_id != manifest.owner_id)
            })
            || manifest
                .dependency_graphs
                .keys()
                .any(|owner| !dependencies.contains_key(owner))
        {
            return Err(GatewayError::InvalidHandoffReceipt);
        }
        let ids = manifest
            .memories
            .iter()
            .map(|memory| {
                let id = parse_memory_id(&memory.memory_id)?;
                Ok(if is_phy_memory(memory) {
                    scoped::phy_memory_key(
                        phy_owner.ok_or(GatewayError::InvalidHandoffReceipt)?,
                        id,
                    )
                } else if let Some(owner) = dependencies.get(&memory.owner_id) {
                    scoped::dependency_memory_key(owner.as_bytes(), id)
                } else {
                    id
                })
            })
            .collect::<Result<Vec<_>, GatewayError>>()?;
        let observation_ids = manifest
            .observations
            .iter()
            .filter_map(|claim| match claim.citation.source {
                ObservationSource::Observation(id) => Some((claim.citation.owner_id, id)),
                ObservationSource::Memory(_) => None,
            })
            .collect::<BTreeSet<_>>();
        if (manifest.memories.is_empty() && manifest.observations.is_empty())
            || ids.iter().copied().collect::<BTreeSet<_>>().len() != ids.len()
            || manifest.observations.len() > MAX_AGENTIC_OBSERVATIONS
            || observation_ids.len() != manifest.observations.len()
            || manifest
                .selected_observations
                .windows(2)
                .any(|pair| pair[0] >= pair[1])
            || manifest.observations.iter().any(|claim| {
                manifest
                    .selected_observations
                    .binary_search(&claim.citation)
                    .is_ok()
            })
            || manifest
                .selected_observations
                .iter()
                .chain(manifest.observations.iter().map(|claim| &claim.citation))
                .any(|cite| {
                    if Some(cite.owner_id) == phy_owner {
                        Some(cite.history_generation) != manifest.phy_generation
                            || !matches!(cite.source, ObservationSource::Observation(_))
                    } else if dependency_ids.contains(&cite.owner_id) {
                        !matches!(cite.source, ObservationSource::Observation(_))
                    } else {
                        turn.mount.is_none() || cite.owner_id != owner.as_bytes()
                    }
                })
        {
            return Err(GatewayError::InvalidHandoffReceipt);
        }
        let rel_memories = manifest
            .memories
            .iter()
            .zip(&ids)
            .filter(|(memory, _)| memory.owner_id == manifest.owner_id && !is_phy_memory(memory))
            .collect::<Vec<_>>();
        let rel_observations = manifest
            .observations
            .iter()
            .filter(|claim| {
                claim.citation.owner_id == owner.as_bytes()
                    && Some(claim.citation.owner_id) != phy_owner
            })
            .collect::<Vec<_>>();
        let mut sources = rel_memories
            .iter()
            .map(|(_, id)| FreshnessMemoryId(id.0))
            .collect::<Vec<_>>();
        sources.sort_unstable();
        if phy.is_some() {
            if manifest.ranked.len() != ids.len() + observation_ids.len()
                || manifest.ranked.len() > MAX_AGENTIC_OBSERVATIONS
                || !valid_ranked_manifest(&manifest)
            {
                return Err(GatewayError::InvalidHandoffReceipt);
            }
            self.revalidate_recovered_phy(
                turn,
                &manifest,
                manifest
                    .memories
                    .iter()
                    .filter(|memory| is_phy_memory(memory)),
            )?;
            if !dependencies.is_empty() {
                let graphs = manifest
                    .dependency_graphs
                    .iter()
                    .map(|(id, version)| (dependencies[id], *version))
                    .collect();
                let memories = manifest
                    .memories
                    .iter()
                    .filter(|row| dependencies.contains_key(&row.owner_id))
                    .map(|row| RetrievalMemoryReference {
                        owner_id: row.owner_id.clone(),
                        memory_id: row.memory_id.clone(),
                        revision: row.revision,
                        body_id: row.body_id.clone(),
                    })
                    .collect::<Vec<_>>();
                let observations = manifest
                    .observations
                    .iter()
                    .map(|observation| observation.citation)
                    .filter(|citation| dependency_ids.contains(&citation.owner_id))
                    .collect::<Vec<_>>();
                self.check_dependency_selection(turn, &graphs, &memories, &observations)?;
            }
        }
        if !sources.is_empty() && !can_record_rel {
            return Err(GatewayError::UnauthorizedRel {
                principal: self.principal.to_string(),
                owner,
            });
        }
        // Validate the retained frontier before publishing any receipt.
        for id in manifest.selected_ids.iter().chain(&manifest.searched_ids) {
            parse_memory_id(id)?;
        }
        if let Some(query) = &manifest.query {
            RetrievalTurn::default()
                .begin_query_with_filter(query, manifest.temporal_filter)
                .map_err(|_| GatewayError::InvalidHandoffReceipt)?;
        }
        let check_rel = |rel: &RelSession| -> Result<bool, GatewayError> {
            validate_turn_binding(self, turn, owner, &turn.turn_id)?;
            if let Some(existing) = rel.accepted_external_use(&use_id) {
                if existing.accepted_turn != manifest.accepted_turn || existing.sources != sources {
                    return Err(GatewayError::InvalidHandoffReceipt);
                }
                return Ok(false);
            }
            let observation_cut = ObservationReadCut::capture(rel);
            if manifest
                .selected_observations
                .iter()
                .filter(|cite| {
                    cite.owner_id == owner.as_bytes() && Some(cite.owner_id) != phy_owner
                })
                .any(|cite| !observation_cut.contains(cite))
            {
                return Err(GatewayError::InvalidHandoffReceipt);
            }
            for &claim in &rel_observations {
                let ObservationSource::Observation(id) = claim.citation.source else {
                    return Err(GatewayError::InvalidHandoffReceipt);
                };
                if !rel.observation_revision_source_eligible(id, claim.citation.revision) {
                    return Err(GatewayError::StaleRetrieval);
                }
                let exact = rel
                    .observation_revision(id, claim.citation.revision)
                    .is_some_and(|row| ObservationClaim::from(row.revision) == *claim);
                if !exact {
                    return Err(GatewayError::StaleRetrieval);
                }
            }
            for &(memory, id) in &rel_memories {
                if !rel.memory_revision_source_eligible(*id, memory.revision) {
                    return Err(GatewayError::StaleRetrieval);
                }
                let exact = rel.memory_history(*id)?.is_some_and(|history| {
                    history.revisions.iter().any(|revision| {
                        revision.record.revision == memory.revision
                            && hex(&revision.record.body_id.0) == memory.body_id
                            && matches!(&revision.payload, reliquary_owner_session::model::PayloadState::Available(body) if body.title == memory.title && body.content == memory.content)
                    })
                });
                if !exact {
                    return Err(GatewayError::StaleRetrieval);
                }
            }
            Ok(true)
        };
        let recorded = if !sources.is_empty() {
            self.with_rel_writer(owner, |writer| -> Result<bool, GatewayError> {
                if !check_rel(writer.read_session())? {
                    return Ok(false);
                }
                Ok(writer.record_external_accepted_use(
                    &use_id,
                    sources.clone(),
                    manifest.accepted_turn,
                    FreshnessEventProof {
                        graph_version: manifest.graph_version,
                        community_generation: manifest.community_generation,
                        community_graph_version: manifest.community_graph_version,
                    },
                )?)
            })??
        } else {
            if turn.mount.is_some() {
                self.with_reliquary(owner, check_rel)??;
            }
            false
        };
        self.restore_selected_turn(turn, &manifest, &ids, &use_id)?;
        Ok(recorded)
    }

    fn restore_selected_turn(
        &self,
        turn: &MemoryRetrievalTurn,
        manifest: &DeliveryManifest,
        ids: &[MemoryId],
        use_id: &str,
    ) -> Result<(), GatewayError> {
        validate_turn_binding(self, turn, turn.owner, &turn.turn_id)?;
        if manifest.owner_id != hex(&turn.owner.as_bytes()) || manifest.turn_id != turn.turn_id {
            return Err(GatewayError::InvalidPreparedRetrieval);
        }
        let mut entry = turn
            .state
            .lock()
            .map_err(|_| GatewayError::RegistryPoisoned)?;
        let is_empty = entry.turn.query().is_none()
            && entry.turn.searched().is_empty()
            && entry.turn.selected().is_empty();
        let (old_query, old_searched, old_selected) = (
            entry.turn.query().map(str::to_owned),
            entry.turn.searched().iter().copied().collect::<Vec<_>>(),
            entry.turn.selected().iter().copied().collect::<Vec<_>>(),
        );
        let restore_manifest_frontier = is_empty || entry.pending_use_id.as_deref() == Some(use_id);
        if entry
            .pending_use_id
            .as_deref()
            .is_some_and(|pending| pending != use_id)
        {
            return Err(GatewayError::InvalidPreparedRetrieval);
        }
        let selected = manifest
            .selected_ids
            .iter()
            .map(|id| parse_memory_id(id))
            .collect::<Result<Vec<_>, _>>()?;
        let searched = manifest
            .searched_ids
            .iter()
            .map(|id| parse_memory_id(id))
            .collect::<Result<Vec<_>, _>>()?;
        let observation_ids = manifest
            .observations
            .iter()
            .map(|claim| observation_retrieval_id(&claim.citation))
            .collect::<Vec<_>>();
        let selected = old_selected
            .into_iter()
            .chain(selected)
            .chain(ids.iter().copied())
            .chain(observation_ids.iter().copied())
            .collect::<BTreeSet<_>>();
        let mut state = RetrievalTurn::default();
        state.record_evaluated(selected.iter().copied());
        state
            .confirm_selected(selected.iter().copied())
            .map_err(|reason| GatewayError::Retrieval(reason.into()))?;
        let (query, filter) = if restore_manifest_frontier {
            (manifest.query.as_deref(), manifest.temporal_filter)
        } else {
            (old_query.as_deref(), entry.turn.temporal_filter())
        };
        if let Some(query) = query {
            state
                .begin_query_with_filter(query, filter)
                .map_err(|reason| GatewayError::Retrieval(reason.into()))?;
        }
        if restore_manifest_frontier {
            state.record_evaluated(searched);
            state.record_evaluated(ids.iter().chain(&observation_ids).copied());
        } else {
            // Preserve the current query frontier exactly. The recovered
            // delivery remains selected, but its old declines cannot leak in.
            state.record_evaluated(old_searched);
        }
        if entry.pending_use_id.as_deref() == Some(use_id) {
            entry.profile = entry.pending_profile;
        }
        entry.turn = state;
        entry
            .provided_observations
            .extend(manifest.selected_observations.iter().copied());
        entry
            .provided_observations
            .extend(manifest.observations.iter().map(|claim| claim.citation));
        entry.generation = entry.generation.saturating_add(1);
        entry.pending_use_id = None;
        entry.pending_profile = None;
        entry.handoff_checked = false;
        entry.consumption_confirmed = false;
        Ok(())
    }
}

fn valid_ranked_manifest(manifest: &DeliveryManifest) -> bool {
    let mut memories = manifest
        .memories
        .iter()
        .map(|memory| RetrievalMemoryReference {
            owner_id: memory.owner_id.clone(),
            memory_id: memory.memory_id.clone(),
            revision: memory.revision,
            body_id: memory.body_id.clone(),
        })
        .collect::<BTreeSet<_>>();
    let mut observations = manifest
        .observations
        .iter()
        .map(|claim| claim.citation)
        .collect::<BTreeSet<_>>();
    manifest.ranked.iter().all(|hit| match hit {
        RetrievalRankedHit::Memory { reference } => memories.remove(reference),
        RetrievalRankedHit::Observation { citation } => observations.remove(citation),
    }) && memories.is_empty()
        && observations.is_empty()
}
