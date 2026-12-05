//! Scoped Context investigations and receiving-turn delivery.

use super::{
    ActivePhyRecall, ChatRetrieval, RetrievalLiveStatus, RetrievalMemoryReference, RetrievalMode,
    RetrievalRankedHit, RetrievalSession, unavailable, validate_text,
};
use crate::diagnostics::{
    self, DiagnosticCode, DiagnosticDetail, OperationReference, with_operation_reference,
};
use crate::{
    CapabilityRouter, ConfiguredRuntime, Instance, LiveStage, LiveWorkflow,
    MemoryDeliveryOperation, OwnerGrant, OwnerId, ProductError, ProductErrorKind,
    RelDependencyScope,
};
use reliquary_application::memory_context::{
    ContextAnswer, ContextInvestigationError, ContextLookupResult, EarlierContextClaim,
    EarlierContextPackage, investigate_memory_context,
};
pub use reliquary_application::memory_context::{ContextClaim, ContextEvidenceKind};
use reliquary_runtime_gateway::{ContextDeliveryStatus, TurnStatus};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Instant;
use uuid::Uuid;

mod evidence;
mod host;
mod inspection;
use evidence::{Binding, ContextInvestigation};
pub use inspection::{ContextInspection, ContextInspectionResult, ContextSourceReference};

pub const MEMORY_CONTEXT_TOOL: &str = "memory_context_retrieval";
pub const MEMORY_CONTEXT_NOTICE: &str =
    "Information relevant to this prompt may be available in memory.";

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryContextFollowUp {
    Archive,
    Echo,
    Memory,
    Traverse,
}

/// A requested package resolved by the host from the conversation's delivery history.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct EarlierMemoryContextPackage {
    pub package_id: String,
    pub delivery_id: String,
}

pub struct MemoryContextClock<'a> {
    pub request_time_ns: i64,
    pub calendar_zone: &'a str,
}

/// Exact canonical projection offered for one outgoing model request.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct MemoryContextProjection {
    pub result_id: String,
    pub content: String,
}

pub struct PreparedMemoryContextDelivery {
    pub operation: MemoryDeliveryOperation,
    pub opens_exact_tools: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum MemoryContextDeliveryOutcome {
    Confirmed { recorded_memory_use: bool },
    Pending,
    Rejected,
}

/// A single controller for one receiving turn. Hosts reconstruct it from their
/// confirmed operation history before resuming that turn.
pub struct MemoryContextTurn {
    instance: Instance,
    chat: ChatRetrieval,
    status: Arc<TurnStatus>,
    knowledge: BTreeMap<OwnerId, ChatRetrieval>,
    dependency_scope: Option<(OwnerId, RelDependencyScope)>,
    conversation: String,
    disclosed: BTreeMap<String, Binding>,
    credited: BTreeSet<(String, String)>,
    exact_tools: bool,
    results: BTreeMap<String, ContextResult>,
    delivered: BTreeMap<String, ContextResult>,
    pending: Option<MemoryDeliveryOperation>,
}

#[derive(Clone, Deserialize, Serialize)]
struct ContextResult {
    projection: MemoryContextProjection,
    package: bool,
    bindings: BTreeMap<String, Binding>,
    used_memories: BTreeSet<String>,
}

#[derive(Default)]
struct EarlierContext {
    bindings: Vec<(String, Binding)>,
    packages: Vec<EarlierContextPackage>,
    unavailable: usize,
}

impl EarlierContext {
    fn add_package(&mut self, result: ContextResult) -> Result<(), ProductError> {
        #[derive(Deserialize)]
        struct PackageClaims {
            claims: Vec<ContextClaim>,
        }

        let content: PackageClaims =
            serde_json::from_str(&result.projection.content).map_err(|_| invalid_handoff())?;
        self.packages.push(EarlierContextPackage {
            package_id: result.projection.result_id,
            claims: content
                .claims
                .into_iter()
                .enumerate()
                .map(|(index, claim)| EarlierContextClaim {
                    position: index + 1,
                    claim,
                })
                .collect(),
        });
        self.bindings.extend(result.bindings);
        Ok(())
    }

