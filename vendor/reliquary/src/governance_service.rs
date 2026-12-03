//! Supported owner operations for a single trusted governing service profile.

use crate::governance_handoff::{denied, policy_error};
use crate::governance_keys::{KeyCustodyError, ProfileKeys};
use crate::{
    ConfiguredRuntime, CorrectMemoryRequest, CreateMemoryRequest, CreateRelationshipRequest,
    EgoPinId, EgoPinPatch, EgoPinPriority, EgoScope, EgoSummaryEdit, EntityRetirementRequest,
    Gateway, GovernedHostAdmission, GovernedPhySession, HermesCopiedEcho, HermesCopiedMessage,
    HermesCopiedSnapshot, HermesCopyScope, HermesCopySourceChange, HostCredentialBinding,
    HostHandoffChallenge, HostHandoffKey, InspectionCursor, InspectionCut, InspectionQuery,
    Instance, MemoryAssociationAction, MemoryAssociationRequest, MemoryRetirementRequest,
    NativeImportPlan, OwnerGrant, OwnerId, OwnerKind, ProductError, ProductErrorKind,
    RelationshipRetirementRequest, SignedHostHandoff, StandaloneOperation, TrustedHostAdmission,
};
use reliquary_governance::{
    AccessRequest, Permission, PhyOwnerId, PolicyCatalog, ProfileId, RelOwnerId, ScopeId,
};
use reliquary_owner_session::ProtectedOwner;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use uuid::Uuid;

mod backup;
mod context;
mod controls;
mod processing;
mod protocol;
mod prune;
mod recall;
mod standalone;
mod storage;

pub use controls::{GovernedEntityPair, GovernedManagementOperation};
pub use protocol::{
    GovernedClient, GovernedClientSession, GovernedContextId, GovernedContextOperation,
    GovernedDaemon,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct GovernedRelTarget {
    pub scope: ScopeId,
    pub owner: OwnerId,
}

impl GovernedRelTarget {
    pub(super) fn request(self, permission: Permission) -> AccessRequest {
        AccessRequest::Rel {
            scope: self.scope,
            owner: RelOwnerId::from_bytes(self.owner.as_bytes()),
            permission,
        }
    }
}

/// Frozen namespace of a copied conversation from a trusted host binding.
#[derive(Clone, Serialize, Deserialize)]
pub struct GovernedSourceIdentity {
    pub profile: String,
    pub principal: String,
}

/// Operations mediated by the service. Each variant fixes its required grants.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GovernedRelOperation {
    Info,
    Verify,
    RepairTail,
    Copy,
    Management(GovernedManagementOperation),
    Standalone(StandaloneOperation),
    Inspect {
        query: InspectionQuery,
        cursor: Option<InspectionCursor>,
        limit: usize,
    },
    CreateMemory(CreateMemoryRequest),
    PruneMemory {
        memory_ids: Vec<crate::MemoryId>,
    },

    Recall {
        query: String,
        turn: String,
        limit: usize,
    },
    SearchArchive {
        query: String,
        limit: usize,
        #[serde(default)]
        source_identity: Option<GovernedSourceIdentity>,
    },
    ReadEcho {
        source_identity: Option<GovernedSourceIdentity>,
        conversation: String,
        source_head: [u8; 32],
        start_message: String,
        end_message: String,
    },
    Capture {
        source_identity: Option<GovernedSourceIdentity>,
        conversation: String,
        source_revision: Option<String>,
        previous: Option<[u8; 32]>,
        messages: Vec<HermesCopiedMessage>,
        echo: Vec<HermesCopiedEcho>,
        verified_user_message: Option<String>,
    },
    ResumeCapture {
        import_id: String,
        source_identity: Option<GovernedSourceIdentity>,
    },
    WorkControls,
    ControlWork {
        request: crate::SourceProcessingRequest,
        source_identity: Option<GovernedSourceIdentity>,
    },
    ChangeSource {
        source_identity: Option<GovernedSourceIdentity>,
        conversation: String,
        preceding_head: [u8; 32],
        event_id: String,
        last_surviving_message: Option<String>,
        delete: bool,
    },
    ReadCopiedSource {
        source_identity: Option<GovernedSourceIdentity>,
        conversation: String,
        source_head: [u8; 32],
        start_message: String,
        end_message: String,
    },
    CorrectMemory {
        expected: InspectionCut,
        request: CorrectMemoryRequest,
    },
    RetireMemory {
        expected: InspectionCut,
        request_id: String,
        request: MemoryRetirementRequest,
    },
    Pins,
    Pin {
        text: String,
        priority: Option<EgoPinPriority>,
    },
    EditPin {
        pin: EgoPinId,
        patch: EgoPinPatch,
        expected_revision: u64,
    },
    DeletePin {
        pin: EgoPinId,
        expected_revision: u64,
    },
    Summary {
        revision: Option<u64>,
    },

    SummaryEdit {
        expected_revision: u64,
        edit: EgoSummaryEdit,
    },
    ChangeAssociation {
        expected: InspectionCut,
        request: MemoryAssociationRequest,
    },
    RetireEntity(EntityRetirementRequest),
    CreateRelationship(CreateRelationshipRequest),
    RetireRelationship(RelationshipRetirementRequest),
    Parents,
    EditParents {
        expected_generation: u64,
        parents: Vec<GovernedRelTarget>,
    },
    LiveStatus,
    WorkStatus,
    StopWork,
}

