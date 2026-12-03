//! Normalize one authorized copied view and bind terminal notices to its receipt.

use super::graph::{SourceConversation, SourceTurn};
use super::*;
use reliquary_owner_session::{OwnerSessionError, RelSession, RelWriter};

#[path = "source_hermes_echo.rs"]
mod echo;
#[path = "source_hermes_read.rs"]
mod read;
pub use echo::{HermesCopiedEcho, HermesCopiedEchoKind, HermesCopiedToolOutcome};
pub use read::{
    HermesCopiedSource, HermesCopiedSourceTurn, read_hermes_archive_excerpt,
    read_hermes_archive_range, read_hermes_copy_active_message_uids, read_hermes_copy_source,
};

#[path = "source_hermes_extension.rs"]
mod extension;
pub(super) use extension::attach_predecessor;

pub(super) use reliquary_owner_session::model::HERMES_COPIED_SOURCE_FORMAT as FORMAT;
const MAX_MESSAGES: usize = 128;
const MAX_MESSAGE_BYTES: usize = 32_768;
const MAX_COPY_BYTES: usize = 262_144;

pub(super) struct LiveHermesCopy {
    pub(super) phy: [u8; 16],
    pub(super) verified_message_uid: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct HermesCopyScope {
    profile_id: String,
    session_id: String,
}

impl HermesCopyScope {
    pub fn new(profile_id: String, session_id: String) -> Result<Self, NativeImportSourceError> {
        source_id(&profile_id)?;
        source_id(&session_id)?;
        Ok(Self {
            profile_id,
            session_id,
        })
    }

    /// Stable native key. The receipt retains the separate original session ID.
    pub fn conversation_id(&self) -> String {
        let mut digest = Sha256::new();
        digest.update(b"reliquary/hermes-copied-conversation/v1\0");
        digest.update((self.profile_id.len() as u64).to_le_bytes());
        digest.update(self.profile_id.as_bytes());
        digest.update(self.session_id.as_bytes());
        format!("hermes-copy:{:x}", digest.finalize())
    }

    /// Namespace retained in source receipts for the verified host principal.
    pub fn namespace(&self, principal: &str) -> String {
        stage::principal_namespace(&format!("hermes/profile/{}", self.profile_id), principal)
    }

    fn accepted_conversation(
        &self,
        session: &RelSession,
        source_sha256: &[u8; 32],
        namespace: &str,
    ) -> Result<Option<ImportedConversation>, OwnerSessionError> {
        let Some(receipt) = session.native_import_receipt(source_sha256)? else {
            return Ok(None);
        };
        if receipt.source_namespace != namespace || receipt.source_format != FORMAT {
            return Ok(None);
        }
        let id = self.conversation_id();
        Ok(receipt
            .conversations
            .iter()
            .find(|row| row.source_id == self.session_id && row.conversation_id == id)
            .cloned())
    }
}

#[derive(Clone, Copy, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HermesCopiedRole {
    User,
    Assistant,
    Commentary,
    System,
    Tool,
}

impl HermesCopiedRole {
    fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::Commentary => "commentary",
            Self::System => "system",
            Self::Tool => "tool",
        }
    }
}

/// One already privacy-filtered logical source message. Author metadata is provenance.
#[derive(Serialize, serde::Deserialize)]
pub struct HermesCopiedMessage {
    pub message_uid: String,
    pub role: HermesCopiedRole,
    pub timestamp_ns: i64,
    pub content: String,
    pub author: Option<HermesCopiedAuthor>,
}

/// Ordered, text-only snapshot supplied by the trusted source adapter.
#[derive(Serialize)]
pub struct HermesCopiedSnapshot {
    pub scope: HermesCopyScope,
    pub branch_id: Option<String>,
    pub source_revision: Option<String>,
    pub messages: Vec<HermesCopiedMessage>,
}

