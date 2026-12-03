//! One-use exchange from a trusted host's verified login to a registered PHY.

use crate::{OwnerId, ProductError, ProductErrorKind};
use reliquary_governance::{
    PolicyActor, PolicyCatalog, PolicyError, PolicyRevision, ProfileId, VerifiedIdentity,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use uuid::Uuid;
use zeroize::Zeroizing;

const CHALLENGE_LIFETIME: Duration = Duration::from_secs(120);
const SESSION_LIFETIME: Duration = Duration::from_secs(15 * 60);
const MAX_CHALLENGES: usize = 1024;

#[derive(Clone, Copy, Serialize, Deserialize)]
pub struct HostHandoffChallenge {
    profile: ProfileId,
    nonce: [u8; 16],
}

#[derive(Serialize, Deserialize)]
pub struct SignedHostHandoff {
    challenge: HostHandoffChallenge,
    login: [u8; 16],
    issuer: String,
    subject: String,
    tag: [u8; 32],
}

/// The trusted host and governing service provision a profile-specific key.
/// This key signs identity handoffs and cannot decrypt RELs.
pub struct HostHandoffKey(Zeroizing<[u8; 32]>);

impl HostHandoffKey {
    pub fn generate() -> Result<Self, ProductError> {
        let mut bytes = Zeroizing::new([0; 32]);
        getrandom::fill(&mut *bytes).map_err(|_| unavailable())?;
        Ok(Self(bytes))
    }

    pub fn from_bytes(key: [u8; 32]) -> Self {
        Self(Zeroizing::new(key))
    }

    pub fn sign_verified_identity(
        &self,
        challenge: HostHandoffChallenge,
        host_login: [u8; 16],
        issuer: String,
        subject: String,
    ) -> Result<SignedHostHandoff, ProductError> {
        if !is_claim(&issuer) || !is_claim(&subject) || host_login == [0; 16] {
            return Err(denied());
        }
        let mut handoff = SignedHostHandoff {
            challenge,
            login: host_login,
            issuer,
            subject,
            tag: [0; 32],
        };
        handoff.tag = *self.tag(&handoff).as_bytes();
        Ok(handoff)
    }

    fn tag(&self, identity: &SignedHostHandoff) -> blake3::Hash {
        let mut hash = blake3::Hasher::new_keyed(&self.0);
        hash.update(b"Reliquary hosted PHY admission v1\0");
        hash.update(&identity.challenge.profile.as_bytes());
        hash.update(&identity.challenge.nonce);
        hash.update(&identity.login);
        for value in [&identity.issuer, &identity.subject] {
            hash.update(&(value.len() as u64).to_le_bytes());
            hash.update(value.as_bytes());
        }
        hash.finalize()
    }
}

/// Owns the hosted identity exchange for one governing profile.
pub struct GovernedHostAdmission {
    catalog: PolicyCatalog,
    key: HostHandoffKey,
    challenges: Mutex<HashMap<[u8; 16], Instant>>,
    issuer: Arc<()>,
}

impl GovernedHostAdmission {
    pub fn open(
        catalog_path: impl AsRef<std::path::Path>,
        profile: ProfileId,
        key: HostHandoffKey,
    ) -> Result<Self, ProductError> {
        let catalog = PolicyCatalog::open(catalog_path, profile).map_err(policy_error)?;
        Ok(Self::with_catalog(catalog, key))
    }

    pub(crate) fn with_catalog(catalog: PolicyCatalog, key: HostHandoffKey) -> Self {
        Self {
            catalog,
            key,
            challenges: Mutex::new(HashMap::new()),
            issuer: Arc::new(()),
        }
    }

    pub(crate) fn owns(&self, session: &GovernedPhySession) -> bool {
        Arc::ptr_eq(&self.issuer, &session.issuer)
    }

    pub(crate) fn admit_standalone(
        &self,
        identity: &VerifiedIdentity,
    ) -> Result<GovernedPhySession, ProductError> {
        let actor = self
            .catalog
            .resolve_registered_identity(identity)
            .map_err(policy_error)?;
        self.session(actor, None)
    }

    pub fn begin(&self) -> Result<HostHandoffChallenge, ProductError> {
        let mut challenges = self.challenges.lock().map_err(|_| unavailable())?;
        let now = Instant::now();
        challenges.retain(|_, expires| *expires > now);
        if challenges.len() >= MAX_CHALLENGES {
            return Err(unavailable());
        }
        let nonce = loop {
            let nonce = *Uuid::new_v4().as_bytes();
            if let std::collections::hash_map::Entry::Vacant(entry) = challenges.entry(nonce) {
                entry.insert(now + CHALLENGE_LIFETIME);
                break nonce;
            }
        };
        Ok(HostHandoffChallenge {
            profile: self.catalog.profile(),
            nonce,
        })
    }

    pub fn exchange(&self, handoff: SignedHostHandoff) -> Result<GovernedPhySession, ProductError> {
        if handoff.challenge.profile != self.catalog.profile()
            || handoff.login == [0; 16]
            || !is_claim(&handoff.issuer)
            || !is_claim(&handoff.subject)
            || self.key.tag(&handoff) != blake3::Hash::from_bytes(handoff.tag)
        {
            return Err(denied());
        }
        let expires = self
            .challenges
            .lock()
            .map_err(|_| unavailable())?
            .remove(&handoff.challenge.nonce)
            .filter(|expires| *expires > Instant::now());
        if expires.is_none() {
            return Err(denied());
        }
        let actor = self
            .catalog
            .resolve_teams_registered_identity(&VerifiedIdentity::from_verified_claims(
                handoff.issuer,
                handoff.subject,
            ))
            .map_err(policy_error)?;
        self.session(actor, Some(handoff.login))
    }

    fn session(
        &self,
        actor: PolicyActor,
        host_login: Option<[u8; 16]>,
    ) -> Result<GovernedPhySession, ProductError> {
        let phy = actor.phy().ok_or_else(denied)?;
        Ok(GovernedPhySession {
            catalog: self.catalog.clone(),
            admission: Arc::new(()),
            issuer: Arc::clone(&self.issuer),
            actor,
            host_login,
            phy: OwnerId::from_bytes(phy.as_bytes()),
            expires: Instant::now() + SESSION_LIFETIME,
        })
    }
}

/// An opaque session for a currently registered PHY. Operation checks use the
/// same profile policy and actor rather than a copy of the user's grants.
#[derive(Clone)]
pub struct GovernedPhySession {
    pub(crate) catalog: PolicyCatalog,
    pub(crate) actor: PolicyActor,
    pub(crate) host_login: Option<[u8; 16]>,
    issuer: Arc<()>,
    admission: Arc<()>,
    phy: OwnerId,
    expires: Instant,
}

impl GovernedPhySession {
    pub fn phy(&self) -> OwnerId {
        self.phy
    }

    pub(crate) fn same_admission(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.admission, &other.admission)
    }

    pub(crate) fn is_unexpired(&self) -> bool {
        self.expires > Instant::now()
    }

    pub fn current_revision(&self) -> Result<PolicyRevision, ProductError> {
        if !self.is_unexpired() {
            return Err(revoked());
        }
        match self.catalog.session_revision(&self.actor) {
            Err(PolicyError::Denied) => Err(revoked()),
            result => result.map_err(policy_error),
        }
    }
}

