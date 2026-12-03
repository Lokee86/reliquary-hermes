//! Launch only an accepted, exact copied import under service-held owner leases.

use super::*;
use crate::{OwnerProcessingJob, ProcessOptions};
use reliquary_runtime_gateway::{GatewayError, ProcessingPublicationFence};
use std::collections::BTreeMap;
use std::sync::Arc;

mod controls;
#[cfg(test)]
mod tests;

#[derive(Default)]
pub(super) struct ProcessingJobs(Mutex<BTreeMap<OwnerId, RunningImport>>);

struct RunningImport {
    import_id: String,
    job: OwnerProcessingJob,
}

impl GovernedService {
    pub(super) fn work_status<T>(
        &self,
        session: &GovernedPhySession,
        target: GovernedRelTarget,
        stop: bool,
        publish: impl FnOnce(Value) -> T,
    ) -> Result<T, ProductError> {
        let action = if stop {
            Permission::StopWork
        } else {
            Permission::ViewWork
        };
        let requests = [target.request(action)];
        let jobs = self.processing.0.lock().map_err(|_| unavailable())?;
        self.publish(session, &requests, || {
            let job = jobs
                .get(&target.owner)
                .filter(|active| !active.job.is_finished());
            if stop && let Some(active) = job {
                active.job.request_stop();
            }
            publish(serde_json::json!({
                "import_id": job.map(|active| active.import_id.as_str()),
                "running": job.is_some(),
                "stop_requested": stop && job.is_some(),
            }))
        })
    }

    pub(super) fn resume_capture<T>(
        &self,
        session: &GovernedPhySession,
        target: GovernedRelTarget,
        import_id: &str,
        source: Option<&GovernedSourceIdentity>,
        publish: impl FnOnce(Value) -> T,
    ) -> Result<T, ProductError> {
        if source.is_some() && session.host_login.is_none() {
            return Err(denied());
        }
        let (profile, default_principal) = self.canonical_capture_identity();
        let (profile, principal) = source
            .map(|source| (source.profile.as_str(), source.principal.as_str()))
            .unwrap_or((&profile, &default_principal));
        let (value, requests) = self.start_member_import(
            session,
            target,
            import_id,
            profile,
            principal,
            Permission::AdmitWork,
        )?;
        self.publish(session, &requests, || publish(value))
    }

    pub(super) fn process_accepted_capture(
        &self,
        session: &GovernedPhySession,
        target: GovernedRelTarget,
        import_id: &str,
        profile: &str,
        principal: &str,
    ) {
        if self.runtime.is_some() {
            // Staging already succeeded. The receipt remains the recovery point
            // if a route, destination or worker lease is presently unavailable.
            let _ = self.start_member_import(
                session,
                target,
                import_id,
                profile,
                principal,
                Permission::CaptureTurn,
            );
        }
    }

    fn start_member_import(
        &self,
        session: &GovernedPhySession,
        target: GovernedRelTarget,
        import_id: &str,
        profile: &str,
        principal: &str,
        permission: Permission,
    ) -> Result<(Value, Vec<AccessRequest>), ProductError> {
        self.check_session(session)?;
        let mut requests = vec![target.request(permission)];
        self.catalog
            .authorize(&session.actor, &requests)
            .map_err(policy_error)?;
        self.ensure_mounted(target.owner)?;
        let mut grants = vec![OwnerGrant::ViewRel(target.owner)];
        if self.phy_is_mounted(session.phy()) {
            grants.push(OwnerGrant::ViewPhylactery(session.phy()));
        }
        let reader = self.instance_with_principal(principal, grants)?;
        let accepted = self
            .accepted_import(&reader, target.owner, Some(import_id), profile, principal)?
            .ok_or_else(|| {
                ProductError::invalid("no accepted copied import matches this receipt")
            })?;
        if let Some(destination) = accepted.destination {
            if destination != session.phy() {
                return Err(denied());
            }
            requests.push(phy_request(session, Permission::OperatePhy));
        }
        self.catalog
            .authorize(&session.actor, &requests)
            .map_err(policy_error)?;
        let fence = self.scoped_publication_fence(session, &requests);
        let result = self.launch_import(target.owner, principal, accepted, fence, false)?;
        Ok((result, requests))
    }

    /// Guard an existing runtime writer using the exact admitted service operation.
    pub(super) fn scoped_publication_fence(
        &self,
        session: &GovernedPhySession,
        requests: &[AccessRequest],
    ) -> ProcessingPublicationFence {
        let catalog = self.catalog.clone();
        let writes = Arc::clone(&self.writes);
        let session = session.clone();
        let publication_requests = requests.to_vec();
        Arc::new(move |publish| {
            let _writes = writes.lock().map_err(|_| GatewayError::RegistryPoisoned)?;
            catalog
                .with_authorized_publication(&session.actor, &publication_requests, |_| {
                    if !session.is_unexpired() {
                        return Err(GatewayError::CredentialRevoked);
                    }
                    publish();
                    Ok(())
                })
                .map_err(|_| GatewayError::CredentialRevoked)?
        })
    }

