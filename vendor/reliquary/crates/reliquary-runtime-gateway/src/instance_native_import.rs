use super::*;
use crate::instance_observation_reads::ObservationRead;
use crate::instance_owner::RelMount;
use crate::{
    diagnostics::{self, OperationReference, with_operation_reference},
    live_status::work_failure,
};
use reliquary_application::native_import_source::{
    HermesCopiedSource, HermesCopiedSourceTurn, HermesCopyScope, HermesCopySourceChange,
    HermesCopySourceChangeReceipt, NativeImportPlan, NativeImportStageError,
    NativeImportStageResult, NativeImportStatus, apply_hermes_copy_source_change,
    native_import_status, read_hermes_archive_excerpt, read_hermes_archive_range,
    read_hermes_copy_active_message_uids, read_hermes_copy_source, tombstone_hermes_copy,
};
use reliquary_owner_session::{MemoryRetentionBinding, MemoryRetentionStatus};
use sha2::{Digest, Sha256};

impl Instance {
    pub fn prepare_memory_retention(
        &self,
        owner: OwnerId,
        turn_key: [u8; 32],
        phy: Option<OwnerId>,
    ) -> Result<MemoryRetentionBinding, GatewayError> {
        if let Some(phy) = phy {
            self.authorize_routed_owners(owner, phy)?;
            self.with_entity_phy_writer(phy, |_| ())?;
        }
        self.with_writable_reliquary(owner, |session| {
            let mut binding = session.memory_retention_binding([0; 32], phy.map(OwnerId::as_bytes));
            let mut digest = Sha256::new();
            digest.update(b"reliquary/live-memory-retention/v1\0");
            digest.update(binding.owner);
            digest.update(binding.history_generation);
            digest.update((self.principal().len() as u64).to_le_bytes());
            digest.update(self.principal().as_bytes());
            digest.update(turn_key);
            binding.request_id = digest.finalize().into();
            binding
        })
    }

    pub fn admit_native_memory_retention(
        &self,
        owner: OwnerId,
        binding: MemoryRetentionBinding,
        conversation: &str,
        branch: &str,
        node: &str,
    ) -> Result<(), GatewayError> {
        if let Some(phy) = binding.phy.map(OwnerId::from_bytes) {
            self.authorize_routed_owners(owner, phy)?;
            self.with_entity_phy_writer(phy, |_| ())?;
        }
        Ok(self.with_rel_writer(owner, |writer| {
            writer.admit_native_memory_retention(
                binding,
                conversation,
                branch,
                node,
                self.principal(),
            )
        })??)
    }

    pub fn memory_retention_status(
        &self,
        owner: OwnerId,
        request: [u8; 32],
        conversation: Option<&str>,
    ) -> Result<Option<MemoryRetentionStatus>, GatewayError> {
        let mount = RelMount::capture(self, owner)?;
        let (mut status, removal_version) = self.with_reliquary(owner, |session| {
            (
                session.memory_retention_status(request, self.principal(), conversation),
                session.archive_source_removal_version(),
            )
        })?;
        if let Some(MemoryRetentionStatus::Saved { memory }) = &status
            && memory.owner != owner.as_bytes()
        {
            let eligible =
                self.with_observation_read(OwnerId::from_bytes(memory.owner), true, |read| {
                    match read {
                        ObservationRead::Phy(phy) => phy.retained_memory_available(memory),
                        ObservationRead::PhyWriter(phy) => phy.retained_memory_available(memory),
                        ObservationRead::Rel(_) => false,
                    }
                });
            if !matches!(eligible, Ok(true)) {
                status = Some(MemoryRetentionStatus::Unavailable {
                    reason: "memory_unavailable",
                });
            }
        }
        self.recheck_archive_removal_version(owner, &mount, removal_version)?;
        Ok(status)
    }

    pub fn copied_import_destination(
        &self,
        owner: OwnerId,
        import: &str,
    ) -> Result<Option<OwnerId>, GatewayError> {
        let destination = self
            .with_reliquary(owner, |reader| reader.copied_import_destination(import))??
            .flatten()
            .map(OwnerId::from_bytes);
        if let Some(phy) = destination {
            self.authorize_ego_phy(phy)?;
        }
        Ok(destination)
    }

    /// Inspect an already accepted copied receipt for the trusted service's exact namespace.
    pub fn accepted_copied_import(
        &self,
        owner: OwnerId,
        import_id: Option<&str>,
        namespace: &str,
    ) -> Result<Option<(String, Option<OwnerId>, bool)>, GatewayError> {
        let receipt = self.with_reliquary(owner, |rel| {
            rel.accepted_copied_import(import_id, namespace)
        })??;
        if let Some((_, Some(phy), _)) = &receipt {
            self.authorize_ego_phy(OwnerId::from_bytes(*phy))?;
        }
        Ok(receipt.map(|(id, phy, complete)| (id, phy.map(OwnerId::from_bytes), complete)))
    }