    fn retain_reopened_claims(&mut self, reopened: &BTreeMap<String, String>) {
        self.packages.retain_mut(|package| {
            package.claims.retain_mut(|earlier| {
                let references = earlier
                    .claim
                    .references
                    .iter()
                    .map(|reference| reopened.get(reference).cloned())
                    .collect::<Option<Vec<_>>>();
                let Some(references) = references.filter(|items| !items.is_empty()) else {
                    return false;
                };
                earlier.claim.references = references;
                true
            });
            !package.claims.is_empty()
        });
    }
}

struct InvestigatedContext {
    answer: ContextAnswer,
    bindings: BTreeMap<String, Binding>,
    used_memories: BTreeSet<String>,
}

impl Instance {
    /// Probe the primary and the trusted host's connected RELs and their granted
    /// parents together with the active PHY. Labels are supplied by the host.
    pub fn memory_context_availability_notice(
        &self,
        primary: OwnerId,
        phy: ActivePhyRecall,
        connected_rels: &BTreeMap<OwnerId, String>,
        turn: &str,
        prompt: &str,
        runtime: &ConfiguredRuntime,
    ) -> Result<Option<String>, ProductError> {
        self.require_rel_read(primary)?;
        for &owner in connected_rels.keys() {
            self.require_rel_read(owner)?;
        }
        let private = phy.owner();
        self.require_phy_read(private)?;
        let inner = self.inner.begin_memory_availability_probe(
            primary.into(),
            phy.0,
            turn,
            connected_rels.keys().copied().map(Into::into),
        )?;
        let session = RetrievalSession {
            inner,
            owner: primary,
            rel: Some(primary),
            phy: Some(private),
            mode: RetrievalMode::Inspect,
            embedding_route: None,
            dependency: false,
            status: None,
        };
        let Some(preview) = self.memory_query(&session, prompt, runtime)?.preview else {
            return Ok(None);
        };
        let mut rels = BTreeSet::new();
        for hit in &preview.ranked {
            let owner = match hit {
                RetrievalRankedHit::Memory { reference } => reference.owner_id.parse()?,
                RetrievalRankedHit::Observation { citation } => {
                    OwnerId::from_bytes(citation.owner_id)
                }
            };
            if owner != private {
                rels.insert(owner);
            }
        }
        self.validate_retrieval(&session)?;
        if rels.is_empty() {
            return Ok((!preview.ranked.is_empty()).then(|| MEMORY_CONTEXT_NOTICE.into()));
        }
        let mut label_counts = BTreeMap::<&str, usize>::new();
        for label in connected_rels.values() {
            *label_counts.entry(label).or_default() += 1;
        }
        let mut labels = rels
            .into_iter()
            .map(|owner| {
                match connected_rels
                    .get(&owner)
                    .filter(|name| !name.trim().is_empty())
                {
                    Some(name) if label_counts[name.as_str()] == 1 => name.clone(),
                    Some(name) => format!("{name} ({owner})"),
                    None => owner.to_string(),
                }
            })
            .collect::<Vec<_>>();
        labels.sort_unstable();
        Ok(Some(format!(
            "{MEMORY_CONTEXT_NOTICE} The matching RELs are {}.",
            json!(labels)
        )))
    }

    pub fn begin_memory_context_turn(
        &self,
        rel: Option<OwnerId>,
        phy: Option<ActivePhyRecall>,
        conversation: &str,
        turn: &str,
    ) -> Result<MemoryContextTurn, ProductError> {
        self.begin_bound_memory_context_turn(rel, phy, conversation, turn, None)
    }

    /// Assemble a Context turn with read-only evidence from the host's granted dependencies.
    pub fn begin_memory_context_turn_with_dependencies(
        &self,
        primary: OwnerId,
        phy: Option<ActivePhyRecall>,
        conversation: &str,
        turn: &str,
        scope: RelDependencyScope,
    ) -> Result<MemoryContextTurn, ProductError> {
        self.begin_bound_memory_context_turn(Some(primary), phy, conversation, turn, Some(scope))
    }

