use crate::diagnostics::{DiagnosticCode, OperationReference};
use crate::{GatewayError, Instance, OwnerId, diagnostics::DiagnosticDetail};
use reliquary_switchboard::{
    DecisionEndpoint, DecisionEndpointError, EmbeddingEndpoint, EmbeddingEndpointError,
    EmbeddingMode, EmbeddingNormalization, GeneralEndpoint, GeneralEndpointError, GeneralTool,
    RuntimeEndpointFailure,
};
use serde::Serialize;
use serde_json::Value;
use std::{
    borrow::Borrow,
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, MutexGuard, Weak},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

const MAX_ITEMS: usize = 32;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveWorkflow {
    Perception,
    Audit,
    Ego,
    Import,
    Processing,
    Recall,
    MemoryContext,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveState {
    Idle,
    Queued,
    Running,
    Waiting,
    Retrying,
    Held,
    Failed,
    Complete,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveStage {
    Check,
    Discovery,
    Synthesis,
    Verification,
    Contribution,
    Embedding,
    Publication,
    Audit,
    Import,
    Insomnia,
    EntityExtraction,
    Dream,
    EntityResolution,
    Vectors,
    Recall,
    MemoryContext,
    Delivery,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveRoute {
    General,
    Decision,
    Embedding,
    MemoryContext,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveWaitReason {
    Provider,
    Delivery,
    Audit,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct LiveCounts {
    pub completed: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending: Option<usize>,
    pub partial: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct LiveStatusItem {
    pub workflow: LiveWorkflow,
    pub state: LiveState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stage: Option<LiveStage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operation_ref: Option<OperationReference>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attempt: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub route: Option<LiveRoute>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waiting_on: Option<LiveWaitReason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queued_for_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stage_elapsed_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_progress_at_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub counts: Option<LiveCounts>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnostic: Option<DiagnosticDetail>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_in_ms: Option<u64>,
}

#[derive(Clone, Debug, Serialize)]
pub struct LiveStatusSnapshot {
    pub schema_version: u8,
    pub observed_at_ms: u64,
    pub owner_kind: &'static str,
    pub owner_id: String,
    pub workflows: Vec<LiveWorkflow>,
    pub items: Vec<LiveStatusItem>,
    pub truncated: bool,
}

type Binding = Arc<dyn Fn() -> bool + Send + Sync>;

#[derive(Clone)]
struct Entry {
    id: Uuid,
    binding: Binding,
    item: LiveStatusItem,
    observed: bool,
    since: Option<Instant>,
    retry_at: Option<Instant>,
    provider_failure: Option<DiagnosticDetail>,
}

impl Entry {
    fn item_at(mut self, now: Instant) -> LiveStatusItem {
        if let Some(start) = self.since {
            let elapsed = milliseconds(now.saturating_duration_since(start));
            match self.item.state {
                LiveState::Queued => self.item.queued_for_ms = Some(elapsed),
                LiveState::Running | LiveState::Waiting => {
                    self.item.stage_elapsed_ms = Some(elapsed)
                }
                _ => {}
            }
        }
        self.item.retry_in_ms = self.retry_at.map(|at| {
            let remaining = at.saturating_duration_since(now);
            if remaining.is_zero() {
                0
            } else {
                milliseconds(remaining).max(1)
            }
        });
        self.item
    }

    fn transition(&mut self, state: LiveState, stage: Option<LiveStage>) {
        if self.item.stage != stage || state == LiveState::Waiting {
            self.provider_failure = None;
        }
        self.observed = true;
        self.since = Some(Instant::now());
        self.retry_at = None;
        self.item.state = state;
        self.item.stage = stage;
        self.item.route = None;
        self.item.waiting_on = None;
        self.item.diagnostic = None;
    }
}

#[derive(Default)]
pub(crate) struct LiveRegistry(Mutex<BTreeMap<OwnerId, Arc<LiveOwner>>>);

impl LiveRegistry {
    pub(crate) fn mount(&self, owner: OwnerId) {
        lock(&self.0).insert(owner, Arc::new(LiveOwner::default()));
    }

    pub(crate) fn unmount(&self, owner: OwnerId) {
        lock(&self.0).remove(&owner);
    }
}

#[derive(Default)]
struct Rows {
    active: BTreeMap<Uuid, Entry>,
    recent: BTreeMap<LiveWorkflow, Entry>,
}

#[derive(Default)]
pub(crate) struct LiveOwner(Mutex<Rows>);

impl LiveOwner {
    fn track(self: &Arc<Self>, workflow: LiveWorkflow, binding: Binding) -> LiveWork {
        let id = Uuid::new_v4();
        lock(&self.0).active.insert(
            id,
            Entry {
                id,
                binding,
                observed: false,
                since: None,
                retry_at: None,
                provider_failure: None,
                item: LiveStatusItem {
                    workflow,
                    state: LiveState::Idle,
                    stage: None,
                    operation_ref: None,
                    attempt: None,
                    route: None,
                    waiting_on: None,
                    queued_for_ms: None,
                    stage_elapsed_ms: None,
                    last_progress_at_ms: None,
                    counts: None,
                    diagnostic: None,
                    retry_in_ms: None,
                },
            },
        );
        LiveWork {
            registration: Some((Arc::downgrade(self), id)),
        }
    }

    fn observe(&self, owner: OwnerId, rel: bool, only: Option<Uuid>) -> LiveStatusSnapshot {
        // Binding checks can inspect scheduler state. They run after releasing the projection lock.
        let (entries, mut truncated) = {
            let rows = lock(&self.0);
            if let Some(id) = only {
                (
                    rows.active
                        .get(&id)
                        .cloned()
                        .into_iter()
                        .collect::<Vec<_>>(),
                    false,
                )
            } else {
                let recent = rows.recent.values().filter(|outcome| {
                    rows.active.get(&outcome.id).is_none_or(|active| {
                        !active.observed
                            || active.item.state != outcome.item.state
                            || active.item.operation_ref != outcome.item.operation_ref
                    })
                });
                let entries = rows
                    .active
                    .values()
                    .take(MAX_ITEMS)
                    .chain(recent)
                    .cloned()
                    .collect::<Vec<_>>();
                (entries, rows.active.len() > MAX_ITEMS)
            }
        };
        let now = Instant::now();
        let mut workflows = BTreeSet::new();
        let mut items = Vec::new();
        for entry in entries.into_iter().filter(|entry| (entry.binding)()) {
            workflows.insert(entry.item.workflow);
            if entry.observed {
                if items.len() == MAX_ITEMS {
                    truncated = true;
                } else {
                    items.push(entry.item_at(now));
                }
            }
        }
        LiveStatusSnapshot {
            schema_version: 1,
            observed_at_ms: wall_time(),
            owner_kind: if rel { "rel" } else { "phylactery" },
            owner_id: crate::hex(&owner.as_bytes()),
            workflows: workflows.into_iter().collect(),
            items,
            truncated,
        }
    }
}

impl Instance {
    fn live_owner(&self, owner: OwnerId, rel: bool) -> Result<Arc<LiveOwner>, GatewayError> {
        self.ensure_credential_active()?;
        if rel {
            self.authorize_rel_access(owner)?;
        } else if !self.phy_grants.contains(&owner) {
            return Err(GatewayError::UnauthorizedPhy {
                principal: self.principal().to_owned(),
                owner,
            });
        }
        let owners = self
            .owners
            .read()
            .map_err(|_| GatewayError::RegistryPoisoned)?;
        let mounted = owners
            .get(&owner)
            .ok_or(GatewayError::UnknownOwner(owner))?;
        if mounted.is_rel() != rel {
            return Err(GatewayError::WrongOwnerKind(owner));
        }
        lock(&self.live_status.0)
            .get(&owner)
            .cloned()
            .ok_or(GatewayError::UnknownOwner(owner))
    }

    /// Read cached status for an already-mounted owner.
    pub fn live_status(
        &self,
        owner: OwnerId,
        rel: bool,
    ) -> Result<LiveStatusSnapshot, GatewayError> {
        let mounted = self.live_owner(owner, rel)?;
        let snapshot = mounted.observe(owner, rel, None);
        if !Arc::ptr_eq(&mounted, &self.live_owner(owner, rel)?) {
            return Err(GatewayError::StaleRelContext);
        }
        Ok(snapshot)
    }

    pub(crate) fn watch_work(
        &self,
        owner: OwnerId,
        rel: bool,
        workflow: LiveWorkflow,
        is_current: impl Fn() -> bool + Send + Sync + 'static,
    ) -> LiveWork {
        let Ok(mount) = self.live_owner(owner, rel) else {
            return LiveWork::default();
        };
        let credential = self.credential_active.as_ref().map(Arc::downgrade);
        mount.track(
            workflow,
            Arc::new(move || {
                credential.as_ref().is_none_or(|active| {
                    active
                        .upgrade()
                        .is_some_and(|active| active.load(std::sync::atomic::Ordering::Acquire))
                }) && is_current()
            }),
        )
    }
}

#[derive(Default)]
pub(crate) struct LiveWork {
    registration: Option<(Weak<LiveOwner>, Uuid)>,
}

impl LiveWork {
    pub(crate) fn snapshot(
        &self,
        instance: &Instance,
        owner: OwnerId,
        rel: bool,
    ) -> Result<LiveStatusSnapshot, GatewayError> {
        let mounted = instance.live_owner(owner, rel)?;
        let (tracked, id) = self
            .registration
            .as_ref()
            .ok_or(GatewayError::StaleRelContext)?;
        if !tracked.ptr_eq(&Arc::downgrade(&mounted)) {
            return Err(GatewayError::StaleRelContext);
        }
        let snapshot = mounted.observe(owner, rel, Some(*id));
        if !tracked.ptr_eq(&Arc::downgrade(&instance.live_owner(owner, rel)?)) {
            return Err(GatewayError::StaleRelContext);
        }
        Ok(snapshot)
    }

    fn update(&self, f: impl FnOnce(&mut Entry)) {
        if let Some((mount, id)) = &self.registration
            && let Some(mount) = mount.upgrade()
            && let Some(entry) = lock(&mount.0).active.get_mut(id)
        {
            f(entry);
        }
    }

    pub(crate) fn unobserved(&self) {
        self.update(|entry| entry.observed = false);
    }

    pub(crate) fn stage(&self) -> Option<LiveStage> {
        let (mount, id) = self.registration.as_ref()?;
        let mount = mount.upgrade()?;
        lock(&mount.0)
            .active
            .get(id)
            .and_then(|entry| entry.item.stage)
    }

    pub(crate) fn begin(
        &self,
        stage: LiveStage,
        reference: OperationReference,
        attempt: Option<usize>,
    ) {
        self.update(|entry| {
            entry.transition(LiveState::Running, Some(stage));
            entry.item.operation_ref = Some(reference);
            entry.item.attempt = attempt;
        });
    }

    pub(crate) fn idle(&self) {
        self.update(|entry| {
            entry.transition(LiveState::Idle, None);
            entry.item.operation_ref = None;
            entry.item.attempt = None;
        });
    }

    pub(crate) fn queued(&self, reference: OperationReference) {
        self.update(|entry| {
            entry.transition(LiveState::Queued, None);
            entry.item.operation_ref = Some(reference);
        });
    }

    pub(crate) fn running(&self, stage: LiveStage) {
        self.update(|entry| entry.transition(LiveState::Running, Some(stage)));
    }

    pub(crate) fn provider(&self, stage: LiveStage, route: LiveRoute) -> ProviderWait<'_> {
        self.waiting(stage, route);
        ProviderWait { work: self, stage }
    }

    fn call_provider<T, E>(
        &self,
        stage: LiveStage,
        route: LiveRoute,
        mut call: impl FnMut() -> Result<T, E>,
    ) -> Result<T, E>
    where
        for<'a> RuntimeEndpointFailure: From<&'a E>,
    {
        let mut processing = false;
        self.update(|entry| processing = entry.item.workflow == LiveWorkflow::Processing);
        let mut retry = [Duration::from_millis(150), Duration::from_millis(500)].into_iter();
        let result = loop {
            let result = {
                let _wait = self.provider(stage, route);
                call()
            };
            let Some(failure) = result.as_ref().err().map(RuntimeEndpointFailure::from) else {
                break result;
            };
            if !processing || !crate::diagnostics::retry_provider_call(failure) {
                break result;
            }
            let Some(delay) = retry.next() else {
                break result;
            };
            self.retry(
                stage,
                DiagnosticDetail::inference(failure),
                Instant::now() + delay,
            );
            std::thread::sleep(delay);
        };
        self.update(|entry| {
            if entry.item.workflow == LiveWorkflow::Processing && entry.item.stage == Some(stage) {
                entry.provider_failure = result
                    .as_ref()
                    .err()
                    .map(|error| DiagnosticDetail::inference(RuntimeEndpointFailure::from(error)));
            }
        });
        result
    }

    pub(crate) fn provider_diagnostic(&self) -> Option<DiagnosticDetail> {
        let (mount, id) = self.registration.as_ref()?;
        let mount = mount.upgrade()?;
        lock(&mount.0)
            .active
            .get(id)
            .filter(|entry| entry.observed)
            .and_then(|entry| entry.provider_failure)
    }

    fn waiting(&self, stage: LiveStage, route: LiveRoute) {
        self.update(|entry| {
            entry.transition(LiveState::Waiting, Some(stage));
            entry.item.route = Some(route);
            entry.item.waiting_on = Some(LiveWaitReason::Provider);
        });
    }

    fn awaiting_delivery(&self, diagnostic: Option<DiagnosticDetail>) {
        self.update(|entry| {
            entry.transition(LiveState::Waiting, Some(LiveStage::Delivery));
            entry.item.waiting_on = Some(LiveWaitReason::Delivery);
            entry.item.diagnostic = diagnostic;
        });
    }

    pub(crate) fn waiting_for_audit(&self) {
        self.update(|entry| {
            entry.transition(LiveState::Waiting, Some(LiveStage::Audit));
            entry.item.waiting_on = Some(LiveWaitReason::Audit);
        });
    }

    pub(crate) fn retry(&self, stage: LiveStage, detail: DiagnosticDetail, at: Instant) {
        self.update(|entry| {
            entry.transition(LiveState::Retrying, Some(stage));
            entry.item.diagnostic = Some(detail);
            entry.retry_at = Some(at);
        });
    }

    pub(crate) fn held(&self, detail: DiagnosticDetail) {
        self.finish(LiveState::Held, Some(detail));
    }

    pub(crate) fn failed(&self, detail: DiagnosticDetail) {
        self.finish(LiveState::Failed, Some(detail));
    }

    pub(crate) fn deferred(&self, detail: DiagnosticDetail) {
        self.finish(LiveState::Retrying, Some(detail));
    }

    pub(crate) fn complete(&self) {
        self.finish(LiveState::Complete, None);
    }

    fn finish(&self, state: LiveState, detail: Option<DiagnosticDetail>) {
        if let Some((mount, id)) = &self.registration
            && let Some(mount) = mount.upgrade()
        {
            let mut rows = lock(&mount.0);
            if let Some(entry) = rows.active.get_mut(id) {
                entry.transition(state, entry.item.stage);
                entry.item.diagnostic = detail;
                let outcome = entry.clone();
                rows.recent.insert(outcome.item.workflow, outcome);
            }
        }
    }

    /// Call only after the workflow receives a committed result.
    pub(crate) fn committed(&self, stage: LiveStage, counts: Option<LiveCounts>) {
        if let Some((mount, id)) = &self.registration
            && let Some(mount) = mount.upgrade()
        {
            let mut rows = lock(&mount.0);
            if let Some(entry) = rows.active.get_mut(id) {
                entry.item.last_progress_at_ms = Some(wall_time());
                entry.item.counts = counts;
                let mut outcome = entry.clone();
                outcome.transition(LiveState::Complete, Some(stage));
                rows.recent.insert(outcome.item.workflow, outcome);
            }
        }
    }
}

/// Status for one retrieval controller. This work is separate from owner-wide rows.
pub struct TurnStatus {
    scope: Arc<LiveOwner>,
    work: Arc<LiveWork>,
}

impl TurnStatus {
    pub fn new(workflow: LiveWorkflow) -> Self {
        let scope = Arc::new(LiveOwner::default());
        let work = Arc::new(scope.track(workflow, Arc::new(|| true)));
        Self { scope, work }
    }

    pub fn snapshot(&self, owner: OwnerId, rel: bool) -> LiveStatusSnapshot {
        self.scope.observe(
            owner,
            rel,
            self.work.registration.as_ref().map(|(_, id)| *id),
        )
    }

    pub fn begin(&self, stage: LiveStage, reference: OperationReference) {
        self.work.begin(stage, reference, None);
    }

    pub fn awaiting_delivery(&self, diagnostic: Option<DiagnosticDetail>) {
        self.work.awaiting_delivery(diagnostic);
    }

    pub fn complete(&self) {
        self.work.complete();
    }

    pub fn failed(&self, diagnostic: DiagnosticDetail) {
        self.work.failed(diagnostic);
    }

    pub fn context_endpoint(&self, endpoint: Arc<dyn GeneralEndpoint>) -> impl GeneralEndpoint {
        ObservedEndpoint {
            endpoint,
            work: self.work.clone(),
            stage: LiveStage::MemoryContext,
            route: LiveRoute::MemoryContext,
        }
    }

    pub fn decision_endpoint(
        &self,
        endpoint: Arc<dyn DecisionEndpoint>,
    ) -> Arc<dyn DecisionEndpoint> {
        Arc::new(ObservedEndpoint {
            endpoint,
            work: self.work.clone(),
            stage: LiveStage::Recall,
            route: LiveRoute::Decision,
        })
    }

    pub fn embedding_endpoint(
        &self,
        endpoint: Arc<dyn EmbeddingEndpoint>,
    ) -> Arc<dyn EmbeddingEndpoint> {
        Arc::new(ObservedEndpoint {
            endpoint,
            work: self.work.clone(),
            stage: LiveStage::Recall,
            route: LiveRoute::Embedding,
        })
    }
}

impl Drop for LiveWork {
    fn drop(&mut self) {
        if let Some((mount, id)) = &self.registration
            && let Some(mount) = mount.upgrade()
        {
            lock(&mount.0).active.remove(id);
        }
    }
}

pub(crate) struct ProviderWait<'a> {
    work: &'a LiveWork,
    stage: LiveStage,
}

impl Drop for ProviderWait<'_> {
    fn drop(&mut self) {
        self.work.running(self.stage);
    }
}

/// Report the wait at the endpoint call, including consumers inside Application.
pub(crate) struct ObservedEndpoint<E, W> {
    pub(crate) endpoint: E,
    pub(crate) work: W,
    pub(crate) stage: LiveStage,
    pub(crate) route: LiveRoute,
}

impl<E, W> GeneralEndpoint for ObservedEndpoint<E, W>
where
    E: Borrow<dyn GeneralEndpoint> + Send + Sync,
    W: Borrow<LiveWork> + Send + Sync,
{
    fn model(&self) -> &str {
        self.endpoint.borrow().model()
    }

    fn complete_json(
        &self,
        prompt: &str,
        payload: &str,
        name: &str,
        schema: &Value,
    ) -> Result<Value, GeneralEndpointError> {
        self.work
            .borrow()
            .call_provider(self.stage, self.route, || {
                self.endpoint
                    .borrow()
                    .complete_json(prompt, payload, name, schema)
            })
    }

    fn complete_json_with_tool(
        &self,
        prompt: &str,
        payload: &str,
        name: &str,
        schema: &Value,
        tool: GeneralTool<'_>,
        run: &mut dyn FnMut(Value) -> Result<Value, GeneralEndpointError>,
    ) -> Result<Value, GeneralEndpointError> {
        let work = self.work.borrow();
        work.call_provider(self.stage, self.route, || {
            self.endpoint.borrow().complete_json_with_tool(
                prompt,
                payload,
                name,
                schema,
                GeneralTool {
                    name: tool.name,
                    schema: tool.schema,
                    max_results: tool.max_results,
                    max_input_bytes: tool.max_input_bytes,
                },
                &mut |request| {
                    work.running(self.stage);
                    let result = run(request);
                    work.waiting(self.stage, self.route);
                    result
                },
            )
        })
    }
}

impl<E, W> DecisionEndpoint for ObservedEndpoint<E, W>
where
    E: Borrow<dyn DecisionEndpoint> + Send + Sync,
    W: Borrow<LiveWork> + Send + Sync,
{
    fn model(&self) -> &str {
        self.endpoint.borrow().model()
    }

    fn evaluate(&self, state: &Value, questions: &Value) -> Result<Value, DecisionEndpointError> {
        self.work
            .borrow()
            .call_provider(self.stage, self.route, || {
                self.endpoint.borrow().evaluate(state, questions)
            })
    }

    fn evaluate_bounded(
        &self,
        state: &Value,
        questions: &Value,
        max_response_bytes: usize,
    ) -> Result<Value, DecisionEndpointError> {
        self.work
            .borrow()
            .call_provider(self.stage, self.route, || {
                self.endpoint
                    .borrow()
                    .evaluate_bounded(state, questions, max_response_bytes)
            })
    }
}

impl<E, W> EmbeddingEndpoint for ObservedEndpoint<E, W>
where
    E: Borrow<dyn EmbeddingEndpoint> + Send + Sync,
    W: Borrow<LiveWork> + Send + Sync,
{
    fn model(&self) -> Option<&str> {
        self.endpoint.borrow().model()
    }

    fn dimensions(&self) -> u32 {
        self.endpoint.borrow().dimensions()
    }

    fn normalization(&self) -> EmbeddingNormalization {
        self.endpoint.borrow().normalization()
    }

    fn supports_bounded_embedding(&self) -> bool {
        self.endpoint.borrow().supports_bounded_embedding()
    }

    fn embed(
        &self,
        mode: EmbeddingMode,
        inputs: &[String],
    ) -> Result<Vec<Vec<f32>>, EmbeddingEndpointError> {
        self.work
            .borrow()
            .call_provider(self.stage, self.route, || {
                let endpoint = self.endpoint.borrow();
                let rows = endpoint.embed(mode, inputs)?;
                self.checked_embedding_rows(endpoint, inputs.len(), rows)
            })
    }

    fn embed_bounded(
        &self,
        mode: EmbeddingMode,
        inputs: &[String],
        max_response_bytes: usize,
    ) -> Result<Vec<Vec<f32>>, EmbeddingEndpointError> {
        self.work
            .borrow()
            .call_provider(self.stage, self.route, || {
                let endpoint = self.endpoint.borrow();
                let rows = endpoint.embed_bounded(mode, inputs, max_response_bytes)?;
                self.checked_embedding_rows(endpoint, inputs.len(), rows)
            })
    }
}

impl<E, W> ObservedEndpoint<E, W> {
    fn checked_embedding_rows(
        &self,
        endpoint: &dyn EmbeddingEndpoint,
        expected: usize,
        rows: Vec<Vec<f32>>,
    ) -> Result<Vec<Vec<f32>>, EmbeddingEndpointError> {
        if self.stage == LiveStage::Vectors
            && (rows.len() != expected
                || rows.iter().any(|row| {
                    row.len() != endpoint.dimensions() as usize
                        || row.iter().any(|value| !value.is_finite())
                }))
        {
            return Err(EmbeddingEndpointError::InvalidResponse(
                "embedding response does not cover the requested rows",
            ));
        }
        Ok(rows)
    }
}

fn milliseconds(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn wall_time() -> u64 {
    milliseconds(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default(),
    )
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(crate) fn work_failure(error: &GatewayError) -> DiagnosticDetail {
    DiagnosticDetail::new(match error {
        GatewayError::CredentialRevoked => DiagnosticCode::AuthorizationRevoked,
        GatewayError::UnauthorizedRel { .. }
        | GatewayError::UnauthorizedPhy { .. }
        | GatewayError::InvalidCredential => DiagnosticCode::AuthorizationDenied,
        GatewayError::NativeImportConflict => DiagnosticCode::Conflict,
        GatewayError::OwnerSession(crate::OwnerSessionError::ManagementConflict) => {
            DiagnosticCode::Conflict
        }
        GatewayError::StaleRelContext | GatewayError::StaleRetrieval => DiagnosticCode::StaleCut,
        GatewayError::OwnerSession(error) if error.is_processing_race() => DiagnosticCode::StaleCut,
        GatewayError::WriterUnavailable => DiagnosticCode::WriterUnavailable,
        GatewayError::PerceptionInference { failure, .. } => {
            return DiagnosticDetail::inference(*failure);
        }
        _ => DiagnosticCode::HostUnavailable,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn processing_provider_diagnostic_retains_safe_retry_metadata() {
        let scope = Arc::new(LiveOwner::default());
        let owner = OwnerId::from_bytes([2; 16]);
        let work = scope.track(LiveWorkflow::Processing, Arc::new(|| true));
        let reference = OperationReference::new();
        with_rate_limit(reference, &work);
        let diagnostic = work.provider_diagnostic().unwrap();
        work.failed(diagnostic);
        let snapshot = scope.observe(owner, true, None);
        let data = serde_json::to_value(snapshot).unwrap();
        let detail = &data["items"][0]["diagnostic"];
        assert_eq!(detail["code"], "inference_backpressure");
        assert_eq!(detail["retry_after_ms"], 3000);
        assert_eq!(detail["operation_ref"], reference.to_string());
        assert!(!data.to_string().contains("provider-body-secret"));

        work.call_provider(LiveStage::Dream, LiveRoute::General, || {
            Ok::<_, GeneralEndpointError>(())
        })
        .unwrap();
        assert!(work.provider_diagnostic().is_none());
        with_rate_limit(reference, &work);
        work.running(LiveStage::Publication);
        assert!(work.provider_diagnostic().is_none());
    }

    fn with_rate_limit(reference: OperationReference, work: &LiveWork) {
        crate::diagnostics::with_operation_reference(reference, || {
            let result: Result<(), _> =
                work.call_provider(LiveStage::Dream, LiveRoute::General, || {
                    Err(GeneralEndpointError::Backpressure {
                        message: "provider-body-secret".into(),
                        retry_after: Some(Duration::from_secs(3)),
                    })
                });
            assert!(result.is_err());
        });
    }

    #[test]
    fn owner_snapshot_bounds_active_rows_and_reports_a_terminal_outcome_once() {
        let scope = Arc::new(LiveOwner::default());
        let owner = OwnerId::from_bytes([1; 16]);
        let work = scope.track(LiveWorkflow::Processing, Arc::new(|| true));
        work.begin(LiveStage::Publication, OperationReference::new(), None);
        work.committed(LiveStage::Publication, None);
        work.complete();
        let terminal = scope.observe(owner, true, None);
        assert_eq!(terminal.items.len(), 1);
        assert_eq!(terminal.items[0].state, LiveState::Complete);
        drop(work);
        assert_eq!(scope.observe(owner, true, None).items.len(), 1);

        let _active: Vec<_> = (0..MAX_ITEMS + 1)
            .map(|_| {
                let work = scope.track(LiveWorkflow::Import, Arc::new(|| true));
                work.queued(OperationReference::new());
                work
            })
            .collect();
        let current = scope.observe(owner, true, None);
        assert!(current.truncated);
        assert_eq!(current.items.len(), MAX_ITEMS);
        assert!(
            current
                .items
                .iter()
                .all(|item| item.state == LiveState::Queued)
        );
    }
}
