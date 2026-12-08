use super::*;
use crate::governance_keys::TestKeyStore;
use crate::{HostHandoffKey, Rel};
use reliquary_governance::{
    MemberId, MembershipSource, PhyOwnerId, ProfileConfig, VerifiedIdentity,
};
use std::sync::Arc;

const ISSUER: &str = "https://backup-fixture.test";
const SUBJECT: &str = "owner-policy-private-fixture";
const CONTENT: &str = "encrypted owner history fixture";

fn test_service(
    catalog: &PolicyCatalog,
    directory: &Path,
    store: Arc<TestKeyStore>,
) -> GovernedService {
    let keys = ProfileKeys::with_store(directory, catalog.profile().as_bytes(), store).unwrap();
    GovernedService::with_keys(
        directory.canonicalize().unwrap(),
        catalog.clone(),
        keys,
        HostHandoffKey::from_bytes([7; 32]),
    )
    .unwrap()
}

fn seed_memory(path: &Path, owner: OwnerId) {
    let gateway = Gateway::new();
    gateway
        .mount_owner_path(path, OwnerKind::Rel, true, Some(owner))
        .unwrap();
    let token = Uuid::new_v4().to_string();
    let (admission, _) = TrustedHostAdmission::new([HostCredentialBinding::new(
        "backup-fixture",
        &token,
        [OwnerGrant::ManageRel(owner)],
    )])
    .install(&gateway)
    .unwrap();
    admission
        .authenticate_request(&token)
        .unwrap()
        .workspace_management(owner)
        .unwrap()
        .create_memory(
            "Backup fixture".into(),
            CONTENT.into(),
            "fact".into(),
            "note".into(),
            1,
        )
        .unwrap();
}

#[test]
fn backup_is_encrypted_and_restore_requires_new_login_and_explicit_review() {
    fs::create_dir_all(".test-tmp").unwrap();
    let temp = tempfile::tempdir_in(".test-tmp").unwrap();
    let profile = ProfileId::new();
    let member = MemberId::new();
    let phy = PhyOwnerId::from_bytes([3; 16]);
    let owner_identity = VerifiedIdentity::from_verified_claims(ISSUER, SUBJECT);
    let identity = VerifiedIdentity::from_verified_claims(ISSUER, "member");
    let catalog = PolicyCatalog::create(
        temp.path().join(POLICY),
        ProfileConfig {
            id: profile,
            owner: MemberId::new(),
            owner_identity,
            trusted_issuers: [ISSUER.to_owned()].into(),
            teams_enabled: true,
        },
    )
    .unwrap();
    let recovery = catalog.trusted_recovery_actor().unwrap();
    let store = Arc::new(TestKeyStore::default());
    let source = test_service(&catalog, temp.path(), store);
    let secret = RecoverySecret::generate().unwrap();
    source.keys.provision(&secret).unwrap();
    let plain = source.directory.join("custody/plain.rel");
    let owner = Rel::create(&plain).unwrap().owner_id();
    let plain_owner = OwnerId::from_bytes([8; 16]);
    seed_memory(&plain, owner);
    catalog
        .apply(
            &recovery,
            &PolicyMutation {
                request_id: RequestId::new(),
                expected_revision: catalog.revision().unwrap(),
                changes: vec![
                    PolicyChange::AddMember {
                        member,
                        source: MembershipSource::Teams,
                        identity: identity.clone(),
                    },
                    PolicyChange::RegisterPhy { member, owner: phy },
                    PolicyChange::RegisterRel {
                        owner: RelOwnerId::from_bytes(owner.as_bytes()),
                    },
                    PolicyChange::RegisterRel {
                        owner: RelOwnerId::from_bytes(plain_owner.as_bytes()),
                    },
                ],
            },
        )
        .unwrap();
    assert_eq!(source.convert_rel_in_custody(&plain).unwrap(), owner);
    source.create_plain_rel(plain_owner).unwrap();
    source.mount_registered(plain_owner).unwrap();
    let original_context_key = source.private_context_key().unwrap();
    let old_session = catalog
        .resolve_teams_registered_identity(&identity)
        .unwrap();
    let backup = temp.path().join("backup");
    source.backup_profile(&backup).unwrap();
    assert!(source.gateway.record(plain_owner).unwrap().2);
    assert!(source.backup_profile(&backup).is_err());
    assert!(!backup.join("custody").exists());
    assert!(!backup.join(POLICY).exists());
    for file in [
        backup.join(SEALED_POLICY),
        backup_owner_path(&backup, owner),
    ] {
        let bytes = fs::read(file).unwrap();
        for absent in [CONTENT, SUBJECT] {
            assert!(
                !bytes
                    .windows(absent.len())
                    .any(|window| window == absent.as_bytes())
            );
        }
    }

    let restore_store = Arc::new(TestKeyStore::default());
    let open_keys =
        |path: &Path| ProfileKeys::with_store(path, profile.as_bytes(), restore_store.clone());
    let wrong_secret = RecoverySecret::generate().unwrap();
    let refused = temp.path().join("wrong-secret");
    assert!(restore(&backup, &refused, profile, &wrong_secret, open_keys).is_err());
    assert!(!refused.exists());

    let destination = temp.path().join("restored");
    restore(&backup, &destination, profile, &secret, open_keys).unwrap();
    assert!(restore(&backup, &destination, profile, &secret, open_keys).is_err());
    let recovered = PolicyCatalog::open(destination.join(POLICY), profile).unwrap();
    let service = test_service(&recovered, &destination, restore_store.clone());
    assert!(
        recovered
            .resolve_teams_registered_identity(&identity)
            .is_err()
    );
    assert!(recovered.resolve_registered_identity(&identity).is_err());
    let pending = service.restored_profile_policy().unwrap();
    assert!(pending.recovery_review_required);
    assert_eq!(pending.members[&member].phy, Some(phy));
    assert!(
        service
            .review_restored_profile(pending.revision.0 - 1)
            .is_err()
    );
    service.review_restored_profile(pending.revision.0).unwrap();
    assert!(recovered.session_revision(&old_session).is_err());
    assert_eq!(
        recovered
            .resolve_teams_registered_identity(&identity)
            .unwrap()
            .phy(),
        Some(phy)
    );

    let old_registration = source.keys.owner_file(owner.as_bytes()).unwrap().unwrap();
    let new_registration = service.keys.owner_file(owner.as_bytes()).unwrap().unwrap();
    let old_key = source.keys.owner_key(old_registration.header).unwrap();
    let new_key = service.keys.owner_key(new_registration.header).unwrap();
    let original = RelWriter::verify_protected_copy(
        source.owner_path(owner),
        old_registration.header,
        &old_key,
    )
    .unwrap();
    let restored = RelWriter::verify_protected_copy(
        service.owner_path(owner),
        new_registration.header,
        &new_key,
    )
    .unwrap();
    assert!(original == restored);
    assert_eq!(
        Rel::verify(service.owner_path(plain_owner))
            .unwrap()
            .owner_id,
        plain_owner,
    );
    assert_eq!(
        *service.private_context_key().unwrap(),
        *original_context_key
    );

    catalog
        .apply(
            &recovery,
            &PolicyMutation {
                request_id: RequestId::new(),
                expected_revision: catalog.revision().unwrap(),
                changes: vec![PolicyChange::WithdrawRel {
                    owner: RelOwnerId::from_bytes(owner.as_bytes()),
                }],
            },
        )
        .unwrap();
    let withdrawn = temp.path().join("withdrawn-owner");
    source.backup_profile(&withdrawn).unwrap();
    assert!(backup_owner_path(&withdrawn, owner).is_file());

    let copied_owner = backup_owner_path(&backup, owner);
    let mut bytes = fs::read(&copied_owner).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    fs::write(copied_owner, bytes).unwrap();
    let refused = temp.path().join("tampered-owner");
    assert!(restore(&backup, &refused, profile, &secret, open_keys).is_err());
    assert!(!refused.exists());
}

