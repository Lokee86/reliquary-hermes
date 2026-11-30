//! Hosted Context handoffs retained across native host restarts.

use super::{MAX_TURNS, TURN_TTL, TurnKey, product_error, root_turn_id};
use crate::{
    registry::{Registry, registry_store},
    service_http::{HttpError, INVALID, MAX_WIRE_BYTES, UNAVAILABLE},
};
use reliquary_memory::{
    ActivePhyRecall, CapabilityRouter, ConfiguredRuntime, EarlierMemoryContextPackage, Instance,
    MemoryContextClock, MemoryContextDeliveryOutcome, MemoryContextFollowUp,
    MemoryContextProjection, MemoryContextTurn, MemoryDeliveryOperation, MemoryDeliveryStatus,
    OwnerId, RelDependencyScope,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    time::Instant,
};

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum ContextAction {
    Notice {
        query: String,
    },
    Retrieve {
        question: String,
        package_ids: Vec<String>,
        request_time_ns: i64,
        calendar_zone: String,
    },
    Exact {
        tool: MemoryContextFollowUp,
        reference: String,
    },
    Stage {
        result_ids: Vec<String>,
    },
    Complete {
        delivery_id: String,
        received: bool,
    },
}

impl ContextAction {
    pub(crate) fn parse(value: &Value) -> Result<Self, HttpError> {
        let action: Self = serde_json::from_value(value.clone()).map_err(|_| INVALID)?;
        let valid = match &action {
            Self::Notice { query } => !query.trim().is_empty() && query.len() <= 4096,
            Self::Retrieve {
                question,
                package_ids,
                calendar_zone,
                ..
            } => {
                !question.trim().is_empty()
                    && question.len() <= 4096
                    && result_ids(package_ids)
                    && !calendar_zone.is_empty()
                    && calendar_zone.len() <= 128
            }
            Self::Exact { reference, .. } => result_id(reference),
            Self::Stage { result_ids: ids } => result_ids(ids),
            Self::Complete { delivery_id, .. } => operation_id(delivery_id),
        };
        valid.then_some(action).ok_or(INVALID)
    }
}

fn result_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn result_ids(ids: &[String]) -> bool {
    ids.len() <= 50
        && ids.iter().all(|id| result_id(id))
        && ids.iter().collect::<std::collections::BTreeSet<_>>().len() == ids.len()
}

fn operation_id(id: &str) -> bool {
    id.strip_prefix("agentic-use-")
        .is_some_and(|key| key.len() == 64 && key.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

#[derive(Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Pending,
    Confirmed,
    Rejected,
}

#[derive(Serialize, Deserialize)]
struct Record {
    turn: String,
    operation: MemoryDeliveryOperation,
    status: Status,
}

#[derive(Clone)]
struct History(PathBuf);

impl History {
    fn path(&self, dir: &str, key: &str) -> PathBuf {
        self.0.join(dir).join(key)
    }

    fn load(&self, operation: &str) -> Result<Option<Record>, HttpError> {
        if !operation_id(operation) {
            return Err(INVALID);
        }
        let path = self.path("operations", operation);
        match fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|_| UNAVAILABLE),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(_) => Err(UNAVAILABLE),
        }
    }

    fn status(&self, operation: &str) -> Result<MemoryDeliveryStatus, String> {
        match self
            .load(operation)
            .map_err(|_| "Context delivery history unavailable".to_owned())?
        {
            Some(record) if record.operation.stable_id == operation => Ok(match record.status {
                Status::Pending => MemoryDeliveryStatus::Pending,
                Status::Confirmed => MemoryDeliveryStatus::Confirmed(record.operation),
                Status::Rejected => MemoryDeliveryStatus::Rejected,
            }),
            Some(_) => Err("Context delivery history identity mismatch".into()),
            None => Ok(MemoryDeliveryStatus::NotFound),
        }
    }

    fn write(&self, path: &Path, value: &impl Serialize) -> Result<(), HttpError> {
        let parent = path.parent().ok_or(UNAVAILABLE)?;
        fs::create_dir_all(parent).map_err(|_| UNAVAILABLE)?;
        // tempfile's atomic rename needs a verbatim path for long Windows profiles.
        let destination = fs::canonicalize(parent)
            .map_err(|_| UNAVAILABLE)?
            .join(path.file_name().ok_or(UNAVAILABLE)?);
        registry_store::replace(&destination, value).map_err(|_| UNAVAILABLE)
    }

    fn prepare(
        &self,
        turn: &str,
        operation: MemoryDeliveryOperation,
        ids: &[MemoryContextProjection],
    ) -> Result<String, HttpError> {
        let id = operation.stable_id.clone();
        let prior = self.load(&id)?;
        if prior.as_ref().is_some_and(|record| {
            record.turn != turn
                || record.operation != operation
                || record.status == Status::Confirmed
        }) {
            return Err(INVALID);
        }
        self.write(&self.path("turns", turn).join(&id), &id)?;
        for result in ids {
            self.write(&self.path("results", &result.result_id), &id)?;
        }
        if !prior.is_some_and(|record| record.status == Status::Pending) {
            self.write(
                &self.path("operations", &id),
                &Record {
                    turn: turn.to_owned(),
                    operation,
                    status: Status::Pending,
                },
            )?;
        }
        Ok(id)
    }

    fn complete(&self, turn: &str, operation: &str, received: bool) -> Result<(), HttpError> {
        let mut record = self.load(operation)?.ok_or(INVALID)?;
        let status = if received {
            Status::Confirmed
        } else {
            Status::Rejected
        };
        if record.turn != turn || (record.status != Status::Pending && record.status != status) {
            return Err(INVALID);
        }
        if record.status == Status::Pending {
            record.status = status;
            self.write(&self.path("operations", operation), &record)?;
        }
        Ok(())
    }

    fn earlier(&self, package_id: String) -> Option<EarlierMemoryContextPackage> {
        let bytes = fs::read(self.path("results", &package_id)).ok()?;
        let delivery_id: String = serde_json::from_slice(&bytes).ok()?;
        operation_id(&delivery_id).then_some(EarlierMemoryContextPackage {
            package_id,
            delivery_id,
        })
    }

    fn prior_turn(&self, turn: &str) -> Result<Vec<Record>, HttpError> {
        let entries = match fs::read_dir(self.path("turns", turn)) {
            Ok(entries) => entries,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(_) => return Err(UNAVAILABLE),
        };
        let mut records = Vec::new();
        for entry in entries {
            let name = entry
                .map_err(|_| UNAVAILABLE)?
                .file_name()
                .to_string_lossy()
                .into_owned();
            if operation_id(&name) {
                if let Some(record) = self.load(&name)?.filter(|record| record.turn == turn) {
                    records.push(record);
                }
            }
        }
        Ok(records)
    }
}

