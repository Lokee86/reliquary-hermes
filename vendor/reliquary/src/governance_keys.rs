//! Service-side custody for protected REL keys.
//!
//! Authorization and the registered owner identity come from the governing
//! profile. This catalog serializes the keyring lifecycle across processes.

use chacha20poly1305::{KeyInit, Tag, XChaCha20Poly1305, XNonce, aead::AeadInPlace};
use reliquary_owner_session::{ProtectedOwner, ProtectionKey};
use reliquary_switchboard::{MasterKeyError, ProfileWrappingKeyStore};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, backup::Backup,
    params,
};
use std::{
    fmt, io,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use zeroize::Zeroizing;

#[cfg(any(test, feature = "test-support"))]
mod fixture;
#[cfg(any(test, feature = "test-support"))]
pub(crate) use fixture::TestKeyStore;
mod owner_files;
mod profile_backup;
pub(crate) use owner_files::OwnerFile;

pub(crate) const CATALOG_NAME: &str = "protected-keys.sqlite3";
const APPLICATION_ID: i32 = 0x524c_4b31;
const FORMAT_VERSION: i32 = 1;
const NONCE_LEN: usize = 24;
const KEY_LEN: usize = 32;
const ENVELOPE_LEN: usize = NONCE_LEN + KEY_LEN + 16;
type Id = [u8; 16];
type SecretKey = Zeroizing<[u8; KEY_LEN]>;
type Envelope = [u8; ENVELOPE_LEN];

const SCHEMA: &str = "
    CREATE TABLE key_profile (
        singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
        profile_id BLOB NOT NULL CHECK (length(profile_id) = 16),
        active_id BLOB CHECK (length(active_id) = 16),
        verifier BLOB CHECK (length(verifier) = 32),
        recovery BLOB CHECK (length(recovery) = 72),
        pending_id BLOB CHECK (length(pending_id) = 16),
        retired_id BLOB CHECK (length(retired_id) = 16),
        CHECK ((active_id IS NULL) = (verifier IS NULL)),
        CHECK ((active_id IS NULL) = (recovery IS NULL)),
        CHECK (retired_id IS NULL OR active_id IS NOT NULL),
        CHECK (pending_id IS NULL OR retired_id IS NULL),
        CHECK (pending_id <> active_id),
        CHECK (retired_id <> active_id)
    ) STRICT;
    CREATE TABLE owner_key (
        key_id BLOB PRIMARY KEY CHECK (length(key_id) = 16),
        owner_id BLOB NOT NULL CHECK (length(owner_id) = 16),
        wrapped BLOB NOT NULL CHECK (length(wrapped) = 72)
    ) STRICT;
    CREATE TABLE owner_file (
        owner_id BLOB PRIMARY KEY CHECK (length(owner_id) = 16),
        key_id BLOB UNIQUE NOT NULL REFERENCES owner_key (key_id),
        witness BLOB,
        installed INTEGER NOT NULL CHECK (installed IN (0, 1)),
        CHECK (installed = 0 OR witness IS NOT NULL)
    ) STRICT;
";

#[derive(Debug)]
pub(crate) enum KeyCustodyError {
    Unprovisioned,
    ProfileMismatch,
    OwnerKeyMissing,
    WrappingKeyMissing,
    Authentication,
    InvalidCatalog,
    InvalidRecoverySecret,
    GenerationChanged,
    Entropy,
    OsStore(MasterKeyError),
    Sql(rusqlite::Error),
    Io(io::ErrorKind),
}

impl fmt::Display for KeyCustodyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::Unprovisioned => "the service profile's wrapping key has not been provisioned",
            Self::ProfileMismatch => "the protected key identity belongs to another profile",
            Self::OwnerKeyMissing => "the registered protected REL key is missing",
            Self::WrappingKeyMissing => {
                "the profile wrapping key is missing from the OS credential store"
            }
            Self::Authentication => "protected key material failed authentication",
            Self::InvalidCatalog => "the protected key catalog has an invalid format",
            Self::InvalidRecoverySecret => "invalid owner recovery secret encoding",
            Self::GenerationChanged => "the profile wrapping key changed before rotation",
            Self::Entropy => "protected key entropy is unavailable",
            Self::OsStore(error) => return write!(f, "profile credential store failed ({error})"),
            Self::Sql(_) => "the protected key catalog operation failed",
            Self::Io(kind) => return write!(f, "protected key catalog I/O failed ({kind})"),
        };
        f.write_str(message)
    }
}

