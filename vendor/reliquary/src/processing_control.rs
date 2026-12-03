use crate::{
    Instance, OwnerGrant, OwnerId, OwnerProcessingJob, ProductError, ProductErrorKind,
    diagnostics::{self, DiagnosticDetail, OperationReference},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::Instant,
};

pub use reliquary_owner_session::ImportRetryTarget;

const JOURNAL_VERSION: u8 = 1;
const MAX_RECEIPTS: usize = 32;
const MAX_TARGETS: usize = 32;
const MAX_JOURNAL_BYTES: u64 = 256 * 1024;
const OPERATION: &str = "source_processing_control";

#[cfg(test)]
mod tests;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SourceProcessingRequest {
    pub request_id: String,
    pub expected_revision: u64,
    pub action: SourceProcessingAction,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SourceProcessingAction {
    Pause,
    Resume,
    Retry { target: ImportRetryTarget },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceProcessingDisposition {
    Enabled,
    Pausing,
    Paused,
    Held,
}

#[derive(Clone, Debug, Serialize)]
pub struct SourceProcessingControlStatus {
    pub revision: u64,
    pub disposition: SourceProcessingDisposition,
    pub can_pause: bool,
    pub can_resume: bool,
    pub retry_targets: Vec<ImportRetryTarget>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<SourceProcessingProgress>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnostic: Option<DiagnosticDetail>,
}

/// Durable work counts for the open import on the selected REL.
#[derive(Clone, Debug, Serialize)]
pub struct SourceProcessingProgress {
    pub pending: usize,
    pub processing: usize,
    pub retrying: usize,
    pub held: usize,
    pub failed: usize,
    pub complete: usize,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceProcessingOutcome {
    PauseAccepted,
    Resumed,
    Requeued,
    Stale,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SourceProcessingReceipt {
    pub request_id: String,
    pub revision: u64,
    pub outcome: SourceProcessingOutcome,
    pub operation_ref: OperationReference,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<ImportRetryTarget>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    version: u8,
    profile: String,
    principal: String,
    owner: OwnerId,
    history: [u8; 32],
    revision: u64,
    paused: bool,
    receipts: VecDeque<Completed>,
    pending: Option<Pending>,
}

#[derive(Deserialize, Serialize)]
struct Completed {
    request: SourceProcessingRequest,
    receipt: SourceProcessingReceipt,
    destination: Option<OwnerId>,
}

#[derive(Clone, Deserialize, Serialize)]
struct Pending {
    request: SourceProcessingRequest,
    destination: Option<OwnerId>,
    operation_ref: OperationReference,
}

/// The profile-local admission gate for hosted REL source processing.
/// The owning host serializes calls with dispatch and retains the running job
/// until it yields. Use the same verified profile and principal on restart.
pub struct SourceProcessingControls {
    directory: PathBuf,
    profile: String,
    principal: String,
}

impl SourceProcessingControls {
    pub fn new(
        profile_state: &Path,
        profile: impl Into<String>,
        principal: impl Into<String>,
    ) -> Self {
        Self {
            directory: profile_state.join("source-processing-controls-v1"),
            profile: profile.into(),
            principal: principal.into(),
        }
    }

    pub fn status(
        &self,
        instance: &Instance,
        owner: OwnerId,
        busy: bool,
    ) -> Result<SourceProcessingControlStatus, ProductError> {
        let (history, destination) = self.binding(instance, owner)?;
        let journal = match self.load(owner, history) {
            Ok(journal) => journal,
            Err(error) => {
                return Ok(SourceProcessingControlStatus {
                    revision: 0,
                    disposition: SourceProcessingDisposition::Held,
                    can_pause: false,
                    can_resume: false,
                    retry_targets: Vec::new(),
                    progress: None,
                    diagnostic: Some(error.safe_diagnostic()),
                });
            }
        };
        let disposition = match (journal.pending.is_some(), journal.paused, busy) {
            (true, _, _) => SourceProcessingDisposition::Held,
            (_, true, true) => SourceProcessingDisposition::Pausing,
            (_, true, false) => SourceProcessingDisposition::Paused,
            _ => SourceProcessingDisposition::Enabled,
        };
        let available = journal.pending.is_none();
        let target_limit = if available && !busy { MAX_TARGETS } else { 0 };
        let snapshot = instance.inner.source_processing_progress(
            owner.into(),
            history,
            destination.map(Into::into),
            target_limit,
        )?;
        let (progress, retry_targets) = snapshot.map_or((None, Vec::new()), |progress| {
            (
                Some(SourceProcessingProgress {
                    pending: progress.pending,
                    processing: progress.processing,
                    retrying: progress.retrying,
                    held: progress.held,
                    failed: progress.failed,
                    complete: progress.complete,
                }),
                progress.retry_targets,
            )
        });
        require_authority(instance, owner, destination)?;
        Ok(SourceProcessingControlStatus {
            revision: journal.revision,
            disposition,
            can_pause: available && !journal.paused,
            can_resume: available && journal.paused,
            retry_targets,
            progress,
            diagnostic: journal.pending.as_ref().map(|pending| {
                diagnostics::with_operation_reference(pending.operation_ref, || {
                    DiagnosticDetail::new(diagnostics::DiagnosticCode::ProcessingHeld)
                })
            }),
        })
    }

    /// Apply a command and signal the existing job under the host's dispatch lock.
    pub fn command(
        &self,
        instance: &Instance,
        owner: OwnerId,
        request: SourceProcessingRequest,
        job: Option<&OwnerProcessingJob>,
        check_source: impl FnMut(&ImportRetryTarget) -> Result<(), ProductError>,
    ) -> Result<SourceProcessingReceipt, ProductError> {
        self.command_with_follow_up(instance, owner, request, job, false, check_source)
    }

    /// Report an admitted Archive vector follow-up that is still finishing.
    /// The host retains it until it yields and uses the same dispatch lock.
    pub fn command_with_follow_up(
        &self,
        instance: &Instance,
        owner: OwnerId,
        request: SourceProcessingRequest,
        job: Option<&OwnerProcessingJob>,
        follow_up_active: bool,
        check_source: impl FnMut(&ImportRetryTarget) -> Result<(), ProductError>,
    ) -> Result<SourceProcessingReceipt, ProductError> {
        self.command_with_recovery(
            instance,
            owner,
            request,
            job,
            follow_up_active,
            true,
            check_source,
        )
    }

    /// Apply only the authorized command. A prior retry can be recovered by
    /// replaying its exact request, or by the service's restart path.
    pub(crate) fn command_exact(
        &self,
        instance: &Instance,
        owner: OwnerId,
        request: SourceProcessingRequest,
        job: Option<&OwnerProcessingJob>,
        check_source: impl FnMut(&ImportRetryTarget) -> Result<(), ProductError>,
    ) -> Result<SourceProcessingReceipt, ProductError> {
        self.command_with_recovery(instance, owner, request, job, false, false, check_source)
    }

    fn command_with_recovery(
        &self,
        instance: &Instance,
        owner: OwnerId,
        request: SourceProcessingRequest,
        job: Option<&OwnerProcessingJob>,
        follow_up_active: bool,
        recover_other: bool,
        mut check_source: impl FnMut(&ImportRetryTarget) -> Result<(), ProductError>,
    ) -> Result<SourceProcessingReceipt, ProductError> {
        let phase = match &request.action {
            SourceProcessingAction::Pause => "pause",
            SourceProcessingAction::Resume => "resume",
            SourceProcessingAction::Retry { .. } => "retry",
        };
        crate::error::observe(OPERATION, phase, || {
            let busy = follow_up_active || job.is_some_and(|job| !job.is_finished());
            let (receipt, paused) = self.apply(
                instance,
                owner,
                request,
                busy,
                recover_other,
                &mut check_source,
            )?;
            if paused && let Some(job) = job {
                job.request_stop();
            }
            Ok(receipt)
        })
    }

    fn apply(
        &self,
        instance: &Instance,
        owner: OwnerId,
        request: SourceProcessingRequest,
        busy: bool,
        recover_other: bool,
        check_source: &mut impl FnMut(&ImportRetryTarget) -> Result<(), ProductError>,
    ) -> Result<(SourceProcessingReceipt, bool), ProductError> {
        if request.request_id.is_empty()
            || request.request_id.len() > 64
            || !request
                .request_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
        {
            return Err(ProductError::invalid(
                "invalid processing control request ID",
            ));
        }
        let (history, destination) = self.binding(instance, owner)?;
        let mut journal = self.load(owner, history)?;
        if let Some(entry) = journal
            .receipts
            .iter()
            .find(|entry| entry.request.request_id == request.request_id)
        {
            require_authority(instance, owner, destination)?;
            require_authority(instance, owner, entry.destination)?;
            if entry.request != request {
                return Err(control_error(
                    ProductErrorKind::Conflict,
                    "processing request ID was already used",
                ));
            }
            return Ok((entry.receipt.clone(), journal.paused));
        }
        if let Some(pending) = &journal.pending {
            let replay = pending.request.request_id == request.request_id;
            if replay && pending.request != request {
                return Err(control_error(
                    ProductErrorKind::Conflict,
                    "processing request ID was already used",
                ));
            }
            if !replay && !recover_other {
                return Err(control_error(
                    ProductErrorKind::Conflict,
                    "pending processing retry requires its original request",
                ));
            }
            if busy {
                return Err(control_error(
                    ProductErrorKind::Conflict,
                    "source processing is yielding",
                ));
            }
            let receipt = self.finish_retry(instance, &mut journal, destination, check_source)?;
            if replay {
                return Ok((receipt, journal.paused));
            }
        }
        if request.expected_revision != journal.revision {
            return Err(control_error(
                ProductErrorKind::Stale,
                "processing control revision changed",
            ));
        }
        let revision = journal.revision.checked_add(1).ok_or_else(|| {
            control_error(
                ProductErrorKind::Conflict,
                "processing control revision exhausted",
            )
        })?;
        let operation_ref = OperationReference::current_or_new();
        let outcome = match &request.action {
            SourceProcessingAction::Pause => {
                journal.paused = true;
                SourceProcessingOutcome::PauseAccepted
            }
            SourceProcessingAction::Resume => {
                if busy && !recover_other {
                    return Err(control_error(
                        ProductErrorKind::Conflict,
                        "source processing is yielding",
                    ));
                }
                journal.paused = false;
                SourceProcessingOutcome::Resumed
            }
            SourceProcessingAction::Retry { target } => {
                if busy {
                    return Err(control_error(
                        ProductErrorKind::Conflict,
                        "source processing is still active",
                    ));
                }
                instance.inner.validate_held_import_retry(
                    owner.into(),
                    history,
                    destination.map(Into::into),
                    target,
                    false,
                )?;
                check_source(target)?;
                require_authority(instance, owner, destination)?;
                journal.revision = revision;
                journal.pending = Some(Pending {
                    request,
                    destination,
                    operation_ref,
                });
                self.save(&journal)?;
                let receipt =
                    self.finish_retry(instance, &mut journal, destination, check_source)?;
                return Ok((receipt, journal.paused));
            }
        };
        require_authority(instance, owner, destination)?;
        journal.revision = revision;
        let receipt = journal.complete(request, outcome, operation_ref, destination);
        self.save(&journal)?;
        Ok((receipt, journal.paused))
    }

    /// Resolve committed retry intents before a job or archive vector follow-up
    /// can start. Errors keep the affected stream outside dispatch.
    pub fn permits_dispatch(
        &self,
        instance: &Instance,
        owner: OwnerId,
        mut check_source: impl FnMut(&ImportRetryTarget) -> Result<(), ProductError>,
    ) -> Result<bool, ProductError> {
        let (history, destination) = self.binding(instance, owner)?;
        let mut journal = self.load(owner, history)?;
        if journal.pending.is_some() {
            self.finish_retry(instance, &mut journal, destination, &mut check_source)?;
        }
        require_authority(instance, owner, destination)?;
        Ok(!journal.paused)
    }

    /// Check the durable dispatch gate without applying a pending retry.
    pub(crate) fn permits_dispatch_read_only(
        &self,
        instance: &Instance,
        owner: OwnerId,
    ) -> Result<bool, ProductError> {
        let (history, _) = self.binding(instance, owner)?;
        let journal = self.load(owner, history)?;
        Ok(!journal.paused && journal.pending.is_none())
    }

    fn finish_retry(
        &self,
        instance: &Instance,
        journal: &mut Journal,
        destination: Option<OwnerId>,
        check_source: &mut impl FnMut(&ImportRetryTarget) -> Result<(), ProductError>,
    ) -> Result<SourceProcessingReceipt, ProductError> {
        let pending = journal.pending.clone().expect("pending retry");
        let SourceProcessingAction::Retry { target } = &pending.request.action else {
            return Err(invalid_journal());
        };
        let started = Instant::now();
        diagnostics::with_operation_reference(pending.operation_ref, || {
            require_authority(instance, journal.owner, pending.destination)?;
            let outcome = if pending.destination != destination {
                SourceProcessingOutcome::Stale
            } else {
                let result: Result<(), ProductError> = (|| {
                    let owner = journal.owner.into();
                    let destination = pending.destination.map(Into::into);
                    instance.inner.validate_held_import_retry(
                        owner,
                        journal.history,
                        destination,
                        target,
                        true,
                    )?;
                    check_source(target)?;
                    Ok(instance.inner.retry_held_import_episode_checked(
                        owner,
                        journal.history,
                        destination,
                        target,
                    )?)
                })();
                match result {
                    Ok(()) => SourceProcessingOutcome::Requeued,
                    Err(error) if error.kind() == ProductErrorKind::Stale => {
                        SourceProcessingOutcome::Stale
                    }
                    Err(error) => return Err(error),
                }
            };
            let pending = journal.pending.take().expect("pending retry");
            require_authority(instance, journal.owner, pending.destination)?;
            let receipt = journal.complete(
                pending.request,
                outcome,
                pending.operation_ref,
                pending.destination,
            );
            self.save(journal)?;
            if outcome == SourceProcessingOutcome::Stale {
                diagnostics::report_failure(
                    OPERATION,
                    "retry_recovery",
                    &DiagnosticDetail::new(diagnostics::DiagnosticCode::StaleCut),
                );
            } else {
                diagnostics::report_completed(OPERATION, "retry_recovery", started.elapsed());
            }
            Ok(receipt)
        })
    }

    fn binding(
        &self,
        instance: &Instance,
        owner: OwnerId,
    ) -> Result<([u8; 32], Option<OwnerId>), ProductError> {
        if instance.principal() != self.principal {
            return Err(control_error(
                ProductErrorKind::Unauthorized,
                "source processing controls belong to another principal",
            ));
        }
        instance.require(OwnerGrant::OperateRel(owner))?;
        let (history, destination) = instance.inner.source_processing_binding(owner.into())?;
        let destination = destination.map(Into::into);
        require_authority(instance, owner, destination)?;
        Ok((history, destination))
    }

    fn load(&self, owner: OwnerId, history: [u8; 32]) -> Result<Journal, ProductError> {
        match fs::symlink_metadata(&self.directory) {
            Ok(metadata) if metadata.is_dir() => (),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Ok(_) => return Err(invalid_journal()),
            Err(_) => return Err(journal_io()),
        }
        let path = self.directory.join(format!("{owner}.json"));
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Journal {
                    version: JOURNAL_VERSION,
                    profile: self.profile.clone(),
                    principal: self.principal.clone(),
                    owner,
                    history,
                    revision: 0,
                    paused: false,
                    receipts: VecDeque::new(),
                    pending: None,
                });
            }
            Err(_) => return Err(journal_io()),
        };
        if !metadata.file_type().is_file() || metadata.len() > MAX_JOURNAL_BYTES {
            return Err(invalid_journal());
        }
        let mut data = Vec::new();
        File::open(path)
            .and_then(|file| file.take(MAX_JOURNAL_BYTES + 1).read_to_end(&mut data))
            .map_err(|_| journal_io())?;
        if data.len() as u64 > MAX_JOURNAL_BYTES {
            return Err(invalid_journal());
        }
        let journal: Journal = serde_json::from_slice(&data).map_err(|_| invalid_journal())?;
        if journal.version != JOURNAL_VERSION
            || journal.profile != self.profile
            || journal.principal != self.principal
            || journal.owner != owner
            || journal.history != history
            || journal.receipts.len() > MAX_RECEIPTS
            || journal.pending.as_ref().is_some_and(|entry| {
                entry.request.expected_revision.checked_add(1) != Some(journal.revision)
                    || !matches!(entry.request.action, SourceProcessingAction::Retry { .. })
            })
        {
            return Err(invalid_journal());
        }
        Ok(journal)
    }

    fn save(&self, journal: &Journal) -> Result<(), ProductError> {
        private_directory(&self.directory)?;
        let path = self.directory.join(format!("{}.json", journal.owner));
        let temporary = self
            .directory
            .join(format!(".{}.tmp", uuid::Uuid::new_v4()));
        let data = serde_json::to_vec(journal).map_err(|_| invalid_journal())?;
        if data.len() as u64 > MAX_JOURNAL_BYTES {
            return Err(invalid_journal());
        }
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary).map_err(|_| journal_io())?;
        let written = file.write_all(&data).and_then(|()| file.sync_all());
        drop(file);
        let result = written.and_then(|()| fs::rename(&temporary, path));
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
            return Err(journal_io());
        }
        #[cfg(unix)]
        File::open(&self.directory)
            .and_then(|directory| directory.sync_all())
            .map_err(|_| journal_io())?;
        Ok(())
    }
}

