//! Authenticated, seekable storage for the logical owner stream.

use crate::{ContainerError, read_at};
use chacha20poly1305::{KeyInit, XChaCha20Poly1305, XNonce, aead::AeadInPlace};
use std::fs::File;
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::RwLock;
use zeroize::Zeroizing;

const MAGIC: [u8; 8] = *b"REL\0PE\x1a\n";
const MANAGED_VERSION: u32 = 1;
const PASSPHRASE_VERSION: u32 = 2;
const HEADER: usize = 76;
const NONCE: usize = 24;
const TAG: usize = 16;

mod passphrase;
pub use passphrase::PassphraseProtection;
use passphrase::WRAP_LEN;
pub(super) use passphrase::WrappedKey;

pub(super) fn is_signature(bytes: &[u8]) -> bool {
    bytes == MAGIC
}
const BLOCK_HEADER: usize = 4 + NONCE + TAG;
const MAX_CHUNK: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProtectionMode {
    Managed,
    Passphrase,
}

/// Readable routing information. The service validates it against its
/// registration and uses a key from that registration to authenticate it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProtectedOwner {
    pub profile_id: [u8; 16],
    pub owner_id: [u8; 16],
    pub key_id: [u8; 16],
}

impl ProtectedOwner {
    pub fn inspect(path: impl AsRef<Path>) -> Result<Option<Self>, ContainerError> {
        Ok(Self::inspect_with_mode(path)?.map(|(owner, _)| owner))
    }

    pub fn inspect_with_mode(
        path: impl AsRef<Path>,
    ) -> Result<Option<(Self, ProtectionMode)>, ContainerError> {
        let mut file = File::open(path)?;
        let mut magic = [0; MAGIC.len()];
        file.read_exact(&mut magic)?;
        if magic != MAGIC {
            return Ok(None);
        }
        let header = ProtectionHeader::read(&file)?;
        Ok(Some((header.owner, header.mode())))
    }

    fn decode(bytes: &[u8; HEADER]) -> Result<(Self, ProtectionMode), ContainerError> {
        if bytes[..8] != MAGIC {
            return Err(ContainerError::InvalidSignature);
        }
        let version = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        let owner = Self {
            profile_id: bytes[12..28].try_into().unwrap(),
            owner_id: bytes[28..44].try_into().unwrap(),
            key_id: bytes[44..60].try_into().unwrap(),
        };
        let mode = match version {
            MANAGED_VERSION => ProtectionMode::Managed,
            PASSPHRASE_VERSION if owner.profile_id == [0; 16] => ProtectionMode::Passphrase,
            PASSPHRASE_VERSION => return Err(ContainerError::ProtectionMismatch),
            _ => return Err(ContainerError::UnsupportedProtectionVersion(version)),
        };
        Ok((owner, mode))
    }
}

/// The service owns the clear key. A caller with the key can read the stream,
/// so instances and clients only receive authorized results.
pub struct ProtectionKey(Zeroizing<[u8; 32]>);

impl ProtectionKey {
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(Zeroizing::new(bytes))
    }

    /// Borrow the data key for sealing it into an authorized key custodian.
    pub fn with_bytes<T>(&self, use_key: impl FnOnce(&[u8; 32]) -> T) -> T {
        use_key(&self.0)
    }

    fn cipher(&self, context: &str) -> XChaCha20Poly1305 {
        let key = Zeroizing::new(blake3::derive_key(context, &*self.0));
        XChaCha20Poly1305::new((&*key).into())
    }

    fn verifier(&self) -> [u8; 32] {
        blake3::derive_key("Reliquary protected key verifier v1", &*self.0)
    }
}

pub const CHECKPOINT_SEAL_BYTES: usize = NONCE + TAG;

/// Keeps protected checkpoint records under a key distinct from owner chunks.
#[derive(Clone)]
pub struct CheckpointProtection {
    cipher: XChaCha20Poly1305,
    owner_header: [u8; 32],
}