impl std::error::Error for KeyCustodyError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Sql(error) => Some(error),
            Self::OsStore(error) => Some(error),
            _ => None,
        }
    }
}

impl From<MasterKeyError> for KeyCustodyError {
    fn from(error: MasterKeyError) -> Self {
        Self::OsStore(error)
    }
}

impl From<rusqlite::Error> for KeyCustodyError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sql(error)
    }
}

impl From<io::Error> for KeyCustodyError {
    fn from(error: io::Error) -> Self {
        Self::Io(error.kind())
    }
}

/// Independent owner-held secret. The caller receives it through trusted
/// local input or output and holds it apart from the backup.
pub(crate) struct RecoverySecret(SecretKey);

impl RecoverySecret {
    pub(crate) fn generate() -> Result<Self, KeyCustodyError> {
        random_key().map(Self)
    }

    pub(crate) fn from_hex(encoded: &str) -> Result<Self, KeyCustodyError> {
        let mut key = SecretKey::new([0; KEY_LEN]);
        hex::decode_to_slice(encoded, &mut *key)
            .map_err(|_| KeyCustodyError::InvalidRecoverySecret)?;
        Ok(Self(key))
    }

    pub(crate) fn with_hex<T>(&self, deliver_local: impl FnOnce(&str) -> T) -> T {
        let encoded = Zeroizing::new(hex::encode(&*self.0));
        deliver_local(&encoded)
    }
}

/// The encrypted recovery payload is durable in the same snapshot as its
/// wrapped key records. Its generation is safe to use as a rotation precondition.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct RecoveryBundle {
    wrapping_id: Id,
    sealed: Envelope,
}

impl RecoveryBundle {
    pub(crate) fn wrapping_id(&self) -> Id {
        self.wrapping_id
    }
}

pub(crate) struct RotationOutcome {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) recovery_bundle: RecoveryBundle,
    pub(crate) retirement_pending: bool,
}

pub(crate) trait WrappingKeyStore: Send + Sync {
    fn load(&self, profile: Id, generation: Id) -> Result<Option<SecretKey>, MasterKeyError>;
    fn install(&self, profile: Id, generation: Id, key: &SecretKey) -> Result<(), MasterKeyError>;
    fn delete(&self, profile: Id, generation: Id) -> Result<(), MasterKeyError>;
}

impl WrappingKeyStore for ProfileWrappingKeyStore {
    fn load(&self, profile: Id, generation: Id) -> Result<Option<SecretKey>, MasterKeyError> {
        Self::load(profile, generation)
    }

    fn install(&self, profile: Id, generation: Id, key: &SecretKey) -> Result<(), MasterKeyError> {
        Self::install(profile, generation, key)
    }

    fn delete(&self, profile: Id, generation: Id) -> Result<(), MasterKeyError> {
        Self::delete(profile, generation)
    }
}

pub(crate) struct ProfileKeys {
    profile: Id,
    path: PathBuf,
    store: Arc<dyn WrappingKeyStore>,
}

impl ProfileKeys {
    /// The caller supplies an existing, service-account-only directory.
    pub(crate) fn open(directory: &Path, profile: Id) -> Result<Self, KeyCustodyError> {
        Self::with_store(directory, profile, Arc::new(ProfileWrappingKeyStore))
    }

    pub(crate) fn with_store(
        directory: &Path,
        profile: Id,
        store: Arc<dyn WrappingKeyStore>,
    ) -> Result<Self, KeyCustodyError> {
        let directory = directory.canonicalize()?;
        if !directory.is_dir() {
            return Err(KeyCustodyError::Io(io::ErrorKind::NotADirectory));
        }
        Ok(Self {
            profile,
            path: directory.join(CATALOG_NAME),
            store,
        })
    }

