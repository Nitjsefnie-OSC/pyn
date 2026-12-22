//! Resetting a forgotten password by email (#1681): one single-use, short-lived link to a verified address.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::{Duration, TimeZone, Utc};
use pyn_core::memory::{MemoryAccessStore, MemoryAuditStore};
use pyn_core::{
    AccessConfig, AccessService, AuditAction, AuditQuery, Credential, Identity, ManualClock,
    MemoryEmailSender, NullEmailSender, PynError, Registration, RegistrationMode, UserId,
};

const PASSWORD: &str = "correct horse battery";
const NEW_PASSWORD: &str = "a brand new passphrase";

struct World {
    svc: AccessService,
    clock: Arc<ManualClock>,
    mail: Arc<MemoryEmailSender>,
}

fn world_with(config: impl FnOnce(&mut AccessConfig)) -> World {
    let clock = Arc::new(ManualClock::new(
        Utc.with_ymd_and_hms(2026, 10, 8, 9, 0, 0).unwrap(),
    ));
    let mail = Arc::new(MemoryEmailSender::new());
    let mut cfg = AccessConfig {
        registration: RegistrationMode::Open,
        public_url: "https://pyn.example/".into(),
        ..AccessConfig::default()
    };
    config(&mut cfg);
    let svc = AccessService::new(
        Arc::new(MemoryAccessStore::new()),
        clock.clone(),
        Arc::new(pyn_core::MemoryLimitEvents::new()),
    )
    .with_config(cfg)
    .with_email(mail.clone())
    .with_audit(Arc::new(MemoryAuditStore::new()));
    World { svc, clock, mail }
}

fn world() -> World {
    world_with(|_| {})
}

fn token_in(body: &str, page: &str) -> String {
    let (_, rest) = body.split_once(&format!("{page}?token=")).expect("a link");
    rest.split_whitespace().next().unwrap().to_string()
}

fn last_reset_token(w: &World) -> String {
    token_in(
        &w.mail.sent().last().expect("a message").body,
        "reset-password",
    )
}

/// An active account with a verified address.
async fn account(w: &World, name: &str, email: &str) {
    let mut request = Registration::new(name, PASSWORD);
    request.email = Some(email);
    w.svc.register(request).await.unwrap();
    let token = token_in(&w.mail.sent().last().unwrap().body, "verify-email");
    w.svc.verify_email(&token).await.unwrap();
}

