//! Shared Entity stages over the accepted Memory outputs of a processing job.
use crate::{
    GatewayError, Instance, LiveStage, OwnerId, OwnerSessionError,
    insomnia_worker::{SharedEndpoint, now_ns},
    instance_processing::ProcessingLive,
};
use reliquary_application::{
    EntityExtractionInput, EntityMemoryMention, EntityOwnerSession, MAX_ENTITY_EXTRACTION_BATCH,
    TextField, extract_memory_mentions,
    live_processing::LiveStageProgress,
    prepare_memory_mention, prepare_phy_writer_mention,
    processing_plan::{ImportStage, StageState},
};
use reliquary_owner_session::{
    EntityMentionCommit, PhyWriter, RelWriter,
    model::{
        EntityResolutionReason, MemoryEntityMentionKey, MemoryEntityResolutionStatus, MemoryError,
        MemoryId, MemoryRoutingField, MemoryTextField,
    },
};
use reliquary_switchboard::GeneralEndpoint;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

pub(crate) type EntityTargets = Vec<(OwnerId, Vec<MemoryId>)>;

pub(crate) struct EntityStages<'a> {
    pub instance: &'a Instance,
    pub source: OwnerId,
    pub open_import: Option<&'a str>,
    pub stop: &'a AtomicBool,
    pub live: &'a ProcessingLive,
}

impl EntityStages<'_> {
    pub fn extract(
        &self,
        targets: &EntityTargets,
        endpoint: Option<&Arc<dyn GeneralEndpoint>>,
        mut limit: usize,
    ) -> Result<LiveStageProgress, GatewayError> {
        let mut progress = LiveStageProgress::new(ImportStage::EntityExtraction);
        let mut needs_retry = false;
        for (owner, ids) in targets {
            let pending =
                self.instance
                    .with_management_read(*owner, owner != &self.source, |read| {
                        let mut pending = Vec::new();
                        for &id in ids {
                            let record = match read.memory_record(id, None) {
                                Ok(record) => record,
                                Err(MemoryError::TerminalTombstone) => continue,
                                Err(error) => return Err(error.into()),
                            };
                            if record.archived || !read.memory_is_readable(id) {
                                continue;
                            }
                            if read.memory_routing_metadata(id).is_some() {
                                progress.completed += 1;
                            } else {
                                progress.pending_work(crate::hex(&id.0));
                                pending.push(id);
                            }
                        }
                        Ok::<_, OwnerSessionError>(pending)
                    })??;
            if pending.is_empty() || limit == 0 || self.stopped() {
                continue;
            }
            let Some(endpoint) = endpoint else {
                progress.state = StageState::NotConfigured;
                return Ok(progress);
            };
            let status = self
                .live
                .owner(*owner == self.source, LiveStage::EntityExtraction);
            let endpoint =
                ProcessingLive::general(status, LiveStage::EntityExtraction, endpoint.clone());
            for batch in pending[..pending.len().min(limit)].chunks(MAX_ENTITY_EXTRACTION_BATCH) {
                if self.stopped() {
                    break;
                }
                let input = self.instance.with_management_read(
                    *owner,
                    owner != &self.source,
                    |read| {
                        batch
                            .iter()
                            .map(|&memory_id| {
                                let (record, body) = read.memory_projection(memory_id, None)?;
                                if record.archived {
                                    return Err(OwnerSessionError::ManagementStale);
                                }
                                Ok(EntityExtractionInput {
                                    memory_id,
                                    body_id: record.body_id,
                                    body: body
                                        .ok_or(OwnerSessionError::ManagementStale)?
                                        .into_owned(),
                                })
                            })
                            .collect::<Result<Vec<_>, OwnerSessionError>>()
                    },
                )??;
                let extracted = extract_memory_mentions(endpoint.as_ref(), &input)
                    .map_err(|error| OwnerSessionError::Record(error.to_string()))?;
                needs_retry |= extracted.len() < input.len();
                if self.stopped() {
                    break;
                }
                for route in extracted {
                    let work_id = crate::hex(&route.memory_id.0);
                    self.with_owner_writer(
                        *owner,
                        |writer| {
                            if let Some(id) = self.open_import {
                                writer.publish_native_import_memory_routing(id, route.clone())
                            } else {
                                writer.publish_memory_routing(route.clone())
                            }
                        },
                        |writer| writer.publish_memory_routing(route.clone()),
                    )?;
                    progress.pending -= 1;
                    progress.completed += 1;
                    progress.work_ids.retain(|id| id != &work_id);
                    limit -= 1;
                    status.committed(LiveStage::EntityExtraction, None);
                }
            }
        }
        progress.finish_status();
        if needs_retry {
            progress.state = StageState::Deferred;
        }
        Ok(progress)
    }

    pub fn resolve(
        &self,
        targets: &EntityTargets,
        endpoint: Option<&Arc<dyn GeneralEndpoint>>,
        limit: usize,
    ) -> Result<(LiveStageProgress, Vec<MemoryEntityMentionKey>), GatewayError> {
        let (mut progress, work, mut local_mentions) =
            self.instance
                .entity_resolution_work(self.source, targets, limit)?;
        if work.is_empty() || self.stopped() {
            return Ok((progress, local_mentions));
        }
        let Some(endpoint) = endpoint else {
            progress.state = StageState::NotConfigured;
            return Ok((progress, local_mentions));
        };
        for (owner, key, mention) in work {
            if self.stopped() {
                break;
            }
            let local = owner == self.source;
            let status = self.live.owner(local, LiveStage::EntityResolution);
            let endpoint = SharedEndpoint(ProcessingLive::general(
                status,
                LiveStage::EntityResolution,
                endpoint.clone(),
            ));
            let prepared = if local {
                self.instance.with_writable_reliquary(owner, |rel| {
                    prepare_memory_mention(EntityOwnerSession::Rel(rel), mention)
                })?
            } else {
                self.instance.authorize_routed_owners(self.source, owner)?;
                self.instance.with_entity_phy_writer(owner, |writer| {
                    prepare_phy_writer_mention(writer, mention)
                })?
            }
            .map_err(|error| OwnerSessionError::Record(error.to_string()))?;
            if prepared.existing_resolution().is_none() {
                let proposal = prepared
                    .evaluate_for_processing(endpoint)
                    .map_err(|error| OwnerSessionError::Record(error.to_string()))?;
                if self.stopped() {
                    break;
                }
                let mut command = proposal
                    .into_mention_commit(now_ns())
                    .map_err(|error| OwnerSessionError::Record(error.to_string()))?;
                match self.commit_mention(owner, &command) {
                    Err(GatewayError::OwnerSession(OwnerSessionError::ManagementConflict))
                        if command.new_entity.is_some() =>
                    {
                        // A matching surface prevents duplicate creation but supplies no identity proof.
                        command.new_entity = None;
                        command.status = MemoryEntityResolutionStatus::Unresolved {
                            reason: EntityResolutionReason::InsufficientEvidence,
                        };
                        self.commit_mention(owner, &command)?;
                    }
                    result => {
                        result?;
                    }
                }
                status.committed(LiveStage::EntityResolution, None);
            }
            if local {
                local_mentions.push(key);
            }
            progress.pending -= 1;
            progress.completed += 1;
            progress.work_ids.retain(|id| id != &mention_id(owner, key));
        }
        progress.finish_status();
        Ok((progress, local_mentions))
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    fn commit_mention(
        &self,
        owner: OwnerId,
        command: &EntityMentionCommit,
    ) -> Result<(), GatewayError> {
        self.with_owner_writer(
            owner,
            |writer| {
                if let Some(id) = self.open_import {
                    writer.commit_native_import_entity_mention(id, command.clone())
                } else {
                    writer.commit_entity_mention(command.clone())
                }
            },
            |writer| writer.commit_entity_mention(command.clone()),
        )
        .map(|_| ())
    }

    fn with_owner_writer<T>(
        &self,
        target: OwnerId,
        rel: impl FnOnce(&mut RelWriter) -> Result<T, OwnerSessionError>,
        phy: impl FnOnce(&mut PhyWriter) -> Result<T, OwnerSessionError>,
    ) -> Result<T, GatewayError> {
        if target == self.source {
            return Ok(self.instance.with_rel_writer(self.source, rel)??);
        }
        self.instance.authorize_routed_owners(self.source, target)?;
        self.instance.with_rel_writer(self.source, |writer| {
            if let Some(id) = self.open_import {
                writer.validate_native_import_postprocessing(id)?;
                writer
                    .read_session()
                    .validate_copied_import_destination(id, Some(target.as_bytes()))?;
            } else {
                writer.validate_live_processing()?;
            }
            self.instance.authorize_routed_owners(self.source, target)?;
            Ok(self
                .instance
                .with_entity_phy_writer_in_fence(target, phy)??)
        })?
    }
}

