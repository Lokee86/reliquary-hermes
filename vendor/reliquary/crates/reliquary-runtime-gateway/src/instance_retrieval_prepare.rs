use super::*;

impl Instance {
    /// Start the established trusted-delivery controller.
    pub fn begin_memory_retrieval_turn(
        &self,
        owner: OwnerId,
        turn_id: &str,
    ) -> Result<MemoryRetrievalTurn, GatewayError> {
        self.begin_memory_retrieval(owner, turn_id, RetrievalMode::Deliver)
    }

    pub fn begin_memory_retrieval(
        &self,
        owner: OwnerId,
        turn_id: &str,
        mode: RetrievalMode,
    ) -> Result<MemoryRetrievalTurn, GatewayError> {
        self.begin_bound_memory_retrieval(Some(owner), None, turn_id, mode)
    }

    pub(super) fn begin_bound_memory_retrieval(
        &self,
        rel: Option<OwnerId>,
        phy: Option<scoped::PhyRecallBinding>,
        turn_id: &str,
        mode: RetrievalMode,
    ) -> Result<MemoryRetrievalTurn, GatewayError> {
        validate_turn_id(turn_id)?;
        self.ensure_credential_active()?;
        let mount = rel
            .map(|owner| {
                self.authorize_rel_access(owner)?;
                RelMount::capture(self, owner)
            })
            .transpose()?;
        let owner = rel
            .or_else(|| phy.as_ref().map(scoped::PhyRecallBinding::owner))
            .ok_or(GatewayError::InvalidPreparedRetrieval)?;
        let turn = MemoryRetrievalTurn {
            instance_id: self.instance_id,
            principal: self.principal.to_string(),
            owner,
            turn_id: turn_id.to_owned(),
            controller_id: Uuid::new_v4(),
            state: Mutex::new(TurnState {
                turn: RetrievalTurn::default(),
                generation: 0,
                provided_observations: BTreeSet::new(),
                pending_use_id: None,
                pending_profile: None,
                handoff_checked: false,
                consumption_confirmed: false,
                profile: None,
            }),
            mount,
            phy,
            dependencies: None,
            mode,
            delivery: Mutex::new(()),
        };
        self.validate_memory_retrieval(&turn)?;
        Ok(turn)
    }

    /// Confirm the exact Observation revisions disclosed by an inspecting host.
    /// This advances turn-local recall state without publishing accepted Memory use.
    pub fn accept_inspected_observations(
        &self,
        turn: &MemoryRetrievalTurn,
        observation_version: u64,
        citations: &[ObservationCitation],
    ) -> Result<(), GatewayError> {
        if turn.mode != RetrievalMode::Inspect
            || turn.phy.is_some()
            || citations.len() > MAX_AGENTIC_OBSERVATIONS
        {
            return Err(GatewayError::InvalidPreparedRetrieval);
        }
        let _delivery = turn
            .delivery
            .try_lock()
            .map_err(|_| GatewayError::HostStatusUnknown)?;
        let mut state = turn
            .state
            .lock()
            .map_err(|_| GatewayError::RegistryPoisoned)?;
        validate_turn_binding(self, turn, turn.owner, &turn.turn_id)?;
        self.with_reliquary(turn.owner, |rel| {
            let current = ObservationReadCut::capture(rel);
            if current.publication != observation_version
                || citations.iter().any(|cite| {
                    !current.contains(cite) || rel.observation_citation_text(cite).is_err()
                })
            {
                return Err(GatewayError::StaleRetrieval);
            }
            Ok(())
        })??;
        self.ensure_credential_active()?;
        state
            .provided_observations
            .extend(citations.iter().copied());
        state.generation = state.generation.saturating_add(1);
        Ok(())
    }

    pub fn prepare_agentic_memory_delivery(
        &self,
        turn: &MemoryRetrievalTurn,
        route: &MemoryRetrievalRoute,
        action: RetrievalAction,
        profile: Option<CompatibilityProfileId>,
        query_vector: Option<&[f32]>,
    ) -> Result<RetrievalOutcome, GatewayError> {
        if turn.mode != RetrievalMode::Deliver {
            return Err(GatewayError::InvalidPreparedRetrieval);
        }
        self.evaluate_agentic_memory(turn, route, action, || {
            Ok(profile.zip(query_vector.map(<[f32]>::to_vec)))
        })
    }

