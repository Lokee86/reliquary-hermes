use super::{ProductError, ProfileId, io_error, new_file, open_regular, verification};
use chacha20poly1305::{KeyInit, Tag, XChaCha20Poly1305, XNonce, aead::AeadInPlace};
use std::io::{Read, Write};
use std::path::Path;
use zeroize::Zeroizing;

const CHUNK: usize = 64 * 1024;
const NONCE_LEN: usize = 24;
const TAG_LEN: usize = 16;

pub(super) fn seal(
    source: &Path,
    destination: &Path,
    profile: ProfileId,
    purpose: &[u8],
    key: &[u8; 32],
) -> Result<(), ProductError> {
    let mut source = open_regular(source)?;
    let mut destination = new_file(destination)?;
    let cipher = policy_cipher(key);
    let mut buffer = Zeroizing::new(vec![0; CHUNK + 1]);
    let mut index: u64 = 0;
    let mut pending = 0usize;
    loop {
        let mut length = pending;
        while length < CHUNK + 1 {
            let count = source.read(&mut buffer[length..]).map_err(io_error)?;
            if count == 0 {
                break;
            }
            length += count;
        }
        let is_final = length <= CHUNK;
        let chunk_len = if is_final { length } else { CHUNK };
        let next_byte = (!is_final).then(|| buffer[CHUNK]);
        let mut nonce = [0u8; NONCE_LEN];
        getrandom::fill(&mut nonce).map_err(|_| verification())?;
        let body = &mut buffer[..chunk_len];
        let tag = cipher
            .encrypt_in_place_detached(
                XNonce::from_slice(&nonce),
                &binding(profile, purpose, index, is_final),
                body,
            )
            .map_err(|_| verification())?;
        destination
            .write_all(&(chunk_len as u32).to_le_bytes())
            .map_err(io_error)?;
        destination
            .write_all(&[u8::from(is_final)])
            .map_err(io_error)?;
        destination.write_all(&nonce).map_err(io_error)?;
        destination.write_all(body).map_err(io_error)?;
        destination.write_all(&tag).map_err(io_error)?;
        if is_final {
            break;
        }
        buffer[0] = next_byte.expect("non-final read populated lookahead byte");
        pending = 1;
        index = index.checked_add(1).ok_or_else(verification)?;
    }
    destination.sync_all().map_err(io_error)
}

pub(super) fn open(
    source: &Path,
    destination: &Path,
    profile: ProfileId,
    purpose: &[u8],
    key: &[u8; 32],
) -> Result<(), ProductError> {
    let mut source = open_regular(source)?;
    let mut destination = new_file(destination)?;
    let cipher = policy_cipher(key);
    let mut buffer = Zeroizing::new(vec![0; CHUNK]);
    let mut index: u64 = 0;
    let mut saw_final = false;
    loop {
        let mut header = [0u8; 5];
        if source.read(&mut header[..1]).map_err(io_error)? == 0 {
            break;
        }
        source.read_exact(&mut header[1..]).map_err(io_error)?;
        let length = u32::from_le_bytes(header[..4].try_into().unwrap()) as usize;
        let is_final = match header[4] {
            0 => false,
            1 => true,
            _ => return Err(verification()),
        };
        if length > CHUNK || (!is_final && length == 0) {
            return Err(verification());
        }
        let mut nonce = [0; NONCE_LEN];
        let mut tag = [0; TAG_LEN];
        let body = &mut buffer[..length];
        source.read_exact(&mut nonce).map_err(io_error)?;
        source.read_exact(body).map_err(io_error)?;
        source.read_exact(&mut tag).map_err(io_error)?;
        cipher
            .decrypt_in_place_detached(
                XNonce::from_slice(&nonce),
                &binding(profile, purpose, index, is_final),
                body,
                Tag::from_slice(&tag),
            )
            .map_err(|_| verification())?;
        destination.write_all(body).map_err(io_error)?;
        if is_final {
            let mut trailing = [0u8; 1];
            if source.read(&mut trailing).map_err(io_error)? != 0 {
                return Err(verification());
            }
            saw_final = true;
            break;
        }
        index = index.checked_add(1).ok_or_else(verification)?;
    }
    if !saw_final {
        return Err(verification());
    }
    destination.sync_all().map_err(io_error)
}

fn policy_cipher(master: &[u8; 32]) -> XChaCha20Poly1305 {
    let key = Zeroizing::new(blake3::derive_key(
        "Reliquary sealed backup policy chunks v2",
        master,
    ));
    XChaCha20Poly1305::new((&*key).into())
}

fn binding(profile: ProfileId, purpose: &[u8], index: u64, is_final: bool) -> Vec<u8> {
    let mut binding = Vec::with_capacity(16 + 8 + 1 + 4 + purpose.len());
    binding.extend_from_slice(&profile.as_bytes());
    binding.extend_from_slice(&index.to_le_bytes());
    binding.push(u8::from(is_final));
    binding.extend_from_slice(&(purpose.len() as u32).to_le_bytes());
    binding.extend_from_slice(purpose);
    binding
}
