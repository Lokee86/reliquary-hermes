use super::*;

pub(super) mod claim_vectors;
use crate::ego_audit_handoff::shared_ego_run;
use crate::live_status::ObservedEndpoint;
use reliquary_application::ego_pending::EgoBatchKey;
use reliquary_application::observation_drafts::{
    ObservationDraftRoutes, ObservationWorkflowError, PreparedObservation, ProposalEvaluation,
    ScopedObservationRead, evaluate_proposal, evaluate_review,
};
use reliquary_application::perception_workflow::{
    ContributionEmbeddingCache, ContributionFailure, ContributionWork, Eligibility, ListResult,
    LookupError, LookupRequest, ObservationProposal, OwnerCut, audit_lookups, audit_owner_cut,
    capture_contribution, capture_discovery, capture_duplicate_contribution, discover,
    evaluate_contribution, retain_current_ego_evidence,
};
use reliquary_application::{SwitchboardEmbeddingEndpoint, verify_compatibility_profile};
use reliquary_owner_session::observation::{
    ObservationAuditProgress, ObservationBatch, ObservationChange, ObservationCitation,
    ObservationOperation, ObservationPendingReason, ObservationPolicy, ObservationStanding,
};
use reliquary_owner_session::{
    PerceptionAuditAdvance, PerceptionAuditProgress, PerceptionSourceCut,
};
use reliquary_switchboard::{GeneralEndpoint, GeneralEndpointError, GeneralTool};
use serde_json::Value;
use sha2::{Digest, Sha256};

const REVIEW_SCAN_LIMIT: usize = 16;
pub(super) const MALFORMED_NATIVE_DRAFT: &str = "Perception native verification response malformed";

impl ScopedObservationRead for OwnerWork<'_> {
    fn read<T>(
        &self,
        capture: impl FnOnce(&RelSession) -> Result<T, ObservationWorkflowError>,
    ) -> Result<T, ObservationWorkflowError> {
        OwnerWork::read(self, capture)
            .map_err(|_| ObservationWorkflowError::Owner(OwnerSessionError::ManagementStale))?
    }
}

enum TickInput {
    Initialize(PerceptionAuditProgress),
    Audit {
        previous: [u8; 32],
        progress: PerceptionAuditProgress,
        advance: PerceptionAuditAdvance,
    },
    Review(ObservationId),
    Sweep,
}

pub(super) fn tick(owner: &OwnerWork<'_>, state: &mut WorkerState) -> Result<bool, GatewayError> {
    let progressed = tick_perception(owner, state)?;
    let indexed = state.claim_vectors.tick(owner);
    Ok(progressed || indexed)
}

fn tick_perception(owner: &OwnerWork<'_>, state: &mut WorkerState) -> Result<bool, GatewayError> {
    let (source_removal, input) = owner.read(|rel| {
        Ok::<_, OwnerSessionError>((rel.archive_source_removal_version(), prepare(rel, state)?))
    })??;
    match input {
        TickInput::Initialize(progress) => {
            begin_audit(owner, state);
            publish(
                owner,
                source_removal,
                None,
                Some(progress),
                [],
                Vec::new(),
                |_| Ok(()),
            )?;
            Ok(true)
        }
        TickInput::Audit {
            previous,
            progress,
            advance,
        } => match advance {
            PerceptionAuditAdvance::Idle => {
                owner.audit.idle();
                Ok(false)
            }
            PerceptionAuditAdvance::Updated => {
                begin_audit(owner, state);
                publish(
                    owner,
                    source_removal,
                    Some(previous),
                    Some(progress),
                    [],
                    Vec::new(),
                    |_| Ok(()),
                )?;
                Ok(true)
            }
            PerceptionAuditAdvance::Ready => {
                begin_audit(owner, state);
                audit_page(owner, state, source_removal, previous, progress)
            }
            PerceptionAuditAdvance::LiveContributionReady => {
                live_contribution(owner, state, source_removal, previous, progress)
            }
        },
        TickInput::Review(id) => {
            let started = Instant::now();
            let result = (|| {
                let profile = resolve_memory_profile(owner, state)?;
                let general = synthesis_endpoint(owner);
                let verification = verification_endpoint(owner);
                let routes = ObservationDraftRoutes {
                    general: &general,
                    verification: &verification,
                    ..draft_routes(owner.routes, profile)
                };
                let review = match evaluate_review(owner, &routes, id) {
                    Err(error) if error.malformed_native_reply() => {
                        report_malformed("perception", "verification");
                        if let Some(cut) = state.review_cut {
                            state.malformed_reviews.insert(id, cut);
                        }
                        return Ok(());
                    }
                    result => result.map_err(draft_error)?,
                };
                if let Some(review) = review {
                    let previous =
                        owner.read(|rel| rel.observation_progress().map(|row| row.fingerprint))?;
                    publish(
                        owner,
                        source_removal,
                        previous,
                        None,
                        [review],
                        Vec::new(),
                        |_| Ok(()),
                    )?;
                }
                Ok::<(), GatewayError>(())
            })();
            if let Err(error) = &result {
                let delay = RETRY_INTERVALS[1];
                state.review_deferred.insert(id, Instant::now() + delay);
                report_retry("perception", "review", error, started, delay);
            } else {
                state.review_deferred.remove(&id);
            }
            Ok(true)
        }
        TickInput::Sweep => Ok(true),
    }
    .inspect(|_| {
        if owner.audit_active.get() {
            owner.audit.unobserved();
        }
    })
}

