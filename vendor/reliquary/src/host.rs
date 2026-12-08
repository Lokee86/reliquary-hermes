use crate::{
    OwnerId, OwnerKind, Phylactery, ProductError, ProductErrorKind, Rel, WorkspaceManagement,
};
use reliquary_runtime_gateway as runtime;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum OwnerGrant {
    ViewRel(OwnerId),
    OperateRel(OwnerId),
    ManageRel(OwnerId),
    ViewPhylactery(OwnerId),
    OperatePhylactery(OwnerId),
}

impl OwnerGrant {
    fn owner(self) -> OwnerId {
        match self {
            Self::ViewRel(id)
            | Self::OperateRel(id)
            | Self::ManageRel(id)
            | Self::ViewPhylactery(id)
            | Self::OperatePhylactery(id) => id,
        }
    }
    fn is_rel(self) -> bool {
        matches!(
            self,
            Self::ViewRel(_) | Self::OperateRel(_) | Self::ManageRel(_)
        )
    }
}

#[derive(Clone, Eq, PartialEq)]
struct MountedOwnerRecord {
    path: PathBuf,
    kind: OwnerKind,
    writable: bool,
    shared_phy: bool,
    mounted: bool,
    passphrase: Option<PassphraseMount>,
}

#[derive(Clone)]
struct PassphraseMount(Arc<reliquary_owner_session::PassphraseProtection>);

