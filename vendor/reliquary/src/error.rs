use crate::{
    ExternalSourceError,
    diagnostics::{DiagnosticCode, DiagnosticDetail},
};
use reliquary_owner_session::{OwnerFailureKind, OwnerSessionError};
use reliquary_runtime_gateway::GatewayError;
use serde::Serialize;
use std::{fmt, io, time::Instant};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProductErrorKind {
    WrongFormat,
    Admission,
    Unauthorized,
    Revoked,
    Unavailable,
    Unsupported,
    Stale,
    Conflict,
    WriterUnavailable,
    PublicationCollision,
    Io,
    Verification,
    InvalidInput,
    TemporalQueryRequired,
}

#[derive(Debug)]
pub struct ProductError {
    kind: ProductErrorKind,
    message: String,
    diagnostic: Option<DiagnosticDetail>,
}

impl ProductError {
    pub fn new(kind: ProductErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            diagnostic: None,
        }
    }
    pub fn kind(&self) -> ProductErrorKind {
        self.kind
    }
    pub fn message(&self) -> &str {
        &self.message
    }
    /// Content-free diagnostic detail for covered runtime failures.
    pub fn diagnostic(&self) -> Option<&DiagnosticDetail> {
        self.diagnostic.as_ref()
    }

    pub(crate) fn with_diagnostic(mut self, diagnostic: DiagnosticDetail) -> Self {
        self.diagnostic = Some(diagnostic);
        self
    }

    /// Return the recorded diagnostic or project a safe summary from the kind.
    /// A fallback uses the current operation reference if one is bound.
    pub fn safe_diagnostic(&self) -> DiagnosticDetail {
        self.diagnostic.unwrap_or_else(|| self.kind.diagnostic())
    }

    pub(crate) fn diagnosed(mut self) -> Self {
        self.diagnostic = Some(self.safe_diagnostic());
        self
    }

    pub(crate) fn invalid(message: impl Into<String>) -> Self {
        Self::new(ProductErrorKind::InvalidInput, message)
    }
}

pub(crate) fn observe<T>(
    operation: &'static str,
    phase: &'static str,
    run: impl FnOnce() -> Result<T, ProductError>,
) -> Result<T, ProductError> {
    use crate::diagnostics::{self, OperationReference, with_operation_reference};
    with_operation_reference(OperationReference::current_or_new(), || {
        let started = Instant::now();
        match run() {
            Ok(value) => {
                diagnostics::report_completed(operation, phase, started.elapsed());
                Ok(value)
            }
            Err(error) => Err(report_failure(operation, phase, error, started)),
        }
    })
}

pub(crate) fn report_failure(
    operation: &'static str,
    phase: &'static str,
    error: ProductError,
    started: Instant,
) -> ProductError {
    let error = error.diagnosed();
    crate::diagnostics::report_failed_attempt(
        operation,
        phase,
        &error.safe_diagnostic(),
        started.elapsed(),
    );
    error
}

impl fmt::Display for ProductError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for ProductError {}

impl ProductErrorKind {
    fn diagnostic(self) -> DiagnosticDetail {
        let code = match self {
            Self::WrongFormat => DiagnosticCode::WrongFormat,
            Self::Admission => DiagnosticCode::OwnerAdmission,
            Self::Unauthorized => DiagnosticCode::AuthorizationDenied,
            Self::Revoked => DiagnosticCode::AuthorizationRevoked,
            Self::Unavailable => DiagnosticCode::HostUnavailable,
            Self::Unsupported => DiagnosticCode::Unsupported,
            Self::Stale => DiagnosticCode::StaleCut,
            Self::Conflict => DiagnosticCode::Conflict,
            Self::WriterUnavailable => DiagnosticCode::WriterUnavailable,
            Self::PublicationCollision => DiagnosticCode::PublicationCollision,
            Self::Io => DiagnosticCode::Io,
            Self::Verification => DiagnosticCode::Verification,
            Self::InvalidInput => DiagnosticCode::InvalidInput,
            Self::TemporalQueryRequired => DiagnosticCode::TemporalQueryRequired,
        };
        DiagnosticDetail::new(code)
    }
}

