use super::*;

impl Instance {
    /// Returns whether the exact confirmed Memory use was newly recorded.
    pub fn deliver_agentic_memory(
        &self,
        turn: &MemoryRetrievalTurn,
        prepared: &PreparedMemoryDelivery,
        router: &CapabilityRouter,
    ) -> Result<bool, GatewayError> {
        self.deliver_agentic_memory_confirmed(turn, prepared, router)
            .map(RetrievalDeliveryOutcome::recorded_memory_use)
    }

    /// Idempotently confirm selected content, then persist any Memory use.
    /// Pending/unknown host status leaves the selection and Freshness unchanged.
    pub fn deliver_agentic_memory_confirmed(
        &self,
        turn: &MemoryRetrievalTurn,
        prepared: &PreparedMemoryDelivery,
        router: &CapabilityRouter,
    ) -> Result<RetrievalDeliveryOutcome, GatewayError> {
        validate_prepared(self, turn, prepared)?;
        let _delivery = turn
            .delivery
            .try_lock()
            .map_err(|_| GatewayError::HostStatusUnknown)?;
        let mut sources = prepared
            .body_bindings
            .iter()
            .map(|(id, _, _)| FreshnessMemoryId(id.0))
            .collect::<Vec<_>>();
        sources.sort_unstable();
        if let Some(receipt) = if turn.phy.is_none() || !sources.is_empty() {
            self.accepted_use_receipt(prepared.owner, &prepared.use_id)?
        } else {
            None
        } {
            if receipt.accepted_turn != prepared.accepted_turn || receipt.sources != sources {
                return Err(GatewayError::InvalidPreparedRetrieval);
            }
            if self.pending_matches(turn, prepared)? {
                self.commit_selected(turn, prepared)?;
            }
            return Ok(RetrievalDeliveryOutcome::Replay);
        }
        crate::host_memory_delivery::require_delivery_contract(router, self.gateway_binding())?;
        if !self.pending_matches(turn, prepared)? {
            if sources.is_empty()
                && matches!(
                    router.adapter().memory_delivery_status(&prepared.use_id).map_err(GatewayError::HostAdapter)?,
                    MemoryDeliveryStatus::Confirmed(confirmed) if matches_operation(prepared, &confirmed)
                )
            {
                validate_prepared(self, turn, prepared)?;
                return Ok(RetrievalDeliveryOutcome::Replay);
            }
            return Err(GatewayError::InvalidPreparedRetrieval);
        }
        // Establish writer availability before the external receiver can
        // consume content; a read-only mount may prepare, but cannot deliver.
        if turn.phy.is_none() || !sources.is_empty() {
            self.with_rel_writer(prepared.owner, |_| ())?;
        }
        let operation = MemoryDeliveryOperation {
            stable_id: prepared.use_id.clone(),
            payload_digest: prepared.digest,
            payload: prepared.payload.clone(),
        };
        let (handoff_checked, consumption_confirmed) = {
            let mut state = turn
                .state
                .lock()
                .map_err(|_| GatewayError::RegistryPoisoned)?;
            let handoff_checked = state.handoff_checked;
            state.handoff_checked = true;
            (handoff_checked, state.consumption_confirmed)
        };
        let status = router
            .adapter()
            .memory_delivery_status(&prepared.use_id)
            .map_err(GatewayError::HostAdapter)?;
        let replay = match status {
            MemoryDeliveryStatus::Confirmed(confirmed)
                if matches_operation(prepared, &confirmed) =>
            {
                // A newly prepared controller can reconstruct an operation that
                // the host confirmed earlier. A retry can also resolve a pending handoff.
                !handoff_checked
            }
            MemoryDeliveryStatus::Confirmed(_) => {
                return Err(GatewayError::InvalidHandoffReceipt);
            }
            MemoryDeliveryStatus::Pending | MemoryDeliveryStatus::Unknown => {
                return Err(GatewayError::HostStatusUnknown);
            }
            MemoryDeliveryStatus::Rejected => {
                if consumption_confirmed {
                    return Err(GatewayError::HostStatusUnknown);
                }
                self.clear_pending(turn, prepared)?;
                return Err(GatewayError::InvalidHandoffReceipt);
            }
            MemoryDeliveryStatus::NotFound => {
                if consumption_confirmed {
                    return Err(GatewayError::HostStatusUnknown);
                }
                if let Err(error) = self.revalidate_before_handoff(turn, prepared) {
                    self.clear_pending(turn, prepared)?;
                    return Err(error);
                }
                validate_prepared(self, turn, prepared)?;
                let receipt = router
                    .adapter()
                    .deliver_memory(&operation)
                    .map_err(GatewayError::HostAdapter)?;
                if receipt.stable_id != prepared.use_id
                    || receipt.payload_digest != prepared.digest
                    || !receipt.confirmed_consumption
                {
                    return Err(GatewayError::InvalidHandoffReceipt);
                }
                false
            }
        };
        validate_prepared(self, turn, prepared)?;
        if turn.phy.is_some() {
            self.revalidate_before_handoff(turn, prepared)?;
        }
        // Host consumption is known even if the durable Freshness write fails.
        // Retain the pending exact manifest until its receipt is reconciled.
        self.mark_confirmed_consumption(turn, prepared, false)?;
        // An Observation has its own activity-based scoring. This confirmed
        // host operation remains recoverable without a Memory Freshness write.
        if sources.is_empty() {
            self.commit_selected(turn, prepared)?;
            return Ok(if replay {
                RetrievalDeliveryOutcome::Replay
            } else {
                RetrievalDeliveryOutcome::Confirmed {
                    recorded_memory_use: false,
                }
            });
        }
        let recorded =
            self.with_rel_writer(prepared.owner, |writer| -> Result<bool, GatewayError> {
                validate_prepared(self, turn, prepared)?;
                Ok(writer.record_external_accepted_use(
                    &prepared.use_id,
                    sources.clone(),
                    prepared.accepted_turn,
                    prepared.proof,
                )?)
            })??;
        self.commit_selected(turn, prepared)?;
        Ok(if recorded {
            RetrievalDeliveryOutcome::Confirmed {
                recorded_memory_use: true,
            }
        } else {
            RetrievalDeliveryOutcome::Replay
        })
    }