impl CheckpointProtection {
    pub fn seal(
        &self,
        purpose: &[u8],
        index: u64,
        data: &mut [u8],
    ) -> io::Result<[u8; CHECKPOINT_SEAL_BYTES]> {
        let nonce = nonce()?;
        let associated = self.associated(purpose, index);
        let tag = self
            .cipher
            .encrypt_in_place_detached((&nonce).into(), &associated, data)
            .map_err(|_| invalid_chunk())?;
        let mut seal = [0; CHECKPOINT_SEAL_BYTES];
        seal[..NONCE].copy_from_slice(&nonce);
        seal[NONCE..].copy_from_slice(&tag);
        Ok(seal)
    }

    pub fn open(
        &self,
        purpose: &[u8],
        index: u64,
        seal: &[u8; CHECKPOINT_SEAL_BYTES],
        data: &mut [u8],
    ) -> io::Result<()> {
        let associated = self.associated(purpose, index);
        self.cipher
            .decrypt_in_place_detached(
                seal[..NONCE].into(),
                &associated,
                data,
                seal[NONCE..].into(),
            )
            .map_err(|_| invalid_chunk())
    }

    fn associated(&self, purpose: &[u8], index: u64) -> [u8; 32] {
        let mut hash = blake3::Hasher::new();
        hash.update(&self.owner_header);
        hash.update(&index.to_le_bytes());
        hash.update(purpose);
        *hash.finalize().as_bytes()
    }
}

#[derive(Clone, Copy)]
struct Chunk {
    logical: u64,
    physical: u64,
    length: u32,
    nonce: [u8; NONCE],
}

impl Chunk {
    fn logical_end(self) -> u64 {
        self.logical + u64::from(self.length)
    }

    fn physical_end(self) -> u64 {
        self.physical + BLOCK_HEADER as u64 + u64::from(self.length) + TAG as u64
    }
}

struct Layout {
    chunks: Vec<Chunk>,
    /// The size observed on this lease, including a possible torn suffix.
    raw_end: u64,
    incomplete: bool,
}

impl Layout {
    fn logical_end(&self) -> u64 {
        self.chunks.last().map_or(0, |chunk| chunk.logical_end())
    }
}

#[derive(Default)]
pub(super) struct ReadCache {
    offset: Option<u64>,
    bytes: Zeroizing<Vec<u8>>,
}

pub(super) struct ProtectedStream {
    owner: ProtectedOwner,
    wrapped_key: Option<WrappedKey>,
    key_verifier: [u8; 32],
    header_end: u64,
    header_digest: [u8; 32],
    metadata_cipher: XChaCha20Poly1305,
    data_cipher: XChaCha20Poly1305,
    checkpoint: CheckpointProtection,
    layout: RwLock<Layout>,
}

impl ProtectedStream {
    fn new(
        owner: ProtectedOwner,
        header: &[u8],
        wrapped_key: Option<WrappedKey>,
        key: &ProtectionKey,
    ) -> Self {
        let header_digest = *blake3::hash(header).as_bytes();
        let header_end = (header.len() + NONCE + TAG) as u64;
        Self {
            owner,
            wrapped_key,
            key_verifier: key.verifier(),
            header_end,
            header_digest,
            checkpoint: CheckpointProtection {
                cipher: key.cipher("Reliquary protected checkpoint v1"),
                owner_header: header_digest,
            },
            metadata_cipher: key.cipher("Reliquary protected owner metadata v1"),
            data_cipher: key.cipher("Reliquary protected owner chunks v1"),
            layout: RwLock::new(Layout {
                chunks: Vec::new(),
                raw_end: header_end,
                incomplete: false,
            }),
        }
    }

    pub(super) fn create(
        file: &mut File,
        owner: ProtectedOwner,
        key: &ProtectionKey,
        wrapped_key: Option<WrappedKey>,
    ) -> Result<Self, ContainerError> {
        let version = if wrapped_key.is_some() {
            PASSPHRASE_VERSION
        } else {
            MANAGED_VERSION
        };
        let mut header = vec![0; HEADER];
        header[..8].copy_from_slice(&MAGIC);
        header[8..12].copy_from_slice(&version.to_le_bytes());
        header[12..28].copy_from_slice(&owner.profile_id);
        header[28..44].copy_from_slice(&owner.owner_id);
        header[44..60].copy_from_slice(&owner.key_id);
        getrandom::fill(&mut header[60..]).map_err(random_error)?;
        if let Some(wrapped_key) = &wrapped_key {
            header.extend_from_slice(wrapped_key);
        }
        let stream = Self::new(owner, &header, wrapped_key, key);
        let nonce = nonce()?;
        let tag = stream
            .metadata_cipher
            .encrypt_in_place_detached(XNonce::from_slice(&nonce), &header, &mut [])
            .map_err(|_| ContainerError::ProtectionAuthentication)?;
        file.write_all(&header)?;
        file.write_all(&nonce)?;
        file.write_all(&tag)?;
        Ok(stream)
    }

