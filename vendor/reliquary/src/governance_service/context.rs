//! A receiving host turn bound to one governed PHY session and its granted evidence scopes.

use super::*;
use crate::{
    ActivePhyRecall, CapabilityRouter, EarlierMemoryContextPackage, MemoryContextClock,
    MemoryContextDeliveryOutcome, MemoryContextFollowUp, MemoryContextProjection,
    MemoryContextTurn, MemoryDeliveryOperation, MemoryDeliveryReceipt, MemoryDeliveryStatus,
    RelDependencyScope,
};
use reliquary_governance::PolicyError;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

mod seal;
#[cfg(test)]
mod tests;

pub(super) const CONTEXT_PERMISSIONS: &[Permission] = &[
    Permission::Recall,
    Permission::Browse,
    Permission::ReadMemory,
    Permission::SearchArchive,
    Permission::ReadArchive,
    Permission::ReadEcho,
];

type HostStatuses = BTreeMap<String, MemoryDeliveryStatus>;

pub(super) struct GovernedContextTurn {
    session: GovernedPhySession,
    active: GovernedRelTarget,
    requests: Vec<AccessRequest>,
    capture: Option<AccessRequest>,
    core: MemoryContextTurn,
    router: CapabilityRouter,
    statuses: Arc<Mutex<HostStatuses>>,
    pending: Option<MemoryDeliveryOperation>,
    last_resolution: Option<(MemoryDeliveryReceipt, MemoryContextDeliveryOutcome)>,
}

impl GovernedService {
    /// Begin Context for an attested host that owns the receiving model delivery.
    pub(super) fn begin_context(
        &self,
        session: &GovernedPhySession,
        active: GovernedRelTarget,
        conversation: &str,
        turn: &str,
    ) -> Result<GovernedContextTurn, ProductError> {
        self.check_session(session)?;
        if session.host_login.is_none() {
            return Err(denied());
        }
        let use_session = AccessRequest::Scope {
            scope: active.scope,
            permission: Permission::UseSession,
        };
        self.catalog
            .authorize(&session.actor, std::slice::from_ref(&use_session))
            .map_err(policy_error)?;
        let mut scope = self.authorized_recall_scope(session, active, CONTEXT_PERMISSIONS)?;
        scope.requests.push(use_session);

        // Ordinary retrieval stays read-only. Only a confirmed primary turn with
        // the source-bound capture grant can record the existing use receipt.
        let capture = active.request(Permission::CaptureTurn);
        let capture = match self
            .catalog
            .authorize(&session.actor, std::slice::from_ref(&capture))
        {
            Ok(_) => {
                scope.grants.push(OwnerGrant::OperateRel(active.owner));
                Some(capture)
            }
            Err(PolicyError::Denied) => None,
            Err(error) => return Err(policy_error(error)),
        };

        let token = Uuid::new_v4().to_string();
        let principal = format!(
            "governed:{}",
            Uuid::from_bytes(session.actor.member().as_bytes())
        );
        let binding = HostCredentialBinding::new(principal, &token, scope.grants);
        let (adapter, _) = TrustedHostAdmission::new([binding]).install(&self.gateway)?;
        let instance = adapter.authenticate_request(&token)?;

        let statuses = Arc::new(Mutex::new(HostStatuses::new()));
        let reported = Arc::clone(&statuses);
        let router = adapter.connect_memory_context_host(move |operation| {
            let state = reported
                .lock()
                .map_err(|_| "Context delivery status unavailable")?;
            Ok(state
                .get(operation)
                .cloned()
                .unwrap_or(MemoryDeliveryStatus::NotFound))
        });
        let core = instance.begin_memory_context_turn_with_dependencies(
            active.owner,
            Some(ActivePhyRecall::new(session.phy())),
            conversation,
            turn,
            RelDependencyScope::All,
        )?;
        self.publish(session, &scope.requests, || GovernedContextTurn {
            session: session.clone(),
            active,
            requests: scope.requests.clone(),
            capture,
            core,
            router,
            statuses,
            pending: None,
            last_resolution: None,
        })
    }
}

