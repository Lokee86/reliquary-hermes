//! Due work uses the existing owner processing lease and Dream routes.
use super::*;
use crate::{
    LiveStage, fixed_dream::DreamAccess, instance_processing::ProcessingLive, live_status::LiveWork,
};
use reliquary_application::{
    DreamOwnerWriter, SwitchboardEmbeddingEndpoint,
    dream_fixed_pool::FixedDreamRun,
    live_processing::{
        begin_fixed_maintenance, commit_dream_maintenance, dream_maintenance_due,
        dream_maintenance_next_due, enroll_dream_maintenance, finish_empty_dream_maintenance,
        prepare_dream_maintenance, recover_dream_maintenance,
    },
};
use reliquary_owner_session::{
    DreamMaintenancePass, FixedDreamScope, ManagementRead,
    model::{CompatibilityProfileId, MemoryId},
};
use reliquary_switchboard::{EmbeddingEndpoint, GeneralEndpoint};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::sync::Arc;

#[derive(Clone)]
pub struct DreamMaintenanceRoutes {
    pub dream: Arc<dyn GeneralEndpoint>,
    pub embedding: Arc<dyn EmbeddingEndpoint>,
}

pub(crate) type Mount = ([u8; 32], (u64, u64));

#[derive(Default)]
pub(crate) struct MaintenanceCursor {
    mount: Option<Mount>,
    version: u64,
    after: Option<MemoryId>,
    earliest_due: Option<i64>,
    idle: bool,
    pub(super) profile: Option<CompatibilityProfileId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MaintenanceStep {
    Idle,
    Scanned,
    Completed,
}

fn mount(read: &ManagementRead<'_>) -> Mount {
    (read.history_generation, read.file_identity)
}

impl MaintenanceCursor {
    fn restart_scan(&mut self) {
        self.after = None;
        self.earliest_due = None;
        self.idle = false;
    }

    fn consider(&mut self, deadline: i64) {
        self.earliest_due = Some(
            self.earliest_due
                .map_or(deadline, |prior| prior.min(deadline)),
        );
    }
}

impl Instance {
    fn remember_maintenance_deadline(
        &self,
        owner: OwnerId,
        phy: bool,
        source: MemoryId,
        cursor: &mut MaintenanceCursor,
    ) -> Result<(), GatewayError> {
        if let Some(deadline) = self.with_management_read(owner, phy, |read| {
            read.dream_maintenance_memory(source)
                .and_then(dream_maintenance_next_due)
        })? {
            cursor.consider(deadline);
        }
        Ok(())
    }

    pub(crate) fn with_maintenance_writer<T>(
        &self,
        owner: OwnerId,
        phy: bool,
        expected: Mount,
        action: impl FnOnce(
            &mut DreamOwnerWriter<'_>,
        ) -> Result<T, reliquary_application::DreamWorkflowError>,
    ) -> Result<T, GatewayError> {
        let result = if phy {
            self.with_entity_phy_writer(owner, |w| {
                if mount(&w.management_read()?) != expected {
                    return Err(GatewayError::OwnerSession(OwnerSessionError::StaleDreamCut));
                }
                Ok(action(&mut DreamOwnerWriter::Phy(w)))
            })??
        } else {
            self.with_rel_writer(owner, |w| {
                if mount(&w.read_session().management_read()) != expected {
                    return Err(GatewayError::OwnerSession(OwnerSessionError::StaleDreamCut));
                }
                Ok(action(&mut DreamOwnerWriter::Rel(w)))
            })??
        };
        result.map_err(dream::dream_error)
    }

    fn maintenance_withdrawn(
        &self,
        owner: OwnerId,
        phy: bool,
        ids: impl IntoIterator<Item = MemoryId>,
    ) -> Result<BTreeSet<MemoryId>, GatewayError> {
        if !phy {
            return Ok(BTreeSet::new());
        }
        let records = self.with_management_read(owner, true, |read| {
            ids.into_iter()
                .filter_map(|id| read.memory_record(id, None).ok().cloned())
                .collect::<Vec<_>>()
        })?;
        self.withdrawn_phy_memories(&records)
    }