#[tokio::test]
async fn a_reset_link_sets_a_new_password_once_and_ends_every_sign_in() {
    let w = world();
    account(&w, "alice", "alice@example.com").await;
    let (_, old_token) = w.svc.login("alice", PASSWORD, None).await.unwrap();
    let (_, cookie) = w.svc.start_session("alice", PASSWORD, None).await.unwrap();
    let before = w.mail.sent().len();

    w.svc.request_password_reset("alice", None).await.unwrap();
    let sent = w.mail.sent();
    assert_eq!(sent.len(), before + 1);
    assert_eq!(sent.last().unwrap().to, "alice@example.com");
    let token = last_reset_token(&w);

    w.svc
        .reset_password(&token, NEW_PASSWORD, None)
        .await
        .unwrap();
    assert!(w.svc.login("alice", NEW_PASSWORD, None).await.is_ok());
    assert!(w.svc.login("alice", PASSWORD, None).await.is_err());
    assert!(w.svc.identify(&old_token).await.is_err());
    assert!(w.svc.authenticate_session(&cookie).await.is_err());

    let again = w
        .svc
        .reset_password(&token, "yet another passphrase", None)
        .await
        .unwrap_err();
    assert_eq!(again.code(), "invalid_password_reset");

    let root = Identity {
        user: UserId::new("root"),
        credential: Credential::Session,
    };
    w.svc.admin_for_tests(&root.user).await.unwrap();
    let log = w
        .svc
        .server_audit(
            &root,
            &AuditQuery {
                limit: 50,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let actions: Vec<_> = log.iter().map(|e| e.action.known().unwrap()).collect();
    assert!(actions.contains(&AuditAction::PasswordResetRequested));
    assert!(actions.contains(&AuditAction::PasswordReset));
}

#[tokio::test]
async fn an_address_names_the_account_too() {
    let w = world();
    account(&w, "alice", "alice@example.com").await;
    w.svc
        .request_password_reset("Alice@Example.com", None)
        .await
        .unwrap();
    assert_eq!(w.mail.sent().last().unwrap().to, "alice@example.com");
}

#[tokio::test]
async fn nothing_is_sent_and_nothing_differs_for_accounts_that_cannot_reset() {
    let w = world();
    account(&w, "alice", "alice@example.com").await;
    // Registered with an address that never got verified.
    w.svc
        .register(Registration {
            email: Some("bob@example.com"),
            ..Registration::new("bob", PASSWORD)
        })
        .await
        .unwrap();
    let root = Identity {
        user: UserId::new("root"),
        credential: Credential::Session,
    };
    w.svc.admin_for_tests(&root.user).await.unwrap();
    w.svc
        .disable_account(&root, &UserId::new("alice"), None)
        .await
        .unwrap();
    let before = w.mail.sent().len();
    for who in [
        "alice",
        "bob",
        "bob@example.com",
        "nobody",
        "nobody@example.com",
        "@",
        "",
    ] {
        w.svc.request_password_reset(who, None).await.unwrap();
    }
    assert_eq!(w.mail.sent().len(), before);
}

#[tokio::test]
async fn a_link_expires_and_a_newer_one_replaces_it() {
    let w = world();
    account(&w, "alice", "alice@example.com").await;
    w.svc.request_password_reset("alice", None).await.unwrap();
    let first = last_reset_token(&w);
    w.svc.request_password_reset("alice", None).await.unwrap();
    let second = last_reset_token(&w);
    assert_ne!(first, second);
    assert_eq!(
        w.svc
            .reset_password(&first, NEW_PASSWORD, None)
            .await
            .unwrap_err()
            .code(),
        "invalid_password_reset"
    );
    w.clock.advance(Duration::minutes(31));
    assert_eq!(
        w.svc
            .reset_password(&second, NEW_PASSWORD, None)
            .await
            .unwrap_err()
            .code(),
        "invalid_password_reset"
    );
    assert!(w.svc.login("alice", PASSWORD, None).await.is_ok());
}

#[tokio::test]
async fn a_password_that_breaks_the_rules_keeps_the_link_usable() {
    let w = world();
    account(&w, "alice", "alice@example.com").await;
    w.svc.request_password_reset("alice", None).await.unwrap();
    let token = last_reset_token(&w);
    let err = w
        .svc
        .reset_password(&token, "short", None)
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::InvalidRequest(_)), "{err}");
    w.svc
        .reset_password(&token, NEW_PASSWORD, None)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_link_dies_with_its_address() {
    let w = world();
    account(&w, "alice", "alice@example.com").await;
    w.svc.request_password_reset("alice", None).await.unwrap();
    let token = last_reset_token(&w);
    let who = Identity {
        user: UserId::new("alice"),
        credential: Credential::Session,
    };
    w.svc.add_email(&who, "alice2@example.com").await.unwrap();
    let verify = token_in(&w.mail.sent().last().unwrap().body, "verify-email");
    w.svc.verify_email(&verify).await.unwrap();
    w.svc.remove_email(&who, "alice@example.com").await.unwrap();
    assert_eq!(
        w.svc
            .reset_password(&token, NEW_PASSWORD, None)
            .await
            .unwrap_err()
            .code(),
        "invalid_password_reset"
    );
}

#[tokio::test]
async fn asking_is_rate_limited_per_name_whether_or_not_it_exists() {
    let w = world();
    account(&w, "alice", "alice@example.com").await;
    let limit = AccessConfig::default().limits.sign_in_per_account;
    for name in ["alice", "nobody"] {
        for _ in 0..limit {
            w.svc.request_password_reset(name, None).await.unwrap();
        }
        let err = w.svc.request_password_reset(name, None).await.unwrap_err();
        assert_eq!(err.code(), "too_many_attempts", "{name}");
    }
    let by_client = world();
    let cap = AccessConfig::default().limits.sign_in_per_client;
    for i in 0..cap {
        by_client
            .svc
            .request_password_reset(&format!("user{i}"), Some("203.0.113.9"))
            .await
            .unwrap();
    }
    let err = by_client
        .svc
        .request_password_reset("another", Some("203.0.113.9"))
        .await
        .unwrap_err();
    assert_eq!(err.code(), "too_many_attempts");
}

#[tokio::test]
async fn it_is_off_when_switched_off_or_when_no_mail_is_sent() {
    let off = world_with(|c| c.password_reset = false);
    assert!(!off.svc.password_reset_available());
    assert_eq!(
        off.svc
            .request_password_reset("alice", None)
            .await
            .unwrap_err()
            .code(),
        "password_reset_off"
    );
    assert_eq!(
        off.svc
            .reset_password("x", NEW_PASSWORD, None)
            .await
            .unwrap_err()
            .code(),
        "password_reset_off"
    );
    let silent = AccessService::new(
        Arc::new(MemoryAccessStore::new()),
        Arc::new(ManualClock::new(Utc::now())),
        Arc::new(pyn_core::MemoryLimitEvents::new()),
    )
    .with_email(Arc::new(NullEmailSender));
    assert!(!silent.password_reset_available());
}

#[tokio::test]
async fn the_link_goes_to_the_address_that_was_typed() {
    let w = world();
    account(&w, "alice", "alice@example.com").await;
    let who = Identity {
        user: UserId::new("alice"),
        credential: Credential::Session,
    };
    w.svc.add_email(&who, "second@example.com").await.unwrap();
    let verify = token_in(&w.mail.sent().last().unwrap().body, "verify-email");
    w.svc.verify_email(&verify).await.unwrap();

    w.svc
        .request_password_reset("second@example.com", None)
        .await
        .unwrap();
    assert_eq!(w.mail.sent().last().unwrap().to, "second@example.com");
    w.svc.request_password_reset("alice", None).await.unwrap();
    assert_eq!(w.mail.sent().last().unwrap().to, "alice@example.com");
}

/// A mailer and a password worker that can be made to fail after the account is set up.
struct Switches {
    mail_down: AtomicBool,
    busy: AtomicBool,
    mail: MemoryEmailSender,
}

#[async_trait::async_trait]
impl pyn_core::EmailSender for Switches {
    async fn send(&self, message: pyn_core::EmailMessage) -> pyn_core::Result<()> {
        if self.mail_down.load(Ordering::SeqCst) {
            return Err(PynError::InvalidRequest("down".into()));
        }
        self.mail.send(message).await
    }
}

#[async_trait::async_trait]
impl pyn_core::PasswordWorker for Switches {
    async fn hash(&self, password: &str) -> pyn_core::Result<String> {
        if self.busy.load(Ordering::SeqCst) {
            return Err(PynError::ServerBusy);
        }
        pyn_core::InlinePasswords.hash(password).await
    }

    async fn verify(&self, password: &str, hash: &str) -> pyn_core::Result<bool> {
        pyn_core::InlinePasswords.verify(password, hash).await
    }
}

async fn switched() -> (AccessService, Arc<Switches>, Arc<MemoryAuditStore>) {
    let switches = Arc::new(Switches {
        mail_down: AtomicBool::new(false),
        busy: AtomicBool::new(false),
        mail: MemoryEmailSender::new(),
    });
    let audit = Arc::new(MemoryAuditStore::new());
    let svc = AccessService::new(
        Arc::new(MemoryAccessStore::new()),
        Arc::new(ManualClock::new(
            Utc.with_ymd_and_hms(2026, 10, 8, 9, 0, 0).unwrap(),
        )),
        Arc::new(pyn_core::MemoryLimitEvents::new()),
    )
    .with_config(AccessConfig {
        registration: RegistrationMode::Open,
        public_url: "https://pyn.example".into(),
        ..AccessConfig::default()
    })
    .with_email(switches.clone())
    .with_passwords(switches.clone())
    .with_audit(audit.clone());
    let mut request = Registration::new("alice", PASSWORD);
    request.email = Some("alice@example.com");
    svc.register(request).await.unwrap();
    let verify = token_in(&switches.mail.sent().last().unwrap().body, "verify-email");
    svc.verify_email(&verify).await.unwrap();
    (svc, switches, audit)
}

#[tokio::test]
async fn the_audit_entry_says_when_the_link_could_not_be_sent() {
    let (svc, switches, _) = switched().await;
    switches.mail_down.store(true, Ordering::SeqCst);
    svc.request_password_reset("alice", None).await.unwrap();
    let root = Identity {
        user: UserId::new("root"),
        credential: Credential::Session,
    };
    svc.admin_for_tests(&root.user).await.unwrap();
    let query = AuditQuery {
        limit: 50,
        ..Default::default()
    };
    let log = svc.server_audit(&root, &query).await.unwrap();
    let entry = log
        .iter()
        .find(|e| e.action.known() == Some(AuditAction::PasswordResetRequested))
        .unwrap();
    assert!(entry.detail.to_string().contains("could not be sent"));
}

#[tokio::test]
async fn a_busy_server_does_not_burn_the_link() {
    let (svc, switches, _) = switched().await;
    svc.request_password_reset("alice", None).await.unwrap();
    let token = token_in(&switches.mail.sent().last().unwrap().body, "reset-password");
    switches.busy.store(true, Ordering::SeqCst);
    let err = svc
        .reset_password(&token, NEW_PASSWORD, None)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "server_busy");
    switches.busy.store(false, Ordering::SeqCst);
    svc.reset_password(&token, NEW_PASSWORD, None)
        .await
        .unwrap();
}

#[tokio::test]
async fn every_way_of_setting_a_password_drops_an_open_link() {
    let alice = Identity {
        user: UserId::new("alice"),
        credential: Credential::Session,
    };
    for how in 0..3 {
        let (svc, switches, _) = switched().await;
        svc.request_password_reset("alice", None).await.unwrap();
        let token = token_in(&switches.mail.sent().last().unwrap().body, "reset-password");
        match how {
            0 => {
                svc.change_password(&alice, Some(PASSWORD), "another good passphrase", None)
                    .await
                    .unwrap();
            }
            1 => svc
                .set_password_for_operator(&alice.user, "another good passphrase")
                .await
                .unwrap(),
            _ => {
                svc.recover_admin("alice", "another good passphrase")
                    .await
                    .unwrap();
            }
        }
        let err = svc
            .reset_password(&token, NEW_PASSWORD, None)
            .await
            .unwrap_err();
        assert_eq!(err.code(), "invalid_password_reset", "path {how}");
    }
}
