//! Run Application-declared LIVE stages on the normal processing lease.
pub(crate) mod dream;
pub(super) mod maintenance;
use crate::{
    GatewayError, Instance, OwnerId, OwnerSessionError, ProcessingState,
    entity_processing::{EntityStages, EntityTargets},
    fixed_dream::DreamAccess,
    insomnia_worker::{SharedEndpoint, now_ns},
    processing_stages::ImportProcessingRoutes,
};
use maintenance::{DreamMaintenanceRoutes, MaintenanceCursor, MaintenanceStep};
use reliquary_application::{
    SwitchboardEmbeddingEndpoint,
    dream_fixed_pool::FixedDreamRun,
    live_processing::{LiveDreamState, LiveProcessingSelection, LiveStageProgress},
    processing_plan::{ImportStage, StageState},
};
use reliquary_switchboard::GeneralEndpoint;
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};

impl Instance {
    pub(crate) fn validate_live_processing(&self, owner: OwnerId) -> Result<(), GatewayError> {
        Ok(self.with_rel_writer(owner, |writer| writer.validate_live_processing())??)
    }

    pub(crate) fn with_live_source<T>(
        &self,
        source: OwnerId,
        operation: impl FnOnce() -> Result<T, GatewayError>,
    ) -> Result<T, GatewayError> {
        self.with_rel_writer(source, |writer| {
            writer.validate_live_processing()?;
            operation()
        })?
    }

    pub fn live_stage_status(
        &self,
        owner: OwnerId,
        phy: Option<OwnerId>,
        stage: ImportStage,
    ) -> Result<LiveStageProgress, GatewayError> {
        match stage {
            ImportStage::Entity => Ok(self
                .entity_resolution_work(owner, &self.live_entity_targets(owner, phy)?, 0)?
                .0),
            ImportStage::Dream => Ok(self
                .live_dream_work(owner, &self.live_entity_targets(owner, phy)?, 0)?
                .0),
            _ => Err(GatewayError::RetrievalUnavailable(
                "unsupported LIVE stage status",
            )),
        }
    }

    fn live_entity_targets(
        &self,
        owner: OwnerId,
        phy: Option<OwnerId>,
    ) -> Result<EntityTargets, GatewayError> {
        if let Some(phy) = phy {
            self.authorize_routed_owners(owner, phy)?;
        }
        self.with_reliquary(owner, |rel| {
            let mut local = Vec::new();
            let mut private = Vec::new();
            let mut seen_local = BTreeSet::new();
            let mut seen_private = BTreeSet::new();
            rel.visit_live_outputs(phy.map(OwnerId::as_bytes), |row| {
                local.extend(row.local.into_iter().filter(|id| seen_local.insert(*id)));
                private.extend(row.routed.into_iter().filter(|id| seen_private.insert(*id)));
            });
            let mut targets = vec![(owner, local)];
            if let Some(phy) = phy {
                targets.push((phy, private));
            }
            targets
        })
    }

    pub fn live_routed_memory_count(
        &self,
        owner: OwnerId,
        phy: OwnerId,
    ) -> Result<usize, GatewayError> {
        self.authorize_routed_owners(owner, phy)?;
        let count = self.with_reliquary(owner, |rel| {
            let mut count = 0;
            rel.visit_live_outputs(Some(phy.as_bytes()), |output| count += output.routed.len());
            count
        })?;
        self.authorize_routed_owners(owner, phy)?;
        Ok(count)
    }
}

