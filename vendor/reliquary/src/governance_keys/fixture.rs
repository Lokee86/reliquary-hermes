use super::*;
use std::{
    collections::BTreeMap,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
#[derive(Default)]
pub(crate) struct TestKeyStore {
    pub(super) keys: Mutex<BTreeMap<(Id, Id), SecretKey>>,
    pub(super) unavailable: AtomicBool,
    pub(super) reject_delete: AtomicBool,
}

impl WrappingKeyStore for TestKeyStore {
    fn load(&self, profile: Id, generation: Id) -> Result<Option<SecretKey>, MasterKeyError> {
        if self.unavailable.load(Ordering::SeqCst) {
            return Err(MasterKeyError::StoreUnavailable);
        }
        Ok(self
            .keys
            .lock()
            .unwrap()
            .get(&(profile, generation))
            .cloned())
    }

    fn install(&self, profile: Id, generation: Id, key: &SecretKey) -> Result<(), MasterKeyError> {
        use std::collections::btree_map::Entry;
        match self.keys.lock().unwrap().entry((profile, generation)) {
            Entry::Occupied(stored) if **stored.get() != **key => Err(MasterKeyError::Changed),
            Entry::Occupied(_) => Ok(()),
            Entry::Vacant(entry) => {
                entry.insert(key.clone());
                Ok(())
            }
        }
    }

    fn delete(&self, profile: Id, generation: Id) -> Result<(), MasterKeyError> {
        if self.reject_delete.load(Ordering::SeqCst) {
            return Err(MasterKeyError::StoreUnavailable);
        }
        self.keys.lock().unwrap().remove(&(profile, generation));
        Ok(())
    }
}
