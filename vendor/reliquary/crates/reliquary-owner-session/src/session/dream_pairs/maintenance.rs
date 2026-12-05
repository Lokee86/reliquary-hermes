//! Owner-local Dream cadence records. Their replay shares the evaluated-pair scan.
use super::*;
use serde::{Deserialize, Serialize};

pub(in crate::session) const PREFIX: &[u8; 6] = b"RELDMN";
const MAGIC: &[u8; 8] = b"RELDMN01";
pub(in crate::session) const PAGE: usize = 128;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DreamMaintenanceClock {
    pub source_time_ns: Option<i64>,
    pub epoch: Option<u64>,
    pub completed_at_ns: i64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DreamMaintenancePass {
    pub source: MemoryId,
    pub source_time_ns: Option<i64>,
    pub epoch: Option<u64>,
    pub publication: [u8; 32],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PendingDreamMaintenance {
    pub pass: DreamMaintenancePass,
    pub published_at_ns: Option<i64>,
}

#[derive(Clone, Copy, Debug)]
pub struct DreamMaintenanceMemory {
    pub id: MemoryId,
    pub source_time_ns: Option<i64>,
    pub clock: Option<DreamMaintenanceClock>,
}

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Maintenance {
    pub clocks: BTreeMap<MemoryId, DreamMaintenanceClock>,
    pub pending: Option<PendingDreamMaintenance>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    owner: [u8; 16],
    change: Change,
}

#[derive(Serialize, Deserialize)]
pub(in crate::session) enum Change {
    Enroll(Vec<(MemoryId, DreamMaintenanceClock)>),
    Begin(DreamMaintenancePass),
    Complete([u8; 32], DreamMaintenanceClock),
    Cancel([u8; 32]),
}

impl DreamPairs {
    pub(in crate::session) fn maintenance_clock(
        &self,
        id: MemoryId,
    ) -> Option<DreamMaintenanceClock> {
        self.maintenance.clocks.get(&id).copied()
    }

    pub(in crate::session) fn pending_maintenance(&self) -> Option<PendingDreamMaintenance> {
        self.maintenance.pending
    }

    pub(in crate::session) fn replay_maintenance(
        &mut self,
        payload: &[u8],
        known: impl Fn(MemoryId) -> bool,
    ) -> Result<(), OwnerSessionError> {
        if !payload.starts_with(MAGIC) || payload.len() > 64 * 1024 {
            return Err(invalid());
        }
        let record: Record =
            serde_json::from_slice(&payload[MAGIC.len()..]).map_err(|_| invalid())?;
        if record.owner != self.owner
            || matches!(&record.change, Change::Enroll(rows) if rows.iter().any(|(id, _)| !known(*id)))
        {
            return Err(invalid());
        }
        self.validate_maintenance(&record.change)?;
        self.apply_maintenance(record.change);
        Ok(())
    }

    pub(in crate::session) fn append_maintenance(
        &mut self,
        container: &mut Container,
        change: Change,
    ) -> Result<(), OwnerSessionError> {
        if container.owner_id() != self.owner || container.identity() != self.identity {
            return Err(invalid());
        }
        self.validate_maintenance(&change)?;
        let record = Record {
            owner: self.owner,
            change,
        };
        let mut bytes = MAGIC.to_vec();
        serde_json::to_writer(&mut bytes, &record).map_err(|_| invalid())?;
        container.append(&bytes)?;
        container.sync()?;
        self.apply_maintenance(record.change);
        Ok(())
    }

    fn validate_maintenance(&self, change: &Change) -> Result<(), OwnerSessionError> {
        let valid = match change {
            Change::Enroll(rows) => {
                !rows.is_empty()
                    && rows.len() <= PAGE
                    && rows.windows(2).all(|pair| pair[0].0 < pair[1].0)
                    && rows.iter().all(|(id, clock)| {
                        clock.source_time_ns.is_some() == clock.epoch.is_some()
                            && !self.maintenance.clocks.contains_key(id)
                    })
            }
            Change::Begin(pass) => {
                pass.source_time_ns.is_some() == pass.epoch.is_some()
                    && self
                        .maintenance
                        .clocks
                        .get(&pass.source)
                        .is_some_and(|clock| {
                            clock.source_time_ns != pass.source_time_ns
                                || pass.epoch.is_none()
                                || pass.epoch > clock.epoch
                        })
                    && self.maintenance.pending.is_none_or(|pending| {
                        pending.published_at_ns.is_none()
                            && pending.pass.publication != pass.publication
                    })
                    && !self.batch_fingerprints.contains_key(&pass.publication)
            }
            Change::Complete(publication, clock) => {
                self.maintenance.pending.is_some_and(|pending| {
                    pending.pass.publication == *publication
                        && clock.source_time_ns == pending.pass.source_time_ns
                        && clock.epoch.is_some() == pending.pass.epoch.is_some()
                        && clock.epoch >= pending.pass.epoch
                        && clock.completed_at_ns
                            >= self.maintenance.clocks[&pending.pass.source].completed_at_ns
                        && pending
                            .published_at_ns
                            .is_none_or(|time| time == clock.completed_at_ns)
                })
            }
            Change::Cancel(publication) => self.maintenance.pending.is_some_and(|pending| {
                pending.pass.publication == *publication && pending.published_at_ns.is_none()
            }),
        };
        if valid { Ok(()) } else { Err(invalid()) }
    }

    fn apply_maintenance(&mut self, change: Change) {
        match change {
            Change::Enroll(rows) => self.maintenance.clocks.extend(rows),
            Change::Begin(pass) => {
                self.maintenance.pending = Some(PendingDreamMaintenance {
                    pass,
                    published_at_ns: None,
                });
            }
            Change::Complete(_, clock) => {
                if let Some(pending) = self.maintenance.pending.take() {
                    self.maintenance.clocks.insert(pending.pass.source, clock);
                }
            }
            Change::Cancel(_) => self.maintenance.pending = None,
        }
    }
}
