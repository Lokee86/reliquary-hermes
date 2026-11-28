use crate::{
    CapabilityRouter, HandoffReceipt, HostAdmissionAdapter, HostCancelOutcome,
    HostCapabilityContract, HostConnection, HostOperation, HostOperationStatus,
    HostQueueGuarantees, HostReconcileStatus, MemoryDeliveryStatus, RuntimeCapability,
    TrustedHostAdapter,
};
use std::{collections::BTreeSet, sync::Arc};

impl HostAdmissionAdapter {
    /// Bind the host's durable model-delivery status source. Context delivery
    /// uses status reconciliation because the host owns the model request.
    pub fn connect_memory_context_host(
        &self,
        status: impl Fn(&str) -> Result<MemoryDeliveryStatus, String> + Send + Sync + 'static,
    ) -> CapabilityRouter {
        self.connect_runtime_host(Arc::new(ContextHost(status)))
    }
}

struct ContextHost<F>(F);

impl<F> TrustedHostAdapter for ContextHost<F>
where
    F: Fn(&str) -> Result<MemoryDeliveryStatus, String> + Send + Sync,
{
    fn configured_capabilities(&self) -> BTreeSet<RuntimeCapability> {
        [RuntimeCapability::MemoryDelivery].into()
    }

    fn connect(&self) -> Result<HostConnection, String> {
        let capability = RuntimeCapability::MemoryDelivery;
        Ok(HostConnection {
            capabilities: [(
                capability,
                HostCapabilityContract::pending_queue(self.queue_guarantees(capability)),
            )]
            .into(),
        })
    }

    fn queue_guarantees(&self, _: RuntimeCapability) -> HostQueueGuarantees {
        HostQueueGuarantees {
            durable_acceptance: true,
            stable_submission_ids: true,
            linearizable_cancel_dequeue: true,
            queryable_operation_status: true,
            idempotent_handoff: true,
        }
    }

    fn reconcile(&self, _: RuntimeCapability) -> Result<HostReconcileStatus, String> {
        Ok(HostReconcileStatus::NoOutstandingWork)
    }

    fn handoff(&self, _: RuntimeCapability, _: &HostOperation) -> Result<HandoffReceipt, String> {
        Err("Context delivery uses the receiving host request".into())
    }

    fn status(&self, _: RuntimeCapability, _: &str) -> Result<HostOperationStatus, String> {
        Ok(HostOperationStatus::Unknown)
    }

    fn cancel(&self, _: RuntimeCapability, _: &str) -> Result<HostCancelOutcome, String> {
        Ok(HostCancelOutcome::Unknown)
    }

    fn memory_delivery_status(&self, stable_id: &str) -> Result<MemoryDeliveryStatus, String> {
        (self.0)(stable_id)
    }
}