    /// Explicit provisioning runs under the service account, including in a
    /// headless deployment. Ordinary opens never install or replace a key.
    pub(crate) fn provision(
        &self,
        secret: &RecoverySecret,
    ) -> Result<RecoveryBundle, KeyCustodyError> {
        let mut connection = self.connect(true)?;
        let tx = immediate(&mut connection)?;
        self.initialize(&tx)?;
        let state = self.state(&tx)?;
        if let Some(active) = state.active {
            self.confirm_recovery(active, secret)?;
            return Ok(active.bundle);
        }
        self.reserve_pending(&tx, state.pending)?;
        tx.commit()?;

        let tx = immediate(&mut connection)?;
        let state = self.state(&tx)?;
        if let Some(active) = state.active {
            self.confirm_recovery(active, secret)?;
            return Ok(active.bundle);
        }
        let pending = state.pending.ok_or(KeyCustodyError::InvalidCatalog)?;
        let wrapping = self.load_or_install_pending(pending)?;
        let bundle = self.promote(&tx, pending, &wrapping, secret, None)?;
        tx.commit()?;
        Ok(bundle)
    }

    /// Allocate a fresh version for a new protected owner or a verified data
    /// key rewrite. The caller publishes its descriptor with the new file.
    pub(crate) fn allocate_owner_key(
        &self,
        owner_id: Id,
    ) -> Result<(ProtectedOwner, ProtectionKey), KeyCustodyError> {
        let mut connection = self.connect(false)?;
        let tx = immediate(&mut connection)?;
        let active = self.state(&tx)?.active()?;
        let wrapping = self.wrapping_key(active)?;
        let owner = ProtectedOwner {
            profile_id: self.profile,
            owner_id,
            key_id: random_id()?,
        };
        let key = random_key()?;
        let wrapped = seal(
            &wrapping,
            &owner_binding(owner, active.bundle.wrapping_id),
            &key,
        )?;
        tx.execute(
            "INSERT INTO owner_key (key_id, owner_id, wrapped) VALUES (?1, ?2, ?3)",
            params![owner.key_id, owner.owner_id, wrapped],
        )?;
        tx.commit()?;
        Ok((owner, ProtectionKey::from_bytes(*key)))
    }

    pub(crate) fn owner_key(
        &self,
        owner: ProtectedOwner,
    ) -> Result<ProtectionKey, KeyCustodyError> {
        self.owner_data_key(owner)
            .map(|key| ProtectionKey::from_bytes(*key))
    }

    pub(crate) fn context_delivery_key(
        &self,
        owner: ProtectedOwner,
    ) -> Result<SecretKey, KeyCustodyError> {
        let owner_key = self.owner_data_key(owner)?;
        Ok(Zeroizing::new(blake3::derive_key(
            "Reliquary protected REL Context delivery version 1",
            owner_key.as_ref(),
        )))
    }

    fn owner_data_key(&self, owner: ProtectedOwner) -> Result<SecretKey, KeyCustodyError> {
        if owner.profile_id != self.profile {
            return Err(KeyCustodyError::ProfileMismatch);
        }
        let mut connection = self.connect(false)?;
        let tx = immediate(&mut connection)?;
        let active = self.state(&tx)?.active()?;
        let wrapped = tx
            .query_row(
                "SELECT wrapped FROM owner_key WHERE key_id = ?1 AND owner_id = ?2",
                params![owner.key_id, owner.owner_id],
                |row| row.get::<_, Envelope>(0),
            )
            .optional()?
            .ok_or(KeyCustodyError::OwnerKeyMissing)?;
        let wrapping = self.wrapping_key(active)?;
        unseal(
            &wrapping,
            &owner_binding(owner, active.bundle.wrapping_id),
            &wrapped,
        )
    }

    pub(crate) fn recovery_bundle(&self) -> Result<RecoveryBundle, KeyCustodyError> {
        let connection = self.connect(false)?;
        Ok(self.state(&connection)?.active()?.bundle)
    }