    pub(super) fn open(
        file: &File,
        expected: ProtectedOwner,
        key: &ProtectionKey,
    ) -> Result<Self, ContainerError> {
        let header = ProtectionHeader::read(file)?;
        if header.owner != expected {
            return Err(ContainerError::ProtectionMismatch);
        }
        header.authenticate(key)?;
        let mut stream = Self::new(header.owner, &header.bytes, header.wrapped_key(), key);
        stream.layout = RwLock::new(stream.scan(file)?);
        Ok(stream)
    }

    pub(super) fn owner(&self) -> ProtectedOwner {
        self.owner
    }

    pub(super) fn wrapped_key(&self) -> Option<WrappedKey> {
        self.wrapped_key
    }

    pub(super) fn matches_key(&self, key: &ProtectionKey) -> bool {
        let candidate = key.verifier();
        let mut diff = 0u8;
        for (&a, &b) in self.key_verifier.iter().zip(candidate.iter()) {
            diff |= a ^ b;
        }
        std::hint::black_box(diff) == 0
    }

    pub(super) fn checkpoint_protection(&self) -> &CheckpointProtection {
        &self.checkpoint
    }

    pub(super) fn extent(&self, file: &File) -> io::Result<u64> {
        let layout = self.layout.read().map_err(poisoned)?;
        require_extent(file, &layout)?;
        Ok(layout.logical_end())
    }

    pub(super) fn has_torn_suffix(&self) -> io::Result<bool> {
        Ok(self.layout.read().map_err(poisoned)?.incomplete)
    }

    pub(super) fn append(
        &self,
        file: &mut File,
        input: &mut impl Read,
        length: u64,
    ) -> io::Result<()> {
        let mut layout = self.layout.write().map_err(poisoned)?;
        require_extent(file, &layout)?;
        if layout.incomplete {
            return Err(io::Error::other("protected stream requires repair"));
        }
        file.seek(SeekFrom::Start(layout.raw_end))?;
        let mut remaining = length;
        let mut logical = layout.logical_end();
        let mut physical = layout.raw_end;
        let mut bytes = Zeroizing::new(vec![0; remaining.min(MAX_CHUNK as u64) as usize]);
        while remaining != 0 {
            let count = remaining.min(MAX_CHUNK as u64) as usize;
            let chunk = Chunk {
                logical,
                physical,
                length: count as u32,
                nonce: nonce()?,
            };
            logical = logical
                .checked_add(count as u64)
                .ok_or_else(invalid_chunk)?;
            physical = physical
                .checked_add((BLOCK_HEADER + count + TAG) as u64)
                .ok_or_else(invalid_chunk)?;
            let aad = self.chunk_aad(chunk);
            let chunk_nonce = XNonce::from_slice(&chunk.nonce);
            let prefix_tag = self
                .metadata_cipher
                .encrypt_in_place_detached(chunk_nonce, &aad, &mut [])
                .map_err(|_| invalid_chunk())?;
            input.read_exact(&mut bytes[..count])?;
            let tag = self
                .data_cipher
                .encrypt_in_place_detached(chunk_nonce, &aad, &mut bytes[..count])
                .map_err(|_| invalid_chunk())?;
            file.write_all(&chunk.length.to_le_bytes())?;
            file.write_all(&chunk.nonce)?;
            file.write_all(&prefix_tag)?;
            file.write_all(&bytes[..count])?;
            file.write_all(&tag)?;
            layout.chunks.push(chunk);
            layout.raw_end = physical;
            remaining -= count as u64;
        }
        Ok(())
    }

