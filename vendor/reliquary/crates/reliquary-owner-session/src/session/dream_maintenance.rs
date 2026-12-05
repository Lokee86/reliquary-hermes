//! Publish Dream maintenance metadata under the same owner lease as the batch.
use super::dream_pairs::maintenance::Change;
use super::*;
use reliquary_memory_core::MemoryRecord;

pub(super) fn active_for_dream(record: &MemoryRecord) -> bool {
    !record.archived
        && record.superseded_by.is_none()
        && matches!(record.lifecycle_state.as_str(), "knowledge" | "canonical")
}

macro_rules! maintenance_writer {
    ($writer:ty) => {
        impl $writer {
            pub fn enroll_dream_maintenance(
                &mut self,
                seeds: Vec<(MemoryId, DreamMaintenanceClock)>,
            ) -> Result<(), OwnerSessionError> {
                self.write_maintenance(Change::Enroll(seeds))
            }

            pub fn begin_dream_maintenance(
                &mut self,
                pass: DreamMaintenancePass,
            ) -> Result<(), OwnerSessionError> {
                self.write_maintenance(Change::Begin(pass))
            }

            pub fn complete_dream_maintenance(
                &mut self,
                publication: [u8; 32],
                clock: DreamMaintenanceClock,
            ) -> Result<(), OwnerSessionError> {
                self.write_maintenance(Change::Complete(publication, clock))
            }

            pub fn cancel_retired_dream_maintenance(
                &mut self,
                publication: [u8; 32],
            ) -> Result<(), OwnerSessionError> {
                self.write_maintenance(Change::Cancel(publication))
            }

            fn write_maintenance(&mut self, change: Change) -> Result<(), OwnerSessionError> {
                self.check_maintenance(&change)?;
                self.append_dream_maintenance(change)
            }

            fn check_maintenance(&self, change: &Change) -> Result<(), OwnerSessionError> {
                let read = self.maintenance_read()?;
                let valid = match change {
                    Change::Enroll(seeds) => seeds.iter().all(|(id, clock)| {
                        read.dream_maintenance_memory(*id)
                            .is_some_and(|row| row.source_time_ns == clock.source_time_ns)
                    }),
                    Change::Begin(pass) => read
                        .dream_maintenance_memory(pass.source)
                        .is_some_and(|row| row.source_time_ns == pass.source_time_ns),
                    Change::Complete(publication, _) => {
                        read.pending_dream_maintenance().is_some_and(|pending| {
                            pending.pass.publication == *publication
                                && (pending.published_at_ns.is_some()
                                    || read.dream_maintenance_memory(pending.pass.source).is_some())
                        })
                    }
                    Change::Cancel(publication) => {
                        read.pending_dream_maintenance().is_some_and(|pending| {
                            pending.pass.publication == *publication
                                && pending.published_at_ns.is_none()
                                && read.dream_maintenance_memory(pending.pass.source).is_none()
                        })
                    }
                };
                if valid {
                    Ok(())
                } else {
                    Err(OwnerSessionError::StaleDreamCut)
                }
            }
        }
    };
}

maintenance_writer!(RelWriter);
maintenance_writer!(PhyWriter);

impl RelWriter {
    fn maintenance_read(&self) -> Result<ManagementRead<'_>, OwnerSessionError> {
        self.ensure_write_ready()?;
        Ok(self.session.management_read())
    }

    fn append_dream_maintenance(&mut self, change: Change) -> Result<(), OwnerSessionError> {
        if self.container.writer_lease_proof().is_none()
            || self.session.writer_lease_proof != self.container.writer_lease_proof()
        {
            return Err(OwnerSessionError::StaleDreamCut);
        }
        let result = self
            .session
            .common
            .dream_pairs
            .append_maintenance(&mut self.container, change);
        if matches!(result, Err(OwnerSessionError::Container(_))) {
            self.session.write_poisoned = true;
        } else if result.is_ok() {
            self.session.writer_lease_proof = self.container.writer_lease_proof();
        }
        result
    }
}

impl PhyWriter {
    fn maintenance_read(&self) -> Result<ManagementRead<'_>, OwnerSessionError> {
        self.management_read()
    }

    fn append_dream_maintenance(&mut self, change: Change) -> Result<(), OwnerSessionError> {
        if self.poisoned
            || self.container.writer_lease_proof().is_none()
            || self.writer_lease_proof != self.container.writer_lease_proof()
        {
            return Err(OwnerSessionError::StaleDreamCut);
        }
        let result = self
            .common
            .dream_pairs
            .append_maintenance(&mut self.container, change);
        if matches!(result, Err(OwnerSessionError::Container(_))) {
            self.poisoned = true;
        } else if result.is_ok() {
            self.writer_lease_proof = self.container.writer_lease_proof();
        }
        result
    }
}
