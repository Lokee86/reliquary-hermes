//! Profile-bound, bounded broker between Root and the Hermes Python worker.
use crate::{
    embedding_route::EmbeddingRoute,
    service_http::{HttpError, HttpResponse, UNAVAILABLE, hex},
    service_protocol::{decode, valid_id},
};
use reliquary_memory::{
    ConfiguredRuntime, DecisionEndpoint, DecisionEndpointError, GeneralEndpoint,
    GeneralEndpointError, GeneralTool,
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

pub(crate) const IDENTITY: &str = crate::service_http::INFERENCE_IDENTITY;
pub(crate) const CLAIM: &str = crate::service_http::INFERENCE_CLAIM;
pub(crate) const REQUEST_PART: &str = crate::service_http::INFERENCE_REQUEST_PART;
pub(crate) const RESULT_START: &str = crate::service_http::INFERENCE_RESULT_START;
pub(crate) const RESULT_PART: &str = crate::service_http::INFERENCE_RESULT_PART;
pub(crate) const CANCEL: &str = crate::service_http::INFERENCE_CANCEL;
pub(crate) const HEARTBEAT: &str = crate::service_http::INFERENCE_HEARTBEAT;
pub(crate) const WORKER_ERROR: &str = crate::service_http::INFERENCE_WORKER_ERROR;

const MAX_PENDING: usize = 4;
const MAX_JOB_BYTES: usize = 8 * 1024 * 1024;
const MAX_NATIVE_RESPONSE_BYTES: usize = 1024 * 1024;
const NATIVE_RESULT_METADATA_BYTES: usize = 1024;
const NATIVE_DECISION: &str = "native_decision";
const PART_BYTES: usize = 64 * 1024;
pub(crate) const WORKER_PROTOCOL_VERSION: u64 = 3;
const JOB_TIMEOUT: Duration = Duration::from_secs(60);
const WORKER_TTL: Duration = Duration::from_secs(30);
const STALE: HttpError = HttpError::new(409, "inference_stale", false);

#[derive(Clone)]
pub(crate) struct Broker(Arc<Shared>);

struct GeneralAdapter {
    broker: Broker,
    model: String,
    epoch: u64,
}
struct NativeDecisionAdapter {
    broker: Broker,
    model: String,
    epoch: u64,
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

struct State {
    epoch: u64,
    identity: Option<Identity>,
    worker_id: Option<String>,
    heartbeat: Option<Instant>,
    profile_id: Option<String>,
    instance_id: Option<String>,
    service_lease_id: Option<String>,
    worker_error: Option<&'static str>,
    queue: VecDeque<String>,
    jobs: BTreeMap<String, Job>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Identity {
    general_provider: String,
    general_model: String,
    native_decision: Option<NativeDecisionIdentity>,
}

struct Job {
    id: String,
    correlation_id: String,
    operation: &'static str,
    profile_id: String,
    instance_id: String,
    epoch: u64,
    deadline: Instant,
    request: Vec<u8>,
    request_digest: String,
    result_limit: usize,
    result: Option<Result<Value, &'static str>>,
    cancelled: bool,
    result_manifest: Option<ResultManifest>,
    result_parts: BTreeMap<usize, Vec<u8>>,
}

#[derive(Clone)]
struct ResultManifest {
    part_count: usize,
    total_bytes: usize,
    digest: String,
    provider: String,
    model: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IdentityRequest {
    worker_id: String,
    profile_id: String,
    instance_id: String,
    service_lease_id: String,
    general: Pair,
    native_decision: Option<NativeDecisionIdentity>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
struct NativeDecisionIdentity {
    route_id: String,
    model: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Pair {
    provider: String,
    model: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClaimRequest {
    worker_id: String,
    profile_id: String,
    instance_id: String,
    service_lease_id: String,
    wait_ms: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PartRequest {
    worker_id: String,
    job_id: String,
    correlation_id: String,
    lease_epoch: u64,
    part_index: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResultStart {
    worker_id: String,
    job_id: String,
    correlation_id: String,
    lease_epoch: u64,
    status: String,
    provider: Option<String>,
    model: Option<String>,
    #[serde(rename = "usage")]
    _usage: Option<Value>,
    error_code: Option<String>,
    part_count: usize,
    total_bytes: usize,
    sha256: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResultPart {
    worker_id: String,
    job_id: String,
    correlation_id: String,
    lease_epoch: u64,
    part_index: usize,
    part_count: usize,
    total_bytes: usize,
    sha256: String,
    data_b64: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct JobRequest {
    worker_id: String,
    job_id: String,
    correlation_id: String,
    lease_epoch: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HeartbeatRequest {
    worker_id: String,
    profile_id: String,
    instance_id: String,
    service_lease_id: String,
    active_job_id: Option<String>,
    lease_epoch: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkerErrorRequest {
    worker_id: String,
    profile_id: String,
    instance_id: String,
    service_lease_id: String,
    error_code: String,
}

impl Broker {
    pub(crate) fn new() -> Self {
        Self(Arc::new(Shared {
            state: Mutex::new(State {
                epoch: 1,
                identity: None,
                worker_id: None,
                heartbeat: None,
                profile_id: None,
                instance_id: None,
                service_lease_id: None,
                worker_error: None,
                queue: VecDeque::new(),
                jobs: BTreeMap::new(),
            }),
            changed: Condvar::new(),
        }))
    }

    pub(crate) fn handle(
        &self,
        path: &str,
        body: &[u8],
        profile: &str,
        instance: &str,
        lease: &str,
    ) -> Result<HttpResponse, HttpError> {
        match path {
            IDENTITY => self.identity(body, profile, instance, lease),
            CLAIM => self.claim(body, profile, instance, lease),
            REQUEST_PART => self.request_part(body),
            RESULT_START => self.result_start(body),
            RESULT_PART => self.result_part(body),
            CANCEL => self.cancel(body),
            HEARTBEAT => self.heartbeat(body, profile, instance, lease),
            WORKER_ERROR => self.worker_error(body, profile, instance, lease),
            _ => Err(crate::service_http::INVALID),
        }
    }

    fn identity(
        &self,
        body: &[u8],
        profile: &str,
        instance: &str,
        lease: &str,
    ) -> Result<HttpResponse, HttpError> {
        let request: IdentityRequest = decode_worker_binding(body)?;
        if !valid_id(&request.worker_id)
            || request.profile_id != profile
            || request.instance_id != instance
            || request.service_lease_id != lease
            || !safe_identity(&request)
        {
            return Err(crate::service_http::FORBIDDEN);
        }
        let identity = Identity {
            general_provider: request.general.provider,
            general_model: request.general.model,
            native_decision: request.native_decision,
        };
        let mut state = self.0.state.lock().map_err(|_| UNAVAILABLE)?;
        if state.worker_id.as_deref() == Some(request.worker_id.as_str())
            && state.identity.as_ref() == Some(&identity)
            && state.heartbeat.is_some_and(|at| at.elapsed() <= WORKER_TTL)
        {
            state.heartbeat = Some(Instant::now());
        } else {
            invalidate(&mut state);
            state.epoch = state.epoch.wrapping_add(1).max(1);
            state.identity = Some(identity.clone());
            state.worker_id = Some(request.worker_id);
            state.heartbeat = Some(Instant::now());
        }
        state.profile_id = Some(request.profile_id);
        state.instance_id = Some(request.instance_id);
        state.service_lease_id = Some(request.service_lease_id);
        state.worker_error = None;
        let epoch = state.epoch;
        drop(state);
        self.0.changed.notify_all();
        Ok(HttpResponse::ok(json!({
            "state":"bound",
            "protocol_version":WORKER_PROTOCOL_VERSION,
            "lease_epoch":epoch,
            "identity":identity_wire(&identity)
        })))
    }

    fn claim(
        &self,
        body: &[u8],
        profile: &str,
        instance: &str,
        lease: &str,
    ) -> Result<HttpResponse, HttpError> {
        let request: ClaimRequest = decode(body).map_err(|_| crate::service_http::INVALID)?;
        if request.profile_id != profile
            || request.instance_id != instance
            || request.service_lease_id != lease
            || request.wait_ms > 1000
        {
            return Err(crate::service_http::FORBIDDEN);
        }
        let end = Instant::now() + Duration::from_millis(request.wait_ms);
        let mut state = self.0.state.lock().map_err(|_| UNAVAILABLE)?;
        if !worker_valid(&state, &request.worker_id) {
            return Err(crate::service_http::UNAVAILABLE);
        }
        loop {
            while let Some(id) = state.queue.pop_front() {
                if let Some(job) = state.jobs.get(&id) {
                    if !job.cancelled && job.deadline > Instant::now() && job.epoch == state.epoch {
                        let deadline_ms = job
                            .deadline
                            .saturating_duration_since(Instant::now())
                            .as_millis()
                            .max(1);
                        let result = json!({"state":"claimed","job_id":job.id,"correlation_id":job.correlation_id,"operation":job.operation,"profile_id":job.profile_id,"instance_id":job.instance_id,"lease_epoch":job.epoch,"deadline_ms":deadline_ms,"request":{"part_count":part_count(job.request.len()),"total_bytes":job.request.len(),"sha256":job.request_digest}});
                        return Ok(HttpResponse::ok(result));
                    }
                }
            }
            if request.wait_ms == 0 || Instant::now() >= end {
                return Ok(HttpResponse::ok(json!({"state":"idle"})));
            }
            let wait = end.saturating_duration_since(Instant::now());
            let (next, _) = self
                .0
                .changed
                .wait_timeout(state, wait)
                .map_err(|_| UNAVAILABLE)?;
            state = next;
            if !worker_valid(&state, &request.worker_id) {
                return Err(crate::service_http::UNAVAILABLE);
            }
        }
    }

    fn request_part(&self, body: &[u8]) -> Result<HttpResponse, HttpError> {
        let request: PartRequest = decode(body).map_err(|_| crate::service_http::INVALID)?;
        let state = self.0.state.lock().map_err(|_| UNAVAILABLE)?;
        let job = job_for(
            &state,
            &request.worker_id,
            &request.job_id,
            &request.correlation_id,
            request.lease_epoch,
        )?;
        if request.part_index >= part_count(job.request.len()) {
            return Err(crate::service_http::INVALID);
        }
        let start = request
            .part_index
            .checked_mul(PART_BYTES)
            .ok_or(crate::service_http::INVALID)?;
        let bytes = job
            .request
            .get(start..(start + PART_BYTES).min(job.request.len()))
            .ok_or(crate::service_http::INVALID)?;
        Ok(HttpResponse::ok(
            json!({"job_id":job.id,"correlation_id":job.correlation_id,"lease_epoch":job.epoch,"part_index":request.part_index,"part_count":part_count(job.request.len()),"total_bytes":job.request.len(),"sha256":job.request_digest,"data_b64":b64(bytes)}),
        ))
    }

    fn result_start(&self, body: &[u8]) -> Result<HttpResponse, HttpError> {
        let request: ResultStart = decode(body).map_err(|_| crate::service_http::INVALID)?;
        let mut state = self.0.state.lock().map_err(|_| UNAVAILABLE)?;
        let epoch = state.epoch;
        let identity = state.identity.clone().ok_or(UNAVAILABLE)?;
        let worker = state.worker_id.clone().ok_or(UNAVAILABLE)?;
        let worker_alive = state.heartbeat.is_some_and(|at| at.elapsed() <= WORKER_TTL);
        let job = state.jobs.get(&request.job_id).ok_or(STALE)?;
        if worker != request.worker_id
            || !worker_alive
            || request.lease_epoch != epoch
            || job.epoch != epoch
            || job.correlation_id != request.correlation_id
            || job.cancelled
            || job.deadline <= Instant::now()
        {
            return Err(STALE);
        }
        let operation = job.operation;
        if request.status == "error" {
            let error = match request.error_code.as_deref() {
                Some("inference_timeout") => "inference_timeout",
                Some("inference_invalid_response") => "inference_invalid_response",
                Some("inference_cancelled") => "inference_cancelled",
                Some("inference_stale" | "inference_identity_changed") => "inference_stale",
                Some("inference_backpressure") => "inference_backpressure",
                Some("inference_unsupported") => "inference_unsupported",
                _ => "inference_unavailable",
            };
            state.jobs.get_mut(&request.job_id).ok_or(STALE)?.result = Some(Err(error));
            self.0.changed.notify_all();
            return Ok(HttpResponse::ok(json!({"state":"accepted"})));
        }
        if request.status != "ok"
            || request.part_count == 0
            || request.part_count > MAX_JOB_BYTES.div_ceil(PART_BYTES)
            || request.total_bytes == 0
            || request.total_bytes > job.result_limit
            || request.part_count != part_count(request.total_bytes)
            || request.sha256.len() != 64
        {
            return Err(crate::service_http::INVALID);
        }
        if !matches_identity(
            &identity,
            operation,
            request.provider.as_deref(),
            request.model.as_deref(),
        ) {
            if operation == NATIVE_DECISION {
                state.jobs.get_mut(&request.job_id).ok_or(STALE)?.result =
                    Some(Err("inference_invalid_response"));
                self.0.changed.notify_all();
                return Err(STALE);
            }

            invalidate(&mut state);
            state.epoch = state.epoch.wrapping_add(1).max(1);
            state.identity = None;
            state.worker_error = Some("inference_stale");
            drop(state);
            self.0.changed.notify_all();
            return Err(STALE);
        }
        let job = state.jobs.get_mut(&request.job_id).ok_or(STALE)?;
        job.result_manifest = Some(ResultManifest {
            part_count: request.part_count,
            total_bytes: request.total_bytes,
            digest: request.sha256,
            provider: request.provider.ok_or(crate::service_http::INVALID)?,
            model: request.model.ok_or(crate::service_http::INVALID)?,
        });
        job.result_parts.clear();
        Ok(HttpResponse::ok(json!({"state":"accepted"})))
    }

    fn result_part(&self, body: &[u8]) -> Result<HttpResponse, HttpError> {
        let request: ResultPart = decode(body).map_err(|_| crate::service_http::INVALID)?;
        let mut state = self.0.state.lock().map_err(|_| UNAVAILABLE)?;
        let identity = state.identity.clone().ok_or(STALE)?;
        let worker = state.worker_id.clone().ok_or(UNAVAILABLE)?;
        let epoch = state.epoch;
        let worker_alive = state.heartbeat.is_some_and(|at| at.elapsed() <= WORKER_TTL);
        let mut stale = false;
        {
            let job = state.jobs.get_mut(&request.job_id).ok_or(STALE)?;
            let manifest = job
                .result_manifest
                .clone()
                .ok_or(crate::service_http::INVALID)?;
            if worker != request.worker_id
                || !worker_alive
                || epoch != request.lease_epoch
                || job.epoch != epoch
                || job.correlation_id != request.correlation_id
                || job.cancelled
                || job.result.is_some()
                || job.deadline <= Instant::now()
                || request.part_count != manifest.part_count
                || request.total_bytes != manifest.total_bytes
                || request.sha256 != manifest.digest
                || request.part_index >= manifest.part_count
            {
                return Err(STALE);
            }
            let part = unb64(&request.data_b64).ok_or(crate::service_http::INVALID)?;
            if part.is_empty()
                || part.len() > PART_BYTES
                || (request.part_index + 1 < manifest.part_count && part.len() != PART_BYTES)
                || job.result_parts.insert(request.part_index, part).is_some()
            {
                return Err(crate::service_http::INVALID);
            }
            if job.result_parts.len() == manifest.part_count {
                let mut bytes = Vec::with_capacity(manifest.total_bytes);
                for index in 0..manifest.part_count {
                    bytes.extend_from_slice(
                        job.result_parts
                            .get(&index)
                            .ok_or(crate::service_http::INVALID)?,
                    );
                }
                if bytes.len() != manifest.total_bytes
                    || hex(&Sha256::digest(&bytes)) != manifest.digest
                {
                    job.result = Some(Err("inference_invalid_response"));
                } else {
                    let value =
                        decode::<Value>(&bytes).map_err(|_| crate::service_http::INVALID)?;
                    if response_identity_matches(
                        &identity,
                        job.operation,
                        &manifest.provider,
                        &manifest.model,
                        &value,
                    ) {
                        job.result = Some(Ok(value));
                    } else if job.operation == NATIVE_DECISION {
                        job.result = Some(Err("inference_invalid_response"));
                    } else {
                        job.result = Some(Err("inference_stale"));
                        stale = true;
                    }
                }
            }
        }
        if stale {
            invalidate(&mut state);
            state.epoch = state.epoch.wrapping_add(1).max(1);
            state.identity = None;
            state.worker_error = Some("inference_stale");
        }
        self.0.changed.notify_all();
        Ok(HttpResponse::ok(json!({"state":"accepted"})))
    }

    fn cancel(&self, body: &[u8]) -> Result<HttpResponse, HttpError> {
        let request: JobRequest = decode(body).map_err(|_| crate::service_http::INVALID)?;
        let mut state = self.0.state.lock().map_err(|_| UNAVAILABLE)?;
        let job = job_for_mut(
            &mut state,
            &request.worker_id,
            &request.job_id,
            &request.correlation_id,
            request.lease_epoch,
        )?;
        job.cancelled = true;
        if job.result.is_none() {
            job.result = Some(Err("inference_cancelled"));
        }
        self.0.changed.notify_all();
        Ok(HttpResponse::ok(json!({"state":"cancelled"})))
    }

    fn heartbeat(
        &self,
        body: &[u8],
        profile: &str,
        instance: &str,
        lease: &str,
    ) -> Result<HttpResponse, HttpError> {
        let request: HeartbeatRequest = decode(body).map_err(|_| crate::service_http::INVALID)?;
        let mut state = self.0.state.lock().map_err(|_| UNAVAILABLE)?;
        if request.profile_id != profile
            || request.instance_id != instance
            || request.service_lease_id != lease
            || !worker_valid(&state, &request.worker_id)
            || request.lease_epoch != state.epoch
        {
            return Err(crate::service_http::UNAVAILABLE);
        }
        if let Some(id) = request.active_job_id.as_deref() {
            if !state
                .jobs
                .get(id)
                .is_some_and(|job| job.epoch == state.epoch && !job.cancelled)
            {
                return Err(crate::service_http::UNAVAILABLE);
            }
        }
        state.heartbeat = Some(Instant::now());
        Ok(HttpResponse::ok(
            json!({"state":"alive","lease_epoch":state.epoch}),
        ))
    }

    fn worker_error(
        &self,
        body: &[u8],
        profile: &str,
        instance: &str,
        lease: &str,
    ) -> Result<HttpResponse, HttpError> {
        let request: WorkerErrorRequest = decode_worker_binding(body)?;
        if !valid_id(&request.worker_id)
            || request.profile_id != profile
            || request.instance_id != instance
            || request.service_lease_id != lease
        {
            return Err(crate::service_http::FORBIDDEN);
        }
        let code = match request.error_code.as_str() {
            "inference_unavailable" => "inference_unavailable",
            _ => return Err(crate::service_http::INVALID),
        };
        let mut state = self.0.state.lock().map_err(|_| UNAVAILABLE)?;
        if state
            .worker_id
            .as_deref()
            .is_some_and(|worker| worker != request.worker_id && worker_valid(&state, worker))
        {
            return Err(STALE);
        }
        invalidate(&mut state);
        state.epoch = state.epoch.wrapping_add(1).max(1);
        state.identity = None;
        state.worker_id = Some(request.worker_id);
        state.profile_id = Some(request.profile_id);
        state.instance_id = Some(request.instance_id);
        state.service_lease_id = Some(request.service_lease_id);
        state.heartbeat = Some(Instant::now());
        state.worker_error = Some(code);
        drop(state);
        self.0.changed.notify_all();
        Ok(HttpResponse::ok(json!({"state":"accepted"})))
    }

    pub(crate) fn native_epoch(&self) -> Option<u64> {
        let state = self.0.state.lock().ok()?;
        let worker = state.worker_id.as_deref()?;
        if worker_valid(&state, worker) && state.identity.as_ref()?.native_decision.is_some() {
            Some(state.epoch)
        } else {
            None
        }
    }

    pub(crate) fn stop(&self) {
        if let Ok(mut state) = self.0.state.lock() {
            state.identity = None;
            invalidate(&mut state);
            self.0.changed.notify_all();
        }
    }

    pub(crate) fn unavailable_code(&self) -> Option<&'static str> {
        let Ok(state) = self.0.state.lock() else {
            return Some("inference_unavailable");
        };
        state.worker_error.or_else(|| {
            let ready = state.identity.is_some()
                && state
                    .worker_id
                    .as_deref()
                    .is_some_and(|worker| worker_valid(&state, worker));
            (!ready).then_some("inference_unavailable")
        })
    }

    #[cfg(test)]
    fn invoke(&self, operation: &'static str, payload: Value) -> Result<Value, &'static str> {
        self.invoke_bound(
            operation,
            payload,
            Instant::now() + JOB_TIMEOUT,
            None,
            MAX_JOB_BYTES,
        )
    }

    fn invoke_bound(
        &self,
        operation: &'static str,
        payload: Value,
        deadline: Instant,
        expected_epoch: Option<u64>,
        result_limit: usize,
    ) -> Result<Value, &'static str> {
        let bytes = serde_json::to_vec(&payload).map_err(|_| "inference_invalid_response")?;
        if bytes.len() > MAX_JOB_BYTES {
            return Err("inference_invalid_response");
        }
        let id = opaque_id().ok_or("inference_unavailable")?;
        let correlation = opaque_id().ok_or("inference_unavailable")?;
        if deadline <= Instant::now() {
            return Err("inference_timeout");
        }
        let mut state = self.0.state.lock().map_err(|_| "inference_unavailable")?;
        let identity = state.identity.as_ref().ok_or("inference_unavailable")?;
        if operation == NATIVE_DECISION && identity.native_decision.is_none() {
            return Err("inference_unavailable");
        }
        if expected_epoch.is_some_and(|expected| expected != state.epoch) {
            return Err("inference_stale");
        }
        if state.heartbeat.is_none_or(|at| at.elapsed() > WORKER_TTL) || state.worker_id.is_none() {
            return Err("inference_unavailable");
        }
        if state
            .jobs
            .values()
            .filter(|job| job.result.is_none() && !job.cancelled)
            .count()
            >= MAX_PENDING
        {
            return Err("inference_backpressure");
        }
        let epoch = state.epoch;
        let profile_id = state.profile_id.clone().ok_or("inference_unavailable")?;
        let instance_id = state.instance_id.clone().ok_or("inference_unavailable")?;
        let mut job = Job {
            id: id.clone(),
            correlation_id: correlation,
            operation,
            profile_id,
            instance_id,
            epoch,
            deadline,
            request: bytes,
            request_digest: String::new(),
            result_limit,
            result: None,
            cancelled: false,
            result_manifest: None,
            result_parts: BTreeMap::new(),
        };
        job.request_digest = hex(&Sha256::digest(&job.request));
        state.queue.push_back(id.clone());
        state.jobs.insert(id.clone(), job);
        self.0.changed.notify_all();
        loop {
            if state.heartbeat.is_none_or(|at| at.elapsed() > WORKER_TTL) {
                state.jobs.remove(&id);
                return Err("inference_unavailable");
            }
            if let Some(job) = state.jobs.get(&id) {
                if let Some(result) = job.result.as_ref() {
                    let result = result.clone();
                    state.jobs.remove(&id);
                    return result;
                }
                if job.epoch != state.epoch || job.deadline <= Instant::now() {
                    if let Some(job) = state.jobs.get_mut(&id) {
                        job.cancelled = true;
                    }
                    state.jobs.remove(&id);
                    return Err("inference_timeout");
                }
            } else {
                return Err("inference_stale");
            }
            let job_wait = state
                .jobs
                .get(&id)
                .map(|job| job.deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_default();
            let worker_wait = state
                .heartbeat
                .map(|at| (at + WORKER_TTL).saturating_duration_since(Instant::now()))
                .unwrap_or_default();
            let wait = job_wait.min(worker_wait);
            let (next, _) = self
                .0
                .changed
                .wait_timeout(state, wait)
                .map_err(|_| "inference_unavailable")?;
            state = next;
        }
    }

    pub(crate) fn bind_runtime(
        &self,
        embedding: &EmbeddingRoute,
    ) -> Result<Arc<ConfiguredRuntime>, &'static str> {
        let (request, epoch) = {
            let state = self.0.state.lock().map_err(|_| "inference_unavailable")?;
            (
                state.identity.clone().ok_or("inference_unavailable")?,
                state.epoch,
            )
        };
        let hosted_identity =
            embedding.hosted_identity(&request.general_provider, &request.general_model)?;
        let general: Arc<dyn GeneralEndpoint> = Arc::new(GeneralAdapter {
            broker: self.clone(),
            model: request.general_model.clone(),
            epoch,
        });
        let mut runtime =
            ConfiguredRuntime::hosted(general, Arc::clone(&embedding.endpoint), hosted_identity)
                .map_err(|_| "inference_invalid_response")?;
        if let Some(endpoint) = &embedding.memory_context {
            runtime = runtime.with_memory_context_endpoint(Arc::clone(endpoint));
        }
        if let Some(route) = &request.native_decision {
            runtime = runtime
                .with_native_perception_decision(
                    Arc::new(NativeDecisionAdapter {
                        broker: self.clone(),
                        model: route.model.clone(),
                        epoch,
                    }),
                    &route.route_id,
                )
                .map_err(|_| "inference_invalid_response")?;
        }
        let state = self.0.state.lock().map_err(|_| "inference_unavailable")?;
        if state.identity.as_ref() != Some(&request) || state.epoch != epoch {
            return Err("inference_stale");
        }
        Ok(Arc::new(runtime))
    }
}

impl GeneralEndpoint for GeneralAdapter {
    fn model(&self) -> &str {
        &self.model
    }
    fn complete_json(
        &self,
        system_prompt: &str,
        user_payload: &str,
        schema_name: &str,
        schema: &Value,
    ) -> Result<Value, GeneralEndpointError> {
        self.complete_at(
            system_prompt,
            user_payload,
            schema_name,
            schema,
            Instant::now() + JOB_TIMEOUT,
        )
    }

    fn complete_json_with_tool(
        &self,
        system_prompt: &str,
        user_payload: &str,
        schema_name: &str,
        schema: &Value,
        tool: GeneralTool<'_>,
        count: &mut dyn FnMut(Value) -> Result<Value, GeneralEndpointError>,
    ) -> Result<Value, GeneralEndpointError> {
        let deadline = Instant::now() + JOB_TIMEOUT;
        crate::hosted_ego_tool::run_job(
            system_prompt,
            user_payload,
            schema,
            tool,
            count,
            |prompt, input, envelope| {
                self.complete_at(prompt, input, schema_name, envelope, deadline)
            },
        )
    }
}

impl GeneralAdapter {
    fn complete_at(
        &self,
        system_prompt: &str,
        user_payload: &str,
        schema_name: &str,
        schema: &Value,
        deadline: Instant,
    ) -> Result<Value, GeneralEndpointError> {
        let payload = json!({"instructions":system_prompt,"input":[{"type":"text","text":user_payload}],"json_schema":schema,"schema_name":schema_name,"purpose":"general"});
        let value = self
            .broker
            .invoke_bound(
                "complete_structured",
                payload,
                deadline,
                Some(self.epoch),
                MAX_JOB_BYTES,
            )
            .map_err(general_error)?;
        value
            .get("parsed")
            .cloned()
            .ok_or(GeneralEndpointError::InvalidResponse(
                "hosted_structured_result",
            ))
    }
}

impl DecisionEndpoint for NativeDecisionAdapter {
    fn model(&self) -> &str {
        &self.model
    }

    fn evaluate(&self, state: &Value, questions: &Value) -> Result<Value, DecisionEndpointError> {
        self.evaluate_bounded(state, questions, MAX_NATIVE_RESPONSE_BYTES)
    }

    fn evaluate_bounded(
        &self,
        state: &Value,
        questions: &Value,
        max_response_bytes: usize,
    ) -> Result<Value, DecisionEndpointError> {
        let limit = max_response_bytes.min(MAX_NATIVE_RESPONSE_BYTES);
        if limit == 0 {
            return Err(DecisionEndpointError::InvalidResponse(
                "native_decision_result_limit",
            ));
        }
        let request = json!({
            "model": self.model,
            "state": state,
            "questions": questions,
            "max_response_bytes": limit,
        });
        let value = self
            .broker
            .invoke_bound(
                NATIVE_DECISION,
                request,
                Instant::now() + JOB_TIMEOUT,
                Some(self.epoch),
                limit + NATIVE_RESULT_METADATA_BYTES,
            )
            .map_err(|code| match code {
                "inference_invalid_response" => {
                    DecisionEndpointError::InvalidResponse("native_decision_result")
                }
                "inference_backpressure" => DecisionEndpointError::Backpressure {
                    message: "native decision temporarily unavailable".into(),
                    retry_after: Some(Duration::from_secs(1)),
                },
                _ => DecisionEndpointError::Failure(code.into()),
            })?;
        let reply = value
            .get("parsed")
            .ok_or(DecisionEndpointError::InvalidResponse(
                "native_decision_result",
            ))?;
        if serde_json::to_vec(reply).map_or(true, |bytes| bytes.len() > limit) {
            return Err(DecisionEndpointError::InvalidResponse(
                "native_decision_result_limit",
            ));
        }
        Ok(reply.clone())
    }
}

fn decode_worker_binding<T: DeserializeOwned>(body: &[u8]) -> Result<T, HttpError> {
    let mut value: Value = decode(body).map_err(|_| crate::service_http::INVALID)?;
    let binding = value.as_object_mut().ok_or(crate::service_http::INVALID)?;
    if binding
        .remove("protocol_version")
        .and_then(|value| value.as_u64())
        != Some(WORKER_PROTOCOL_VERSION)
    {
        return Err(HttpError::new(409, "inference_protocol_mismatch", false));
    }
    serde_json::from_value(value).map_err(|_| crate::service_http::INVALID)
}

fn safe_identity(request: &IdentityRequest) -> bool {
    [&request.general.provider, &request.general.model]
        .iter()
        .all(|value| {
            !value.is_empty() && value.len() <= 256 && !value.chars().any(char::is_control)
        })
        && request.native_decision.as_ref().is_none_or(|route| {
            route.route_id.len() == 64
                && route
                    .route_id
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                && !route.model.trim().is_empty()
                && route.model.len() <= 256
                && !route.model.chars().any(char::is_control)
        })
}
fn identity_wire(identity: &Identity) -> Value {
    let mut wire = json!({"general": {
        "provider": identity.general_provider,
        "model": identity.general_model
    }});
    if let Some(route) = &identity.native_decision {
        wire["native_decision"] = json!({"route_id": route.route_id, "model": route.model});
    }
    wire
}
fn matches_identity(
    identity: &Identity,
    operation: &str,
    provider: Option<&str>,
    model: Option<&str>,
) -> bool {
    if operation == NATIVE_DECISION {
        identity.native_decision.as_ref().is_some_and(|route| {
            provider == Some(route.route_id.as_str()) && model == Some(route.model.as_str())
        })
    } else {
        provider == Some(identity.general_provider.as_str())
            && model == Some(identity.general_model.as_str())
    }
}

fn response_identity_matches(
    identity: &Identity,
    operation: &str,
    provider: &str,
    model: &str,
    response: &Value,
) -> bool {
    matches_identity(identity, operation, Some(provider), Some(model))
        && response["provider"].as_str() == Some(provider)
        && response["model"].as_str() == Some(model)
}
fn worker_valid(state: &State, worker: &str) -> bool {
    state.worker_id.as_deref() == Some(worker)
        && state.identity.is_some()
        && state.heartbeat.is_some_and(|at| at.elapsed() <= WORKER_TTL)
}
fn job_for<'a>(
    state: &'a State,
    worker: &str,
    id: &str,
    correlation: &str,
    epoch: u64,
) -> Result<&'a Job, HttpError> {
    if !worker_valid(state, worker) || epoch != state.epoch {
        return Err(STALE);
    }
    let job = state.jobs.get(id).ok_or(STALE)?;
    if job.correlation_id != correlation
        || job.epoch != epoch
        || job.cancelled
        || job.deadline <= Instant::now()
    {
        Err(STALE)
    } else {
        Ok(job)
    }
}
fn job_for_mut<'a>(
    state: &'a mut State,
    worker: &str,
    id: &str,
    correlation: &str,
    epoch: u64,
) -> Result<&'a mut Job, HttpError> {
    if state.worker_id.as_deref() != Some(worker) || epoch != state.epoch {
        return Err(STALE);
    }
    let job = state.jobs.get_mut(id).ok_or(STALE)?;
    if job.correlation_id != correlation || job.epoch != epoch || job.deadline <= Instant::now() {
        Err(STALE)
    } else {
        Ok(job)
    }
}
fn invalidate(state: &mut State) {
    state.queue.clear();
    for job in state.jobs.values_mut() {
        job.cancelled = true;
        job.result = Some(Err("inference_stale"));
    }
}
fn part_count(length: usize) -> usize {
    length.div_ceil(PART_BYTES)
}
fn opaque_id() -> Option<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).ok()?;
    Some(hex(&bytes))
}
fn general_error(code: &'static str) -> GeneralEndpointError {
    match code {
        "inference_invalid_response" => GeneralEndpointError::InvalidResponse("hosted_response"),
        "inference_backpressure" => GeneralEndpointError::Backpressure {
            message: "hosted inference queue is full".into(),
            retry_after: Some(Duration::from_secs(1)),
        },
        _ => GeneralEndpointError::Failure(code.into()),
    }
}
fn b64(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        out.push(char::from(T[((n >> 18) & 63) as usize]));
        out.push(char::from(T[((n >> 12) & 63) as usize]));
        out.push(if chunk.len() > 1 {
            char::from(T[((n >> 6) & 63) as usize])
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            char::from(T[(n & 63) as usize])
        } else {
            '='
        });
    }
    out
}
fn unb64(value: &str) -> Option<Vec<u8>> {
    if value.len() % 4 != 0 || value.len() > ((PART_BYTES + 2) / 3) * 4 {
        return None;
    }
    let mut out = Vec::with_capacity(value.len() / 4 * 3);
    for (index, c) in value.as_bytes().chunks_exact(4).enumerate() {
        let last = index + 1 == value.len() / 4;
        if (c[2] == b'=' && (!last || c[3] != b'=')) || (c[3] == b'=' && !last) {
            return None;
        }
        let a = decode64(c[0])?;
        let b = decode64(c[1])?;
        let c2 = if c[2] == b'=' { 0 } else { decode64(c[2])? };
        let d = if c[3] == b'=' { 0 } else { decode64(c[3])? };
        let n = (u32::from(a) << 18) | (u32::from(b) << 12) | (u32::from(c2) << 6) | u32::from(d);
        out.push((n >> 16) as u8);
        if c[2] != b'=' {
            out.push((n >> 8) as u8);
        }
        if c[3] != b'=' {
            out.push(n as u8);
        }
    }
    if b64(&out) != value {
        return None;
    }
    Some(out)
}
fn decode64(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service_http::ResponseBody;
    use std::{thread, time::Duration};

    const PROFILE: &str = "profile-one";
    const INSTANCE: &str = "instance-one";
    const LEASE: &str = "lease-one";

    fn identity_body(worker_id: &str, general_model: &str) -> Value {
        json!({
            "worker_id": worker_id,
            "profile_id": PROFILE,
            "instance_id": INSTANCE,
            "service_lease_id": LEASE,
            "protocol_version": WORKER_PROTOCOL_VERSION,
            "general": {"provider":"openai-api", "model":general_model}
        })
    }

    fn value(response: HttpResponse) -> Value {
        match response.body {
            ResponseBody::Json { value, .. } => value,
            ResponseBody::Binary(_) => panic!("expected JSON"),
        }
    }

    fn post(broker: &Broker, path: &str, body: Value) -> Result<Value, HttpError> {
        broker
            .handle(
                path,
                &serde_json::to_vec(&body).unwrap(),
                PROFILE,
                INSTANCE,
                LEASE,
            )
            .map(value)
    }

    fn bind(broker: &Broker, worker: &str, model: &str) -> u64 {
        let request = identity_body(worker, model);
        let response = post(broker, IDENTITY, request).unwrap();
        assert_eq!(response["state"], "bound");
        response["lease_epoch"].as_u64().unwrap()
    }

    fn claim(broker: &Broker) -> Value {
        let end = Instant::now() + Duration::from_secs(2);
        loop {
            let response = post(
                broker,
                CLAIM,
                json!({"worker_id":"worker-one", "profile_id":PROFILE, "instance_id":INSTANCE, "service_lease_id":LEASE, "wait_ms":20}),
            )
            .unwrap();
            if response["state"] == "claimed" {
                return response;
            }
            assert!(Instant::now() < end, "worker did not receive a queued job");
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn read_request_bytes(broker: &Broker, claim: &Value) -> Vec<u8> {
        let mut bytes = Vec::new();
        let count = claim["request"]["part_count"].as_u64().unwrap() as usize;
        for index in 0..count {
            let part = post(
                broker,
                REQUEST_PART,
                json!({"worker_id":"worker-one", "job_id":claim["job_id"], "correlation_id":claim["correlation_id"], "lease_epoch":claim["lease_epoch"], "part_index":index}),
            )
            .unwrap();
            assert_eq!(part["sha256"], claim["request"]["sha256"]);
            assert_eq!(part["part_count"], count);
            bytes.extend(unb64(part["data_b64"].as_str().unwrap()).unwrap());
        }
        assert_eq!(
            bytes.len(),
            claim["request"]["total_bytes"].as_u64().unwrap() as usize
        );
        assert_eq!(hex(&Sha256::digest(&bytes)), claim["request"]["sha256"]);
        bytes
    }

    fn finish(broker: &Broker, claim: &Value, mut actual: Value, tamper: bool) {
        let job = claim["job_id"].as_str().unwrap();
        let correlation = claim["correlation_id"].as_str().unwrap();
        let epoch = claim["lease_epoch"].as_u64().unwrap();
        let operation = claim["operation"].as_str().unwrap();
        let (provider, model) = if operation == NATIVE_DECISION {
            (
                actual["provider"].as_str().unwrap().to_owned(),
                actual["model"].as_str().unwrap().to_owned(),
            )
        } else {
            ("openai-api".to_owned(), "gpt-test".to_owned())
        };
        actual["provider"] = json!(provider);
        actual["model"] = json!(model);
        let bytes = serde_json::to_vec(&actual).unwrap();
        let digest = hex(&Sha256::digest(&bytes));
        let response = post(
            broker,
            RESULT_START,
            json!({"worker_id":"worker-one", "job_id":job, "correlation_id":correlation, "lease_epoch":epoch, "status":"ok", "provider":provider, "model":model, "usage":null, "error_code":null, "part_count":part_count(bytes.len()), "total_bytes":bytes.len(), "sha256":digest}),
        )
        .unwrap();
        assert_eq!(response["state"], "accepted");
        let outgoing = if tamper {
            let mut changed = bytes.clone();
            let index = changed.len().saturating_sub(2);
            changed[index] = if changed[index] == b'1' { b'2' } else { b'1' };
            changed
        } else {
            bytes
        };
        for (index, part) in outgoing.chunks(PART_BYTES).enumerate() {
            post(
                broker,
                RESULT_PART,
                json!({"worker_id":"worker-one", "job_id":job, "correlation_id":correlation, "lease_epoch":epoch, "part_index":index, "part_count":part_count(outgoing.len()), "total_bytes":outgoing.len(), "sha256":digest, "data_b64":b64(part)}),
            )
            .unwrap();
        }
    }

    #[test]
    fn native_decision_roundtrips_one_bounded_job_and_fences_route_replacement() {
        let broker = Broker::new();
        let worker = "worker-one";
        let route = "a".repeat(64);
        let model = "fixture-decision-model";
        let mut body = identity_body(worker, "gpt-test");
        body["native_decision"] = json!({"route_id":route,"model":model});
        let bound = post(&broker, IDENTITY, body.clone()).unwrap();
        assert_eq!(
            bound["identity"]["native_decision"],
            body["native_decision"]
        );
        let epoch = bound["lease_epoch"].as_u64().unwrap();
        let native = Arc::new(NativeDecisionAdapter {
            broker: broker.clone(),
            model: model.into(),
            epoch,
        });
        let caller = {
            let native = Arc::clone(&native);
            thread::spawn(move || {
                native.evaluate_bounded(
                    &json!({"draft":"synthetic"}),
                    &json!({"verify":{"type":"choice"}}),
                    512,
                )
            })
        };
        let job = claim(&broker);
        assert_eq!(job["operation"], NATIVE_DECISION);
        let request: Value = serde_json::from_slice(&read_request_bytes(&broker, &job)).unwrap();
        assert_eq!(
            request,
            json!({
                "model":model,
                "state":{"draft":"synthetic"},
                "questions":{"verify":{"type":"choice"}},
                "max_response_bytes":512
            })
        );
        let reply = json!({"answers":{"verify":{"type":"choice","choice":"supported"}}});
        finish(
            &broker,
            &job,
            json!({"provider":route,"model":model,"parsed":reply}),
            false,
        );
        assert_eq!(caller.join().unwrap().unwrap(), reply);
        assert!(broker.0.state.lock().unwrap().queue.is_empty());

        body["native_decision"]["model"] = json!("replacement-decision-model");
        let rebound = post(&broker, IDENTITY, body).unwrap();
        let rebound = rebound["lease_epoch"].as_u64().unwrap();
        assert_ne!(rebound, epoch);
        assert_eq!(broker.native_epoch(), Some(rebound));
        assert!(matches!(
            native.evaluate(&json!({}), &json!({})),
            Err(DecisionEndpointError::Failure(_))
        ));
    }

    #[test]
    fn two_parallel_jobs_roundtrip_through_bounded_parts() {
        let broker = Broker::new();
        bind(&broker, "worker-one", "gpt-test");
        let mut calls = Vec::new();
        for index in 0..2 {
            let broker = broker.clone();
            calls.push(thread::spawn(move || {
                broker.invoke(
                    "complete_structured",
                    json!({"input":[{"type":"text","text":index.to_string()}]}),
                )
            }));
        }
        let first = claim(&broker);
        let second = claim(&broker);
        assert!(!read_request_bytes(&broker, &first).is_empty());
        assert!(!read_request_bytes(&broker, &second).is_empty());
        finish(&broker, &first, json!({"parsed":{"ok":true}}), false);
        finish(&broker, &second, json!({"parsed":{"ok":true}}), false);
        for call in calls {
            assert_eq!(call.join().unwrap().unwrap()["parsed"]["ok"], true);
        }
    }

    #[test]
    fn request_is_reassembled_from_bounded_parts_with_manifest_verification() {
        let broker = Broker::new();
        bind(&broker, "worker-one", "gpt-test");
        let payload = "x".repeat(PART_BYTES + 17);
        let call_broker = broker.clone();
        let call = thread::spawn(move || {
            call_broker.invoke("complete_structured", json!({"input":payload}))
        });
        let claimed = claim(&broker);
        assert_eq!(claimed["request"]["part_count"], 2);
        let huge_index = usize::MAX / PART_BYTES;
        assert!(post(
            &broker,
            REQUEST_PART,
            json!({"worker_id":"worker-one", "job_id":claimed["job_id"], "correlation_id":claimed["correlation_id"], "lease_epoch":claimed["lease_epoch"], "part_index":huge_index}),
        )
        .is_err());
        let reassembled = read_request_bytes(&broker, &claimed);
        let request: Value = serde_json::from_slice(&reassembled).unwrap();
        assert_eq!(request["input"].as_str().unwrap().len(), PART_BYTES + 17);
        finish(&broker, &claimed, json!({"parsed":{"ok":true}}), false);
        assert!(call.join().unwrap().is_ok());
    }

    #[test]
    fn stale_worker_epoch_cannot_complete_inflight_job() {
        let broker = Broker::new();
        let old_epoch = bind(&broker, "worker-one", "gpt-test");
        let call_broker = broker.clone();
        let call =
            thread::spawn(move || call_broker.invoke("complete_structured", json!({"input":[]})));
        let claimed = claim(&broker);
        assert_eq!(claimed["lease_epoch"], old_epoch);
        let new_epoch = bind(&broker, "worker-two", "gpt-next");
        assert_ne!(new_epoch, old_epoch);
        let late = post(
            &broker,
            RESULT_START,
            json!({"worker_id":"worker-one", "job_id":claimed["job_id"], "correlation_id":claimed["correlation_id"], "lease_epoch":old_epoch, "status":"ok", "provider":"openai-api", "model":"gpt-test", "usage":null, "error_code":null, "part_count":1, "total_bytes":2, "sha256":"0000000000000000000000000000000000000000000000000000000000000000"}),
        );
        assert!(late.is_err());
        assert_eq!(call.join().unwrap(), Err("inference_stale"));
    }

    #[test]
    fn per_call_model_change_invalidates_every_job_before_result_parts() {
        let broker = Broker::new();
        let epoch = bind(&broker, "worker-one", "gpt-test");
        let call_broker = broker.clone();
        let call =
            thread::spawn(move || call_broker.invoke("complete_structured", json!({"input":[]})));
        let claimed = claim(&broker);
        let error = post(
            &broker,
            RESULT_START,
            json!({"worker_id":"worker-one", "job_id":claimed["job_id"], "correlation_id":claimed["correlation_id"], "lease_epoch":epoch, "status":"ok", "provider":"openai-api", "model":"gpt-next", "usage":null, "error_code":null, "part_count":1, "total_bytes":2, "sha256":"0000000000000000000000000000000000000000000000000000000000000000"}),
        )
        .unwrap_err();
        assert_eq!(error.status_code(), 409);
        assert_eq!(error.code(), "inference_stale");
        assert_eq!(call.join().unwrap(), Err("inference_stale"));
        assert_eq!(broker.unavailable_code(), Some("inference_stale"));
    }

    #[test]
    fn result_digest_mismatch_fails_closed() {
        let broker = Broker::new();
        bind(&broker, "worker-one", "gpt-test");
        let call_broker = broker.clone();
        let call =
            thread::spawn(move || call_broker.invoke("complete_structured", json!({"input":[]})));
        let claimed = claim(&broker);
        finish(&broker, &claimed, json!({"parsed":{"safe":true}}), true);
        assert_eq!(call.join().unwrap(), Err("inference_invalid_response"));
    }

    #[test]
    fn worker_capability_failure_is_profile_bound_and_visible() {
        let broker = Broker::new();
        let response = post(&broker, WORKER_ERROR, json!({"protocol_version":WORKER_PROTOCOL_VERSION, "worker_id":"worker-one", "profile_id":PROFILE, "instance_id":INSTANCE, "service_lease_id":LEASE, "error_code":"inference_unavailable"})).unwrap();
        assert_eq!(response["state"], "accepted");
        assert_eq!(broker.unavailable_code(), Some("inference_unavailable"));
        let denied_body = serde_json::to_vec(&json!({"protocol_version":WORKER_PROTOCOL_VERSION,"worker_id":"worker-one","profile_id":"other","instance_id":"instance-one","service_lease_id":"lease-one","error_code":"inference_unavailable"})).unwrap();
        let denied = broker.handle(WORKER_ERROR, &denied_body, PROFILE, INSTANCE, LEASE);
        assert!(denied.is_err());
    }

    #[test]
    fn incompatible_worker_version_cannot_bind() {
        let broker = Broker::new();
        let mut body = identity_body("worker-one", "gpt-test");
        body.as_object_mut().unwrap().remove("protocol_version");
        assert_eq!(
            post(&broker, IDENTITY, body.clone()).unwrap_err().code(),
            "inference_protocol_mismatch"
        );
        body["protocol_version"] = json!(WORKER_PROTOCOL_VERSION + 1);
        assert_eq!(
            post(&broker, IDENTITY, body).unwrap_err().code(),
            "inference_protocol_mismatch"
        );
        assert_eq!(broker.unavailable_code(), Some("inference_unavailable"));
    }
}