fn begin_audit(owner: &OwnerWork<'_>, state: &WorkerState) {
    owner.audit_active.set(true);
    owner.audit.begin(
        LiveStage::Audit,
        OperationReference::current_or_new(),
        Some(state.failures.saturating_add(1)),
    );
}

fn prepare(rel: &RelSession, state: &mut WorkerState) -> Result<TickInput, OwnerSessionError> {
    let Some(row) = rel.observation_progress() else {
        return Ok(TickInput::Initialize(PerceptionAuditProgress::new(
            rel.perception_source_cut(),
        )));
    };
    let cut = rel.perception_source_cut();
    let changes = (
        cut.memory,
        cut.graph,
        cut.entity,
        cut.source_removal,
        rel.perception_review_version(),
    );
    state
        .malformed_reviews
        .retain(|_, snapshot| *snapshot == changes);
    let now = Instant::now();
    state.review_deferred.retain(|id, _| {
        rel.observation(*id).is_some_and(|head| {
            matches!(
                head.standing,
                ObservationStanding::Pending(
                    ObservationPendingReason::NewEvidence
                        | ObservationPendingReason::ChangedSupport
                )
            )
        })
    });
    if state.review_cut != Some(changes)
        || (state.review_exhausted && state.review_deferred.values().any(|retry| *retry <= now))
    {
        state.review_cut = Some(changes);
        state.review_after = None;
        state.review_exhausted = false;
    }
    if !state.review_exhausted {
        let inspections = rel.observations_after(state.review_after, REVIEW_SCAN_LIMIT);
        for head in &inspections {
            state.review_after = Some(head.revision.id);
            if !state.malformed_reviews.contains_key(&head.revision.id)
                && state
                    .review_deferred
                    .get(&head.revision.id)
                    .is_none_or(|retry| *retry <= now)
                && matches!(
                    head.standing,
                    ObservationStanding::Pending(
                        ObservationPendingReason::NewEvidence
                            | ObservationPendingReason::ChangedSupport
                    )
                )
            {
                return Ok(TickInput::Review(head.revision.id));
            }
        }
        if inspections.len() == REVIEW_SCAN_LIMIT {
            return Ok(TickInput::Sweep);
        }
        state.review_exhausted = true;
    }
    let mut progress = PerceptionAuditProgress::decode(&row.bytes)?;
    let advance = progress.advance_scheduled(rel, &mut state.recurring_audit_first)?;
    Ok(TickInput::Audit {
        previous: row.fingerprint,
        progress,
        advance,
    })
}

