use std::sync::Arc;

use chrono::{TimeZone, Utc};
use pyn_core::memory::MemoryAccessStore;
use pyn_core::{
    AccessService, AccessStore, Credential, Identity, ManualClock, Permission, PynError, RepoId,
    Role, SshKeyRecord, UserId, ssh,
};
use ssh_key::public::RsaPublicKey;
use ssh_key::{Mpint, PublicKey};

const ED1: &str = include_str!("fixtures/keys/ed1.pub");
const ED2: &str = include_str!("fixtures/keys/ed2.pub");
const EC: &str = include_str!("fixtures/keys/ec.pub");
const RSA2048: &str = include_str!("fixtures/keys/rsa2048.pub");
const RSA1024: &str = include_str!("fixtures/keys/rsa1024.pub");
const RSA8192: &str = include_str!("fixtures/keys/rsa8192.pub");
const DSA: &str = include_str!("fixtures/keys/dsa.pub");
const FINGERPRINTS: &str = include_str!("fixtures/keys/fingerprints.txt");

fn fingerprint_from_ssh_keygen(name: &str) -> &'static str {
    FINGERPRINTS
        .lines()
        .find_map(|l| l.strip_prefix(name)?.strip_prefix(' '))
        .expect("fixture")
}

#[test]
fn fingerprints_match_what_ssh_keygen_prints() {
    for (name, key) in [
        ("ed1", ED1),
        ("ed2", ED2),
        ("ec", EC),
        ("rsa2048", RSA2048),
        ("rsa8192", RSA8192),
    ] {
        let parsed = ssh::parse(key).unwrap();
        assert_eq!(
            parsed.fingerprint,
            fingerprint_from_ssh_keygen(name),
            "{name}"
        );
    }
}

#[test]
fn keys_are_normalised_without_their_comment() {
    let parsed = ssh::parse(ED1).unwrap();
    assert_eq!(
        (parsed.algorithm.as_str(), parsed.comment.as_str()),
        ("ssh-ed25519", "alice@laptop")
    );
    assert!(
        parsed.public_key.starts_with("ssh-ed25519 AAAA")
            && !parsed.public_key.contains("alice@laptop")
    );
    assert_eq!(
        ssh::parse(&format!("  {}  \n", ED1.trim())).unwrap(),
        parsed,
        "whitespace does not matter"
    );
    assert_eq!(
        ssh::parse(&parsed.public_key).unwrap().fingerprint,
        parsed.fingerprint
    );
}

#[test]
fn weak_unknown_and_malformed_keys_are_refused() {
    for (why, key) in [("dsa", DSA), ("small rsa", RSA1024)] {
        let err = ssh::parse(key).unwrap_err();
        assert!(matches!(err, PynError::InvalidRequest(_)), "{why}: {err}");
    }
    for junk in [
        "",
        "not a key",
        "ssh-ed25519",
        "ssh-ed25519 AAAA",
        "ssh-ed25519 !!!notbase64!!!",
    ] {
        assert!(ssh::parse(junk).is_err(), "{junk:?} should be refused");
    }
    assert!(
        ssh::parse("-----BEGIN OPENSSH PRIVATE KEY-----\nabc\n-----END OPENSSH PRIVATE KEY-----")
            .is_err()
    );
}

// A public key with a modulus of exactly `bits` bits; registration needs no private half.
fn rsa_of(bits: usize) -> String {
    let mut n = vec![0xff; bits.div_ceil(8)];
    n[0] >>= n.len() * 8 - bits;
    let e = Mpint::from_bytes(&[1, 0, 1]).unwrap();
    let key = RsaPublicKey::new(e, Mpint::from_bytes(&n).unwrap()).unwrap();
    PublicKey::from(key).to_openssh().unwrap()
}

fn rsa_with(n: &[u8], e: &[u8]) -> String {
    let key =
        RsaPublicKey::new(Mpint::from_bytes(e).unwrap(), Mpint::from_bytes(n).unwrap()).unwrap();
    PublicKey::from(key).to_openssh().unwrap()
}

#[test]
fn rsa_floor_counts_exact_bits_and_unusable_keys_are_refused() {
    ssh::parse(&rsa_of(2048)).unwrap();
    for bits in [2041, 2047] {
        let err = ssh::parse(&rsa_of(bits)).unwrap_err();
        assert!(
            matches!(&err, PynError::InvalidRequest(why) if why.contains(&format!("this one is {bits}"))),
            "{bits}: {err}"
        );
    }
    let mut even = vec![0xff; 256];
    even[255] = 0xfe;
    let err = ssh::parse(&rsa_with(&even, &[1, 0, 1])).unwrap_err();
    assert!(
        matches!(&err, PynError::InvalidRequest(why) if why.contains("odd")),
        "{err}"
    );
    let err = ssh::parse(&rsa_with(&[0xff; 256], &[2, 0, 0, 0, 0, 1])).unwrap_err();
    assert!(
        matches!(&err, PynError::InvalidRequest(why) if why.contains("exponent")),
        "{err}"
    );
}

