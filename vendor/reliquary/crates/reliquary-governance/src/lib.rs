//! The shared policy authority for a trusted, local Reliquary profile.

mod policy;
mod types;

pub use types::*;

use policy::{DelegationCheck, Policy};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

const APPLICATION_ID: i64 = i64::from_be_bytes(*b"\0\0\0\0RLGP");
const SCHEMA_VERSION: i64 = 3;
const PREVIOUS_SCHEMA_VERSION: i64 = 2;

#[derive(Debug, thiserror::Error)]
pub enum PolicyError {
    #[error("the current policy denies this operation")]
    Denied,
    #[error("expected policy revision {expected:?}, current revision is {actual:?}")]
    StaleRevision {
        expected: PolicyRevision,
        actual: PolicyRevision,
    },
    #[error("the request ID was already used")]
    RequestConflict,
    #[error("invalid policy change: {0}")]
    Invalid(&'static str),
    #[error("the policy database is already initialized or belongs to another application")]
    AlreadyInitialized,
    #[error("the policy database does not match the configured profile")]
    WrongProfile,
    #[error("unsupported policy database schema")]
    UnsupportedSchema,
    #[error("policy revision limit reached")]
    RevisionExhausted,
    #[error("could not access the policy database")]
    Store(#[from] rusqlite::Error),
    #[error("could not encode or decode the policy record")]
    Record(#[from] serde_json::Error),
    #[error("could not write the policy backup")]
    BackupIo(#[from] std::io::Error),
}

/// An opaque catalog handle for a trusted process. All handles for a profile
/// must refer to the same SQLite file in its protected local data directory.
#[derive(Clone)]
pub struct PolicyCatalog {
    path: PathBuf,
    profile: ProfileId,
}

impl PolicyCatalog {
    pub fn create(path: impl AsRef<Path>, config: ProfileConfig) -> Result<Self, PolicyError> {
        let catalog = Self {
            path: absolute_path(path.as_ref())?,
            profile: config.id,
        };
        let policy = Policy::initialize(config)?;
        let mut connection = catalog.connect(OpenFlags::SQLITE_OPEN_CREATE)?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let application_id: i64 =
            transaction.pragma_query_value(None, "application_id", |row| row.get(0))?;
        let version: i64 =
            transaction.pragma_query_value(None, "user_version", |row| row.get(0))?;
        let contains_objects: bool =
            transaction.query_row("SELECT EXISTS (SELECT 1 FROM sqlite_schema)", [], |row| {
                row.get(0)
            })?;
        if application_id != 0 || version != 0 || contains_objects {
            return Err(PolicyError::AlreadyInitialized);
        }
        transaction.execute_batch(
            "CREATE TABLE policy (
                singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
                revision INTEGER NOT NULL CHECK (revision >= 0),
                state BLOB NOT NULL
            ) STRICT;
            CREATE TABLE audit (
                request_id BLOB PRIMARY KEY CHECK (length(request_id) = 16),
                revision INTEGER UNIQUE NOT NULL CHECK (revision > 0),
                digest BLOB NOT NULL CHECK (length(digest) = 32),
                receipt BLOB NOT NULL,
                delegation_checks BLOB NOT NULL
            ) STRICT;
            CREATE TABLE audit_scopes (
                scope_id BLOB NOT NULL CHECK (length(scope_id) = 16),
                revision INTEGER NOT NULL REFERENCES audit (revision),
                PRIMARY KEY (scope_id, revision)
            ) STRICT;",
        )?;
        transaction.pragma_update(None, "application_id", APPLICATION_ID)?;
        transaction.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        transaction.execute(
            "INSERT INTO policy (singleton, revision, state) VALUES (1, 0, ?1)",
            [serde_json::to_vec(&policy)?],
        )?;
        transaction.commit()?;
        Ok(catalog)
    }

    pub fn open(path: impl AsRef<Path>, profile: ProfileId) -> Result<Self, PolicyError> {
        let catalog = Self {
            path: absolute_path(path.as_ref())?,
            profile,
        };
        catalog.read(|_, _| Ok(()))?;
        Ok(catalog)
    }

    pub fn profile(&self) -> ProfileId {
        self.profile
    }

    /// Discover the profile ID at a path already selected from trusted local
    /// configuration. The result is metadata, and carries no authorization.
    pub fn profile_at(path: impl AsRef<Path>) -> Result<ProfileId, PolicyError> {
        let path = absolute_path(path.as_ref())?;
        let mut connection = Self::connect_at(&path, OpenFlags::empty())?;
        let transaction = connection.transaction()?;
        let (policy, _) = Self::load_state(&transaction)?;
        Ok(policy.profile())
    }

    pub fn revision(&self) -> Result<PolicyRevision, PolicyError> {
        self.read(|_, revision| Ok(revision))
    }

    /// Write and verify a consistent SQLite snapshot at a new local path.
    /// The caller must keep the destination in trusted custody.
    pub fn backup_to(&self, destination: &Path) -> Result<PolicyRevision, PolicyError> {
        let connection = self.connect(OpenFlags::empty())?;
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(destination)?;
        let result = (|| {
            let path = destination
                .to_str()
                .ok_or(PolicyError::Invalid("invalid backup path"))?;
            connection.execute("VACUUM INTO ?1", [path])?;
            file.sync_all()?;
            self.verify_backup(destination)
        })();
        if result.is_err() {
            drop(file);
            let _ = std::fs::remove_file(destination);
        }
        result
    }

    /// Verify an independently selected policy backup and its expected profile.
    pub fn verify_backup(&self, candidate: &Path) -> Result<PolicyRevision, PolicyError> {
        let connection = Connection::open_with_flags(candidate, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        connection.pragma_update(None, "trusted_schema", false)?;
        let (_, revision) = self.load(&connection)?;
        let integrity: String =
            connection.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
        if integrity != "ok" {
            return Err(PolicyError::Invalid(
                "policy backup failed integrity verification",
            ));
        }
        Ok(revision)
    }

    /// Admit a verified member for Teams operations or bind that member to the
    /// explicitly selected registered PHY.
    pub fn resolve_identity(
        &self,
        identity: &VerifiedIdentity,
        phy: Option<PhyOwnerId>,
    ) -> Result<PolicyActor, PolicyError> {
        self.read(|policy, _| policy.resolve(identity, phy, false, false))
    }

    /// Admit a verified member using the PHY currently registered to them.
    pub fn resolve_registered_identity(
        &self,
        identity: &VerifiedIdentity,
    ) -> Result<PolicyActor, PolicyError> {
        self.read(|policy, _| policy.resolve(identity, None, true, false))
    }

    /// Admit a Teams-authenticated member. Disabling Teams withdraws this
    /// session even when the member also has standalone access.
    pub fn resolve_teams_identity(
        &self,
        identity: &VerifiedIdentity,
        phy: Option<PhyOwnerId>,
    ) -> Result<PolicyActor, PolicyError> {
        self.read(|policy, _| policy.resolve(identity, phy, false, true))
    }

    pub fn resolve_teams_registered_identity(
        &self,
        identity: &VerifiedIdentity,
    ) -> Result<PolicyActor, PolicyError> {
        self.read(|policy, _| policy.resolve(identity, None, true, true))
    }

    /// For a trusted local entry point that has already established profile
    /// owner recovery authority. This actor can repair policy and bindings.
    pub fn trusted_recovery_actor(&self) -> Result<PolicyActor, PolicyError> {
        self.read(|policy, _| {
            Ok(PolicyActor {
                profile: self.profile,
                incarnation: policy.incarnation(),
                member: policy.owner(),
                phy: None,
                epoch: 0,
                teams_epoch: None,
                recovery: true,
            })
        })
    }

    pub fn session_revision(&self, actor: &PolicyActor) -> Result<PolicyRevision, PolicyError> {
        self.read(|policy, revision| {
            policy.check_actor(actor)?;
            Ok(revision)
        })
    }

    /// Check the complete request against one current policy revision.
    pub fn authorize(
        &self,
        actor: &PolicyActor,
        requests: &[AccessRequest],
    ) -> Result<PolicyRevision, PolicyError> {
        self.read(|policy, revision| {
            policy.authorize(actor, requests)?;
            Ok(revision)
        })
    }

    /// Resolve allowed scopes for an explicit REL owner. Use an exact scope
    /// from that result when rechecking the operation for publication.
    pub fn authorized_rel_scopes(
        &self,
        actor: &PolicyActor,
        owner: RelOwnerId,
        permission: Permission,
    ) -> Result<BTreeSet<ScopeId>, PolicyError> {
        self.read(|policy, _| policy.authorized_rel_scopes(actor, owner, permission))
    }

    /// Recheck authorization and perform the synchronous effect under the
    /// same SQLite writer reservation that every policy save must obtain.
    ///
    /// Acquire any owner or outbox lock before entering this fence. Keep only
    /// the final commit or disclosure enqueue inside it. The callback must
    /// neither re-enter the catalog nor defer the effect until after return.
    pub fn with_authorized_publication<T>(
        &self,
        actor: &PolicyActor,
        requests: &[AccessRequest],
        publish: impl FnOnce(PolicyRevision) -> T,
    ) -> Result<T, PolicyError> {
        self.publication(actor, Some(requests), publish)
    }

    /// Fence a liveness notice or an already authorized collection response.
    /// For a collection the callback must compare its authorization revision
    /// to the supplied current revision before it queues the response.
    pub fn with_admitted_publication<T>(
        &self,
        actor: &PolicyActor,
        publish: impl FnOnce(PolicyRevision) -> T,
    ) -> Result<T, PolicyError> {
        self.publication(actor, None, publish)
    }

    /// The trusted local service can continue an already accepted source receipt.
    /// Its caller binds the exact source namespace and destination before using
    /// this fence, and acquires its owner lock before entering the callback.
    pub fn with_registered_processing<T>(
        &self,
        recovery: &PolicyActor,
        owner: RelOwnerId,
        destination: Option<PhyOwnerId>,
        publish: impl FnOnce() -> T,
    ) -> Result<T, PolicyError> {
        let mut connection = self.connect(OpenFlags::empty())?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (policy, _) = self.load(&transaction)?;
        policy.check_registered_processing(recovery, owner, destination)?;
        let result = publish();
        drop(transaction);
        Ok(result)
    }

    fn publication<T>(
        &self,
        actor: &PolicyActor,
        requests: Option<&[AccessRequest]>,
        publish: impl FnOnce(PolicyRevision) -> T,
    ) -> Result<T, PolicyError> {
        let mut connection = self.connect(OpenFlags::empty())?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (policy, revision) = self.load(&transaction)?;
        match requests {
            Some(requests) => policy.authorize(actor, requests)?,
            None => policy.check_actor(actor)?,
        }
        let result = publish(revision);
        drop(transaction);
        Ok(result)
    }

    pub fn snapshot(&self, actor: &PolicyActor) -> Result<PolicySnapshot, PolicyError> {
        self.read(|policy, revision| {
            policy.check_actor(actor)?;
            policy.require_owner(actor)?;
            Ok(policy.snapshot(revision))
        })
    }

    pub fn scope_policy(
        &self,
        actor: &PolicyActor,
        scope: ScopeId,
    ) -> Result<ScopePolicy, PolicyError> {
        self.read(|policy, revision| policy.scope_policy(actor, scope, revision))
    }

    pub fn administration_scopes(
        &self,
        actor: &PolicyActor,
    ) -> Result<BTreeMap<ScopeId, ScopeDefinition>, PolicyError> {
        self.read(|policy, _| policy.administration_scopes(actor))
    }

    /// Apply an entire policy save and append its receipt in the same SQLite commit.
    pub fn apply(
        &self,
        actor: &PolicyActor,
        mutation: &PolicyMutation,
    ) -> Result<AuditReceipt, PolicyError> {
        let request_id = mutation.request_id.as_bytes();
        let digest = blake3::hash(&serde_json::to_vec(mutation)?);
        let mut connection = self.connect(OpenFlags::empty())?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (mut policy, revision) = self.load(&transaction)?;
        policy.check_actor(actor)?;
        let previous = transaction
            .query_row(
                "SELECT digest, receipt, delegation_checks FROM audit WHERE request_id = ?1",
                [request_id],
                |row| {
                    Ok((
                        row.get::<_, Vec<u8>>(0)?,
                        row.get::<_, Vec<u8>>(1)?,
                        row.get::<_, Vec<u8>>(2)?,
                    ))
                },
            )
            .optional()?;
        if let Some((recorded_digest, receipt_bytes, checks)) = previous {
            let receipt: AuditReceipt = serde_json::from_slice(&receipt_bytes)?;
            if digest.as_bytes().as_slice() != recorded_digest
                || actor.member() != receipt.actor
                || actor.recovery != receipt.recovery
            {
                return Err(PolicyError::RequestConflict);
            }
            for check in serde_json::from_slice::<Vec<DelegationCheck>>(&checks)? {
                policy.check_delegation(actor, &check)?;
            }
            return Ok(receipt);
        }
        if mutation.expected_revision != revision {
            return Err(PolicyError::StaleRevision {
                expected: mutation.expected_revision,
                actual: revision,
            });
        }
        let next_revision = i64::try_from(revision.0)
            .ok()
            .and_then(|value| value.checked_add(1))
            .ok_or(PolicyError::RevisionExhausted)?;
        let (changes, delegation_checks) = policy.apply_changes(actor, &mutation.changes)?;
        if policy.recovery_review_required() {
            transaction.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        }
        let receipt = AuditReceipt {
            request_id: mutation.request_id,
            profile: self.profile,
            actor: actor.member(),
            recovery: actor.recovery,
            revision: PolicyRevision(next_revision as u64),
            changes,
        };
        transaction.execute(
            "UPDATE policy SET revision = ?1, state = ?2 WHERE singleton = 1",
            params![next_revision, serde_json::to_vec(&policy)?],
        )?;
        transaction.execute(
            "INSERT INTO audit (request_id, revision, digest, receipt, delegation_checks)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                request_id,
                next_revision,
                digest.as_bytes(),
                serde_json::to_vec(&receipt)?,
                serde_json::to_vec(&delegation_checks)?,
            ],
        )?;
        let scopes: BTreeSet<_> = receipt
            .changes
            .iter()
            .flat_map(|change| change.scopes.iter().copied())
            .collect();
        {
            let mut insert_scope = transaction
                .prepare("INSERT INTO audit_scopes (scope_id, revision) VALUES (?1, ?2)")?;
            for scope in scopes {
                insert_scope.execute(params![scope.as_bytes(), next_revision])?;
            }
        }
        transaction.commit()?;
        Ok(receipt)
    }

    /// Read owner-visible audit metadata in ascending revision order.
    pub fn audit_since(
        &self,
        actor: &PolicyActor,
        after: PolicyRevision,
        limit: u32,
    ) -> Result<Vec<AuditReceipt>, PolicyError> {
        let mut connection = self.connect(OpenFlags::empty())?;
        let transaction = connection.transaction()?;
        let (policy, _) = self.load(&transaction)?;
        policy.check_actor(actor)?;
        policy.require_owner(actor)?;
        let after = i64::try_from(after.0).unwrap_or(i64::MAX);
        let mut query = transaction
            .prepare("SELECT receipt FROM audit WHERE revision > ?1 ORDER BY revision LIMIT ?2")?;
        query
            .query_map(params![after, limit], |row| row.get::<_, Vec<u8>>(0))?
            .map(|row| Ok(serde_json::from_slice(&row?)?))
            .collect()
    }

    /// Read audit metadata for one current scope grant. Changes in a receipt
    /// that affected only other scopes are omitted.
    pub fn audit_for_scope_since(
        &self,
        actor: &PolicyActor,
        scope: ScopeId,
        after: PolicyRevision,
        limit: u32,
    ) -> Result<Vec<AuditReceipt>, PolicyError> {
        let mut connection = self.connect(OpenFlags::empty())?;
        let transaction = connection.transaction()?;
        let (policy, _) = self.load(&transaction)?;
        policy.authorize(
            actor,
            &[AccessRequest::Scope {
                scope,
                permission: Permission::ReadAudit,
            }],
        )?;
        let after = i64::try_from(after.0).unwrap_or(i64::MAX);
        let mut query = transaction.prepare(
            "SELECT audit.receipt FROM audit_scopes
             JOIN audit ON audit.revision = audit_scopes.revision
             WHERE scope_id = ?1 AND audit_scopes.revision > ?2
             ORDER BY audit_scopes.revision LIMIT ?3",
        )?;
        query
            .query_map(params![scope.as_bytes(), after, limit], |row| {
                row.get::<_, Vec<u8>>(0)
            })?
            .map(|row| {
                let mut receipt: AuditReceipt = serde_json::from_slice(&row?)?;
                receipt.changes.retain_mut(|change| {
                    change.scopes.retain(|id| *id == scope);
                    !change.scopes.is_empty()
                });
                Ok(receipt)
            })
            .collect()
    }

    fn connect(&self, flags: OpenFlags) -> Result<Connection, PolicyError> {
        Self::connect_at(&self.path, flags)
    }

    fn connect_at(path: &Path, flags: OpenFlags) -> Result<Connection, PolicyError> {
        let connection = Connection::open_with_flags(
            path,
            flags
                | OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        connection.busy_timeout(Duration::from_secs(5))?;
        connection.pragma_update(None, "synchronous", "FULL")?;
        connection.pragma_update(None, "trusted_schema", false)?;
        connection.pragma_update(None, "foreign_keys", true)?;
        Ok(connection)
    }

    fn load(&self, connection: &Connection) -> Result<(Policy, PolicyRevision), PolicyError> {
        let (policy, revision) = Self::load_state(connection)?;
        if policy.profile() != self.profile {
            return Err(PolicyError::WrongProfile);
        }
        Ok((policy, revision))
    }

    fn load_state(connection: &Connection) -> Result<(Policy, PolicyRevision), PolicyError> {
        let application_id: i64 =
            connection.pragma_query_value(None, "application_id", |row| row.get(0))?;
        let version: i64 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if application_id != APPLICATION_ID
            || !matches!(version, PREVIOUS_SCHEMA_VERSION | SCHEMA_VERSION)
        {
            return Err(PolicyError::UnsupportedSchema);
        }
        let (revision, state): (i64, Vec<u8>) = connection.query_row(
            "SELECT revision, state FROM policy WHERE singleton = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let policy: Policy = serde_json::from_slice(&state)?;
        if version == PREVIOUS_SCHEMA_VERSION && policy.recovery_review_required() {
            return Err(PolicyError::UnsupportedSchema);
        }
        let revision = u64::try_from(revision).map_err(|_| PolicyError::UnsupportedSchema)?;
        Ok((policy, PolicyRevision(revision)))
    }

    fn read<T>(
        &self,
        read: impl FnOnce(Policy, PolicyRevision) -> Result<T, PolicyError>,
    ) -> Result<T, PolicyError> {
        let mut connection = self.connect(OpenFlags::empty())?;
        let transaction = connection.transaction()?;
        let (policy, revision) = self.load(&transaction)?;
        read(policy, revision)
    }
}

fn absolute_path(path: &Path) -> Result<PathBuf, PolicyError> {
    std::path::absolute(path).map_err(|_| PolicyError::Invalid("invalid database path"))
}

#[cfg(test)]
mod tests;
