use super::*;
use reliquary_owner_session::ProtectedCopyWitness;

pub(crate) struct OwnerFile {
    pub(crate) header: ProtectedOwner,
    pub(crate) witness: Option<ProtectedCopyWitness>,
    pub(crate) installed: bool,
    pub(crate) portable: bool,
}

#[derive(serde::Deserialize, serde::Serialize)]
struct StoredWitness {
    #[serde(flatten)]
    witness: ProtectedCopyWitness,
    #[serde(default)]
    portable: bool,
}

impl ProfileKeys {
    /// Keep an unlocked portable REL's data key in this service's existing key
    /// custody. The file keeps its own passphrase envelope.
    pub(crate) fn stage_portable_owner(
        &self,
        header: ProtectedOwner,
        key: &ProtectionKey,
        witness: &ProtectedCopyWitness,
    ) -> Result<OwnerFile, KeyCustodyError> {
        if header.profile_id != [0; 16] || header.owner_id != witness.owner_id {
            return Err(KeyCustodyError::ProfileMismatch);
        }
        let custody = ProtectedOwner {
            profile_id: self.profile,
            ..header
        };
        let mut connection = self.connect(false)?;
        let tx = immediate(&mut connection)?;
        let active = self.state(&tx)?.active()?;
        let wrapping = self.wrapping_key(active)?;
        let wrapped = key.with_bytes(|key| {
            seal(
                &wrapping,
                &owner_binding(custody, active.bundle.wrapping_id),
                key,
            )
        })?;
        tx.execute(
            "INSERT INTO owner_key (key_id, owner_id, wrapped) VALUES (?1, ?2, ?3)",
            params![custody.key_id, custody.owner_id, wrapped],
        )?;
        tx.execute(
            "INSERT INTO owner_file (owner_id, key_id, witness, installed) VALUES (?1, ?2, ?3, 0)",
            params![
                custody.owner_id,
                custody.key_id,
                encode_witness(Some(witness), true)?
            ],
        )?;
        tx.commit()?;
        Ok(OwnerFile {
            header: custody,
            witness: Some(witness.clone()),
            installed: false,
            portable: true,
        })
    }

    /// Reserve the owner before creating its staged protected file.
    pub(crate) fn stage_owner(
        &self,
        header: ProtectedOwner,
        witness: Option<&ProtectedCopyWitness>,
    ) -> Result<(), KeyCustodyError> {
        if header.profile_id != self.profile {
            return Err(KeyCustodyError::ProfileMismatch);
        }
        let witness = encode_witness(witness, false)?;
        let mut connection = self.connect(false)?;
        let txn = immediate(&mut connection)?;
        txn.execute(
            "INSERT INTO owner_file (owner_id, key_id, witness, installed)
             SELECT owner_id, key_id, ?3, 0 FROM owner_key
             WHERE owner_id = ?1 AND key_id = ?2",
            params![header.owner_id, header.key_id, witness],
        )
        .and_then(|inserted| {
            if inserted == 1 {
                Ok(())
            } else {
                Err(rusqlite::Error::QueryReturnedNoRows)
            }
        })?;
        txn.commit()?;
        Ok(())
    }

    pub(crate) fn owner_file(&self, owner_id: Id) -> Result<Option<OwnerFile>, KeyCustodyError> {
        let connection = match self.connect(false) {
            Ok(connection) => connection,
            Err(KeyCustodyError::Unprovisioned) => return Ok(None),
            Err(error) => return Err(error),
        };
        Ok(connection
            .query_row(
                "SELECT key_id, witness, installed FROM owner_file WHERE owner_id = ?1",
                [owner_id],
                |row| {
                    let witness: Option<Vec<u8>> = row.get(1)?;
                    let witness = witness
                        .as_deref()
                        .map(serde_json::from_slice::<StoredWitness>)
                        .transpose()
                        .map_err(|error| {
                            rusqlite::Error::FromSqlConversionFailure(
                                1,
                                rusqlite::types::Type::Blob,
                                Box::new(error),
                            )
                        })?;
                    let portable = witness.as_ref().is_some_and(|record| record.portable);
                    Ok(OwnerFile {
                        header: ProtectedOwner {
                            profile_id: self.profile,
                            owner_id,
                            key_id: row.get(0)?,
                        },
                        witness: witness.map(|record| record.witness),
                        installed: row.get(2)?,
                        portable,
                    })
                },
            )
            .optional()?)
    }

    pub(crate) fn install_owner(
        &self,
        record: &OwnerFile,
        witness: &ProtectedCopyWitness,
    ) -> Result<(), KeyCustodyError> {
        let header = record.header;
        if header.profile_id != self.profile || header.owner_id != witness.owner_id {
            return Err(KeyCustodyError::ProfileMismatch);
        }
        let mut connection = self.connect(false)?;
        let txn = immediate(&mut connection)?;
        let witness = encode_witness(Some(witness), record.portable)?;
        let replaced = txn.execute(
            "UPDATE owner_file SET witness = ?3, installed = 1
             WHERE owner_id = ?1 AND key_id = ?2
               AND installed = 0 AND (witness IS NULL OR witness = ?3)",
            params![header.owner_id, header.key_id, witness],
        )?;
        if replaced != 1 {
            return Err(KeyCustodyError::InvalidCatalog);
        }
        txn.commit()?;
        Ok(())
    }
}

fn encode_witness(
    witness: Option<&ProtectedCopyWitness>,
    portable: bool,
) -> Result<Option<Vec<u8>>, KeyCustodyError> {
    witness
        .map(|witness| {
            if portable {
                serde_json::to_vec(&StoredWitness {
                    witness: witness.clone(),
                    portable: true,
                })
            } else {
                serde_json::to_vec(witness)
            }
        })
        .transpose()
        .map_err(|_| KeyCustodyError::InvalidCatalog)
}