    pub(super) fn read_at(
        &self,
        file: &File,
        offset: u64,
        output: &mut [u8],
        cache: &mut ReadCache,
    ) -> io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        let chunk = {
            let layout = self.layout.read().map_err(poisoned)?;
            let index = layout
                .chunks
                .partition_point(|chunk| chunk.logical_end() <= offset);
            let Some(chunk) = layout.chunks.get(index) else {
                return Ok(0);
            };
            *chunk
        };
        if cache.offset != Some(chunk.logical) {
            cache.offset = None;
            cache.bytes.resize(chunk.length as usize, 0);
            let data = chunk.physical + BLOCK_HEADER as u64;
            read_exact_at(file, data, &mut cache.bytes)?;
            let mut tag = [0; TAG];
            read_exact_at(file, data + u64::from(chunk.length), &mut tag)?;
            self.data_cipher
                .decrypt_in_place_detached(
                    XNonce::from_slice(&chunk.nonce),
                    &self.chunk_aad(chunk),
                    &mut cache.bytes,
                    (&tag).into(),
                )
                .map_err(|_| invalid_chunk())?;
            cache.offset = Some(chunk.logical);
        }
        let within = (offset - chunk.logical) as usize;
        let count = output.len().min(cache.bytes.len() - within);
        output[..count].copy_from_slice(&cache.bytes[within..within + count]);
        Ok(count)
    }

    pub(super) fn truncate(&self, file: &mut File, logical_end: u64) -> io::Result<()> {
        let mut layout = self.layout.write().map_err(poisoned)?;
        require_extent(file, &layout)?;
        let keep = layout
            .chunks
            .partition_point(|chunk| chunk.logical_end() <= logical_end);
        let boundary = layout.chunks[..keep]
            .last()
            .map_or(0, |chunk| chunk.logical_end());
        if boundary == logical_end {
            let raw = layout.chunks[..keep]
                .last()
                .map_or(self.header_end, |chunk| chunk.physical_end());
            file.set_len(raw)?;
            layout.chunks.truncate(keep);
            layout.raw_end = raw;
            layout.incomplete = false;
            return Ok(());
        }

        // Newly written frames start on chunk boundaries. An intact converted
        // stream can put a logical boundary inside a chunk. Never truncate that
        // chunk in place unless its remaining authenticated bytes are retained.
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "protected repair boundary is not a chunk boundary",
        ))
    }

    pub(super) fn append_bytes(&self, file: &mut File, bytes: &[u8]) -> io::Result<()> {
        self.append(file, &mut Cursor::new(bytes), bytes.len() as u64)
    }

    fn scan(&self, file: &File) -> Result<Layout, ContainerError> {
        let mut layout = Layout {
            chunks: Vec::new(),
            raw_end: file.metadata()?.len(),
            incomplete: false,
        };
        let mut physical = self.header_end;
        let mut logical = 0u64;
        let mut header = [0; BLOCK_HEADER];
        while physical < layout.raw_end {
            if layout.raw_end - physical < BLOCK_HEADER as u64 {
                layout.incomplete = true;
                break;
            }
            read_exact_at(file, physical, &mut header)?;
            if header == [0; BLOCK_HEADER] && is_zero_tail(file, physical, layout.raw_end)? {
                layout.incomplete = true;
                break;
            }
            let chunk = Chunk {
                physical,
                logical,
                length: u32::from_le_bytes(header[..4].try_into().unwrap()),
                nonce: header[4..4 + NONCE].try_into().unwrap(),
            };
            self.metadata_cipher
                .decrypt_in_place_detached(
                    XNonce::from_slice(&chunk.nonce),
                    &self.chunk_aad(chunk),
                    &mut [],
                    header[4 + NONCE..].into(),
                )
                .map_err(|_| ContainerError::ProtectionAuthentication)?;
            if chunk.length == 0 || chunk.length as usize > MAX_CHUNK {
                return Err(ContainerError::ProtectionAuthentication);
            }
            let block_len = (BLOCK_HEADER + TAG) as u64 + u64::from(chunk.length);
            if block_len > layout.raw_end - physical {
                layout.incomplete = true;
                break;
            }
            logical = logical
                .checked_add(u64::from(chunk.length))
                .ok_or(ContainerError::ProtectionAuthentication)?;
            physical += block_len;
            layout.chunks.push(chunk);
        }
        if file.metadata()?.len() != layout.raw_end {
            return Err(ContainerError::UnstableSnapshot);
        }
        Ok(layout)
    }

    fn chunk_aad(&self, chunk: Chunk) -> [u8; 44] {
        let mut aad = [0; 44];
        aad[..32].copy_from_slice(&self.header_digest);
        aad[32..40].copy_from_slice(&chunk.logical.to_le_bytes());
        aad[40..].copy_from_slice(&chunk.length.to_le_bytes());
        aad
    }
}