    /// The owner-local service path may restore a missing key from the bundle
    /// in a restored catalog. Authenticate the identity and all wrapped rows
    /// before installing it, leaving existing credentials alone on failure.
    pub(crate) fn restore_wrapping_key(
        &self,
        secret: &RecoverySecret,
    ) -> Result<(), KeyCustodyError> {
        let mut connection = self.connect(false)?;
        let tx = immediate(&mut connection)?;
        let active = self.state(&tx)?.active()?;
        let wrapping = self.recover(active, secret)?;
        self.check_keys(&tx, active, &wrapping)?;
        self.store
            .install(self.profile, active.bundle.wrapping_id, &wrapping)?;
        Ok(())
    }

    pub(crate) fn rotate_wrapping_key(
        &self,
        expected: Id,
        secret: &RecoverySecret,
    ) -> Result<RotationOutcome, KeyCustodyError> {
        self.retire_previous_wrapping_key()?;
        let mut connection = self.connect(false)?;
        let tx = immediate(&mut connection)?;
        let state = self.state(&tx)?;
        let active = state.active()?;
        if active.bundle.wrapping_id != expected {
            return Err(KeyCustodyError::GenerationChanged);
        }
        self.confirm_recovery(active, secret)?;
        self.reserve_pending(&tx, state.pending)?;
        tx.commit()?;

        let tx = immediate(&mut connection)?;
        let state = self.state(&tx)?;
        let active = state.active()?;
        if active.bundle.wrapping_id != expected {
            return Err(KeyCustodyError::GenerationChanged);
        }
        let old = self.confirm_recovery(active, secret)?;
        let pending = state.pending.ok_or(KeyCustodyError::InvalidCatalog)?;
        let new = self.load_or_install_pending(pending)?;
        {
            // Finish reading the sealed rows before modifying their table.
            let mut rows =
                tx.prepare("SELECT key_id, owner_id, wrapped FROM owner_key ORDER BY key_id")?;
            let keys = rows
                .query_map([], |row| self.owner_row(row))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut rewrap = tx.prepare("UPDATE owner_key SET wrapped = ?1 WHERE key_id = ?2")?;
            for (owner, wrapped) in keys {
                let key = unseal(&old, &owner_binding(owner, expected), &wrapped)?;
                let wrapped = seal(&new, &owner_binding(owner, pending), &key)?;
                rewrap.execute(params![wrapped, owner.key_id])?;
            }
        }
        let recovery_bundle = self.promote(&tx, pending, &new, secret, Some(expected))?;
        tx.commit()?;

        let retirement_pending = self.retire_previous_wrapping_key().is_err();
        Ok(RotationOutcome {
            recovery_bundle,
            retirement_pending,
        })
    }

    /// Rotation publication commits before old credential retirement. A
    /// restart can repeat retirement without changing the current generation.
    pub(crate) fn retire_previous_wrapping_key(&self) -> Result<(), KeyCustodyError> {
        let mut connection = self.connect(false)?;
        let tx = immediate(&mut connection)?;
        let state = self.state(&tx)?;
        if let Some(retired) = state.retired {
            self.wrapping_key(state.active()?)?;
            self.store.delete(self.profile, retired)?;
            tx.execute("UPDATE key_profile SET retired_id = NULL", [])?;
            tx.commit()?;
        }
        Ok(())
    }

