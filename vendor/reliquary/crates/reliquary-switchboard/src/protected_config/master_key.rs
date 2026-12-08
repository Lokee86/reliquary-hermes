use ring::digest::{Context, SHA256};
use ring::rand::{SecureRandom, SystemRandom};
use std::fmt;
use std::path::Path;
use zeroize::Zeroizing;

pub(crate) type MasterKey = Zeroizing<[u8; 32]>;

const CONFIG_SERVICE: &str = "reliquary.master-key.v1";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MasterKeyError {
    Missing,
    StoreUnavailable,
    WriteRejected,
    InvalidMaterial,
    Changed,
    Entropy,
    Migration(&'static str),
}

impl fmt::Display for MasterKeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing => f.write_str("master key is missing for this encrypted configuration"),
            Self::StoreUnavailable => f.write_str("OS credential store is unavailable"),
            Self::WriteRejected => {
                f.write_str("OS credential store did not persist the master key")
            }
            Self::InvalidMaterial => {
                f.write_str("OS credential store contains an invalid master key")
            }
            Self::Changed => f.write_str("master key changed after opening the configuration"),
            Self::Entropy => f.write_str("master-key entropy is unavailable"),
            Self::Migration(reason) => write!(f, "legacy master-key migration failed ({reason})"),
        }
    }
}

impl std::error::Error for MasterKeyError {}

pub(super) fn account(path: &Path) -> String {
    #[cfg(any(windows, target_os = "macos"))]
    if let Some(text) = path.to_str() {
        return hash_account_bytes(text.to_lowercase().as_bytes());
    }
    raw_account(path)
}

fn raw_account(path: &Path) -> String {
    hash_account_bytes(path.as_os_str().as_encoded_bytes())
}

fn hash_account_bytes(bytes: &[u8]) -> String {
    let mut hash = Context::new(&SHA256);
    hash.update(b"reliquary/master-key/v1\0");
    hash.update(bytes);
    hex::encode(hash.finish())
}

pub(super) fn generate() -> Result<MasterKey, MasterKeyError> {
    let mut key = MasterKey::new([0; 32]);
    SystemRandom::new()
        .fill(&mut *key)
        .map_err(|_| MasterKeyError::Entropy)?;
    Ok(key)
}

pub(super) fn load(path: &Path) -> Result<Option<MasterKey>, MasterKeyError> {
    let canonical = account(path);
    if let Some(key) = load_account(&canonical)? {
        return Ok(Some(key));
    }
    let legacy = raw_account(path);
    if legacy != canonical {
        return load_account(&legacy);
    }
    Ok(None)
}

fn load_account(account: &str) -> Result<Option<MasterKey>, MasterKeyError> {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(result) = mock::load(account) {
        return decode(result?);
    }
    decode(os::load(CONFIG_SERVICE, account)?)
}

fn decode(bytes: Option<Zeroizing<Vec<u8>>>) -> Result<Option<MasterKey>, MasterKeyError> {
    bytes
        .map(|bytes| {
            if bytes.len() != 32 {
                return Err(MasterKeyError::InvalidMaterial);
            }
            let mut key = MasterKey::new([0; 32]);
            key.copy_from_slice(&bytes);
            Ok(key)
        })
        .transpose()
}

pub(super) fn same(left: &MasterKey, right: &MasterKey) -> bool {
    let mut diff = 0u8;
    for (&a, &b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    std::hint::black_box(diff) == 0
}

/// The caller holds the configuration's write lock and has checked for absence.
pub(super) fn store_new(path: &Path, key: &MasterKey) -> Result<MasterKey, MasterKeyError> {
    let account = account(path);
    write(&account, key)?;
    match load(path)? {
        Some(stored) if same(&stored, key) => Ok(stored),
        _ => Err(MasterKeyError::WriteRejected),
    }
}

fn write(account: &str, key: &MasterKey) -> Result<(), MasterKeyError> {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(result) = mock::write(account, key) {
        return result;
    }
    os::write(CONFIG_SERVICE, account, key)
}

#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
mod os {
    use super::{MasterKey, MasterKeyError, Zeroizing};

    fn entry(service: &str, account: &str) -> Result<keyring::Entry, MasterKeyError> {
        // Select the compiled platform backend directly, independent of global
        // keyring builder overrides by other libraries in the same process.
        keyring::default::default_credential_builder()
            .build(None, service, account)
            .map(keyring::Entry::new_with_credential)
            .map_err(|_| MasterKeyError::StoreUnavailable)
    }

    pub(super) fn load(
        service: &str,
        account: &str,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, MasterKeyError> {
        match entry(service, account)?.get_secret() {
            Ok(bytes) => Ok(Some(Zeroizing::new(bytes))),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(_) => Err(MasterKeyError::StoreUnavailable),
        }
    }

    pub(super) fn write(
        service: &str,
        account: &str,
        key: &MasterKey,
    ) -> Result<(), MasterKeyError> {
        entry(service, account)?
            .set_secret(&**key)
            .map_err(|_| MasterKeyError::WriteRejected)
    }

    pub(super) fn delete(service: &str, account: &str) -> Result<(), MasterKeyError> {
        match entry(service, account)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(_) => Err(MasterKeyError::StoreUnavailable),
        }
    }
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
mod os {
    use super::{MasterKey, MasterKeyError, Zeroizing};

    pub(super) fn load(_: &str, _: &str) -> Result<Option<Zeroizing<Vec<u8>>>, MasterKeyError> {
        Err(MasterKeyError::StoreUnavailable)
    }

    pub(super) fn write(_: &str, _: &str, _: &MasterKey) -> Result<(), MasterKeyError> {
        Err(MasterKeyError::StoreUnavailable)
    }

    pub(super) fn delete(_: &str, _: &str) -> Result<(), MasterKeyError> {
        Err(MasterKeyError::StoreUnavailable)
    }
}

/// OS-backed custody for Reliquary's governance service.
#[doc(hidden)]
pub struct ProfileWrappingKeyStore;

impl ProfileWrappingKeyStore {
    const SERVICE: &str = "reliquary.profile-wrapping-key.v1";

    fn account(profile: [u8; 16], generation: [u8; 16]) -> String {
        format!("{}/{}", hex::encode(profile), hex::encode(generation))
    }

    pub fn load(
        profile: [u8; 16],
        generation: [u8; 16],
    ) -> Result<Option<MasterKey>, MasterKeyError> {
        decode(os::load(
            Self::SERVICE,
            &Self::account(profile, generation),
        )?)
    }

    /// The service holds its profile key catalog's writer transaction.
    pub fn install(
        profile: [u8; 16],
        generation: [u8; 16],
        key: &MasterKey,
    ) -> Result<(), MasterKeyError> {
        match Self::load(profile, generation)? {
            Some(stored) if same(&stored, key) => return Ok(()),
            Some(_) => return Err(MasterKeyError::Changed),
            None => {}
        }
        os::write(Self::SERVICE, &Self::account(profile, generation), key)?;
        match Self::load(profile, generation)? {
            Some(stored) if same(&stored, key) => Ok(()),
            _ => Err(MasterKeyError::WriteRejected),
        }
    }

    pub fn delete(profile: [u8; 16], generation: [u8; 16]) -> Result<(), MasterKeyError> {
        os::delete(Self::SERVICE, &Self::account(profile, generation))
    }
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) mod mock;
