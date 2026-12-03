//! Active owner admission and scheduling for PHY Perception.

use super::*;
use crate::ego_audit_handoff::PhyEgoTarget;
use crate::live_status::{LiveStage, LiveWorkflow};
use crate::owner_workers::{OwnerWorkerDriver, OwnerWorkerPoll};
use reliquary_application::ego_pending::EgoRun;

mod fence;
mod poll;
mod progress;

pub struct PhyPerceptionWorker {
    admission: Arc<Admission>,
    coordinator: OwnerWorkerCoordinator,
}

impl PhyPerceptionWorker {
    pub fn stop(&mut self) -> Result<(), GatewayError> {
        self.admission.active.store(false, Ordering::Release);
        self.coordinator.stop()
    }
}

impl Drop for PhyPerceptionWorker {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

pub(super) struct Admission {
    instance: Arc<Instance>,
    owner: OwnerId,
    mount: Weak<MountedPhyWriter>,
    active: AtomicBool,
}

impl Admission {
    fn check_mount(&self) -> Result<(), GatewayError> {
        if !self.active.load(Ordering::Acquire)
            || !self.mount.ptr_eq(&Arc::downgrade(
                &self.instance.ego_phy_writer_mount(self.owner)?,
            ))
        {
            return Err(OwnerSessionError::ManagementStale.into());
        }
        Ok(())
    }
}

impl PerceptionAvailability {
    pub(crate) fn shares_phy(
        &self,
        owner: OwnerId,
        mount: &Weak<MountedPhyWriter>,
        identity: [u8; 32],
    ) -> bool {
        let Some(control) = self.0.upgrade() else {
            return false;
        };
        if control.stopping.load(Ordering::Acquire)
            || !control.routes.read().is_ok_and(|route| {
                route
                    .as_ref()
                    .is_some_and(|route| route.identity == identity)
                    && control.allows_owner(owner)
            })
        {
            return false;
        }
        let admission = control
            .active_phy
            .lock()
            .ok()
            .and_then(|active| active.upgrade());
        admission.is_some_and(|active| {
            active.owner == owner && active.mount.ptr_eq(mount) && active.check_mount().is_ok()
        })
    }
}

pub(crate) fn phy_ego_status(
    phy: &PhyWriter,
    route: [u8; 32],
    run: Option<EgoRun>,
) -> Result<(bool, bool), OwnerSessionError> {
    let Some(row) = phy.observation_progress() else {
        return Ok((run.is_none(), false));
    };
    let progress = progress::Progress::decode(&row.bytes, phy.phy_observation_cut())?;
    Ok(match run {
        Some(run) => (progress.tracks_ego(run), progress.closed_ego(run)),
        None => (progress.expects_ego(phy, route), false),
    })
}

impl Gateway {
    pub fn start_phy_perception(
        &self,
        lifecycle: &PerceptionLifecycle,
        instance: Arc<Instance>,
        owner: OwnerId,
    ) -> Result<PhyPerceptionWorker, GatewayError> {
        if !lifecycle
            .control
            .topology
            .ptr_eq(&Arc::downgrade(&self.owners))
            || !Arc::ptr_eq(&instance.owners, &self.owners)
        {
            return Err(GatewayError::HostAdapter(
                "PHY Perception admission belongs to another Gateway".into(),
            ));
        }
        let mount = instance.ego_phy_writer_mount(owner)?;
        let admission = Arc::new(Admission {
            instance: instance.clone(),
            owner,
            mount: Arc::downgrade(&mount),
            active: AtomicBool::new(true),
        });
        {
            let mut active_phy = lifecycle
                .control
                .active_phy
                .lock()
                .map_err(|_| GatewayError::RegistryPoisoned)?;
            if active_phy
                .upgrade()
                .is_some_and(|current| current.active.load(Ordering::Acquire))
            {
                return Err(OwnerSessionError::ManagementConflict.into());
            }
            *active_phy = Arc::downgrade(&admission);
        }
        let driver: Arc<dyn OwnerWorkerDriver> = Arc::new(Driver {
            admission: admission.clone(),
            control: Arc::downgrade(&lifecycle.control),
            state: Mutex::new(DriverState::default()),
        });
        let coordinator =
            self.start_owner_workers(instance, owner, [driver], OwnerWorkerConfig::default())?;
        Ok(PhyPerceptionWorker {
            admission,
            coordinator,
        })
    }
}

struct Driver {
    admission: Arc<Admission>,
    control: Weak<Control>,
    state: Mutex<DriverState>,
}

#[derive(Default)]
struct DriverState {
    route: Weak<PerceptionRoutes>,
    work: poll::State,
    failures: usize,
    retry_at: Option<Instant>,
    status: Arc<LiveWork>,
    audit: Arc<LiveWork>,
}

impl OwnerWorkerDriver for Driver {
    fn kind(&self) -> OwnerWorkerKind {
        OwnerWorkerKind::Perception
    }

