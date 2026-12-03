//! Content-bound Context delivery and exact scoped evidence reads.

use super::*;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ContextManifest {
    version: u32,
    principal: String,
    conversation: String,
    turn: String,
    owner: [u8; 16],
    rel_history: Option<[u8; 32]>,
    phy_history: Option<[u8; 32]>,
    use_cut: Option<(u64, FreshnessEventProof)>,
    award: Vec<RetrievalMemoryReference>,
    projection: serde_json::Value,
}

pub enum ContextDeliveryStatus {
    Confirmed(ConfirmedContextDelivery),
    Pending,
    Rejected,
    NotFound,
}

pub struct ConfirmedContextDelivery {
    operation: MemoryDeliveryOperation,
    manifest: ContextManifest,
}

impl ConfirmedContextDelivery {
    pub fn projection(&self) -> &serde_json::Value {
        &self.manifest.projection
    }

    pub fn award(&self) -> &[RetrievalMemoryReference] {
        &self.manifest.award
    }
}

impl Instance {
    pub fn prepare_context_delivery(
        &self,
        turn: &MemoryRetrievalTurn,
        conversation: &str,
        projection: serde_json::Value,
        award: Vec<RetrievalMemoryReference>,
        router: &CapabilityRouter,
    ) -> Result<MemoryDeliveryOperation, GatewayError> {
        self.validate_memory_retrieval(turn)?;
        crate::host_memory_delivery::require_delivery_contract(router, self.gateway_binding())?;
        let rel_history = if turn.mount.is_some() {
            Some(self.with_reliquary(turn.owner, |rel| rel.management_read().history_generation)?)
        } else {
            None
        };
        let mut eligible_awards = Vec::new();
        let use_cut = if award.is_empty() {
            None
        } else {
            if rel_history.is_none() {
                return Err(GatewayError::InvalidPreparedRetrieval);
            }
            self.with_rel_writer(turn.owner, |writer| {
                let rel = writer.read_session();
                let read = rel.management_read();
                for memory in award {
                    exact_context_rel_memory(rel, turn.owner, &memory, false)?;
                    let id = parse_memory_id(&memory.memory_id)?;
                    if read.active_memory_freshness(id)?.is_some() {
                        eligible_awards.push(memory);
                    }
                }
                if eligible_awards.is_empty() {
                    return Ok(None);
                }
                let graph_version = read.versions().3;
                let community = read
                    .community()
                    .filter(|item| item.graph_version == graph_version);
                Ok::<_, GatewayError>(Some((
                    rel.rel_turn_count(),
                    FreshnessEventProof {
                        graph_version,
                        community_generation: community.map(|item| item.generation),
                        community_graph_version: community.map(|item| item.graph_version),
                    },
                )))
            })??
        };
        let manifest = ContextManifest {
            version: 1,
            principal: self.principal().to_owned(),
            conversation: conversation.to_owned(),
            turn: turn.turn_id.clone(),
            owner: turn.owner.as_bytes(),
            rel_history,
            phy_history: turn
                .phy
                .as_ref()
                .map(|binding| binding.history_generation()),
            use_cut,
            award: eligible_awards,
            projection,
        };
        let payload =
            serde_json::to_vec(&manifest).map_err(|_| GatewayError::InvalidPreparedRetrieval)?;
        let payload_digest = Sha256::digest(&payload).into();
        let stable_id =
            stable_memory_use_id(turn.owner, self.principal(), &turn.turn_id, payload_digest);
        self.validate_memory_retrieval(turn)?;
        Ok(MemoryDeliveryOperation {
            stable_id,
            payload_digest,
            payload,
        })
    }