    fn begin_bound_memory_context_turn(
        &self,
        rel: Option<OwnerId>,
        phy: Option<ActivePhyRecall>,
        conversation: &str,
        turn: &str,
        scope: Option<RelDependencyScope>,
    ) -> Result<MemoryContextTurn, ProductError> {
        if conversation.trim().is_empty() || conversation.len() > 1024 {
            return Err(ProductError::invalid(
                "invalid Context conversation binding",
            ));
        }
        let chat = match phy {
            Some(phy) => self.begin_scoped_chat_retrieval(rel, phy, turn)?,
            None if scope.is_some() && rel.is_some() => {
                self.begin_dependency_chat_retrieval(rel.expect("checked above"), turn)?
            }
            None => self.begin_chat_retrieval(
                rel.ok_or_else(|| ProductError::invalid("Context requires a mounted owner"))?,
                turn,
            )?,
        };
        let dependency_scope = rel.zip(scope);
        let mut knowledge = BTreeMap::new();
        if let Some((primary, scope)) = dependency_scope {
            for owner in self.scoped_rel_dependencies(primary, scope)? {
                if owner != primary {
                    knowledge.insert(owner, self.begin_dependency_chat_retrieval(owner, turn)?);
                }
            }
        }
        Ok(MemoryContextTurn {
            instance: self.clone(),
            chat,
            status: Arc::new(TurnStatus::new(LiveWorkflow::MemoryContext)),
            knowledge,
            dependency_scope,
            conversation: conversation.to_owned(),
            disclosed: BTreeMap::new(),
            credited: BTreeSet::new(),
            exact_tools: false,
            results: BTreeMap::new(),
            delivered: BTreeMap::new(),
            pending: None,
        })
    }
}

impl MemoryContextTurn {
    pub fn live_status_reader(&self) -> RetrievalLiveStatus {
        self.chat.status_reader(&self.status)
    }

    pub fn has_exact_tools(&self) -> bool {
        self.exact_tools
    }

    /// Hosted RAG probe. It returns a fixed notice and does not prepare delivery.
    pub fn availability_notice(
        &mut self,
        prompt: &str,
        runtime: &ConfiguredRuntime,
    ) -> Result<Option<&'static str>, ProductError> {
        self.validate_dependencies()?;
        for chat in std::iter::once(&mut self.chat).chain(self.knowledge.values_mut()) {
            let result = chat.query_memory(prompt, runtime)?;
            if result.preview.is_some_and(|preview| {
                !preview.memories.is_empty() || !preview.observations.is_empty()
            }) {
                self.validate_dependencies()?;
                return Ok(Some(MEMORY_CONTEXT_NOTICE));
            }
        }
        Ok(None)
    }

    /// Investigate a question. The returned ID can travel through a tool result
    /// without putting unconfirmed source content into replayable history.
    pub fn retrieve(
        &mut self,
        question: &str,
        earlier: &[EarlierMemoryContextPackage],
        clock: MemoryContextClock<'_>,
        runtime: &ConfiguredRuntime,
        router: &CapabilityRouter,
        continue_work: impl Fn() -> bool,
    ) -> Result<String, ProductError> {
        let reference = OperationReference::current_or_new();
        with_operation_reference(reference, || {
            self.status.begin(LiveStage::MemoryContext, reference);
            let result = crate::error::observe("memory_context", "investigation", || {
                self.investigate(question, earlier, clock, runtime, router, continue_work)
            });
            match &result {
                Ok(_) => self.status.awaiting_delivery(None),
                Err(error) => self.status.failed(error.safe_diagnostic()),
            }
            result
        })
    }