#[test]
fn an_ed25519_key_that_is_no_curve_point_is_refused() {
    use ssh_key::public::{Ed25519PublicKey, KeyData};
    let refused = (2u8..64).filter(|y| {
        let mut point = [0u8; 32];
        point[0] = *y;
        let key = PublicKey::from(KeyData::Ed25519(Ed25519PublicKey(point)));
        ssh::parse(&key.to_openssh().unwrap()).is_err()
    });
    assert!(refused.count() > 0, "about half of all values are no point");
}

#[test]
fn an_ecdsa_key_or_security_key_that_is_no_curve_point_is_refused() {
    use ssh_key::public::{EcdsaPublicKey, KeyData, SkEcdsaSha2NistP256};
    let mut sec1 = vec![4u8];
    sec1.extend([1u8; 64]);
    let ecdsa = EcdsaPublicKey::from_sec1_bytes(&sec1).unwrap();
    let EcdsaPublicKey::NistP256(point) = ecdsa else {
        panic!("a 65 byte point is P-256");
    };
    for (what, data) in [
        ("ecdsa", KeyData::Ecdsa(ecdsa)),
        (
            "security key",
            KeyData::SkEcdsaSha2NistP256(SkEcdsaSha2NistP256::new(point, "ssh:")),
        ),
    ] {
        let text = PublicKey::from(data).to_openssh().unwrap();
        let err = ssh::parse(&text).unwrap_err();
        assert!(
            matches!(&err, PynError::InvalidRequest(why) if why.contains("valid point")),
            "{what}: {err}"
        );
    }
    ssh::parse(EC).unwrap();
}

#[test]
fn rsa_keys_larger_than_8192_bits_are_refused() {
    ssh::parse(&rsa_of(8192)).unwrap();
    for bits in [8193, 16384] {
        let err = ssh::parse(&rsa_of(bits)).unwrap_err();
        assert!(
            matches!(&err, PynError::InvalidRequest(why) if why.contains("at most 8192 bits")),
            "{bits}: {err}"
        );
    }
}

#[tokio::test]
async fn a_larger_key_registered_earlier_can_still_be_listed_and_removed() {
    let (w, _root, alice) = world().await;
    let user = UserId::new("alice");
    let record = SshKeyRecord {
        id: "old".into(),
        user: user.clone(),
        title: "big".into(),
        algorithm: "ssh-rsa".into(),
        public_key: rsa_of(16384),
        fingerprint: "SHA256:old".into(),
        created_at: Utc.with_ymd_and_hms(2026, 10, 1, 0, 0, 0).unwrap(),
        last_used_at: None,
    };
    assert!(w.store.add_ssh_key(record.clone()).await.unwrap());
    assert_eq!(w.svc.list_ssh_keys(&alice, &user).await.unwrap(), [record]);
    w.svc.delete_ssh_key(&alice, &user, "old").await.unwrap();
    assert!(w.svc.list_ssh_keys(&alice, &user).await.unwrap().is_empty());
}

struct World {
    svc: AccessService,
    store: Arc<MemoryAccessStore>,
    repo: RepoId,
}

fn session(name: &str) -> Identity {
    Identity {
        user: UserId::new(name),
        credential: Credential::Session,
    }
}

async fn world() -> (World, Identity, Identity) {
    let clock = Arc::new(ManualClock::new(
        Utc.with_ymd_and_hms(2026, 10, 8, 9, 0, 0).unwrap(),
    ));
    let store = Arc::new(MemoryAccessStore::new());
    let w = World {
        store: store.clone(),
        svc: AccessService::new(store, clock, Arc::new(pyn_core::MemoryLimitEvents::new())),
        repo: RepoId::new("game"),
    };
    w.svc.admin_for_tests(&UserId::new("root")).await.unwrap();
    w.svc
        .add_creator(&w.repo, &UserId::new("root"))
        .await
        .unwrap();
    w.svc
        .add_user(
            &session("root"),
            &w.repo,
            "alice",
            "a long password",
            Role::Writer,
        )
        .await
        .unwrap();
    (w, session("root"), session("alice"))
}

