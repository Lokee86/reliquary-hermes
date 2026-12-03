//! Sealed delivery proofs may be retained by the host without exposing source text.

use super::*;
use chacha20poly1305::{KeyInit, Tag, XChaCha20Poly1305, XNonce, aead::AeadInPlace};
use reliquary_owner_session::ProtectedOwner;
use ring::digest::{SHA256, digest};
use zeroize::{Zeroize, Zeroizing};

const MAGIC: &[u8; 8] = b"RLCTXD01";
const KEY_ID_LEN: usize = 16;
const HEADER_LEN: usize = MAGIC.len() + KEY_ID_LEN;
const TAG_LEN: usize = 16;

impl GovernedContextTurn {
    /// Preserve the host's existing operation identity while sealing its content.
    pub(super) fn seal_delivery(
        &self,
        service: &GovernedService,
        mut operation: MemoryDeliveryOperation,
    ) -> Result<MemoryDeliveryOperation, ProductError> {
        if !matches_payload(&operation) {
            return Err(invalid_delivery());
        }
        let (header, key) = self.delivery_key(service, None)?;
        let binding = associated_data(self.active.scope, header, &operation)?;
        let (cipher, nonce) = encryption(&key, &binding);
        let tag = cipher
            .encrypt_in_place_detached(XNonce::from_slice(&nonce), &binding, &mut operation.payload)
            .map_err(|_| invalid_delivery())?;
        let mut envelope = Vec::with_capacity(HEADER_LEN + operation.payload.len() + TAG_LEN);
        envelope.extend_from_slice(MAGIC);
        envelope.extend_from_slice(&header.key_id);
        envelope.append(&mut operation.payload);
        envelope.extend_from_slice(&tag);
        operation.payload = envelope;
        Ok(operation)
    }

    /// Open only a currently authorized proof for this primary REL and scope.
    pub(super) fn open_delivery(
        &self,
        service: &GovernedService,
        mut operation: MemoryDeliveryOperation,
    ) -> Result<MemoryDeliveryOperation, ProductError> {
        let envelope = operation.payload.as_slice();
        if envelope.len() <= HEADER_LEN + TAG_LEN || !envelope.starts_with(MAGIC) {
            return Err(invalid_delivery());
        }
        let key_id = envelope[MAGIC.len()..HEADER_LEN].try_into().unwrap();
        let (header, key) = self.delivery_key(service, Some(key_id))?;
        let binding = associated_data(self.active.scope, header, &operation)?;
        let (cipher, nonce) = encryption(&key, &binding);
        let tag_start = envelope.len() - TAG_LEN;
        let (body, tag) = operation.payload.split_at_mut(tag_start);
        cipher
            .decrypt_in_place_detached(
                XNonce::from_slice(&nonce),
                &binding,
                &mut body[HEADER_LEN..],
                Tag::from_slice(tag),
            )
            .map_err(|_| invalid_delivery())?;

        let available = body.len() - HEADER_LEN;
        operation
            .payload
            .copy_within(HEADER_LEN..HEADER_LEN + available, 0);
        operation.payload[available..].zeroize();
        operation.payload.truncate(available);
        if !matches_payload(&operation) {
            operation.payload.zeroize();
            return Err(invalid_delivery());
        }
        Ok(operation)
    }

    fn delivery_key(
        &self,
        service: &GovernedService,
        key_id: Option<[u8; KEY_ID_LEN]>,
    ) -> Result<(ProtectedOwner, Zeroizing<[u8; 32]>), ProductError> {
        self.authorize(service)?;
        let owner = self.active.owner;
        let registration = service
            .keys
            .owner_file(owner.as_bytes())
            .map_err(custody_error)?;
        if let Some(record) = &registration {
            if !record.installed {
                return Err(locked());
            }
            if !record.portable {
                // Existing managed receipts are bound to their data key generation.
                let mut header = record.header;
                if let Some(key_id) = key_id {
                    header.key_id = key_id;
                }
                let key = service
                    .keys
                    .context_delivery_key(header)
                    .map_err(custody_error)?;
                return Ok((header, key));
            }
        }

        if key_id.is_some_and(|id| id != [0; KEY_ID_LEN]) {
            return Err(locked());
        }
        // Turn admission already verified the owner mount.
        let header = ProtectedOwner {
            profile_id: service.profile().as_bytes(),
            owner_id: owner.as_bytes(),
            key_id: [0; KEY_ID_LEN],
        };
        Ok((header, service.private_context_key()?))
    }
}

fn associated_data(
    scope: ScopeId,
    owner: ProtectedOwner,
    operation: &MemoryDeliveryOperation,
) -> Result<Vec<u8>, ProductError> {
    let identifier = operation
        .stable_id
        .strip_prefix("agentic-use-")
        .ok_or_else(invalid_delivery)?;
    if identifier.len() != 64
        || !identifier
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        return Err(invalid_delivery());
    }
    let scope = scope.as_bytes();
    let mut data = Vec::with_capacity(168);
    for label in [
        MAGIC.as_slice(),
        owner.profile_id.as_slice(),
        owner.owner_id.as_slice(),
        owner.key_id.as_slice(),
        scope.as_slice(),
        identifier.as_bytes(),
        operation.payload_digest.as_slice(),
    ] {
        data.extend_from_slice(label);
    }
    Ok(data)
}

fn encryption(key: &[u8; 32], binding: &[u8]) -> (XChaCha20Poly1305, [u8; 24]) {
    let nonce_key = Zeroizing::new(blake3::derive_key(
        "Reliquary Context delivery nonce version 1",
        key,
    ));
    let nonce_hash = blake3::keyed_hash(&nonce_key, binding);
    let mut nonce = [0; 24];
    nonce.copy_from_slice(&nonce_hash.as_bytes()[..24]);
    let encryption_key = Zeroizing::new(blake3::derive_key(
        "Reliquary Context delivery AEAD version 1",
        key,
    ));
    (XChaCha20Poly1305::new((&*encryption_key).into()), nonce)
}

fn matches_payload(operation: &MemoryDeliveryOperation) -> bool {
    !operation.payload.is_empty()
        && digest(&SHA256, &operation.payload).as_ref() == operation.payload_digest.as_slice()
}