    pub(super) fn revalidate_before_handoff(
        &self,
        turn: &MemoryRetrievalTurn,
        prepared: &PreparedMemoryDelivery,
    ) -> Result<(), GatewayError> {
        validate_prepared(self, turn, prepared)?;
        self.check_phy_delivery(
            turn,
            prepared.phy_generation,
            prepared.phy_graph,
            &prepared.phy_memories,
            prepared
                .preview
                .observations
                .iter()
                .map(|hit| hit.claim.citation),
        )?;
        if let Some(phy) = turn.phy.as_ref().filter(|_| turn.dependencies.is_some()) {
            let primary = hex(&prepared.owner.as_bytes());
            let private = hex(&phy.owner().as_bytes());
            let memories = prepared
                .preview
                .memories
                .iter()
                .filter(|row| row.owner_id != primary && row.owner_id != private)
                .map(RetrievalMemory::reference)
                .collect::<Vec<_>>();
            let observations = prepared
                .preview
                .observations
                .iter()
                .map(|hit| hit.claim.citation)
                .filter(|cite| {
                    cite.owner_id != prepared.owner.as_bytes()
                        && cite.owner_id != phy.owner().as_bytes()
                })
                .collect::<Vec<_>>();
            self.check_dependency_selection(
                turn,
                &prepared.dependency_graphs,
                &memories,
                &observations,
            )?;
        }
        if turn.mount.is_none() {
            return Ok(());
        }
        let snapshot = self.with_reliquary(prepared.owner, |rel| {
            let observations_current = if turn.phy.is_some() {
                prepared
                    .preview
                    .observations
                    .iter()
                    .filter(|hit| hit.claim.citation.owner_id == prepared.owner.as_bytes())
                    .all(|hit| {
                        rel.observation_citation_text(&hit.claim.citation)
                            .is_ok_and(|text| text == hit.claim.proposition)
                    })
            } else {
                observations_are_current(rel, &prepared.preview.observations)
            };
            if rel.archive_source_removal_version() != prepared.removal_cut || !observations_current
            {
                return Err(GatewayError::StaleRetrieval);
            }
            let profile = if turn.phy.is_some() {
                prepared
                    .profile
                    .filter(|id| rel.active_compatibility_profile(*id).is_some())
            } else {
                prepared.profile
            };
            capture_memory_snapshot(rel, profile, false).map_err(|error| match error {
                GatewayError::RetrievalUnavailable(_) => GatewayError::StaleRetrieval,
                other => other,
            })
        })??;
        if snapshot.owner_id != prepared.owner.as_bytes()
            || prepared
                .body_bindings
                .iter()
                .any(|(id, revision, body_id)| {
                    !snapshot.memories.iter().any(|current| {
                        current.revision.record.id == *id
                            && current.revision.record.revision == *revision
                            && current.revision.record.body_id == *body_id
                    })
                })
        {
            return Err(GatewayError::StaleRetrieval);
        }
        if snapshot.graph_version != prepared.proof.graph_version
            || snapshot.community.as_ref().map(|c| c.generation)
                != prepared.proof.community_generation
            || snapshot.community.as_ref().map(|c| c.graph_version)
                != prepared.proof.community_graph_version
        {
            // A durable receipt takes precedence on a retry after a later graph cut.
            let already_recorded = self
                .accepted_use_receipt(prepared.owner, &prepared.use_id)?
                .is_some();
            if !already_recorded {
                return Err(GatewayError::StaleRetrieval);
            }
        }
        Ok(())
    }