    pub(crate) fn dream_maintenance_step<G>(
        &self,
        owner: OwnerId,
        phy: bool,
        cursor: &mut MaintenanceCursor,
        routes: &DreamMaintenanceRoutes,
        work: &Arc<LiveWork>,
        clock: impl Fn() -> i64,
        stopped: impl Fn() -> bool + Sync,
        guard: impl Fn() -> Result<G, GatewayError>,
    ) -> Result<MaintenanceStep, GatewayError> {
        let time = clock();
        let (fixed, legacy_pending) = self.with_management_read(owner, phy, |read| {
            let fixed = read.fixed_dream_capture().map(|c| {
                let pass = match &c.scope {
                    FixedDreamScope::Maintenance { pass, .. } => Some(*pass),
                    _ => None,
                };
                (pass, c.profile, mount(&read))
            });
            (fixed, read.pending_dream_maintenance().is_some())
        })?;
        if let Some((pass, profile, identity)) = fixed {
            let Some(pass) = pass else {
                return Ok(MaintenanceStep::Idle);
            };
            let access = DreamAccess::Maintenance {
                owner,
                phy,
                mount: identity,
            };
            return self
                .run_fixed_maintenance(access, routes, work, pass, profile, stopped, guard, clock);
        }
        let snapshot = self.with_management_read(owner, phy, |read| {
            let identity = mount(&read);
            let version = read.versions().0;
            if cursor.mount != Some(identity) {
                cursor.mount = Some(identity);
                cursor.profile = None;
                cursor.restart_scan();
            } else if cursor.version != version {
                cursor.restart_scan();
            }
            cursor.version = version;
            if read
                .pending_dream_maintenance()
                .is_some_and(|pending| pending.published_at_ns.is_some())
            {
                return Some((identity, true, Vec::new(), cursor.after));
            }
            if cursor.idle {
                if cursor.earliest_due.is_none_or(|deadline| deadline > time) {
                    return None;
                }
                cursor.restart_scan();
            }
            let (rows, tail) = read.dream_maintenance_page(cursor.after);
            Some((identity, false, rows, tail))
        })?;
        let Some((identity, recover, rows, tail)) = snapshot else {
            return Ok(MaintenanceStep::Idle);
        };
        if recover {
            let _route = guard()?;
            self.with_maintenance_writer(owner, phy, identity, recover_dream_maintenance)?;
            return Ok(MaintenanceStep::Completed);
        }
        let Some(tail) = tail else {
            cursor.idle = true;
            return Ok(MaintenanceStep::Idle);
        };
        if rows.iter().any(|row| row.clock.is_none()) {
            let _route = guard()?;
            self.with_maintenance_writer(owner, phy, identity, |writer| {
                enroll_dream_maintenance(writer, &rows, time)
            })?;
            // Revisit the same page once to account for the seeded deadlines.
            return Ok(MaintenanceStep::Scanned);
        }
        let mut ready = None;
        for row in rows {
            if dream_maintenance_due(row, time) {
                ready = Some(row.id);
                break;
            }
            if let Some(deadline) = dream_maintenance_next_due(row) {
                cursor.consider(deadline);
            }
        }
        let Some(source) = ready else {
            cursor.after = Some(tail);
            return Ok(MaintenanceStep::Scanned);
        };
        if self
            .maintenance_withdrawn(owner, phy, [source])?
            .contains(&source)
        {
            cursor.after = Some(source);
            return Ok(MaintenanceStep::Scanned);
        }
        if !phy {
            self.validate_live_processing(owner)?;
        }
        let empty = {
            let _route = guard()?;
            self.with_maintenance_writer(owner, phy, identity, |writer| {
                finish_empty_dream_maintenance(writer, source, time)
            })?
        };
        if empty {
            cursor.after = Some(source);
            self.remember_maintenance_deadline(owner, phy, source, cursor)?;
            return Ok(MaintenanceStep::Completed);
        }
        if work.stage().is_none() {
            work.begin(
                LiveStage::Vectors,
                crate::diagnostics::OperationReference::new(),
                None,
            );
        }
        let embedding = SwitchboardEmbeddingEndpoint::new(ProcessingLive::embedding(
            work,
            routes.embedding.clone(),
        ));
        let profile = match cursor.profile {
            Some(profile) => profile,
            None => {
                let _route = guard()?;
                let profile = self.publish_embedding_profile(owner, &embedding)?;
                cursor.profile = Some(profile);
                profile
            }
        };
        let vectors = self.prepare_owner_memory_vectors(owner, profile, &[source], &embedding)?;
        {
            let _route = guard()?;
            self.publish_owner_memory_vectors(&vectors)?;
        }
        if !legacy_pending {
            let pass = {
                let _route = guard()?;
                self.with_maintenance_writer(owner, phy, identity, |writer| {
                    begin_fixed_maintenance(writer, source, time)
                })?
            };
            let Some(pass) = pass else {
                return Ok(MaintenanceStep::Scanned);
            };
            let access = DreamAccess::Maintenance {
                owner,
                phy,
                mount: identity,
            };
            let step = self.run_fixed_maintenance(
                access, routes, work, pass, profile, stopped, guard, clock,
            )?;
            if step == MaintenanceStep::Completed {
                cursor.after = Some(source);
                self.remember_maintenance_deadline(owner, phy, source, cursor)?;
            }
            return Ok(step);
        }
        let mut withdrawn = BTreeSet::new();
        let prepared = loop {
            let captured = {
                let _route = guard()?;
                self.with_maintenance_writer(owner, phy, identity, |writer| {
                    prepare_dream_maintenance(writer, source, profile, time, |id| {
                        !withdrawn.contains(&id)
                    })
                })?
            };
            let Some(prepared) = captured else {
                cursor.after = Some(source);
                self.remember_maintenance_deadline(owner, phy, source, cursor)?;
                return Ok(MaintenanceStep::Completed);
            };
            let removed =
                self.maintenance_withdrawn(owner, phy, prepared.endpoints().iter().copied())?;
            if removed.contains(&source) {
                cursor.after = Some(source);
                return Ok(MaintenanceStep::Scanned);
            }
            if removed.is_empty() {
                break prepared;
            }
            withdrawn.extend(removed);
        };
        work.running(LiveStage::Dream);
        let endpoint = ProcessingLive::general(work, LiveStage::Dream, routes.dream.clone());
        let evaluated = prepared
            .evaluate(SharedEndpoint(endpoint))
            .map_err(dream::dream_error)?;
        let _route = guard()?;
        if !self
            .maintenance_withdrawn(owner, phy, evaluated.observed_memories())?
            .is_empty()
        {
            return Err(OwnerSessionError::StaleDreamCut.into());
        }
        self.with_maintenance_writer(owner, phy, identity, |writer| {
            commit_dream_maintenance(writer, &evaluated, clock())
        })?;
        cursor.after = Some(source);
        self.remember_maintenance_deadline(owner, phy, source, cursor)?;
        Ok(MaintenanceStep::Completed)
    }