fn is_zero_tail(file: &File, start: u64, end: u64) -> io::Result<bool> {
    let mut offset = start;
    let mut buf = [0u8; 64 * 1024];
    while offset < end {
        let len = (end - offset).min(buf.len() as u64) as usize;
        read_exact_at(file, offset, &mut buf[..len])?;
        if buf[..len].iter().any(|&b| b != 0) {
            return Ok(false);
        }
        offset += len as u64;
    }
    Ok(true)
}

struct ProtectionHeader {
    owner: ProtectedOwner,
    bytes: Vec<u8>,
    nonce: [u8; NONCE],
    tag: [u8; TAG],
}

impl ProtectionHeader {
    fn read(file: &File) -> Result<Self, ContainerError> {
        let mut prefix = [0; HEADER];
        read_exact_at(file, 0, &mut prefix).map_err(protection_header_error)?;
        let (owner, mode) = ProtectedOwner::decode(&prefix)?;
        let mut bytes = prefix.to_vec();
        if mode == ProtectionMode::Passphrase {
            bytes.resize(HEADER + WRAP_LEN, 0);
            read_exact_at(file, HEADER as u64, &mut bytes[HEADER..])
                .map_err(protection_header_error)?;
        }
        let mut authenticator = [0; NONCE + TAG];
        read_exact_at(file, bytes.len() as u64, &mut authenticator)
            .map_err(protection_header_error)?;
        Ok(Self {
            owner,
            bytes,
            nonce: authenticator[..NONCE].try_into().unwrap(),
            tag: authenticator[NONCE..].try_into().unwrap(),
        })
    }

    fn mode(&self) -> ProtectionMode {
        if self.bytes.len() == HEADER {
            ProtectionMode::Managed
        } else {
            ProtectionMode::Passphrase
        }
    }

    fn wrapped_key(&self) -> Option<WrappedKey> {
        self.bytes[HEADER..].try_into().ok()
    }

    fn authenticate(&self, key: &ProtectionKey) -> Result<(), ContainerError> {
        key.cipher("Reliquary protected owner metadata v1")
            .decrypt_in_place_detached(
                XNonce::from_slice(&self.nonce),
                &self.bytes,
                &mut [],
                (&self.tag).into(),
            )
            .map_err(|_| ContainerError::ProtectionAuthentication)
    }
}

fn protection_header_error(error: io::Error) -> ContainerError {
    if error.kind() == io::ErrorKind::UnexpectedEof {
        ContainerError::TruncatedHeader
    } else {
        error.into()
    }
}

fn read_exact_at(file: &File, mut offset: u64, mut output: &mut [u8]) -> io::Result<()> {
    while !output.is_empty() {
        match read_at(file, offset, output) {
            Ok(0) => return Err(io::Error::from(io::ErrorKind::UnexpectedEof)),
            Ok(count) => {
                offset += count as u64;
                output = &mut output[count..];
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn require_extent(file: &File, layout: &Layout) -> io::Result<()> {
    if file.metadata()?.len() != layout.raw_end {
        return Err(io::Error::other(
            "protected stream changed during its lease",
        ));
    }
    Ok(())
}

fn nonce() -> io::Result<[u8; NONCE]> {
    let mut bytes = [0; NONCE];
    getrandom::fill(&mut bytes).map_err(random_error)?;
    Ok(bytes)
}

fn random_error(_: getrandom::Error) -> io::Error {
    io::Error::other("system randomness is unavailable")
}

fn invalid_chunk() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid protected owner chunk")
}

fn poisoned<T>(_: std::sync::PoisonError<T>) -> io::Error {
    io::Error::other("protected owner layout is unavailable")
}