impl GovernedContextTurn {
    pub(super) fn notice<T>(
        &mut self,
        service: &GovernedService,
        prompt: &str,
        publish: impl FnOnce(Option<&'static str>) -> T,
    ) -> Result<T, ProductError> {
        self.authorize(service)?;
        let notice = self.core.availability_notice(prompt, runtime(service)?)?;
        service.publish(&self.session, &self.requests, || publish(notice))
    }

    pub(super) fn retrieve<T>(
        &mut self,
        service: &GovernedService,
        question: &str,
        earlier: &[(EarlierMemoryContextPackage, MemoryDeliveryOperation)],
        clock: MemoryContextClock<'_>,
        publish: impl FnOnce(String) -> T,
    ) -> Result<T, ProductError> {
        self.authorize(service)?;
        let runtime = runtime(service)?;
        if earlier.len() > crate::MAX_MANAGEMENT_PAGE_ITEMS {
            return Err(ProductError::invalid("too many earlier Context packages"));
        }
        let mut locators = Vec::with_capacity(earlier.len());
        let mut statuses = HostStatuses::new();
        for (locator, operation) in earlier {
            if locator.delivery_id != operation.stable_id {
                return Err(invalid_delivery());
            }
            let status =
                MemoryDeliveryStatus::Confirmed(self.open_delivery(service, operation.clone())?);
            if statuses
                .insert(locator.delivery_id.clone(), status.clone())
                .is_some_and(|old| old != status)
            {
                return Err(invalid_delivery());
            }
            locators.push(locator.clone());
        }
        self.set_statuses(statuses)?;
        let deadline = Instant::now() + Duration::from_secs(55);
        let session = &self.session;
        let requests = &self.requests;
        let result = self
            .core
            .retrieve(question, &locators, clock, runtime, &self.router, || {
                Instant::now() < deadline && authorize(service, session, requests).is_ok()
            });
        self.set_statuses(HostStatuses::new())?;
        self.authorize(service)?;
        let result = result?;
        service.publish(&self.session, &self.requests, || publish(result))
    }

    pub(super) fn exact<T>(
        &mut self,
        service: &GovernedService,
        follow_up: MemoryContextFollowUp,
        reference: &str,
        publish: impl FnOnce(String) -> T,
    ) -> Result<T, ProductError> {
        self.authorize(service)?;
        let result = self.core.exact(follow_up, reference)?;
        service.publish(&self.session, &self.requests, || publish(result))
    }

    pub(super) fn projection<T>(
        &self,
        service: &GovernedService,
        result_id: &str,
        publish: impl FnOnce((MemoryContextProjection, bool)) -> T,
    ) -> Result<T, ProductError> {
        self.authorize(service)?;
        let result = self.core.projection(result_id)?;
        let delivered = self.core.already_delivered(result_id);
        service.publish(&self.session, &self.requests, || {
            publish((result, delivered))
        })
    }

    pub(super) fn prepare<T>(
        &mut self,
        service: &GovernedService,
        projections: &[MemoryContextProjection],
        publish: impl FnOnce(MemoryDeliveryOperation) -> T,
    ) -> Result<T, ProductError> {
        self.authorize(service)?;
        let delivery = self
            .core
            .prepare_delivery(projections, &self.router)?
            .operation;
        let sealed = self.seal_delivery(service, delivery.clone())?;
        service.publish(&self.session, &self.requests, || {
            self.pending = Some(delivery);
            publish(sealed)
        })
    }

    pub(super) fn resolve<T>(
        &mut self,
        service: &GovernedService,
        receipt: &MemoryDeliveryReceipt,
        publish: impl FnOnce(MemoryContextDeliveryOutcome) -> T,
    ) -> Result<T, ProductError> {
        self.authorize(service)?;
        if let Some((previous, outcome)) = &self.last_resolution
            && previous.stable_id == receipt.stable_id
        {
            if previous != receipt {
                return Err(invalid_delivery());
            }
            return service.publish(&self.session, &self.receipt_requests(receipt), || {
                publish(*outcome)
            });
        }
        let pending = self.pending.as_ref().ok_or_else(invalid_delivery)?;
        if !matches_receipt(pending, receipt) {
            return Err(invalid_delivery());
        }
        let status = if receipt.confirmed_consumption {
            MemoryDeliveryStatus::Confirmed(pending.clone())
        } else {
            MemoryDeliveryStatus::Rejected
        };
        self.resolve_status(service, receipt, status, publish)
    }

    /// Reconcile a host's durable confirmed operation after rebuilding this
    /// exact turn. The Root proof still validates the receiving turn and scope.
    pub(super) fn restore_confirmed<T>(
        &mut self,
        service: &GovernedService,
        operation: &MemoryDeliveryOperation,
        receipt: &MemoryDeliveryReceipt,
        publish: impl FnOnce(MemoryContextDeliveryOutcome) -> T,
    ) -> Result<T, ProductError> {
        self.authorize(service)?;
        if self.pending.is_some()
            || !receipt.confirmed_consumption
            || !matches_receipt(operation, receipt)
        {
            return Err(invalid_delivery());
        }
        let opened = self.open_delivery(service, operation.clone())?;
        self.resolve_status(
            service,
            receipt,
            MemoryDeliveryStatus::Confirmed(opened),
            publish,
        )
    }

    fn receipt_requests(&self, receipt: &MemoryDeliveryReceipt) -> Vec<AccessRequest> {
        let mut requests = self.requests.clone();
        if receipt.confirmed_consumption
            && let Some(capture) = &self.capture
        {
            requests.push(capture.clone());
        }
        requests
    }

    fn resolve_status<T>(
        &mut self,
        service: &GovernedService,
        receipt: &MemoryDeliveryReceipt,
        status: MemoryDeliveryStatus,
        publish: impl FnOnce(MemoryContextDeliveryOutcome) -> T,
    ) -> Result<T, ProductError> {
        let requests = self.receipt_requests(receipt);
        let _write = if receipt.confirmed_consumption && self.capture.is_some() {
            Some(service.writes.lock().map_err(|_| unavailable())?)
        } else {
            None
        };
        self.set_statuses([(receipt.stable_id.clone(), status)].into())?;
        let result = service.publish(&self.session, &requests, || {
            let outcome = self
                .core
                .resolve_delivery(&receipt.stable_id, &self.router)?;
            if outcome != MemoryContextDeliveryOutcome::Pending {
                self.pending = None;
                self.last_resolution = Some((receipt.clone(), outcome));
            }
            Ok(publish(outcome))
        });
        self.set_statuses(HostStatuses::new())?;
        result?
    }

    pub(super) fn has_exact_tools<T>(
        &self,
        service: &GovernedService,
        publish: impl FnOnce(bool) -> T,
    ) -> Result<T, ProductError> {
        service.check_session(&self.session)?;
        service.publish(&self.session, &self.requests, || {
            publish(self.core.has_exact_tools())
        })
    }

    pub(super) fn access_requests(&self) -> &[AccessRequest] {
        &self.requests
    }

    fn authorize(&self, service: &GovernedService) -> Result<(), ProductError> {
        authorize(service, &self.session, &self.requests)
    }

    fn set_statuses(&self, statuses: HostStatuses) -> Result<(), ProductError> {
        *self.statuses.lock().map_err(|_| unavailable())? = statuses;
        Ok(())
    }
}

fn authorize(
    service: &GovernedService,
    session: &GovernedPhySession,
    requests: &[AccessRequest],
) -> Result<(), ProductError> {
    service.check_session(session)?;
    service
        .catalog
        .authorize(&session.actor, requests)
        .map_err(policy_error)?;
    Ok(())
}

fn runtime(service: &GovernedService) -> Result<&ConfiguredRuntime, ProductError> {
    service.runtime.as_ref().ok_or_else(|| {
        ProductError::new(
            ProductErrorKind::Unavailable,
            "governed Context runtime is not configured",
        )
    })
}

fn invalid_delivery() -> ProductError {
    ProductError::invalid("Context receipt does not match the prepared delivery")
}

fn matches_receipt(operation: &MemoryDeliveryOperation, receipt: &MemoryDeliveryReceipt) -> bool {
    operation.stable_id == receipt.stable_id && operation.payload_digest == receipt.payload_digest
}