    #[allow(clippy::too_many_arguments)]
    fn run_fixed_maintenance<G>(
        &self,
        access: DreamAccess<'_>,
        routes: &DreamMaintenanceRoutes,
        work: &Arc<LiveWork>,
        pass: DreamMaintenancePass,
        profile: CompatibilityProfileId,
        stopped: impl Fn() -> bool + Sync,
        guard: impl Fn() -> Result<G, GatewayError>,
        clock: impl Fn() -> i64,
    ) -> Result<MaintenanceStep, GatewayError> {
        let endpoint = SharedEndpoint(ProcessingLive::general(
            work,
            LiveStage::Dream,
            routes.dream.clone(),
        ));
        let binding: [u8; 32] = Sha256::digest(endpoint.model().as_bytes()).into();
        let run = FixedDreamRun {
            scope: FixedDreamScope::Maintenance { pass, binding },
            model: endpoint.model(),
            route_policy: binding,
            profile,
        };
        work.running(LiveStage::Dream);
        let complete = self.run_fixed_dream(
            access,
            &run,
            &[pass.source],
            &endpoint,
            stopped,
            guard,
            clock,
        )?;
        Ok(if complete {
            MaintenanceStep::Completed
        } else {
            MaintenanceStep::Scanned
        })
    }
}