fn is_claim(value: &str) -> bool {
    !value.is_empty() && value.len() <= 1024 && !value.chars().any(char::is_control)
}

pub(crate) fn denied() -> ProductError {
    ProductError::new(ProductErrorKind::Unauthorized, "governed login was refused")
}

fn unavailable() -> ProductError {
    ProductError::new(
        ProductErrorKind::Unavailable,
        "governed login service is unavailable",
    )
}

pub(crate) fn revoked() -> ProductError {
    ProductError::new(
        ProductErrorKind::Revoked,
        "governed session is no longer active",
    )
}

pub(crate) fn policy_error(error: PolicyError) -> ProductError {
    match error {
        PolicyError::Denied | PolicyError::WrongProfile => ProductError::new(
            ProductErrorKind::Unauthorized,
            "the governing profile refused this operation",
        ),
        PolicyError::StaleRevision { .. } => {
            ProductError::new(ProductErrorKind::Stale, "the governance policy was updated")
        }
        PolicyError::RequestConflict => ProductError::new(
            ProductErrorKind::Conflict,
            "the governance request ID is already in use",
        ),
        PolicyError::Invalid(message) => ProductError::invalid(message),
        _ => unavailable(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reliquary_governance::{
        MemberId, MembershipSource, PhyOwnerId, PolicyChange, PolicyMutation, ProfileConfig,
        RequestId,
    };

    #[test]
    fn host_proof_is_one_use_profile_bound_and_revoked_by_policy() {
        let directory = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(".test-tmp")
            .join(format!("governed-handoff-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("policy.sqlite");
        let profile = ProfileId::from_bytes([1; 16]);
        let owner = MemberId::from_bytes([2; 16]);
        let member = MemberId::from_bytes([3; 16]);
        let phy = PhyOwnerId::from_bytes([4; 16]);
        let issuer = "https://issuer.test";
        let catalog = PolicyCatalog::create(
            &path,
            ProfileConfig {
                id: profile,
                owner,
                owner_identity: VerifiedIdentity::from_verified_claims(issuer, "owner"),
                trusted_issuers: [issuer.to_owned()].into(),
                teams_enabled: true,
            },
        )
        .unwrap();
        let operator = catalog
            .resolve_identity(
                &VerifiedIdentity::from_verified_claims(issuer, "owner"),
                None,
            )
            .unwrap();
        catalog
            .apply(
                &operator,
                &PolicyMutation {
                    request_id: RequestId::new(),
                    expected_revision: catalog.revision().unwrap(),
                    changes: vec![
                        PolicyChange::AddMember {
                            member,
                            source: MembershipSource::Teams,
                            identity: VerifiedIdentity::from_verified_claims(issuer, "member"),
                        },
                        PolicyChange::RegisterPhy { member, owner: phy },
                    ],
                },
            )
            .unwrap();

        let signer = HostHandoffKey::from_bytes([8; 32]);
        let authority =
            GovernedHostAdmission::open(&path, profile, HostHandoffKey::from_bytes([8; 32]))
                .unwrap();
        let challenge = authority.begin().unwrap();
        let mint = |key: &HostHandoffKey, challenge| {
            key.sign_verified_identity(challenge, [9; 16], issuer.into(), "member".into())
                .unwrap()
        };
        assert!(
            authority
                .exchange(mint(&HostHandoffKey::from_bytes([7; 32]), challenge))
                .is_err()
        );
        let outside = HostHandoffChallenge {
            profile: ProfileId::from_bytes([9; 16]),
            ..challenge
        };
        assert!(authority.exchange(mint(&signer, outside)).is_err());
        let session = authority.exchange(mint(&signer, challenge)).unwrap();
        assert_eq!(session.phy(), OwnerId::from_bytes(phy.as_bytes()));
        assert!(authority.exchange(mint(&signer, challenge)).is_err());
        assert_eq!(
            session.current_revision().unwrap(),
            catalog.revision().unwrap()
        );

        catalog
            .apply(
                &operator,
                &PolicyMutation {
                    request_id: RequestId::new(),
                    expected_revision: catalog.revision().unwrap(),
                    changes: vec![PolicyChange::SetTeamsEnabled(false)],
                },
            )
            .unwrap();
        assert_eq!(
            session.current_revision().unwrap_err().kind(),
            ProductErrorKind::Revoked
        );
        assert!(
            authority
                .exchange(mint(&signer, authority.begin().unwrap()))
                .is_err()
        );
        drop((session, authority, catalog));
        std::fs::remove_dir_all(directory).unwrap();
    }
}