fn audit_page(
    owner: &OwnerWork<'_>,
    state: &mut WorkerState,
    source_removal: u64,
    previous: [u8; 32],
    mut progress: PerceptionAuditProgress,
) -> Result<bool, GatewayError> {
    let bootstrap = progress.shared_page_is_bootstrap();
    let page = progress
        .page
        .as_mut()
        .ok_or(OwnerSessionError::ManagementStale)?;
    if usize::from(page.contribution_cursor) < page.sources.len() {
        let profile = if page.sources.iter().any(|source| source.sampled) {
            resolve_memory_profile(owner, state)?
        } else {
            None
        };
        let work = owner.read(|rel| capture_contribution(rel, page, true, profile))??;
        let Some(operations) = process_contribution(owner, state, &work)? else {
            return Ok(false);
        };
        page.contribution_cursor = work.next_source;
        page.contribution_target_after = work.next_target;
        publish(
            owner,
            source_removal,
            Some(previous),
            Some(progress),
            [],
            operations,
            |_| Ok(()),
        )?;
        return Ok(true);
    }
    if usize::from(page.discovery.source) == page.sources.len() + page.derived.len() {
        progress.finish_page();
        publish(
            owner,
            source_removal,
            Some(previous),
            Some(progress),
            [],
            Vec::new(),
            |_| Ok(()),
        )?;
        return Ok(true);
    }

    let capture = owner.read(|rel| capture_discovery(rel, page, owner.routes.identity))??;
    let page_before = page.clone();
    page.bind_capture(capture.key);
    if page.batch as usize >= capture.batch_count() {
        page.finish_capture(capture.next)?;
        publish(
            owner,
            source_removal,
            Some(previous),
            Some(progress),
            [],
            Vec::new(),
            |_| Ok(()),
        )?;
        return Ok(true);
    }
    let key = EgoBatchKey {
        capture: capture.key,
        ordinal: page.batch,
    };
    let batch_key = (key.capture, key.ordinal);
    let active = capture
        .batch_features(page.batch as usize)
        .ok_or(OwnerSessionError::ManagementStale)?;
    let run = shared_ego_run(&page.cut, bootstrap, owner.routes.identity);
    let mut changed = false;
    let targets = owner
        .control
        .ego_audit_registry
        .targets(owner.instance, owner.id, &owner.mount);
    if !active.ego || targets.as_ref().is_ok_and(|targets| targets.is_empty()) {
        changed |= !page.ego_accepted;
        page.ego_accepted = true;
    }
    if !active.perception {
        changed |= !page.perception_accepted;
        page.perception_accepted = true;
    }
    if state.ego_retry.is_some_and(|(key, _)| key != batch_key) {
        state.ego_retry = None;
        state.audit_retry_status = None;
    }
    let held_ego = state
        .ego_retry
        .is_some_and(|(key, after)| key == batch_key && Instant::now() < after);
    let due_ego = !page.ego_accepted && !held_ego;
    let creation_held = state.malformed_creation == Some(batch_key);
    let due_perception = !page.perception_accepted && !creation_held;

    let cached = if due_ego {
        targets
            .as_ref()
            .ok()
            .and_then(|targets| targets.cached(run, key))
    } else {
        None
    };
    let request = Eligibility {
        ego: due_ego && cached.is_none() && targets.is_ok(),
        perception: due_perception,
    };
    let mut lookup = |feature, request: LookupRequest<'_>| {
        owner
            .read(|rel| audit_lookups(rel, &page.cut, feature, request))
            .map_err(|_| LookupError::Invalidated)?
            .map_err(|_| LookupError::Unavailable)
    };
    let discovery_started = Instant::now();
    if due_ego {
        state.audit_retry_status = None;
    }
    let discovery = discover(
        &capture,
        page.batch as usize,
        &AuditEndpoint {
            endpoint: ObservedEndpoint {
                endpoint: owner.routes.general.as_ref(),
                work: owner.status,
                stage: LiveStage::Discovery,
                route: LiveRoute::General,
            },
            audit: owner.audit,
        },
        request,
        &mut lookup,
    )
    .map_err(|error| {
        inference_wait(
            "discovery",
            error.inference_failure(),
            "Perception discovery response unavailable",
        )
    })?;

    let incomplete_ego = matches!(&discovery.ego, ListResult::Incomplete(_));
    let ego = cached.or_else(|| match discovery.ego {
        ListResult::Accepted { candidates, .. } => Some(candidates),
        ListResult::Incomplete(_) | ListResult::Inactive => None,
    });
    if due_ego {
        let saved = if let (Some(mut candidates), Ok(targets)) = (ego, targets) {
            let valid = owner
                .read(|rel| {
                    if capture_discovery(rel, &page_before, owner.routes.identity)?.key
                        != key.capture
                    {
                        return Err(OwnerSessionError::ManagementStale);
                    }
                    retain_current_ego_evidence(rel, &mut candidates)
                })
                .is_ok_and(|result| result.is_ok());
            valid && targets.persist(run, key, &candidates)
        } else {
            false
        };
        if saved {
            page.ego_accepted = true;
            changed = true;
            state.ego_retry = None;
        } else {
            let delay = RETRY_INTERVALS[1];
            let retry_at = Instant::now() + delay;
            state.ego_retry = Some((batch_key, retry_at));
            if let Some(instance) = state.instance.upgrade() {
                // This retry belongs to the shared batch, independently of the outer Perception poll.
                let status = watch_rel_perception(
                    owner.control,
                    &instance,
                    owner.id,
                    &owner.mount,
                    owner.routes,
                    LiveWorkflow::Audit,
                );
                let reference = OperationReference::current_or_new();
                status.begin(LiveStage::Discovery, reference, None);
                let detail = DiagnosticDetail::new(if incomplete_ego {
                    DiagnosticCode::InferenceInvalidResponse
                } else {
                    DiagnosticCode::HostUnavailable
                });
                diagnostics::report_deferred(
                    "perception",
                    "discovery",
                    &detail,
                    discovery_started.elapsed(),
                    Some(delay),
                );
                status.retry(LiveStage::Discovery, detail, retry_at);
                state.audit_retry_status = Some(status);
            }
        }
    }
    let mut drafts = Vec::new();
    let mut operations = Vec::new();
    if due_perception {
        match discovery.perception {
            ListResult::Inactive => {
                page.perception_accepted = true;
                changed = true;
            }
            ListResult::Accepted { candidates, .. } => {
                let profile = if candidates.is_empty() {
                    None
                } else {
                    resolve_memory_profile(owner, state)?
                };
                match proposals(owner, state, &page.cut, profile, candidates) {
                    Ok((prepared, contribution)) => {
                        drafts = prepared;
                        operations = contribution;
                        state.malformed_creation = None;
                        page.perception_accepted = true;
                        changed = true;
                    }
                    Err(GatewayError::RetrievalUnavailable(MALFORMED_NATIVE_DRAFT)) => {
                        report_malformed("perception", "verification");
                        state.malformed_creation = Some(batch_key);
                        if !changed {
                            return Ok(false);
                        }
                    }
                    Err(error) if !changed => return Err(error),
                    Err(error) => {
                        let (phase, detail) = perception_detail("creation", &error);
                        diagnostics::report_failure("perception", phase, &detail);
                    }
                }
            }
            ListResult::Incomplete(_) => {}
        }
    }
    if !changed {
        return if due_perception && !creation_held {
            Err(workflow_wait("Perception discovery list remains pending"))
        } else {
            Ok(false)
        };
    }
    if page.ego_accepted && page.perception_accepted {
        page.finish_batch()?;
    }
    publish(
        owner,
        source_removal,
        Some(previous),
        Some(progress),
        drafts,
        operations,
        |rel| {
            let now = capture_discovery(rel, &page_before, owner.routes.identity)?;
            if now.key != capture.key {
                return Err(OwnerSessionError::ManagementStale.into());
            }
            Ok(())
        },
    )?;
    Ok(true)
}

