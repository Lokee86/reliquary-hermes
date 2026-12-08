use super::*;
use crate::processing_plan::retry_model_decision;
use reliquary_dream::{
    DreamClassificationError, DreamClassifier, DreamMemory, DreamPairClassification,
    DreamPairVerification, DreamRelationKind, DreamVerificationError, DreamVerificationPolicy,
    DreamVerificationVerdict, DreamVerifier,
};
use reliquary_switchboard::{GeneralEndpoint, GeneralEndpointError};
use serde::{Deserialize, Serialize};
use std::{
    sync::{
        Condvar, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::sync_channel,
    },
    thread,
};

pub const FIXED_DREAM_WORKERS: usize = 8;

#[derive(Default, Deserialize, Serialize)]
pub(super) struct SavedEvaluation {
    pub classification: Option<DreamPairClassification>,
    pub verification: Option<DreamPairVerification>,
    classification_attempts: u8,
    verification_attempts: u8,
}

impl SavedEvaluation {
    pub fn read(bytes: &[u8]) -> Result<Self, DreamWorkflowError> {
        serde_json::from_slice(bytes).map_err(|_| DreamWorkflowError::StaleSnapshot)
    }

    pub fn accepted_kind(&self) -> Option<RelationKind> {
        let classification = self.classification.as_ref()?;
        if DreamVerificationPolicy::default().should_verify(classification.relation)
            && !self.verification.as_ref().is_some_and(|v| {
                &v.classification == classification && v.verdict == DreamVerificationVerdict::Accept
            })
        {
            return None;
        }
        match classification.relation {
            DreamRelationKind::None => None,
            DreamRelationKind::Topical => Some(RelationKind::Topical),
            DreamRelationKind::Factual => Some(RelationKind::Factual),
            DreamRelationKind::Causal => Some(RelationKind::Causal),
            DreamRelationKind::Recurrent => Some(RelationKind::Recurrent),
            DreamRelationKind::DuplicateOf => Some(RelationKind::DuplicateOf),
            DreamRelationKind::Supersedes => Some(RelationKind::Supersedes),
        }
    }

    fn encode(&self) -> Result<Vec<u8>, DreamWorkflowError> {
        serde_json::to_vec(self).map_err(|error| DreamWorkflowError::OwnerWrite(error.to_string()))
    }
}

pub(super) struct Job {
    pub index: usize,
    pub input: FixedDreamInput,
    pub memories: [Arc<DreamMemory>; 2],
    pub saved: Option<SavedEvaluation>,
}

impl Job {
    fn run<C: GeneralEndpoint, V: GeneralEndpoint>(
        &self,
        classifier: &DreamClassifier<C>,
        verifier: &DreamVerifier<V>,
    ) -> Result<FixedDreamUpdate, DreamWorkflowError> {
        let [left, right] = &self.memories;
        let result = if let Some(prior) = &self.saved {
            let classification = prior
                .classification
                .as_ref()
                .ok_or(DreamWorkflowError::StaleSnapshot)?;
            let mut attempts = 0;
            let ver = retry_model_decision(
                || {
                    attempts += 1;
                    verifier.verify_pair(classification, left.as_ref(), right.as_ref())
                },
                |reply| match reply {
                    Ok(reply) => reply.verdict == DreamVerificationVerdict::Uncertain,
                    Err(error) => matches!(error, DreamVerificationError::InvalidOutput(_)),
                },
            );
            let verification = match ver {
                Ok(reply) => Some(reply),
                Err(
                    DreamVerificationError::InvalidOutput(_)
                    | DreamVerificationError::Endpoint(GeneralEndpointError::InvalidResponse(_)),
                ) => None,
                Err(error) => return Err(DreamWorkflowError::Verifier(error.to_string())),
            };
            let saved = SavedEvaluation {
                classification: Some(classification.clone()),
                verification,
                classification_attempts: prior.classification_attempts,
                verification_attempts: attempts,
            };
            FixedDreamResult::Complete {
                kind: saved.accepted_kind(),
                evidence: saved.encode()?,
            }
        } else {
            let mut attempts = 0;
            let result = retry_model_decision(
                || {
                    attempts += 1;
                    classifier.classify_pair(left.as_ref(), right.as_ref())
                },
                |reply| matches!(reply, Err(DreamClassificationError::InvalidOutput(_))),
            );
            let classification = match result {
                Ok(classification) => Some(classification),
                Err(
                    DreamClassificationError::InvalidOutput(_)
                    | DreamClassificationError::Endpoint(GeneralEndpointError::InvalidResponse(_)),
                ) => None,
                Err(error) => return Err(DreamWorkflowError::Classifier(error.to_string())),
            };
            let saved = SavedEvaluation {
                classification,
                classification_attempts: attempts,
                ..Default::default()
            };
            if saved.classification.as_ref().is_some_and(|result| {
                DreamVerificationPolicy::default().should_verify(result.relation)
            }) {
                FixedDreamResult::Classified(saved.encode()?)
            } else {
                FixedDreamResult::Complete {
                    kind: saved.accepted_kind(),
                    evidence: saved.encode()?,
                }
            }
        };
        Ok(FixedDreamUpdate {
            index: self.index,
            input: self.input,
            result,
        })
    }
}

