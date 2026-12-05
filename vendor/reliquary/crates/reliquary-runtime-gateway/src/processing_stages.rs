//! Execute Application-declared stages against authenticated mounted owners.
use crate::{
    GatewayError, Instance, LiveStage, OwnerId, OwnerSessionError, ProcessingState,
    entity_processing::EntityStages,
    fixed_dream::DreamAccess,
    insomnia_worker::{SharedEndpoint, now_ns},
    instance_processing::ProcessingLive,
};
use reliquary_application::{
    DreamOwnerWriter, DreamWorkflowError, SwitchboardEmbeddingEndpoint, VectorWorkflowError,
    dream_fixed_pool::FixedDreamRun,
    live_processing::{commit_live_dream, prepare_live_dream},
    native_import_workflow::NativeImportPostprocessingPlan,
    prepare_compatibility_profile,
    processing_plan::{
        ImportProcessingTarget, ImportStage, ImportStageOutcome, ImportStageRun, StageState,
        coordinate_import_stages,
    },
    verify_compatibility_profile,
};
use reliquary_owner_session::{
    FIXED_DREAM_SOURCES, FixedDreamScope, PhyWriter,
    model::{CompatibilityProfileId, MemoryId},
};
use reliquary_switchboard::{EmbeddingEndpoint, GeneralEndpoint};
use sha2::{Digest, Sha256};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

const VECTOR_BATCH: usize = 32;

pub(crate) struct ImportProcessingRoutes {
    pub dream: Option<Arc<dyn GeneralEndpoint>>,
    pub entity_extraction: Option<Arc<dyn GeneralEndpoint>>,
    pub entity: Option<Arc<dyn GeneralEndpoint>>,
    pub embedding: Option<Arc<dyn EmbeddingEndpoint>>,
    pub dream_policy: [u8; 32],
}

