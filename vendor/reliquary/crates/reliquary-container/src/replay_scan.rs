//! Physical-order scans selected by payload prefix on the current lease.

use std::io::Read;

use super::{Container, ContainerError, FrameScan, ObjectRef, PhysicalClock, PhysicalCursor};

// Covers the physical publication header and a nested owner's record marker.
pub(super) const REPLAY_PREFIX_BYTES: usize = 64;
const MAX_DIRECTORY_ENTRIES: u64 = 32 * 1024;
// Bound the full index on replay. Larger histories retain the existing
// sparse directory for costly skips.
const MAX_COMPLETE_DIRECTORY_ENTRIES: usize = 16 * 1024 * 1024 / size_of::<ReplayEntry>();

pub(super) struct ReplayEntry {
    pub(super) object: ObjectRef,
    pub(super) prefix: [u8; REPLAY_PREFIX_BYTES],
}

#[derive(Default)]
pub(super) struct ReplayDirectory {
    extent: u64,
    complete: bool,
    index_all: bool,
    max_length: u64,
    min_length: u64,
    entries: Vec<ReplayEntry>,
}

impl Drop for ReplayDirectory {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        for entry in &mut self.entries {
            entry.prefix.zeroize();
        }
    }
}

impl ReplayDirectory {
    pub(super) fn new(extent: u64, complete: bool) -> Self {
        Self {
            extent,
            complete,
            index_all: complete,
            max_length: 0,
            // Index the expensive skips. Small adjacent records share a read
            // buffer. The byte threshold bounds the directory on any input.
            min_length: extent.div_ceil(MAX_DIRECTORY_ENTRIES).max(1024),
            entries: Vec::new(),
        }
    }

    pub(super) fn record(&mut self, object: ObjectRef, bytes: &[u8]) {
        self.max_length = self.max_length.max(object.length);
        if self.index_all && self.entries.len() == MAX_COMPLETE_DIRECTORY_ENTRIES {
            self.index_all = false;
            self.entries
                .retain(|entry| entry.object.length >= self.min_length);
            self.entries.shrink_to_fit();
        }
        if self.index_all || object.length >= self.min_length {
            // The final growth must stay within the complete index budget.
            let len = self.entries.len();
            if self.index_all
                && len == self.entries.capacity()
                && len > MAX_COMPLETE_DIRECTORY_ENTRIES / 2
            {
                self.entries
                    .reserve_exact(MAX_COMPLETE_DIRECTORY_ENTRIES - len);
            }
            let mut prefix = [0; REPLAY_PREFIX_BYTES];
            prefix[..bytes.len()].copy_from_slice(bytes);
            self.entries.push(ReplayEntry { object, prefix });
        }
    }
}

/// A selected record and the physical clock frontier immediately after it.
pub struct ClockedScannedFrame<'a> {
    pub object: ObjectRef,
    pub payload: &'a [u8],
    pub global_version: u64,
}

pub struct ClockedFrameScan<'a> {
    cursor: PhysicalCursor<'a>,
    clock: PhysicalClock,
    payload: Vec<u8>,
    select: fn(&[u8]) -> bool,
}

impl ClockedFrameScan<'_> {
    pub fn next_frame(&mut self) -> Result<Option<ClockedScannedFrame<'_>>, ContainerError> {
        while let Some(mut reader) = self.cursor.next_matching_frame(Some(&mut self.clock))? {
            let object = reader.object();
            let prefix_len = object.length.min(REPLAY_PREFIX_BYTES as u64) as usize;
            self.payload.clear();
            self.payload.resize(prefix_len, 0);
            reader.read_exact(&mut self.payload)?;
            if (self.select)(&self.payload) {
                reader.read_to_end(&mut self.payload)?;
                let global_version = self.clock.observe_frame(&self.payload)?;
                return Ok(Some(ClockedScannedFrame {
                    object,
                    payload: &self.payload,
                    global_version,
                }));
            }
            match super::version_clock::clock_read(&self.payload) {
                super::version_clock::ClockRead::PrefixOnly => {
                    self.clock.observe_frame(&self.payload)?;
                }
                super::version_clock::ClockRead::ExtendedPrefix(limit) => {
                    let target = object.length.min(limit as u64) as usize;
                    if target > self.payload.len() {
                        let start = self.payload.len();
                        self.payload.resize(target, 0);
                        reader.read_exact(&mut self.payload[start..])?;
                    }
                    self.clock.observe_frame(&self.payload)?;
                }
                super::version_clock::ClockRead::FullBounded(limit) => {
                    if object.length > limit as u64 {
                        return Err(ContainerError::InvalidVersionRecord);
                    }
                    reader.read_to_end(&mut self.payload)?;
                    self.clock.observe_frame(&self.payload)?;
                }
            }
        }
        Ok(None)
    }
}