impl GovernedRelOperation {
    fn source_identity(&self) -> Option<Option<&GovernedSourceIdentity>> {
        match self {
            Self::Capture {
                source_identity, ..
            }
            | Self::ChangeSource {
                source_identity, ..
            }
            | Self::ReadCopiedSource {
                source_identity, ..
            }
            | Self::ReadEcho {
                source_identity, ..
            } => Some(source_identity.as_ref()),
            _ => None,
        }
    }

    fn permissions(&self) -> Vec<Permission> {
        use InspectionQuery::*;
        match self {
            Self::Info => vec![Permission::Browse],
            Self::Verify => vec![Permission::VerifyOwner],
            Self::RepairTail => vec![Permission::RepairOwner],
            Self::Copy => vec![Permission::CopyOwner],
            Self::Management(_) | Self::Standalone(_) => {
                unreachable!("operation has its own scoped preparation")
            }
            Self::Inspect { query, .. } => match query {
                Memory { .. } | MemoryHistory { .. } => vec![Permission::ReadMemory],
                Provenance { .. } => {
                    vec![
                        Permission::ReadMemory,
                        Permission::ReadArchive,
                        Permission::ReadEcho,
                    ]
                }
                Conversations | Branches { .. } | Transcript { .. } | SourceTurn { .. } => {
                    vec![Permission::ReadArchive]
                }
                _ => vec![Permission::Browse],
            },
            Self::CreateMemory(_) => vec![Permission::CreateMemory],
            Self::PruneMemory { .. } => vec![Permission::PruneMemory],

            Self::SearchArchive { .. } => vec![Permission::SearchArchive],
            Self::ReadEcho { .. } => vec![Permission::ReadEcho],
            Self::Recall { .. } => vec![Permission::Recall],
            Self::Capture { .. } => vec![Permission::CaptureTurn],
            Self::ResumeCapture { .. } => vec![Permission::AdmitWork],
            Self::WorkControls => vec![Permission::ViewWork],
            Self::ControlWork { request, .. } => vec![match request.action {
                crate::SourceProcessingAction::Pause => Permission::PauseWork,
                crate::SourceProcessingAction::Resume => Permission::ResumeWork,
                crate::SourceProcessingAction::Retry { .. } => Permission::RetryWork,
            }],
            Self::ChangeSource { delete: true, .. } => vec![Permission::WithdrawSource],
            Self::ChangeSource { .. } => vec![Permission::RewindSource],
            Self::ReadCopiedSource { .. } => vec![Permission::ReadArchive, Permission::ReadEcho],
            Self::CorrectMemory { .. } => vec![Permission::EditMemory],
            Self::RetireMemory { .. } => vec![Permission::TombstoneMemory],
            Self::Pins => vec![Permission::ReadPins],
            Self::Pin { .. } => vec![Permission::CreatePin],
            Self::EditPin { .. } => vec![Permission::EditPin],
            Self::DeletePin { .. } => vec![Permission::DeletePin],
            Self::Summary { .. } => vec![Permission::ReadSummary],

            Self::SummaryEdit { edit, .. } => vec![match edit {
                EgoSummaryEdit::Withdraw { .. } => Permission::RetireSummary,
                EgoSummaryEdit::LiftSuppression { .. } => Permission::EditSummary,
                EgoSummaryEdit::ReplacePoint { .. } => Permission::ReplaceSummary,
            }],
            Self::ChangeAssociation { request, .. } => vec![match request.action {
                MemoryAssociationAction::Link => Permission::AddAssociation,
                MemoryAssociationAction::Unlink => Permission::RemoveAssociation,
            }],
            Self::RetireEntity(_) => vec![Permission::RetireEntity],
            Self::CreateRelationship(_) => vec![Permission::CreateRelationship],
            Self::RetireRelationship(_) => vec![Permission::RetireRelationship],
            Self::Parents => vec![Permission::Browse],
            Self::EditParents { .. } => vec![Permission::EditParents],
            Self::LiveStatus => vec![Permission::ViewDiagnostics],
            Self::WorkStatus => vec![Permission::ViewWork],
            Self::StopWork => vec![Permission::StopWork],
        }
    }

