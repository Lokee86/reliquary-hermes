//! Local-only registration and recovery of governed owner files.

use super::*;
use crate::governance_keys::{OwnerFile, RecoverySecret};
use reliquary_owner_session::{
    OwnerSessionError, PassphraseProtection, ProtectedCopyWitness, ProtectionKey, ProtectionMode,
    RelWriter, VerifiedOwnerCopyPlan,
};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use zeroize::Zeroizing;

pub(super) const CONTEXT_KEY_FILE: &str = "context-delivery.key";

impl GovernedService {
    /// The service seals retained delivery proofs independently of an owner unlock.
    pub(super) fn private_context_key(&self) -> Result<Zeroizing<[u8; 32]>, ProductError> {
        let path = self.directory.join(CONTEXT_KEY_FILE);
        if path.try_exists()? {
            return read_context_key(&path);
        }

        let mut key = Zeroizing::new([0; 32]);
        getrandom::fill(&mut *key).map_err(|_| unavailable())?;
        let builder = tempfile::Builder::new();
        #[cfg(unix)]
        let mut builder = {
            use std::os::unix::fs::PermissionsExt;
            let mut builder = builder;
            builder.permissions(std::fs::Permissions::from_mode(0o600));
            builder
        };
        let mut stage = builder.tempfile_in(&self.directory)?;
        stage.write_all(&*key)?;
        stage.as_file().sync_all()?;
        match stage.persist_noclobber(&path) {
            Ok(_) => {
                sync_owner_directory(&self.directory)?;
                Ok(key)
            }
            Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
                sync_owner_directory(&self.directory)?;
                read_context_key(&path)
            }
            Err(error) => Err(error.error.into()),
        }
    }

    /// Provision the service-account credential and an encrypted recovery
    /// bundle. Only the trusted local service launcher calls this method.
    pub fn provision_keys(&self, secret: &str) -> Result<(), ProductError> {
        let secret = RecoverySecret::from_hex(secret).map_err(custody_error)?;
        self.keys.provision(&secret).map_err(custody_error)?;
        Ok(())
    }

    /// A local recovery operation uses the owner-held secret for this profile.
    pub fn recover_keys(&self, secret: &str) -> Result<(), ProductError> {
        let secret = RecoverySecret::from_hex(secret).map_err(custody_error)?;
        self.keys
            .restore_wrapping_key(&secret)
            .map_err(custody_error)
    }

    /// Rewrap the existing owner keys under a new service credential.
    /// A pending secure-store retirement can be retried by the operator.
    pub fn rotate_keys(&self, secret: &str) -> Result<bool, ProductError> {
        let _writes = self.writes.lock().map_err(|_| unavailable())?;
        let secret = RecoverySecret::from_hex(secret).map_err(custody_error)?;
        let old = self.keys.recovery_bundle().map_err(custody_error)?;
        let outcome = self
            .keys
            .rotate_wrapping_key(old.wrapping_id(), &secret)
            .map_err(custody_error)?;
        Ok(outcome.retirement_pending)
    }

    /// Generate a recovery secret for immediate delivery on a local terminal
    /// or to an owner-controlled credential store.
    pub fn generate_recovery_secret<T>(deliver: impl FnOnce(&str) -> T) -> Result<T, ProductError> {
        let secret = RecoverySecret::generate().map_err(custody_error)?;
        Ok(secret.with_hex(deliver))
    }

    /// Enroll a quiesced REL staged by its operator under this service's
    /// private custody directory. The source stays in custody after cutover.
    pub fn convert_rel_in_custody(
        &self,
        source: impl AsRef<Path>,
    ) -> Result<OwnerId, ProductError> {
        let _writes = self.writes.lock().map_err(|_| unavailable())?;
        let source = self.custody_source(source.as_ref())?;
        let writer = RelWriter::open_path_current(source)?;
        let owner = OwnerId::from_bytes(writer.owner_id());
        self.require_registered_rel(owner)?;
        let witness = writer.protected_source_witness()?;
        let (registration, key) = self.prepare_install(owner, Some(&witness))?;
        if registration.installed {
            self.open_registered(&registration, &key)?;
            return Ok(owner);
        }
        let stage = self.stage_path(owner);
        if !self.owner_path(owner).exists() {
            if stage.exists()
                && !RelWriter::verify_protected_copy(&stage, registration.header, &key)
                    .is_ok_and(|found| found == witness)
            {
                fs::remove_file(&stage).map_err(io_error)?;
            }
            if !stage.exists() {
                writer.write_protected_copy(&stage, registration.header, &key)?;
            }
        }
        self.finish_install(registration, &key)?;
        Ok(owner)
    }

    /// Enroll the quiesced REL in its current protection mode. A portable REL
    /// supplies a passphrase once and the service keeps only its wrapped key.
    pub fn enroll_rel_in_custody(
        &self,
        source: impl AsRef<Path>,
        passphrase: Option<&str>,
    ) -> Result<OwnerId, ProductError> {
        let _writes = self.writes.lock().map_err(|_| unavailable())?;
        let source = self.custody_source(source.as_ref())?;
        if let Some(passphrase) = passphrase {
            return self.enroll_portable_rel(&source, passphrase);
        }

        let plan = VerifiedOwnerCopyPlan::prepare(&source).map_err(owner_verification)?;
        let owner = OwnerId::from_bytes(plan.owner_id());
        self.require_registered_rel(owner)?;
        self.require_vacant_rel(owner)?;
        plan.copy_to_with_admission(&source, &self.owner_path(owner), |candidate, _| {
            RelWriter::verify_plain_copy(candidate, owner.as_bytes())
                .map_err(|error| error.to_string())
        })
        .map_err(owner_verification)?;
        sync_owner_directory(&self.directory.join("owners"))?;
        Ok(owner)
    }

    fn enroll_portable_rel(
        &self,
        source: &Path,
        passphrase: &str,
    ) -> Result<OwnerId, ProductError> {
        let protection =
            PassphraseProtection::unlock(source, passphrase).map_err(OwnerSessionError::from)?;
        let header = protection.owner();
        let owner = OwnerId::from_bytes(header.owner_id);
        self.require_registered_rel(owner)?;
        let writer = RelWriter::open_protected_path(source, header, protection.key())?;
        let witness = writer.protected_source_witness()?;
        let registration = match self
            .keys
            .owner_file(owner.as_bytes())
            .map_err(custody_error)?
        {
            Some(record)
                if record.portable
                    && !record.installed
                    && record.header.key_id == header.key_id
                    && record.witness.as_ref() == Some(&witness) =>
            {
                record
            }
            Some(_) => return Err(occupied()),
            None => {
                self.require_vacant_rel(owner)?;
                self.keys
                    .stage_portable_owner(header, protection.key(), &witness)
                    .map_err(custody_error)?
            }
        };
        let stage = self.stage_path(owner);
        if !self.owner_path(owner).try_exists()? {
            if stage.try_exists()?
                && !RelWriter::verify_protected_copy(&stage, header, protection.key())
                    .is_ok_and(|found| found == witness)
            {
                fs::remove_file(&stage)?;
            }
            if !stage.try_exists()? {
                writer.write_passphrase_copy(&stage, &protection)?;
            }
        }
        let key = self
            .keys
            .owner_key(registration.header)
            .map_err(custody_error)?;
        self.finish_install(registration, &key)?;
        Ok(owner)
    }

    /// Create a plain REL for an owner that the profile has registered.
    pub fn create_plain_rel(&self, owner: OwnerId) -> Result<(), ProductError> {
        let _writes = self.writes.lock().map_err(|_| unavailable())?;
        self.require_registered_rel(owner)?;
        self.require_vacant_rel(owner)?;
        let directory = self.directory.join("owners");
        let stage = tempfile::tempdir_in(&directory)?;
        let candidate = stage.path().join("owner.rel");
        drop(RelWriter::create_current_path(
            &candidate,
            owner.as_bytes(),
        )?);
        fs::hard_link(&candidate, self.owner_path(owner))?;
        sync_owner_directory(&directory)
    }

    fn custody_source(&self, source: &Path) -> Result<PathBuf, ProductError> {
        let custody = self.directory.join("custody").canonicalize()?;
        let source = source.canonicalize()?;
        if !source.starts_with(&custody) || !source.is_file() {
            return Err(ProductError::invalid(
                "stage the quiesced REL in this service's private custody directory",
            ));
        }
        Ok(source)
    }

    fn require_vacant_rel(&self, owner: OwnerId) -> Result<(), ProductError> {
        if self.owner_path(owner).try_exists()?
            || self.stage_path(owner).try_exists()?
            || self
                .keys
                .owner_file(owner.as_bytes())
                .map_err(custody_error)?
                .is_some()
        {
            return Err(occupied());
        }
        Ok(())
    }

    /// Create the protected file before any data can be admitted to the owner.
    /// The owner ID must already be bound in the shared governing catalog.
    pub fn create_protected_rel(&self, owner: OwnerId) -> Result<(), ProductError> {
        let _writes = self.writes.lock().map_err(|_| unavailable())?;
        self.require_registered_rel(owner)?;
        let (registration, key) = self.prepare_install(owner, None)?;
        if registration.installed {
            return Err(ProductError::new(
                ProductErrorKind::Conflict,
                "a protected REL is already registered for this owner",
            ));
        }
        let stage = self.stage_path(owner);
        if !self.owner_path(owner).exists() {
            if stage.exists()
                && RelWriter::verify_protected_copy(&stage, registration.header, &key).is_err()
            {
                fs::remove_file(&stage).map_err(io_error)?;
            }
            if !stage.exists() {
                drop(RelWriter::create_protected_path(
                    &stage,
                    registration.header,
                    &key,
                )?);
            }
        }
        self.finish_install(registration, &key)
    }

    fn require_registered_rel(&self, owner: OwnerId) -> Result<(), ProductError> {
        let operator = self
            .catalog
            .trusted_recovery_actor()
            .map_err(policy_error)?;
        let policy = self.catalog.snapshot(&operator).map_err(policy_error)?;
        if policy
            .rels
            .contains(&RelOwnerId::from_bytes(owner.as_bytes()))
        {
            Ok(())
        } else {
            Err(ProductError::invalid(
                "bind this REL to the governing profile before enrolling its file",
            ))
        }
    }

    pub(super) fn prepare_install(
        &self,
        owner: OwnerId,
        witness: Option<&ProtectedCopyWitness>,
    ) -> Result<(OwnerFile, ProtectionKey), ProductError> {
        if let Some(record) = self
            .keys
            .owner_file(owner.as_bytes())
            .map_err(custody_error)?
        {
            if record.portable
                || (record.witness.as_ref() != witness && !(record.installed && witness.is_none()))
            {
                return Err(ProductError::new(
                    ProductErrorKind::Conflict,
                    "an owner enrollment already uses a different source",
                ));
            }
            let key = self.keys.owner_key(record.header).map_err(custody_error)?;
            return Ok((record, key));
        }
        self.require_vacant_rel(owner)?;
        let (header, key) = self
            .keys
            .allocate_owner_key(owner.as_bytes())
            .map_err(custody_error)?;
        self.keys
            .stage_owner(header, witness)
            .map_err(custody_error)?;
        Ok((
            OwnerFile {
                header,
                witness: witness.cloned(),
                installed: false,
                portable: false,
            },
            key,
        ))
    }

    pub(super) fn mount_registered(&self, owner: OwnerId) -> Result<(), ProductError> {
        let _writes = self.writes.lock().map_err(|_| unavailable())?;
        self.mount_registered_locked(owner)
    }

    fn mount_registered_locked(&self, owner: OwnerId) -> Result<(), ProductError> {
        let path = self.owner_path(owner);
        if let Ok((mounted_path, OwnerKind::Rel, true)) = self.gateway.record(owner) {
            return if mounted_path == path {
                Ok(())
            } else {
                Err(occupied())
            };
        }
        let Some(mut registration) = self
            .keys
            .owner_file(owner.as_bytes())
            .map_err(custody_error)?
        else {
            if !path.is_file() {
                return Err(locked());
            }
            self.gateway
                .mount_owner_path(path, OwnerKind::Rel, true, Some(owner))?;
            return Ok(());
        };
        let key = self
            .keys
            .owner_key(registration.header)
            .map_err(custody_error)?;
        if !registration.installed {
            if !self.owner_path(owner).exists() && !self.stage_path(owner).exists() {
                return Err(locked());
            }
            self.finish_install(registration, &key)?;
            registration = self
                .keys
                .owner_file(owner.as_bytes())
                .map_err(custody_error)?
                .ok_or_else(locked)?;
        }
        self.open_registered(&registration, &key)
    }

    /// Resolve the encrypted file descriptor separately from its custody binding.
    pub(super) fn registered_protection(
        &self,
        owner: OwnerId,
    ) -> Result<Option<(ProtectedOwner, ProtectionKey)>, ProductError> {
        let Some(registration) = self
            .keys
            .owner_file(owner.as_bytes())
            .map_err(custody_error)?
        else {
            return Ok(None);
        };
        if !registration.installed {
            return Err(locked());
        }
        let header = registered_header(&self.owner_path(owner), &registration)?;
        let key = self
            .keys
            .owner_key(registration.header)
            .map_err(custody_error)?;
        Ok(Some((header, key)))
    }

    pub(super) fn verify_registered<T>(
        &self,
        session: &GovernedPhySession,
        target: GovernedRelTarget,
        publish: impl FnOnce(Value) -> T,
    ) -> Result<T, ProductError> {
        let requests = [target.request(Permission::VerifyOwner)];
        self.catalog
            .authorize(&session.actor, &requests)
            .map_err(policy_error)?;
        let _writes = self.writes.lock().map_err(|_| unavailable())?;
        let owner = target.owner;
        let protection = self.registered_protection(owner)?;
        let mounted = self
            .gateway
            .record(owner)
            .is_ok_and(|(_, kind, mounted)| kind == OwnerKind::Rel && mounted);
        if mounted {
            self.gateway.quiesce(owner)?;
        }
        let proof = verify_registered_copy(&self.owner_path(owner), owner, protection.as_ref())?;
        if mounted {
            self.mount_registered_locked(owner)?;
        }
        let value = encode(proof)?;
        self.publish(session, &requests, || publish(value))
    }

    pub(super) fn copy_registered<T>(
        &self,
        session: &GovernedPhySession,
        target: GovernedRelTarget,
        publish: impl FnOnce(Value) -> T,
    ) -> Result<T, ProductError> {
        let requests = [target.request(Permission::CopyOwner)];
        self.catalog
            .authorize(&session.actor, &requests)
            .map_err(policy_error)?;
        self.ensure_mounted(target.owner)?;
        let stage = self.stage_artifact()?;
        let candidate = stage.path().join("owner.rel");
        let protection = {
            let _writes = self.writes.lock().map_err(|_| unavailable())?;
            let protection = self.registered_protection(target.owner)?;
            self.copy_installed_rel(target.owner, &candidate, protection.is_some())?;
            protection
        };
        let proof = verify_registered_copy(&candidate, target.owner, protection.as_ref())?;
        self.publish_artifact(session, &requests, &candidate, |id| {
            publish(
                serde_json::json!({"artifact_id": id, "owner_id": target.owner, "proof": proof}),
            )
        })
    }

    /// Copy under the service write guard. Plain writers hold a whole-file lease.
    pub(super) fn copy_installed_rel(
        &self,
        owner: OwnerId,
        destination: &Path,
        encrypted: bool,
    ) -> Result<(), ProductError> {
        let source = self.owner_path(owner);
        let mounted_plain = !encrypted
            && self
                .gateway
                .record(owner)
                .is_ok_and(|(_, kind, mounted)| kind == OwnerKind::Rel && mounted);
        if !mounted_plain {
            return super::backup::copy_file(&source, destination);
        }
        self.gateway.quiesce(owner)?;
        let copied = super::backup::copy_file(&source, destination);
        let remounted = self.mount_registered_locked(owner);
        copied.and(remounted)
    }

    pub(super) fn stage_artifact(&self) -> Result<tempfile::TempDir, ProductError> {
        let directory = self.directory.join("artifacts");
        fs::create_dir_all(&directory).map_err(io_error)?;
        tempfile::Builder::new()
            .prefix(".staged-")
            .tempdir_in(directory)
            .map_err(io_error)
    }

    pub(super) fn publish_artifact<T>(
        &self,
        session: &GovernedPhySession,
        requests: &[AccessRequest],
        candidate: &Path,
        publish: impl FnOnce(Uuid) -> T,
    ) -> Result<T, ProductError> {
        let artifact_id = Uuid::new_v4();
        let directory = self.directory.join("artifacts");
        let destination = directory.join(format!("{artifact_id}.rel"));
        self.publish(session, requests, || {
            fs::hard_link(candidate, destination).map_err(io_error)?;
            sync_owner_directory(&directory)?;
            Ok(publish(artifact_id))
        })?
    }

    pub(super) fn repair_registered<T>(
        &self,
        session: &GovernedPhySession,
        target: GovernedRelTarget,
        publish: impl FnOnce(Value) -> T,
    ) -> Result<T, ProductError> {
        let requests = [target.request(Permission::RepairOwner)];
        self.catalog
            .authorize(&session.actor, &requests)
            .map_err(policy_error)?;
        let _writes = self.writes.lock().map_err(|_| unavailable())?;
        let owner = target.owner;
        let protection = self.registered_protection(owner)?;
        let mounted = self
            .gateway
            .record(owner)
            .is_ok_and(|(_, kind, mounted)| kind == OwnerKind::Rel && mounted);
        if mounted {
            self.gateway.quiesce(owner)?;
        }
        let path = self.owner_path(owner);
        let plan = match protection {
            Some((header, key)) => RelWriter::prepare_protected_tail_repair(path, header, &key)?,
            None => RelWriter::prepare_plain_tail_repair(path, owner.as_bytes())?,
        };
        let changed = plan.is_some();
        if let Some(plan) = plan {
            self.publish(session, &requests, || plan.apply())??;
        }
        if mounted {
            self.mount_registered_locked(owner)?;
        }
        self.publish(session, &requests, || publish(Value::Bool(changed)))
    }

    fn open_registered(
        &self,
        registration: &OwnerFile,
        key: &ProtectionKey,
    ) -> Result<(), ProductError> {
        let path = self.owner_path(OwnerId::from_bytes(registration.header.owner_id));
        if !registration.installed {
            return Err(locked());
        }
        let header = registered_header(&path, registration)?;
        self.gateway.mount_protected_rel(&path, header, key)?;
        Ok(())
    }

    fn finish_install(
        &self,
        registration: OwnerFile,
        key: &ProtectionKey,
    ) -> Result<(), ProductError> {
        let owner = OwnerId::from_bytes(registration.header.owner_id);
        let destination = self.owner_path(owner);
        let stage = self.stage_path(owner);
        let from_stage = !destination.exists();
        let candidate = if from_stage { &stage } else { &destination };
        let header = registered_header(candidate, &registration)?;
        let verified = RelWriter::verify_protected_copy(candidate, header, key)?;
        if registration
            .witness
            .as_ref()
            .is_some_and(|expected| *expected != verified)
        {
            return Err(ProductError::new(
                ProductErrorKind::Verification,
                "staged REL does not match the recorded logical stream",
            ));
        }
        OpenOptions::new()
            .write(true)
            .open(candidate)
            .and_then(|file| file.sync_all())
            .map_err(io_error)?;
        if from_stage {
            fs::hard_link(&stage, &destination).map_err(io_error)?;
            sync_owner_directory(&self.directory.join("owners"))?;
        }
        self.keys
            .install_owner(&registration, &verified)
            .map_err(custody_error)?;
        // A failed cleanup keeps an encrypted hard link to the same owner.
        let _ = fs::remove_file(stage);
        Ok(())
    }

    pub(super) fn stage_path(&self, owner: OwnerId) -> PathBuf {
        self.directory
            .join("owners")
            .join(format!("{owner}.staged"))
    }
}