fn live_contribution(
    owner: &OwnerWork<'_>,
    state: &mut WorkerState,
    source_removal: u64,
    previous: [u8; 32],
    mut progress: PerceptionAuditProgress,
) -> Result<bool, GatewayError> {
    let page = progress
        .live_contribution
        .as_mut()
        .ok_or(OwnerSessionError::ManagementStale)?;
    let operations = if usize::from(page.contribution_cursor) < page.sources.len() {
        let profile = resolve_memory_profile(owner, state)?;
        let work = owner.read(|rel| capture_contribution(rel, page, false, profile))??;
        let Some(operations) = process_contribution(owner, state, &work)? else {
            return Ok(false);
        };
        page.contribution_cursor = work.next_source;
        page.contribution_target_after = work.next_target;
        operations
    } else {
        progress.live_contribution = None;
        Vec::new()
    };
    publish(
        owner,
        source_removal,
        Some(previous),
        Some(progress),
        [],
        operations,
        |_| Ok(()),
    )?;
    Ok(true)
}

fn proposals(
    owner: &OwnerWork<'_>,
    state: &mut WorkerState,
    cut: &PerceptionSourceCut,
    memory_profile: Option<CompatibilityProfileId>,
    candidates: Vec<ObservationProposal>,
) -> Result<(Vec<PreparedObservation>, Vec<ObservationOperation>), GatewayError> {
    let general = synthesis_endpoint(owner);
    let verification = verification_endpoint(owner);
    let routes = ObservationDraftRoutes {
        general: &general,
        verification: &verification,
        ..draft_routes(owner.routes, memory_profile)
    };
    let (drafts, duplicate_targets) =
        prepare_candidates(owner, &routes, audit_owner_cut(cut), candidates)
            .map_err(draft_error)?;
    let mut operations = Vec::new();
    for ((target, revision), evidence) in duplicate_targets {
        let evidence = evidence.into_iter().collect::<Vec<_>>();
        let work = owner
            .read(|rel| capture_duplicate_contribution(rel, target, revision, &evidence))??;
        let Some(decisions) = process_contribution(owner, state, &work)? else {
            return Err(workflow_wait(
                "Perception contribution waits for changed evidence",
            ));
        };
        operations.extend(decisions);
    }
    Ok((drafts, operations))
}