    fn run(
        self,
        instance: &Instance,
        owner: OwnerId,
        profile: &str,
        phy: OwnerId,
    ) -> Result<Value, ProductError> {
        match self {
            Self::Standalone(_) => {
                unreachable!("standalone tools have their own scoped preparation")
            }
            Self::SearchArchive { .. } => {
                unreachable!("archive search has scoped runtime preparation")
            }
            Self::ReadEcho {
                source_identity: _,
                conversation,
                source_head,
                start_message,
                end_message,
            } => {
                let rows = instance.read_hermes_copy_source(
                    owner,
                    &copied_scope(profile, conversation)?,
                    source_head,
                    &start_message,
                    &end_message,
                )?;
                encode(rows.map(|rows| {
                    rows.into_iter()
                        .map(|row| serde_json::json!({"source": row.source, "echo": row.echo}))
                        .collect::<Vec<_>>()
                }))
            }
            Self::Recall { .. } => unreachable!("recall has its own scoped preparation"),
            Self::PruneMemory { .. } => {
                unreachable!("pruning stages a separate protected artifact")
            }
            Self::Copy => unreachable!("copy stages a separate protected artifact"),
            Self::Management(_) => unreachable!("management has its own scoped preparation"),
            Self::ResumeCapture { .. } => {
                unreachable!("receipt processing is routed before owner operations")
            }
            Self::WorkControls | Self::ControlWork { .. } => {
                unreachable!("source processing controls use the service dispatch lock")
            }
            Self::Capture {
                source_identity: _,
                conversation,
                source_revision,
                previous,
                messages,
                echo,
                verified_user_message,
            } => {
                let snapshot = HermesCopiedSnapshot {
                    scope: copied_scope(profile, conversation)?,
                    branch_id: None,
                    source_revision,
                    messages,
                };
                let mut plan = match previous {
                    Some(head) => NativeImportPlan::from_hermes_copy_extension_with_echo(
                        snapshot, head, echo,
                    )?,
                    None => NativeImportPlan::from_hermes_copy_with_echo(snapshot, echo)?,
                };
                if let Some(uid) = verified_user_message {
                    plan = plan.bind_hermes_live_source(phy, Some(uid))?;
                }
                encode(instance.stage_native_import(owner, plan)?)
            }
            Self::ChangeSource {
                source_identity: _,
                conversation,
                preceding_head,
                event_id,
                last_surviving_message,
                delete,
            } => {
                let change = if delete {
                    HermesCopySourceChange::Delete
                } else {
                    HermesCopySourceChange::Rewind {
                        last_surviving_message_uid: last_surviving_message,
                    }
                };
                encode(instance.apply_hermes_copy_source_change(
                    owner,
                    &copied_scope(profile, conversation)?,
                    preceding_head,
                    &event_id,
                    change,
                )?)
            }
            Self::ReadCopiedSource {
                source_identity: _,
                conversation,
                source_head,
                start_message,
                end_message,
            } => {
                let rows = instance.read_hermes_copy_source(
                    owner,
                    &copied_scope(profile, conversation)?,
                    source_head,
                    &start_message,
                    &end_message,
                )?;
                Ok(match rows {
                    Some(rows) => Value::Array(
                        rows.into_iter()
                            .map(|row| {
                                serde_json::json!({
                                    "source": row.source,
                                    "archive": {
                                        "node_id": row.archive.node_id,
                                        "role": row.archive.role,
                                        "principal_id": row.archive.principal_id,
                                        "timestamp_ns": row.archive.timestamp_ns,
                                        "content": row.archive.content,
                                    },
                                    "echo": row.echo,
                                })
                            })
                            .collect(),
                    ),
                    None => Value::Null,
                })
            }
            Self::CorrectMemory { expected, request } => encode(
                instance
                    .workspace_management(owner)?
                    .correct_memory_at_cut(expected, request)?,
            ),
            Self::RetireMemory {
                expected,
                request_id,
                request,
            } => encode(instance.workspace_management(owner)?.retire_memory_at_cut(
                expected,
                &request_id,
                request,
            )?),
            Self::Pins => encode(instance.ego_pins(EgoScope::Rel(owner))?),
            Self::Pin { text, priority } => {
                encode(instance.pin_anchor(EgoScope::Rel(owner), text, priority)?)
            }
            Self::EditPin {
                pin,
                patch,
                expected_revision,
            } => encode(instance.modify_anchor(
                EgoScope::Rel(owner),
                pin,
                expected_revision,
                patch,
            )?),
            Self::DeletePin {
                pin,
                expected_revision,
            } => encode(instance.delete_anchor(EgoScope::Rel(owner), pin, expected_revision)?),
            Self::Summary { revision } => {
                encode(instance.inspect_ego_rel_summary(phy, owner, revision)?)
            }
            Self::SummaryEdit {
                expected_revision,
                edit,
            } => encode(instance.edit_ego_rel_summary(phy, owner, expected_revision, edit)?),
            Self::ChangeAssociation { expected, request } => encode(
                instance
                    .workspace_management(owner)?
                    .change_memory_association(expected, request)?,
            ),
            Self::RetireEntity(request) => encode(
                instance
                    .workspace_management(owner)?
                    .retire_entity(request)?,
            ),
            Self::CreateRelationship(request) => encode(
                instance
                    .workspace_management(owner)?
                    .create_relationship(request)?,
            ),
            Self::RetireRelationship(request) => encode(
                instance
                    .workspace_management(owner)?
                    .retire_relationship(request)?,
            ),
            Self::Parents => encode(instance.workspace_management(owner)?.rel_dependencies()?),
            Self::EditParents {
                expected_generation,
                parents,
            } => {
                let owners = parents
                    .into_iter()
                    .map(|parent| parent.owner)
                    .collect::<Vec<_>>();
                encode(
                    instance
                        .workspace_management(owner)?
                        .replace_rel_dependencies(expected_generation, &owners)?,
                )
            }
            Self::LiveStatus => encode(instance.live_status(owner, OwnerKind::Rel)?),
            Self::WorkStatus | Self::StopWork => {
                unreachable!("work controls use the service job registry")
            }

            Self::Info => encode(instance.rel_info(owner)?),
            Self::Verify | Self::RepairTail => {
                unreachable!("verification manages the protected file lease")
            }
            Self::Inspect {
                query,
                cursor,
                limit,
            } => encode(instance.inspect_owner(
                owner,
                OwnerKind::Rel,
                &query,
                cursor.as_ref(),
                limit,
            )?),
            Self::CreateMemory(request) => encode(
                instance
                    .workspace_management(owner)?
                    .create_memory_with_request(request)?,
            ),
        }
    }
}