    /// Evaluate either immutable session mode. Query embedding happens inside
    /// the same generation check as decision evaluation so cancel covers both.
    pub fn evaluate_agentic_memory(
        &self,
        turn: &MemoryRetrievalTurn,
        route: &MemoryRetrievalRoute,
        action: RetrievalAction,
        embed_query: impl FnOnce() -> Result<Option<(CompatibilityProfileId, Vec<f32>)>, GatewayError>,
    ) -> Result<RetrievalOutcome, GatewayError> {
        self.evaluate_agentic_memory_with_filter(turn, route, action, None, embed_query)
    }

    pub fn evaluate_agentic_memory_with_filter(
        &self,
        turn: &MemoryRetrievalTurn,
        route: &MemoryRetrievalRoute,
        action: RetrievalAction,
        query_filter: Option<TemporalFilter>,
        embed_query: impl FnOnce() -> Result<Option<(CompatibilityProfileId, Vec<f32>)>, GatewayError>,
    ) -> Result<RetrievalOutcome, GatewayError> {
        self.evaluate_agentic_memory_with_policy(
            turn,
            route,
            action,
            query_filter,
            Default::default(),
            embed_query,
        )
    }

    pub fn evaluate_agentic_memory_with_policy(
        &self,
        turn: &MemoryRetrievalTurn,
        route: &MemoryRetrievalRoute,
        action: RetrievalAction,
        query_filter: Option<TemporalFilter>,
        policy: reliquary_application::RetrievalConfig,
        embed_query: impl FnOnce() -> Result<Option<(CompatibilityProfileId, Vec<f32>)>, GatewayError>,
    ) -> Result<RetrievalOutcome, GatewayError> {
        self.evaluate_agentic_memory_with_scope_policy(
            turn,
            route,
            action,
            query_filter,
            policy,
            || {
                embed_query().map(|embedding| {
                    embedding.map(|(profile, vector)| MemoryQueryEmbedding {
                        rel_profile: Some(profile),
                        phy_profile: Some(profile),
                        dependencies: BTreeMap::new(),
                        vector,
                    })
                })
            },
        )
    }