type DuplicateTargets = BTreeMap<(ObservationId, u64), BTreeSet<ObservationCitation>>;

pub(super) fn prepare_candidates(
    scope: &impl ScopedObservationRead,
    routes: &ObservationDraftRoutes<'_>,
    cut: OwnerCut,
    candidates: Vec<ObservationProposal>,
) -> Result<(Vec<PreparedObservation>, DuplicateTargets), ObservationWorkflowError> {
    let mut drafts = Vec::new();
    let mut seen = BTreeSet::new();
    let mut duplicate_targets = DuplicateTargets::new();
    for candidate in candidates {
        let evaluated = match evaluate_proposal(scope, routes, cut, &candidate) {
            Ok(value) => value,
            Err(
                ObservationWorkflowError::InvalidDraft | ObservationWorkflowError::EvidenceLimit,
            ) => continue,
            Err(error) => return Err(error),
        };
        match evaluated {
            ProposalEvaluation::Abstained | ProposalEvaluation::Unresolved => {}
            ProposalEvaluation::Ready(draft) => {
                let identity = match &draft.operation {
                    ObservationOperation::Create { draft } => draft.claim_digest(),
                    _ => draft.input_fingerprint,
                };
                if seen.insert(identity) {
                    drafts.push(draft);
                }
            }
            ProposalEvaluation::Duplicate { target, evidence } => {
                duplicate_targets
                    .entry((ObservationId(target.id), target.revision))
                    .or_default()
                    .extend(evidence);
            }
        }
    }
    Ok((drafts, duplicate_targets))
}

fn process_contribution(
    owner: &OwnerWork<'_>,
    state: &mut WorkerState,
    work: &ContributionWork,
) -> Result<Option<Vec<ObservationOperation>>, GatewayError> {
    evaluate_contribution_once(
        owner.routes,
        &mut state.contribution_vectors,
        &mut state.malformed_contribution,
        work,
    )
}

pub(super) fn evaluate_contribution_once(
    routes: &PerceptionRoutes,
    embeddings: &mut ContributionEmbeddingCache,
    malformed: &mut Option<[u8; 32]>,
    work: &ContributionWork,
) -> Result<Option<Vec<ObservationOperation>>, GatewayError> {
    let key = work.decision_key();
    if key.is_some() && *malformed == key {
        return Ok(None);
    }
    match evaluate_contribution(work, routes, embeddings) {
        Ok(operations) => {
            *malformed = None;
            Ok(Some(operations))
        }
        Err(ContributionFailure::MalformedReply) => {
            *malformed = key;
            Ok(None)
        }
        Err(ContributionFailure::Inference(failure)) => Err(GatewayError::PerceptionInference {
            phase: "contribution",
            failure,
        }),
        Err(ContributionFailure::Owner(error)) => Err(error.into()),
    }
}