    /// Resolve the operation through the trusted receiving host. Historical
    /// packages are input evidence only and are individually rechecked by Root.
    pub fn context_delivery_status(
        &self,
        turn: &MemoryRetrievalTurn,
        conversation: &str,
        stable_id: &str,
        router: &CapabilityRouter,
        current_turn: bool,
    ) -> Result<ContextDeliveryStatus, GatewayError> {
        self.validate_memory_retrieval(turn)?;
        crate::host_memory_delivery::require_delivery_contract(router, self.gateway_binding())?;
        let operation = match router
            .adapter()
            .memory_delivery_status(stable_id)
            .map_err(GatewayError::HostAdapter)?
        {
            MemoryDeliveryStatus::Confirmed(operation) => operation,
            MemoryDeliveryStatus::Pending | MemoryDeliveryStatus::Unknown => {
                return Ok(ContextDeliveryStatus::Pending);
            }
            MemoryDeliveryStatus::Rejected => return Ok(ContextDeliveryStatus::Rejected),
            MemoryDeliveryStatus::NotFound => return Ok(ContextDeliveryStatus::NotFound),
        };
        let manifest: ContextManifest = serde_json::from_slice(&operation.payload)
            .map_err(|_| GatewayError::InvalidHandoffReceipt)?;
        let digest = Sha256::digest(&operation.payload).into();
        if operation.stable_id != stable_id
            || operation.payload_digest != digest
            || manifest.version != 1
            || manifest.principal != self.principal()
            || manifest.conversation != conversation
            || stable_memory_use_id(
                OwnerId::from_bytes(manifest.owner),
                self.principal(),
                &manifest.turn,
                digest,
            ) != stable_id
            || serde_json::to_vec(&manifest).map_err(|_| GatewayError::InvalidHandoffReceipt)?
                != operation.payload
            || (current_turn
                && (manifest.turn != turn.turn_id || manifest.owner != turn.owner.as_bytes()))
        {
            return Err(GatewayError::InvalidHandoffReceipt);
        }
        self.validate_memory_retrieval(turn)?;
        Ok(ContextDeliveryStatus::Confirmed(ConfirmedContextDelivery {
            operation,
            manifest,
        }))
    }

    /// Reuse the existing accepted-use receipt writer for the exact award subset.
    pub fn commit_context_use(
        &self,
        turn: &MemoryRetrievalTurn,
        delivery: &ConfirmedContextDelivery,
    ) -> Result<bool, GatewayError> {
        self.validate_memory_retrieval(turn)?;
        let manifest = &delivery.manifest;
        if manifest.principal != self.principal()
            || manifest.turn != turn.turn_id
            || manifest.owner != turn.owner.as_bytes()
            || manifest.phy_history
                != turn
                    .phy
                    .as_ref()
                    .map(|binding| binding.history_generation())
        {
            return Err(GatewayError::InvalidHandoffReceipt);
        }
        if turn.mount.is_some()
            && Some(
                self.with_reliquary(turn.owner, |rel| rel.management_read().history_generation)?,
            ) != manifest.rel_history
        {
            return Err(GatewayError::StaleRetrieval);
        }
        let Some((accepted_turn, proof)) = manifest.use_cut else {
            return if manifest.award.is_empty() {
                Ok(false)
            } else {
                Err(GatewayError::InvalidHandoffReceipt)
            };
        };
        self.with_rel_writer(turn.owner, |writer| {
            let rel = writer.read_session();
            self.ensure_credential_active()?;
            if Some(rel.management_read().history_generation) != manifest.rel_history {
                return Err(GatewayError::StaleRetrieval);
            }
            let use_id = &delivery.operation.stable_id;
            let ids = manifest
                .award
                .iter()
                .map(|memory| {
                    if memory.owner_id != hex(&turn.owner.as_bytes()) {
                        return Err(GatewayError::InvalidHandoffReceipt);
                    }
                    parse_memory_id(&memory.memory_id).map(|id| FreshnessMemoryId(id.0))
                })
                .collect::<Result<BTreeSet<_>, _>>()?;
            if ids.len() != manifest.award.len() || ids.is_empty() {
                return Err(GatewayError::InvalidHandoffReceipt);
            }
            if rel.accepted_external_use(use_id).is_none() {
                for memory in &manifest.award {
                    exact_context_rel_memory(rel, turn.owner, memory, true)?;
                }
            }
            Ok(writer.record_external_accepted_use(
                use_id,
                ids.into_iter().collect(),
                accepted_turn,
                proof,
            )?)
        })?
    }

    pub fn validate_context_memory(
        &self,
        turn: &MemoryRetrievalTurn,
        generation: [u8; 32],
        reference: &RetrievalMemoryReference,
    ) -> Result<(), GatewayError> {
        self.validate_memory_retrieval(turn)?;
        if turn
            .phy
            .as_ref()
            .is_some_and(|phy| reference.owner_id == hex(&phy.owner().as_bytes()))
        {
            return self.check_phy_delivery(
                turn,
                Some(generation),
                None,
                std::slice::from_ref(reference),
                std::iter::empty(),
            );
        }
        if turn.mount.is_none() {
            return Err(GatewayError::InvalidPreparedRetrieval);
        }
        self.with_reliquary(turn.owner, |rel| {
            if rel.management_read().history_generation != generation {
                return Err(GatewayError::StaleRetrieval);
            }
            exact_context_rel_memory(rel, turn.owner, reference, false)
        })??;
        self.validate_memory_retrieval(turn)
    }