    pub fn evaluate_agentic_memory_with_scope_policy(
        &self,
        turn: &MemoryRetrievalTurn,
        route: &MemoryRetrievalRoute,
        action: RetrievalAction,
        query_filter: Option<TemporalFilter>,
        policy: reliquary_application::RetrievalConfig,
        embed_query: impl FnOnce() -> Result<Option<MemoryQueryEmbedding>, GatewayError>,
    ) -> Result<RetrievalOutcome, GatewayError> {
        if query_filter.is_some_and(|filter| {
            !matches!(&action, RetrievalAction::Query(_))
                || filter.start_ns >= filter.end_exclusive_ns
        }) {
            return Err(GatewayError::InvalidPreparedRetrieval);
        }
        let owner = turn.owner;
        let turn_id = turn.turn_id.as_str();
        validate_turn_binding(self, turn, owner, turn_id)?;
        let (prior, generation, prior_profile, provided_observations) = {
            let state = turn
                .state
                .lock()
                .map_err(|_| GatewayError::RegistryPoisoned)?;
            if state.pending_use_id.is_some() {
                return Err(GatewayError::HostStatusUnknown);
            }
            (
                state.turn.clone(),
                state.generation,
                state.profile,
                state.provided_observations.clone(),
            )
        };
        let (profile, phy_profile, dependency_profiles, query_vector) = match &action {
            RetrievalAction::Query(_) => match embed_query()? {
                Some(embedding) => (
                    embedding.rel_profile,
                    embedding.phy_profile,
                    embedding.dependencies,
                    Some(embedding.vector),
                ),
                None => (None, None, BTreeMap::new(), None),
            },
            _ => (prior_profile, None, BTreeMap::new(), None),
        };
        validate_turn_binding(self, turn, owner, turn_id)?;
        let include_vectors = query_vector.is_some();
        let authorized_route = AuthorizedDecision {
            instance: self,
            turn,
            generation,
            endpoint: route.0.as_ref(),
            current_cut: None,
        };
        let dependency_graphs;
        let (evaluation, preview, snapshot, removal_cut, phy_memories, phy_graph) =
            if turn.phy.is_some() {
                let traverse = matches!(action, RetrievalAction::Traverse(_));
                let captured = self.capture_scoped_recall(
                    turn,
                    (profile, phy_profile),
                    &dependency_profiles,
                    include_vectors,
                    &provided_observations,
                    traverse,
                )?;
                let available_vector = query_vector
                    .as_deref()
                    .filter(|_| captured.profile_has_vectors());
                let check_cut = || {
                    let current = self.capture_scoped_recall(
                        turn,
                        (profile, phy_profile),
                        &dependency_profiles,
                        include_vectors,
                        &provided_observations,
                        traverse,
                    )?;
                    (captured == current)
                        .then_some(())
                        .ok_or(GatewayError::StaleRetrieval)
                };
                let scoped_route = AuthorizedDecision {
                    current_cut: Some(&check_cut),
                    ..authorized_route
                };
                let evaluated = captured.evaluate(
                    &scoped_route,
                    &prior,
                    action,
                    available_vector,
                    query_filter,
                    policy,
                    turn.is_availability_probe(),
                );
                scoped_route.check()?;
                let evaluated = evaluated?;
                dependency_graphs = evaluated.dependency_graphs;
                let phy_graph = if traverse {
                    evaluated
                        .preview
                        .phy_cut
                        .as_ref()
                        .map(|cut| cut.graph_version)
                } else {
                    None
                };
                (
                    evaluated.evaluation,
                    evaluated.preview,
                    evaluated.rel_memory,
                    evaluated.removal_cut,
                    evaluated.phy_memories,
                    phy_graph,
                )
            } else {
                dependency_graphs = BTreeMap::new();
                let (snapshot, removal_cut, observation_cut, mut observation_candidates) =
                    self.with_reliquary(owner, |rel| -> Result<_, GatewayError> {
                        let candidates = if matches!(action, RetrievalAction::Traverse(_)) {
                            Default::default()
                        } else {
                            observation_retrieval_candidates(
                                rel,
                                profile.filter(|_| include_vectors),
                                &provided_observations,
                            )?
                        };
                        Ok((
                            capture_memory_snapshot(rel, profile, include_vectors)?,
                            rel.archive_source_removal_version(),
                            ObservationReadCut::capture(rel),
                            candidates,
                        ))
                    })??;
                if query_vector.is_some()
                    && snapshot.vectors.is_empty()
                    && observation_candidates
                        .values()
                        .all(|row| row.input.candidate.vector.is_none())
                {
                    return Err(GatewayError::RetrievalUnavailable(
                        "no current Memory vectors for the embedding profile",
                    ));
                }
                let observation_inputs = observation_candidates
                    .values()
                    .map(|row| row.input.clone())
                    .collect::<Vec<_>>();
                let evaluation = evaluate_snapshot_retrieval_with_observations(
                    &authorized_route,
                    &prior,
                    &snapshot,
                    action,
                    query_vector.as_deref(),
                    query_filter,
                    &observation_inputs,
                );
                authorized_route.check()?;
                let mut evaluation = evaluation.map_err(GatewayError::Retrieval)?;
                self.with_reliquary(owner, |rel| {
                    let current = capture_memory_snapshot(rel, profile, include_vectors).map_err(
                        |error| match error {
                            GatewayError::RetrievalUnavailable(_) => GatewayError::StaleRetrieval,
                            other => other,
                        },
                    )?;
                    let current_cut = ObservationReadCut::capture(rel);
                    if snapshot != current
                        || rel.archive_source_removal_version() != removal_cut
                        || (current_cut.publication.max(observation_cut.publication) > 0
                            && observation_cut != current_cut)
                    {
                        return Err(GatewayError::StaleRetrieval);
                    }
                    Ok(())
                })??;
                let mut observations = Vec::new();
                let terms = reliquary_application::lexical_terms(
                    evaluation.next.query().unwrap_or_default(),
                );
                evaluation.memories.retain(|row| {
                    if let Some(candidate) = observation_candidates.remove(&row.id) {
                        let mut result = candidate.result;
                        result.lexical_score =
                            reliquary_application::lexical_score(&result.claim.proposition, &terms);
                        observations.push(result);
                        false
                    } else {
                        true
                    }
                });
                evaluation
                    .already_provided
                    .retain(|id| !observation_candidates.contains_key(id));
                let preview = RetrievalPreview::from_evaluation(
                    &snapshot,
                    profile,
                    &evaluation,
                    observation_cut.publication,
                    observations,
                )?;
                (evaluation, preview, snapshot, removal_cut, Vec::new(), None)
            };
        let _delivery = turn
            .delivery
            .try_lock()
            .map_err(|_| GatewayError::HostStatusUnknown)?;
        let mut state = turn
            .state
            .lock()
            .map_err(|_| GatewayError::RegistryPoisoned)?;
        validate_turn_binding(self, turn, owner, turn_id)?;
        if state.generation != generation || state.pending_use_id.is_some() {
            return Err(GatewayError::StaleRetrieval);
        }
        if turn.mode == RetrievalMode::Inspect
            || (evaluation.memories.is_empty() && preview.observations.is_empty())
        {
            state.turn = evaluation.next;
            state.profile = profile;
            state.generation = state.generation.saturating_add(1);
            return Ok(RetrievalOutcome {
                prepared: None,
                preview: Some(preview),
                already_provided: evaluation.already_provided,
                anchors: evaluation.anchors,
            });
        }
        let phy_generation = turn
            .phy
            .as_ref()
            .map(scoped::PhyRecallBinding::history_generation);
        let payload = serde_json::to_vec(&DeliveryPayload {
            principal: &self.principal,
            owner_id: hex(&owner.as_bytes()),
            turn_id,
            accepted_turn: snapshot.rel_turn,
            graph_version: snapshot.graph_version,
            community_generation: snapshot.community.as_ref().map(|c| c.generation),
            community_graph_version: snapshot.community.as_ref().map(|c| c.graph_version),
            query: evaluation.next.query(),
            temporal_filter: evaluation.next.temporal_filter(),
            searched_ids: evaluation
                .next
                .searched()
                .iter()
                .map(|id| hex(&id.0))
                .collect(),
            selected_ids: evaluation
                .next
                .selected()
                .iter()
                .map(|id| hex(&id.0))
                .collect(),
            memories: evaluation
                .memories
                .iter()
                .enumerate()
                .map(|(index, memory)| {
                    let exact = turn.phy.as_ref().map(|_| &preview.memories[index]);
                    DeliveredMemory {
                        owner_id: exact
                            .map_or_else(|| hex(&owner.as_bytes()), |row| row.owner_id.clone()),
                        memory_id: exact
                            .map_or_else(|| hex(&memory.id.0), |row| row.memory_id.clone()),
                        revision: memory.revision,
                        body_id: exact
                            .map_or_else(|| hex(&memory.body_id.0), |row| row.body_id.clone()),
                        title: &memory.body.title,
                        content: &memory.body.content,
                    }
                })
                .collect(),
            selected_observations: provided_observations.into_iter().collect(),
            observations: preview.observations.iter().map(|hit| &hit.claim).collect(),
            phy_generation,
            phy_graph,
            phy_owner_id: turn
                .phy
                .as_ref()
                .map(|binding| hex(&binding.owner().as_bytes())),
            dependency_graphs: dependency_graphs
                .iter()
                .map(|(id, &version)| (hex(&id.as_bytes()), version))
                .collect(),
            ranked: preview.ranked.clone(),
        })
        .map_err(|error| GatewayError::Retrieval(error.to_string()))?;
        let digest: [u8; 32] = Sha256::digest(&payload).into();
        let use_id = stable_memory_use_id(owner, &self.principal, turn_id, digest);
        let body_bindings = evaluation
            .memories
            .iter()
            .enumerate()
            .filter(|(index, _)| {
                turn.mount.is_some()
                    && (turn.phy.is_none()
                        || preview.memories[*index].owner_id == hex(&owner.as_bytes()))
            })
            .map(|(_, m)| (m.id, m.revision, m.body_id))
            .collect();
        state.pending_use_id = Some(use_id.clone());
        state.pending_profile = profile;
        state.handoff_checked = false;
        state.consumption_confirmed = false;
        let anchors = evaluation.anchors.clone();
        Ok(RetrievalOutcome {
            already_provided: BTreeSet::new(),
            anchors,
            preview: None,
            prepared: Some(PreparedMemoryDelivery {
                instance_id: self.instance_id,
                principal: self.principal.to_string(),
                owner,
                turn_id: turn_id.to_owned(),
                controller_id: turn.controller_id,
                generation,
                use_id,
                digest,
                payload,
                evaluation,
                preview,
                profile,
                proof: FreshnessEventProof {
                    graph_version: snapshot.graph_version,
                    community_generation: snapshot.community.as_ref().map(|c| c.generation),
                    community_graph_version: snapshot.community.as_ref().map(|c| c.graph_version),
                },
                accepted_turn: snapshot.rel_turn,
                body_bindings,
                removal_cut,
                phy_generation,
                phy_graph,
                phy_memories,
                dependency_graphs,
            }),
        })
    }

