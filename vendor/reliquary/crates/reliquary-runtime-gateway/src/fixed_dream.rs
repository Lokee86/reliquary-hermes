//! Run the same Dream capture through each existing owner access path.
use crate::{
    GatewayError, Instance, OwnerId,
    insomnia_worker::SharedEndpoint,
    live_processing::{dream::dream_error, maintenance::Mount},
    processing_stages::{settle_routed_phy_memory, with_routed_phy_writer},
};
use reliquary_application::{
    DreamClassifier, DreamOwnerWriter, DreamVerificationPolicy, DreamVerifier, DreamWorkflowError,
    dream_fixed_pool::{
        FIXED_DREAM_WORKERS, FixedDreamNext, FixedDreamRun, prepare_fixed_dream,
        publish_fixed_dream, save_fixed_dream, settle_fixed_dream,
    },
    native_import_workflow::NativeImportDreamCandidates,
};
use reliquary_owner_session::MemoryId;
use std::collections::BTreeSet;

#[derive(Clone, Copy)]
pub(crate) enum DreamAccess<'a> {
    Import {
        owner: OwnerId,
        id: &'a str,
    },
    RoutedImport {
        origin: OwnerId,
        phy: OwnerId,
        id: &'a str,
        recovering_seal: bool,
    },
    Live {
        origin: OwnerId,
        owner: OwnerId,
    },
    Maintenance {
        owner: OwnerId,
        phy: bool,
        mount: Mount,
    },
}

impl DreamAccess<'_> {
    fn phy(self) -> Option<OwnerId> {
        match self {
            Self::RoutedImport { phy, .. } => Some(phy),
            Self::Live { origin, owner } if origin != owner => Some(owner),
            Self::Maintenance {
                owner, phy: true, ..
            } => Some(owner),
            _ => None,
        }
    }
}

impl Instance {
    fn with_dream_writer<T>(
        &self,
        access: DreamAccess<'_>,
        action: impl FnOnce(&mut DreamOwnerWriter<'_>) -> Result<T, DreamWorkflowError>,
    ) -> Result<T, GatewayError> {
        match access {
            DreamAccess::Import { owner, .. } => self
                .with_rel_writer(owner, |w| action(&mut DreamOwnerWriter::Rel(w)))?
                .map_err(dream_error),
            DreamAccess::Live { origin, owner } if origin == owner => {
                self.with_rel_writer(owner, |w| {
                    w.validate_live_processing()?;
                    action(&mut DreamOwnerWriter::Rel(w)).map_err(dream_error)
                })?
            }
            DreamAccess::Live { origin, owner } => {
                self.authorize_routed_owners(origin, owner)?;
                self.with_live_source(origin, || {
                    self.with_entity_phy_writer(owner, |w| {
                        action(&mut DreamOwnerWriter::Phy(w)).map_err(dream_error)
                    })?
                })
            }
            DreamAccess::RoutedImport {
                origin,
                phy,
                id,
                recovering_seal,
            } => with_routed_phy_writer(self, origin, phy, id, recovering_seal, |w| {
                action(&mut DreamOwnerWriter::Phy(w))
            }),
            DreamAccess::Maintenance { owner, phy, mount } => {
                self.with_maintenance_writer(owner, phy, mount, action)
            }
        }
    }

    fn fixed_dream_withdrawn(
        &self,
        phy: Option<OwnerId>,
        ids: &[MemoryId],
    ) -> Result<BTreeSet<MemoryId>, GatewayError> {
        let Some(phy) = phy else {
            return Ok(BTreeSet::new());
        };
        let records = self.with_management_read(phy, true, |read| {
            ids.iter()
                .filter_map(|&id| read.memory_record(id, None).ok().cloned())
                .collect::<Vec<_>>()
        })?;
        self.withdrawn_phy_memories(&records)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn run_fixed_dream<G>(
        &self,
        access: DreamAccess<'_>,
        run: &FixedDreamRun<'_>,
        sources: &[MemoryId],
        endpoint: &SharedEndpoint,
        stopped: impl Fn() -> bool + Sync,
        guard: impl Fn() -> Result<G, GatewayError>,
        clock: impl Fn() -> i64,
    ) -> Result<bool, GatewayError> {
        let mut excluded = self.fixed_dream_withdrawn(access.phy(), sources)?;
        let classifier = DreamClassifier::new(endpoint.clone());
        let verifier = DreamVerifier::new(endpoint.clone());
        while !stopped() {
            let step = {
                let _route = guard()?;
                self.with_dream_writer(access, |writer| {
                    prepare_fixed_dream(writer, run, sources, &excluded)
                })?
            };
            let endpoints = match &step {
                FixedDreamNext::Complete => return Ok(true),
                FixedDreamNext::Legacy(source) => {
                    let _route = guard()?;
                    let complete = match access {
                        DreamAccess::Import { owner, id } => self.process_native_import_dream(
                            owner,
                            id,
                            *source,
                            NativeImportDreamCandidates::Ranked {
                                profile: run.profile,
                                config: Default::default(),
                            },
                            &classifier,
                            Some(&verifier),
                            DreamVerificationPolicy::default(),
                            clock(),
                        )?,
                        DreamAccess::Live { origin, owner } => self.process_live_dream(
                            origin,
                            owner,
                            *source,
                            run.profile,
                            run.route_policy,
                            endpoint.clone(),
                            &stopped,
                        )?,
                        DreamAccess::RoutedImport {
                            origin,
                            phy,
                            id,
                            recovering_seal,
                        } => settle_routed_phy_memory(
                            self,
                            (origin, phy),
                            id,
                            recovering_seal,
                            *source,
                            run.profile,
                            run.route_policy,
                            endpoint,
                            &stopped,
                        )?,
                        DreamAccess::Maintenance { .. } => {
                            return Err(GatewayError::HostStatusUnknown);
                        }
                    };
                    if !complete {
                        return Ok(false);
                    }
                    continue;
                }
                FixedDreamNext::Evaluate(work) => &work.endpoints,
                FixedDreamNext::Publish { endpoints, .. } => endpoints,
            };
            let before = excluded.len();
            excluded.extend(self.fixed_dream_withdrawn(access.phy(), endpoints)?);
            if excluded.len() != before || stopped() {
                continue;
            }
            match step {
                FixedDreamNext::Evaluate(work) => {
                    work.evaluate(
                        &classifier,
                        &verifier,
                        FIXED_DREAM_WORKERS,
                        &stopped,
                        |id, rows| {
                            let _route = guard()?;
                            self.with_dream_writer(access, |writer| {
                                save_fixed_dream(writer, id, rows)
                            })
                        },
                    )?
                    .map_err(dream_error)?;
                }
                FixedDreamNext::Publish { capture, .. } => {
                    let _route = guard()?;
                    let published = self.with_dream_writer(access, |writer| {
                        if !publish_fixed_dream(writer, capture, &excluded, clock())? {
                            return Ok(false);
                        }
                        settle_fixed_dream(writer, capture, clock())?;
                        Ok(true)
                    })?;
                    if published && matches!(access, DreamAccess::Maintenance { .. }) {
                        return Ok(true);
                    }
                }
                _ => unreachable!("handled Dream stage"),
            }
        }
        Ok(false)
    }
}
