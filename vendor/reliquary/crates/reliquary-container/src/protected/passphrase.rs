//! Portable REL key wrapping for protection header version 2.

use super::*;
use argon2::{Algorithm, Argon2, Block, Params, Version};

const SALT_LEN: usize = 16;
const KEY_LEN: usize = 32;
pub(super) const WRAP_LEN: usize = SALT_LEN + NONCE + KEY_LEN + TAG;
pub(crate) type WrappedKey = [u8; WRAP_LEN];

/// An unlocked data key and the portable envelope needed to re-create its stream.
pub struct PassphraseProtection {
    owner: ProtectedOwner,
    key: ProtectionKey,
    wrapped: WrappedKey,
}

impl PassphraseProtection {
    pub fn create(owner_id: [u8; 16], passphrase: &str) -> Result<Self, ContainerError> {
        let owner = ProtectedOwner {
            profile_id: [0; 16],
            owner_id,
            key_id: *uuid::Uuid::new_v4().as_bytes(),
        };
        let mut key = Zeroizing::new([0; KEY_LEN]);
        getrandom::fill(&mut *key).map_err(random_error)?;
        let mut salt = [0; SALT_LEN];
        getrandom::fill(&mut salt).map_err(random_error)?;
        let nonce = nonce()?;
        let cipher = wrapping_cipher(passphrase, &salt)?;
        let mut ciphertext = Zeroizing::new(*key);
        let tag = cipher
            .encrypt_in_place_detached(
                XNonce::from_slice(&nonce),
                &wrapping_binding(owner),
                &mut *ciphertext,
            )
            .map_err(|_| ContainerError::ProtectionAuthentication)?;
        let mut wrapped = [0; WRAP_LEN];
        wrapped[..SALT_LEN].copy_from_slice(&salt);
        wrapped[SALT_LEN..SALT_LEN + NONCE].copy_from_slice(&nonce);
        wrapped[SALT_LEN + NONCE..WRAP_LEN - TAG].copy_from_slice(&*ciphertext);
        wrapped[WRAP_LEN - TAG..].copy_from_slice(&tag);
        Ok(Self {
            owner,
            key: ProtectionKey(key),
            wrapped,
        })
    }

    pub fn unlock(path: impl AsRef<Path>, passphrase: &str) -> Result<Self, ContainerError> {
        let file = File::open(path)?;
        let header = ProtectionHeader::read(&file)?;
        let wrapped = header
            .wrapped_key()
            .ok_or(ContainerError::ProtectionMismatch)?;
        let cipher = wrapping_cipher(passphrase, &wrapped[..SALT_LEN])?;
        let mut key = Zeroizing::new([0; KEY_LEN]);
        key.copy_from_slice(&wrapped[SALT_LEN + NONCE..WRAP_LEN - TAG]);
        cipher
            .decrypt_in_place_detached(
                XNonce::from_slice(&wrapped[SALT_LEN..SALT_LEN + NONCE]),
                &wrapping_binding(header.owner),
                &mut *key,
                (&wrapped[WRAP_LEN - TAG..]).into(),
            )
            .map_err(|_| ContainerError::ProtectionAuthentication)?;
        let key = ProtectionKey(key);
        header.authenticate(&key)?;
        Ok(Self {
            owner: header.owner,
            key,
            wrapped,
        })
    }

    pub fn owner(&self) -> ProtectedOwner {
        self.owner
    }

    pub fn key(&self) -> &ProtectionKey {
        &self.key
    }

    pub(crate) fn wrapped(&self) -> WrappedKey {
        self.wrapped
    }
}

fn wrapping_cipher(passphrase: &str, salt: &[u8]) -> Result<XChaCha20Poly1305, ContainerError> {
    if passphrase.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty REL passphrase").into());
    }
    // The header version fixes these parameters. An untrusted file cannot
    // increase the KDF's work factor or memory allocation.
    let params =
        Params::new(64 * 1024, 3, 4, Some(KEY_LEN)).expect("valid REL Argon2id parameters");
    let mut blocks = Zeroizing::new(vec![Block::default(); params.block_count()]);
    let mut key = Zeroizing::new([0; KEY_LEN]);
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into_with_memory(passphrase.as_bytes(), salt, &mut *key, &mut *blocks)
        .map_err(|_| ContainerError::ProtectionAuthentication)?;
    Ok(XChaCha20Poly1305::new((&*key).into()))
}

fn wrapping_binding(owner: ProtectedOwner) -> [u8; 40] {
    let mut binding = [0; 40];
    binding[..8].copy_from_slice(b"RELDEK02");
    binding[8..24].copy_from_slice(&owner.owner_id);
    binding[24..].copy_from_slice(&owner.key_id);
    binding
}
