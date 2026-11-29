//! Live mount staging and publication of accepted assignments.
use super::{
    Admissions, Gateway, HostCredentialBinding, OwnerGrant, OwnerId, OwnerKind, Path,
    ProductErrorKind, RegisteredOwner, Registry, RegistryError, SwitchChanges, SwitchReview,
    SwitchStatus, Topology, TrustedHostAdmission, owner_error, owner_file, store,
    topology::{ReviewedOwner, check_wire_size, verify_path},
};
use std::collections::BTreeSet;

const STALE: RegistryError = RegistryError::Conflict("owner_switch_stale");
const CHANGED: RegistryError = RegistryError::Conflict("mounted_owner_changed");
const RECOVERY_REQUIRED: RegistryError =
    RegistryError::Unavailable("owner_switch_recovery_required");
type StagedMount = (OwnerId, OwnerKind);

impl Registry {
    pub(crate) fn switch_status(&self) -> Result<SwitchStatus, RegistryError> {
        self.require_current()?;
        Ok(self.topology.status())
    }

    pub(crate) fn review_switch(
        &self,
        changes: SwitchChanges<std::path::PathBuf>,
    ) -> Result<SwitchReview, RegistryError> {
        self.require_current()?;
        changes.verify_project_ids()?;
        let changes = changes.map(|path, kind| self.review_owner(&path, kind))?;
        self.topology.next(&changes)?;
        let review = SwitchReview {
            generation: self.topology.generation,
            changes,
        };
        check_wire_size(&review)?;
        Ok(review)
    }

    pub(crate) fn apply_switch(
        &mut self,
        review: SwitchReview,
    ) -> Result<SwitchStatus, RegistryError> {
        self.require_current()?;
        if review.generation != self.topology.generation {
            return Err(STALE);
        }
        review.changes.verify_project_ids()?;
        let changes = review.changes.map(|expected, _| {
            Ok(ReviewedOwner {
                path: owner_file(&expected.path)?,
                owner_id: expected.owner_id,
            })
        })?;
        let next = self.topology.next(&changes)?;
        if next == self.topology {
            return self.switch_status();
        }

        // Staged management admissions must wait for the new topology to commit.
        self.phy_perception_worker.take();
        self.ego_worker.take();
        self.ego_approval.take();
        if self.perception_runtime.is_some() {
            self.gateway
                .set_perception_runtime(None)
                .map_err(owner_error)?;
        }
        let result = self.commit_switch(next);
        if !self.fenced {
            self.resume_ego_worker();
            if let Some((_, runtime)) = &self.perception_runtime {
                if self.gateway.set_perception_runtime(Some(runtime)).is_err()
                    || self.resume_phy_perception().is_err()
                {
                    self.fence();
                    return Err(RECOVERY_REQUIRED);
                }
            }
        }
        result
    }

    fn commit_switch(&mut self, next: Topology) -> Result<SwitchStatus, RegistryError> {
        let mut staged = Vec::new();
        let (mounted_rels, admissions) = match self.stage_switch(&next, &mut staged) {
            Ok(staged) => staged,
            Err(error) => return Err(self.abort_switch(&staged, error)),
        };

        // The process lease excludes other registry writers. A missing or
        // different file still requires recovery, never an overwrite from RAM.
        if !store::read::<Topology>(&self.topology_path, store::MAX_TOPOLOGY_BYTES)
            .is_ok_and(|disk| disk.as_ref() == Some(&self.topology))
        {
            self.fence();
            return Err(self.abort_switch(&staged, RECOVERY_REQUIRED));
        }
        if let Err(error) = store::replace(&self.topology_path, &next) {
            let durable = store::read::<Topology>(&self.topology_path, store::MAX_TOPOLOGY_BYTES)
                .and_then(|disk| {
                    store::sync_parent(&self.topology_path)?;
                    Ok(disk)
                })
                .ok()
                .flatten();
            match durable.as_ref() {
                Some(disk) if disk == &next => {}
                Some(disk) if disk == &self.topology => {
                    return Err(self.abort_switch(&staged, error));
                }
                _ => {
                    self.fence();
                    return Err(self.abort_switch(&staged, RECOVERY_REQUIRED));
                }
            }
        }

        let previous_phy = self.active_phy();
        let previous_admissions = std::mem::replace(&mut self.admissions, admissions);
        self.active_phy_recall.invalidate();
        self.active_phy_recall = reliquary_memory::ActivePhyRecall::new(next.active_phy);
        self.topology = next;
        self.mounted_rels = mounted_rels;

        let detached = if previous_phy != self.active_phy() {
            if let Some((actor, control)) = &previous_admissions.phy_actor {
                control
                    .quiesce_writable_phylactery(actor, previous_phy)
                    .map_err(owner_error)
            } else {
                previous_admissions
                    .provider_control
                    .detach_read_only_phylactery(previous_phy)
                    .map_err(owner_error)
            }
        } else {
            Ok(())
        };
        let revoked = previous_admissions.revoke(&self.credential);
        if revoked.and(detached).is_err() {
            self.fence();
            return Err(RECOVERY_REQUIRED);
        }
        self.switch_status()
    }