    fn poll(&self) -> Result<OwnerWorkerPoll, String> {
        let Some(control) = self.control.upgrade() else {
            return Ok(OwnerWorkerPoll::Idle);
        };
        if control.stopping.load(Ordering::Acquire) || self.admission.check_mount().is_err() {
            return Ok(OwnerWorkerPoll::Idle);
        }
        let Some(routes) = control
            .routes
            .read()
            .map_err(|_| "Perception routes are unavailable")?
            .clone()
        else {
            return Ok(OwnerWorkerPoll::Idle);
        };
        let mut state = self
            .state
            .lock()
            .map_err(|_| "Perception work is unavailable")?;
        if !control.allows_owner(self.admission.owner) {
            *state = DriverState::default();
            return Ok(OwnerWorkerPoll::Idle);
        }
        let route = Arc::downgrade(&routes);
        if !state.route.ptr_eq(&route) {
            *state = DriverState {
                route,
                status: Arc::new(watch_phy(
                    &self.admission,
                    &control,
                    &routes,
                    LiveWorkflow::Perception,
                )),
                audit: Arc::new(watch_phy(
                    &self.admission,
                    &control,
                    &routes,
                    LiveWorkflow::Audit,
                )),
                ..DriverState::default()
            };
        }
        if state.retry_at.is_some_and(|retry| Instant::now() < retry) {
            return Ok(OwnerWorkerPoll::Idle);
        }
        let status = state.status.clone();
        let audit = state.audit.clone();
        let scope = PhyWork {
            admission: &self.admission,
            control: &control,
            routes: &routes,
            status: &status,
            audit: None,
        };
        let reference = OperationReference::new();
        with_operation_reference(reference, || {
            status.begin(
                LiveStage::Check,
                reference,
                Some(state.failures.saturating_add(1)),
            );
            let started = Instant::now();
            match poll::tick(&scope, &audit, &mut state.work) {
                Ok(changed) => {
                    state.failures = 0;
                    state.retry_at = None;
                    Ok(if changed {
                        status.unobserved();
                        OwnerWorkerPoll::Progress
                    } else {
                        status.idle();
                        OwnerWorkerPoll::Idle
                    })
                }
                Err(error) => {
                    let delay = RETRY_INTERVALS[state.failures.min(RETRY_INTERVALS.len() - 1)];
                    state.failures = state.failures.saturating_add(1);
                    let retry_at = Instant::now() + delay;
                    state.retry_at = Some(retry_at);
                    publish_retry(&status, "poll", &error, started, delay, retry_at);
                    Err(error.to_string())
                }
            }
        })
    }
}

pub(super) struct PhyWork<'a> {
    admission: &'a Arc<Admission>,
    control: &'a Arc<Control>,
    routes: &'a Arc<PerceptionRoutes>,
    status: &'a Arc<LiveWork>,
    audit: Option<&'a Arc<LiveWork>>,
}