pub(crate) fn run_live_stages(
    instance: &Instance,
    owner: OwnerId,
    phy: Option<OwnerId>,
    routes: ImportProcessingRoutes,
    selection: LiveProcessingSelection,
    limit: usize,
    stop: &AtomicBool,
    live: &crate::instance_processing::ProcessingLive,
    mut report: impl FnMut(LiveStageProgress),
) -> Result<ProcessingState, GatewayError> {
    let stopped = || stop.load(Ordering::Acquire);
    let mut maintenance_completed = 0;
    let targets = instance.live_entity_targets(owner, phy)?;
    let entities = EntityStages {
        instance,
        source: owner,
        open_import: None,
        stop,
        live,
    };
    let mut dream_work = Vec::new();
    let mut dream_status = LiveStageProgress::new(ImportStage::Dream);
    let mut profile = None;
    let mut unsupported = false;
    for &stage in selection.stages() {
        if stopped() {
            return Ok(ProcessingState::Stopped);
        }
        let mut progress = LiveStageProgress::new(stage);
        progress.state = StageState::Executed;
        report(progress.clone());
        let result = (|| -> Result<(), GatewayError> {
            match stage {
                ImportStage::EntityExtraction => {
                    progress =
                        entities.extract(&targets, routes.entity_extraction.as_ref(), limit)?;
                }
                ImportStage::Entity => {
                    progress = entities.resolve(&targets, routes.entity.as_ref(), limit)?.0;
                }
                ImportStage::Vectors => {
                    live.rel.running(crate::LiveStage::Vectors);
                    (dream_status, dream_work) =
                        instance.live_dream_work(owner, &targets, limit)?;
                    if !dream_work.is_empty() {
                        progress.pending = dream_work
                            .iter()
                            .filter(|(state, _, _)| *state == LiveDreamState::Pending)
                            .count();
                        let Some(endpoint) = routes.embedding.as_ref() else {
                            progress.state = StageState::NotConfigured;
                            return Ok(());
                        };
                        let routed =
                            phy.filter(|phy| dream_work.iter().any(|(_, owner, _)| owner == phy));
                        if stopped() {
                            return Ok(());
                        }
                        instance.validate_live_processing(owner)?;
                        let rel_endpoint = SwitchboardEmbeddingEndpoint::new(
                            crate::instance_processing::ProcessingLive::embedding(
                                &live.rel,
                                endpoint.clone(),
                            ),
                        );
                        let id = instance.live_dream_profile(owner, routed, &rel_endpoint)?;
                        profile = Some(id);
                        for &(state, target, memory) in &dream_work {
                            if stopped() {
                                break;
                            }
                            if state == LiveDreamState::Started {
                                continue;
                            }
                            let status = live.owner(target == owner, crate::LiveStage::Vectors);
                            let endpoint = SwitchboardEmbeddingEndpoint::new(
                                crate::instance_processing::ProcessingLive::embedding(
                                    status,
                                    endpoint.clone(),
                                ),
                            );
                            instance.validate_live_processing(owner)?;
                            let vectors = instance.prepare_owner_memory_vectors(
                                target,
                                id,
                                &[memory],
                                &endpoint,
                            )?;
                            if stopped() {
                                break;
                            }
                            if target == owner {
                                instance.publish_owner_memory_vectors(&vectors)?;
                            } else {
                                instance.authorize_routed_owners(owner, target)?;
                                instance.with_live_source(owner, || {
                                    instance.publish_owner_memory_vectors(&vectors)
                                })?;
                            }
                            progress.pending -= 1;
                            progress.completed += 1;
                            status.committed(crate::LiveStage::Vectors, None);
                        }
                    }
                    progress.finish_status();
                }
                ImportStage::Dream => {
                    progress = dream_status.clone();
                    if let Some(profile) = profile {
                        let Some(endpoint) = routes.dream.as_ref() else {
                            progress.state = StageState::NotConfigured;
                            return Ok(());
                        };
                        for target in std::iter::once(owner).chain(phy) {
                            let memories: Vec<_> = dream_work
                                .iter()
                                .filter_map(|&(_, id, memory)| (id == target).then_some(memory))
                                .collect();
                            if memories.is_empty() {
                                continue;
                            }
                            let continuing_maintenance = instance.with_management_read(target, target != owner, |read| {
                                read.fixed_dream_capture().is_some_and(|capture| {
                                    matches!(capture.scope, reliquary_owner_session::FixedDreamScope::Maintenance { .. })
                                })
                            })?;
                            if continuing_maintenance && let Some(embedding) = &routes.embedding {
                                let maintenance = DreamMaintenanceRoutes {
                                    dream: endpoint.clone(),
                                    embedding: embedding.clone(),
                                };
                                instance.dream_maintenance_step(
                                    target,
                                    target != owner,
                                    &mut MaintenanceCursor::default(),
                                    &maintenance,
                                    live.owner(target == owner, crate::LiveStage::Dream),
                                    now_ns,
                                    stopped,
                                    || Ok(()),
                                )?;
                            }
                            if stopped() {
                                break;
                            }
                            let status = live.owner(target == owner, crate::LiveStage::Dream);
                            let endpoint = SharedEndpoint(
                                crate::instance_processing::ProcessingLive::general(
                                    status,
                                    crate::LiveStage::Dream,
                                    endpoint.clone(),
                                ),
                            );
                            let run = FixedDreamRun {
                                scope: FixedDreamRun::live_scope(
                                    owner.as_bytes(),
                                    None,
                                    endpoint.model(),
                                    routes.dream_policy,
                                ),
                                profile,
                                model: endpoint.model(),
                                route_policy: routes.dream_policy,
                            };
                            for page in
                                memories.chunks(reliquary_owner_session::FIXED_DREAM_SOURCES)
                            {
                                if stopped()
                                    || !instance.run_fixed_dream(
                                        DreamAccess::Live {
                                            origin: owner,
                                            owner: target,
                                        },
                                        &run,
                                        page,
                                        &endpoint,
                                        stopped,
                                        || Ok(()),
                                        now_ns,
                                    )?
                                {
                                    break;
                                }
                                progress.pending -= page.len();
                                progress.completed += page.len();
                                status.committed(crate::LiveStage::Dream, None);
                                for memory in page {
                                    let id = format!(
                                        "{}:{}",
                                        crate::hex(&target.as_bytes()),
                                        crate::hex(&memory.0),
                                    );
                                    progress.work_ids.retain(|work| work != &id);
                                }
                            }
                        }
                        progress.finish_status();
                    }
                    if progress.pending == 0
                        && !stopped()
                        && matches!(
                            selection,
                            LiveProcessingSelection::All | LiveProcessingSelection::Dream
                        )
                        && let (Some(dream), Some(embedding)) = (&routes.dream, &routes.embedding)
                    {
                        let maintenance_routes = DreamMaintenanceRoutes {
                            dream: dream.clone(),
                            embedding: embedding.clone(),
                        };
                        let room = limit.saturating_sub(dream_work.len());
                        for (target, is_phy) in
                            std::iter::once((owner, false)).chain(phy.map(|id| (id, true)))
                        {
                            let mut cursor = MaintenanceCursor::default();
                            if !is_phy || dream_work.iter().any(|(_, id, _)| *id == target) {
                                cursor.profile = profile;
                            }
                            while maintenance_completed < room && !stopped() {
                                let step = instance.dream_maintenance_step(
                                    target,
                                    is_phy,
                                    &mut cursor,
                                    &maintenance_routes,
                                    live.owner(!is_phy, crate::LiveStage::Dream),
                                    now_ns,
                                    stopped,
                                    || Ok(()),
                                );
                                if stopped() {
                                    break;
                                }
                                match step? {
                                    MaintenanceStep::Idle => break,
                                    MaintenanceStep::Scanned => (),
                                    MaintenanceStep::Completed => {
                                        maintenance_completed += 1;
                                        progress.completed += 1;
                                        live.owner(!is_phy, crate::LiveStage::Dream)
                                            .committed(crate::LiveStage::Dream, None);
                                    }
                                }
                            }
                        }
                    }
                }
                ImportStage::Relationship => {
                    // Typed relationship proposals have no automatic LIVE source.
                    progress.state = StageState::Unsupported;
                }
                ImportStage::HistoricalFreshness => unreachable!("import-only stage"),
            }
            Ok(())
        })();
        match result {
            Err(GatewayError::HostStatusUnknown) => {
                progress.state = StageState::Held;
                progress.pending = progress.pending.saturating_sub(1);
                progress.held += 1;
                report(progress);
                return Ok(ProcessingState::Held);
            }
            Err(error) => {
                progress.state = StageState::Failed;
                progress.pending = progress.pending.saturating_sub(1);
                progress.failed += 1;
                report(progress);
                return Err(error);
            }
            Ok(()) => {}
        }
        let state = progress.state;
        unsupported |= progress.unsupported > 0;
        report(progress);
        if stopped() {
            return Ok(ProcessingState::Stopped);
        }
        if state == StageState::Deferred {
            return Ok(ProcessingState::Deferred);
        }
        if matches!(state, StageState::Pending | StageState::NotConfigured) {
            return Ok(ProcessingState::Incomplete);
        }
    }
    if unsupported {
        return Ok(ProcessingState::Incomplete);
    }
    if selection == LiveProcessingSelection::All
        && dream_status.completed == 0
        && dream_work.is_empty()
        && maintenance_completed == 0
    {
        Ok(ProcessingState::Idle)
    } else {
        Ok(ProcessingState::Ready)
    }
}

fn stage_error(error: impl std::fmt::Display) -> GatewayError {
    OwnerSessionError::Record(error.to_string()).into()
}