impl NativeImportPlan {
    /// Record the checked source-time destination and the exact owner-authored row.
    /// Gateway separately authorizes use of the supplied destination at staging.
    pub fn bind_hermes_live_source(
        mut self,
        phy: [u8; 16],
        verified_message_uid: Option<String>,
    ) -> Result<Self, NativeImportSourceError> {
        let NativeSource::HermesCopy { live, .. } = &mut self.source else {
            return Err(invalid("live Hermes binding requires a copied source"));
        };
        if live.is_some() || phy == [0; 16] {
            return Err(invalid("invalid live Hermes destination"));
        }
        if let Some(uid) = &verified_message_uid {
            source_id(uid)?;
            if !self
                .turns
                .iter()
                .any(|(turn, _)| turn.id == *uid && turn.role == "user")
            {
                return Err(invalid("verified Hermes author lacks a copied user row"));
            }
        }
        let mut key = Sha256::new();
        key.update(b"reliquary/hermes-live-source/v1\0");
        key.update(self.import_key);
        key.update(phy);
        if let Some(uid) = &verified_message_uid {
            key.update(uid.as_bytes());
        }
        self.import_key = key.finalize().into();
        self.source_sha256 = self.import_key;
        *live = Some(LiveHermesCopy {
            phy,
            verified_message_uid,
        });
        Ok(self)
    }

    pub fn bind_memory_retention(
        mut self,
        binding: reliquary_owner_session::MemoryRetentionBinding,
        uid: String,
    ) -> Result<Self, NativeImportSourceError> {
        let NativeSource::HermesCopy { live, .. } = &self.source else {
            return Err(invalid("explicit Memory requires an admitted live source"));
        };
        source_id(&uid)?;
        if live
            .as_ref()
            .is_some_and(|live| live.verified_message_uid.as_ref() != Some(&uid))
            || self.retention.is_some()
            || binding.request_id == [0; 32]
            || binding.owner == [0; 16]
            || binding.history_generation == [0; 32]
        {
            return Err(invalid("invalid explicit Memory binding"));
        }
        let by_id: std::collections::BTreeMap<_, _> = self
            .turns
            .iter()
            .map(|(turn, _)| (turn.id.as_str(), turn))
            .collect();
        let anchor = by_id
            .get(uid.as_str())
            .filter(|turn| turn.role == "user")
            .ok_or_else(|| invalid("explicit Memory user turn is missing"))?;
        let mut split = None;
        for (ordinal, episode) in self.episodes.iter().enumerate() {
            if episode.conversation_id != anchor.conversation_id {
                continue;
            }
            let mut next = None;
            let mut cursor = episode.end_node_id.as_str();
            loop {
                if cursor == uid {
                    split = Some((ordinal, next));
                    break;
                }
                if cursor == episode.start_node_id {
                    break;
                }
                next = Some(cursor.to_owned());
                cursor = by_id
                    .get(cursor)
                    .and_then(|turn| turn.parent_id.as_deref())
                    .ok_or_else(|| invalid("invalid Episode ancestry"))?;
            }
            if split.is_some() {
                break;
            }
        }
        let (ordinal, next) =
            split.ok_or_else(|| invalid("explicit Memory has no source Episode"))?;
        if let Some(next) = next {
            let episode = &mut self.episodes[ordinal];
            let suffix = NativeImportEpisode {
                conversation_id: episode.conversation_id.clone(),
                start_node_id: next,
                end_node_id: std::mem::replace(&mut episode.end_node_id, uid.to_owned()),
                finalized_at_ns: std::mem::replace(
                    &mut episode.finalized_at_ns,
                    anchor.timestamp_ns.max(0),
                ),
            };
            self.episodes.insert(ordinal + 1, suffix);
        }
        let mut key = Sha256::new();
        key.update(b"reliquary/copied-memory-retention/v1\0");
        key.update(self.import_key);
        key.update(binding.request_id);
        key.update(binding.owner);
        key.update(binding.history_generation);
        key.update(uid.as_bytes());
        self.import_key = key.finalize().into();
        self.source_sha256 = self.import_key;
        self.coverage.episodes = self.episodes.len();
        self.retention = Some((binding, uid));
        Ok(self)
    }

    pub fn copied_source_phy(&self) -> Option<[u8; 16]> {
        match &self.source {
            NativeSource::HermesCopy { live, .. } => live.as_ref().map(|binding| binding.phy),
            NativeSource::File(_) => None,
        }
    }

    pub fn from_hermes_copy(
        snapshot: HermesCopiedSnapshot,
    ) -> Result<Self, NativeImportSourceError> {
        Self::from_hermes_copy_with_echo(snapshot, Vec::new())
    }