/// The trusted service keeps custody of the mounted REL, credentials and
/// private paths. Only a session issued by this service authorizes a request.
pub struct GovernedService {
    host: GovernedHostAdmission,
    catalog: PolicyCatalog,
    keys: ProfileKeys,
    gateway: Gateway,
    directory: PathBuf,
    writes: Arc<Mutex<()>>,
    processing: processing::ProcessingJobs,
    identity_reviews: controls::IdentityReviews,
    runtime: Option<ConfiguredRuntime>,
    _lease: fs::File,
}

impl GovernedService {
    /// Open a profile using service-account-only paths and its configured host
    /// handoff key. Client requests never select the policy or key directory.
    pub fn open(
        catalog_path: impl AsRef<Path>,
        directory: impl AsRef<Path>,
        profile: ProfileId,
        handoff_key: HostHandoffKey,
    ) -> Result<Self, ProductError> {
        let directory = directory.as_ref().canonicalize().map_err(io_error)?;
        let catalog = PolicyCatalog::open(catalog_path, profile).map_err(policy_error)?;
        let keys = ProfileKeys::open(&directory, profile.as_bytes()).map_err(custody_error)?;
        Self::with_keys(directory, catalog, keys, handoff_key)
    }

    /// Open a disposable test profile with isolated in-process key custody.
    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn open_fixture(
        catalog_path: impl AsRef<Path>,
        directory: impl AsRef<Path>,
        profile: ProfileId,
        handoff_key: HostHandoffKey,
    ) -> Result<Self, ProductError> {
        use crate::governance_keys::{RecoverySecret, TestKeyStore};
        let directory = directory.as_ref().canonicalize().map_err(io_error)?;
        let catalog = PolicyCatalog::open(catalog_path, profile).map_err(policy_error)?;
        let keys = ProfileKeys::with_store(
            &directory,
            profile.as_bytes(),
            std::sync::Arc::new(TestKeyStore::default()),
        )
        .map_err(custody_error)?;
        let secret = RecoverySecret::generate().map_err(custody_error)?;
        keys.provision(&secret).map_err(custody_error)?;
        Self::with_keys(directory, catalog, keys, handoff_key)
    }

