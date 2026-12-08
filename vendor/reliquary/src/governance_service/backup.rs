//! Owner-local verified backup and recovery. The service transport does not expose these paths.

use super::*;
use crate::governance_keys::{CATALOG_NAME, RecoverySecret};
use reliquary_governance::{
    PolicyChange, PolicyMutation, PolicyRevision, PolicySnapshot, RequestId,
};
use reliquary_owner_session::RelWriter;
use serde::de::DeserializeOwned;
use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io::Read;
use subtle::ConstantTimeEq;

mod sealed_policy;
#[cfg(test)]
mod tests;

const POLICY: &str = "policy.sqlite3";
const SEALED_POLICY: &str = "policy.sealed";
const SEALED_CONTEXT_KEY: &str = "context-delivery.sealed";
const MANIFEST: &str = "backup.json";
const OWNER_DIR: &str = "owners";
const VERSION: u8 = 1;
const MAX_MANIFEST: u64 = 4096;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: u8,
    profile: ProfileId,
    revision: PolicyRevision,
    keys: [u8; 32],
    policy: [u8; 32],
    owners: [u8; 32],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    context_key: Option<[u8; 32]>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SignedManifest {
    manifest: Manifest,
    authenticator: [u8; 32],
}

impl GovernedService {
    /// Back up the verified profile and its owner files at a new local directory.
    pub fn backup_profile(&self, destination: impl AsRef<Path>) -> Result<(), ProductError> {
        let _writes = self.writes.lock().map_err(|_| unavailable())?;
        let destination = new_destination(destination.as_ref())?;
        let stage = staging_directory(destination.parent().ok_or_else(verification)?)?;
        let stage = stage.path();
        let policy_stage = staging_directory(&self.directory)?;
        let policy_path = policy_stage.path().join(POLICY);
        let revision = self.catalog.backup_to(&policy_path).map_err(policy_error)?;
        self.keys
            .backup_to(&stage.join(CATALOG_NAME))
            .map_err(custody_error)?;
        let backup_keys = self.keys.same_store_at(stage).map_err(custody_error)?;
        let key = backup_keys.backup_auth_key().map_err(custody_error)?;
        sealed_policy::seal(
            &policy_path,
            &stage.join(SEALED_POLICY),
            self.profile(),
            b"policy",
            &key,
        )?;
        policy_stage.close().map_err(io_error)?;
        let (owners, owner_digest) = copy_and_verify_owners(
            &self.directory,
            stage,
            &backup_keys,
            |owner, target, encrypted| self.copy_installed_rel(owner, target, encrypted),
        )?;
        let mut extra_files = vec![CATALOG_NAME, SEALED_POLICY];
        let context_path = self.directory.join(storage::CONTEXT_KEY_FILE);
        let context_key = if context_path.try_exists()? {
            storage::read_context_key(&context_path)?;
            let sealed = stage.join(SEALED_CONTEXT_KEY);
            sealed_policy::seal(&context_path, &sealed, self.profile(), b"context-key", &key)?;
            extra_files.push(SEALED_CONTEXT_KEY);
            Some(hash_file(&sealed)?)
        } else {
            None
        };
        let manifest = Manifest {
            version: VERSION,
            profile: self.profile(),
            revision,
            keys: hash_file(&stage.join(CATALOG_NAME))?,
            policy: hash_file(&stage.join(SEALED_POLICY))?,
            owners: owner_digest,
            context_key,
        };
        let signed = SignedManifest {
            authenticator: authenticate(&manifest, &key)?,
            manifest,
        };
        let mut output = new_file(&stage.join(MANIFEST))?;
        serde_json::to_writer(&mut output, &signed).map_err(|_| verification())?;
        output.sync_all().map_err(io_error)?;
        drop(output);
        publish(stage, &destination, &owners, &extra_files, MANIFEST, || {
            Ok(())
        })
    }

    /// Restore into a new trusted directory after verifying the backup and recovery secret.
    /// The restored catalog remains closed to member admissions until reviewed.
    pub fn restore_profile(
        backup: impl AsRef<Path>,
        destination: impl AsRef<Path>,
        profile: ProfileId,
        recovery_secret: &str,
    ) -> Result<(), ProductError> {
        let secret = RecoverySecret::from_hex(recovery_secret).map_err(custody_error)?;
        restore(
            backup.as_ref(),
            destination.as_ref(),
            profile,
            &secret,
            |directory| ProfileKeys::open(directory, profile.as_bytes()),
        )
    }