fn owner_kind(error: &OwnerSessionError) -> ProductErrorKind {
    match error {
        OwnerSessionError::ManagementStale => return ProductErrorKind::Stale,
        OwnerSessionError::ManagementEvidence => return ProductErrorKind::InvalidInput,
        OwnerSessionError::ManagementConflict => return ProductErrorKind::Conflict,
        _ => {}
    }
    match error.failure_kind() {
        OwnerFailureKind::UnsupportedFormat | OwnerFailureKind::WrongFileKind => {
            ProductErrorKind::WrongFormat
        }
        OwnerFailureKind::Admission => ProductErrorKind::Admission,
        OwnerFailureKind::ProtectionRequired => ProductErrorKind::Unauthorized,
        OwnerFailureKind::WriterConflict => ProductErrorKind::WriterUnavailable,
        OwnerFailureKind::Io => ProductErrorKind::Io,
        OwnerFailureKind::Corruption => ProductErrorKind::Verification,
    }
}

impl From<OwnerSessionError> for ProductError {
    fn from(error: OwnerSessionError) -> Self {
        let kind = owner_kind(&error);
        Self::new(kind, error.to_string()).with_diagnostic(kind.diagnostic())
    }
}

pub(crate) fn management_error(error: reliquary_application::ManagementError) -> ProductError {
    use reliquary_application::ManagementError::*;
    let kind = match &error {
        InvalidPage | PageBytesExceeded | InvalidInput(_) => ProductErrorKind::InvalidInput,
        NotFound | Terminal | Unavailable(_) => ProductErrorKind::Unavailable,
        Stale => ProductErrorKind::Stale,
        Unsupported => ProductErrorKind::Unsupported,
        Conflict => ProductErrorKind::Conflict,
        Owner(_) => ProductErrorKind::Verification,
    };
    ProductError::new(kind, error.to_string()).with_diagnostic(kind.diagnostic())
}

fn queue_kind(error: &reliquary_runtime_gateway::QueueError) -> ProductErrorKind {
    use reliquary_runtime_gateway::QueueError::*;
    match error {
        Io(_) => ProductErrorKind::Io,
        InvalidIdentifier(_) | InvalidReplayCursor | InvalidReplayBound => {
            ProductErrorKind::InvalidInput
        }
        StaleRevision { .. } => ProductErrorKind::Stale,
        DuplicatePayloadConflict
        | InvalidState
        | ArchiveIdentityConflict
        | HostOperationConflict => ProductErrorKind::Conflict,
        MissingSubmission | JournalFull => ProductErrorKind::Unavailable,
        UnsupportedDurability => ProductErrorKind::Unsupported,
        OwnerMismatch | Corrupt(_) | SequenceOverflow | RecoveryRequired | Serialization(_) => {
            ProductErrorKind::Verification
        }
    }
}