    fn with_keys(
        directory: PathBuf,
        catalog: PolicyCatalog,
        keys: ProfileKeys,
        handoff_key: HostHandoffKey,
    ) -> Result<Self, ProductError> {
        let lease = storage::lock_service_directory(&directory)?;
        fs::create_dir_all(directory.join("owners")).map_err(io_error)?;
        fs::create_dir_all(directory.join("custody")).map_err(io_error)?;
        Ok(Self {
            host: GovernedHostAdmission::with_catalog(catalog.clone(), handoff_key),
            catalog,
            keys,
            gateway: Gateway::new(),
            directory,
            writes: Arc::new(Mutex::new(())),
            processing: processing::ProcessingJobs::default(),
            identity_reviews: controls::IdentityReviews::default(),
            runtime: None,
            _lease: lease,
        })
    }

    /// Connect the service's own configured retrieval runtime.
    pub fn with_runtime(mut self, runtime: ConfiguredRuntime) -> Self {
        self.runtime = Some(runtime);
        self
    }

    /// A trusted launcher registers the existing PHY file under its stable ID.
    /// Its per-operation leases permit the same PHY to serve another profile.
    pub fn mount_phylactery(
        &self,
        owner: OwnerId,
        path: impl AsRef<Path>,
    ) -> Result<(), ProductError> {
        self.gateway
            .mount_shared_phylactery_path(path, true, Some(owner))?;
        Ok(())
    }

    pub fn profile(&self) -> ProfileId {
        self.catalog.profile()
    }

    pub fn begin_host_handoff(&self) -> Result<HostHandoffChallenge, ProductError> {
        self.host.begin()
    }

    pub fn exchange_host_handoff(
        &self,
        proof: SignedHostHandoff,
    ) -> Result<GovernedPhySession, ProductError> {
        self.host.exchange(proof)
    }

    /// Called only after the configured companion has verified the provider.
    pub(crate) fn admit_standalone(
        &self,
        identity: &reliquary_governance::VerifiedIdentity,
    ) -> Result<GovernedPhySession, ProductError> {
        self.host.admit_standalone(identity)
    }

    fn check_session(&self, session: &GovernedPhySession) -> Result<(), ProductError> {
        if !self.host.owns(session) {
            return Err(denied());
        }
        session.current_revision()?;
        Ok(())
    }