pub(super) fn needs_payload(
    select: fn(&[u8]) -> bool,
    prefix: &[u8],
    clock: Option<&mut PhysicalClock>,
) -> Result<bool, ContainerError> {
    if select(prefix) {
        return Ok(true);
    }
    if let Some(clock) = clock {
        if !matches!(
            super::version_clock::clock_read(prefix),
            super::version_clock::ClockRead::PrefixOnly
        ) {
            return Ok(true);
        }
        clock.observe_frame(prefix)?;
    }
    Ok(false)
}

impl Container {
    /// Maximum payload length in the current file, including unselected records.
    pub fn max_frame_length(&self) -> Result<u64, ContainerError> {
        if self.replay_directory.complete && self.replay_directory.extent == self.extent()? {
            return Ok(self.replay_directory.max_length);
        }
        let mut max_length = 0;
        let mut cursor = self.physical_cursor()?;
        while let Some(frame) = cursor.next_frame()? {
            max_length = max_length.max(frame.object().length);
        }
        Ok(max_length)
    }

    /// Select payloads while advancing the same physical clock through every
    /// frame, including reservations and publications belonging to other stores.
    pub fn scan_clocked_matching_frames(
        &self,
        select: fn(&[u8]) -> bool,
    ) -> Result<ClockedFrameScan<'_>, ContainerError> {
        Ok(ClockedFrameScan {
            cursor: self.matching_physical_cursor(select)?,
            clock: PhysicalClock::default(),
            payload: Vec::new(),
            select,
        })
    }

    /// Stream selected frames in physical order. The selector sees the first
    /// 64 payload bytes, or the complete payload if shorter. A match yields
    /// the original full payload and object reference.
    pub fn matching_physical_cursor(
        &self,
        select: fn(&[u8]) -> bool,
    ) -> Result<PhysicalCursor<'_>, ContainerError> {
        let mut cursor = self.physical_cursor()?;
        cursor.select = Some(select);
        if cursor.file_len == self.replay_directory.extent {
            cursor.directory = &self.replay_directory.entries;
        }
        Ok(cursor)
    }

    /// Read only the selected frame payloads into the reusable scan buffer.
    pub fn scan_matching_frames(
        &self,
        select: fn(&[u8]) -> bool,
    ) -> Result<FrameScan<'_>, ContainerError> {
        Ok(FrameScan {
            cursor: self.matching_physical_cursor(select)?,
            payload: Vec::new(),
        })
    }

    /// Release transient frame prefixes after rebuilding a mounted session.
    pub fn release_replay_directory(&mut self) {
        self.replay_directory = ReplayDirectory::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn complete_directory_keeps_large_frames_after_reaching_its_budget() {
        let mut directory = ReplayDirectory::new(64 * 1024 * 1024, true);
        let large = ObjectRef {
            offset: 4096,
            length: 4096,
        };
        directory
            .entries
            .resize_with(MAX_COMPLETE_DIRECTORY_ENTRIES - 1, || ReplayEntry {
                object: ObjectRef {
                    offset: 40,
                    length: 1,
                },
                prefix: [0; REPLAY_PREFIX_BYTES],
            });
        directory.record(large, &[7; REPLAY_PREFIX_BYTES]);
        assert_eq!(directory.entries.len(), MAX_COMPLETE_DIRECTORY_ENTRIES);

        directory.record(
            ObjectRef {
                offset: 8200,
                length: 1,
            },
            b"x",
        );
        assert!(!directory.index_all);
        assert_eq!(directory.entries.len(), 1);
        assert_eq!(directory.entries[0].object, large);
        assert_eq!(directory.entries[0].prefix, [7; REPLAY_PREFIX_BYTES]);
    }
}