    /// Reopen only canonical captures whose original destination is still
    /// registered and configured. The current open import is the durable queue.
    pub(super) fn resume_registered_imports(&self) {
        if self.runtime.is_none() {
            return;
        }
        let Ok(recovery) = self.catalog.trusted_recovery_actor() else {
            return;
        };
        let Ok(policy) = self.catalog.snapshot(&recovery) else {
            return;
        };
        if policy.recovery_review_required {
            return;
        }
        let (profile, principal) = self.canonical_capture_identity();
        let phys: Vec<_> = policy
            .members
            .values()
            .filter(|member| !member.revoked)
            .filter_map(|member| {
                member
                    .phy
                    .map(|owner| OwnerId::from_bytes(owner.as_bytes()))
            })
            .filter(|owner| self.phy_is_mounted(*owner))
            .map(OwnerGrant::ViewPhylactery)
            .collect();
        for owner in policy.rels {
            let owner = OwnerId::from_bytes(owner.as_bytes());
            if self.ensure_mounted(owner).is_err() {
                continue;
            }
            let mut grants = vec![OwnerGrant::ViewRel(owner)];
            grants.extend(phys.iter().copied());
            let Ok(reader) = self.instance_with_principal(&principal, grants) else {
                continue;
            };
            let Ok(Some(accepted)) =
                self.accepted_import(&reader, owner, None, &profile, &principal)
            else {
                continue;
            };
            let catalog = self.catalog.clone();
            let writes = Arc::clone(&self.writes);
            let destination = accepted
                .destination
                .map(|owner| PhyOwnerId::from_bytes(owner.as_bytes()));
            let fence: ProcessingPublicationFence = Arc::new(move |publish| {
                let _writes = writes.lock().map_err(|_| GatewayError::RegistryPoisoned)?;
                catalog
                    .with_registered_processing(
                        &recovery,
                        RelOwnerId::from_bytes(owner.as_bytes()),
                        destination,
                        publish,
                    )
                    .map_err(|_| GatewayError::CredentialRevoked)
            });
            let _ = self.launch_import(owner, &principal, accepted, fence, true);
        }
    }

    fn launch_import(
        &self,
        owner: OwnerId,
        principal: &str,
        accepted: AcceptedImport,
        fence: ProcessingPublicationFence,
        recover_retry: bool,
    ) -> Result<Value, ProductError> {
        if accepted.complete {
            return Ok(serde_json::json!({"import_id": accepted.id, "state": "ready"}));
        }
        let runtime = self.runtime.as_ref().ok_or_else(|| {
            ProductError::new(
                ProductErrorKind::Unavailable,
                "governed capture processing runtime is not configured",
            )
        })?;
        let mut jobs = self.processing.0.lock().map_err(|_| unavailable())?;
        if let Some(active) = jobs.get(&owner).filter(|entry| !entry.job.is_finished()) {
            if active.import_id == accepted.id {
                return Ok(serde_json::json!({"import_id": accepted.id, "state": "running"}));
            }
            return Err(ProductError::new(
                ProductErrorKind::Conflict,
                "owner processing is already active",
            ));
        }
        jobs.remove(&owner);
        self.permit_import_dispatch(owner, &accepted, &fence, recover_retry)?;
        let mut grants = vec![OwnerGrant::OperateRel(owner)];
        if let Some(phy) = accepted.destination {
            grants.push(OwnerGrant::OperatePhylactery(phy));
        }
        let mut instance = self.instance_with_principal(principal, grants)?;
        Arc::make_mut(&mut instance.inner).bind_processing_publication(fence);
        let job = instance.start_processing(
            owner,
            runtime,
            ProcessOptions {
                import_id: Some(accepted.id.clone()),
                destination: accepted.destination,
                ..ProcessOptions::default()
            },
        )?;
        let result = serde_json::json!({"import_id": accepted.id, "state": "running"});
        jobs.insert(
            owner,
            RunningImport {
                import_id: accepted.id,
                job,
            },
        );
        Ok(result)
    }

    fn accepted_import(
        &self,
        instance: &Instance,
        owner: OwnerId,
        import_id: Option<&str>,
        profile: &str,
        principal: &str,
    ) -> Result<Option<AcceptedImport>, ProductError> {
        let namespace = copied_scope(profile, "processing".into())?.namespace(principal);
        Ok(instance
            .inner
            .accepted_copied_import(owner.into(), import_id, &namespace)?
            .map(|(id, destination, complete)| AcceptedImport {
                id,
                destination: destination.map(Into::into),
                complete,
                namespace,
            }))
    }

    fn canonical_capture_identity(&self) -> (String, String) {
        let profile = self.profile().to_string();
        let principal = format!("governed:{profile}");
        (profile, principal)
    }

    fn phy_is_mounted(&self, owner: OwnerId) -> bool {
        self.gateway
            .record(owner)
            .is_ok_and(|(_, kind, mounted)| kind == OwnerKind::Phylactery && mounted)
    }
}

struct AcceptedImport {
    id: String,
    destination: Option<OwnerId>,
    complete: bool,
    namespace: String,
}