    /// Create a self-contained, verified key snapshot. Only the active
    /// wrapping generation and its recovery bundle belong in a backup.
    pub(crate) fn backup_to(&self, destination: &Path) -> Result<(), KeyCustodyError> {
        let mut source = self.connect(false)?;
        let tx = immediate(&mut source)?;
        let active = self.state(&tx)?.active()?;
        let wrapping = self.wrapping_key(active)?;
        let reader = self.connect(false)?;
        let parent = destination
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let staged = tempfile::NamedTempFile::new_in(parent)?;
        {
            let mut copy = Connection::open(staged.path())?;
            Backup::new(&reader, &mut copy)?.run_to_completion(
                128,
                Duration::from_millis(5),
                None,
            )?;
            copy.execute_batch("PRAGMA journal_mode = DELETE; PRAGMA trusted_schema = OFF;")?;
            copy.execute(
                "UPDATE key_profile SET pending_id = NULL, retired_id = NULL",
                [],
            )?;
            let copied = self.state(&copy)?.active()?;
            if copied.bundle != active.bundle {
                return Err(KeyCustodyError::InvalidCatalog);
            }
            self.check_keys(&copy, copied, &wrapping)?;
            if copy.query_row("PRAGMA quick_check", [], |row| row.get::<_, String>(0))? != "ok" {
                return Err(KeyCustodyError::InvalidCatalog);
            }
        }
        staged.as_file().sync_all()?;
        staged
            .persist_noclobber(destination)
            .map_err(|error| error.error)?;
        #[cfg(unix)]
        std::fs::File::open(parent)?.sync_all()?;
        Ok(())
    }