// Managed files identify their custodian in the authenticated header. Portable
// files authenticate the same owner and data key IDs with an owner passphrase.
pub(super) fn registered_header(
    path: &Path,
    registration: &OwnerFile,
) -> Result<ProtectedOwner, ProductError> {
    let (header, mode) = ProtectedOwner::inspect_with_mode(path)
        .map_err(|_| locked())?
        .ok_or_else(locked)?;
    let expected = if registration.portable {
        (
            ProtectedOwner {
                profile_id: [0; 16],
                ..registration.header
            },
            ProtectionMode::Passphrase,
        )
    } else {
        (registration.header, ProtectionMode::Managed)
    };
    if (header, mode) != expected {
        return Err(locked());
    }
    Ok(header)
}

fn verify_registered_copy(
    path: &Path,
    owner: OwnerId,
    protection: Option<&(ProtectedOwner, ProtectionKey)>,
) -> Result<ProtectedCopyWitness, ProductError> {
    Ok(match protection {
        Some((header, key)) => RelWriter::verify_protected_copy(path, *header, key)?,
        None => RelWriter::verify_plain_copy(path, owner.as_bytes())?,
    })
}

fn occupied() -> ProductError {
    ProductError::new(
        ProductErrorKind::Conflict,
        "governed REL destination is occupied",
    )
}

