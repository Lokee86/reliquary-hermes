use super::*;
use reliquary_container::{Container, ContainerError, ReliquaryScope};
use std::{fs, sync::atomic::Ordering};

fn scratch() -> tempfile::TempDir {
    fs::create_dir_all(".test-tmp").unwrap();
    tempfile::tempdir_in(".test-tmp").unwrap()
}

fn open_with_store(directory: &Path, profile: Id) -> (ProfileKeys, Arc<TestKeyStore>) {
    let store = Arc::new(TestKeyStore::default());
    (
        ProfileKeys::with_store(directory, profile, store.clone()).unwrap(),
        store,
    )
}

fn write_owner(path: &Path, owner: ProtectedOwner, key: &ProtectionKey) {
    let mut container =
        Container::create_protected_rel(path, ReliquaryScope::Unspecified, owner, key).unwrap();
    container.append(b"protected recovery fixture").unwrap();
    container.sync().unwrap();
}

fn verify_owner(path: &Path, owner: ProtectedOwner, keys: &ProfileKeys) {
    let key = keys.owner_key(owner).unwrap();
    let (container, _) = Container::prepare_protected_checkpoint_open(path, false, owner, &key)
        .unwrap()
        .finish(None)
        .unwrap();
    assert_eq!(container.protected_owner(), Some(owner));
    let frames = container.read_frames().unwrap();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].payload, b"protected recovery fixture");
}

#[test]
fn headless_provision_is_explicit_and_missing_active_key_stays_locked() {
    let root = scratch();
    let profile = [1; 16];
    let dormant = ProfileKeys::open(root.path(), profile).unwrap();
    assert!(!root.path().join(CATALOG_NAME).exists());
    assert!(matches!(
        dormant.allocate_owner_key([2; 16]),
        Err(KeyCustodyError::Unprovisioned)
    ));

    let (keys, store) = open_with_store(root.path(), profile);
    let secret = RecoverySecret::generate().unwrap();
    store.unavailable.store(true, Ordering::SeqCst);
    assert!(matches!(
        keys.provision(&secret),
        Err(KeyCustodyError::OsStore(MasterKeyError::StoreUnavailable))
    ));
    let reserved = keys
        .state(&keys.connect(false).unwrap())
        .unwrap()
        .pending
        .unwrap();
    assert!(matches!(
        keys.recovery_bundle(),
        Err(KeyCustodyError::Unprovisioned)
    ));
    store.unavailable.store(false, Ordering::SeqCst);
    let bundle = keys.provision(&secret).unwrap();
    assert_eq!(bundle.wrapping_id(), reserved);
    assert_eq!(keys.provision(&secret).unwrap().wrapping_id(), reserved);

    let (owner, _) = keys.allocate_owner_key([2; 16]).unwrap();
    store.delete(profile, bundle.wrapping_id()).unwrap();
    assert!(matches!(
        keys.owner_key(owner),
        Err(KeyCustodyError::WrappingKeyMissing)
    ));
    assert!(matches!(
        keys.provision(&secret),
        Err(KeyCustodyError::WrappingKeyMissing)
    ));
    assert!(store.keys.lock().unwrap().is_empty());
}

#[test]
fn catalog_rejects_substituted_key_ciphertext_and_profile() {
    let root = scratch();
    let profile = [1; 16];
    let (keys, _) = open_with_store(root.path(), profile);
    let recovery = RecoverySecret::generate().unwrap();
    keys.provision(&recovery).unwrap();
    let (owner_a, _) = keys.allocate_owner_key([2; 16]).unwrap();
    let (owner_b, _) = keys.allocate_owner_key([2; 16]).unwrap();
    let (other, _) = keys.allocate_owner_key([3; 16]).unwrap();
    let db = keys.connect(false).unwrap();
    let same_owner: Envelope = db
        .query_row(
            "SELECT wrapped FROM owner_key WHERE key_id = ?1",
            params![owner_b.key_id],
            |row| row.get(0),
        )
        .unwrap();
    db.execute(
        "UPDATE owner_key SET wrapped = ?1 WHERE key_id = ?2",
        params![same_owner, owner_a.key_id],
    )
    .unwrap();
    assert!(matches!(
        keys.owner_key(owner_a),
        Err(KeyCustodyError::Authentication)
    ));
    let elsewhere = ProtectedOwner {
        owner_id: other.owner_id,
        ..owner_b
    };
    assert!(matches!(
        keys.owner_key(elsewhere),
        Err(KeyCustodyError::OwnerKeyMissing)
    ));
    let another_profile = ProtectedOwner {
        profile_id: [9; 16],
        ..owner_b
    };
    assert!(matches!(
        keys.owner_key(another_profile),
        Err(KeyCustodyError::ProfileMismatch)
    ));
    let (foreign, _) = open_with_store(root.path(), [9; 16]);
    assert!(matches!(
        foreign.provision(&recovery),
        Err(KeyCustodyError::ProfileMismatch)
    ));
}