    /// Queue a result synchronously while the policy still permits it. For a
    /// mutation, the short owner write and its result share the policy fence.
    /// The publication callback must neither defer delivery nor reenter this
    /// service. Transport callbacks should enqueue onto a bounded outbox.
    pub fn operate_rel<T>(
        &self,
        session: &GovernedPhySession,
        target: GovernedRelTarget,
        operation: GovernedRelOperation,
        publish: impl FnOnce(Value) -> T,
    ) -> Result<T, ProductError> {
        self.check_session(session)?;

        if let GovernedRelOperation::Standalone(operation) = operation {
            return self.operate_standalone(session, target, operation, publish);
        }
        if let GovernedRelOperation::Management(operation) = operation {
            return self.operate_management(session, target, operation, publish);
        }
        if let GovernedRelOperation::Recall { query, turn, limit } = operation {
            return self.recall(session, target, &query, &turn, limit, publish);
        }
        if let GovernedRelOperation::PruneMemory { memory_ids } = operation {
            return self.prune_registered(session, target, &memory_ids, publish);
        }
        if let GovernedRelOperation::SearchArchive {
            query,
            limit,
            source_identity,
        } = operation
        {
            return self.search_archive(
                session,
                target,
                &query,
                limit,
                source_identity.as_ref(),
                publish,
            );
        }
        if let GovernedRelOperation::ResumeCapture {
            import_id,
            source_identity,
        } = operation
        {
            return self.resume_capture(
                session,
                target,
                &import_id,
                source_identity.as_ref(),
                publish,
            );
        }
        if matches!(operation, GovernedRelOperation::WorkControls) {
            return self.work_controls(session, target, publish);
        }
        if let GovernedRelOperation::ControlWork {
            request,
            source_identity,
        } = operation
        {
            return self.control_work(session, target, request, source_identity.as_ref(), publish);
        }
        if matches!(operation, GovernedRelOperation::Verify) {
            return self.verify_registered(session, target, publish);
        }
        if matches!(operation, GovernedRelOperation::RepairTail) {
            return self.repair_registered(session, target, publish);
        }
        if matches!(operation, GovernedRelOperation::Copy) {
            return self.copy_registered(session, target, publish);
        }
        if matches!(
            operation,
            GovernedRelOperation::WorkStatus | GovernedRelOperation::StopWork
        ) {
            let stop = matches!(operation, GovernedRelOperation::StopWork);
            return self.work_status(session, target, stop, publish);
        }
        use GovernedRelOperation::*;
        let source = operation.source_identity();
        let legacy = source.flatten();
        let source_profile = legacy
            .map(|id| id.profile.clone())
            .unwrap_or_else(|| self.profile().to_string());
        let source_principal = source.map(|identity| {
            identity
                .map(|id| id.principal.clone())
                .unwrap_or_else(|| format!("governed:{source_profile}"))
        });
        let capture = matches!(operation, Capture { .. });
        let host_write = capture || matches!(operation, ChangeSource { .. });
        if (host_write || legacy.is_some()) && session.host_login.is_none() {
            return Err(denied());
        }
        let write = host_write
            || matches!(
                operation,
                CreateMemory(_)
                    | CorrectMemory { .. }
                    | RetireMemory { .. }
                    | Pin { .. }
                    | EditPin { .. }
                    | DeletePin { .. }
                    | SummaryEdit { .. }
                    | ChangeAssociation { .. }
                    | RetireEntity(_)
                    | CreateRelationship(_)
                    | RetireRelationship(_)
                    | EditParents { .. }
            );
        let mut requests = operation
            .permissions()
            .into_iter()
            .map(|permission| target.request(permission))
            .collect::<Vec<_>>();
        let mut grants = Vec::new();
        if matches!(
            &operation,
            Capture {
                verified_user_message: Some(_),
                ..
            }
        ) {
            requests.push(phy_request(session, Permission::OperatePhy));
            grants.push(OwnerGrant::OperatePhylactery(session.phy()));
        }
        if matches!(operation, Summary { .. }) {
            requests.push(phy_request(session, Permission::ReadPhy));
            grants.push(OwnerGrant::ViewPhylactery(session.phy()));
        }
        if matches!(operation, SummaryEdit { .. }) {
            requests.push(phy_request(session, Permission::OperatePhy));
            grants.push(OwnerGrant::OperatePhylactery(session.phy()));
        }
        if let EditParents { parents, .. } = &operation {
            for parent in parents {
                requests.push(parent.request(Permission::Browse));
                grants.push(OwnerGrant::ViewRel(parent.owner));
            }
        }
        self.catalog
            .authorize(&session.actor, &requests)
            .map_err(policy_error)?;
        self.ensure_mounted(target.owner)?;
        if let EditParents { parents, .. } = &operation {
            for parent in parents {
                self.ensure_mounted(parent.owner)?;
            }
        }
        grants.push(if host_write || matches!(operation, LiveStatus) {
            OwnerGrant::OperateRel(target.owner)
        } else if write {
            OwnerGrant::ManageRel(target.owner)
        } else {
            OwnerGrant::ViewRel(target.owner)
        });
        let instance = self.instance(session, grants, source_principal.as_deref())?;
        let run = || operation.run(&instance, target.owner, &source_profile, session.phy());
        if write {
            let mut accepted = None;
            let result = {
                let _writes = self.writes.lock().map_err(|_| unavailable())?;
                self.publish(session, &requests, || {
                    run().map(|value| {
                        if capture && value["already_completed"].as_bool() == Some(false) {
                            accepted = value["import_id"].as_str().map(str::to_owned);
                        }
                        publish(value)
                    })
                })??
            };
            if let (Some(import_id), Some(principal)) = (accepted, source_principal.as_deref()) {
                self.process_accepted_capture(
                    session,
                    target,
                    &import_id,
                    &source_profile,
                    principal,
                );
            }
            Ok(result)
        } else {
            let value = run()?;
            self.publish(session, &requests, || publish(value))
        }
    }