    /// Return the pending policy for review by the trusted local recovery operator.
    pub fn restored_profile_policy(&self) -> Result<PolicySnapshot, ProductError> {
        let actor = self
            .catalog
            .trusted_recovery_actor()
            .map_err(policy_error)?;
        let policy = self.catalog.snapshot(&actor).map_err(policy_error)?;
        if !policy.recovery_review_required {
            return Err(ProductError::invalid(
                "this profile has no pending restore review",
            ));
        }
        Ok(policy)
    }

    /// Reopen member admission for the exact policy revision reviewed by the local owner.
    pub fn review_restored_profile(&self, expected_revision: u64) -> Result<(), ProductError> {
        set_review(&self.catalog, PolicyRevision(expected_revision), false)
    }
}

fn restore(
    backup: &Path,
    destination: &Path,
    profile: ProfileId,
    secret: &RecoverySecret,
    open_keys: impl Fn(&Path) -> Result<ProfileKeys, KeyCustodyError>,
) -> Result<(), ProductError> {
    let destination = new_destination(destination)?;
    let stage = staging_directory(destination.parent().ok_or_else(verification)?)?;
    let stage = stage.path();
    let signed: SignedManifest = load_manifest(&backup.join(MANIFEST))?;
    let manifest = signed.manifest;
    if manifest.version != VERSION || manifest.profile != profile {
        return Err(verification());
    }

    let key_path = stage.join(CATALOG_NAME);
    copy_file(&backup.join(CATALOG_NAME), &key_path)?;
    let keys = open_keys(stage).map_err(custody_error)?;
    let recovered = keys.recovered_checkout(secret).map_err(custody_error)?;
    let key = recovered.backup_auth_key().map_err(custody_error)?;
    if !bool::from(authenticate(&manifest, &key)?.ct_eq(&signed.authenticator))
        || hash_file(&key_path)? != manifest.keys
    {
        return Err(verification());
    }

    let encrypted = stage.join(SEALED_POLICY);
    copy_file(&backup.join(SEALED_POLICY), &encrypted)?;
    if hash_file(&encrypted)? != manifest.policy {
        return Err(verification());
    }
    let policy_path = stage.join(POLICY);
    sealed_policy::open(&encrypted, &policy_path, profile, b"policy", &key)?;
    let policy = open_policy(&policy_path, profile, manifest.revision)?;
    let (owners, owner_digest) =
        copy_and_verify_owners(backup, stage, &recovered, |owner, target, _| {
            copy_file(&backup_owner_path(backup, owner), target)
        })?;
    if owner_digest != manifest.owners {
        return Err(verification());
    }
    let mut extra_files = vec![CATALOG_NAME];
    if let Some(expected) = manifest.context_key {
        let sealed = stage.join(SEALED_CONTEXT_KEY);
        copy_file(&backup.join(SEALED_CONTEXT_KEY), &sealed)?;
        if hash_file(&sealed)? != expected {
            return Err(verification());
        }
        let context_path = stage.join(storage::CONTEXT_KEY_FILE);
        sealed_policy::open(&sealed, &context_path, profile, b"context-key", &key)?;
        storage::read_context_key(&context_path)?;
        extra_files.push(storage::CONTEXT_KEY_FILE);
    }
    set_review(&policy, manifest.revision, true)?;
    OpenOptions::new()
        .write(true)
        .open(&policy_path)
        .and_then(|file| file.sync_all())
        .map_err(io_error)?;

    publish(stage, &destination, &owners, &extra_files, POLICY, || {
        open_keys(&destination)
            .map_err(custody_error)?
            .restore_wrapping_key(secret)
            .map_err(custody_error)
    })
}

fn open_policy(
    path: &Path,
    profile: ProfileId,
    revision: PolicyRevision,
) -> Result<PolicyCatalog, ProductError> {
    let catalog = PolicyCatalog::open(path, profile).map_err(policy_error)?;
    if catalog.verify_backup(path).map_err(policy_error)? != revision {
        return Err(verification());
    }
    Ok(catalog)
}

fn set_review(
    catalog: &PolicyCatalog,
    revision: PolicyRevision,
    required: bool,
) -> Result<(), ProductError> {
    let actor = catalog.trusted_recovery_actor().map_err(policy_error)?;
    catalog
        .apply(
            &actor,
            &PolicyMutation {
                request_id: RequestId::new(),
                expected_revision: revision,
                changes: vec![PolicyChange::SetRecoveryReview(required)],
            },
        )
        .map_err(policy_error)?;
    Ok(())
}