    fn investigate(
        &mut self,
        question: &str,
        earlier: &[EarlierMemoryContextPackage],
        clock: MemoryContextClock<'_>,
        runtime: &ConfiguredRuntime,
        router: &CapabilityRouter,
        continue_work: impl Fn() -> bool,
    ) -> Result<String, ProductError> {
        validate_text(question)?;
        if earlier.len() > crate::MAX_MANAGEMENT_PAGE_ITEMS {
            return Err(ProductError::invalid("too many earlier Context packages"));
        }
        self.instance.validate_retrieval(self.chat.session())?;
        self.validate_dependencies()?;
        let endpoint = Self::investigation_endpoint(runtime)?;
        let mut previous = EarlierContext::default();
        for locator in earlier {
            let retained = match self.context_status(&locator.delivery_id, router, false) {
                Ok(retained) => retained,
                Err(error) if error.kind() == ProductErrorKind::Revoked => return Err(error),
                Err(_) => {
                    previous.unavailable += 1;
                    continue;
                }
            };
            let ContextDeliveryStatus::Confirmed(retained) = retained else {
                previous.unavailable += 1;
                continue;
            };
            let retained: Vec<ContextResult> =
                serde_json::from_value(retained.projection().clone())
                    .map_err(|_| invalid_handoff())?;
            if let Some(result) = retained
                .into_iter()
                .find(|item| item.package && item.projection.result_id == locator.package_id)
            {
                previous.add_package(result)?;
            } else {
                previous.unavailable += 1;
            }
        }
        let InvestigatedContext {
            answer,
            bindings,
            used_memories,
        } =
            self.investigate_sources(question, runtime, clock, endpoint, previous, continue_work)?;
        let id = new_reference();
        let evidence = bindings
            .iter()
            .map(|(reference, binding)| binding.descriptor(reference))
            .collect::<Vec<_>>();
        let projection = projection(
            id.clone(),
            json!({
                "package_id": id, "claims": answer.claims, "gaps": answer.gaps, "evidence": evidence,
            }),
        );
        self.results.insert(
            id.clone(),
            ContextResult {
                projection,
                package: true,
                bindings,
                used_memories,
            },
        );
        Ok(id)
    }

    fn investigation_endpoint(
        runtime: &ConfiguredRuntime,
    ) -> Result<Arc<dyn reliquary_switchboard::GeneralEndpoint>, ProductError> {
        runtime.memory_context_endpoint().ok_or_else(|| {
            unavailable("Context requires a Memory Context or General endpoint")
                .with_diagnostic(DiagnosticDetail::new(DiagnosticCode::RouteUnconfigured))
        })
    }

    fn investigate_sources(
        &mut self,
        question: &str,
        runtime: &ConfiguredRuntime,
        clock: MemoryContextClock<'_>,
        endpoint: Arc<dyn reliquary_switchboard::GeneralEndpoint>,
        mut previous: EarlierContext,
        continue_work: impl Fn() -> bool,
    ) -> Result<InvestigatedContext, ProductError> {
        let endpoint = self.status.context_endpoint(endpoint);
        let mut investigation = ContextInvestigation::new(
            &self.instance,
            &mut self.chat,
            &mut self.knowledge,
            self.dependency_scope,
            runtime,
            clock,
        );
        let mut earlier_evidence = ContextLookupResult::default();
        let mut reopened = BTreeMap::new();
        for (reference, binding) in std::mem::take(&mut previous.bindings) {
            match investigation.reopen(reference.clone(), binding) {
                Ok(item) => {
                    reopened.insert(reference, item.reference.clone());
                    earlier_evidence.evidence.push(item);
                }
                Err(error) if error.kind() == ProductErrorKind::Revoked => return Err(error),
                Err(_) => previous.unavailable += 1,
            }
        }
        previous.retain_reopened_claims(&reopened);
        if previous.unavailable != 0 {
            earlier_evidence.details =
                Some(json!({ "unavailable_earlier_evidence": previous.unavailable }));
        }
        let mut authorization_failure = None;
        let answer = investigate_memory_context(
            &endpoint,
            question,
            earlier_evidence,
            &previous.packages,
            |request| {
                investigation
                    .lookup(request)
                    .map_err(|error| match error.kind() {
                        ProductErrorKind::Stale => "stale_evidence",
                        ProductErrorKind::InvalidInput => "invalid_lookup",
                        ProductErrorKind::TemporalQueryRequired => "date_window_required",
                        ProductErrorKind::Unauthorized | ProductErrorKind::Revoked => {
                            authorization_failure = Some(error);
                            "unauthorized"
                        }
                        _ => "lookup_unavailable",
                    })
            },
            continue_work,
        )
        .map_err(|error| match error {
            ContextInvestigationError::Interrupted => {
                unavailable("Context investigation was interrupted")
            }
            ContextInvestigationError::Inference(error) => {
                let detail = DiagnosticDetail::inference((&error).into());
                unavailable(detail.summary()).with_diagnostic(detail)
            }
        })?;
        if let Some(error) = authorization_failure {
            return Err(error);
        }
        let (bindings, used_memories) = investigation.answer_bindings(&answer)?;
        self.validate_dependencies()?;
        self.instance.validate_retrieval(self.chat.session())?;
        Ok(InvestigatedContext {
            answer,
            bindings,
            used_memories,
        })
    }