    pub fn from_hermes_copy_extension(
        snapshot: HermesCopiedSnapshot,
        predecessor_sha256: [u8; 32],
    ) -> Result<Self, NativeImportSourceError> {
        Self::from_hermes_copy_extension_with_echo(snapshot, predecessor_sha256, Vec::new())
    }

    pub fn from_hermes_copy_with_echo(
        snapshot: HermesCopiedSnapshot,
        echo: Vec<HermesCopiedEcho>,
    ) -> Result<Self, NativeImportSourceError> {
        Self::hermes_copy(snapshot, None, echo)
    }

    pub fn from_hermes_copy_extension_with_echo(
        snapshot: HermesCopiedSnapshot,
        predecessor_sha256: [u8; 32],
        echo: Vec<HermesCopiedEcho>,
    ) -> Result<Self, NativeImportSourceError> {
        Self::hermes_copy(snapshot, Some(predecessor_sha256), echo)
    }

    fn hermes_copy(
        snapshot: HermesCopiedSnapshot,
        predecessor: Option<[u8; 32]>,
        mut evidence: Vec<HermesCopiedEcho>,
    ) -> Result<Self, NativeImportSourceError> {
        if snapshot.messages.is_empty() || snapshot.messages.len() > MAX_MESSAGES {
            return Err(invalid(
                "Hermes copy requires 1 through 128 source messages",
            ));
        }
        for id in snapshot.branch_id.iter().chain(&snapshot.source_revision) {
            source_id(id)?;
        }
        for message in &snapshot.messages {
            source_id(&message.message_uid)?;
            if let Some(actor) = message
                .author
                .as_ref()
                .and_then(|author| author.id.as_ref())
            {
                source_id(actor)?;
            }
            if message.timestamp_ns < 0 || message.content.len() > MAX_MESSAGE_BYTES {
                return Err(invalid(
                    "Hermes source message exceeds time or content bounds",
                ));
            }
        }
        let bytes = serde_json::to_vec(&snapshot).map_err(|_| invalid("invalid Hermes copy"))?;
        if bytes.len() > MAX_COPY_BYTES {
            return Err(NativeImportSourceError::Limit(
                "Hermes copy exceeds 256 KiB",
            ));
        }
        if evidence.len() > echo::MAX_ECHO_EVENTS {
            return Err(NativeImportSourceError::Limit(
                "too many Hermes Echo events",
            ));
        }
        evidence.sort_by(|a, b| {
            a.message_uid
                .cmp(&b.message_uid)
                .then(a.sequence.cmp(&b.sequence))
        });
        let conversation_id = snapshot.scope.conversation_id();
        let echo = echo::normalize_echo(&snapshot, &conversation_id, &evidence)?;
        let digest = if evidence.is_empty() {
            Sha256::digest(bytes)
        } else {
            let evidence = serde_json::to_vec(&evidence)
                .map_err(|_| invalid("invalid Hermes Echo evidence"))?;
            if bytes.len() + evidence.len() > MAX_COPY_BYTES {
                return Err(NativeImportSourceError::Limit(
                    "Hermes copy with Echo exceeds 256 KiB",
                ));
            }
            let mut digest = Sha256::new();
            digest.update(b"reliquary/hermes-copied-echo/v1\0");
            digest.update((bytes.len() as u64).to_le_bytes());
            digest.update(bytes);
            digest.update(evidence);
            digest.finalize()
        };
        let revision = snapshot.source_revision.as_ref().map_or_else(
            || format!("authorized-copy-sha256:{digest:x}"),
            |revision| format!("hermes-snapshot-revision:{revision}"),
        );
        let branch_id = copied_branch_id(snapshot.branch_id.as_deref());
        let mut parent = None;
        let turns = snapshot
            .messages
            .iter()
            .map(|message| SourceTurn {
                id: message.message_uid.clone(),
                source_id: message.message_uid.clone(),
                parent: parent.replace(message.message_uid.clone()),
                original_parent: None,
                role: message.role.as_str().into(),
                timestamp_ns: message.timestamp_ns,
                content: message.content.clone(),
                asset_references: 0,
                source_branch: None,
            })
            .collect::<Vec<_>>();
        let branch = Branch {
            id: branch_id,
            conversation_id: conversation_id.clone(),
            leaf_node_id: turns.last().expect("nonempty copy").id.clone(),
            canonical: true,
        };
        let mut plan = PlanBuilder::new(None);
        plan.register(&conversation_id, turns.len())?;
        plan.add_conversation_with_roles(
            SourceConversation {
                id: conversation_id,
                title: None,
                turns,
                branches: vec![branch],
                episodes: None,
            },
            |_| true,
        )?;
        let receipt = &mut plan.conversations[0];
        receipt.source_id = snapshot.scope.session_id.clone();
        if let Some(source) = snapshot.branch_id {
            receipt.branches[0].source_id = source;
        } else {
            receipt.branches.clear();
        }
        // The adjacency is for the local copy. The callback asserts no source parents.
        plan.parent_mappings.clear();
        plan.coverage.remapped_parents = 0;
        for (accepted, source) in receipt.messages.iter_mut().zip(snapshot.messages) {
            accepted.revision = revision.clone();
            accepted.source_parent_id = None;
            accepted.source_author = source.author;
        }
        let import_key = predecessor.map_or_else(
            || digest.into(),
            |previous| {
                let mut extension = Sha256::new();
                extension.update(b"reliquary/hermes-copied-extension/v1\0");
                extension.update(previous);
                extension.update(digest);
                extension.finalize().into()
            },
        );
        Ok(Self {
            source: NativeSource::HermesCopy {
                scope: snapshot.scope,
                predecessor,
                echo,
                live: None,
            },
            source_sha256: import_key,
            import_key,
            coverage: plan.coverage,
            parent_mappings: plan.parent_mappings,
            conversations: plan.conversations,
            turns: plan.turns,
            episodes: plan.episodes,
            retention: None,
        })
    }
}

