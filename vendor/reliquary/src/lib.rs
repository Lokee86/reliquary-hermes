//! Supported 2.1 product API for Reliquary owners and trusted hosts.
//!
//! The public boundary deliberately exposes opaque owner handles and immutable
//! snapshots. Mutable containers and semantic stores remain internal.

mod configuration;
mod configured_runtime;
mod error;
mod governance_handoff;
mod governance_ipc;
mod governance_keys;
mod governance_oauth;
mod governance_service;
mod host;
mod maintenance;
mod management;
mod native_import;
mod owner;
mod processing;
mod processing_control;
mod retrieval;
mod standalone;

pub use configuration::*;
pub use reliquary_switchboard::{
    GeneralTool, HostedEmbeddingSettings, HostedModelRoute, HostedSwitchboardConfig,
    ResolvedDecisionRoute, ResolvedEmbeddingRoute,
};

pub use configured_runtime::{
    CompatibilityProbeReference, CompatibilityProfile, ConfiguredDecisionEndpoint,
    ConfiguredRuntime, DecisionEndpoint, DecisionEndpointError, EmbeddingEndpoint,
    EmbeddingEndpointError, EmbeddingMode, GeneralEndpoint, GeneralEndpointError,
    HostedEmbeddingInputSemantics, HostedInferenceIdentity, RuntimeEndpointFailure,
    SwitchboardEmbeddingMode, VectorNormalization,
};
pub use error::{ProductError, ProductErrorKind};
pub use governance_handoff::{
    GovernedHostAdmission, GovernedPhySession, HostHandoffChallenge, HostHandoffKey,
    SignedHostHandoff,
};
pub use governance_ipc::{GovernanceIpcEndpoint, GovernanceIpcError};
pub use governance_oauth::{
    CompanionOAuthCallback, CompanionOAuthError, CompanionOAuthLoopback, CompanionOAuthStart,
};
pub use governance_service::{
    GovernedClient, GovernedClientSession, GovernedContextId, GovernedContextOperation,
    GovernedDaemon, GovernedEntityPair, GovernedManagementOperation, GovernedRelOperation,
    GovernedRelTarget, GovernedService, GovernedSourceIdentity,
};
pub use host::{
    ConversationQueue, EntityReviewAuthority, EntityReviewSession, Gateway, HostAdmissionAdapter,
    HostAdmissionControl, HostCredentialBinding, Instance, OwnerGrant, PhyPerceptionWorker,
    TrustedHostAdmission,
};
pub use host::{context::*, ego::*, external_source::*, project_source::*};
pub use maintenance::*;
pub use management::*;
pub use native_import::*;
pub use owner::{
    OwnerId, OwnerInfo, OwnerKind, OwnerScope, Phylactery, ProtectedRelInfo, Rel, RelRead,
};
pub use processing::{
    FreshnessLifecycleState, FreshnessTransition, ImportStage, InsomniaProgress,
    LiveProcessingSelection, LiveStageProgress, MAX_PROCESS_EPISODES, OwnerProcessingJob,
    ProcessOptions, ProcessingReport, ProcessingState, StageProgress, StageState, VectorCoverage,
};
pub use processing_control::{
    ImportRetryTarget, SourceProcessingAction, SourceProcessingControlStatus,
    SourceProcessingControls, SourceProcessingDisposition, SourceProcessingOutcome,
    SourceProcessingProgress, SourceProcessingReceipt, SourceProcessingRequest,
};
pub use reliquary_governance::{ProfileId as GovernanceProfileId, ScopeId as GovernanceScopeId};
#[cfg(feature = "test-support")]
#[doc(hidden)]
pub use reliquary_switchboard::test_support;
pub use retrieval::*;
pub use standalone::{StandaloneOperation, StandalonePinAdjustment, StandaloneScope};

pub use reliquary_application::{
    ConversationInspection, MAX_MANAGEMENT_PAGE_BYTES, MAX_MANAGEMENT_PAGE_ITEMS, ManagedBranch,
    ManagementPage, ManagementVersions, MemoryProvenance, MemoryStatistics, MemorySummary,
    RelManagementHealth, SemanticOwnerStatistics, TranscriptTurn,
};
pub use reliquary_archive::{
    EpisodeBoundary, EpisodeId, FragmentPassage, HERMES_COPIED_SOURCE_FORMAT,
};
pub use reliquary_memory_core::{MemoryId, PayloadState};
pub use reliquary_retrieval::{TemporalBasis, TemporalEvidence, TemporalFilter};
pub use reliquary_runtime_gateway::diagnostics;
pub use reliquary_runtime_gateway::{
    ArchiveReceipt, CapabilityRouter, ConversationSubmissionId, DurableGeneration,
    DurableGenerationCheckpoint, DurableGenerationPhase, DurableHostOperation,
    DurableHostOperationPhase, EnqueueOutcome, FinalizeCapture, GenerationReplay,
    GenerationStreamDelivery, GenerationStreamEvent, GenerationStreamPayload,
    GenerationStreamSnapshot, GenerationStreamSubscription, HandoffReceipt, HostCancelOutcome,
    HostCapabilityContract, HostCapabilityState, HostConnection, HostDispatchOutcome,
    HostExecutionMode, HostOperation, HostOperationStatus, HostQueueGuarantees,
    HostReconcileStatus, MemoryDeliveryOperation, MemoryDeliveryReceipt, MemoryDeliveryStatus,
    QueueError, QueueState, QueuedSubmission, RuntimeCapability, SubmissionId, SubmissionStatus,
    TrustedHostAdapter,
};
pub use reliquary_runtime_gateway::{
    LiveCounts, LiveRoute, LiveStage, LiveState, LiveStatusItem, LiveStatusSnapshot,
    LiveWaitReason, LiveWorkflow,
};