fn owner_verification(message: String) -> ProductError {
    ProductError::new(ProductErrorKind::Verification, message)
}

pub(super) fn read_context_key(path: &Path) -> Result<Zeroizing<[u8; 32]>, ProductError> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let mut file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() != 32 {
        return Err(owner_verification("invalid Context delivery key".into()));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(owner_verification("invalid Context delivery key".into()));
        }
    }
    let mut key = Zeroizing::new([0; 32]);
    file.read_exact(&mut *key)?;
    Ok(key)
}

pub(super) fn lock_service_directory(directory: &Path) -> Result<File, ProductError> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options
        .open(directory.join(".governing-service.lock"))
        .map_err(io_error)?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
        let metadata = file.metadata().map_err(io_error)?;
        if !metadata.is_file() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(owner_verification("invalid service lock file".into()));
        }
    }
    file.try_lock().map_err(|_| {
        ProductError::new(
            ProductErrorKind::Conflict,
            "a governing service already holds this profile directory",
        )
    })?;
    Ok(file)
}

fn sync_owner_directory(directory: &Path) -> Result<(), ProductError> {
    #[cfg(unix)]
    File::open(directory)
        .and_then(|file| file.sync_all())
        .map_err(io_error)?;
    #[cfg(not(unix))]
    let _ = directory;
    Ok(())
}