type MentionWork = (OwnerId, MemoryEntityMentionKey, EntityMemoryMention);

impl Instance {
    pub(crate) fn entity_resolution_work(
        &self,
        source: OwnerId,
        targets: &EntityTargets,
        limit: usize,
    ) -> Result<
        (
            LiveStageProgress,
            Vec<MentionWork>,
            Vec<MemoryEntityMentionKey>,
        ),
        GatewayError,
    > {
        let mut progress = LiveStageProgress::new(ImportStage::Entity);
        let mut work = Vec::new();
        let mut local_mentions = Vec::new();
        for (owner, ids) in targets {
            self.with_management_read(*owner, owner != &source, |read| {
                for &id in ids {
                    let record = match read.memory_record(id, None) {
                        Ok(record) => record,
                        Err(MemoryError::TerminalTombstone) => continue,
                        Err(error) => return Err(error.into()),
                    };
                    if record.archived || !read.memory_is_readable(id) {
                        continue;
                    }
                    let Some(route) = read.memory_routing_metadata(id) else {
                        progress.pending_work(crate::hex(&id.0));
                        continue;
                    };
                    for span in &route.mentions {
                        let (field, text_field) = match span.field {
                            MemoryRoutingField::Title => (MemoryTextField::Title, TextField::Title),
                            MemoryRoutingField::Content => {
                                (MemoryTextField::Content, TextField::Content)
                            }
                        };
                        let key = MemoryEntityMentionKey {
                            memory_id: id.0,
                            field,
                            start_byte: span.start_byte,
                            end_byte: span.end_byte,
                        };
                        if read.mention(key).is_some() {
                            progress.completed += 1;
                            if *owner == source {
                                local_mentions.push(key);
                            }
                            continue;
                        }
                        progress.pending_work(mention_id(*owner, key));
                        if work.len() < limit {
                            work.push((
                                *owner,
                                key,
                                EntityMemoryMention {
                                    owner_id: owner.as_bytes(),
                                    memory_id: id,
                                    field: text_field,
                                    start_byte: span.start_byte as usize,
                                    end_byte: span.end_byte as usize,
                                    text: span.text.clone(),
                                },
                            ));
                        }
                    }
                }
                Ok::<_, OwnerSessionError>(())
            })??;
        }
        progress.finish_status();
        Ok((progress, work, local_mentions))
    }
}

fn mention_id(owner: OwnerId, key: MemoryEntityMentionKey) -> String {
    format!(
        "{}:{}:{:?}:{}:{}",
        crate::hex(&owner.as_bytes()),
        crate::hex(&key.memory_id),
        key.field,
        key.start_byte,
        key.end_byte
    )
}