    pub fn exact(
        &mut self,
        follow_up: MemoryContextFollowUp,
        reference: &str,
    ) -> Result<String, ProductError> {
        if !self.exact_tools {
            return Err(locked());
        }
        let binding = self.disclosed.get(reference).ok_or_else(locked)?.clone();
        self.validate_dependencies()?;
        let exact = self.exact_evidence();
        let (content, mut bindings, used_memories) =
            exact.follow_up(follow_up, reference, binding.clone())?;
        bindings.insert(reference.to_owned(), binding);
        let id = new_reference();
        self.results.insert(
            id.clone(),
            ContextResult {
                projection: projection(id.clone(), content),
                package: false,
                bindings,
                used_memories,
            },
        );
        Ok(id)
    }

    pub fn projection(&self, result_id: &str) -> Result<MemoryContextProjection, ProductError> {
        let result = self
            .results
            .get(result_id)
            .or_else(|| self.delivered.get(result_id))
            .ok_or_else(stale)?;
        self.check_evidence(result)?;
        Ok(result.projection.clone())
    }

    /// A replay of an already confirmed same-turn result needs source
    /// revalidation through projection, without a new delivery operation.
    pub fn already_delivered(&self, result_id: &str) -> bool {
        self.delivered.contains_key(result_id)
    }

    /// Seal only the exact projections retained in the outgoing request.
    pub fn prepare_delivery(
        &mut self,
        projections: &[MemoryContextProjection],
        router: &CapabilityRouter,
    ) -> Result<PreparedMemoryContextDelivery, ProductError> {
        if projections.is_empty() {
            return Err(ProductError::invalid(
                "delivery requires at least one result",
            ));
        }
        let mut included = BTreeSet::new();
        let mut batch = Vec::new();
        let mut award = BTreeMap::new();
        let can_record = self
            .chat
            .session()
            .rel_owner()
            .is_some_and(|owner| self.instance.require(OwnerGrant::OperateRel(owner)).is_ok());
        for offered in projections {
            let result = self.results.get(&offered.result_id).ok_or_else(stale)?;
            if result.projection != *offered || !included.insert(&offered.result_id) {
                return Err(invalid_handoff());
            }
            self.check_evidence(result)?;
            if can_record {
                for key in &result.used_memories {
                    if let Some(Binding::Memory { exact, .. }) = result.bindings.get(key) {
                        let key = memory_key(exact);
                        if self
                            .chat
                            .session()
                            .rel_owner()
                            .is_some_and(|owner| owner.to_string() == exact.owner_id)
                            && !self.credited.contains(&key)
                        {
                            award.entry(key).or_insert_with(|| exact.clone());
                        }
                    }
                }
            }
            batch.push(result);
        }
        let opens_exact_tools = batch.iter().any(|item| item.package);
        let sealed = serde_json::to_value(batch).map_err(|_| invalid_handoff())?;
        let operation = self
            .instance
            .inner
            .prepare_context_delivery(
                &self.chat.session().inner,
                &self.conversation,
                sealed,
                award.into_values().collect(),
                router,
            )
            .map_err(super::retrieval_error)?;
        if let Some(pending) = &self.pending
            && *pending != operation
        {
            return Err(ProductError::new(
                ProductErrorKind::Conflict,
                "Context delivery requires reconciliation",
            ));
        }
        self.pending = Some(operation.clone());
        self.status.awaiting_delivery(None);
        Ok(PreparedMemoryContextDelivery {
            operation,
            opens_exact_tools,
        })
    }

