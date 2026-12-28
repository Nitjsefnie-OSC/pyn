//! The host-level commands, run as the real binary: no database refuses, and (with `PYN_DATABASE_URL`) they work on a scratch schema.

use std::io::Write;
use std::process::{Command, Output, Stdio};
use std::sync::Arc;

use chrono::Utc;
use pyn_core::{
    AccessService, AccessStore, AccountId, AccountKind, NewAccount, SecretKey, ServerSettings,
    SignupStage, SystemClock, TotpAlgorithm, UserId, WebhookStore, reveal_secret,
    two_factor::{FactorKind, FactorRecord, reveal_seed, seal_seed},
};
use pyn_postgres::PgMetadataStore;

fn pyn_server(args: &[&str], env: &[(&str, &str)], stdin: Option<&str>) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_pyn-server"));
    command
        .args(args)
        .env_remove("PYN_DATABASE_URL")
        .env("PYN_DATABASE_ALLOW_IN_MEMORY", "true")
        .env("PYN_DATA_ALLOW_IN_MEMORY", "true")
        .env_remove("PYN_SECRET_KEY")
        .env_remove("PYN_NEW_SECRET_KEY")
        .envs(env.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    let mut input = child.stdin.take().unwrap();
    input.write_all(stdin.unwrap_or("").as_bytes()).unwrap();
    drop(input);
    child.wait_with_output().unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn recovery_refuses_the_in_memory_store_with_a_clear_message() {
    let out = pyn_server(&["recover-admin", "alice"], &[], None);
    assert!(!out.status.success());
    assert!(text(&out.stderr).contains("PYN_DATABASE_URL is not set"));
    assert!(out.stdout.is_empty(), "no password is printed");
}

#[test]
fn rotation_refuses_the_in_memory_store_and_a_missing_new_key() {
    let out = pyn_server(&["rotate-secret-key"], &[], None);
    assert!(!out.status.success());
    assert!(text(&out.stderr).contains("PYN_NEW_SECRET_KEY is not set"));
    let out = pyn_server(
        &["rotate-secret-key"],
        &[("PYN_NEW_SECRET_KEY", &"ab".repeat(32))],
        None,
    );
    assert!(!out.status.success());
    assert!(text(&out.stderr).contains("PYN_DATABASE_URL is not set"));
}

#[test]
fn a_malformed_command_line_is_refused_before_anything_starts() {
    let out = pyn_server(&["recover-admin"], &[], None);
    assert!(!out.status.success());
    assert!(text(&out.stderr).contains("usage:"));
}

async fn scratch() -> (Arc<PgMetadataStore>, String) {
    let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
    let store = Arc::new(
        PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap(),
    );
    let schema = store.scratch_schema().unwrap().to_string();
    let joiner = if url.contains('?') { '&' } else { '?' };
    let scoped = format!("{url}{joiner}options=-csearch_path%3D{schema}");
    (store, scoped)
}

fn service(store: &Arc<PgMetadataStore>) -> AccessService {
    AccessService::new(
        store.clone(),
        Arc::new(SystemClock),
        Arc::new(pyn_core::MemoryLimitEvents::new()),
    )
}

async fn set_up(store: &PgMetadataStore) {
    let admin = NewAccount {
        id: AccountId::generate(AccountKind::User).unwrap(),
        user: UserId::new("root"),
        email: None,
        password_hash: "unused".into(),
        signup: SignupStage::Complete,
        created_at: Utc::now(),
    };
    let settings = ServerSettings {
        initialised_at: Utc::now(),
        server_name: None,
        public_url: None,
        registration: None,
        access_mode: pyn_core::AccessMode::Private,
        two_factor: None,
    };
    assert!(store.complete_setup(admin, settings).await.unwrap());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn recover_admin_creates_resets_and_audits_on_postgres() {
    let (store, url) = scratch().await;
    let env = [("PYN_DATABASE_URL", url.as_str())];

    let out = pyn_server(&["recover-admin", "alice"], &env, None);
    assert!(
        !out.status.success(),
        "not set up yet: {}",
        text(&out.stderr)
    );
    assert!(text(&out.stderr).contains("not set up"));

    set_up(&store).await;
    let out = pyn_server(&["recover-admin", "alice"], &env, None);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let generated = text(&out.stdout).trim().to_string();
    assert!(generated.len() >= 40, "a strong password is printed once");
    let svc = service(&store);
    svc.login("alice", &generated, None).await.unwrap();
    assert!(
        store
            .account(&UserId::new("alice"))
            .await
            .unwrap()
            .unwrap()
            .is_admin
    );

    let out = pyn_server(
        &["recover-admin", "alice", "--password-stdin"],
        &env,
        Some("my own long password\n"),
    );
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(out.stdout.is_empty());
    assert!(svc.login("alice", &generated, None).await.is_err());
    svc.login("alice", "my own long password", None)
        .await
        .unwrap();

    let root = store.account(&UserId::new("root")).await.unwrap().unwrap();
    assert!(root.is_admin);
    assert_eq!(store.active_admin_count().await.unwrap(), 2);

    let log = pyn_core::AuditStore::list(
        store.as_ref(),
        &pyn_core::AuditScope::Server,
        &pyn_core::AuditQuery {
            limit: 10,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(log.len(), 2);
    assert!(log.iter().all(|e| e.actor.as_str() == "@host-recovery"));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn revoke_all_sessions_ends_sign_ins_on_postgres() {
    let (store, url) = scratch().await;
    store
        .ensure_user(&UserId::new("alice"), Utc::now())
        .await
        .unwrap();

    let out = pyn_server(
        &["revoke-all-sessions", "--include-tokens"],
        &[("PYN_DATABASE_URL", &url)],
        None,
    );
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("ended 0 web session(s)"));
    assert!(store.device_generation().await.unwrap().is_some());
    let notices = store.notices_of(&UserId::new("alice")).await.unwrap();
    assert_eq!(notices.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn rotate_secret_key_reencrypts_every_secret_on_postgres() {
    let (store, url) = scratch().await;
    let (old, new) = ("01".repeat(32), "02".repeat(32));
    let (old_key, new_key) = (
        SecretKey::from_hex(&old).unwrap(),
        SecretKey::from_hex(&new).unwrap(),
    );
    let sub = store
        .create_subscription(
            pyn_core::NewSubscription {
                scope: pyn_core::WebhookScope::Server,
                name: "hook".into(),
                url: "https://example.test/h".into(),
                event_types: Vec::new(),
                enabled: true,
                created_by: UserId::new("root"),
            },
            Utc::now(),
        )
        .await
        .unwrap();
    let sealed = old_key.seal("whsec_abc").unwrap();
    store.add_secret(sub.id, sealed, Utc::now()).await.unwrap();
    let owner = UserId::new("alice");
    store.ensure_user(&owner, Utc::now()).await.unwrap();
    let sealed = seal_seed(&old_key, b"01234567890123456789").unwrap();
    let seal_scheme = sealed.scheme();
    let (secret, encrypted, key_id) = sealed.into_parts();
    store
        .create_factor(FactorRecord {
            id: "f1".into(),
            user: owner.clone(),
            kind: FactorKind::Totp,
            label: "phone".into(),
            secret,
            encrypted,
            key_id,
            seal_scheme,
            algorithm: TotpAlgorithm::CURRENT,
            created_at: Utc::now(),
            confirmed_at: Some(Utc::now()),
            last_step: None,
        })
        .await
        .unwrap();

    let out = pyn_server(
        &["rotate-secret-key"],
        &[
            ("PYN_DATABASE_URL", &url),
            ("PYN_SECRET_KEY", &"09".repeat(32)),
            ("PYN_NEW_SECRET_KEY", &new),
        ],
        None,
    );
    assert!(!out.status.success(), "the wrong current key is refused");
    let row = &store.list_active_secrets(sub.id).await.unwrap()[0];
    assert_eq!(reveal_secret(Some(&old_key), row).unwrap(), b"whsec_abc");
    let seed = &store.factors_of(&owner).await.unwrap()[0];
    assert_eq!(
        reveal_seed(Some(&old_key), seed).unwrap(),
        b"01234567890123456789"
    );

    let out = pyn_server(
        &["rotate-secret-key"],
        &[
            ("PYN_DATABASE_URL", &url),
            ("PYN_SECRET_KEY", &old),
            ("PYN_NEW_SECRET_KEY", &new),
        ],
        None,
    );
    assert!(out.status.success(), "{}", text(&out.stderr));
    let row = &store.list_active_secrets(sub.id).await.unwrap()[0];
    assert_eq!(reveal_secret(Some(&new_key), row).unwrap(), b"whsec_abc");
    let seed = &store.factors_of(&owner).await.unwrap()[0];
    assert_eq!(
        reveal_seed(Some(&new_key), seed).unwrap(),
        b"01234567890123456789"
    );
}

/// Starts the server on `url` until it listens, stops it and returns what it logged.
fn start_once(url: &str, key: Option<&str>) -> String {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("log");
    let file = std::fs::File::create(&log).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_pyn-server"));
    command
        .env_remove("PYN_SECRET_KEY")
        .env("PYN_ADDR", "127.0.0.1:0")
        .env("PYN_DATABASE_URL", url)
        .env("PYN_DATA_DIR", dir.path().join("data"))
        .env("PYN_WEBHOOK_WORKER", "false")
        .stdout(file.try_clone().unwrap())
        .stderr(file);
    if let Some(key) = key {
        command.env("PYN_SECRET_KEY", key);
    }
    let mut child = command.spawn().unwrap();
    let addr = pyn_testkit::server::bound_addr(&mut child, &log);
    child.kill().unwrap();
    child.wait().unwrap();
    let logged = std::fs::read_to_string(&log).unwrap();
    assert!(addr.is_some(), "{logged}");
    logged
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn start_up_encrypts_unencrypted_secrets_once_the_key_is_set() {
    let (store, url) = scratch().await;
    let sub = store
        .create_subscription(
            pyn_core::NewSubscription {
                scope: pyn_core::WebhookScope::Server,
                name: "hook".into(),
                url: "https://example.test/h".into(),
                event_types: Vec::new(),
                enabled: true,
                created_by: UserId::new("root"),
            },
            Utc::now(),
        )
        .await
        .unwrap();
    let plain = pyn_core::NewSecret::plaintext(b"whsec_abc".to_vec());
    store.add_secret(sub.id, plain, Utc::now()).await.unwrap();

    let logged = start_once(&url, None);
    assert!(
        logged.contains("secrets are stored unencrypted"),
        "{logged}"
    );
    assert!(!store.list_active_secrets(sub.id).await.unwrap()[0].encrypted);

    let key = "01".repeat(32);
    start_once(&url, Some(&key));
    let row = &store.list_active_secrets(sub.id).await.unwrap()[0];
    assert!(row.encrypted);
    let key = SecretKey::from_hex(&key).unwrap();
    assert_eq!(reveal_secret(Some(&key), row).unwrap(), b"whsec_abc");
}
