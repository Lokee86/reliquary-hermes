//! Governed access to the existing owner-local and paired-owner management operations.

use super::*;
use crate::{
    CommunityRenameRequest, EntityId, EntityReviewAuthority, IdentityPair,
    IdentitySeparationAction, IdentitySeparationInspection, IdentitySeparationRequest,
    ObservationCitation, ObservationCursor, ObservationId, ObservationSource,
    PreparedIdentitySeparation,
};
use std::{
    collections::BTreeMap,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

const REVIEW_LIFETIME: Duration = Duration::from_secs(5 * 60);
const MAX_REVIEWS: usize = 128;
const MAX_PENDING_REVIEWS_PER_SESSION: usize = 8;

/// The recording REL is the enclosing operation's target. The peer carries its own scope.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GovernedEntityPair {
    pub local: EntityId,
    pub peer: GovernedRelTarget,
    pub peer_entity: EntityId,
}

impl GovernedEntityPair {
    fn recording(self, owner: OwnerId) -> IdentityPair {
        IdentityPair {
            local_owner: owner.as_bytes(),
            local_entity: self.local,
            peer_owner: self.peer.owner.as_bytes(),
            peer_entity: self.peer_entity,
        }
    }
}

fn review_permission(action: IdentitySeparationRequest) -> Permission {
    match action {
        IdentitySeparationRequest::Confirm => Permission::ConfirmIdentityDecision,
        IdentitySeparationRequest::Undo { .. } => Permission::UndoIdentityDecision,
    }
}

fn matches_review(
    action: IdentitySeparationRequest,
    inspection: &IdentitySeparationInspection,
) -> bool {
    match (action, inspection.event.action) {
        (IdentitySeparationRequest::Confirm, IdentitySeparationAction::Confirm { .. }) => true,
        (
            IdentitySeparationRequest::Undo { target_revision },
            IdentitySeparationAction::Undo {
                target_revision: shown,
            },
        ) => target_revision == shown,
        _ => false,
    }
}

/// Scoped operations on existing Observations, Communities, and Entity decisions.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GovernedManagementOperation {
    Observations {
        cursor: Option<ObservationCursor<ObservationId>>,
        limit: usize,
    },
    Observation {
        id: ObservationId,
        revision: Option<u64>,
    },
    ObservationHistory {
        id: ObservationId,
        cursor: Option<ObservationCursor<(ObservationId, u64)>>,
        limit: usize,
    },
    ObservationEvidence {
        id: ObservationId,
        revision: u64,
        citation: ObservationCitation,
    },
    PreviewCommunities,
    RecomputeCommunities,
    RenameCommunity {
        expected: InspectionCut,
        request: CommunityRenameRequest,
    },
    IdentityPairs {
        peer: GovernedRelTarget,
        after: Option<(EntityId, EntityId)>,
        limit: usize,
    },
    InspectIdentity {
        pair: GovernedEntityPair,
        revision: Option<u64>,
    },
    InspectSeparation {
        pair: GovernedEntityPair,
        revision: Option<u64>,
    },
    CompareIdentity {
        pair: GovernedEntityPair,
    },
    PrepareSeparation {
        pair: GovernedEntityPair,
        action: IdentitySeparationRequest,
    },
    CommitSeparation {
        review_id: Uuid,
    },
    RecoverSeparation {
        pair: GovernedEntityPair,
        action: IdentitySeparationRequest,
        action_id: [u8; 16],
    },
}

impl GovernedManagementOperation {
    fn peer(&self) -> Option<GovernedRelTarget> {
        match self {
            Self::IdentityPairs { peer, .. } => Some(*peer),
            Self::InspectIdentity { pair, .. }
            | Self::InspectSeparation { pair, .. }
            | Self::CompareIdentity { pair }
            | Self::PrepareSeparation { pair, .. }
            | Self::RecoverSeparation { pair, .. } => Some(pair.peer),
            _ => None,
        }
    }

    fn evidence_reads(&self) -> bool {
        matches!(
            self,
            Self::InspectIdentity { .. }
                | Self::CompareIdentity { .. }
                | Self::PrepareSeparation {
                    action: IdentitySeparationRequest::Confirm,
                    ..
                }
        )
    }

    fn write_permission(&self) -> Option<Permission> {
        match self {
            Self::RecomputeCommunities => Some(Permission::RecomputeCommunities),
            Self::RenameCommunity { .. } => Some(Permission::RenameCommunity),
            Self::CompareIdentity { .. } => Some(Permission::RecordIdentityDecision),
            Self::PrepareSeparation { action, .. } | Self::RecoverSeparation { action, .. } => {
                Some(review_permission(*action))
            }
            _ => None,
        }
    }