    /// Resolve an in-flight or retained operation through the same trusted host.
    /// Call this on confirmed operations before preparing new work on a resumed turn.
    pub fn resolve_delivery(
        &mut self,
        stable_id: &str,
        router: &CapabilityRouter,
    ) -> Result<MemoryContextDeliveryOutcome, ProductError> {
        let reference = OperationReference::current_or_new();
        with_operation_reference(reference, || {
            let started = Instant::now();
            self.status.begin(LiveStage::Delivery, reference);
            self.status.awaiting_delivery(None);
            let result = self.resolve_bound_delivery(stable_id, router);
            match result {
                Ok(outcome) => {
                    match outcome {
                        MemoryContextDeliveryOutcome::Confirmed { .. } => {
                            self.status.complete();
                            diagnostics::report_completed(
                                "memory_context",
                                "delivery",
                                started.elapsed(),
                            );
                        }
                        MemoryContextDeliveryOutcome::Pending => {
                            let detail = DiagnosticDetail::new(DiagnosticCode::DeliveryUnconfirmed);
                            self.status.awaiting_delivery(Some(detail));
                            diagnostics::report_deferred(
                                "memory_context",
                                "delivery",
                                &detail,
                                started.elapsed(),
                                None,
                            );
                        }
                        MemoryContextDeliveryOutcome::Rejected => {
                            let detail = DiagnosticDetail::new(DiagnosticCode::HostUnavailable);
                            self.status.failed(detail);
                            diagnostics::report_failed_attempt(
                                "memory_context",
                                "delivery",
                                &detail,
                                started.elapsed(),
                            )
                        }
                    }
                    Ok(outcome)
                }
                Err(error) => {
                    let error =
                        crate::error::report_failure("memory_context", "delivery", error, started);
                    self.status.failed(error.safe_diagnostic());
                    Err(error)
                }
            }
        })
    }

    fn resolve_bound_delivery(
        &mut self,
        stable_id: &str,
        router: &CapabilityRouter,
    ) -> Result<MemoryContextDeliveryOutcome, ProductError> {
        if self
            .pending
            .as_ref()
            .is_some_and(|operation| operation.stable_id != stable_id)
        {
            return Err(ProductError::new(
                ProductErrorKind::Conflict,
                "Context delivery requires reconciliation",
            ));
        }
        let confirmed = match self.context_status(stable_id, router, true)? {
            ContextDeliveryStatus::Confirmed(confirmed) => confirmed,
            ContextDeliveryStatus::Rejected => {
                self.pending = None;
                return Ok(MemoryContextDeliveryOutcome::Rejected);
            }
            ContextDeliveryStatus::Pending | ContextDeliveryStatus::NotFound => {
                return Ok(MemoryContextDeliveryOutcome::Pending);
            }
        };
        let batch: Vec<ContextResult> = serde_json::from_value(confirmed.projection().clone())
            .map_err(|_| invalid_handoff())?;
        if !confirmed.award().is_empty() {
            let owner = self
                .chat
                .session()
                .rel_owner()
                .ok_or_else(invalid_handoff)?;
            self.instance.require(OwnerGrant::OperateRel(owner))?;
        }
        let recorded_memory_use = self
            .instance
            .inner
            .commit_context_use(&self.chat.session().inner, &confirmed)
            .map_err(super::retrieval_error)?;
        self.credited
            .extend(confirmed.award().iter().map(memory_key));
        for result in batch {
            if self.dependency_scope.is_some()
                && result
                    .bindings
                    .values()
                    .any(|binding| !self.exact_evidence().allows(binding))
            {
                continue;
            }
            self.exact_tools |= result.package;
            self.disclosed.extend(result.bindings.clone());
            self.results.remove(&result.projection.result_id);
            self.delivered
                .insert(result.projection.result_id.clone(), result);
        }
        self.pending = None;
        Ok(MemoryContextDeliveryOutcome::Confirmed {
            recorded_memory_use,
        })
    }

