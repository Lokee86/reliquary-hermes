use crate::{
    Gateway, GatewayError, Instance, LiveCounts, LiveRoute, LiveStage, LiveStatusSnapshot,
    LiveWorkflow, OwnerId,
    diagnostics::{
        self, DiagnosticCode, DiagnosticDetail, OperationReference, with_operation_reference,
    },
    insomnia_worker::{
        SharedEndpoint, now_ns,
        processing::{ClaimOutcome, process_claim},
    },
    live_processing::run_live_stages,
    live_status::{LiveWork, ObservedEndpoint, work_failure},
    processing_stages::{ImportProcessingRoutes, run_import_stages},
};
use reliquary_application::live_processing::{LiveProcessingSelection, LiveStageProgress};
use reliquary_application::processing_plan::{
    ImportProcessingTarget, InsomniaProgress, MAX_PROCESS_EPISODES, StageProgress, StageState,
    import_plan_identity, import_stages, inspect_insomnia_work,
};
use reliquary_owner_session::{ImportControlProgress, ImportRetryTarget, model::EpisodeId};
use reliquary_switchboard::{EmbeddingEndpoint, GeneralEndpoint, ProcessingRouteIdentity};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::thread::{self, JoinHandle};

#[derive(Clone, Debug)]
pub struct InsomniaRunOptions {
    pub import_id: Option<String>,
    pub destination: Option<OwnerId>,
    pub max_episodes: usize,
    pub lease_duration_ns: i64,
    pub live_selection: LiveProcessingSelection,
    pub import_target: ImportProcessingTarget,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessingState {
    Running,
    Stopped,
    Incomplete,
    Deferred,
    Held,
    Failed,
    Idle,
    Ready,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct ProcessingReport {
    pub state: ProcessingState,
    pub import_id: Option<String>,
    pub insomnia: InsomniaProgress,
    pub stages: Vec<StageProgress>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry: Option<DiagnosticDetail>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub live_stages: Vec<LiveStageProgress>,
}

pub struct ProcessingJob {
    stop: Arc<AtomicBool>,
    report: Arc<Mutex<ProcessingReport>>,
    worker: Option<JoinHandle<Result<ProcessingReport, GatewayError>>>,
    live: Arc<ProcessingLive>,
    instance: Arc<Instance>,
    owner: OwnerId,
}

impl ProcessingJob {
    pub fn is_finished(&self) -> bool {
        self.worker.as_ref().is_none_or(JoinHandle::is_finished)
    }

    pub fn poll(&self) -> Result<ProcessingReport, GatewayError> {
        self.report
            .lock()
            .map(|report| report.clone())
            .map_err(|_| GatewayError::RegistryPoisoned)
    }

    pub fn live_status(&self) -> Result<LiveStatusSnapshot, GatewayError> {
        self.live.rel.snapshot(&self.instance, self.owner, true)
    }

    pub fn request_stop(&self) {
        self.stop.store(true, Ordering::Release);
    }

    pub fn join(mut self) -> Result<ProcessingReport, GatewayError> {
        self.worker
            .take()
            .expect("live processing handle")
            .join()
            .map_err(|_| GatewayError::HostAdapter("owner processing worker panicked".into()))?
    }
}

pub(crate) struct ProcessingLive {
    pub(crate) rel: Arc<LiveWork>,
    pub(crate) phy: Arc<LiveWork>,
    reference: OperationReference,
}

impl ProcessingLive {
    pub(crate) fn owner(&self, is_source_rel: bool, stage: LiveStage) -> &Arc<LiveWork> {
        if is_source_rel {
            self.phy.unobserved();
            self.rel.running(stage);
            &self.rel
        } else {
            self.phy.begin(stage, self.reference, None);
            &self.phy
        }
    }

    pub(crate) fn general(
        work: &Arc<LiveWork>,
        stage: LiveStage,
        endpoint: Arc<dyn GeneralEndpoint>,
    ) -> Arc<dyn GeneralEndpoint> {
        Arc::new(ObservedEndpoint {
            endpoint,
            work: work.clone(),
            stage,
            route: LiveRoute::General,
        })
    }

    pub(crate) fn embedding(
        work: &Arc<LiveWork>,
        endpoint: Arc<dyn EmbeddingEndpoint>,
    ) -> Arc<dyn EmbeddingEndpoint> {
        Arc::new(ObservedEndpoint {
            endpoint,
            work: work.clone(),
            stage: LiveStage::Vectors,
            route: LiveRoute::Embedding,
        })
    }

    fn provider_diagnostic(&self) -> Option<DiagnosticDetail> {
        self.phy
            .provider_diagnostic()
            .or_else(|| self.rel.provider_diagnostic())
    }

    fn finish_failure(
        &self,
        report: &mut ProcessingReport,
        error: GatewayError,
    ) -> Result<ProcessingReport, GatewayError> {
        let detail = processing_diagnostic(&error, self.provider_diagnostic());
        if !detail.is_processing_retry() {
            report.state = ProcessingState::Failed;
            return Err(error);
        }
        report.state = ProcessingState::Deferred;
        report.retry = Some(detail);
        if let Some(stage) = report
            .stages
            .iter_mut()
            .find(|stage| stage.state == StageState::Failed)
        {
            stage.state = StageState::Deferred;
        }
        if let Some(stage) = report
            .live_stages
            .iter_mut()
            .find(|stage| stage.state == StageState::Failed)
        {
            stage.state = StageState::Deferred;
            stage.pending += stage.failed;
            stage.failed = 0;
        }
        Ok(report.clone())
    }

    fn observe(
        &self,
        previously_completed: usize,
        run: impl FnOnce() -> Result<ProcessingReport, GatewayError>,
    ) -> Result<ProcessingReport, GatewayError> {
        with_operation_reference(self.reference, || {
            let started = std::time::Instant::now();
            self.rel.begin(LiveStage::Check, self.reference, None);
            let mut result = run();
            let provider_diagnostic = self.provider_diagnostic();
            self.phy.unobserved();
            match &mut result {
                Ok(report) => match report.state {
                    ProcessingState::Ready => self.rel.complete(),
                    ProcessingState::Idle => {
                        if report.insomnia.complete > previously_completed {
                            self.rel.complete();
                        } else {
                            self.rel.idle();
                        }
                    }
                    ProcessingState::Held => {
                        let detail = provider_diagnostic.unwrap_or_else(|| {
                            DiagnosticDetail::new(DiagnosticCode::ProcessingHeld)
                        });
                        self.rel.held(detail);
                        diagnostics::report_deferred(
                            "owner_processing",
                            "run",
                            &detail,
                            started.elapsed(),
                            None,
                        );
                    }
                    ProcessingState::Deferred => {
                        let detail = report.retry.or(provider_diagnostic).unwrap_or_else(|| {
                            let delay = std::time::Duration::from_millis(
                                report.insomnia.next_retry_ms.unwrap_or(1000),
                            );
                            DiagnosticDetail::new(DiagnosticCode::ProcessingRetry).delay(delay)
                        });
                        report.retry = Some(detail);
                        self.rel.deferred(detail);
                        diagnostics::report_deferred(
                            "owner_processing",
                            "run",
                            &detail,
                            started.elapsed(),
                            None,
                        );
                    }
                    ProcessingState::Failed => {
                        let detail = provider_diagnostic.unwrap_or_else(|| {
                            DiagnosticDetail::new(DiagnosticCode::HostUnavailable)
                        });
                        self.rel.failed(detail);
                        diagnostics::report_failed_attempt(
                            "owner_processing",
                            "run",
                            &detail,
                            started.elapsed(),
                        );
                    }
                    ProcessingState::Stopped | ProcessingState::Incomplete => self.rel.unobserved(),
                    ProcessingState::Running => {}
                },
                Err(error) => {
                    let detail = processing_diagnostic(error, provider_diagnostic);
                    self.rel.failed(detail);
                    diagnostics::report_failure("owner_processing", "run", &detail);
                }
            }
            result
        })
    }
}

pub(super) fn processing_diagnostic(
    error: &GatewayError,
    provider: Option<DiagnosticDetail>,
) -> DiagnosticDetail {
    let boundary = work_failure(error);
    if matches!(
        boundary.code(),
        DiagnosticCode::AuthorizationDenied
            | DiagnosticCode::AuthorizationRevoked
            | DiagnosticCode::Conflict
    ) {
        boundary
    } else {
        provider.unwrap_or(boundary)
    }
}

impl Drop for ProcessingJob {
    fn drop(&mut self) {
        self.request_stop();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

pub(super) const PROCESSING_LEASE: u8 = 0;

impl Gateway {
    pub fn start_processing(
        &self,
        instance: Arc<Instance>,
        owner: OwnerId,
        endpoint: Option<Arc<dyn GeneralEndpoint>>,
        ownership: Option<Arc<dyn GeneralEndpoint>>,
        dream: Option<Arc<dyn GeneralEndpoint>>,
        entity_extraction: Option<Arc<dyn GeneralEndpoint>>,
        entity: Option<Arc<dyn GeneralEndpoint>>,
        embedding: Option<Arc<dyn EmbeddingEndpoint>>,
        route_identity: ProcessingRouteIdentity,
        retry_episode: Option<EpisodeId>,
        options: InsomniaRunOptions,
    ) -> Result<ProcessingJob, GatewayError> {
        if !Arc::ptr_eq(&self.owners, &instance.owners) {
            return Err(GatewayError::HostAdapter(
                "processing Instance belongs to another Gateway".into(),
            ));
        }
        let drains_insomnia =
            options.import_id.is_some() || options.live_selection.drains_insomnia();
        if !(1..=MAX_PROCESS_EPISODES).contains(&options.max_episodes)
            || options.lease_duration_ns <= 0
        {
            return Err(GatewayError::HostAdapter(
                "invalid processing bounds".into(),
            ));
        }
        let endpoint = if drains_insomnia {
            Some(endpoint.ok_or(GatewayError::RetrievalUnavailable(
                "owner processing requires a configured Insomnia or general route",
            ))?)
        } else {
            None
        };
        instance.with_writable_reliquary(owner, |_| ())?;
        if options.import_id.is_none() {
            instance.validate_live_processing(owner)?;
        }
        if let Some(phy) = options.destination {
            instance.authorize_routed_owners(owner, phy)?;
            instance.with_entity_phy_writer(phy, |_| ())?;
        }
        if let Some(id) = options.import_id.as_deref() {
            instance.check_import_processing_binding(
                owner,
                id,
                endpoint.as_ref().expect("import needs Insomnia").model(),
                options.destination,
            )?;
        }
        let keys = std::iter::once(owner)
            .chain(options.destination)
            .map(|owner| (owner, PROCESSING_LEASE))
            .collect::<Vec<_>>();
        let lease =
            ProcessingLease::try_acquire(&self.owner_worker_leases, keys)?.ok_or_else(|| {
                GatewayError::HostAdapter("owner processing is already active".into())
            })?;
        if let Some(id) = options.import_id.as_deref() {
            instance.with_rel_writer(owner, |writer| {
                writer.bind_native_import_processing(
                    id,
                    import_plan_identity(route_identity.import),
                    options.destination.map(OwnerId::as_bytes),
                )?;
                if let Some(episode) = retry_episode {
                    writer.retry_held_import_episode(id, episode, now_ns())?;
                }
                Ok::<_, crate::OwnerSessionError>(())
            })??;
        } else if let Some(episode) = retry_episode {
            instance.retry_held_live_episode(owner, episode)?;
        }
        let initial = instance.insomnia_progress(owner, options.import_id.as_deref())?;
        let live = Arc::new(ProcessingLive {
            rel: Arc::new(instance.watch_work(owner, true, LiveWorkflow::Processing, || true)),
            phy: Arc::new(
                options
                    .destination
                    .map_or_else(LiveWork::default, |destination| {
                        instance.watch_work(destination, false, LiveWorkflow::Processing, || true)
                    }),
            ),
            reference: OperationReference::new(),
        });
        live.rel.queued(live.reference);
        let thread_live = live.clone();
        let job_instance = instance.clone();
        let report = Arc::new(Mutex::new(ProcessingReport {
            state: ProcessingState::Running,
            import_id: options.import_id.clone(),
            insomnia: initial.clone(),
            retry: None,
            stages: options
                .import_id
                .as_ref()
                .map_or_else(Vec::new, |_| import_stages(options.import_target)),
            live_stages: if options.import_id.is_none() {
                options
                    .live_selection
                    .stages()
                    .iter()
                    .copied()
                    .map(LiveStageProgress::new)
                    .collect()
            } else {
                Vec::new()
            },
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let thread_report = Arc::clone(&report);
        let worker = thread::Builder::new()
            .name("reliquary-processing".into())
            .spawn(move || {
                let _lease = lease;
                thread_live.observe(initial.complete, || {
                    let result = if let Some(endpoint) = endpoint {
                        thread_live.rel.running(LiveStage::Insomnia);
                        let observe = |endpoint| {
                            ProcessingLive::general(&thread_live.rel, LiveStage::Insomnia, endpoint)
                        };
                        instance.drain_insomnia(
                            owner,
                            observe(endpoint),
                            ownership.map(observe),
                            &options,
                            &thread_stop,
                        )
                    } else {
                        instance.insomnia_progress(owner, None)
                    };
                    let mut report = thread_report
                        .lock()
                        .map_err(|_| GatewayError::RegistryPoisoned)?;
                    match result {
                        Ok(progress) => {
                            if progress.complete > initial.complete {
                                thread_live.rel.committed(
                                    LiveStage::Insomnia,
                                    Some(LiveCounts {
                                        completed: progress.complete,
                                        pending: Some(progress.pending),
                                        partial: false,
                                    }),
                                );
                            }
                            let provider = thread_live.provider_diagnostic();
                            report.state = if thread_stop.load(Ordering::Acquire) {
                                ProcessingState::Stopped
                            } else if provider.is_some_and(DiagnosticDetail::pauses_provider) {
                                ProcessingState::Deferred
                            } else if provider.is_some_and(DiagnosticDetail::blocks_provider) {
                                ProcessingState::Held
                            } else if progress.pending > 0 {
                                ProcessingState::Incomplete
                            } else if progress.retrying > 0 || progress.processing > 0 {
                                ProcessingState::Deferred
                            } else if progress.held > 0 {
                                ProcessingState::Held
                            } else if progress.failed > 0 {
                                ProcessingState::Failed
                            } else if options.import_id.is_some() {
                                ProcessingState::Incomplete
                            } else {
                                ProcessingState::Idle
                            };
                            let postprocess = report.state == ProcessingState::Incomplete
                                && progress.unfinished() == 0
                                && options.import_id.is_some();
                            report.insomnia = progress;
                            if report.state == ProcessingState::Deferred {
                                report.retry = provider;
                            }
                            if postprocess {
                                report.state = ProcessingState::Running;
                                drop(report);
                                let id =
                                    options.import_id.as_deref().expect("postprocessing import");
                                let state = run_import_stages(
                                    &instance,
                                    owner,
                                    options.destination,
                                    id,
                                    options.import_target,
                                    ImportProcessingRoutes {
                                        dream,
                                        entity_extraction,
                                        entity,
                                        embedding,
                                        dream_policy: route_identity.live_dream,
                                    },
                                    &thread_stop,
                                    &thread_live,
                                    |name, state, completed| {
                                        if let Ok(mut report) = thread_report.lock() {
                                            if let Some(stage) = report
                                                .stages
                                                .iter_mut()
                                                .find(|stage| stage.stage == name)
                                            {
                                                stage.state = state;
                                                stage.completed = completed;
                                            }
                                        }
                                    },
                                );
                                let mut report = thread_report
                                    .lock()
                                    .map_err(|_| GatewayError::RegistryPoisoned)?;
                                match state {
                                    Ok(state) => {
                                        report.state = state;
                                        report.insomnia =
                                            instance.insomnia_progress(owner, Some(id))?;
                                        return Ok(report.clone());
                                    }
                                    Err(error) => {
                                        return thread_live.finish_failure(&mut report, error);
                                    }
                                }
                            }
                            if options.import_id.is_none()
                                && report.state != ProcessingState::Stopped
                                && !provider.is_some_and(|detail| {
                                    detail.pauses_provider() || detail.blocks_provider()
                                })
                                && options.live_selection != LiveProcessingSelection::Insomnia
                            {
                                let insomnia_state = report.state;
                                report.state = ProcessingState::Running;
                                drop(report);
                                let result = run_live_stages(
                                    &instance,
                                    owner,
                                    options.destination,
                                    ImportProcessingRoutes {
                                        dream,
                                        entity_extraction,
                                        entity,
                                        embedding,
                                        dream_policy: route_identity.live_dream,
                                    },
                                    options.live_selection,
                                    options.max_episodes,
                                    &thread_stop,
                                    &thread_live,
                                    |progress| {
                                        if let Ok(mut report) = thread_report.lock() {
                                            if let Some(stage) = report
                                                .live_stages
                                                .iter_mut()
                                                .find(|stage| stage.stage == progress.stage)
                                            {
                                                *stage = progress;
                                            }
                                        }
                                    },
                                );
                                let mut report = thread_report
                                    .lock()
                                    .map_err(|_| GatewayError::RegistryPoisoned)?;
                                report.state = match result {
                                    Ok(state) => {
                                        if drains_insomnia
                                            && insomnia_state != ProcessingState::Idle
                                            && matches!(
                                                state,
                                                ProcessingState::Ready
                                                    | ProcessingState::Idle
                                                    | ProcessingState::Incomplete
                                            )
                                        {
                                            insomnia_state
                                        } else {
                                            state
                                        }
                                    }
                                    Err(error) => {
                                        return thread_live.finish_failure(&mut report, error);
                                    }
                                };
                                return Ok(report.clone());
                            }
                            Ok(report.clone())
                        }
                        Err(error) => thread_live.finish_failure(&mut report, error),
                    }
                })
            });
        match worker {
            Ok(worker) => Ok(ProcessingJob {
                stop,
                report,
                worker: Some(worker),
                live,
                instance: job_instance,
                owner,
            }),
            Err(error) => Err(GatewayError::HostAdapter(error.to_string())),
        }
    }
}

pub(super) struct ProcessingLease(
    Arc<Mutex<std::collections::BTreeSet<(OwnerId, u8)>>>,
    Vec<(OwnerId, u8)>,
);

impl ProcessingLease {
    pub(super) fn try_acquire(
        leases: &Arc<Mutex<std::collections::BTreeSet<(OwnerId, u8)>>>,
        keys: Vec<(OwnerId, u8)>,
    ) -> Result<Option<Self>, GatewayError> {
        let mut held = leases.lock().map_err(|_| GatewayError::RegistryPoisoned)?;
        if keys.iter().any(|key| held.contains(key)) {
            return Ok(None);
        }
        held.extend(keys.iter().copied());
        Ok(Some(Self(leases.clone(), keys)))
    }
}

impl Drop for ProcessingLease {
    fn drop(&mut self) {
        if let Ok(mut leases) = self.0.lock() {
            for key in &self.1 {
                leases.remove(key);
            }
        }
    }
}

impl Instance {
    fn check_import_processing_binding(
        &self,
        owner: OwnerId,
        import_id: &str,
        model: &str,
        phy: Option<OwnerId>,
    ) -> Result<(), GatewayError> {
        Ok(self.with_writable_reliquary(owner, |rel| {
            let destination = phy.map(OwnerId::as_bytes);
            rel.validate_import_processing_binding(import_id, model, destination, |payload| {
                reliquary_application::NativeInsomniaExtraction::import_checkpoint_matches(
                    payload,
                    model,
                    destination,
                )
            })
        })??)
    }

    pub fn insomnia_progress(
        &self,
        owner: OwnerId,
        import_id: Option<&str>,
    ) -> Result<InsomniaProgress, GatewayError> {
        Ok(self.with_reliquary(owner, |rel| {
            inspect_insomnia_work(rel, import_id, now_ns(), 0).map(|(progress, _)| progress)
        })??)
    }

    pub fn retry_held_import_episode(
        &self,
        owner: OwnerId,
        import_id: &str,
        episode: EpisodeId,
    ) -> Result<(), GatewayError> {
        Ok(self.with_rel_writer(owner, |writer| {
            writer.retry_held_import_episode(import_id, episode, now_ns())
        })??)
    }

    pub fn source_processing_binding(
        &self,
        owner: OwnerId,
    ) -> Result<([u8; 32], Option<OwnerId>), GatewayError> {
        Ok(self.with_writable_reliquary(owner, |rel| {
            Ok::<_, crate::OwnerSessionError>((
                rel.management_read().history_generation,
                rel.active_import_processing_destination()?
                    .map(OwnerId::from_bytes),
            ))
        })??)
    }

    pub fn validate_held_import_retry(
        &self,
        owner: OwnerId,
        history: [u8; 32],
        destination: Option<OwnerId>,
        target: &ImportRetryTarget,
        recovering: bool,
    ) -> Result<(), GatewayError> {
        self.with_source_processing_cut(owner, history, destination, |rel| {
            rel.validate_import_retry_cut(
                history,
                destination.map(OwnerId::as_bytes),
                target,
                recovering,
            )
            .map(|_| ())
        })
    }

    pub fn source_processing_progress(
        &self,
        owner: OwnerId,
        history: [u8; 32],
        destination: Option<OwnerId>,
        target_limit: usize,
    ) -> Result<Option<ImportControlProgress>, GatewayError> {
        self.with_source_processing_cut(owner, history, destination, |rel| {
            rel.source_import_control_progress(target_limit)
        })
    }

    pub fn retry_held_import_episode_checked(
        &self,
        owner: OwnerId,
        history: [u8; 32],
        destination: Option<OwnerId>,
        target: &ImportRetryTarget,
    ) -> Result<(), GatewayError> {
        self.require_source_processing_destination(owner, destination)?;
        Ok(self.with_rel_writer(owner, |writer| {
            writer.retry_held_import_episode_checked(
                history,
                destination.map(OwnerId::as_bytes),
                target,
                now_ns(),
            )
        })??)
    }

    fn with_source_processing_cut<T>(
        &self,
        owner: OwnerId,
        history: [u8; 32],
        destination: Option<OwnerId>,
        read: impl FnOnce(&reliquary_owner_session::RelSession) -> Result<T, crate::OwnerSessionError>,
    ) -> Result<T, GatewayError> {
        self.require_source_processing_destination(owner, destination)?;
        Ok(self.with_writable_reliquary(owner, |rel| {
            if rel.management_read().history_generation != history
                || rel.active_import_processing_destination()? != destination.map(OwnerId::as_bytes)
            {
                return Err(crate::OwnerSessionError::ManagementStale);
            }
            read(rel)
        })??)
    }

    pub fn require_source_processing_destination(
        &self,
        owner: OwnerId,
        destination: Option<OwnerId>,
    ) -> Result<(), GatewayError> {
        if let Some(destination) = destination {
            self.authorize_routed_owners(owner, destination)?;
            self.with_entity_phy_writer(destination, |_| ())?;
        }
        Ok(())
    }

    pub fn retry_held_live_episode(
        &self,
        owner: OwnerId,
        episode: EpisodeId,
    ) -> Result<(), GatewayError> {
        Ok(self.with_rel_writer(owner, |writer| {
            writer.retry_held_live_episode(episode, now_ns())
        })??)
    }

    /// Execute a bounded amount of work using the same claim and publication
    /// path as the background worker. No provider call holds an owner lock.
    pub fn drain_insomnia(
        &self,
        owner: OwnerId,
        endpoint: Arc<dyn GeneralEndpoint>,
        ownership: Option<Arc<dyn GeneralEndpoint>>,
        options: &InsomniaRunOptions,
        stop: &AtomicBool,
    ) -> Result<InsomniaProgress, GatewayError> {
        if !(1..=MAX_PROCESS_EPISODES).contains(&options.max_episodes)
            || options.lease_duration_ns <= 0
        {
            return Err(GatewayError::HostAdapter(
                "invalid processing bounds".into(),
            ));
        }
        self.with_writable_reliquary(owner, |_| ())?;
        if let Some(phy) = options.destination {
            self.authorize_routed_owners(owner, phy)?;
            self.with_entity_phy_writer(phy, |_| ())?;
        }
        let import_id = options.import_id.as_deref();
        let endpoint = SharedEndpoint(endpoint);
        let ownership = ownership.map(SharedEndpoint);
        let worker = format!("owner-process-{}", uuid::Uuid::new_v4());
        if let Some(id) = import_id {
            self.check_import_processing_binding(owner, id, endpoint.model(), options.destination)?;
            let (progress, due) = self.with_writable_reliquary(owner, |rel| {
                inspect_insomnia_work(rel, import_id, now_ns(), options.max_episodes)
            })??;
            if progress.import_complete {
                return Ok(progress);
            }
            for episode in due {
                if stop.load(Ordering::Acquire) {
                    break;
                }
                let claim = self.with_rel_writer(owner, |writer| {
                    writer.claim_native_import_episode(
                        id,
                        episode,
                        &worker,
                        now_ns(),
                        options.lease_duration_ns,
                    )
                })??;
                if let ClaimOutcome::ProviderPaused(_) | ClaimOutcome::ProviderBlocked =
                    process_claim(
                        self,
                        owner,
                        &endpoint,
                        options.destination,
                        claim,
                        import_id,
                        ownership.as_ref(),
                    )?
                {
                    break;
                }
            }
        } else {
            for _ in 0..options.max_episodes {
                if stop.load(Ordering::Acquire) {
                    break;
                }
                let Some(claim) = self.claim_next_insomnia_input(
                    owner,
                    &worker,
                    now_ns(),
                    options.lease_duration_ns,
                    16,
                )?
                else {
                    break;
                };
                if let ClaimOutcome::ProviderPaused(_) | ClaimOutcome::ProviderBlocked =
                    process_claim(
                        self,
                        owner,
                        &endpoint,
                        options.destination,
                        claim,
                        None,
                        ownership.as_ref(),
                    )?
                {
                    break;
                }
            }
        }
        self.insomnia_progress(owner, import_id)
    }
}