    fn review_owner(&self, path: &Path, kind: OwnerKind) -> Result<ReviewedOwner, RegistryError> {
        let path = owner_file(path)?;
        // Root's independent verification can report a writer conflict for a
        // path already held by our Gateway. That mount is our evidence there.
        for (&owner_id, owner) in &self.topology.owners {
            if owner.path == path
                && (owner_id == self.active_phy() || self.mounted_rels.contains(&owner_id))
            {
                if owner.kind != kind {
                    return Err(RegistryError::Invalid("wrong_owner_kind"));
                }
                return Ok(ReviewedOwner { path, owner_id });
            }
        }
        verify_path(&path, kind)
    }

    fn stage_switch(
        &self,
        next: &Topology,
        staged: &mut Vec<StagedMount>,
    ) -> Result<(BTreeSet<OwnerId>, Admissions), RegistryError> {
        let mut mounted_rels = self.mounted_rels.clone();
        for owner in std::iter::once(next.main_rel)
            .chain(next.projects.values().map(|project| project.rel_id))
        {
            if mounted_rels.insert(owner) {
                staged.push(mount_registered(
                    &self.gateway,
                    owner,
                    &next.owners[&owner],
                    next.writable_rel(owner),
                    false,
                )?);
            }
        }
        if next.active_phy != self.active_phy() {
            staged.push(mount_registered(
                &self.gateway,
                next.active_phy,
                &next.owners[&next.active_phy],
                self.writable_phy(),
                self.shared_phy,
            )?);
        }
        let admissions = Admissions::new(
            &self.gateway,
            next,
            &mounted_rels,
            &self.credential,
            self.writable_phy(),
        )?;
        admissions.declare_project_dependencies(next)?;
        Ok((mounted_rels, admissions))
    }

    fn abort_switch(&mut self, staged: &[StagedMount], error: RegistryError) -> RegistryError {
        if discard_mounts(&self.gateway, &self.credential, staged, self.writable_phy()).is_err() {
            self.fence();
            return RECOVERY_REQUIRED;
        }
        error
    }
}

impl Admissions {
    pub(super) fn new(
        gateway: &Gateway,
        topology: &Topology,
        rels: &BTreeSet<OwnerId>,
        credential: &str,
        writable_phy: bool,
    ) -> Result<Self, RegistryError> {
        let (dashboard, dashboard_control) =
            TrustedHostAdmission::new([HostCredentialBinding::new(
                topology.active_phy.to_string(),
                credential,
                rels.iter().copied().map(|id| {
                    if topology.writable_rel(id) {
                        OwnerGrant::ManageRel(id)
                    } else {
                        OwnerGrant::ViewRel(id)
                    }
                }),
            )])
            .install(gateway)
            .map_err(owner_error)?;
        let dashboard_actor = dashboard.authenticate(credential).map_err(owner_error)?;
        let rel_grants = || {
            rels.iter().copied().map(|id| {
                if topology.writable_rel(id) {
                    OwnerGrant::OperateRel(id)
                } else {
                    OwnerGrant::ViewRel(id)
                }
            })
        };
        let (provider, provider_control) = TrustedHostAdmission::new([HostCredentialBinding::new(
            &topology.principal_id,
            credential,
            rel_grants().chain([OwnerGrant::ViewPhylactery(topology.active_phy)]),
        )])
        .install(gateway)
        .map_err(owner_error)?;
        let provider_instance = provider.authenticate(credential).map_err(owner_error)?;
        let phy_actor = if writable_phy {
            let (admission, control) = TrustedHostAdmission::new([HostCredentialBinding::new(
                &topology.principal_id,
                credential,
                rel_grants().chain([OwnerGrant::OperatePhylactery(topology.active_phy)]),
            )])
            .install(gateway)
            .map_err(owner_error)?;
            Some((
                admission.authenticate(credential).map_err(owner_error)?,
                control,
            ))
        } else {
            None
        };
        Ok(Self {
            provider,
            provider_instance,
            provider_control,
            dashboard_actor,
            dashboard_control,
            phy_actor,
        })
    }

