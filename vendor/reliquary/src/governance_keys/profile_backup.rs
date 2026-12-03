use super::*;

impl ProfileKeys {
    pub(crate) fn same_store_at(&self, directory: &Path) -> Result<Self, KeyCustodyError> {
        Self::with_store(directory, self.profile, Arc::clone(&self.store))
    }

    /// Verify a recovery bundle and wrapped rows with an in-memory credential.
    /// The service can validate the restored owners before installing the credential.
    pub(crate) fn recovered_checkout(
        &self,
        secret: &RecoverySecret,
    ) -> Result<Self, KeyCustodyError> {
        let connection = self.connect(false)?;
        let active = self.state(&connection)?.active()?;
        let key = self.recover(active, secret)?;
        self.check_keys(&connection, active, &key)?;
        Ok(Self {
            profile: self.profile,
            path: self.path.clone(),
            store: Arc::new(RecoveredCredential {
                profile: self.profile,
                generation: active.bundle.wrapping_id,
                key,
            }),
        })
    }

    pub(crate) fn backup_auth_key(&self) -> Result<SecretKey, KeyCustodyError> {
        let connection = self.connect(false)?;
        let active = self.state(&connection)?.active()?;
        let wrapping = self.wrapping_key(active)?;
        Ok(Zeroizing::new(blake3::derive_key(
            "Reliquary verified profile backup version 1",
            wrapping.as_ref(),
        )))
    }

    pub(crate) fn backed_owner_ids(&self) -> Result<Vec<Id>, KeyCustodyError> {
        let connection = self.connect(false)?;
        let staged: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM owner_file WHERE installed = 0)",
            [],
            |row| row.get(0),
        )?;
        if staged {
            return Err(KeyCustodyError::InvalidCatalog);
        }
        let mut statement =
            connection.prepare("SELECT owner_id FROM owner_file ORDER BY owner_id")?;
        Ok(statement
            .query_map([], |row| row.get(0))?
            .collect::<Result<_, _>>()?)
    }
}

struct RecoveredCredential {
    profile: Id,
    generation: Id,
    key: SecretKey,
}

impl WrappingKeyStore for RecoveredCredential {
    fn load(&self, profile: Id, generation: Id) -> Result<Option<SecretKey>, MasterKeyError> {
        Ok((self.profile == profile && self.generation == generation).then(|| self.key.clone()))
    }

    fn install(&self, _: Id, _: Id, _: &SecretKey) -> Result<(), MasterKeyError> {
        Err(MasterKeyError::StoreUnavailable)
    }

    fn delete(&self, _: Id, _: Id) -> Result<(), MasterKeyError> {
        Err(MasterKeyError::StoreUnavailable)
    }
}
