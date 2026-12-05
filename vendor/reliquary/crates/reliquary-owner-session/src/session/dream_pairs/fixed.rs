//! One durable fixed Dream capture and its pending evaluation results.
use super::*;
use crate::records::DreamMemoryCut;
use reliquary_graph::RelationKind;
use reliquary_vector_store::CompatibilityProfileId;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub(in crate::session) const PREFIX: &[u8; 6] = b"RELDRX";
const MAGIC: &[u8; 8] = b"RELDRX01";
const MAX_BYTES: usize = 2 * 1024 * 1024;
pub const FIXED_DREAM_SOURCES: usize = 128;
pub const FIXED_DREAM_UPDATES: usize = 16;
const NOMINATIONS: usize = 12;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FixedDreamPhase {
    Supersession,
    Duplicate,
    Links,
}

impl FixedDreamPhase {
    pub const ORDER: [Self; 3] = [Self::Supersession, Self::Duplicate, Self::Links];
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum FixedDreamScope {
    Import(String),
    Live {
        origin: [u8; 16],
        import: Option<String>,
        binding: [u8; 32],
    },
    Maintenance {
        pass: super::maintenance::DreamMaintenancePass,
        binding: [u8; 32],
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FixedDreamSource {
    pub cut: DreamMemoryCut,
    pub pass: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FixedDreamInput {
    pub ends: [DreamMemoryCut; 2],
    pub fingerprint: [u8; 32],
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum FixedDreamResult {
    Pending,
    Classified(Vec<u8>),
    Complete {
        kind: Option<RelationKind>,
        evidence: Vec<u8>,
    },
    Ineligible,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FixedDreamPair {
    // The first endpoint owns this receipt. With two nominations it is the
    // later source in the capture, matching the prototype's reduction order.
    pub input: FixedDreamInput,
    pub reciprocal: bool,
    pub result: FixedDreamResult,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FixedDreamCapture {
    pub id: [u8; 32],
    pub scope: FixedDreamScope,
    pub profile: CompatibilityProfileId,
    pub contract: [u8; 32],
    pub graph: u64,
    pub memory: u64,
    pub sources: Vec<FixedDreamSource>,
    pub pairs: Vec<FixedDreamPair>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FixedDreamUpdate {
    pub index: usize,
    pub input: FixedDreamInput,
    pub result: FixedDreamResult,
}

#[derive(Serialize, Deserialize)]
pub(in crate::session) enum Change {
    Begin(FixedDreamCapture),
    Save([u8; 32], Vec<FixedDreamUpdate>),
    Finish([u8; 32]),
}

#[derive(Serialize, Deserialize)]
pub(in crate::session) struct Record {
    pub owner: [u8; 16],
    pub change: Change,
}

impl FixedDreamCapture {
    pub fn identity(&self, owner: [u8; 16]) -> Result<[u8; 32], OwnerSessionError> {
        let mut digest = Sha256::new();
        digest.update(MAGIC);
        digest.update(owner);
        digest.update(
            rmp_serde::to_vec(&(
                &self.scope,
                self.profile,
                self.contract,
                self.graph,
                self.memory,
                &self.sources,
                &self.pairs,
            ))
            .map_err(|_| invalid())?,
        );
        Ok(digest.finalize().into())
    }

    pub fn publication(&self, source: MemoryId, phase: FixedDreamPhase) -> [u8; 32] {
        if let FixedDreamScope::Maintenance { pass, .. } = self.scope {
            return pass.publication;
        }
        let mut digest = Sha256::new();
        digest.update(b"reliquary-fixed-dream-batch-v1");
        digest.update(self.id);
        digest.update(source.0);
        digest.update([phase as u8]);
        digest.finalize().into()
    }

    pub(in crate::session) fn has_publication(
        &self,
        source: MemoryId,
        publication: [u8; 32],
    ) -> bool {
        FixedDreamPhase::ORDER
            .into_iter()
            .any(|phase| self.publication(source, phase) == publication)
    }

    pub(in crate::session) fn native_frontier(
        &self,
        import: &str,
        source: MemoryId,
        pass: &str,
    ) -> bool {
        matches!(&self.scope, FixedDreamScope::Import(id) if id == import)
            && self
                .sources
                .iter()
                .any(|row| row.cut.id == source && row.pass == pass)
    }

    fn validate(
        &self,
        owner: [u8; 16],
        known: impl Fn(DreamMemoryCut) -> bool,
    ) -> Result<(), OwnerSessionError> {
        let sources: BTreeMap<_, _> = self
            .sources
            .iter()
            .enumerate()
            .map(|(i, source)| (source.cut.id, i))
            .collect();
        if self.id != self.identity(owner)?
            || sources.is_empty()
            || sources.len() != self.sources.len()
            || sources.len() > FIXED_DREAM_SOURCES
            || self.pairs.len() > sources.len() * NOMINATIONS
            || self
                .sources
                .iter()
                .any(|s| s.pass.len() > 256 || !known(s.cut))
            || match &self.scope {
                FixedDreamScope::Import(import) => self
                    .sources
                    .iter()
                    .any(|s| s.pass != RelWriter::native_import_dream_identity(import, s.cut.id).0),
                FixedDreamScope::Live { .. } => self
                    .sources
                    .iter()
                    .any(|s| !s.pass.starts_with("live-dream:")),
                FixedDreamScope::Maintenance { pass, .. } => {
                    self.sources.len() != 1
                        || self.sources[0].cut.id != pass.source
                        || !self.sources[0].pass.is_empty()
                }
            }
        {
            return Err(invalid());
        }
        let mut counts = vec![0; sources.len()];
        let mut keys = BTreeSet::new();
        for job in &self.pairs {
            let [a, b] = job.input.ends;
            let Some(&source) = sources.get(&a.id) else {
                return Err(invalid());
            };
            if a.id == b.id
                || !keys.insert(ordered(a.id, b.id))
                || !known(a)
                || !known(b)
                || job.result != FixedDreamResult::Pending
                || a != self.sources[source].cut
            {
                return Err(invalid());
            }
            counts[source] += 1;
            if job.reciprocal {
                let Some(&other) = sources.get(&b.id).filter(|&&other| other < source) else {
                    return Err(invalid());
                };
                counts[other] += 1;
            }
        }
        if counts.into_iter().any(|count| count > NOMINATIONS) {
            return Err(invalid());
        }
        Ok(())
    }

    pub(in crate::session) fn covers(
        &self,
        source: Option<MemoryId>,
        judged: impl Fn(MemoryId, MemoryId) -> bool,
    ) -> bool {
        self.pairs.iter().all(|job| {
            let [a, b] = job.input.ends.map(|cut| cut.id);
            if source.is_some_and(|id| id != a && (!job.reciprocal || id != b)) {
                return true;
            }
            job.result == FixedDreamResult::Ineligible || judged(a, b)
        })
    }

    pub(in crate::session) fn covers_initial(
        &self,
        source: MemoryId,
        pass: &str,
        judged: impl Fn(MemoryId, MemoryId) -> bool,
    ) -> bool {
        !self
            .sources
            .iter()
            .any(|s| s.cut.id == source && s.pass == pass)
            || self.covers(Some(source), judged)
    }
}

impl Record {
    pub(in crate::session) fn decode(payload: &[u8]) -> Result<Self, OwnerSessionError> {
        if !payload.starts_with(MAGIC) || payload.len() > MAX_BYTES {
            return Err(invalid());
        }
        rmp_serde::from_slice(&payload[8..]).map_err(|_| invalid())
    }

    pub(in crate::session) fn check(
        &self,
        owner: [u8; 16],
        current: Option<&FixedDreamCapture>,
        known: impl Fn(DreamMemoryCut) -> bool,
        judged: impl Fn(MemoryId, MemoryId) -> bool,
    ) -> Result<(), OwnerSessionError> {
        if owner != self.owner {
            return Err(invalid());
        }
        match &self.change {
            Change::Begin(capture) if current.is_none() => capture.validate(owner, known),
            Change::Save(id, updates) if current.is_some_and(|c| c.id == *id) => {
                let current = current.expect("capture checked");
                let mut indices = BTreeSet::new();
                if updates.is_empty()
                    || updates.len() > FIXED_DREAM_UPDATES
                    || updates.iter().any(|row| {
                        let Some(job) = current.pairs.get(row.index) else {
                            return true;
                        };
                        let ids = row.input.ends.map(|cut| cut.id);
                        let unchanged = job.input == row.input;
                        !indices.insert(row.index)
                            || ids != job.input.ends.map(|cut| cut.id)
                            || judged(ids[0], ids[1])
                            || (row.result != FixedDreamResult::Ineligible
                                && !row.input.ends.iter().all(|c| known(*c)))
                            || match &row.result {
                                FixedDreamResult::Pending => unchanged,
                                FixedDreamResult::Classified(bytes) => {
                                    !unchanged
                                        || !matches!(job.result, FixedDreamResult::Pending)
                                        || bytes.is_empty()
                                        || bytes.len() > 64 * 1024
                                }
                                FixedDreamResult::Complete { evidence, .. } => {
                                    !unchanged
                                        || !matches!(
                                            job.result,
                                            FixedDreamResult::Pending
                                                | FixedDreamResult::Classified(_)
                                        )
                                        || evidence.len() > 64 * 1024
                                }
                                FixedDreamResult::Ineligible => !unchanged,
                            }
                    })
                {
                    return Err(invalid());
                }
                Ok(())
            }
            Change::Finish(id)
                if current.is_some_and(|c| c.id == *id && c.covers(None, judged)) =>
            {
                Ok(())
            }
            _ => Err(invalid()),
        }
    }

    pub(in crate::session) fn apply(self, current: &mut Option<FixedDreamCapture>) {
        match self.change {
            Change::Begin(capture) => *current = Some(capture),
            Change::Save(_, updates) => {
                let current = current.as_mut().expect("validated Dream capture");
                for row in updates {
                    let job = &mut current.pairs[row.index];
                    job.input = row.input;
                    job.result = row.result;
                }
            }
            Change::Finish(_) => *current = None,
        }
    }
}

impl DreamPairs {
    pub(in crate::session) fn append_fixed(
        &mut self,
        container: &mut Container,
        record: Record,
        known: impl Fn(DreamMemoryCut) -> bool,
    ) -> Result<(), OwnerSessionError> {
        record.check(self.owner, self.fixed.as_ref(), known, |a, b| {
            self.contains(a, b)
        })?;
        let mut bytes = MAGIC.to_vec();
        rmp_serde::encode::write(&mut bytes, &record).map_err(|_| invalid())?;
        if bytes.len() > MAX_BYTES
            || container.owner_id() != self.owner
            || container.identity() != self.identity
        {
            return Err(invalid());
        }
        container.append(&bytes)?;
        container.sync()?;
        record.apply(&mut self.fixed);
        Ok(())
    }

    pub(in crate::session) fn replay_fixed(
        &mut self,
        bytes: &[u8],
        known: impl Fn(DreamMemoryCut) -> bool,
    ) -> Result<(), OwnerSessionError> {
        let record = Record::decode(bytes)?;
        record.check(self.owner, self.fixed.as_ref(), known, |a, b| {
            self.contains(a, b)
        })?;
        record.apply(&mut self.fixed);
        Ok(())
    }
}