    pub(super) fn declare_project_dependencies(
        &self,
        topology: &Topology,
    ) -> Result<(), RegistryError> {
        if !topology.persistent_agent() || topology.projects.is_empty() {
            return Ok(());
        }
        let primary = self
            .dashboard_actor
            .workspace_management(topology.main_rel)
            .map_err(owner_error)?;
        let current = primary.rel_dependencies().map_err(owner_error)?;
        let mut dependencies = current
            .dependencies
            .iter()
            .copied()
            .collect::<BTreeSet<_>>();
        dependencies.extend(topology.projects.values().map(|owner| owner.rel_id));
        if dependencies.len() != current.dependencies.len() {
            primary
                .replace_rel_dependencies(
                    current.generation,
                    &dependencies.into_iter().collect::<Vec<_>>(),
                )
                .map_err(owner_error)?;
        }
        Ok(())
    }

    pub(super) fn revoke(&self, credential: &str) -> Result<(), RegistryError> {
        let provider = self.provider_control.revoke(credential);
        let dashboard = self.dashboard_control.revoke(credential);
        let phy = self
            .phy_actor
            .as_ref()
            .map_or(Ok(()), |(_, control)| control.revoke(credential));
        provider.and(dashboard).and(phy).map_err(owner_error)
    }
}

pub(super) fn mount_on_startup(
    gateway: &Gateway,
    topology: &Topology,
    writable_phy: bool,
    shared_phy: bool,
) -> Result<BTreeSet<OwnerId>, RegistryError> {
    mount_registered(
        gateway,
        topology.active_phy,
        &topology.owners[&topology.active_phy],
        writable_phy,
        shared_phy,
    )?;
    let mut rels = BTreeSet::new();
    for (&owner, entry) in &topology.owners {
        if entry.kind != OwnerKind::Rel {
            continue;
        }
        match mount_registered(gateway, owner, entry, topology.writable_rel(owner), false) {
            Ok(_) => {
                rels.insert(owner);
            }
            Err(error) if topology.current_rel(owner) => return Err(error),
            Err(_) => {}
        }
    }
    Ok(rels)
}

fn mount_registered(
    gateway: &Gateway,
    expected: OwnerId,
    owner: &RegisteredOwner,
    writable: bool,
    shared_phy: bool,
) -> Result<StagedMount, RegistryError> {
    let path = owner_file(&owner.path)?;
    if path != owner.path {
        return Err(CHANGED);
    }
    let mounted = if shared_phy {
        gateway.mount_shared_phylactery_path(&path, writable, Some(expected))
    } else {
        gateway.mount_owner_path(&path, owner.kind, writable, Some(expected))
    }
    .map_err(|error| match error.kind() {
        ProductErrorKind::Admission => CHANGED,
        _ => owner_error(error),
    })?;
    Ok((mounted, owner.kind))
}

fn discard_mounts(
    gateway: &Gateway,
    credential: &str,
    staged: &[StagedMount],
    writable_phy: bool,
) -> Result<(), RegistryError> {
    if staged.is_empty() {
        return Ok(());
    }
    let grants = staged.iter().map(|&(owner, kind)| match kind {
        OwnerKind::Rel => OwnerGrant::ManageRel(owner),
        OwnerKind::Phylactery if writable_phy => OwnerGrant::OperatePhylactery(owner),
        OwnerKind::Phylactery => OwnerGrant::ViewPhylactery(owner),
    });
    let (adapter, control) =
        TrustedHostAdmission::new([HostCredentialBinding::new("setup", credential, grants)])
            .install(gateway)
            .map_err(owner_error)?;
    let cleanup = adapter.authenticate(credential).map_err(owner_error)?;
    let mut result = Ok(());
    for &(owner, kind) in staged.iter().rev() {
        let removed = match kind {
            OwnerKind::Rel => cleanup
                .workspace_management(owner)
                .and_then(|rel| rel.quiesce()),
            OwnerKind::Phylactery if writable_phy => {
                control.quiesce_writable_phylactery(&cleanup, owner)
            }
            OwnerKind::Phylactery => control.detach_read_only_phylactery(owner),
        };
        result = result.and(removed.map_err(owner_error));
    }
    result
}
