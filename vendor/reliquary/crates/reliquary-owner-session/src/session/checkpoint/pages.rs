use reliquary_container::{CHECKPOINT_SEAL_BYTES, CheckpointProtection};
use std::io::{self, Read, Write};

pub(super) const PAGE_BYTES: usize = 256 * 1024;
pub(super) const MAX_PROJECTION_BYTES: usize = 256 * 1024 * 1024;

pub(super) fn record_overhead(protection: Option<&CheckpointProtection>) -> usize {
    if protection.is_some() {
        CHECKPOINT_SEAL_BYTES
    } else {
        32
    }
}

fn digest(seal: &[u8; 32], index: u64, bytes: &[u8]) -> [u8; 32] {
    let mut hash = blake3::Hasher::new();
    hash.update(seal);
    hash.update(&index.to_le_bytes());
    hash.update(bytes);
    *hash.finalize().as_bytes()
}

/// One fixed buffer while serializing a typed projection.
pub(super) struct PageWriter<'a> {
    file: &'a mut dyn Write,
    buffer: Vec<u8>,
    seal: [u8; 32],
    total: usize,
    index: u64,
    protection: Option<&'a CheckpointProtection>,
}

impl<'a> PageWriter<'a> {
    pub fn new(
        file: &'a mut dyn Write,
        seal: [u8; 32],
        protection: Option<&'a CheckpointProtection>,
    ) -> Self {
        Self {
            file,
            buffer: Vec::with_capacity(PAGE_BYTES),
            seal,
            total: 0,
            index: 0,
            protection,
        }
    }

    pub fn finish(mut self) -> io::Result<usize> {
        if !self.buffer.is_empty() {
            self.commit_page()?;
        }
        Ok(self.total)
    }

    fn commit_page(&mut self) -> io::Result<()> {
        if let Some(protection) = self.protection {
            let seal = protection.seal(&self.seal, self.index, &mut self.buffer)?;
            self.file.write_all(&seal)?;
        } else {
            self.file
                .write_all(&digest(&self.seal, self.index, &self.buffer))?;
        }
        self.file.write_all(&self.buffer)?;
        self.buffer.clear();
        self.index += 1;
        Ok(())
    }
}

impl Write for PageWriter<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let count = data.len().min(PAGE_BYTES - self.buffer.len());
        if self.total + count > MAX_PROJECTION_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "checkpoint state exceeds cache limit",
            ));
        }
        self.buffer.extend_from_slice(&data[..count]);
        self.total += count;
        if self.buffer.len() == PAGE_BYTES {
            self.commit_page()?;
        }
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

pub(super) struct PageReader<'a> {
    file: &'a mut dyn Read,
    buffer: Vec<u8>,
    seal: [u8; 32],
    consumed: usize,
    remaining: usize,
    index: u64,
    protection: Option<&'a CheckpointProtection>,
}

impl<'a> PageReader<'a> {
    pub fn new(
        file: &'a mut dyn Read,
        seal: [u8; 32],
        remaining: usize,
        protection: Option<&'a CheckpointProtection>,
    ) -> Self {
        Self {
            file,
            buffer: Vec::with_capacity(PAGE_BYTES),
            seal,
            consumed: 0,
            remaining,
            index: 0,
            protection,
        }
    }

    pub fn is_exhausted(&self) -> bool {
        self.consumed == self.buffer.len() && self.remaining == 0
    }

    fn load_page(&mut self) -> io::Result<()> {
        let len = self.remaining.min(PAGE_BYTES);
        let overhead = record_overhead(self.protection);
        let mut expected = [0; CHECKPOINT_SEAL_BYTES];
        self.file.read_exact(&mut expected[..overhead])?;
        self.buffer.resize(len, 0);
        self.file.read_exact(&mut self.buffer)?;
        if let Some(protection) = self.protection {
            protection.open(&self.seal, self.index, &expected, &mut self.buffer)?;
        } else if digest(&self.seal, self.index, &self.buffer)[..] != expected[..overhead] {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "checkpoint page checksum",
            ));
        }
        self.consumed = 0;
        self.remaining -= len;
        self.index += 1;
        Ok(())
    }
}

impl Read for PageReader<'_> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if output.is_empty() || self.is_exhausted() {
            return Ok(0);
        }
        if self.consumed == self.buffer.len() {
            self.load_page()?;
        }
        let len = output.len().min(self.buffer.len() - self.consumed);
        output[..len].copy_from_slice(&self.buffer[self.consumed..self.consumed + len]);
        self.consumed += len;
        Ok(len)
    }
}