impl From<GatewayError> for ProductError {
    fn from(error: GatewayError) -> Self {
        let kind = match &error {
            GatewayError::Management(error) => {
                use reliquary_application::ManagementError::*;
                match error {
                    InvalidPage | PageBytesExceeded | InvalidInput(_) => {
                        ProductErrorKind::InvalidInput
                    }
                    NotFound | Terminal | Unavailable(_) => ProductErrorKind::Unavailable,
                    Stale => ProductErrorKind::Stale,
                    Unsupported => ProductErrorKind::Unsupported,
                    Conflict => ProductErrorKind::Conflict,
                    Owner(_) => ProductErrorKind::Verification,
                }
            }
            GatewayError::OwnerSession(inner) => owner_kind(inner),
            GatewayError::ConversationQueue(inner) => queue_kind(inner),
            GatewayError::UnauthorizedRel { .. }
            | GatewayError::UnauthorizedPhy { .. }
            | GatewayError::UnauthorizedQueueSubmission { .. } => ProductErrorKind::Unauthorized,
            GatewayError::CredentialRevoked => ProductErrorKind::Revoked,
            GatewayError::WrongOwnerKind(_) => ProductErrorKind::WrongFormat,
            GatewayError::AdmissionOwnerMismatch { .. } => ProductErrorKind::Admission,
            GatewayError::DuplicateOwner(_)
            | GatewayError::NativeImportConflict
            | GatewayError::HostStatusUnknown => ProductErrorKind::Conflict,
            GatewayError::WriterUnavailable => ProductErrorKind::WriterUnavailable,
            GatewayError::StaleRetrieval | GatewayError::StaleRelContext => ProductErrorKind::Stale,
            GatewayError::ContextDependencyBounds(_) => ProductErrorKind::InvalidInput,
            GatewayError::RelDependencyCycle => ProductErrorKind::Conflict,
            GatewayError::RelDependencyUnresolved => ProductErrorKind::Unavailable,
            GatewayError::ExternalSource(error) => match error {
                ExternalSourceError::Unauthorized => ProductErrorKind::Unauthorized,
                ExternalSourceError::StaleEvidence => ProductErrorKind::Stale,
                ExternalSourceError::Conflict => ProductErrorKind::Conflict,
                ExternalSourceError::InvalidContract | ExternalSourceError::Bounds => {
                    ProductErrorKind::InvalidInput
                }
                ExternalSourceError::TemporalDecisionInvalidOutput => {
                    ProductErrorKind::Verification
                }
                ExternalSourceError::Unavailable
                | ExternalSourceError::RebuildRequired
                | ExternalSourceError::Storage
                | ExternalSourceError::TemporalDecisionUnavailable
                | ExternalSourceError::TemporalDecisionBackpressure { .. } => {
                    ProductErrorKind::Unavailable
                }
            },
            GatewayError::UnknownOwner(_)
            | GatewayError::RetrievalUnavailable(_)
            | GatewayError::PerceptionInference { .. }
            | GatewayError::RegistryPoisoned
            | GatewayError::HostAdapter(_) => ProductErrorKind::Unavailable,
            GatewayError::UnsupportedHostCapability(_)
            | GatewayError::IncompleteHostContract(_) => ProductErrorKind::Unsupported,
            GatewayError::InvalidPrincipal
            | GatewayError::InvalidCredential
            | GatewayError::DuplicateCredential
            | GatewayError::InvalidGenerationSubscription
            | GatewayError::InvalidHandoffReceipt
            | GatewayError::InvalidPreparedRetrieval => ProductErrorKind::InvalidInput,
            GatewayError::Retrieval(_)
            | GatewayError::RoutedMemory(_)
            | GatewayError::ProjectSource(_) => ProductErrorKind::Verification,
        };
        let diagnostic = match &error {
            GatewayError::PerceptionInference { failure, .. } => {
                DiagnosticDetail::inference(*failure)
            }
            GatewayError::HostStatusUnknown => {
                DiagnosticDetail::new(DiagnosticCode::DeliveryUnconfirmed)
            }
            GatewayError::ExternalSource(ExternalSourceError::TemporalDecisionBackpressure {
                retry_after_ns,
            }) => DiagnosticDetail::inference(
                reliquary_switchboard::RuntimeEndpointFailure::Backpressure {
                    retry_after: retry_after_ns.map(std::time::Duration::from_nanos),
                },
            ),
            _ => kind.diagnostic(),
        };
        Self::new(kind, error.to_string()).with_diagnostic(diagnostic)
    }
}

impl From<io::Error> for ProductError {
    fn from(error: io::Error) -> Self {
        Self::new(ProductErrorKind::Io, error.to_string())
            .with_diagnostic(ProductErrorKind::Io.diagnostic())
    }
}