    fn connect(&self, create: bool) -> Result<Connection, KeyCustodyError> {
        if !create {
            match self.path.symlink_metadata() {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return Err(KeyCustodyError::Unprovisioned);
                }
                Err(error) => return Err(error.into()),
                Ok(metadata) if !metadata.is_file() => return Err(KeyCustodyError::InvalidCatalog),
                Ok(_) => {}
            }
        }
        let mut flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW;
        if create {
            flags |= OpenFlags::SQLITE_OPEN_CREATE;
        }
        let connection = Connection::open_with_flags(&self.path, flags)?;
        connection.busy_timeout(Duration::from_secs(5))?;
        connection.execute_batch(
            "PRAGMA foreign_keys = ON; PRAGMA trusted_schema = OFF; PRAGMA synchronous = FULL;",
        )?;
        Ok(connection)
    }

    fn initialize(&self, tx: &Transaction<'_>) -> Result<(), KeyCustodyError> {
        let (application, version) = catalog_format(tx)?;
        if (application, version) != (0, 0) {
            return check_format(application, version);
        }
        let occupied: bool =
            tx.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema)", [], |row| {
                row.get(0)
            })?;
        if occupied {
            return Err(KeyCustodyError::InvalidCatalog);
        }
        tx.pragma_update(None, "application_id", APPLICATION_ID)?;
        tx.pragma_update(None, "user_version", FORMAT_VERSION)?;
        tx.execute_batch(SCHEMA)?;
        tx.execute(
            "INSERT INTO key_profile (singleton, profile_id) VALUES (1, ?1)",
            params![self.profile],
        )?;
        Ok(())
    }

    fn state(&self, connection: &Connection) -> Result<CatalogState, KeyCustodyError> {
        let (application, version) = catalog_format(connection)?;
        check_format(application, version)?;
        let (profile, wrapping_id, verifier, sealed, pending, retired) = connection.query_row(
            "SELECT profile_id, active_id, verifier, recovery, pending_id, retired_id FROM key_profile WHERE singleton = 1",
            [],
            |row| Ok((row.get::<_, Id>(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?)),
        )?;
        if profile != self.profile {
            return Err(KeyCustodyError::ProfileMismatch);
        }
        let active = match (wrapping_id, verifier, sealed) {
            (Some(wrapping_id), Some(verifier), Some(sealed)) => Some(ActiveKey {
                bundle: RecoveryBundle {
                    wrapping_id,
                    sealed,
                },
                verifier,
            }),
            (None, None, None) => None,
            _ => return Err(KeyCustodyError::InvalidCatalog),
        };
        Ok(CatalogState {
            active,
            pending,
            retired,
        })
    }

    fn reserve_pending(
        &self,
        tx: &Transaction<'_>,
        pending: Option<Id>,
    ) -> Result<(), KeyCustodyError> {
        if pending.is_none() {
            tx.execute(
                "UPDATE key_profile SET pending_id = ?1",
                params![random_id()?],
            )?;
        }
        Ok(())
    }

    fn load_or_install_pending(&self, pending: Id) -> Result<SecretKey, KeyCustodyError> {
        if let Some(key) = self.store.load(self.profile, pending)? {
            return Ok(key);
        }
        let key = random_key()?;
        self.store.install(self.profile, pending, &key)?;
        Ok(key)
    }

    fn promote(
        &self,
        tx: &Transaction<'_>,
        pending: Id,
        wrapping: &SecretKey,
        secret: &RecoverySecret,
        retired: Option<Id>,
    ) -> Result<RecoveryBundle, KeyCustodyError> {
        let sealed = seal(
            &secret.0,
            &profile_binding(b"RELREC01", self.profile, pending),
            wrapping,
        )?;
        let verifier = self.verifier(pending, wrapping);
        tx.execute(
            "UPDATE key_profile SET active_id = ?1, verifier = ?2, recovery = ?3, pending_id = NULL, retired_id = ?4",
            params![pending, verifier, sealed, retired],
        )?;
        Ok(RecoveryBundle {
            wrapping_id: pending,
            sealed,
        })
    }

    fn wrapping_key(&self, active: ActiveKey) -> Result<SecretKey, KeyCustodyError> {
        let wrapping = self
            .store
            .load(self.profile, active.bundle.wrapping_id)?
            .ok_or(KeyCustodyError::WrappingKeyMissing)?;
        self.verify_wrapping(active, &wrapping)?;
        Ok(wrapping)
    }

    fn recover(
        &self,
        active: ActiveKey,
        secret: &RecoverySecret,
    ) -> Result<SecretKey, KeyCustodyError> {
        let wrapping = unseal(
            &secret.0,
            &profile_binding(b"RELREC01", self.profile, active.bundle.wrapping_id),
            &active.bundle.sealed,
        )?;
        self.verify_wrapping(active, &wrapping)?;
        Ok(wrapping)
    }

    fn confirm_recovery(
        &self,
        active: ActiveKey,
        secret: &RecoverySecret,
    ) -> Result<SecretKey, KeyCustodyError> {
        let recovered = self.recover(active, secret)?;
        let stored = self.wrapping_key(active)?;
        if !bool::from(subtle::ConstantTimeEq::ct_eq(
            stored.as_slice(),
            recovered.as_slice(),
        )) {
            return Err(KeyCustodyError::Authentication);
        }
        Ok(stored)
    }

    fn verify_wrapping(
        &self,
        active: ActiveKey,
        wrapping: &SecretKey,
    ) -> Result<(), KeyCustodyError> {
        if !bool::from(subtle::ConstantTimeEq::ct_eq(
            self.verifier(active.bundle.wrapping_id, wrapping)
                .as_slice(),
            active.verifier.as_slice(),
        )) {
            return Err(KeyCustodyError::Authentication);
        }
        Ok(())
    }

    fn verifier(&self, wrapping_id: Id, wrapping: &SecretKey) -> [u8; 32] {
        *blake3::keyed_hash(
            wrapping,
            &profile_binding(b"RELKEY01", self.profile, wrapping_id),
        )
        .as_bytes()
    }

    fn check_keys(
        &self,
        connection: &Connection,
        active: ActiveKey,
        wrapping: &SecretKey,
    ) -> Result<(), KeyCustodyError> {
        self.verify_wrapping(active, wrapping)?;
        let mut statement =
            connection.prepare("SELECT key_id, owner_id, wrapped FROM owner_key")?;
        let mut keys = statement.query([])?;
        while let Some(row) = keys.next()? {
            let (owner, wrapped) = self.owner_row(row)?;
            unseal(
                wrapping,
                &owner_binding(owner, active.bundle.wrapping_id),
                &wrapped,
            )?;
        }
        Ok(())
    }

    fn owner_row(&self, row: &rusqlite::Row<'_>) -> rusqlite::Result<(ProtectedOwner, Envelope)> {
        let owner = ProtectedOwner {
            profile_id: self.profile,
            key_id: row.get(0)?,
            owner_id: row.get(1)?,
        };
        Ok((owner, row.get(2)?))
    }
}

#[derive(Clone, Copy)]
struct ActiveKey {
    bundle: RecoveryBundle,
    verifier: [u8; 32],
}