    fn requests(&self, target: GovernedRelTarget) -> Result<Vec<AccessRequest>, ProductError> {
        let mut requests = vec![target.request(Permission::Browse)];
        if let Some(peer) = self.peer() {
            if target.owner == peer.owner {
                return Err(ProductError::invalid(
                    "Entity identity requires two distinct REL owners",
                ));
            }
            requests.push(peer.request(Permission::Browse));
            if self.evidence_reads() {
                requests.extend([
                    target.request(Permission::ReadMemory),
                    peer.request(Permission::ReadMemory),
                ]);
            }
        }
        if let Self::ObservationEvidence { citation, .. } = self {
            if citation.owner_id != target.owner.as_bytes() {
                return Err(denied());
            }
            if matches!(citation.source, ObservationSource::Memory(_)) {
                requests.push(target.request(Permission::ReadMemory));
            }
        }
        if let Some(permission) = self.write_permission() {
            requests.push(target.request(permission));
        }
        Ok(requests)
    }

    fn run(self, instance: &Instance, owner: OwnerId) -> Result<Value, ProductError> {
        let workspace = instance.workspace_management(owner)?;
        match self {
            Self::Observations { cursor, limit } => {
                encode(workspace.list_observations(cursor.as_ref(), limit)?)
            }
            Self::Observation { id, revision } => {
                encode(workspace.inspect_observation(id, revision)?)
            }
            Self::ObservationHistory { id, cursor, limit } => {
                encode(workspace.observation_history(id, cursor.as_ref(), limit)?)
            }
            Self::ObservationEvidence {
                id,
                revision,
                citation,
            } => encode(workspace.inspect_observation_evidence(id, revision, citation)?),
            Self::PreviewCommunities => encode(workspace.preview_community_recompute()?),
            Self::RecomputeCommunities => encode(workspace.apply_community_recompute()?),
            Self::RenameCommunity { expected, request } => {
                encode(workspace.rename_community_at_cut(expected, request)?)
            }
            Self::IdentityPairs { peer, after, limit } => {
                encode(workspace.list_entity_identity_pairs(peer.owner, after, limit)?)
            }
            Self::InspectIdentity { pair, revision } => encode(workspace.inspect_entity_identity(
                pair.local,
                pair.peer.owner,
                pair.peer_entity,
                revision,
            )?),
            Self::InspectSeparation { pair, revision } => {
                encode(workspace.inspect_entity_separation(
                    pair.local,
                    pair.peer.owner,
                    pair.peer_entity,
                    revision,
                )?)
            }
            Self::CompareIdentity { pair } => encode(workspace.compare_entity_identity(
                pair.local,
                pair.peer.owner,
                pair.peer_entity,
            )?),
            Self::PrepareSeparation { .. }
            | Self::CommitSeparation { .. }
            | Self::RecoverSeparation { .. } => {
                unreachable!("signed-in separation uses the existing two-step operator review")
            }
        }
    }
}

#[derive(Default)]
pub(super) struct IdentityReviews(Mutex<BTreeMap<Uuid, Arc<IdentityReview>>>);

struct IdentityReview {
    session: GovernedPhySession,
    target: GovernedRelTarget,
    requests: Vec<AccessRequest>,
    prepared: PreparedIdentitySeparation,
    instance: Instance,
    authority: EntityReviewAuthority,
    expires: Instant,
    committed: AtomicBool,
}

