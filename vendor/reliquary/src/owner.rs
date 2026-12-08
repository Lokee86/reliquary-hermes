use crate::{ProductError, ProductErrorKind};
use reliquary_owner_session::{
    OwnerSessionError, PassphraseProtection, PhySession, PhyWriter, ProtectedOwner, ProtectionMode,
    RelSession, RelWriter,
};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::{
    fmt,
    path::{Path, PathBuf},
    str::FromStr,
    sync::Arc,
};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct OwnerId([u8; 16]);

impl OwnerId {
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }
    pub const fn as_bytes(self) -> [u8; 16] {
        self.0
    }
}
impl fmt::Display for OwnerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}
impl FromStr for OwnerId {
    type Err = ProductError;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value.len() != 32 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(ProductError::invalid(
                "owner ID must contain 32 hexadecimal characters",
            ));
        }
        let mut bytes = [0u8; 16];
        for (index, slot) in bytes.iter_mut().enumerate() {
            *slot = u8::from_str_radix(&value[index * 2..index * 2 + 2], 16).map_err(|_| {
                ProductError::invalid("owner ID contains non-hexadecimal characters")
            })?;
        }
        Ok(Self(bytes))
    }
}
impl Serialize for OwnerId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}
impl<'de> Deserialize<'de> for OwnerId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        value.parse().map_err(serde::de::Error::custom)
    }
}
impl From<OwnerId> for reliquary_runtime_gateway::OwnerId {
    fn from(value: OwnerId) -> Self {
        Self::from_bytes(value.0)
    }
}
impl From<reliquary_runtime_gateway::OwnerId> for OwnerId {
    fn from(value: reliquary_runtime_gateway::OwnerId) -> Self {
        Self(value.as_bytes())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OwnerKind {
    Rel,
    Phylactery,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OwnerScope {
    Unspecified,
    Organization,
    Project,
    Connection,
}

impl From<reliquary_owner_session::OwnerScope> for OwnerScope {
    fn from(value: reliquary_owner_session::OwnerScope) -> Self {
        match value {
            reliquary_owner_session::OwnerScope::Unspecified => Self::Unspecified,
            reliquary_owner_session::OwnerScope::Organization => Self::Organization,
            reliquary_owner_session::OwnerScope::Project => Self::Project,
            reliquary_owner_session::OwnerScope::Connection => Self::Connection,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct OwnerInfo {
    pub format: &'static str,
    pub kind: OwnerKind,
    pub owner_id: OwnerId,
    pub scope: OwnerScope,
    pub memory_count: usize,
    pub memory_version: u64,
    pub graph_version: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub archive_version: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rel_turn_count: Option<u64>,
}

/// Readable routing metadata from the encrypted REL header.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ProtectedRelInfo {
    pub owner_id: OwnerId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub governing_profile_id: Option<String>,
    pub key_id: String,
}

impl ProtectedRelInfo {
    /// A portable REL can be unlocked directly with its owner passphrase.
    pub fn is_passphrase_protected(&self) -> bool {
        self.governing_profile_id.is_none()
    }
}

#[derive(Clone)]
pub struct Rel {
    path: Arc<PathBuf>,
    session: Arc<RelSession>,
    protection: Option<Arc<PassphraseProtection>>,
}
impl Rel {
    pub fn protected_info(
        path: impl AsRef<Path>,
    ) -> Result<Option<ProtectedRelInfo>, ProductError> {
        let protected = ProtectedOwner::inspect_with_mode(path).map_err(OwnerSessionError::from)?;
        Ok(protected.map(|(owner, mode)| ProtectedRelInfo {
            owner_id: OwnerId::from_bytes(owner.owner_id),
            governing_profile_id: match mode {
                ProtectionMode::Managed => Some(Uuid::from_bytes(owner.profile_id).to_string()),
                ProtectionMode::Passphrase => None,
            },
            key_id: Uuid::from_bytes(owner.key_id).to_string(),
        }))
    }

    /// Create a current REL at a new path with a fresh owner identity.
    pub fn create(path: impl AsRef<Path>) -> Result<Self, ProductError> {
        let writer = RelWriter::create_current_path(path.as_ref(), *Uuid::new_v4().as_bytes())?;
        drop(writer);
        Self::open(path)
    }
    pub fn open(path: impl AsRef<Path>) -> Result<Self, ProductError> {
        let path = path.as_ref().to_path_buf();
        let session = RelSession::open_path_current(&path)?;
        Ok(Self {
            path: Arc::new(path),
            session: Arc::new(session),
            protection: None,
        })
    }

    /// Create a portable encrypted REL at a new path.
    pub fn create_with_passphrase(
        path: impl AsRef<Path>,
        passphrase: &str,
    ) -> Result<Self, ProductError> {
        let path = path.as_ref();
        let protection = new_protection(*Uuid::new_v4().as_bytes(), passphrase)?;
        drop(RelWriter::create_passphrase_path(path, &protection)?);
        Self::open_unlocked(path, protection)
    }

    /// Unlock a portable REL for owner-local operations.
    pub fn open_with_passphrase(
        path: impl AsRef<Path>,
        passphrase: &str,
    ) -> Result<Self, ProductError> {
        let path = path.as_ref();
        let protection =
            PassphraseProtection::unlock(path, passphrase).map_err(OwnerSessionError::from)?;
        Self::open_unlocked(path, protection)
    }

    /// Publish an independently verified encrypted copy with the source owner ID.
    pub fn encrypt_copy(
        source: impl AsRef<Path>,
        destination: impl AsRef<Path>,
        passphrase: &str,
    ) -> Result<Self, ProductError> {
        let destination = destination.as_ref();
        if destination.try_exists()? {
            return Err(publication_collision(destination));
        }
        let writer = RelWriter::open_path_current(source)?;
        let protection = new_protection(writer.owner_id(), passphrase)?;
        let parent = destination
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let stage = tempfile::tempdir_in(parent)?;
        let candidate = stage.path().join("owner.rel");
        writer.write_passphrase_copy(&candidate, &protection)?;
        std::fs::hard_link(&candidate, destination).map_err(|error| {
            if error.kind() == std::io::ErrorKind::AlreadyExists {
                publication_collision(destination)
            } else {
                error.into()
            }
        })?;
        #[cfg(unix)]
        std::fs::File::open(parent)?.sync_all()?;
        Self::open_unlocked(destination, protection)
    }

    fn open_unlocked(path: &Path, protection: PassphraseProtection) -> Result<Self, ProductError> {
        Self::open_protected(path, Arc::new(protection))
    }

    pub(crate) fn open_protected(
        path: &Path,
        protection: Arc<PassphraseProtection>,
    ) -> Result<Self, ProductError> {
        let session = RelSession::open_protected_path(path, protection.owner(), protection.key())?;
        Ok(Self {
            path: Arc::new(path.to_path_buf()),
            session: Arc::new(session),
            protection: Some(protection),
        })
    }

    pub(crate) fn passphrase_protection(&self) -> Option<&Arc<PassphraseProtection>> {
        self.protection.as_ref()
    }

    pub fn verify(path: impl AsRef<Path>) -> Result<OwnerInfo, ProductError> {
        Self::open(path)?.info()
    }

    /// Read with a shared REL lease that is released when the callback returns.
    pub fn read<T>(
        path: impl AsRef<Path>,
        read: impl FnOnce(&RelRead<'_>) -> Result<T, ProductError>,
    ) -> Result<T, ProductError> {
        RelSession::with_scoped_read(path, |session| read(&RelRead { session }))?
    }

    /// Unlock and inspect a portable REL under a scoped reader lease.
    pub fn read_with_passphrase<T>(
        path: impl AsRef<Path>,
        passphrase: &str,
        read: impl FnOnce(&RelRead<'_>) -> Result<T, ProductError>,
    ) -> Result<T, ProductError> {
        let path = path.as_ref();
        let protection =
            PassphraseProtection::unlock(path, passphrase).map_err(OwnerSessionError::from)?;
        RelSession::with_protected_scoped_read(
            path,
            protection.owner(),
            protection.key(),
            |session| read(&RelRead { session }),
        )?
    }

    pub fn repair_tail_with_passphrase(
        path: impl AsRef<Path>,
        passphrase: &str,
    ) -> Result<bool, ProductError> {
        let path = path.as_ref();
        let protection =
            PassphraseProtection::unlock(path, passphrase).map_err(OwnerSessionError::from)?;
        let plan =
            RelWriter::prepare_protected_tail_repair(path, protection.owner(), protection.key())?;
        if let Some(plan) = plan {
            plan.apply()?;
            return Ok(true);
        }
        Ok(false)
    }

    pub fn owner_id(&self) -> OwnerId {
        OwnerId::from_bytes(self.session.owner_id())
    }
    pub fn path(&self) -> &Path {
        &self.path
    }
    pub fn info(&self) -> Result<OwnerInfo, ProductError> {
        RelRead {
            session: self.session(),
        }
        .info()
    }

    pub(crate) fn session(&self) -> &RelSession {
        &self.session
    }

    pub(crate) fn read_view(&self) -> RelRead<'_> {
        RelRead {
            session: self.session(),
        }
    }
}

fn new_protection(owner: [u8; 16], passphrase: &str) -> Result<PassphraseProtection, ProductError> {
    if passphrase.is_empty() {
        return Err(ProductError::invalid("empty REL passphrase"));
    }
    Ok(PassphraseProtection::create(owner, passphrase).map_err(OwnerSessionError::from)?)
}

/// Local read access for the lifetime of a single scoped operation.
pub struct RelRead<'a> {
    pub(crate) session: &'a RelSession,
}

impl RelRead<'_> {
    pub fn owner_id(&self) -> OwnerId {
        OwnerId::from_bytes(self.session.owner_id())
    }

    pub fn info(&self) -> Result<OwnerInfo, ProductError> {
        Ok(OwnerInfo {
            format: "2.1",
            kind: OwnerKind::Rel,
            owner_id: self.owner_id(),
            scope: self.session.scope().into(),
            memory_count: count_rel(self.session)?,
            memory_version: self.session.memory_version(),
            graph_version: self.session.graph_version(),
            archive_version: Some(self.session.archive_version()),
            rel_turn_count: Some(self.session.rel_turn_count()),
        })
    }
}

#[derive(Clone)]
pub struct Phylactery {
    path: Arc<PathBuf>,
    session: Arc<PhySession>,
}
impl Phylactery {
    pub fn create(path: impl AsRef<Path>) -> Result<Self, ProductError> {
        let writer = PhyWriter::create_path(path.as_ref(), *Uuid::new_v4().as_bytes())?;
        drop(writer);
        Self::open(path)
    }
    pub fn open(path: impl AsRef<Path>) -> Result<Self, ProductError> {
        let path = path.as_ref().to_path_buf();
        let session = PhySession::open_path_current(&path)?;
        Ok(Self {
            path: Arc::new(path),
            session: Arc::new(session),
        })
    }
    pub fn verify(path: impl AsRef<Path>) -> Result<OwnerInfo, ProductError> {
        Self::open(path)?.info()
    }
    pub fn owner_id(&self) -> OwnerId {
        OwnerId::from_bytes(self.session.owner_id())
    }
    pub fn path(&self) -> &Path {
        &self.path
    }
    pub fn info(&self) -> Result<OwnerInfo, ProductError> {
        Ok(OwnerInfo {
            format: "2.1",
            kind: OwnerKind::Phylactery,
            owner_id: self.owner_id(),
            scope: OwnerScope::Unspecified,
            memory_count: count_phy(&self.session)?,
            memory_version: self.session.memory_version(),
            graph_version: self.session.graph_version(),
            archive_version: None,
            rel_turn_count: None,
        })
    }
    pub(crate) fn session(&self) -> &PhySession {
        &self.session
    }
}

fn count_rel(session: &RelSession) -> Result<usize, ProductError> {
    let mut after = None;
    let mut count = 0;
    loop {
        let (_, page) = session.memory_ids_page(after, 128)?;
        if page.is_empty() {
            break;
        }
        count += page.len();
        after = page.last().copied();
        if page.len() < 128 {
            break;
        }
    }
    Ok(count)
}
fn count_phy(session: &PhySession) -> Result<usize, ProductError> {
    let mut after = None;
    let mut count = 0;
    loop {
        let (_, page) = session.memory_ids_page(after, 128)?;
        if page.is_empty() {
            break;
        }
        count += page.len();
        after = page.last().copied();
        if page.len() < 128 {
            break;
        }
    }
    Ok(count)
}

pub(crate) fn publication_collision(path: &Path) -> ProductError {
    ProductError::new(
        ProductErrorKind::PublicationCollision,
        format!("destination already exists: {}", path.display()),
    )
}