struct CatalogState {
    active: Option<ActiveKey>,
    pending: Option<Id>,
    retired: Option<Id>,
}

impl CatalogState {
    fn active(&self) -> Result<ActiveKey, KeyCustodyError> {
        self.active.ok_or(KeyCustodyError::Unprovisioned)
    }
}

fn immediate(connection: &mut Connection) -> rusqlite::Result<Transaction<'_>> {
    connection.transaction_with_behavior(TransactionBehavior::Immediate)
}

fn catalog_format(connection: &Connection) -> rusqlite::Result<(i32, i32)> {
    Ok((
        connection.pragma_query_value(None, "application_id", |row| row.get(0))?,
        connection.pragma_query_value(None, "user_version", |row| row.get(0))?,
    ))
}

fn check_format(application: i32, version: i32) -> Result<(), KeyCustodyError> {
    if (application, version) != (APPLICATION_ID, FORMAT_VERSION) {
        return Err(KeyCustodyError::InvalidCatalog);
    }
    Ok(())
}

fn random_id() -> Result<Id, KeyCustodyError> {
    let mut id = [0; 16];
    getrandom::fill(&mut id).map_err(|_| KeyCustodyError::Entropy)?;
    Ok(uuid::Builder::from_random_bytes(id)
        .into_uuid()
        .into_bytes())
}

fn random_key() -> Result<SecretKey, KeyCustodyError> {
    let mut key = SecretKey::new([0; KEY_LEN]);
    getrandom::fill(&mut *key).map_err(|_| KeyCustodyError::Entropy)?;
    Ok(key)
}

fn profile_binding(domain: &[u8; 8], profile: Id, wrapping: Id) -> [u8; 40] {
    let mut binding = [0; 40];
    binding[..8].copy_from_slice(domain);
    binding[8..24].copy_from_slice(&profile);
    binding[24..].copy_from_slice(&wrapping);
    binding
}

fn owner_binding(owner: ProtectedOwner, wrapping: Id) -> [u8; 72] {
    let mut binding = [0; 72];
    binding[..40].copy_from_slice(&profile_binding(b"RELDEK01", owner.profile_id, wrapping));
    binding[40..56].copy_from_slice(&owner.owner_id);
    binding[56..].copy_from_slice(&owner.key_id);
    binding
}

fn seal(
    key: &SecretKey,
    binding: &[u8],
    material: &[u8; KEY_LEN],
) -> Result<Envelope, KeyCustodyError> {
    let cipher = XChaCha20Poly1305::new((&**key).into());
    let mut nonce = [0; NONCE_LEN];
    getrandom::fill(&mut nonce).map_err(|_| KeyCustodyError::Entropy)?;
    let mut data = Zeroizing::new(*material);
    let tag = cipher
        .encrypt_in_place_detached(XNonce::from_slice(&nonce), binding, &mut *data)
        .map_err(|_| KeyCustodyError::Authentication)?;
    let mut sealed = [0; ENVELOPE_LEN];
    sealed[..NONCE_LEN].copy_from_slice(&nonce);
    sealed[NONCE_LEN..NONCE_LEN + KEY_LEN].copy_from_slice(&*data);
    sealed[NONCE_LEN + KEY_LEN..].copy_from_slice(&tag);
    Ok(sealed)
}

fn unseal(
    key: &SecretKey,
    binding: &[u8],
    sealed: &Envelope,
) -> Result<SecretKey, KeyCustodyError> {
    let cipher = XChaCha20Poly1305::new((&**key).into());
    let nonce = XNonce::from_slice(&sealed[..NONCE_LEN]);
    let tag = Tag::from_slice(&sealed[NONCE_LEN + KEY_LEN..]);
    let mut data = SecretKey::new([0; KEY_LEN]);
    data.copy_from_slice(&sealed[NONCE_LEN..NONCE_LEN + KEY_LEN]);
    cipher
        .decrypt_in_place_detached(nonce, binding, &mut *data, tag)
        .map_err(|_| KeyCustodyError::Authentication)?;
    Ok(data)
}

#[cfg(test)]
mod tests;