    fn context_status(
        &self,
        stable_id: &str,
        router: &CapabilityRouter,
        current_turn: bool,
    ) -> Result<ContextDeliveryStatus, ProductError> {
        self.instance
            .inner
            .context_delivery_status(
                &self.chat.session().inner,
                &self.conversation,
                stable_id,
                router,
                current_turn,
            )
            .map_err(super::retrieval_error)
    }

    fn check_evidence(&self, result: &ContextResult) -> Result<(), ProductError> {
        self.validate_dependencies()?;
        self.instance.validate_retrieval(self.chat.session())?;
        let exact = self.exact_evidence();
        for binding in result.bindings.values() {
            exact.read(binding, false)?;
        }
        Ok(())
    }

    fn exact_evidence(&self) -> evidence::ExactEvidence<'_> {
        evidence::ExactEvidence::new(&self.instance, self.chat.session(), &self.knowledge)
    }

    fn validate_dependencies(&self) -> Result<(), ProductError> {
        validate_dependencies(&self.instance, self.dependency_scope, &self.knowledge)
    }
}

fn validate_dependencies(
    instance: &Instance,
    scope: Option<(OwnerId, RelDependencyScope)>,
    knowledge: &BTreeMap<OwnerId, ChatRetrieval>,
) -> Result<(), ProductError> {
    if let Some((primary, scope)) = scope {
        let owners = instance
            .scoped_rel_dependencies(primary, scope)?
            .into_iter()
            .filter(|owner| *owner != primary)
            .collect::<BTreeSet<_>>();
        if !owners.iter().eq(knowledge.keys()) {
            return Err(stale());
        }
    }
    Ok(())
}

fn memory_key(reference: &RetrievalMemoryReference) -> (String, String) {
    (reference.owner_id.clone(), reference.memory_id.clone())
}

fn projection(result_id: String, contents: Value) -> MemoryContextProjection {
    MemoryContextProjection {
        result_id,
        content: contents.to_string(),
    }
}

fn new_reference() -> String {
    Uuid::new_v4().simple().to_string()
}

fn stale() -> ProductError {
    ProductError::new(
        ProductErrorKind::Stale,
        "Context evidence is stale or unavailable",
    )
}

fn locked() -> ProductError {
    ProductError::new(
        ProductErrorKind::Unauthorized,
        "The exact reference has not reached this turn",
    )
}

fn invalid_handoff() -> ProductError {
    ProductError::invalid("Context delivery does not match the prepared result")
}

#[cfg(test)]
mod continuation_tests {
    use super::*;

    #[test]
    fn earlier_package_claims_keep_positions_and_use_reopened_source_references() {
        let package = |id: &str, claims: Value| ContextResult {
            projection: projection(id.into(), json!({"package_id": id, "claims": claims})),
            package: true,
            bindings: BTreeMap::new(),
            used_memories: BTreeSet::new(),
        };
        let mut prior = EarlierContext::default();
        prior
            .add_package(package(
                "first-package",
                json!([
                    {"text": "Mixed sources", "references": ["first-alias", "stale"]},
                    {"text": "Current rule", "references": ["first-alias"]},
                    {"text": "Unsupported", "references": []}
                ]),
            ))
            .unwrap();
        prior
            .add_package(package(
                "second-package",
                json!([{"text": "Review the rule", "references": ["second-alias"]}]),
            ))
            .unwrap();

        prior.retain_reopened_claims(&BTreeMap::from([
            ("first-alias".into(), "current-ref".into()),
            ("second-alias".into(), "current-ref".into()),
        ]));

        assert_eq!(
            serde_json::to_value(&prior.packages).unwrap(),
            json!([
                {
                    "package_id": "first-package",
                    "claims": [{"position": 2, "text": "Current rule", "references": ["current-ref"]}]
                },
                {
                    "package_id": "second-package",
                    "claims": [{"position": 1, "text": "Review the rule", "references": ["current-ref"]}]
                }
            ])
        );

        prior.retain_reopened_claims(&BTreeMap::new());
        assert!(prior.packages.is_empty());
    }
}