fn copy_and_verify_owners(
    from: &Path,
    to: &Path,
    keys: &ProfileKeys,
    copy: impl Fn(OwnerId, &Path, bool) -> Result<(), ProductError>,
) -> Result<(Vec<OwnerId>, [u8; 32]), ProductError> {
    let directory = to.join(OWNER_DIR);
    create_private_directory(&directory)?;
    let mut files = Vec::new();
    let mut owners = blake3::Hasher::new();
    let mut ids: BTreeSet<_> = keys
        .backed_owner_ids()
        .map_err(custody_error)?
        .into_iter()
        .collect();
    for entry in fs::read_dir(from.join(OWNER_DIR))? {
        let path = entry?.path();
        if path.extension().is_some_and(|extension| extension == "rel") {
            let name = path
                .file_stem()
                .and_then(|name| name.to_str())
                .ok_or_else(verification)?;
            let owner = name.parse::<OwnerId>().map_err(|_| verification())?;
            if owner.to_string() != name {
                return Err(verification());
            }
            ids.insert(owner.as_bytes());
        }
    }
    for id in ids {
        let owner = OwnerId::from_bytes(id);
        let target = backup_owner_path(to, owner);
        let record = keys.owner_file(id).map_err(custody_error)?;
        copy(owner, &target, record.is_some())?;
        if let Some(record) = record {
            let header = storage::registered_header(&target, &record)?;
            let key = keys.owner_key(record.header).map_err(custody_error)?;
            RelWriter::verify_protected_copy(&target, header, &key)?;
        } else {
            RelWriter::verify_plain_copy(&target, id)?;
        }
        owners.update(&id);
        owners.update(&hash_file(&target)?);
        files.push(owner);
    }
    Ok((files, *owners.finalize().as_bytes()))
}

fn backup_owner_path(directory: &Path, owner: OwnerId) -> PathBuf {
    directory.join(OWNER_DIR).join(format!("{owner}.rel"))
}

fn authenticate(manifest: &Manifest, key: &[u8; 32]) -> Result<[u8; 32], ProductError> {
    let bytes = serde_json::to_vec(manifest).map_err(|_| verification())?;
    Ok(*blake3::keyed_hash(key, &bytes).as_bytes())
}

fn load_manifest<T: DeserializeOwned>(path: &Path) -> Result<T, ProductError> {
    let mut body = Vec::new();
    open_regular(path)?
        .take(MAX_MANIFEST + 1)
        .read_to_end(&mut body)
        .map_err(io_error)?;
    if body.len() as u64 > MAX_MANIFEST {
        return Err(verification());
    }
    serde_json::from_slice(&body).map_err(|_| verification())
}

fn hash_file(path: &Path) -> Result<[u8; 32], ProductError> {
    let mut hash = blake3::Hasher::new();
    io::copy(&mut open_regular(path)?, &mut hash).map_err(io_error)?;
    Ok(*hash.finalize().as_bytes())
}

fn open_regular(path: &Path) -> Result<File, ProductError> {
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
    let file = options.open(path).map_err(io_error)?;
    let metadata = file.metadata().map_err(io_error)?;
    if !metadata.is_file() {
        return Err(verification());
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(verification());
        }
    }
    Ok(file)
}

fn new_file(path: &Path) -> Result<File, ProductError> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path).map_err(io_error)
}

pub(super) fn copy_file(from: &Path, to: &Path) -> Result<(), ProductError> {
    let mut source = open_regular(from)?;
    let mut destination = new_file(to)?;
    io::copy(&mut source, &mut destination).map_err(io_error)?;
    destination.sync_all().map_err(io_error)
}

fn new_destination(path: &Path) -> Result<PathBuf, ProductError> {
    let name = path
        .file_name()
        .ok_or_else(|| ProductError::invalid("invalid backup or restore destination"))?;
    let parent = path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let destination = parent.canonicalize().map_err(io_error)?.join(name);
    match destination.symlink_metadata() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(destination),
        Err(error) => Err(io_error(error)),
        Ok(_) => Err(ProductError::new(
            ProductErrorKind::Conflict,
            "backup or restore requires a new destination",
        )),
    }
}

fn staging_directory(parent: &Path) -> Result<tempfile::TempDir, ProductError> {
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    let dir = builder
        .prefix(".reliquary-backup-")
        .tempdir_in(parent)
        .map_err(io_error)?;
    #[cfg(windows)]
    apply_windows_owner_dacl(dir.path()).map_err(io_error)?;
    Ok(dir)
}