impl Journal {
    fn complete(
        &mut self,
        request: SourceProcessingRequest,
        outcome: SourceProcessingOutcome,
        operation_ref: OperationReference,
        destination: Option<OwnerId>,
    ) -> SourceProcessingReceipt {
        let receipt = SourceProcessingReceipt {
            request_id: request.request_id.clone(),
            revision: self.revision,
            outcome,
            operation_ref,
            target: match &request.action {
                SourceProcessingAction::Retry { target } => Some(target.clone()),
                _ => None,
            },
        };
        if self.receipts.len() == MAX_RECEIPTS {
            self.receipts.pop_front();
        }
        self.receipts.push_back(Completed {
            request,
            receipt: receipt.clone(),
            destination,
        });
        receipt
    }
}

fn require_authority(
    instance: &Instance,
    owner: OwnerId,
    destination: Option<OwnerId>,
) -> Result<(), ProductError> {
    instance.require(OwnerGrant::OperateRel(owner))?;
    if let Some(destination) = destination {
        instance.require(OwnerGrant::OperatePhylactery(destination))?;
        instance
            .inner
            .require_source_processing_destination(owner.into(), Some(destination.into()))?;
    }
    Ok(())
}

fn private_directory(directory: &Path) -> Result<(), ProductError> {
    match fs::symlink_metadata(directory) {
        Ok(metadata) if metadata.is_dir() => Ok(()),
        Ok(_) => Err(invalid_journal()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            #[cfg(unix)]
            let result = {
                use std::os::unix::fs::DirBuilderExt;
                fs::DirBuilder::new().mode(0o700).create(directory)
            };
            #[cfg(not(unix))]
            let result = fs::create_dir(directory);
            match result {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    private_directory(directory)
                }
                Err(_) => Err(journal_io()),
            }
        }
        Err(_) => Err(journal_io()),
    }
}

fn control_error(kind: ProductErrorKind, message: &'static str) -> ProductError {
    ProductError::new(kind, message)
}

fn journal_io() -> ProductError {
    control_error(
        ProductErrorKind::Io,
        "source processing control state is unavailable",
    )
}

fn invalid_journal() -> ProductError {
    control_error(
        ProductErrorKind::Verification,
        "source processing control state does not match the mounted owner",
    )
}
