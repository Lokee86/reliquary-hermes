use crate::{CheckpointClock, ContainerError, grouped_clock, publication_envelope};
use std::collections::{BTreeMap, BTreeSet};

const V1: &[u8; 8] = b"RELVERS1";
const V2: &[u8; 8] = b"RELVERS2";

// Reservation records fit in the scan prefix, and publication clocks depend
// only on their envelope header and inner marker. Grouped Insomnia clocks need
// at most 85 prefix bytes, while RELXMEM2 authenticates the full bounded frame.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ClockRead {
    PrefixOnly,
    ExtendedPrefix(usize),
    FullBounded(usize),
}

pub(super) fn clock_read(prefix: &[u8]) -> ClockRead {
    if prefix.starts_with(b"RELINSC7") || prefix.starts_with(b"RELINSC8") {
        ClockRead::ExtendedPrefix(grouped_clock::MAX_INSOMNIA_CLOCK_BYTES)
    } else if prefix.starts_with(b"RELXMEM2") {
        ClockRead::FullBounded(grouped_clock::MAX_EXTERNAL_FRAME_BYTES)
    } else {
        ClockRead::PrefixOnly
    }
}

/// A forward replay of the current Container clock in physical frame order.
pub struct PhysicalClock {
    next_version: u64,
    transaction_times: BTreeMap<u64, i64>,
    standalone_reservations: BTreeSet<u64>,
}

impl Default for PhysicalClock {
    fn default() -> Self {
        Self {
            next_version: 1,
            transaction_times: BTreeMap::new(),
            standalone_reservations: BTreeSet::new(),
        }
    }
}

impl PhysicalClock {
    pub(crate) fn from_checkpoint(checkpoint: CheckpointClock) -> Self {
        Self {
            next_version: checkpoint.next_version,
            transaction_times: checkpoint.transaction_times,
            standalone_reservations: checkpoint.standalone_reservations,
        }
    }

    /// Validate the next physical frame and return the highest allocated version.
    pub fn observe_frame(&mut self, payload: &[u8]) -> Result<u64, ContainerError> {
        observe_payload(
            &mut self.next_version,
            &mut self.transaction_times,
            &mut self.standalone_reservations,
            payload,
        )?;
        Ok(self.next_version - 1)
    }

    pub(crate) fn into_state(self) -> (u64, BTreeMap<u64, i64>, BTreeSet<u64>) {
        (
            self.next_version,
            self.transaction_times,
            self.standalone_reservations,
        )
    }
}

pub(crate) fn encode(version: u64, time: Option<i64>) -> Vec<u8> {
    match time {
        Some(time) => {
            let mut out = Vec::with_capacity(24);
            out.extend_from_slice(V2);
            out.extend_from_slice(&version.to_le_bytes());
            out.extend_from_slice(&time.to_le_bytes());
            out
        }
        None => {
            let mut out = Vec::with_capacity(16);
            out.extend_from_slice(V1);
            out.extend_from_slice(&version.to_le_bytes());
            out
        }
    }
}

pub(crate) fn observe_range(next: &mut u64, start: u64, count: u64) -> Result<(), ContainerError> {
    if count == 0 {
        return Ok(());
    }
    if start != *next {
        return Err(ContainerError::InvalidVersionRecord);
    }
    *next = start
        .checked_add(count)
        .ok_or(ContainerError::VersionExhausted)?;
    Ok(())
}

fn observe_payload(
    next: &mut u64,
    times: &mut BTreeMap<u64, i64>,
    reservations: &mut BTreeSet<u64>,
    bytes: &[u8],
) -> Result<(), ContainerError> {
    if bytes.len() >= 8 && (&bytes[..8] == V1 || &bytes[..8] == V2) {
        let expected = if &bytes[..8] == V1 { 16 } else { 24 };
        if bytes.len() != expected {
            return Err(ContainerError::InvalidVersionRecord);
        }
        let version = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
        observe_range(next, version, 1)?;
        if expected == 24 {
            times.insert(
                version,
                i64::from_le_bytes(bytes[16..24].try_into().unwrap()),
            );
        }
        reservations.insert(version);
        return Ok(());
    }
    if let Some((version, clock)) = publication_envelope::decode_clock(bytes)? {
        match clock {
            publication_envelope::Clock::Allocate(time) => {
                observe_range(next, version, 1)?;
                if let Some(time) = time {
                    times.insert(version, time);
                }
            }
            publication_envelope::Clock::BindReserved => {
                if !reservations.remove(&version) {
                    return Err(ContainerError::InvalidVersionRecord);
                }
            }
        }
        return Ok(());
    }
    if let Some((start, count, time)) = grouped_clock::insomnia_range(bytes)? {
        observe_range(next, start, u64::from(count))?;
        if let Some(time) = time {
            observe_time_range(times, start, u64::from(count), time)?;
        }
    }
    if let Some((start, count, time)) = grouped_clock::external_range(bytes)? {
        observe_range(next, start, u64::from(count))?;
        observe_time_range(times, start, u64::from(count), time)?;
    }
    Ok(())
}

fn observe_time_range(
    times: &mut BTreeMap<u64, i64>,
    start: u64,
    count: u64,
    time: i64,
) -> Result<(), ContainerError> {
    for offset in 0..count {
        let version = start
            .checked_add(offset)
            .ok_or(ContainerError::VersionExhausted)?;
        if let Some(old) = times.insert(version, time) {
            if old != time {
                return Err(ContainerError::InvalidVersionRecord);
            }
        }
    }
    Ok(())
}
