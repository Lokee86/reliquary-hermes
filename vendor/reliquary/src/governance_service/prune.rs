//! Create-only terminal pruning of a registered REL history.

use super::*;
use crate::MemoryId;

impl GovernedService {
    pub(super) fn prune_registered<T>(
        &self,
        session: &GovernedPhySession,
        target: GovernedRelTarget,
        selected: &[MemoryId],
        publish: impl FnOnce(Value) -> T,
    ) -> Result<T, ProductError> {
        let requests = [target.request(Permission::PruneMemory)];
        self.catalog
            .authorize(&session.actor, &requests)
            .map_err(policy_error)?;
        if selected.is_empty() || selected.len() > 128 {
            return Err(ProductError::invalid(
                "pruning requires between 1 and 128 explicit terminal Memories",
            ));
        }
        self.ensure_mounted(target.owner)?;
        let _writes = self.writes.lock().map_err(|_| unavailable())?;
        let protection = self.registered_protection(target.owner)?;
        let instance = self.instance(session, [OwnerGrant::OperateRel(target.owner)], None)?;
        let stage = self.stage_artifact()?;
        let candidate = stage.path().join("owner.rel");
        let report = instance
            .inner
            .stage_terminal_memory_prune(
                target.owner.into(),
                &candidate,
                selected,
                protection.as_ref().map(|(header, key)| (*header, key)),
            )
            .map_err(|_| {
                ProductError::new(
                    ProductErrorKind::Verification,
                    "terminal Memory prune could not be verified",
                )
            })?;
        self.publish_artifact(session, &requests, &candidate, |artifact_id| {
            publish(serde_json::json!({
                "artifact_id": artifact_id,
                "owner_id": target.owner,
                "pruned_memories": report.pruned_memories,
                "source_bytes": report.source_bytes,
                "transformed_bytes": report.transformed_bytes,
                "manifest_digest": report.manifest_digest,
            }))
        })
    }
}