#[test]
fn sealed_policy_rejects_domain_swap_and_chunk_truncation() {
    fs::create_dir_all(".test-tmp").unwrap();
    let temp = tempfile::tempdir_in(".test-tmp").unwrap();
    let profile = ProfileId::new();
    let key = [0x42u8; 32];
    let source = temp.path().join("policy.bin");
    // Multi-chunk input (> 64 KiB) to test chunk boundary truncation.
    let payload: Vec<u8> = (0..(64 * 1024 + 512)).map(|i| (i % 251) as u8).collect();
    fs::write(&source, &payload).unwrap();

    let sealed = temp.path().join("policy.sealed");
    sealed_policy::seal(&source, &sealed, profile, b"policy", &key).unwrap();

    // Opening under the wrong domain purpose must fail.
    let wrong_domain = temp.path().join("wrong-domain.bin");
    assert!(sealed_policy::open(&sealed, &wrong_domain, profile, b"context-key", &key).is_err());

    // Truncating cleanly after the first 64 KiB chunk (5-byte header + 24 nonce + 64 KiB + 16 tag) must fail.
    let sealed_bytes = fs::read(&sealed).unwrap();
    let first_chunk_len = 5 + 24 + 64 * 1024 + 16;
    assert!(sealed_bytes.len() > first_chunk_len);
    let truncated = temp.path().join("truncated.sealed");
    fs::write(&truncated, &sealed_bytes[..first_chunk_len]).unwrap();
    let truncated_out = temp.path().join("truncated.bin");
    assert!(sealed_policy::open(&truncated, &truncated_out, profile, b"policy", &key).is_err());

    // Appending trailing bytes after the authenticated final chunk must fail.
    let mut extended_bytes = sealed_bytes.clone();
    extended_bytes.push(0);
    let extended = temp.path().join("extended.sealed");
    fs::write(&extended, &extended_bytes).unwrap();
    let extended_out = temp.path().join("extended.bin");
    assert!(sealed_policy::open(&extended, &extended_out, profile, b"policy", &key).is_err());

    // Authentic multi-chunk payload round-trips byte-for-byte.
    let restored = temp.path().join("restored.bin");
    sealed_policy::open(&sealed, &restored, profile, b"policy", &key).unwrap();
    assert_eq!(fs::read(&restored).unwrap(), payload);
}
