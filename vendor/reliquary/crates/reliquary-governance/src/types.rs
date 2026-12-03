use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use uuid::Uuid;

macro_rules! ids {
    ($($name:ident),+ $(,)?) => {$(
        #[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
        #[serde(transparent)]
        pub struct $name(Uuid);

        impl $name {
            pub const fn from_bytes(bytes: [u8; 16]) -> Self {
                Self(Uuid::from_bytes(bytes))
            }

            pub const fn as_bytes(self) -> [u8; 16] {
                *self.0.as_bytes()
            }

        }

        impl fmt::Display for $name {
            fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(output)
            }
        }

        impl std::str::FromStr for $name {
            type Err = uuid::Error;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                value.parse().map(Self)
            }
        }
    )+};
}

ids!(
    ProfileId, MemberId, RoleId, ScopeId, RequestId, PhyOwnerId, RelOwnerId
);

macro_rules! generated_ids {
    ($($name:ident),+ $(,)?) => {$(
        impl $name {
            pub fn new() -> Self {
                Self(Uuid::new_v4())
            }
        }
    )+};
}

generated_ids!(ProfileId, MemberId, RoleId, ScopeId, RequestId);

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub struct PolicyRevision(pub u64);

/// The issuer and subject from an independently verified login.
///
/// The trusted caller must verify the issuer, signature, audience and exchange
/// binding as appropriate to its login protocol before constructing this value.
#[derive(Clone, Eq, PartialEq, Serialize)]
#[serde(transparent)]
pub struct VerifiedIdentity(pub(crate) IdentityBinding);

impl VerifiedIdentity {
    pub fn from_verified_claims(issuer: impl Into<String>, subject: impl Into<String>) -> Self {
        Self(IdentityBinding {
            issuer: issuer.into(),
            subject: subject.into(),
        })
    }
}