pub(super) fn draft_routes(
    routes: &PerceptionRoutes,
    memory_vector_profile: Option<CompatibilityProfileId>,
) -> ObservationDraftRoutes<'_> {
    ObservationDraftRoutes {
        general: routes.general.as_ref(),
        verification: routes.verification.as_ref(),
        embedding: routes.embedding.as_ref(),
        route_identity: routes.identity,
        embedding_profile: routes.embedding_profile(),
        memory_vector_profile,
    }
}

struct AuditEndpoint<'a> {
    endpoint: ObservedEndpoint<&'a (dyn GeneralEndpoint + 'static), &'a LiveWork>,
    audit: &'a LiveWork,
}

impl GeneralEndpoint for AuditEndpoint<'_> {
    fn model(&self) -> &str {
        self.endpoint.model()
    }

    fn complete_json(
        &self,
        prompt: &str,
        payload: &str,
        name: &str,
        schema: &Value,
    ) -> Result<Value, GeneralEndpointError> {
        let _wait = self
            .audit
            .provider(LiveStage::Discovery, LiveRoute::General);
        self.endpoint.complete_json(prompt, payload, name, schema)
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
        let mut wait = Some(
            self.audit
                .provider(LiveStage::Discovery, LiveRoute::General),
        );
        self.endpoint
            .complete_json_with_tool(prompt, payload, name, schema, tool, &mut |request| {
                drop(wait.take());
                let result = run(request);
                wait = Some(
                    self.audit
                        .provider(LiveStage::Discovery, LiveRoute::General),
                );
                result
            })
    }
}

fn synthesis_endpoint<'a>(
    owner: &'a OwnerWork<'_>,
) -> ObservedEndpoint<&'a (dyn reliquary_switchboard::GeneralEndpoint + 'static), &'a LiveWork> {
    ObservedEndpoint {
        endpoint: owner.routes.general.as_ref(),
        work: owner.status,
        stage: LiveStage::Synthesis,
        route: LiveRoute::General,
    }
}

fn verification_endpoint<'a>(
    owner: &'a OwnerWork<'_>,
) -> ObservedEndpoint<&'a (dyn reliquary_switchboard::DecisionEndpoint + 'static), &'a LiveWork> {
    ObservedEndpoint {
        endpoint: owner.routes.verification.as_ref(),
        work: owner.status,
        stage: LiveStage::Verification,
        route: LiveRoute::Decision,
    }
}

/// Reuse only existing owner vectors whose recorded probe profile the
/// configured route has verified. The cache lives with the route and mount.
fn resolve_memory_profile(
    owner: &OwnerWork<'_>,
    state: &mut WorkerState,
) -> Result<Option<CompatibilityProfileId>, GatewayError> {
    if !owner.routes.embedding.supports_bounded_embedding() {
        return Ok(None);
    }
    if let Some(id) = state.memory_profile {
        if owner.read(|rel| rel.active_compatibility_profile(id).is_some())? {
            return Ok(Some(id));
        }
        state.memory_profile = None;
    }
    let candidate = owner.read(|rel| {
        rel.memory_vector_infos()
            .into_iter()
            .map(|info| info.compatibility_profile_id)
            .filter(|id| !state.probed_profiles.contains(id))
            .filter_map(|id| rel.active_compatibility_profile(id))
            .find(|profile| profile.dimensions == owner.routes.embedding.dimensions())
            .cloned()
    })?;
    if let Some(profile) = candidate {
        state.probed_profiles.insert(profile.id);
        let endpoint = SwitchboardEmbeddingEndpoint::new(owner.routes.embedding.clone());
        if verify_compatibility_profile(&profile, &endpoint).is_ok() {
            state.memory_profile = Some(profile.id);
        }
    }
    Ok(state.memory_profile)
}