    pub fn preview_agentic_memory_delivery(
        &self,
        turn: &MemoryRetrievalTurn,
        prepared: &PreparedMemoryDelivery,
    ) -> Result<RetrievalPreview, GatewayError> {
        self.validate_pending(turn, prepared)?;
        self.revalidate_before_handoff(turn, prepared)?;
        self.validate_pending(turn, prepared)?;
        Ok(prepared.preview.clone())
    }

    /// Cancel unaccepted evaluation or discard a preparation before host I/O.
    pub fn cancel_memory_retrieval(&self, turn: &MemoryRetrievalTurn) -> Result<(), GatewayError> {
        validate_turn_binding(self, turn, turn.owner, &turn.turn_id)?;
        let _delivery = turn
            .delivery
            .try_lock()
            .map_err(|_| GatewayError::HostStatusUnknown)?;
        let mut state = turn
            .state
            .lock()
            .map_err(|_| GatewayError::RegistryPoisoned)?;
        if state.pending_use_id.is_some() && state.handoff_checked {
            return Err(GatewayError::HostStatusUnknown);
        }
        state.pending_use_id = None;
        state.pending_profile = None;
        state.generation = state.generation.saturating_add(1);
        Ok(())
    }
}

struct AuthorizedDecision<'a> {
    instance: &'a Instance,
    turn: &'a MemoryRetrievalTurn,
    generation: u64,
    endpoint: &'a dyn DecisionEndpoint,
    current_cut: Option<&'a (dyn Fn() -> Result<(), GatewayError> + Send + Sync)>,
}

impl AuthorizedDecision<'_> {
    fn check(&self) -> Result<(), GatewayError> {
        validate_turn_binding(
            self.instance,
            self.turn,
            self.turn.owner,
            &self.turn.turn_id,
        )?;
        let state = self
            .turn
            .state
            .lock()
            .map_err(|_| GatewayError::RegistryPoisoned)?;
        if state.generation != self.generation || state.pending_use_id.is_some() {
            return Err(GatewayError::StaleRetrieval);
        }
        drop(state);
        if let Some(current_cut) = self.current_cut {
            current_cut()?;
        }
        Ok(())
    }
}

impl DecisionEndpoint for AuthorizedDecision<'_> {
    fn model(&self) -> &str {
        self.endpoint.model()
    }

    fn evaluate(
        &self,
        state: &serde_json::Value,
        shape: &serde_json::Value,
    ) -> Result<serde_json::Value, DecisionEndpointError> {
        self.check()
            .map_err(|error| DecisionEndpointError::Failure(error.to_string()))?;
        self.endpoint.evaluate(state, shape)
    }
}