#[test]
fn rotation_and_create_only_backup_preserve_multiple_owner_key_versions() {
    let root = scratch();
    let profile = [1; 16];
    let (keys, store) = open_with_store(root.path(), profile);
    let secret = RecoverySecret::generate().unwrap();
    let original = keys.provision(&secret).unwrap();
    let (owner, key) = keys.allocate_owner_key([2; 16]).unwrap();
    let (new_version, new_key) = keys.allocate_owner_key(owner.owner_id).unwrap();
    let first = root.path().join("first.rel");
    let second = root.path().join("second.rel");
    write_owner(&first, owner, &key);
    write_owner(&second, new_version, &new_key);
    assert_ne!(new_version.key_id, owner.key_id);
    assert!(matches!(
        Container::prepare_protected_checkpoint_open(&second, false, new_version, &key),
        Err(ContainerError::ProtectionAuthentication)
    ));

    store.reject_delete.store(true, Ordering::SeqCst);
    let rotation = keys
        .rotate_wrapping_key(original.wrapping_id(), &secret)
        .unwrap();
    let active = rotation.recovery_bundle.wrapping_id();
    assert_ne!(active, original.wrapping_id());
    assert!(rotation.retirement_pending);
    assert_eq!(store.keys.lock().unwrap().len(), 2);
    verify_owner(&first, owner, &keys);
    verify_owner(&second, new_version, &keys);

    let restored_dir = root.path().join("restored");
    fs::create_dir(&restored_dir).unwrap();
    let snapshot = restored_dir.join(CATALOG_NAME);
    keys.backup_to(&snapshot).unwrap();
    let bytes = fs::read(&snapshot).unwrap();
    let wrapping = store.load(profile, active).unwrap().unwrap();
    assert!(!bytes.windows(KEY_LEN).any(|window| window == &*wrapping));
    assert!(!bytes.windows(KEY_LEN).any(|window| window == &*secret.0));
    assert!(keys.backup_to(&snapshot).is_err());
    assert_eq!(fs::read(&snapshot).unwrap(), bytes);

    store.reject_delete.store(false, Ordering::SeqCst);
    keys.retire_previous_wrapping_key().unwrap();
    assert_eq!(store.keys.lock().unwrap().len(), 1);
    assert!(matches!(
        keys.rotate_wrapping_key(original.wrapping_id(), &secret),
        Err(KeyCustodyError::GenerationChanged)
    ));

    let (restored, fresh_store) = open_with_store(&restored_dir, profile);
    assert!(matches!(
        restored.owner_key(owner),
        Err(KeyCustodyError::WrappingKeyMissing)
    ));
    let wrong_secret = RecoverySecret::generate().unwrap();
    assert!(matches!(
        restored.restore_wrapping_key(&wrong_secret),
        Err(KeyCustodyError::Authentication)
    ));
    assert!(fresh_store.keys.lock().unwrap().is_empty());
    let recovered = secret.with_hex(|encoded| RecoverySecret::from_hex(encoded).unwrap());
    restored.restore_wrapping_key(&recovered).unwrap();
    verify_owner(&first, owner, &restored);
    verify_owner(&second, new_version, &restored);
}

#[test]
fn rotation_rolls_back_all_wrapped_rows_when_a_tag_fails() {
    let root = scratch();
    let profile = [1; 16];
    let (keys, store) = open_with_store(root.path(), profile);
    let secret = RecoverySecret::generate().unwrap();
    let original = keys.provision(&secret).unwrap();
    let (first, _) = keys.allocate_owner_key([2; 16]).unwrap();
    let (second, _) = keys.allocate_owner_key([3; 16]).unwrap();
    let (earlier, later) = if first.key_id < second.key_id {
        (first, second)
    } else {
        (second, first)
    };
    let db = keys.connect(false).unwrap();
    let wrapped = |owner: ProtectedOwner| -> Envelope {
        db.query_row(
            "SELECT wrapped FROM owner_key WHERE key_id = ?1",
            params![owner.key_id],
            |row| row.get(0),
        )
        .unwrap()
    };
    let replace = |owner: ProtectedOwner, sealed: Envelope| {
        db.execute(
            "UPDATE owner_key SET wrapped = ?1 WHERE key_id = ?2",
            params![sealed, owner.key_id],
        )
        .unwrap();
    };
    let original_earlier = wrapped(earlier);
    let valid = wrapped(later);
    let mut bad = valid;
    bad[ENVELOPE_LEN - 1] ^= 1;
    replace(later, bad);

    assert!(matches!(
        keys.rotate_wrapping_key(original.wrapping_id(), &secret),
        Err(KeyCustodyError::Authentication)
    ));
    assert_eq!(
        keys.recovery_bundle().unwrap().wrapping_id(),
        original.wrapping_id()
    );
    assert_eq!(wrapped(earlier), original_earlier);
    assert!(keys.owner_key(earlier).is_ok());
    assert_eq!(store.keys.lock().unwrap().len(), 2);
    let pending = keys.state(&db).unwrap().pending.unwrap();

    replace(later, valid);
    let rotated = keys
        .rotate_wrapping_key(original.wrapping_id(), &secret)
        .unwrap();
    assert_eq!(rotated.recovery_bundle.wrapping_id(), pending);
    assert!(!rotated.retirement_pending);
    assert!(keys.owner_key(earlier).is_ok());
    assert!(keys.owner_key(later).is_ok());
    assert_eq!(store.keys.lock().unwrap().len(), 1);
}