fn watch_phy(
    admission: &Arc<Admission>,
    control: &Arc<Control>,
    routes: &Arc<PerceptionRoutes>,
    workflow: LiveWorkflow,
) -> LiveWork {
    let weak_admission = Arc::downgrade(admission);
    let weak_control = Arc::downgrade(control);
    let weak_routes = Arc::downgrade(routes);
    admission
        .instance
        .watch_work(admission.owner, false, workflow, move || {
            let (Some(admission), Some(control)) =
                (weak_admission.upgrade(), weak_control.upgrade())
            else {
                return false;
            };
            !control.stopping.load(Ordering::Acquire)
                && admission.check_mount().is_ok()
                && control.routes.read().is_ok_and(|routes| {
                    routes
                        .as_ref()
                        .is_some_and(|route| weak_routes.ptr_eq(&Arc::downgrade(route)))
                        && control.allows_owner(admission.owner)
                })
        })
}

fn publish_retry(
    status: &LiveWork,
    phase: &'static str,
    error: &GatewayError,
    started: Instant,
    delay: Duration,
    retry_at: Instant,
) -> DiagnosticDetail {
    let (phase, detail) = report_retry("phy_perception", phase, error, started, delay);
    let stage = match error {
        GatewayError::PerceptionInference { .. } => perception_stage(phase),
        _ => status.stage().unwrap_or_else(|| perception_stage(phase)),
    };
    status.retry(stage, detail.clone(), retry_at);
    detail
}

impl PhyWork<'_> {
    fn watch(&self, workflow: LiveWorkflow) -> Arc<LiveWork> {
        Arc::new(watch_phy(
            self.admission,
            self.control,
            self.routes,
            workflow,
        ))
    }

    fn with_status<'a>(
        &'a self,
        status: &'a Arc<LiveWork>,
        audit: Option<&'a Arc<LiveWork>>,
    ) -> PhyWork<'a> {
        PhyWork {
            status,
            audit,
            ..*self
        }
    }

    fn route_guard(
        &self,
    ) -> Result<std::sync::RwLockReadGuard<'_, Option<Arc<PerceptionRoutes>>>, GatewayError> {
        self.admission.check_mount()?;
        self.live_routes()
    }

    fn live_routes(
        &self,
    ) -> Result<std::sync::RwLockReadGuard<'_, Option<Arc<PerceptionRoutes>>>, GatewayError> {
        if !self.admission.active.load(Ordering::Acquire) {
            return Err(OwnerSessionError::ManagementStale.into());
        }
        let routes = self
            .control
            .routes
            .read()
            .map_err(|_| GatewayError::RegistryPoisoned)?;
        if self.control.stopping.load(Ordering::Acquire)
            || !self.control.allows_owner(self.admission.owner)
            || routes
                .as_ref()
                .is_none_or(|live| !Arc::ptr_eq(live, self.routes))
        {
            return Err(OwnerSessionError::ManagementStale.into());
        }
        Ok(routes)
    }

    fn ego_target(&self) -> Result<Option<PhyEgoTarget>, GatewayError> {
        let _routes = self.route_guard()?;
        self.control.ego_audit_registry.phy_target(
            self.admission.owner,
            &self.admission.mount,
            self.routes.identity,
        )
    }

    pub(super) fn read<T>(&self, action: impl FnOnce(&PhyWriter) -> T) -> Result<T, GatewayError> {
        self.with_writer(|writer| Ok(action(writer)))
    }

    pub(super) fn with_writer<T>(
        &self,
        action: impl FnOnce(&mut PhyWriter) -> Result<T, GatewayError>,
    ) -> Result<T, GatewayError> {
        self.admission
            .instance
            .with_ego_phy_writer(self.admission.owner, |writer| {
                Ok(self.route_guard().and_then(|_routes| action(writer)))
            })?
    }
}