impl GovernedService {
    pub(super) fn operate_management<T>(
        &self,
        session: &GovernedPhySession,
        target: GovernedRelTarget,
        operation: GovernedManagementOperation,
        publish: impl FnOnce(Value) -> T,
    ) -> Result<T, ProductError> {
        if let GovernedManagementOperation::CommitSeparation { review_id } = operation {
            return self.commit_identity_review(session, target, review_id, publish);
        }
        let requests = operation.requests(target)?;
        self.catalog
            .authorize(&session.actor, &requests)
            .map_err(policy_error)?;
        self.ensure_mounted(target.owner)?;
        let mut grants = vec![if operation.write_permission().is_some() {
            OwnerGrant::ManageRel(target.owner)
        } else {
            OwnerGrant::ViewRel(target.owner)
        }];
        if let Some(peer) = operation.peer() {
            self.ensure_mounted(peer.owner)?;
            grants.push(OwnerGrant::ViewRel(peer.owner));
            self.gateway.set_identity_runtime(self.runtime.as_ref())?;
        }

        match operation {
            GovernedManagementOperation::PrepareSeparation { pair, action } => {
                let (instance, authority) = self.identity_operator(session, grants)?;
                let prepared = authority
                    .bind(&instance)?
                    .prepare(pair.recording(target.owner), action)?;
                let review_id = Uuid::new_v4();
                let response =
                    serde_json::json!({"review_id": review_id, "preview": prepared.preview()});
                let review = Arc::new(IdentityReview {
                    session: session.clone(),
                    target,
                    requests: requests.clone(),
                    prepared,
                    instance,
                    authority,
                    expires: Instant::now() + REVIEW_LIFETIME,
                    committed: AtomicBool::new(false),
                });
                let mut reviews = self.identity_reviews.0.lock().map_err(|_| unavailable())?;
                reviews.retain(|_, review| review.live());
                let pending_for_session = reviews
                    .values()
                    .filter(|entry| {
                        !entry.committed.load(Ordering::Acquire)
                            && session.same_admission(&entry.session)
                    })
                    .count();
                if pending_for_session >= MAX_PENDING_REVIEWS_PER_SESSION {
                    return Err(unavailable());
                }
                if reviews.len() >= MAX_REVIEWS {
                    if let Some(evict) = reviews
                        .iter()
                        .filter(|(_, entry)| entry.committed.load(Ordering::Acquire))
                        .min_by_key(|(_, entry)| entry.expires)
                        .map(|(id, _)| *id)
                    {
                        reviews.remove(&evict);
                    } else {
                        return Err(unavailable());
                    }
                }
                self.publish(session, &requests, || {
                    reviews.insert(review_id, review);
                    publish(response)
                })
            }
            GovernedManagementOperation::RecoverSeparation {
                pair,
                action,
                action_id,
            } => {
                let (instance, authority) = self.identity_operator(session, grants)?;
                let recovered = authority
                    .bind(&instance)?
                    .recover(pair.recording(target.owner), action_id)?;
                let response = encode(recovered.filter(|receipt| matches_review(action, receipt)))?;
                self.publish(session, &requests, || publish(response))
            }
            operation => {
                let mut instance = self.instance(session, grants, None)?;
                if operation.write_permission().is_some() {
                    Arc::make_mut(&mut instance.inner).bind_processing_publication(
                        self.scoped_publication_fence(session, &requests),
                    );
                }
                let response = operation.run(&instance, target.owner)?;
                self.publish(session, &requests, || publish(response))
            }
        }
    }

    fn commit_identity_review<T>(
        &self,
        session: &GovernedPhySession,
        target: GovernedRelTarget,
        review_id: Uuid,
        publish: impl FnOnce(Value) -> T,
    ) -> Result<T, ProductError> {
        let review = self
            .identity_reviews
            .0
            .lock()
            .map_err(|_| unavailable())?
            .get(&review_id)
            .filter(|review| {
                review.live() && target == review.target && session.same_admission(&review.session)
            })
            .cloned()
            .ok_or_else(denied)?;
        self.catalog
            .authorize(&session.actor, &review.requests)
            .map_err(policy_error)?;
        let mut instance = review.instance.clone();
        Arc::make_mut(&mut instance.inner)
            .bind_processing_publication(self.scoped_publication_fence(session, &review.requests));
        let result = review.authority.bind(&instance)?.commit(&review.prepared)?;
        review.committed.store(true, Ordering::Release);
        let response = encode(result)?;
        self.publish(session, &review.requests, || publish(response))
    }

    fn identity_operator(
        &self,
        session: &GovernedPhySession,
        grants: Vec<OwnerGrant>,
    ) -> Result<(Instance, EntityReviewAuthority), ProductError> {
        let principal = format!(
            "governed:{}",
            Uuid::from_bytes(session.actor.member().as_bytes())
        );
        let token = Uuid::new_v4().to_string();
        let binding = HostCredentialBinding::new(&principal, &token, grants);
        let (admission, _, review) = TrustedHostAdmission::new([binding])
            .install_with_entity_review(&self.gateway, &[&principal])?;
        Ok((admission.authenticate_request(&token)?, review))
    }
}

impl IdentityReview {
    fn live(&self) -> bool {
        self.expires > Instant::now() && self.session.is_unexpired()
    }
}
