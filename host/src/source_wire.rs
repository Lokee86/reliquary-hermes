//! Exact private source-adapter wire, separate from model tool requests.
use crate::{
    service_http::{HttpError, INVALID, hex},
    service_protocol::{PROTOCOL_VERSION, decode, valid_id},
};
use reliquary_memory::{
    HermesCopiedAuthor, HermesCopiedMessage, HermesCopiedRole, MemoryRetentionBinding, OwnerId,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, value::RawValue};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

#[derive(Clone, Copy, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SourceAction {
    Snapshot,
    ManualSnapshot,
    Invalidate,
    Rewind,
    Terminal,
}

impl SourceAction {
    pub(crate) fn is_snapshot(self) -> bool {
        matches!(self, Self::Snapshot | Self::ManualSnapshot)
    }

    pub(crate) fn is_manual(self) -> bool {
        self == Self::ManualSnapshot
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SourceRequest {
    protocol_version: u16,
    pub(crate) profile_id: String,
    pub(crate) principal_id: String,
    pub(crate) session_id: String,
    pub(crate) generation: u64,
    pub(crate) idempotency_key: String,
    pub(crate) operation: SourceAction,
    pub(crate) arguments: Value,
    #[serde(default)]
    pub(crate) target_owner_id: Option<String>,
    #[serde(default)]
    pub(crate) expected_phy_id: Option<String>,
    // Transport authority is separate from the durable outbox identity.
    #[serde(default)]
    pub(crate) lease_id: Option<String>,
    #[serde(default)]
    pub(crate) fence_epoch: Option<u64>,
}

impl SourceRequest {
    pub(crate) fn parse(bytes: &[u8]) -> Result<Self, HttpError> {
        let value: Self = decode(bytes).map_err(|_| INVALID)?;
        if value.protocol_version != PROTOCOL_VERSION
            || value.generation > i64::MAX as u64
            || ![&value.profile_id, &value.principal_id, &value.session_id]
                .into_iter()
                .all(|id| valid_id(id))
            || !is_digest(&value.idempotency_key)
            || value.lease_id.as_ref().is_some_and(|id| !valid_id(id))
            || value
                .target_owner_id
                .as_ref()
                .is_some_and(|id| !valid_id(id))
            || value.operation.is_manual() != value.target_owner_id.is_some()
            || value
                .expected_phy_id
                .as_deref()
                .is_some_and(|id| !value.operation.is_manual() || id.parse::<OwnerId>().is_err())
            || value.fence_epoch.is_some_and(|epoch| {
                epoch == 0 || !value.operation.is_snapshot() || value.lease_id.is_none()
            })
        {
            return Err(INVALID);
        }
        match value.operation {
            SourceAction::Snapshot | SourceAction::ManualSnapshot => {
                serde_json::from_value::<SnapshotArguments>(value.arguments.clone())
                    .map_err(|_| INVALID)?;
            }
            SourceAction::Invalidate
                if value.arguments.as_object().is_some_and(|v| v.is_empty()) => {}
            SourceAction::Rewind => {
                RewindArguments::parse(&value)?;
            }
            SourceAction::Terminal => {
                let terminal: TerminalArguments =
                    serde_json::from_value(value.arguments.clone()).map_err(|_| INVALID)?;
                if !matches!(terminal.reason.as_str(), "archive" | "delete") {
                    return Err(INVALID);
                }
            }
            _ => return Err(INVALID),
        }
        Ok(value)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SnapshotArguments {
    snapshot_digest: String,
    source_json: String,
    #[serde(default)]
    memory_retention: Option<MemoryRetentionBinding>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TerminalArguments {
    reason: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RewindArguments {
    pub(crate) event_id: String,
    pub(crate) previous_head_message_uid: Option<String>,
    pub(crate) last_surviving_message_uid: Option<String>,
    pub(crate) removed_message_uids: Vec<String>,
    #[serde(default = "complete_removal")]
    pub(crate) removed_uids_complete: bool,
}

fn complete_removal() -> bool {
    true
}

impl RewindArguments {
    pub(crate) fn parse(request: &SourceRequest) -> Result<Self, HttpError> {
        let args: Self = serde_json::from_value(request.arguments.clone()).map_err(|_| INVALID)?;
        let mut removed = BTreeSet::new();
        if request.generation == 0
            || !valid_id(&args.event_id)
            || !(1..=4096).contains(&args.removed_message_uids.len())
            || args
                .removed_message_uids
                .iter()
                .any(|id| !valid_id(id) || !removed.insert(id))
            || args
                .last_surviving_message_uid
                .as_ref()
                .is_some_and(|id| !valid_id(id) || removed.contains(id))
            || args
                .previous_head_message_uid
                .as_ref()
                .is_some_and(|id| !valid_id(id))
        {
            return Err(INVALID);
        }
        Ok(args)
    }
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Evidence {
    pub(crate) uid: String,
    pub(crate) digest: [u8; 32],
}

pub(crate) struct Snapshot {
    pub(crate) digest: String,
    pub(crate) branch: Option<String>,
    pub(crate) revision: Option<String>,
    pub(crate) evidence: Vec<Evidence>,
    pub(crate) messages: Vec<HermesCopiedMessage>,
    pub(crate) turn_author: Option<TurnAuthor>,
    pub(crate) memory_retention: Option<MemoryRetentionBinding>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CopiedView {
    profile_id: String,
    session_id: String,
    branch_id: Option<String>,
    source_revision: Option<String>,
    messages: Vec<Message>,
    #[serde(default)]
    turn_author: Option<TurnAuthor>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TurnAuthor {
    pub(crate) message_uid: String,
    id: Option<String>,
    is_bot: Option<bool>,
    pub(crate) profile_owner: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Message {
    message_uid: String,
    role: Role,
    timestamp: Box<RawValue>,
    content: String,
    author: HermesCopiedAuthor,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Role {
    User,
    Assistant,
    System,
    Tool,
}

impl From<Role> for HermesCopiedRole {
    fn from(role: Role) -> Self {
        match role {
            Role::User => Self::User,
            Role::Assistant => Self::Assistant,
            Role::System => Self::System,
            Role::Tool => Self::Tool,
        }
    }
}

impl Snapshot {
    pub(crate) fn parse(request: &SourceRequest) -> Result<Self, HttpError> {
        let snapshot = Self::parse_arguments(
            &request.arguments,
            &request.profile_id,
            &request.session_id,
            &request.principal_id,
        )?;
        if request.operation.is_manual()
            && (snapshot.turn_author.is_some() || snapshot.memory_retention.is_some())
        {
            return Err(INVALID);
        }
        Ok(snapshot)
    }

    pub(crate) fn parse_arguments(
        arguments: &Value,
        profile: &str,
        session: &str,
        principal: &str,
    ) -> Result<Self, HttpError> {
        let arguments: SnapshotArguments =
            serde_json::from_value(arguments.clone()).map_err(|_| INVALID)?;
        let digest = hex(&Sha256::digest(arguments.source_json.as_bytes()));
        if arguments.snapshot_digest != digest {
            return Err(INVALID);
        }
        // Check nested duplicate keys before taking exact timestamp lexemes.
        let _: Value = decode(arguments.source_json.as_bytes()).map_err(|_| INVALID)?;
        let view: CopiedView = serde_json::from_str(&arguments.source_json).map_err(|_| INVALID)?;
        if view.profile_id != profile
            || view.session_id != session
            || !(1..=128).contains(&view.messages.len())
            || view
                .branch_id
                .iter()
                .chain(&view.source_revision)
                .any(|id| !valid_id(id))
        {
            return Err(INVALID);
        }
        let mut evidence = Vec::with_capacity(view.messages.len());
        let mut messages = Vec::with_capacity(view.messages.len());
        let mut seen = BTreeSet::new();
        for row in view.messages {
            if !valid_id(&row.message_uid)
                || !seen.insert(row.message_uid.clone())
                || row.content.len() > 32_768
                || row.author.id.as_ref().is_some_and(|id| !valid_id(id))
            {
                return Err(INVALID);
            }
            let timestamp_ns = epoch_ns(row.timestamp.get()).ok_or(INVALID)?;
            let exact = serde_json::to_vec(&(&row.role, &row.timestamp, &row.content, &row.author))
                .map_err(|_| INVALID)?;
            evidence.push(Evidence {
                uid: row.message_uid.clone(),
                digest: Sha256::digest(exact).into(),
            });
            messages.push(HermesCopiedMessage {
                message_uid: row.message_uid,
                role: row.role.into(),
                timestamp_ns,
                content: row.content,
                author: Some(row.author),
            });
        }
        if let Some(author) = &view.turn_author {
            let row = messages
                .iter_mut()
                .find(|row| {
                    row.message_uid == author.message_uid
                        && matches!(row.role, HermesCopiedRole::User)
                })
                .ok_or(INVALID)?;
            if author.id.as_deref().is_some_and(|id| !valid_id(id))
                || author.profile_owner
                    && (author.id.as_deref() != Some(principal) || author.is_bot != Some(false))
            {
                return Err(INVALID);
            }
            // Continuity checks compare transcript rows. The witness is part of
            // the signed snapshot, and previously admitted authors stay immutable.
            row.author = Some(HermesCopiedAuthor {
                id: author.id.clone(),
                is_bot: author.is_bot,
            });
        }
        Ok(Self {
            digest,
            branch: view.branch_id,
            revision: view.source_revision,
            evidence,
            messages,
            turn_author: view.turn_author,
            memory_retention: arguments.memory_retention,
        })
    }
}

fn is_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

// Preserve the source decimal through the native nanosecond boundary. A
// subnanosecond remainder rounds once, and the wire digest retains the lexeme.
fn epoch_ns(raw: &str) -> Option<i64> {
    let (mantissa, exponent) = match raw.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, exponent.parse::<i32>().ok()?),
        None => (raw, 0),
    };
    let (integer, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = format!("{integer}{fraction}");
    if integer.is_empty() || !digits.bytes().all(|digit| digit.is_ascii_digit()) {
        return None;
    }
    let count = i32::try_from(integer.len())
        .ok()?
        .checked_add(exponent)?
        .checked_add(9)?;
    if count < 0 {
        return Some(0);
    }
    let count = usize::try_from(count).ok()?;
    let mut value = 0i64;
    for digit in digits.bytes().take(count) {
        value = value
            .checked_mul(10)?
            .checked_add(i64::from(digit - b'0'))?;
    }
    if count > digits.len() && value != 0 {
        value = value.checked_mul(10i64.checked_pow(u32::try_from(count - digits.len()).ok()?)?)?;
    }
    value.checked_add(i64::from(
        digits
            .as_bytes()
            .get(count)
            .is_some_and(|digit| *digit >= b'5'),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_snapshot_requires_a_configured_owner_request_field_and_accepts_a_scoped_lease() {
        let request =
            |target_owner: Option<&str>, fence_epoch: Option<u64>, phy_id: Option<&str>| {
                let mut value = serde_json::json!({
                    "protocol_version": 1,
                    "profile_id": "profile-one",
                    "principal_id": "principal-one",
                    "session_id": "history-session",
                    "generation": 0,
                    "idempotency_key": "a".repeat(64),
                    "operation": "manual_snapshot",
                    "arguments": {"snapshot_digest": "b".repeat(64), "source_json": "{}"},
                    "lease_id": "runtime-lease",
                });
                if let Some(owner) = target_owner {
                    value["target_owner_id"] = serde_json::json!(owner);
                }
                if let Some(epoch) = fence_epoch {
                    value["fence_epoch"] = serde_json::json!(epoch);
                }
                if let Some(phy_id) = phy_id {
                    value["expected_phy_id"] = serde_json::json!(phy_id);
                }
                serde_json::to_vec(&value).unwrap()
            };
        assert!(SourceRequest::parse(&request(None, None, None)).is_err());
        assert!(SourceRequest::parse(&request(Some("configured-rel"), None, None)).is_ok());
        let phy_id = "01".repeat(16);
        let pinned =
            SourceRequest::parse(&request(Some("configured-rel"), Some(7), Some(&phy_id))).unwrap();
        assert_eq!(pinned.expected_phy_id.as_deref(), Some(phy_id.as_str()));
        assert!(
            SourceRequest::parse(&request(Some("configured-rel"), None, Some("invalid"))).is_err()
        );
    }

    #[test]
    fn automatic_snapshot_rejects_a_client_supplied_destination() {
        let bytes = serde_json::to_vec(&serde_json::json!({
            "protocol_version": 1,
            "profile_id": "profile-one",
            "principal_id": "principal-one",
            "session_id": "history-session",
            "generation": 0,
            "idempotency_key": "a".repeat(64),
            "operation": "snapshot",
            "arguments": {"snapshot_digest": "b".repeat(64), "source_json": "{}"},
            "target_owner_id": "configured-rel"
        }))
        .unwrap();
        assert!(SourceRequest::parse(&bytes).is_err());
    }

    #[test]
    fn original_decimal_does_not_round_through_binary_epoch_seconds() {
        assert_eq!(
            epoch_ns("1700000000.0000001"),
            Some(1_700_000_000_000_000_100)
        );
        assert_eq!(epoch_ns("1e-6"), Some(1000));
        assert_eq!(epoch_ns("0.0000000005"), Some(1));
        assert_eq!(epoch_ns("9223372036.854775808"), None);
        assert_eq!(epoch_ns("\"5\""), None);
    }
}
