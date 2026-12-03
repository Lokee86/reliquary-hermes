//! Durable per-owner controls over the service's existing processing dispatch.

use super::*;
use crate::{
    ImportRetryTarget, SourceProcessingAction, SourceProcessingControls, SourceProcessingOutcome,
    SourceProcessingRequest,
};

impl GovernedService {
    pub(in crate::governance_service) fn work_controls<T>(
        &self,
        session: &GovernedPhySession,
        target: GovernedRelTarget,
        publish: impl FnOnce(Value) -> T,
    ) -> Result<T, ProductError> {
        let (controls, instance, requests) =
            self.member_controls(session, target, Permission::ViewWork)?;
        let jobs = self.processing.0.lock().map_err(|_| unavailable())?;
        let busy = jobs
            .get(&target.owner)
            .is_some_and(|entry| !entry.job.is_finished());
        let mut status = controls.status(&instance, target.owner, busy)?;
        status.can_resume &= !busy;
        let value = encode(status)?;
        self.publish(session, &requests, || publish(value))
    }

    pub(in crate::governance_service) fn control_work<T>(
        &self,
        session: &GovernedPhySession,
        target: GovernedRelTarget,
        request: SourceProcessingRequest,
        source: Option<&GovernedSourceIdentity>,
        publish: impl FnOnce(Value) -> T,
    ) -> Result<T, ProductError> {
        if source.is_some() && session.host_login.is_none() {
            return Err(denied());
        }
        let permission = match request.action {
            SourceProcessingAction::Pause => Permission::PauseWork,
            SourceProcessingAction::Resume => Permission::ResumeWork,
            SourceProcessingAction::Retry { .. } => Permission::RetryWork,
        };
        let (controls, instance, requests) =
            self.member_controls(session, target, permission.clone())?;
        let (profile, principal) = self.canonical_capture_identity();
        let (profile, principal) = source
            .map(|source| (source.profile.as_str(), source.principal.as_str()))
            .unwrap_or((&profile, &principal));
        let namespace = copied_scope(profile, "processing".into())?.namespace(principal);

        let (result, import_id) = {
            let jobs = self.processing.0.lock().map_err(|_| unavailable())?;
            let _writes = self.writes.lock().map_err(|_| unavailable())?;
            if let SourceProcessingAction::Retry { target: retry } = &request.action
                && self
                    .accepted_import(
                        &instance,
                        target.owner,
                        Some(&retry.import_id),
                        profile,
                        principal,
                    )?
                    .is_none()
            {
                return Err(stale_work());
            }
            let job = jobs.get(&target.owner).map(|entry| &entry.job);
            let resume = if matches!(request.action, SourceProcessingAction::Resume) {
                self.accepted_import(&instance, target.owner, None, profile, principal)?
                    .map(|accepted| accepted.id)
            } else {
                None
            };
            self.publish(session, &requests, || {
                let receipt =
                    controls.command_exact(&instance, target.owner, request, job, |retry| {
                        verify_retry_source(&instance, target.owner, &namespace, retry)
                    })?;
                let next = match receipt.outcome {
                    SourceProcessingOutcome::Resumed => resume,
                    SourceProcessingOutcome::Requeued => {
                        receipt.target.as_ref().map(|retry| retry.import_id.clone())
                    }
                    _ => None,
                };
                Ok::<_, ProductError>((publish(encode(receipt)?), next))
            })??
        };
        if let Some(import_id) = import_id {
            // The durable receipt describes the completed control change.
            // Dispatch rechecks current policy and the same journal separately.
            let _ = self
                .start_member_import(session, target, &import_id, profile, principal, permission);
        }
        Ok(result)
    }

    pub(super) fn permit_import_dispatch(
        &self,
        owner: OwnerId,
        accepted: &AcceptedImport,
        fence: &ProcessingPublicationFence,
        recover_retry: bool,
    ) -> Result<(), ProductError> {
        let (controls, instance) = self.owner_controls(owner, accepted.destination)?;
        let permits = if recover_retry {
            let mut result = None;
            fence(&mut || {
                result = Some(controls.permits_dispatch(&instance, owner, |retry| {
                    if retry.import_id != accepted.id {
                        return Err(stale_work());
                    }
                    verify_retry_source(&instance, owner, &accepted.namespace, retry)
                }));
            })?;
            result.ok_or_else(unavailable)??
        } else {
            controls.permits_dispatch_read_only(&instance, owner)?
        };
        if !permits {
            return Err(ProductError::new(
                ProductErrorKind::Conflict,
                "source processing is paused or requires retry reconciliation",
            ));
        }
        Ok(())
    }

    fn member_controls(
        &self,
        session: &GovernedPhySession,
        target: GovernedRelTarget,
        permission: Permission,
    ) -> Result<(SourceProcessingControls, Instance, Vec<AccessRequest>), ProductError> {
        let phy = self.phy_is_mounted(session.phy()).then_some(session.phy());
        let mut requests = vec![target.request(permission)];
        if phy.is_some() {
            requests.push(phy_request(session, Permission::OperatePhy));
        }
        self.catalog
            .authorize(&session.actor, &requests)
            .map_err(policy_error)?;
        self.ensure_mounted(target.owner)?;
        let (controls, instance) = self.owner_controls(target.owner, phy)?;
        Ok((controls, instance, requests))
    }

    fn owner_controls(
        &self,
        owner: OwnerId,
        phy: Option<OwnerId>,
    ) -> Result<(SourceProcessingControls, Instance), ProductError> {
        let (profile, principal) = self.canonical_capture_identity();
        let mut grants = vec![OwnerGrant::OperateRel(owner)];
        if let Some(phy) = phy {
            grants.push(OwnerGrant::OperatePhylactery(phy));
        }
        let instance = self.instance_with_principal(&principal, grants)?;
        let controls = SourceProcessingControls::new(&self.directory, profile, principal);
        Ok((controls, instance))
    }
}

fn verify_retry_source(
    instance: &Instance,
    owner: OwnerId,
    namespace: &str,
    retry: &ImportRetryTarget,
) -> Result<(), ProductError> {
    let accepted =
        instance
            .inner
            .accepted_copied_import(owner.into(), Some(&retry.import_id), namespace)?;
    if accepted.is_none_or(|(_, _, complete)| complete) {
        return Err(stale_work());
    }
    Ok(())
}

fn stale_work() -> ProductError {
    ProductError::new(
        ProductErrorKind::Stale,
        "processing retry source is unavailable",
    )
}