struct State {
    turn: MemoryContextTurn,
    scope: RelDependencyScope,
    router: CapabilityRouter,
    touched: Instant,
    pending: Option<String>,
}

pub(super) struct ContextService {
    history: History,
    turns: BTreeMap<TurnKey, State>,
}

impl ContextService {
    pub(super) fn open(state_dir: &Path) -> Self {
        Self {
            history: History(state_dir.join("memory-context")),
            turns: BTreeMap::new(),
        }
    }

    pub(super) fn clear(&mut self) {
        self.turns.clear();
    }

    pub(super) fn invalidate_session(&mut self, session: &str) {
        self.turns.retain(|key, _| key.2 != session);
    }

    pub(super) fn take_for_work(&mut self) -> Self {
        Self {
            history: self.history.clone(),
            turns: std::mem::take(&mut self.turns),
        }
    }

    pub(super) fn restore(&mut self, mut work: Self) {
        self.turns.append(&mut work.turns);
    }

    pub(super) fn request(
        &mut self,
        key: TurnKey,
        action: ContextAction,
        instance: &Instance,
        registry: &std::sync::Mutex<Registry>,
        owner: OwnerId,
        phy: ActivePhyRecall,
        runtime: &ConfiguredRuntime,
        deadline: Instant,
    ) -> Result<Value, HttpError> {
        let turn_id = root_turn_id(&key);
        if let ContextAction::Notice { query } = &action {
            let connected_rels = registry
                .lock()
                .map_err(|_| UNAVAILABLE)?
                .memory_notice_rel_labels(owner);
            let notice = instance
                .memory_context_availability_notice(
                    owner,
                    phy,
                    &connected_rels,
                    &turn_id,
                    query,
                    runtime,
                )
                .map_err(product_error)?;
            return Ok(json!({ "notice": notice }));
        }
        let now = Instant::now();
        let scope = registry
            .lock()
            .map_err(|_| UNAVAILABLE)?
            .knowledge_scope(&key.2)
            .map_err(|error| HttpError::new(409, error.code(), error.retryable()))?;
        self.turns
            .retain(|_, state| now.duration_since(state.touched) <= TURN_TTL);
        if self
            .turns
            .get(&key)
            .is_some_and(|state| state.scope != scope)
        {
            self.turns.remove(&key);
        }
        if !self.turns.contains_key(&key) {
            let mut turn = match scope {
                RelDependencyScope::All => {
                    instance.begin_memory_context_turn(Some(owner), Some(phy), &key.2, &turn_id)
                }
                _ => instance.begin_memory_context_turn_with_dependencies(
                    owner,
                    Some(phy),
                    &key.2,
                    &turn_id,
                    scope,
                ),
            }
            .map_err(product_error)?;
            let history = self.history.clone();
            let router = registry
                .lock()
                .map_err(|_| UNAVAILABLE)?
                .admission()
                .connect_memory_context_host(move |id| history.status(id));
            let mut pending = None;
            for record in self.history.prior_turn(&turn_id)? {
                let id = record.operation.stable_id;
                match record.status {
                    Status::Confirmed => {
                        turn.resolve_delivery(&id, &router).map_err(product_error)?;
                    }
                    Status::Pending => pending = Some(id),
                    Status::Rejected => {}
                }
            }
            if self.turns.len() >= MAX_TURNS
                && let Some(oldest) = self
                    .turns
                    .iter()
                    .min_by_key(|(_, state)| state.touched)
                    .map(|(key, _)| key.clone())
            {
                self.turns.remove(&oldest);
            }
            self.turns.insert(
                key.clone(),
                State {
                    turn,
                    scope,
                    router,
                    touched: now,
                    pending,
                },
            );
        }
        let state = self.turns.get_mut(&key).ok_or(UNAVAILABLE)?;
        state.touched = now;
        if !matches!(action, ContextAction::Complete { .. })
            && let Some(id) = state.pending.clone()
            && matches!(self.history.load(&id)?, Some(record) if record.status != Status::Pending)
        {
            state
                .turn
                .resolve_delivery(&id, &state.router)
                .map_err(product_error)?;
            state.pending = None;
        }
        let value = match action {
            ContextAction::Notice { .. } => {
                unreachable!("availability is handled before binding the Context turn")
            }
            ContextAction::Retrieve {
                question,
                package_ids,
                request_time_ns,
                calendar_zone,
            } => {
                let earlier = package_ids
                    .into_iter()
                    .map(|id| {
                        self.history
                            .earlier(id.clone())
                            .unwrap_or(EarlierMemoryContextPackage {
                                package_id: id,
                                delivery_id: "missing".into(),
                            })
                    })
                    .collect::<Vec<_>>();
                let clock = MemoryContextClock {
                    request_time_ns,
                    calendar_zone: &calendar_zone,
                };
                let id = state
                    .turn
                    .retrieve(&question, &earlier, clock, runtime, &state.router, || {
                        Instant::now() < deadline
                    })
                    .map_err(product_error)?;
                json!({ "result_id": id })
            }
            ContextAction::Exact { tool, reference } => {
                json!({ "result_id": state.turn.exact(tool, &reference).map_err(product_error)? })
            }
            ContextAction::Stage { result_ids } => {
                let projections = result_ids
                    .iter()
                    .filter_map(|id| state.turn.projection(id).ok())
                    .collect::<Vec<_>>();
                let new = projections
                    .iter()
                    .filter(|item| !state.turn.already_delivered(&item.result_id))
                    .cloned()
                    .collect::<Vec<_>>();
                if serde_json::to_vec(&projections)
                    .map_err(|_| UNAVAILABLE)?
                    .len()
                    > MAX_WIRE_BYTES / 2
                {
                    return Err(UNAVAILABLE);
                }
                let mut exact_tools = state.turn.has_exact_tools();
                let mut delivery_id = None;
                if !new.is_empty() {
                    let delivery = state
                        .turn
                        .prepare_delivery(&new, &state.router)
                        .map_err(product_error)?;
                    if state
                        .pending
                        .as_ref()
                        .is_some_and(|id| id != &delivery.operation.stable_id)
                    {
                        return Err(UNAVAILABLE);
                    }
                    exact_tools |= delivery.opens_exact_tools;
                    let id = self.history.prepare(&turn_id, delivery.operation, &new)?;
                    state.pending = Some(id.clone());
                    delivery_id = Some(id);
                }
                json!({"projections": projections, "exact_tools": exact_tools, "delivery_id": delivery_id})
            }
            ContextAction::Complete {
                delivery_id,
                received,
            } => {
                self.history.complete(&turn_id, &delivery_id, received)?;
                let result = state
                    .turn
                    .resolve_delivery(&delivery_id, &state.router)
                    .map_err(product_error)?;
                if !matches!(result, MemoryContextDeliveryOutcome::Pending) {
                    state.pending = None;
                }
                json!({ "exact_tools": state.turn.has_exact_tools() })
            }
        };
        Ok(value)
    }
}