    pub(super) fn validate_pending(
        &self,
        turn: &MemoryRetrievalTurn,
        prepared: &PreparedMemoryDelivery,
    ) -> Result<(), GatewayError> {
        if self.pending_matches(turn, prepared)? {
            Ok(())
        } else {
            Err(GatewayError::InvalidPreparedRetrieval)
        }
    }

    fn pending_matches(
        &self,
        turn: &MemoryRetrievalTurn,
        prepared: &PreparedMemoryDelivery,
    ) -> Result<bool, GatewayError> {
        validate_prepared(self, turn, prepared)?;
        let state = turn
            .state
            .lock()
            .map_err(|_| GatewayError::RegistryPoisoned)?;
        Ok(
            state.pending_use_id.as_deref() == Some(prepared.use_id.as_str())
                && state.generation == prepared.generation,
        )
    }

    fn commit_selected(
        &self,
        turn: &MemoryRetrievalTurn,
        prepared: &PreparedMemoryDelivery,
    ) -> Result<(), GatewayError> {
        self.mark_confirmed_consumption(turn, prepared, true)
    }

    fn mark_confirmed_consumption(
        &self,
        turn: &MemoryRetrievalTurn,
        prepared: &PreparedMemoryDelivery,
        recorded: bool,
    ) -> Result<(), GatewayError> {
        validate_turn_controller(self, turn, prepared.owner, &prepared.turn_id)?;
        let mut state = turn
            .state
            .lock()
            .map_err(|_| GatewayError::RegistryPoisoned)?;
        if state.pending_use_id.as_deref() != Some(prepared.use_id.as_str())
            || state.generation != prepared.generation
        {
            return Err(GatewayError::InvalidPreparedRetrieval);
        }
        let mut next = prepared.evaluation.next.clone();
        next.confirm_selected(
            prepared
                .evaluation
                .memories
                .iter()
                .map(|memory| memory.id)
                .chain(
                    prepared
                        .preview
                        .observations
                        .iter()
                        .map(|row| observation_retrieval_id(&row.claim.citation)),
                ),
        )
        .map_err(|reason| GatewayError::Retrieval(reason.into()))?;
        state.turn = next;
        state.provided_observations.extend(
            prepared
                .preview
                .observations
                .iter()
                .map(|hit| hit.claim.citation),
        );
        state.profile = prepared.profile;
        state.consumption_confirmed = !recorded;
        if recorded {
            state.pending_use_id = None;
            state.pending_profile = None;
            state.handoff_checked = false;
            state.generation = state.generation.saturating_add(1);
        }
        Ok(())
    }

    fn clear_pending(
        &self,
        turn: &MemoryRetrievalTurn,
        prepared: &PreparedMemoryDelivery,
    ) -> Result<(), GatewayError> {
        validate_turn_controller(self, turn, prepared.owner, &prepared.turn_id)?;
        let mut state = turn
            .state
            .lock()
            .map_err(|_| GatewayError::RegistryPoisoned)?;
        if state.pending_use_id.as_deref() != Some(prepared.use_id.as_str())
            || state.generation != prepared.generation
        {
            return Err(GatewayError::InvalidPreparedRetrieval);
        }
        state.pending_use_id = None;
        state.pending_profile = None;
        state.handoff_checked = false;
        state.consumption_confirmed = false;
        state.generation = state.generation.saturating_add(1);
        Ok(())
    }

    fn accepted_use_receipt(
        &self,
        owner: OwnerId,
        use_id: &str,
    ) -> Result<Option<reliquary_owner_session::FreshnessUseReceipt>, GatewayError> {
        match self.reliquary(owner) {
            Ok(rel) => Ok(rel.accepted_external_use(use_id).cloned()),
            Err(GatewayError::WriterUnavailable) => self
                .with_writable_reliquary(owner, |rel| rel.accepted_external_use(use_id).cloned()),
            Err(error) => Err(error),
        }
    }
}

fn matches_operation(
    prepared: &PreparedMemoryDelivery,
    confirmed: &MemoryDeliveryOperation,
) -> bool {
    confirmed.payload_digest == prepared.digest
        && confirmed.payload == prepared.payload
        && confirmed.stable_id == prepared.use_id
}
