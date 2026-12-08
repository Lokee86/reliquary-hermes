//! Drive Dream maintenance on quiet mounted owners under the normal processing lease.
use super::*;
use crate::{
    diagnostics::{self, OperationReference},
    insomnia_worker::now_ns,
    instance_processing::{PROCESSING_LEASE, ProcessingLease, processing_diagnostic},
    live_processing::maintenance::{DreamMaintenanceRoutes, MaintenanceCursor, MaintenanceStep},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Condvar, Weak,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const POLL: Duration = Duration::from_millis(250);
const BACKOFF: Duration = Duration::from_secs(2);
type OwnerGuard = Arc<dyn Fn(OwnerId) -> bool + Send + Sync>;

struct Admission {
    instance: Weak<Instance>,
    owners: Vec<(OwnerId, bool)>,
}

struct Control {
    gateway: Gateway,
    routes: RwLock<Option<Arc<DreamMaintenanceRoutes>>>,
    guard: RwLock<Option<OwnerGuard>>,
    admissions: Mutex<Vec<Admission>>,
    wake: Condvar,
    stopped: AtomicBool,
}

pub struct DreamMaintenanceLifecycle {
    control: Arc<Control>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl Gateway {
    pub fn dream_maintenance_lifecycle(&self) -> DreamMaintenanceLifecycle {
        DreamMaintenanceLifecycle {
            control: Arc::new(Control {
                gateway: self.clone(),
                routes: RwLock::new(None),
                guard: RwLock::new(None),
                admissions: Mutex::new(Vec::new()),
                wake: Condvar::new(),
                stopped: AtomicBool::new(false),
            }),
            worker: Mutex::new(None),
        }
    }
}

impl DreamMaintenanceLifecycle {
    pub fn set_routes(&self, routes: Option<DreamMaintenanceRoutes>) -> Result<(), GatewayError> {
        let enabled = routes.is_some();
        *self
            .control
            .routes
            .write()
            .map_err(|_| GatewayError::RegistryPoisoned)? = routes.map(Arc::new);
        if enabled {
            let mut worker = self
                .worker
                .lock()
                .map_err(|_| GatewayError::RegistryPoisoned)?;
            if worker
                .as_ref()
                .is_none_or(std::thread::JoinHandle::is_finished)
            {
                if let Some(dead) = worker.take() {
                    let _ = dead.join();
                }
                let control = self.control.clone();
                *worker = Some(
                    thread::Builder::new()
                        .name("reliquary-dream-maintenance".into())
                        .spawn(move || run(control))
                        .map_err(|error| GatewayError::HostAdapter(error.to_string()))?,
                );
            }
        }
        self.control.wake.notify_all();
        Ok(())
    }

    pub fn set_owner_guard(&self, guard: OwnerGuard) -> Result<(), GatewayError> {
        *self
            .control
            .guard
            .write()
            .map_err(|_| GatewayError::RegistryPoisoned)? = Some(guard);
        self.control.wake.notify_all();
        Ok(())
    }

    pub fn admit(
        &self,
        instance: &Arc<Instance>,
        owners: Vec<(OwnerId, bool)>,
    ) -> Result<(), GatewayError> {
        if !Arc::ptr_eq(&instance.owners, &self.control.gateway.owners) {
            return Err(GatewayError::HostAdapter(
                "Dream Instance belongs to another Gateway".into(),
            ));
        }
        if !owners.is_empty() {
            let mut bindings = self
                .control
                .admissions
                .lock()
                .map_err(|_| GatewayError::RegistryPoisoned)?;
            let instance = Arc::downgrade(instance);
            bindings.retain(|binding| {
                binding.instance.strong_count() > 0 && !binding.instance.ptr_eq(&instance)
            });
            bindings.push(Admission { instance, owners });
            self.control.wake.notify_all();
        }
        Ok(())
    }
}

impl Drop for DreamMaintenanceLifecycle {
    fn drop(&mut self) {
        {
            let _guard = self.control.admissions.lock();
            self.control.stopped.store(true, Ordering::Release);
            self.control.wake.notify_all();
        }
        if let Ok(mut worker) = self.worker.lock()
            && let Some(worker) = worker.take()
        {
            let _ = worker.join();
        }
    }
}

fn run(control: Arc<Control>) {
    let mut last_routes: Option<Arc<DreamMaintenanceRoutes>> = None;
    let mut cursors = BTreeMap::<(OwnerId, bool), MaintenanceCursor>::new();
    let mut retry_at = BTreeMap::new();
    let mut provider_pause = None;
    let mut provider_blocked = false;
    while !control.stopped.load(Ordering::Acquire) {
        let Ok(routes) = control.routes.read().map(|routes| routes.clone()) else {
            break;
        };
        if let Some(routes) = &routes {
            if last_routes
                .as_ref()
                .is_none_or(|prior| !Arc::ptr_eq(prior, routes))
            {
                cursors.clear();
                retry_at.clear();
                provider_pause = None;
                provider_blocked = false;
            }
            let targets = {
                let Ok(mut admissions) = control.admissions.lock() else {
                    break;
                };
                admissions.retain(|binding| binding.instance.strong_count() > 0);
                let mut targets = BTreeMap::new();
                for admission in &*admissions {
                    if let Some(instance) = admission.instance.upgrade()
                        && instance.ensure_credential_active().is_ok()
                    {
                        for &target in &admission.owners {
                            targets.entry(target).or_insert_with(|| instance.clone());
                        }
                    }
                }
                targets
            };
            let live: BTreeSet<_> = targets.keys().copied().collect();
            cursors.retain(|target, _| live.contains(target));
            retry_at.retain(|target, _| live.contains(target));
            for ((owner, phy), instance) in targets {
                if control.stopped.load(Ordering::Acquire) {
                    break;
                }
                if provider_blocked || provider_pause.is_some_and(|due| Instant::now() < due) {
                    break;
                }
                if retry_at
                    .get(&(owner, phy))
                    .is_some_and(|due| Instant::now() < *due)
                {
                    continue;
                }
                let Ok(owner_guard) = control.guard.read().map(|guard| guard.clone()) else {
                    break;
                };
                if owner_guard.as_ref().is_some_and(|guard| !guard(owner)) {
                    continue;
                }
                let Ok(Some(_lease)) = ProcessingLease::try_acquire(
                    &control.gateway.owner_worker_leases,
                    vec![(owner, PROCESSING_LEASE)],
                ) else {
                    continue;
                };
                let started = Instant::now();
                let work =
                    Arc::new(instance.watch_work(owner, !phy, LiveWorkflow::Processing, || true));
                let result = instance.dream_maintenance_step(
                    owner,
                    phy,
                    cursors.entry((owner, phy)).or_default(),
                    routes,
                    &work,
                    now_ns,
                    || control.stopped.load(Ordering::Acquire),
                    || {
                        let guard = control
                            .routes
                            .read()
                            .map_err(|_| GatewayError::RegistryPoisoned)?;
                        if guard
                            .as_ref()
                            .is_none_or(|current| !Arc::ptr_eq(current, routes))
                            || control
                                .guard
                                .read()
                                .map_err(|_| GatewayError::RegistryPoisoned)?
                                .as_ref()
                                .is_some_and(|check| !check(owner))
                        {
                            return Err(GatewayError::CredentialRevoked);
                        }
                        Ok(guard)
                    },
                );
                match result {
                    Ok(MaintenanceStep::Completed) => work.committed(LiveStage::Dream, None),
                    Ok(_) => (),
                    Err(error) => {
                        let detail = processing_diagnostic(&error, work.provider_diagnostic());
                        let delay = detail.retry_delay().unwrap_or(BACKOFF).max(BACKOFF);
                        let deadline = Instant::now()
                            .checked_add(delay)
                            .unwrap_or_else(|| Instant::now() + BACKOFF);
                        retry_at.insert((owner, phy), deadline);
                        if detail.pauses_provider() {
                            provider_pause = Some(deadline);
                        }
                        provider_blocked = detail.blocks_provider();
                        if !matches!(
                            error,
                            GatewayError::CredentialRevoked
                                | GatewayError::UnknownOwner(_)
                                | GatewayError::WriterUnavailable
                        ) {
                            let detail = detail.delay(delay);
                            work.begin(LiveStage::Dream, OperationReference::new(), None);
                            work.deferred(detail);
                            diagnostics::report_deferred(
                                "dream",
                                "maintenance",
                                &detail,
                                started.elapsed(),
                                None,
                            );
                        }
                    }
                }
            }
        }
        last_routes = routes;
        let Ok(lock) = control.admissions.lock() else {
            break;
        };
        if !control.stopped.load(Ordering::Acquire) {
            let _wait = control.wake.wait_timeout(lock, POLL);
        }
    }
}