pub(crate) fn run_import_stages(
    instance: &Instance,
    owner: OwnerId,
    phy: Option<OwnerId>,
    import_id: &str,
    target: ImportProcessingTarget,
    routes: ImportProcessingRoutes,
    stop: &AtomicBool,
    live: &ProcessingLive,
    mut report: impl FnMut(ImportStage, StageState, usize),
) -> Result<ProcessingState, GatewayError> {
    let stopped = || stop.load(Ordering::Acquire);
    if stopped() {
        return Ok(ProcessingState::Stopped);
    }
    let (recovering_seal, copied_phy, publish_archive) =
        instance.with_writable_reliquary(owner, |session| {
            let bound = session
                .validate_copied_import_destination(import_id, phy.map(OwnerId::as_bytes))?;
            // The service owns publication for a governed copy. Its existing
            // processing fence applies to the Archive cut and the vector write.
            let publish_archive = instance.processing_publication.is_some()
                && session.copied_import_destination(import_id)?.is_some();
            Ok::<_, OwnerSessionError>((
                session.native_import_settlement(import_id).is_some(),
                bound,
                publish_archive,
            ))
        })??;
    let routed = phy
        .map(|phy| instance.native_import_routed_memory_ids(owner, import_id, phy))
        .transpose()?
        .unwrap_or_default();
    let routed_phy = phy.filter(|_| !routed.is_empty());
    let phy_dream_policy = if copied_phy {
        routes.dream_policy
    } else {
        // The named import and accepted embedding profile bind this work.
        // A retry may use a different credential for the same Dream model.
        let mut policy = Sha256::new();
        policy.update(b"reliquary-native-routed-phy-dream-v1\0");
        policy.update(import_id);
        policy.finalize().into()
    };
    let settle_phy = |profile, endpoint: &Arc<dyn GeneralEndpoint>| {
        let Some(destination) = routed_phy else {
            return Ok::<_, GatewayError>(0);
        };
        let status = live.owner(false, LiveStage::Dream);
        let endpoint = SharedEndpoint(ProcessingLive::general(
            status,
            LiveStage::Dream,
            endpoint.clone(),
        ));
        let mut count = 0;
        let run = FixedDreamRun {
            scope: FixedDreamRun::live_scope(
                owner.as_bytes(),
                Some(import_id),
                endpoint.model(),
                phy_dream_policy,
            ),
            profile,
            model: endpoint.model(),
            route_policy: phy_dream_policy,
        };
        for page in routed.chunks(FIXED_DREAM_SOURCES) {
            if stopped()
                || !instance.run_fixed_dream(
                    DreamAccess::RoutedImport {
                        origin: owner,
                        phy: destination,
                        id: import_id,
                        recovering_seal,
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
            count += page.len();
            status.committed(LiveStage::Dream, None);
        }
        Ok(count)
    };
    let mut targets = vec![(owner, instance.native_import_memory_ids(owner, import_id)?)];
    if let Some(phy) = phy {
        targets.push((phy, routed.clone()));
    }
    let entities = EntityStages {
        instance,
        source: owner,
        open_import: (!recovering_seal).then_some(import_id),
        stop,
        live,
    };
    if recovering_seal {
        let Some(embedding) = routes.embedding else {
            report(ImportStage::Vectors, StageState::NotConfigured, 0);
            return Ok(ProcessingState::Incomplete);
        };
        live.rel.running(LiveStage::Publication);
        let profile = verify_import_seal(
            instance,
            owner,
            phy,
            import_id,
            ProcessingLive::embedding(&live.rel, embedding),
            &mut report,
        )?;
        if stopped() {
            return Ok(ProcessingState::Stopped);
        }
        let extraction =
            entities.extract(&targets, routes.entity_extraction.as_ref(), usize::MAX)?;
        report(
            ImportStage::EntityExtraction,
            extraction.state,
            extraction.completed,
        );
        if stopped() {
            return Ok(ProcessingState::Stopped);
        }
        if extraction.state != StageState::Complete {
            return Ok(if extraction.state == StageState::Deferred {
                ProcessingState::Deferred
            } else {
                ProcessingState::Incomplete
            });
        }
        if let Some(destination) = routed_phy {
            let settled = instance.with_entity_phy_writer(destination, |writer| {
                let read = writer.management_read()?;
                Ok::<_, OwnerSessionError>(routed.iter().all(|id| {
                    read.first_dream_pass(*id)
                        .is_some_and(|(_, complete)| complete)
                }))
            })??;
            if !settled {
                let Some(dream) = routes.dream.as_ref() else {
                    report(ImportStage::Dream, StageState::NotConfigured, 0);
                    return Ok(ProcessingState::Incomplete);
                };
                report(ImportStage::Dream, StageState::Executed, 0);
                match settle_phy(profile, dream) {
                    Ok(_) if stopped() => return Ok(ProcessingState::Stopped),
                    Ok(_) => {}
                    Err(GatewayError::HostStatusUnknown) => {
                        report(ImportStage::Dream, StageState::Held, 0);
                        return Ok(ProcessingState::Held);
                    }
                    Err(error) => {
                        report(ImportStage::Dream, StageState::Failed, 0);
                        return Err(error);
                    }
                }
            }
        }
        report(
            ImportStage::Dream,
            StageState::Complete,
            targets[0].1.len() + routed.len(),
        );
        let resolution = entities
            .resolve(&targets, routes.entity.as_ref(), usize::MAX)?
            .0;
        report(ImportStage::Entity, resolution.state, resolution.completed);
        return Ok(if stopped() {
            ProcessingState::Stopped
        } else if resolution.state == StageState::Complete {
            ProcessingState::Ready
        } else {
            ProcessingState::Incomplete
        });
    }
    let mut plan = NativeImportPostprocessingPlan::default();
    let dream = routes.dream;
    let mut profile = None;
    let result = coordinate_import_stages(
        target,
        stopped,
        |stage| {
            let result = match stage {
                ImportStage::EntityExtraction => {
                    let progress = entities.extract(
                        &targets,
                        routes.entity_extraction.as_ref(),
                        usize::MAX,
                    )?;
                    return Ok(entity_stage_outcome(
                        progress.state,
                        progress.completed,
                        stopped(),
                    ));
                }
                ImportStage::Entity => {
                    let (progress, mentions) =
                        entities.resolve(&targets, routes.entity.as_ref(), usize::MAX)?;
                    plan.entity_mentions = mentions;
                    return Ok(entity_stage_outcome(
                        progress.state,
                        progress.completed,
                        stopped(),
                    ));
                }
                ImportStage::Relationship => {
                    // Relationships require a typed source-authorized proposal.
                    return Ok(ImportStageOutcome::NotConfigured);
                }
                ImportStage::Vectors if routes.embedding.is_none() => {
                    return Ok(ImportStageOutcome::NotConfigured);
                }
                ImportStage::Dream
                    if dream.is_none() && (!targets[0].1.is_empty() || routed_phy.is_some()) =>
                {
                    return Ok(ImportStageOutcome::NotConfigured);
                }
                ImportStage::Vectors => (|| {
                    let embedding =
                        routes
                            .embedding
                            .as_ref()
                            .ok_or(GatewayError::RetrievalUnavailable(
                                "import vector processing requires a configured embedding route",
                            ))?;
                    let rel_embedding = SwitchboardEmbeddingEndpoint::new(
                        ProcessingLive::embedding(&live.rel, embedding.clone()),
                    );
                    live.rel.running(LiveStage::Vectors);
                    let id = instance.publish_native_import_embedding_profile(
                        owner,
                        import_id,
                        &rel_embedding,
                    )?;
                    let missing =
                        instance.native_import_missing_memory_vectors(owner, import_id, id)?;
                    for ids in missing.chunks(VECTOR_BATCH) {
                        if stopped() {
                            break;
                        }
                        instance.publish_native_import_memory_vectors(
                            owner,
                            import_id,
                            id,
                            ids,
                            &rel_embedding,
                        )?;
                        live.rel.committed(LiveStage::Vectors, None);
                    }
                    if publish_archive && !stopped() {
                        instance.publish_archive_vectors_for_scope(
                            owner,
                            Some(import_id),
                            id,
                            &rel_embedding,
                        )?;
                        live.rel.committed(LiveStage::Vectors, None);
                    }
                    profile = Some(id);
                    plan.memory_vector_profiles.push(id);
                    if let Some(phy) = phy.filter(|_| !routed.is_empty() && !stopped()) {
                        let status = live.owner(false, LiveStage::Vectors);
                        let phy_embedding = SwitchboardEmbeddingEndpoint::new(
                            ProcessingLive::embedding(status, embedding.clone()),
                        );
                        instance.authorize_routed_owners(owner, phy)?;
                        let accepted = instance
                            .with_writable_reliquary(owner, |rel| {
                                rel.active_compatibility_profile(id).cloned()
                            })?
                            .ok_or(GatewayError::RetrievalUnavailable(
                                "REL embedding profile changed",
                            ))?;
                        let phy_profile = instance.with_entity_phy_writer(phy, |writer| {
                            writer.publish_compatibility_profile(accepted)
                        })??;
                        for ids in routed.chunks(VECTOR_BATCH) {
                            if stopped() {
                                break;
                            }
                            let prepared = instance.prepare_owner_memory_vectors(
                                phy,
                                phy_profile,
                                ids,
                                &phy_embedding,
                            )?;
                            instance.publish_owner_memory_vectors(&prepared)?;
                            status.committed(LiveStage::Vectors, None);
                        }
                    }
                    Ok(missing.len() + routed.len())
                })(),
                ImportStage::Dream => (|| {
                    let profile = profile.ok_or_else(|| {
                        GatewayError::HostAdapter(
                            "Dream requires a prepared embedding profile".into(),
                        )
                    })?;
                    let memories = &targets[0].1;
                    if memories.is_empty() && routed_phy.is_none() {
                        return Ok(0);
                    }
                    let endpoint = dream.as_ref().ok_or(GatewayError::RetrievalUnavailable(
                        "Dream processing requires a configured route",
                    ))?;
                    let rel_endpoint = SharedEndpoint(ProcessingLive::general(
                        &live.rel,
                        LiveStage::Dream,
                        endpoint.clone(),
                    ));
                    let run = FixedDreamRun {
                        scope: FixedDreamScope::Import(import_id.into()),
                        profile,
                        model: rel_endpoint.model(),
                        route_policy: routes.dream_policy,
                    };
                    let mut count = 0;
                    for page in memories.chunks(FIXED_DREAM_SOURCES) {
                        if stopped() {
                            break;
                        }
                        live.rel.running(LiveStage::Dream);
                        let complete = instance.run_fixed_dream(
                            DreamAccess::Import {
                                owner,
                                id: import_id,
                            },
                            &run,
                            page,
                            &rel_endpoint,
                            stopped,
                            || Ok(()),
                            now_ns,
                        )?;
                        if !complete {
                            return Err(GatewayError::HostStatusUnknown);
                        }
                        live.rel.committed(LiveStage::Dream, None);
                        count += page.len();
                    }
                    Ok(count + settle_phy(profile, endpoint)?)
                })(),
                ImportStage::HistoricalFreshness => {
                    live.rel.running(LiveStage::Publication);
                    instance
                        .finish_native_import_postprocessing(owner, import_id, &plan, now_ns())
                        .map(|_| {
                            live.rel.committed(LiveStage::Publication, None);
                            1
                        })
                }
            };
            match result {
                Ok(count) => Ok(ImportStageOutcome::Complete(count)),
                Err(GatewayError::HostStatusUnknown) => Ok(ImportStageOutcome::Held),
                Err(error) => Err(error),
            }
        },
        report,
    )?;
    Ok(match result {
        ImportStageRun::Ready => ProcessingState::Ready,
        ImportStageRun::Incomplete => ProcessingState::Incomplete,
        ImportStageRun::Deferred => ProcessingState::Deferred,
        ImportStageRun::Held => ProcessingState::Held,
        ImportStageRun::Stopped => ProcessingState::Stopped,
    })
}

fn entity_stage_outcome(state: StageState, completed: usize, stopped: bool) -> ImportStageOutcome {
    if stopped || state == StageState::Complete {
        ImportStageOutcome::Complete(completed)
    } else if state == StageState::NotConfigured {
        ImportStageOutcome::NotConfigured
    } else if state == StageState::Deferred {
        ImportStageOutcome::Deferred(completed)
    } else {
        ImportStageOutcome::Held
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn settle_routed_phy_memory(
    instance: &Instance,
    (owner, phy): (OwnerId, OwnerId),
    import_id: &str,
    recovering_seal: bool,
    memory: MemoryId,
    profile: CompatibilityProfileId,
    policy: [u8; 32],
    endpoint: &SharedEndpoint,
    stopped: impl Fn() -> bool,
) -> Result<bool, GatewayError> {
    let prepared =
        with_routed_phy_writer(instance, owner, phy, import_id, recovering_seal, |writer| {
            prepare_live_dream(
                &mut DreamOwnerWriter::Phy(writer),
                memory,
                profile,
                endpoint.model(),
                policy,
            )
        })?;
    let Some(prepared) = prepared else {
        return Ok(true);
    };
    if stopped() {
        return Ok(false);
    }
    let evaluated = prepared
        .evaluate(endpoint.clone())
        .map_err(routed_dream_error)?;
    if stopped() {
        return Ok(false);
    }
    with_routed_phy_writer(instance, owner, phy, import_id, recovering_seal, |writer| {
        commit_live_dream(&mut DreamOwnerWriter::Phy(writer), &evaluated, now_ns())
    })?;
    Ok(true)
}

pub(crate) fn with_routed_phy_writer<T>(
    instance: &Instance,
    owner: OwnerId,
    phy: OwnerId,
    import_id: &str,
    recovering_seal: bool,
    operation: impl FnOnce(&mut PhyWriter) -> Result<T, DreamWorkflowError>,
) -> Result<T, GatewayError> {
    instance.with_rel_writer(owner, |rel| {
        if recovering_seal {
            rel.validate_live_processing()?;
            if rel
                .read_session()
                .native_import_settlement(import_id)
                .is_none()
            {
                return Err(OwnerSessionError::ManagementConflict.into());
            }
        } else {
            rel.validate_native_import_postprocessing(import_id)?;
        }
        rel.read_session()
            .validate_copied_import_destination(import_id, Some(phy.as_bytes()))?;
        instance.with_entity_phy_writer_in_fence(phy, |writer| {
            let _publication = instance
                .credential_publication
                .read()
                .map_err(|_| GatewayError::RegistryPoisoned)?;
            instance.authorize_routed_owners(owner, phy)?;
            operation(writer).map_err(routed_dream_error)
        })?
    })?
}

fn routed_dream_error(error: DreamWorkflowError) -> GatewayError {
    match error {
        DreamWorkflowError::IncompleteFrontier => GatewayError::HostStatusUnknown,
        DreamWorkflowError::StaleSnapshot => OwnerSessionError::StaleDreamCut.into(),
        other => OwnerSessionError::Record(other.to_string()).into(),
    }
}

fn verify_import_seal(
    instance: &Instance,
    owner: OwnerId,
    phy: Option<OwnerId>,
    import_id: &str,
    embedding: Arc<dyn EmbeddingEndpoint>,
    mut report: impl FnMut(ImportStage, StageState, usize),
) -> Result<CompatibilityProfileId, GatewayError> {
    let bounded = embedding.supports_bounded_embedding();
    let endpoint = SwitchboardEmbeddingEndpoint::new(embedding);
    let (accepted, copied_phy) = instance.with_writable_reliquary(owner, |session| {
        let bound =
            session.validate_copied_import_destination(import_id, phy.map(OwnerId::as_bytes))?;
        Ok::<_, OwnerSessionError>((session.native_import_processing_profile(import_id)?, bound))
    })??;
    let probe_failed =
        || GatewayError::RetrievalUnavailable("configured embedding profile could not be verified");
    let profile = if let Some(accepted) = accepted {
        verify_compatibility_profile(&accepted, &endpoint).map_err(|error| match error {
            VectorWorkflowError::IncompatibleEndpoint if bounded => {
                OwnerSessionError::ManagementConflict.into()
            }
            _ => probe_failed(),
        })?;
        accepted.id
    } else {
        // Seals written before the processing binding still require an exact active profile.
        prepare_compatibility_profile(&endpoint)
            .map_err(|_| probe_failed())?
            .id
    };
    if !instance
        .native_import_missing_memory_vectors(owner, import_id, profile)?
        .is_empty()
    {
        return Err(GatewayError::RetrievalUnavailable(
            "sealed REL vector coverage is incomplete",
        ));
    }
    if let Some(phy) = phy {
        let routed = instance.native_import_routed_memory_ids(owner, import_id, phy)?;
        for ids in routed.chunks(VECTOR_BATCH) {
            instance.with_entity_phy_writer(phy, |writer| {
                let has_vectors = writer
                    .memory_vector_input(profile, ids)
                    .map(|input| input.existing().iter().all(Option::is_some))?;
                if !has_vectors {
                    return Err(GatewayError::RetrievalUnavailable(
                        "sealed PHY vector coverage is incomplete",
                    ));
                }
                if copied_phy {
                    let read = writer.management_read()?;
                    if !ids.iter().all(|id| {
                        read.first_dream_pass(*id)
                            .is_some_and(|(_, settled)| settled)
                    }) {
                        return Err(GatewayError::RetrievalUnavailable(
                            "sealed PHY Dream coverage is incomplete",
                        ));
                    }
                }
                Ok(())
            })??;
        }
    }
    let complete = instance.with_rel_writer(owner, |writer| {
        Ok::<_, OwnerSessionError>(writer.native_import_memory_ids(import_id)?.into_iter().all(
            |id| {
                let (pass, _) = crate::RelWriter::native_import_dream_identity(import_id, id);
                writer.initial_dream_settled(&pass)
            },
        ))
    })??;
    if !complete {
        return Err(GatewayError::RetrievalUnavailable(
            "sealed import Dream coverage is incomplete",
        ));
    }
    let plan = NativeImportPostprocessingPlan {
        memory_vector_profiles: vec![profile],
        ..NativeImportPostprocessingPlan::default()
    };
    instance.finish_native_import_postprocessing(owner, import_id, &plan, now_ns())?;
    for stage in [ImportStage::Vectors, ImportStage::HistoricalFreshness] {
        report(stage, StageState::Complete, 0);
    }
    report(ImportStage::Relationship, StageState::NotConfigured, 0);
    Ok(profile)
}