#[derive(Clone, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub(crate) struct IdentityBinding {
    pub issuer: String,
    pub subject: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MembershipSource {
    /// This membership and its role assignments depend on Teams being enabled.
    Teams,
    Standalone,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct MemberRegistration {
    pub source: MembershipSource,
    pub phy: Option<PhyOwnerId>,
    pub revoked: bool,
    pub enrollment_scope: Option<ScopeId>,
}

pub struct ProfileConfig {
    pub id: ProfileId,
    pub owner: MemberId,
    pub owner_identity: VerifiedIdentity,
    pub trusted_issuers: BTreeSet<String>,
    pub teams_enabled: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PolicyActor {
    pub(crate) profile: ProfileId,
    pub(crate) incarnation: [u8; 16],
    pub(crate) member: MemberId,
    pub(crate) phy: Option<PhyOwnerId>,
    pub(crate) epoch: u64,
    pub(crate) teams_epoch: Option<u64>,
    pub(crate) recovery: bool,
}

impl PolicyActor {
    pub fn profile(self) -> ProfileId {
        self.profile
    }

    pub fn member(self) -> MemberId {
        self.member
    }

    pub fn phy(self) -> Option<PhyOwnerId> {
        self.phy
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ScopeKind {
    General,
    Project,
    Bot,
    Group,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ScopeDefinition {
    pub name: String,
    pub kind: ScopeKind,
    pub rels: BTreeSet<RelOwnerId>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PermissionDomain {
    Bundle,
    Scope,
    Rel,
    Phy,
}

/// A stable, exact host operation name such as `mercury.cancel_turn`.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub struct HostAction(String);

impl HostAction {
    pub fn new(name: impl Into<String>) -> Result<Self, crate::PolicyError> {
        let name = name.into();
        if name.len() > 128 || !name.contains('.') || !name.split('.').all(valid_action_segment) {
            return Err(crate::PolicyError::Invalid(
                "invalid namespaced host action",
            ));
        }
        Ok(Self(name))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for HostAction {
    fn deserialize<D: serde::Deserializer<'de>>(source: D) -> Result<Self, D::Error> {
        Self::new(String::deserialize(source)?).map_err(serde::de::Error::custom)
    }
}

fn valid_action_segment(segment: &str) -> bool {
    let mut bytes = segment.bytes();
    bytes.next().is_some_and(|first| first.is_ascii_lowercase())
        && bytes.all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-')
        })
}

macro_rules! permissions {
    ($($domain:ident => [$($action:ident),+ $(,)?]),+ $(,)?) => {
        /// A host or Reliquary operation that can be granted within a scope.
        #[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
        #[serde(rename_all = "snake_case")]
        pub enum Permission {
            $($($action,)+)+
            Host(HostAction),
        }

        impl Permission {
            /// Exact REL operations available for role configuration.
            pub fn rel_operations() -> impl Iterator<Item = Self> {
                [$($(Self::$action,)+)+]
                    .into_iter()
                    .filter(|action| action.domain() == PermissionDomain::Rel)
            }

            pub(crate) const fn domain(&self) -> PermissionDomain {
                match self {
                    $($(Self::$action)|+ => PermissionDomain::$domain,)+
                    Self::Host(_) => PermissionDomain::Scope,
                }
            }
        }
    };
}

permissions! {
    Bundle => [Access],
    Scope => [
        ViewSession, UseSession, CreateSession, EndSession, DeleteSession, CreateOwner,
        CreateRoles, EditRoles, AssignRoles, EnrollMembers, RemoveMembers, BindPhy, BindScope, ReadAudit,
    ],
    Rel => [
        Browse, Recall, ReadMemory, SearchArchive, ReadArchive, ReadEcho, ReadPins, ReadSummary,
        CaptureTurn, StageCapture, ImportArchive, ImportEcho, WithdrawSource, RewindSource,
        CreateMemory, EditMemory, TombstoneMemory, PruneMemory,
        CreatePin, EditPin, DeletePin, EditSummary, ReplaceSummary, RetireSummary,
        AddAssociation, RemoveAssociation, AddGraphEdge, RemoveGraphEdge, RetireEntity,
        CreateRelationship, RetireRelationship, RecomputeCommunities, RenameCommunity,
        CreateObservation, EditObservation, RetireObservation, ReviewObservation,
        RecordIdentityDecision, ConfirmIdentityDecision, UndoIdentityDecision,
        AttachOwner, DetachOwner, ReopenOwner, EditParents,
        VerifyOwner, RepairOwner, BackUpOwner, RestoreOwner, ExportOwner, CopyOwner,
        ReconcileOwner, RecoverOwnerKey,
        ViewDiagnostics, ViewWork, AdmitWork, StopWork, PauseWork, ResumeWork, RetryWork,
        EditProcessingSettings, EditFreshnessSettings, EditSwitchboardSettings,
    ],
    Phy => [ReadPhy, OperatePhy],
}

impl Permission {
    pub(crate) fn grants(&self, action: &Self, fine_grained_reads: bool) -> bool {
        self == action
            || self == &Self::Access
                && (matches!(
                    action,
                    Self::CreateSession | Self::ViewSession | Self::UseSession | Self::CaptureTurn
                ) || !fine_grained_reads
                    && matches!(
                        action,
                        Self::Browse
                            | Self::Recall
                            | Self::ReadMemory
                            | Self::SearchArchive
                            | Self::ReadArchive
                            | Self::ReadEcho
                            | Self::ReadPins
                            | Self::ReadSummary
                    ))
    }
}

/// Each resource carries its explicit authorization scope or active PHY.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AccessRequest {
    Scope {
        scope: ScopeId,
        permission: Permission,
    },
    Rel {
        scope: ScopeId,
        owner: RelOwnerId,
        permission: Permission,
    },
    Phy {
        owner: PhyOwnerId,
        permission: Permission,
    },
}

/// A role may be assigned in its declared scopes. Higher tiers carry more authority.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RoleDefinition {
    pub name: String,
    pub tier: u16,
    pub permissions: BTreeSet<Permission>,
    pub scopes: BTreeSet<ScopeId>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct Assignment {
    pub member: MemberId,
    pub role: RoleId,
    pub scope: ScopeId,
}

/// A role allowlist covers existing roles and permits editing within their
/// original grants. A permission allowlist bounds the grants of managed roles.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RoleLimit {
    Roles(BTreeSet<RoleId>),
    Permissions(BTreeSet<Permission>),
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DelegationLimit {
    /// The managed role must rank strictly below this value and the actor's administrative role.
    pub exclusive_tier: u16,
    pub roles: RoleLimit,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyChange {
    AddMember {
        member: MemberId,
        source: MembershipSource,
        identity: VerifiedIdentity,
    },
    EnrollMember {
        member: MemberId,
        scope: ScopeId,
        identity: VerifiedIdentity,
    },
    LinkIdentity {
        member: MemberId,
        identity: VerifiedIdentity,
    },
    RevokeMember {
        member: MemberId,
    },
    RegisterPhy {
        member: MemberId,
        owner: PhyOwnerId,
    },
    WithdrawPhy {
        member: MemberId,
    },
    RegisterRel {
        owner: RelOwnerId,
    },
    WithdrawRel {
        owner: RelOwnerId,
    },
    SetScope {
        scope: ScopeId,
        definition: ScopeDefinition,
    },
    RemoveScope {
        scope: ScopeId,
    },
    BindRelScope {
        scope: ScopeId,
        owner: RelOwnerId,
    },
    UnbindRelScope {
        scope: ScopeId,
        owner: RelOwnerId,
    },
    CreateRole {
        role: RoleId,
        definition: RoleDefinition,
    },
    EditRole {
        role: RoleId,
        definition: RoleDefinition,
    },
    RetireRole {
        role: RoleId,
    },
    AssignRole(Assignment),
    RevokeAssignment(Assignment),
    SetDelegation {
        member: MemberId,
        scope: ScopeId,
        limit: Option<DelegationLimit>,
    },
    SetTeamsEnabled(bool),
    SetFineGrainedReads(bool),
    SetRecoveryReview(bool),
}

/// An ordered, atomic policy save. Retries carry the original revision and arguments.
#[derive(Clone, Serialize)]
pub struct PolicyMutation {
    pub request_id: RequestId,
    pub expected_revision: PolicyRevision,
    pub changes: Vec<PolicyChange>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    AddMember,
    EnrollMember,
    LinkIdentity,
    RevokeMember,
    RegisterPhy,
    WithdrawPhy,
    RegisterRel,
    WithdrawRel,
    SetScope,
    RemoveScope,
    BindRelScope,
    UnbindRelScope,
    CreateRole,
    EditRole,
    RetireRole,
    AssignRole,
    RevokeAssignment,
    SetDelegation,
    SetTeamsEnabled,
    SetFineGrainedReads,
    SetRecoveryReview,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AuditedChange {
    pub kind: ChangeKind,
    pub member: Option<MemberId>,
    pub phy: Option<PhyOwnerId>,
    pub rel: Option<RelOwnerId>,
    pub role: Option<RoleId>,
    pub scopes: BTreeSet<ScopeId>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AuditReceipt {
    pub request_id: RequestId,
    pub profile: ProfileId,
    pub actor: MemberId,
    pub recovery: bool,
    pub revision: PolicyRevision,
    pub changes: Vec<AuditedChange>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct PolicySnapshot {
    pub revision: PolicyRevision,
    pub owner: MemberId,
    pub teams_enabled: bool,
    pub fine_grained_reads: bool,
    pub recovery_review_required: bool,
    pub members: BTreeMap<MemberId, MemberRegistration>,
    pub rels: BTreeSet<RelOwnerId>,
    pub scopes: BTreeMap<ScopeId, ScopeDefinition>,
    pub roles: BTreeMap<RoleId, RoleDefinition>,
    pub assignments: BTreeSet<Assignment>,
    pub delegations: BTreeMap<MemberId, BTreeMap<ScopeId, DelegationLimit>>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScopePolicy {
    pub revision: PolicyRevision,
    pub definition: ScopeDefinition,
    pub roles: BTreeMap<RoleId, RoleDefinition>,
    pub assignments: BTreeSet<Assignment>,
    pub members: BTreeMap<MemberId, MemberRegistration>,
    pub delegation: Option<DelegationLimit>,
}