/// Publish a committed host removal against its exact authenticated copied source.
pub fn apply_hermes_copy_source_change(
    writer: &mut RelWriter,
    scope: &HermesCopyScope,
    source_sha256: [u8; 32],
    event_id: &str,
    change: HermesCopySourceChange,
    principal: &str,
    credential_active: impl Fn() -> bool,
) -> Result<HermesCopySourceChangeReceipt, NativeImportStageError> {
    if !credential_active() {
        return Err(NativeImportStageError::Revoked);
    }
    let request = reliquary_owner_session::model::CopiedSourceChangeRequest {
        namespace: scope.namespace(principal),
        source_id: scope.session_id.clone(),
        conversation_id: scope.conversation_id(),
        source_sha256,
        event_id: event_id.to_owned(),
        change,
    };
    writer
        .publish_copied_source_change(request)
        .map_err(|error| match error {
            reliquary_owner_session::OwnerSessionError::ManagementStale => {
                NativeImportStageError::Conflict
            }
            other => NativeImportStageError::Owner(other),
        })
}

/// Tombstone only the copied conversation bound by this principal's durable receipt.
pub fn tombstone_hermes_copy(
    writer: &mut RelWriter,
    scope: &HermesCopyScope,
    source_sha256: [u8; 32],
    principal: &str,
    credential_active: impl Fn() -> bool,
) -> Result<bool, NativeImportStageError> {
    let session = writer.read_session();
    let id = scope.conversation_id();
    if !credential_active() {
        return Err(NativeImportStageError::Revoked);
    }
    if session
        .copied_source_head(
            &scope.namespace(principal),
            &scope.session_id,
            &id,
            &source_sha256,
        )
        .map_err(NativeImportStageError::Owner)?
        .is_none()
    {
        return Err(NativeImportStageError::Conflict);
    }
    if session.conversation_tombstone(&id).is_some() {
        return Ok(false);
    }
    let key = source_sha256
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let event_id = format!("legacy-delete:{key}");
    apply_hermes_copy_source_change(
        writer,
        scope,
        source_sha256,
        &event_id,
        HermesCopySourceChange::Delete,
        principal,
        credential_active,
    )?;
    Ok(true)
}

fn copied_branch_id(source: Option<&str>) -> String {
    source.map_or_else(
        || "hermes-copy:authorized-view".into(),
        |source| format!("hermes-copy:branch:{source}"),
    )
}

fn source_id(id: &str) -> Result<(), NativeImportSourceError> {
    if (1..=128).contains(&id.len())
        && id.as_bytes()[0].is_ascii_alphanumeric()
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_.:-".contains(&c))
    {
        Ok(())
    } else {
        Err(invalid("invalid Hermes source identifier"))
    }
}