impl PartialEq for PassphraseMount {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for PassphraseMount {}

impl PassphraseMount {
    fn prepare(
        &self,
        path: &Path,
        writable: bool,
    ) -> Result<runtime::PreparedOwnerMount, ProductError> {
        Ok(runtime::Gateway::prepare_protected_rel_mount(
            path,
            self.0.owner(),
            self.0.key(),
            writable,
        )?)
    }
}

#[derive(Clone)]
pub struct Gateway {
    pub(crate) inner: runtime::Gateway,
    pub(crate) identity: Arc<runtime::IdentityLifecycle>,
    pub(crate) perception: Arc<runtime::PerceptionLifecycle>,
    pub(crate) dream_maintenance: Arc<runtime::DreamMaintenanceLifecycle>,
    mounted: Arc<Mutex<BTreeMap<OwnerId, MountedOwnerRecord>>>,
}

impl Default for Gateway {
    fn default() -> Self {
        Self::new()
    }
}

impl Gateway {
    pub fn new() -> Self {
        let inner = runtime::Gateway::new();
        let perception = Arc::new(inner.perception_lifecycle());
        let dream_maintenance = Arc::new(inner.dream_maintenance_lifecycle());
        Self {
            inner,
            identity: Arc::default(),
            perception,
            dream_maintenance,
            mounted: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }

    /// Set the configured runtime for Gateway-managed work. Entity comparisons use
    /// its Entity route, including when a previously recorded pair needs a new judgment.
    pub fn set_runtime(
        &self,
        runtime: Option<&crate::ConfiguredRuntime>,
    ) -> Result<(), ProductError> {
        self.set_identity_runtime(runtime)?;
        self.set_perception_runtime(runtime)
    }

    pub(crate) fn set_identity_runtime(
        &self,
        runtime: Option<&crate::ConfiguredRuntime>,
    ) -> Result<(), ProductError> {
        let endpoint = runtime.and_then(crate::ConfiguredRuntime::entity_endpoint);
        let route = runtime
            .map(|runtime| {
                blake3::Hash::from_bytes(runtime.processing_route_identity().entity_identity)
                    .to_hex()
                    .to_string()
            })
            .unwrap_or_default();
        Ok(self.identity.set_route(endpoint, route)?)
    }

    /// Bind the managed Perception and Dream routes for authorized REL and active PHY work.
    pub fn set_perception_runtime(
        &self,
        runtime: Option<&crate::ConfiguredRuntime>,
    ) -> Result<(), ProductError> {
        let dream = runtime.and_then(|runtime| {
            Some(runtime::DreamMaintenanceRoutes {
                dream: runtime.dream_endpoint()?,
                embedding: runtime.embedding_endpoint()?,
            })
        });
        self.dream_maintenance.set_routes(dream)?;
        let Some(runtime) = runtime else {
            return Ok(self.perception.set_routes(None)?);
        };
        use crate::diagnostics::{self, DiagnosticCode, DiagnosticDetail};
        use reliquary_switchboard::DecisionConsumer;
        let started = std::time::Instant::now();
        let routes = match (
            runtime.general_endpoint(),
            runtime.decision_endpoint_for(DecisionConsumer::ObservationContribution),
            runtime.decision_endpoint_for(DecisionConsumer::ObservationVerification),
            runtime.embedding_endpoint(),
        ) {
            (Some(general), Some(contribution), Some(verification), Some(embedding)) => {
                runtime::PerceptionRoutes {
                    general,
                    contribution,
                    verification,
                    embedding,
                    identity: runtime.processing_route_identity().perception,
                    embedding_identity: runtime.processing_route_identity().perception_embedding,
                }
            }
            routes => {
                self.perception.set_routes(None)?;
                let phase = match routes {
                    (None, ..) => "bind_general",
                    (_, None, ..) | (_, _, None, _) => "bind_general_decision",
                    _ => "bind_embedding",
                };
                diagnostics::report_deferred(
                    "perception",
                    phase,
                    &DiagnosticDetail::new(DiagnosticCode::RouteUnconfigured),
                    started.elapsed(),
                    None,
                );
                return Ok(());
            }
        };
        crate::error::observe("perception", "route_binding", || {
            Ok(self.perception.set_routes(Some(routes))?)
        })
    }

    /// Require optional host evidence for each admitted Perception owner.
    /// This policy survives runtime suspension and replacement. Ordinary Core
    /// consumers retain their existing behavior without installing a guard.
    pub fn set_perception_owner_guard(
        &self,
        guard: Arc<dyn Fn(OwnerId) -> bool + Send + Sync>,
    ) -> Result<(), ProductError> {
        let guard: Arc<dyn Fn(runtime::OwnerId) -> bool + Send + Sync> =
            Arc::new(move |owner| guard(owner.into()));
        self.dream_maintenance.set_owner_guard(guard.clone())?;
        Ok(self.perception.set_owner_guard(guard)?)
    }

    pub(crate) fn admit_perception(
        &self,
        instance: &Arc<runtime::Instance>,
        managed: Vec<runtime::OwnerId>,
    ) -> Result<(), ProductError> {
        Ok(self.perception.admit(instance, managed)?)
    }

    pub fn mount_rel(&self, rel: &Rel, writable: bool) -> Result<OwnerId, ProductError> {
        if let Some(protection) = rel.passphrase_protection() {
            return self.mount_passphrase_rel(rel.path(), writable, Arc::clone(protection));
        }
        self.mount_owner_path(rel.path(), OwnerKind::Rel, writable, Some(rel.owner_id()))
    }

    /// Unlock and mount a portable REL directly under a trusted host lease.
    pub fn mount_rel_with_passphrase(
        &self,
        path: impl AsRef<Path>,
        passphrase: &str,
        writable: bool,
        expected: Option<OwnerId>,
    ) -> Result<OwnerId, ProductError> {
        let path = path.as_ref();
        let protection = reliquary_owner_session::PassphraseProtection::unlock(path, passphrase)
            .map_err(reliquary_owner_session::OwnerSessionError::from)?;
        if expected.is_some_and(|owner| owner.as_bytes() != protection.owner().owner_id) {
            return Err(ProductError::new(
                ProductErrorKind::Verification,
                "encrypted REL owner does not match the requested owner",
            ));
        }
        self.mount_passphrase_rel(path, writable, Arc::new(protection))
    }

    fn mount_passphrase_rel(
        &self,
        path: &Path,
        writable: bool,
        protection: Arc<reliquary_owner_session::PassphraseProtection>,
    ) -> Result<OwnerId, ProductError> {
        let passphrase = PassphraseMount(protection);
        let prepared = passphrase.prepare(path, writable)?;
        self.install_mount(
            path,
            OwnerKind::Rel,
            writable,
            false,
            prepared,
            Some(passphrase),
        )
    }

    pub fn mount_phylactery(
        &self,
        phy: &Phylactery,
        writable: bool,
    ) -> Result<OwnerId, ProductError> {
        self.mount_owner_path(
            phy.path(),
            OwnerKind::Phylactery,
            writable,
            Some(phy.owner_id()),
        )
    }

    /// Admit and mount one owner on the same file handle. Hosts with a reviewed
    /// or persisted assignment supply its expected owner ID.
    pub fn mount_owner_path(
        &self,
        path: impl AsRef<Path>,
        kind: OwnerKind,
        writable: bool,
        expected_owner: Option<OwnerId>,
    ) -> Result<OwnerId, ProductError> {
        self.mount_path(path.as_ref(), kind, writable, false, expected_owner)
    }

    /// A trusted host registers a PHY shared with other host processes. Each
    /// read or write acquires the existing file lease for that operation.
    pub fn mount_shared_phylactery_path(
        &self,
        path: impl AsRef<Path>,
        writable: bool,
        expected_owner: Option<OwnerId>,
    ) -> Result<OwnerId, ProductError> {
        self.mount_path(
            path.as_ref(),
            OwnerKind::Phylactery,
            writable,
            true,
            expected_owner,
        )
    }

    fn mount_path(
        &self,
        path: &Path,
        kind: OwnerKind,
        writable: bool,
        shared_phy: bool,
        expected_owner: Option<OwnerId>,
    ) -> Result<OwnerId, ProductError> {
        let prepared = prepare_owner_mount(path, kind, writable, shared_phy, expected_owner)?;
        self.install_mount(path, kind, writable, shared_phy, prepared, None)
    }

    fn install_mount(
        &self,
        path: &Path,
        kind: OwnerKind,
        writable: bool,
        shared_phy: bool,
        prepared: runtime::PreparedOwnerMount,
        passphrase: Option<PassphraseMount>,
    ) -> Result<OwnerId, ProductError> {
        let mut mounted = self.mounted.lock().map_err(|_| {
            ProductError::new(
                ProductErrorKind::Unavailable,
                "mounted owner registry is unavailable",
            )
        })?;
        let id: OwnerId = self.inner.install_owner_mount(prepared)?.into();
        mounted.insert(
            id,
            MountedOwnerRecord {
                path: path.to_path_buf(),
                kind,
                writable,
                shared_phy,
                mounted: true,
                passphrase,
            },
        );
        Ok(id)
    }

    pub(crate) fn mount_protected_rel(
        &self,
        path: &Path,
        owner: reliquary_owner_session::ProtectedOwner,
        key: &reliquary_owner_session::ProtectionKey,
    ) -> Result<OwnerId, ProductError> {
        let mounted = self.mounted.lock().map_err(|_| {
            ProductError::new(
                ProductErrorKind::Unavailable,
                "mounted owner registry is unavailable",
            )
        })?;
        let id: OwnerId = OwnerId::from_bytes(owner.owner_id);
        if let Some(record) = mounted.get(&id).filter(|record| record.mounted) {
            if record.path != path || record.kind != OwnerKind::Rel {
                return Err(ProductError::new(
                    ProductErrorKind::Conflict,
                    "owner has a different active mount",
                ));
            }
            return Ok(id);
        }
        // The service serializes mount changes. Keep the registry available
        // to other owners while opening and verifying this protected file.
        drop(mounted);
        let prepared = runtime::Gateway::prepare_protected_rel_mount(path, owner, key, true)?;
        self.install_mount(path, OwnerKind::Rel, true, false, prepared, None)
    }

    pub(crate) fn quiesce(&self, owner: OwnerId) -> Result<(), ProductError> {
        self.quiesce_mount(owner, None)
    }

    pub(crate) fn detach_read_only_phylactery(&self, owner: OwnerId) -> Result<(), ProductError> {
        self.quiesce_mount(owner, Some(false))
    }

    fn detach_writable_phylactery(&self, owner: OwnerId) -> Result<(), ProductError> {
        self.quiesce_mount(owner, Some(true))
    }

    fn quiesce_mount(
        &self,
        owner: OwnerId,
        phy_writable: Option<bool>,
    ) -> Result<(), ProductError> {
        let mut mounted = self.mounted.lock().map_err(|_| {
            ProductError::new(
                ProductErrorKind::Unavailable,
                "mounted owner registry is unavailable",
            )
        })?;
        let record = mounted.get_mut(&owner).ok_or_else(|| {
            ProductError::new(ProductErrorKind::Unavailable, "owner is not registered")
        })?;
        if phy_writable == Some(true)
            && (record.kind != OwnerKind::Phylactery || !record.mounted || !record.writable)
        {
            return Err(ProductError::new(
                ProductErrorKind::Conflict,
                "owner must be a mounted writable PHY",
            ));
        }
        if phy_writable == Some(false) {
            self.inner.detach_read_only_phylactery(owner.into())?;
        } else {
            self.inner.quiesce_owner(owner.into())?;
        }
        record.mounted = false;
        Ok(())
    }

    pub(crate) fn reopen(&self, owner: OwnerId) -> Result<(), ProductError> {
        let record = self
            .mounted
            .lock()
            .map_err(|_| {
                ProductError::new(
                    ProductErrorKind::Unavailable,
                    "mounted owner registry is unavailable",
                )
            })?
            .get(&owner)
            .cloned()
            .ok_or_else(|| {
                ProductError::new(ProductErrorKind::Unavailable, "owner is not registered")
            })?;
        if record.mounted {
            return Err(ProductError::new(
                ProductErrorKind::Conflict,
                "owner is already mounted",
            ));
        }
        let prepared = match &record.passphrase {
            Some(key) => key.prepare(&record.path, record.writable)?,
            None => prepare_owner_mount(
                &record.path,
                record.kind,
                record.writable,
                record.shared_phy,
                Some(owner),
            )?,
        };
        let mut mounted = self.mounted.lock().map_err(|_| {
            ProductError::new(
                ProductErrorKind::Unavailable,
                "mounted owner registry is unavailable",
            )
        })?;
        let current = mounted
            .get_mut(&owner)
            .filter(|current| **current == record)
            .ok_or_else(|| {
                ProductError::new(
                    ProductErrorKind::Conflict,
                    "owner registration changed before reopen",
                )
            })?;
        self.inner.install_owner_mount(prepared)?;
        current.mounted = true;
        Ok(())
    }

    pub(crate) fn record(
        &self,
        owner: OwnerId,
    ) -> Result<(PathBuf, OwnerKind, bool), ProductError> {
        let record = self
            .mounted
            .lock()
            .map_err(|_| {
                ProductError::new(
                    ProductErrorKind::Unavailable,
                    "mounted owner registry is unavailable",
                )
            })?
            .get(&owner)
            .cloned()
            .ok_or_else(|| {
                ProductError::new(ProductErrorKind::Unavailable, "owner is not registered")
            })?;
        Ok((record.path, record.kind, record.mounted))
    }

    pub(crate) fn open_quiesced_rel(&self, owner: OwnerId) -> Result<Rel, ProductError> {
        let record = self
            .mounted
            .lock()
            .map_err(|_| {
                ProductError::new(
                    ProductErrorKind::Unavailable,
                    "mounted owner registry is unavailable",
                )
            })?
            .get(&owner)
            .cloned()
            .ok_or_else(|| {
                ProductError::new(ProductErrorKind::Unavailable, "owner is not registered")
            })?;
        if record.mounted {
            return Err(ProductError::new(
                ProductErrorKind::Conflict,
                "owner must be quiesced before independent verification",
            ));
        }
        if record.kind != OwnerKind::Rel {
            return Err(ProductError::new(
                ProductErrorKind::WrongFormat,
                "management owner is not REL",
            ));
        }
        match record.passphrase {
            Some(key) => Rel::open_protected(&record.path, key.0),
            None => Rel::open(&record.path),
        }
    }
}

fn prepare_owner_mount(
    path: &Path,
    kind: OwnerKind,
    writable: bool,
    shared_phy: bool,
    expected: Option<OwnerId>,
) -> Result<runtime::PreparedOwnerMount, ProductError> {
    use runtime::OwnerMountMode::*;
    let mode = match (kind, writable, shared_phy) {
        (OwnerKind::Rel, false, _) => ReadOnlyRel,
        (OwnerKind::Rel, true, _) => WritableRel,
        (OwnerKind::Phylactery, false, false) => ReadOnlyPhy,
        (OwnerKind::Phylactery, true, false) => WritablePhy,
        (OwnerKind::Phylactery, false, true) => SharedReadOnlyPhy,
        (OwnerKind::Phylactery, true, true) => SharedWritablePhy,
    };
    Ok(runtime::Gateway::prepare_owner_mount(
        path,
        mode,
        expected.map(Into::into),
    )?)
}

#[path = "host_admission.rs"]
mod admission;
pub use admission::{
    HostAdmissionAdapter, HostAdmissionControl, HostCredentialBinding, TrustedHostAdmission,
};
#[path = "host_instance.rs"]
mod instance;
pub use instance::{ConversationQueue, Instance};
pub use runtime::PhyPerceptionWorker;

impl Instance {
    /// Admit the explicitly active PHY for local Perception on its writable mount.
    /// Stop the handle before switching owners or detaching the mount.
    pub fn start_phy_perception(&self, phy: OwnerId) -> Result<PhyPerceptionWorker, ProductError> {
        self.require(OwnerGrant::OperatePhylactery(phy))?;
        Ok(self.gateway.inner.start_phy_perception(
            &self.gateway.perception,
            self.inner.clone(),
            phy.into(),
        )?)
    }
}

#[path = "host_entity_review.rs"]
mod entity_review;
pub use entity_review::{EntityReviewAuthority, EntityReviewSession};

#[path = "host_context.rs"]
pub(crate) mod context;
#[path = "host_ego.rs"]
pub(crate) mod ego;
#[path = "host_external_source.rs"]
pub(crate) mod external_source;
#[path = "host_project_source.rs"]
pub(crate) mod project_source;