#[tokio::test]
async fn a_person_links_keys_to_their_own_account() {
    let (w, _root, alice) = world().await;
    let key = w.svc.add_ssh_key(&alice, None, ED1).await.unwrap();
    assert_eq!(
        (key.title.as_str(), key.algorithm.as_str()),
        ("alice@laptop", "ssh-ed25519"),
        "title comes from the comment"
    );
    let named = w
        .svc
        .add_ssh_key(&alice, Some("  work machine "), EC)
        .await
        .unwrap();
    assert_eq!(named.title, "work machine");

    let keys = w
        .svc
        .list_ssh_keys(&alice, &UserId::new("alice"))
        .await
        .unwrap();
    assert_eq!(keys.len(), 2);
    w.svc
        .delete_ssh_key(&alice, &UserId::new("alice"), &key.id)
        .await
        .unwrap();
    assert_eq!(
        w.svc
            .list_ssh_keys(&alice, &UserId::new("alice"))
            .await
            .unwrap()
            .len(),
        1
    );
    let err = w
        .svc
        .delete_ssh_key(&alice, &UserId::new("alice"), &key.id)
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::KeyNotFound(_)), "{err}");
}

#[tokio::test]
async fn a_key_belongs_to_one_account_only() {
    let (w, root, alice) = world().await;
    w.svc.add_ssh_key(&alice, None, ED1).await.unwrap();
    let err = w.svc.add_ssh_key(&root, None, ED1).await.unwrap_err();
    assert!(matches!(err, PynError::KeyInUse), "another account: {err}");
    let err = w.svc.add_ssh_key(&alice, None, ED1).await.unwrap_err();
    assert!(matches!(err, PynError::KeyInUse), "the same account: {err}");
    w.svc.add_ssh_key(&root, None, ED2).await.unwrap();
}

#[tokio::test]
async fn other_peoples_keys_are_only_for_administrators() {
    let (w, root, alice) = world().await;
    let key = w.svc.add_ssh_key(&alice, None, ED1).await.unwrap();
    let err = w.svc.list_ssh_keys(&root, &UserId::new("alice")).await;
    assert!(err.is_ok(), "an administrator may look");
    let bob = w
        .svc
        .add_user(&root, &w.repo, "bob", "another long password", Role::Reader)
        .await
        .unwrap();
    let bob = session(bob.as_str());
    assert!(matches!(
        w.svc.list_ssh_keys(&bob, &UserId::new("alice")).await,
        Err(PynError::ServerAdminRequired)
    ));
    assert!(matches!(
        w.svc
            .delete_ssh_key(&bob, &UserId::new("alice"), &key.id)
            .await,
        Err(PynError::ServerAdminRequired)
    ));
    w.svc
        .delete_ssh_key(&root, &UserId::new("alice"), &key.id)
        .await
        .unwrap();
}

#[tokio::test]
async fn repository_managers_never_reach_account_keys() {
    let (w, root, alice) = world().await;
    let key = w.svc.add_ssh_key(&alice, None, ED1).await.unwrap();
    let bob = w
        .svc
        .add_user(&root, &w.repo, "bob", "another long password", Role::Admin)
        .await
        .unwrap();
    let bob = session(bob.as_str());
    let a = UserId::new("alice");
    assert!(matches!(
        w.svc.list_ssh_keys(&bob, &a).await,
        Err(PynError::ServerAdminRequired)
    ));
    assert!(matches!(
        w.svc.delete_ssh_key(&bob, &a, &key.id).await,
        Err(PynError::ServerAdminRequired)
    ));
    assert_eq!(w.svc.list_ssh_keys(&alice, &a).await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_key_authenticates_as_its_owner_with_their_current_role() {
    let (w, root, alice) = world().await;
    w.svc.add_ssh_key(&alice, None, ED1).await.unwrap();
    let fp = ssh::parse(ED1).unwrap().fingerprint;

    let who = w.svc.authenticate_ssh_key(&w.repo, &fp).await.unwrap();
    assert_eq!(who.user, UserId::new("alice"));
    assert!(who.has(Permission::Checkin) && !who.has(Permission::Restore));

    let root = w.svc.principal_in(&w.repo, &root).await.unwrap();
    w.svc
        .set_user_role(&root, &w.repo, &UserId::new("alice"), Role::Reader)
        .await
        .unwrap();
    assert!(
        !w.svc
            .authenticate_ssh_key(&w.repo, &fp)
            .await
            .unwrap()
            .has(Permission::Checkin),
        "the role is looked up each time"
    );

    let err = w
        .svc
        .authenticate_ssh_key(&w.repo, &ssh::parse(ED2).unwrap().fingerprint)
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::Unauthenticated(_)), "{err}");
}