fn create_private_directory(path: &Path) -> Result<(), ProductError> {
    let builder = fs::DirBuilder::new();
    #[cfg(unix)]
    let builder = {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = builder;
        builder.mode(0o700);
        builder
    };
    builder.create(path).map_err(io_error)?;
    #[cfg(windows)]
    apply_windows_owner_dacl(path).map_err(io_error)?;
    Ok(())
}

#[cfg(windows)]
fn apply_windows_owner_dacl(path: &Path) -> io::Result<()> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_SUCCESS, LocalFree};
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        SE_FILE_OBJECT, SetNamedSecurityInfoW,
    };
    use windows_sys::Win32::Security::{
        DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl, GetTokenInformation,
        PROTECTED_DACL_SECURITY_INFORMATION, TOKEN_QUERY, TOKEN_USER, TokenUser,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    fn utf16_nul(value: &OsStr) -> Vec<u16> {
        value.encode_wide().chain(std::iter::once(0)).collect()
    }

    unsafe {
        let mut token = ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut length = 0u32;
        GetTokenInformation(token, TokenUser, ptr::null_mut(), 0, &mut length);
        if length < std::mem::size_of::<TOKEN_USER>() as u32 {
            let err = io::Error::last_os_error();
            CloseHandle(token);
            return Err(err);
        }
        let mut buffer = vec![0usize; (length as usize).div_ceil(std::mem::size_of::<usize>())];
        if GetTokenInformation(
            token,
            TokenUser,
            buffer.as_mut_ptr().cast(),
            length,
            &mut length,
        ) == 0
        {
            let err = io::Error::last_os_error();
            CloseHandle(token);
            return Err(err);
        }
        CloseHandle(token);
        let user = &*buffer.as_ptr().cast::<TOKEN_USER>();
        let mut sid_ptr = ptr::null_mut();
        if ConvertSidToStringSidW(user.User.Sid, &mut sid_ptr) == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut units = 0;
        while *sid_ptr.add(units) != 0 {
            units += 1;
        }
        let sid = String::from_utf16_lossy(std::slice::from_raw_parts(sid_ptr, units));
        LocalFree(sid_ptr.cast());

        let sddl = format!("D:P(A;OICI;FA;;;{sid})(A;OICI;FA;;;SY)");
        let sddl_w = utf16_nul(OsStr::new(&sddl));
        let mut descriptor = ptr::null_mut();
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl_w.as_ptr(),
            1,
            &mut descriptor,
            ptr::null_mut(),
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let mut dacl_present = 0;
        let mut dacl = ptr::null_mut();
        let mut dacl_defaulted = 0;
        let ok = GetSecurityDescriptorDacl(
            descriptor,
            &mut dacl_present,
            &mut dacl,
            &mut dacl_defaulted,
        );
        if ok == 0 || dacl_present == 0 || dacl.is_null() {
            let err = io::Error::last_os_error();
            LocalFree(descriptor);
            return Err(err);
        }
        let mut target = utf16_nul(path.as_os_str());
        let status = SetNamedSecurityInfoW(
            target.as_mut_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            dacl,
            ptr::null_mut(),
        );
        LocalFree(descriptor);
        if status != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        Ok(())
    }
}

fn sync_directory(path: &Path) -> Result<(), ProductError> {
    #[cfg(unix)]
    File::open(path)
        .and_then(|directory| directory.sync_all())
        .map_err(io_error)?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn publish(
    stage: &Path,
    destination: &Path,
    owners: &[OwnerId],
    files: &[&str],
    marker: &str,
    before_commit: impl FnOnce() -> Result<(), ProductError>,
) -> Result<(), ProductError> {
    create_private_directory(destination)?;
    let directory = destination.join(OWNER_DIR);
    create_private_directory(&directory)?;
    for file in files {
        fs::hard_link(stage.join(file), destination.join(file)).map_err(io_error)?;
    }
    for owner in owners {
        fs::hard_link(
            backup_owner_path(stage, *owner),
            backup_owner_path(destination, *owner),
        )
        .map_err(io_error)?;
    }
    sync_directory(&directory)?;
    sync_directory(destination)?;
    before_commit()?;
    // The manifest commits a backup. A reviewed-only policy catalog gates a restored profile.
    fs::hard_link(stage.join(marker), destination.join(marker)).map_err(io_error)?;
    sync_directory(destination)?;
    sync_directory(destination.parent().ok_or_else(verification)?)
}

fn verification() -> ProductError {
    ProductError::new(
        ProductErrorKind::Verification,
        "protected profile backup failed verification",
    )
}