    pub fn stage_native_import(
        &self,
        owner: OwnerId,
        plan: NativeImportPlan,
    ) -> Result<NativeImportStageResult, GatewayError> {
        let destination = plan.copied_source_phy().map(OwnerId::from_bytes);
        if let Some(phy) = destination {
            self.authorize_routed_owners(owner, phy)?;
            self.with_entity_phy_writer(phy, |_| ())?;
        }
        let status = self.watch_work(owner, true, LiveWorkflow::Import, || true);
        let reference = OperationReference::current_or_new();
        status.queued(reference);
        with_operation_reference(reference, || {
            let result = self
                .with_rel_writer(owner, |writer| {
                    status.begin(LiveStage::Import, reference, None);
                    plan.stage(writer, self.principal(), || match destination {
                        Some(phy) => self.authorize_routed_owners(owner, phy).is_ok(),
                        None => self.ensure_credential_active().is_ok(),
                    })
                })
                .and_then(|result| result.map_err(import_error));
            match &result {
                Ok(receipt) => {
                    if !receipt.already_staged {
                        status.committed(
                            LiveStage::Import,
                            Some(LiveCounts {
                                completed: receipt.episode_ids.len(),
                                pending: None,
                                partial: false,
                            }),
                        );
                    }
                    status.complete();
                }
                Err(error) => {
                    let detail = work_failure(error);
                    status.failed(detail);
                    diagnostics::report_failure("native_import", "staging", &detail);
                }
            }
            result
        })
    }

    pub fn read_hermes_archive_range(
        &self,
        owner: OwnerId,
        conversation_id: &str,
        start_node_id: &str,
        end_node_id: &str,
        source_archive_version: u64,
    ) -> Result<Option<Vec<HermesCopiedSourceTurn>>, GatewayError> {
        self.authorize_rel_access(owner)?;
        let mount = RelMount::capture(self, owner)?;
        let (result, removal_version) = self.with_reliquary(owner, |session| {
            (
                read_hermes_archive_range(
                    session,
                    conversation_id,
                    start_node_id,
                    end_node_id,
                    source_archive_version,
                    self.principal(),
                ),
                session.archive_source_removal_version(),
            )
        })?;
        self.recheck_archive_removal_version(owner, &mount, removal_version)?;
        Ok(result?)
    }

    pub fn read_hermes_archive_excerpt(
        &self,
        owner: OwnerId,
        fragment: [u8; 32],
        source_archive_version: u64,
    ) -> Result<Option<(HermesCopiedSource, String)>, GatewayError> {
        self.authorize_rel_access(owner)?;
        let mount = RelMount::capture(self, owner)?;
        let (result, removal_version) = self.with_reliquary(owner, |session| {
            (
                read_hermes_archive_excerpt(
                    session,
                    fragment,
                    source_archive_version,
                    self.principal(),
                ),
                session.archive_source_removal_version(),
            )
        })?;
        self.recheck_archive_removal_version(owner, &mount, removal_version)?;
        Ok(result?)
    }

    pub fn read_hermes_copy_source(
        &self,
        owner: OwnerId,
        scope: &HermesCopyScope,
        source_sha256: [u8; 32],
        start_message_uid: &str,
        end_message_uid: &str,
    ) -> Result<Option<Vec<HermesCopiedSourceTurn>>, GatewayError> {
        self.authorize_rel_access(owner)?;
        let mount = RelMount::capture(self, owner)?;
        let (result, removal_version) = self.with_reliquary(owner, |session| {
            (
                read_hermes_copy_source(
                    session,
                    scope,
                    source_sha256,
                    start_message_uid,
                    end_message_uid,
                    self.principal(),
                ),
                session.archive_source_removal_version(),
            )
        })?;
        self.recheck_archive_removal_version(owner, &mount, removal_version)?;
        Ok(result?)
    }

    pub fn read_hermes_copy_active_message_uids(
        &self,
        owner: OwnerId,
        scope: &HermesCopyScope,
        source_sha256: [u8; 32],
        from_leaf: usize,
        limit: usize,
    ) -> Result<Option<Vec<String>>, GatewayError> {
        self.authorize_rel_access(owner)?;
        let mount = RelMount::capture(self, owner)?;
        let (result, removal_version) = self.with_reliquary(owner, |session| {
            (
                read_hermes_copy_active_message_uids(
                    session,
                    scope,
                    source_sha256,
                    from_leaf,
                    limit,
                    self.principal(),
                ),
                session.archive_source_removal_version(),
            )
        })?;
        self.recheck_archive_removal_version(owner, &mount, removal_version)?;
        Ok(result?)
    }

    pub fn apply_hermes_copy_source_change(
        &self,
        owner: OwnerId,
        scope: &HermesCopyScope,
        source_sha256: [u8; 32],
        event_id: &str,
        change: HermesCopySourceChange,
    ) -> Result<HermesCopySourceChangeReceipt, GatewayError> {
        self.with_rel_writer(owner, |writer| {
            apply_hermes_copy_source_change(
                writer,
                scope,
                source_sha256,
                event_id,
                change,
                self.principal(),
                || self.ensure_credential_active().is_ok(),
            )
        })?
        .map_err(import_error)
    }

    pub fn tombstone_hermes_copy(
        &self,
        owner: OwnerId,
        scope: &HermesCopyScope,
        source_sha256: [u8; 32],
    ) -> Result<bool, GatewayError> {
        self.with_rel_writer(owner, |writer| {
            tombstone_hermes_copy(writer, scope, source_sha256, self.principal(), || {
                self.ensure_credential_active().is_ok()
            })
        })?
        .map_err(import_error)
    }

    pub fn native_import_status(
        &self,
        owner: OwnerId,
        import_id: &str,
    ) -> Result<Option<NativeImportStatus>, GatewayError> {
        self.with_reliquary(owner, |session| native_import_status(session, import_id))
    }
}

fn import_error(error: NativeImportStageError) -> GatewayError {
    match error {
        NativeImportStageError::Conflict => GatewayError::NativeImportConflict,
        NativeImportStageError::Revoked => GatewayError::CredentialRevoked,
        NativeImportStageError::Owner(error) => GatewayError::OwnerSession(error),
    }
}