    fn publish<T>(
        &self,
        session: &GovernedPhySession,
        requests: &[AccessRequest],
        publish: impl FnOnce() -> T,
    ) -> Result<T, ProductError> {
        self.catalog
            .with_authorized_publication(&session.actor, requests, |_| {
                if session.is_unexpired() {
                    Ok(publish())
                } else {
                    Err(crate::governance_handoff::revoked())
                }
            })
            .map_err(policy_error)?
    }

    fn instance(
        &self,
        session: &GovernedPhySession,
        grants: impl IntoIterator<Item = OwnerGrant>,
        source_principal: Option<&str>,
    ) -> Result<Instance, ProductError> {
        let principal = source_principal.map(str::to_owned).unwrap_or_else(|| {
            format!(
                "governed:{}",
                Uuid::from_bytes(session.actor.member().as_bytes())
            )
        });
        self.instance_with_principal(&principal, grants)
    }

    fn instance_with_principal(
        &self,
        principal: &str,
        grants: impl IntoIterator<Item = OwnerGrant>,
    ) -> Result<Instance, ProductError> {
        let token = Uuid::new_v4().to_string();
        let binding = HostCredentialBinding::new(principal, &token, grants);
        let (adapter, _) = TrustedHostAdmission::new([binding]).install(&self.gateway)?;
        adapter.authenticate_request(&token)
    }

    fn owner_path(&self, owner: OwnerId) -> PathBuf {
        self.directory.join("owners").join(format!("{owner}.rel"))
    }

    fn ensure_mounted(&self, owner: OwnerId) -> Result<(), ProductError> {
        if self
            .gateway
            .record(owner)
            .is_ok_and(|(_, kind, mounted)| kind == OwnerKind::Rel && mounted)
        {
            return Ok(());
        }
        self.mount_registered(owner)
    }
}

fn copied_scope(profile: &str, conversation: String) -> Result<HermesCopyScope, ProductError> {
    Ok(HermesCopyScope::new(profile.into(), conversation)?)
}

fn phy_request(session: &GovernedPhySession, permission: Permission) -> AccessRequest {
    AccessRequest::Phy {
        owner: PhyOwnerId::from_bytes(session.phy().as_bytes()),
        permission,
    }
}

fn encode(value: impl Serialize) -> Result<Value, ProductError> {
    serde_json::to_value(value).map_err(|_| unavailable())
}

fn custody_error(error: KeyCustodyError) -> ProductError {
    ProductError::new(ProductErrorKind::Unavailable, error.to_string())
}

fn io_error(error: io::Error) -> ProductError {
    ProductError::new(
        ProductErrorKind::Io,
        format!("governed storage I/O failed ({})", error.kind()),
    )
}

fn locked() -> ProductError {
    ProductError::new(ProductErrorKind::Unavailable, "governed REL is locked")
}

fn unavailable() -> ProductError {
    ProductError::new(
        ProductErrorKind::Unavailable,
        "governing service is unavailable",
    )
}

#[cfg(test)]
mod tests;