    pub fn read_context_observation(
        &self,
        turn: &MemoryRetrievalTurn,
        citation: &ObservationCitation,
    ) -> Result<ObservationClaim, GatewayError> {
        self.validate_memory_retrieval(turn)?;
        let owner = OwnerId::from_bytes(citation.owner_id);
        let phy = turn
            .phy
            .as_ref()
            .is_some_and(|binding| binding.owner() == owner);
        if !phy && (turn.mount.is_none() || turn.owner != owner) {
            return Err(GatewayError::InvalidPreparedRetrieval);
        }
        let ObservationSource::Observation(id) = citation.source else {
            return Err(GatewayError::InvalidPreparedRetrieval);
        };
        let item = self
            .inspect_observation(owner, id, None)?
            .ok_or(GatewayError::StaleRetrieval)?;
        if item.claim.citation != *citation
            || item.standing != reliquary_owner_session::observation::ObservationStanding::Current
        {
            return Err(GatewayError::StaleRetrieval);
        }
        self.with_observation_read(owner, phy, |read| read.citation_text(citation))?
            .map_err(|_| GatewayError::StaleRetrieval)?;
        self.validate_memory_retrieval(turn)?;
        Ok(item.claim)
    }

    /// Resolve an exact, bounded range. Copied sources retain their
    /// principal fence, including when reached through a generic Archive search.
    pub fn read_context_archive(
        &self,
        turn: &MemoryRetrievalTurn,
        generation: [u8; 32],
        archive_version: u64,
        conversation: &str,
        start_node: &str,
        end_node: &str,
        echo: bool,
    ) -> Result<serde_json::Value, GatewayError> {
        self.validate_memory_retrieval(turn)?;
        if turn.mount.is_none() {
            return Err(GatewayError::InvalidPreparedRetrieval);
        }
        let payload = self.with_reliquary(turn.owner, |rel| {
            if rel.management_read().history_generation != generation || archive_version > rel.archive_version()
                || rel.archive_source_range_removed(conversation, start_node, end_node, archive_version)
            {
                return Err(GatewayError::StaleRetrieval);
            }
            let rows = rel.archive_evidence_range(conversation, start_node, end_node)
                .map_err(|_| GatewayError::StaleRetrieval)?;
            if rows.is_empty() {
                return Err(GatewayError::StaleRetrieval);
            }
            let suffix = format!("/principal-{:x}", Sha256::digest(self.principal().as_bytes()));
            for row in &rows {
                if rel.archive_node_version(conversation, &row.node_id).is_none_or(|version| version > archive_version) {
                    return Err(GatewayError::StaleRetrieval);
                }
                if let Some(source) = rel.imported_archive_source(conversation, &row.node_id)? {
                    let (receipt, _, _) = source.get();
                    if receipt.source_namespace.starts_with("hermes/profile/")
                        && !receipt.source_namespace.ends_with(&suffix)
                    {
                        return Err(GatewayError::StaleRetrieval);
                    }
                }
            }
            if echo {
                let rows = reliquary_application::native_import_source::read_hermes_archive_range(
                    rel, conversation, start_node, end_node, archive_version, self.principal(),
                )?;
                return Ok(serde_json::json!(rows.into_iter().flatten().flat_map(|row| row.echo).collect::<Vec<_>>()));
            }
            Ok(serde_json::json!(rows.into_iter().map(|row| serde_json::json!({
                "node_id": row.node_id, "role": row.role, "timestamp_ns": row.timestamp_ns, "content": row.content,
            })).collect::<Vec<_>>()))
        })??;
        self.validate_memory_retrieval(turn)?;
        Ok(payload)
    }
}

fn exact_context_rel_memory(
    rel: &RelSession,
    owner: OwnerId,
    reference: &RetrievalMemoryReference,
    historical: bool,
) -> Result<(), GatewayError> {
    let id = parse_memory_id(&reference.memory_id)?;
    let read = rel.management_read();
    let record = read
        .memory_record(id, historical.then_some(reference.revision))
        .map_err(|_| GatewayError::StaleRetrieval)?;
    if reference.owner_id != hex(&owner.as_bytes())
        || record.archived
        || record.revision != reference.revision
        || hex(&record.body_id.0) != reference.body_id
        || !rel.memory_revision_source_eligible(id, reference.revision)
    {
        return Err(GatewayError::StaleRetrieval);
    }
    Ok(())
}