fn publish(
    owner: &OwnerWork<'_>,
    source_removal: u64,
    expected_progress: Option<[u8; 32]>,
    progress: Option<PerceptionAuditProgress>,
    prepared: impl IntoIterator<Item = PreparedObservation>,
    operations: Vec<ObservationOperation>,
    fence: impl FnOnce(&RelSession) -> Result<(), GatewayError>,
) -> Result<(), GatewayError> {
    let progress = progress
        .map(|value| -> Result<_, OwnerSessionError> {
            let bytes = value.encode()?;
            Ok(ObservationAuditProgress {
                previous: expected_progress,
                fingerprint: Sha256::digest(&bytes).into(),
                bytes,
            })
        })
        .transpose()?;
    let started = Instant::now();
    owner.status.running(LiveStage::Publication);
    owner.with_writer(|writer| {
        let rel = writer.read_session();
        if rel.archive_source_removal_version() != source_removal
            || rel.observation_progress().map(|row| row.fingerprint) != expected_progress
        {
            return Err(OwnerSessionError::ManagementStale.into());
        }
        fence(rel)?;
        let mut operations = operations;
        let mut hash = Sha256::new();
        hash.update(b"reliquary-perception-work-publication-v1\0");
        hash.update(owner.routes.identity);
        hash.update(source_removal.to_le_bytes());
        hash.update(expected_progress.unwrap_or([0; 32]));
        for prepared in prepared {
            prepared
                .revalidate(rel, owner.routes.identity)
                .map_err(draft_error)?;
            hash.update(prepared.input_fingerprint);
            let mut operation = prepared.operation;
            credit_change(rel, &mut operation);
            operations.push(operation);
        }
        if let Some(progress) = &progress {
            hash.update(progress.fingerprint);
        }
        hash.update(
            serde_json::to_vec(&operations).map_err(|_| OwnerSessionError::ManagementEvidence)?,
        );
        let cut = rel.perception_source_cut();
        writer.publish_observation_batch(ObservationBatch {
            owner_id: cut.owner_id,
            history_generation: cut.history_generation,
            input_fingerprint: hash.finalize().into(),
            policy: ObservationPolicy {
                version: 1,
                general_route: owner.routes.identity,
                decision_route: owner.routes.identity,
            },
            operations,
            progress,
        })?;
        Ok(())
    })?;
    owner.status.committed(LiveStage::Publication, None);
    if owner.audit_active.get() {
        owner.audit.committed(LiveStage::Audit, None);
    }
    diagnostics::report_completed("perception", "publication", started.elapsed());
    Ok(())
}

fn credit_change(rel: &RelSession, operation: &mut ObservationOperation) {
    let ObservationOperation::Successor {
        id,
        draft,
        change,
        credited_activity,
        ..
    } = operation
    else {
        return;
    };
    if *change == ObservationChange::Equivalent {
        return;
    }
    *credited_activity = draft
        .citations
        .iter()
        .chain(&draft.reviewed)
        .filter_map(|cite| {
            let activity = rel.perception_source_activity(cite)?;
            let amount = rel.observation_semantic_match(*id, activity)?;
            Some((std::cmp::Reverse(amount), activity.source, activity))
        })
        .min()
        .map(|(_, _, activity)| activity);
}

pub(super) fn draft_error(error: ObservationWorkflowError) -> GatewayError {
    if error.malformed_native_reply() {
        workflow_wait(MALFORMED_NATIVE_DRAFT)
    } else if let Some((phase, failure)) = error.inference_failure() {
        GatewayError::PerceptionInference { phase, failure }
    } else {
        workflow_wait("Perception draft remains pending")
    }
}

pub(super) fn inference_wait(
    phase: &'static str,
    failure: Option<reliquary_switchboard::RuntimeEndpointFailure>,
    message: &'static str,
) -> GatewayError {
    match failure {
        Some(failure) => GatewayError::PerceptionInference { phase, failure },
        None => workflow_wait(message),
    }
}

pub(super) fn report_malformed(operation: &'static str, phase: &'static str) {
    diagnostics::report_failure(
        operation,
        phase,
        &DiagnosticDetail::new(DiagnosticCode::InferenceInvalidResponse),
    );
}

fn workflow_wait(reason: &'static str) -> GatewayError {
    GatewayError::RetrievalUnavailable(reason)
}