pub struct FixedDreamEvaluation {
    pub capture: [u8; 32],
    pub endpoints: Vec<MemoryId>,
    pub(super) jobs: Vec<Job>,
}

// Configured hosts share the local provider budget across mounted owners.
static SLOTS: (Mutex<usize>, Condvar) = (Mutex::new(0), Condvar::new());

struct Slot;

impl Slot {
    fn acquire() -> Self {
        let used = SLOTS.0.lock().unwrap_or_else(|error| error.into_inner());
        let mut used = SLOTS
            .1
            .wait_while(used, |used| *used >= FIXED_DREAM_WORKERS)
            .unwrap_or_else(|error| error.into_inner());
        *used += 1;
        Self
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut used = SLOTS.0.lock().unwrap_or_else(|error| error.into_inner());
        *used = used.saturating_sub(1);
        SLOTS.1.notify_one();
    }
}

impl FixedDreamEvaluation {
    /// Drive the prototype's bounded worker queue and stream successful steps
    /// to the owner even if another request pauses the queue.
    pub fn evaluate<C: GeneralEndpoint, V: GeneralEndpoint, E>(
        &self,
        classifier: &DreamClassifier<C>,
        verifier: &DreamVerifier<V>,
        workers: usize,
        stopped: impl Fn() -> bool + Sync,
        mut save: impl FnMut([u8; 32], Vec<FixedDreamUpdate>) -> Result<(), E>,
    ) -> Result<Result<(), DreamWorkflowError>, E> {
        let next = AtomicUsize::new(0);
        let halt = AtomicBool::new(false);
        thread::scope(|scope| {
            let (send, receive) = sync_channel(FIXED_DREAM_UPDATES);
            for _ in 0..workers.clamp(1, FIXED_DREAM_WORKERS).min(self.jobs.len()) {
                let send = send.clone();
                let (next, halt, stopped) = (&next, &halt, &stopped);
                scope.spawn(move || {
                    while !halt.load(Ordering::Acquire) && !stopped() {
                        let Some(job) = self.jobs.get(next.fetch_add(1, Ordering::Relaxed)) else {
                            break;
                        };
                        let slot = Slot::acquire();
                        if halt.load(Ordering::Acquire) || stopped() {
                            break;
                        }
                        let result = job.run(classifier, verifier);
                        drop(slot);
                        if result.is_err() {
                            halt.store(true, Ordering::Release);
                        }
                        if send.send(result).is_err() {
                            break;
                        }
                    }
                });
            }
            drop(send);
            let mut page = Vec::new();
            let mut failure = None;
            for result in receive {
                match result {
                    Ok(row) => page.push(row),
                    Err(error) => {
                        failure.get_or_insert(error);
                    }
                }
                if page.len() == FIXED_DREAM_UPDATES {
                    if let Err(error) = save(self.capture, std::mem::take(&mut page)) {
                        halt.store(true, Ordering::Release);
                        return Err(error);
                    }
                }
            }
            if !page.is_empty() {
                save(self.capture, page)?;
            }
            Ok(failure.map_or(Ok(()), Err))
        })
    }
}
