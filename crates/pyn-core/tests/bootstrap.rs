//! Declarative bootstrap on the in-memory store: setup from configuration and service credentials.

use std::collections::BTreeSet;
use std::sync::Arc;

use chrono::{Duration, TimeZone, Utc};
use pyn_core::memory::{MemoryAccessStore, MemoryAuditStore};
use pyn_core::{
    AccessConfig, AccessService, AccessStore, AuditAction, AuditQuery, AuditScope, AuditStore,
    BOOTSTRAP_ACTOR, Bootstrap, BootstrapAdministrator, BootstrapCredential, BootstrapServer,
    ManualClock, PynError, RegistrationMode, Sensitive, ServiceScope, UserId,
};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const PASSWORD: &str = "correct horse battery";
const SECRET: &str =
    "pyns_0123456789ab_00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";
const OTHER: &str =
    "pyns_ba9876543210_ffeeddccbbaa99887766554433221100ffeeddccbbaa99887766554433221100";

struct World {
    svc: Arc<AccessService>,
    store: Arc<MemoryAccessStore>,
    audit: Arc<MemoryAuditStore>,
    clock: Arc<ManualClock>,
}

fn copy_over(store: &Arc<MemoryAccessStore>, audit: &Arc<MemoryAuditStore>) -> World {
    let clock = Arc::new(ManualClock::new(
        Utc.with_ymd_and_hms(2026, 10, 8, 9, 0, 0).unwrap(),
    ));
    let svc = Arc::new(
        AccessService::new(
            store.clone(),
            clock.clone(),
            Arc::new(pyn_core::MemoryLimitEvents::new()),
        )
        .with_config(AccessConfig {
            registration: RegistrationMode::Closed,
            ..AccessConfig::default()
        })
        .with_audit(audit.clone())
        .with_setup_token(TOKEN)
        .unwrap(),
    );
    World {
        svc,
        store: store.clone(),
        audit: audit.clone(),
        clock,
    }
}

fn world() -> World {
    copy_over(
        &Arc::new(MemoryAccessStore::new()),
        &Arc::new(MemoryAuditStore::new()),
    )
}

fn credential(name: &str, secret: &str) -> BootstrapCredential {
    BootstrapCredential {
        name: name.into(),
        secret: Sensitive::new(secret),
        scopes: BTreeSet::from([ServiceScope::ManageAccounts]),
        expires_at: None,
        allowed_sources: Vec::new(),
        rate_limit_per_minute: None,
    }
}

fn plan(credentials: Vec<BootstrapCredential>) -> Bootstrap {
    Bootstrap {
        credentials,
        ..Bootstrap::default()
    }
}

fn with_admin(mut plan: Bootstrap) -> Bootstrap {
    plan.administrator = Some(BootstrapAdministrator::with_password(
        "root",
        Some("Root@Example.org".into()),
        Sensitive::new(PASSWORD),
    ));
    plan
}

async fn log(w: &World) -> Vec<(String, AuditAction, String)> {
    let query = AuditQuery {
        limit: 100,
        ..Default::default()
    };
    let mut events = w.audit.list(&AuditScope::Server, &query).await.unwrap();
    events.reverse();
    events
        .into_iter()
        .map(|e| (e.actor.to_string(), e.action.known().unwrap(), e.detail))
        .collect()
}

#[tokio::test]
async fn a_credential_is_created_hashed_authenticates_and_is_audited() {
    let w = world();
    let report = w
        .svc
        .apply_bootstrap(&plan(vec![credential("provisioner", SECRET)]))
        .await
        .unwrap();
    assert_eq!(report.created, ["provisioner"]);

    let who = w.svc.identify(SECRET).await.unwrap();
    assert_eq!(who.user, UserId::new("@service:provisioner"));
    let stored = w.store.list_service_credentials().await.unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].created_by, UserId::new(BOOTSTRAP_ACTOR));
    assert!(!stored[0].secret_hash.contains("00112233"));

    let events = log(&w).await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].0, BOOTSTRAP_ACTOR);
    assert_eq!(events[0].1, AuditAction::ServiceCredentialBootstrapped);
    assert!(events[0].2.contains("provisioner") && !events[0].2.contains("00112233"));
}

#[tokio::test]
async fn applying_again_changes_nothing_and_records_nothing() {
    let w = world();
    let p = plan(vec![credential("provisioner", SECRET)]);
    w.svc.apply_bootstrap(&p).await.unwrap();
    let again = w.svc.apply_bootstrap(&p).await.unwrap();
    assert_eq!(again.present, ["provisioner"]);
    assert!(again.created.is_empty());
    assert_eq!(w.store.list_service_credentials().await.unwrap().len(), 1);
    assert_eq!(log(&w).await.len(), 1);
}

#[tokio::test]
async fn a_name_under_a_different_secret_is_refused_without_naming_a_secret() {
    let w = world();
    w.svc
        .apply_bootstrap(&plan(vec![credential("provisioner", SECRET)]))
        .await
        .unwrap();
    let err = w
        .svc
        .apply_bootstrap(&plan(vec![credential("provisioner", OTHER)]))
        .await
        .unwrap_err();
    let text = err.to_string();
    assert!(text.contains("provisioner"), "{text}");
    assert!(
        !text.contains("ba9876543210") && !text.contains("ffeeddcc"),
        "{text}"
    );
    assert!(w.svc.identify(OTHER).await.is_err());
    assert!(w.svc.identify(SECRET).await.is_ok());
}

#[tokio::test]
async fn a_revoked_credential_counts_and_is_not_brought_back() {
    let w = world();
    w.svc
        .apply_bootstrap(&plan(vec![credential("provisioner", SECRET)]))
        .await
        .unwrap();
    w.store
        .revoke_service_credential("provisioner", w.clock_now())
        .await
        .unwrap();
    let report = w
        .svc
        .apply_bootstrap(&plan(vec![credential("provisioner", SECRET)]))
        .await
        .unwrap();
    assert_eq!(report.revoked, ["provisioner"]);
    assert!(w.svc.identify(SECRET).await.is_err());
}

impl World {
    fn clock_now(&self) -> chrono::DateTime<Utc> {
        use pyn_core::Clock;
        self.clock.now()
    }
}

#[tokio::test]
async fn removing_an_entry_does_not_revoke_the_credential() {
    let w = world();
    w.svc
        .apply_bootstrap(&plan(vec![credential("provisioner", SECRET)]))
        .await
        .unwrap();
    w.svc.apply_bootstrap(&plan(vec![])).await.unwrap();
    assert!(w.svc.identify(SECRET).await.is_ok());
}

#[tokio::test]
async fn weak_and_misshapen_secrets_are_refused_before_anything_is_written() {
    let w = world();
    let repeated = format!("pyns_0123456789ab_{}", "a".repeat(64));
    let few = format!("pyns_0123456789ab_{}", "ab".repeat(32));
    for bad in [
        "short",
        "pyns_0123456789ab_abc",
        repeated.as_str(),
        few.as_str(),
    ] {
        let p = plan(vec![credential("good", SECRET), credential("bad", bad)]);
        let err = w.svc.apply_bootstrap(&p).await.unwrap_err();
        assert!(matches!(err, PynError::InvalidRequest(_)), "{err}");
        assert!(!err.to_string().contains(bad), "{err}");
    }
    assert!(w.store.list_service_credentials().await.unwrap().is_empty());
}

#[tokio::test]
async fn names_scopes_limits_and_duplicates_are_validated() {
    let w = world();
    let mut bad_name = credential("Not Valid", SECRET);
    bad_name.name = "Not Valid".into();
    let mut no_scopes = credential("a", SECRET);
    no_scopes.scopes.clear();
    let mut zero_rate = credential("a", SECRET);
    zero_rate.rate_limit_per_minute = Some(0);
    let mut bad_source = credential("a", SECRET);
    bad_source.allowed_sources = vec!["not-an-address".into()];
    let cases = [
        plan(vec![bad_name]),
        plan(vec![no_scopes]),
        plan(vec![zero_rate]),
        plan(vec![bad_source]),
        plan(vec![credential("a", SECRET), credential("a", OTHER)]),
        plan(vec![credential("a", SECRET), credential("b", SECRET)]),
    ];
    for p in cases {
        assert!(w.svc.apply_bootstrap(&p).await.is_err());
    }
    assert!(w.store.list_service_credentials().await.unwrap().is_empty());
}

#[tokio::test]
async fn restrictions_are_stored_and_a_past_expiry_is_refused() {
    let w = world();
    let mut c = credential("restricted", SECRET);
    c.expires_at = Some(w.clock_now() + Duration::days(30));
    c.allowed_sources = vec!["10.0.0.0/8".into()];
    c.rate_limit_per_minute = Some(60);
    w.svc.apply_bootstrap(&plan(vec![c.clone()])).await.unwrap();
    let stored = &w.store.list_service_credentials().await.unwrap()[0];
    assert_eq!(stored.expires_at, c.expires_at);
    assert_eq!(stored.allowed_sources, ["10.0.0.0/8"]);
    assert_eq!(stored.rate_limit_per_minute, Some(60));

    let mut past = credential("late", OTHER);
    past.expires_at = Some(w.clock_now() - Duration::days(1));
    assert!(w.svc.apply_bootstrap(&plan(vec![past])).await.is_err());

    // Once created, an entry whose expiry passed since is still just present.
    w.clock.advance(Duration::days(60));
    let report = w.svc.apply_bootstrap(&plan(vec![c])).await.unwrap();
    assert_eq!(report.present, ["restricted"]);
}

#[tokio::test]
async fn setup_runs_from_the_file_without_the_token_and_only_once() {
    let w = world();
    assert!(!w.svc.is_initialised().await.unwrap());
    let mut p = with_admin(plan(vec![credential("provisioner", SECRET)]));
    p.server = BootstrapServer {
        name: Some("Studio".into()),
        public_url: Some("https://pyn.example/".into()),
        registration: Some("invite".into()),
        access: None,
    };
    let report = w.svc.apply_bootstrap(&p).await.unwrap();
    assert_eq!(report.administrator, Some(UserId::new("root")));

    assert!(w.svc.is_initialised().await.unwrap());
    assert!(!w.svc.setup_token_pending());
    let status = w.svc.setup_status().await.unwrap();
    assert_eq!(status.server_name.as_deref(), Some("Studio"));
    assert_eq!(status.public_url, "https://pyn.example");
    assert_eq!(status.registration, RegistrationMode::InviteOnly);
    let account = w
        .store
        .account(&UserId::new("root"))
        .await
        .unwrap()
        .unwrap();
    assert!(account.is_admin);
    assert!(w.svc.login("root", PASSWORD, None).await.is_ok());

    let events = log(&w).await;
    let setup = events
        .iter()
        .find(|e| e.1 == AuditAction::ServerSetupCompleted)
        .unwrap();
    assert_eq!(setup.0, BOOTSTRAP_ACTOR);
    assert!(!setup.2.contains(PASSWORD));

    // A later start, with a different password and name, changes nothing.
    let mut again = with_admin(plan(vec![credential("provisioner", SECRET)]));
    again.administrator.as_mut().unwrap().username = "someone".into();
    let report = w.svc.apply_bootstrap(&again).await.unwrap();
    assert_eq!(report.administrator, None);
    assert!(
        w.store
            .account(&UserId::new("someone"))
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn server_settings_without_an_administrator_are_refused() {
    let w = world();
    let mut p = plan(vec![]);
    p.server.public_url = Some("https://pyn.example".into());
    assert!(w.svc.apply_bootstrap(&p).await.is_err());
    let mut weak = with_admin(plan(vec![]));
    weak.administrator.as_mut().unwrap().password = Arc::new(|| Ok(Sensitive::new("short")));
    assert!(w.svc.apply_bootstrap(&weak).await.is_err());
    assert!(!w.svc.is_initialised().await.unwrap());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn copies_racing_on_a_store_create_each_thing_once() {
    for round in 0..40 {
        let store = Arc::new(MemoryAccessStore::new());
        let audit = Arc::new(MemoryAuditStore::new());
        let copies: Vec<World> = (0..4).map(|_| copy_over(&store, &audit)).collect();
        let p = Arc::new(with_admin(plan(vec![
            credential("a", SECRET),
            credential("b", OTHER),
        ])));
        let gate = Arc::new(tokio::sync::Barrier::new(copies.len()));
        let tasks: Vec<_> = copies
            .iter()
            .map(|c| {
                let (svc, p, gate) = (c.svc.clone(), p.clone(), gate.clone());
                tokio::spawn(async move {
                    gate.wait().await;
                    svc.apply_bootstrap(&p).await
                })
            })
            .collect();
        let mut created: Vec<String> = Vec::new();
        let mut admins = 0;
        for task in tasks {
            let report = task.await.unwrap().unwrap();
            created.extend(report.created);
            admins += usize::from(report.administrator.is_some());
        }
        created.sort();
        assert_eq!(created, ["a", "b"], "round {round}");
        assert_eq!(admins, 1, "round {round}");
        assert_eq!(store.list_service_credentials().await.unwrap().len(), 2);
        let events = log(&copies[0]).await;
        let count = |a| events.iter().filter(|e| e.1 == a).count();
        assert_eq!(count(AuditAction::ServiceCredentialBootstrapped), 2);
        assert_eq!(count(AuditAction::ServerSetupCompleted), 1);
    }
}

#[tokio::test]
async fn debug_output_redacts_every_secret() {
    let p = with_admin(plan(vec![credential("provisioner", SECRET)]));
    let shown = format!("{p:?}");
    assert!(
        !shown.contains("00112233") && !shown.contains(PASSWORD),
        "{shown}"
    );
    assert!(shown.contains("provisioner") && shown.contains("[redacted]"));
}

fn failing_admin(plan: &mut Bootstrap) {
    plan.administrator = Some(BootstrapAdministrator {
        username: "root".into(),
        email: None,
        password: Arc::new(
            || Err("[administrator]: cannot read password_file pw: NotFound".into()),
        ),
    });
}

#[tokio::test]
async fn a_set_up_server_ignores_an_administrator_that_cannot_be_resolved_or_is_invalid() {
    let w = world();
    w.svc
        .apply_bootstrap(&with_admin(plan(vec![])))
        .await
        .unwrap();
    assert!(w.svc.is_initialised().await.unwrap());

    let mut p = plan(vec![credential("provisioner", SECRET)]);
    failing_admin(&mut p);
    p.server.registration = Some("nonsense".into());
    p.server.public_url = Some("ftp://nope".into());
    p.administrator.as_mut().unwrap().username = "Not.Valid".into();
    let report = w.svc.apply_bootstrap(&p).await.unwrap();
    assert_eq!(report.administrator, None);
    assert_eq!(report.created, ["provisioner"]);
}

#[tokio::test]
async fn setup_that_is_needed_names_the_field_that_cannot_be_resolved() {
    let w = world();
    let mut p = plan(vec![]);
    failing_admin(&mut p);
    let err = w.svc.apply_bootstrap(&p).await.unwrap_err().to_string();
    assert!(err.contains("password_file"), "{err}");
    assert!(!w.svc.is_initialised().await.unwrap());

    let mut bad = with_admin(plan(vec![]));
    bad.server.registration = Some("nonsense".into());
    let err = w.svc.apply_bootstrap(&bad).await.unwrap_err().to_string();
    assert!(err.contains("registration"), "{err}");
    assert!(!w.svc.is_initialised().await.unwrap());
}

#[tokio::test]
async fn the_setup_entries_can_be_checked_without_the_password() {
    let mut p = plan(vec![]);
    failing_admin(&mut p);
    assert!(p.check_setup_entries().is_ok());
    p.administrator.as_mut().unwrap().username = "Not.Valid".into();
    assert!(p.check_setup_entries().is_err());
    let mut q = with_admin(plan(vec![]));
    q.server.access = Some("everyone".into());
    assert!(
        q.check_setup_entries()
            .unwrap_err()
            .to_string()
            .contains("access")
    );
}

#[tokio::test]
async fn an_existing_credential_with_other_settings_is_reported_as_differing() {
    let w = world();
    let mut c = credential("provisioner", SECRET);
    c.allowed_sources = vec!["10.0.0.0/8".into()];
    w.svc.apply_bootstrap(&plan(vec![c.clone()])).await.unwrap();
    let report = w.svc.apply_bootstrap(&plan(vec![c.clone()])).await.unwrap();
    assert_eq!(report.present, ["provisioner"]);
    assert!(report.differing.is_empty());

    let mut changed = c;
    changed.scopes = BTreeSet::from([ServiceScope::ManageLimits]);
    changed.expires_at = Some(w.clock_now() + Duration::days(9));
    changed.allowed_sources = vec!["192.168.0.0/16".into()];
    changed.rate_limit_per_minute = Some(5);
    let report = w.svc.apply_bootstrap(&plan(vec![changed])).await.unwrap();
    assert!(report.present.is_empty());
    assert_eq!(
        report.differing,
        [(
            "provisioner".to_string(),
            vec![
                "scopes",
                "expires_at",
                "allowed_sources",
                "rate_limit_per_minute"
            ]
        )]
    );
    let stored = &w.store.list_service_credentials().await.unwrap()[0];
    assert_eq!(stored.allowed_sources, ["10.0.0.0/8"]);
}

#[tokio::test]
async fn a_revoked_credential_is_reported_as_revoked_not_present() {
    let w = world();
    let p = plan(vec![credential("provisioner", SECRET)]);
    w.svc.apply_bootstrap(&p).await.unwrap();
    w.store
        .revoke_service_credential("provisioner", w.clock_now())
        .await
        .unwrap();
    let report = w.svc.apply_bootstrap(&p).await.unwrap();
    assert_eq!(report.revoked, ["provisioner"]);
    assert!(report.present.is_empty() && report.differing.is_empty());
}

#[tokio::test]
async fn degenerate_secrets_are_refused_whatever_their_case_and_real_ones_pass() {
    let w = world();
    let patterns = [
        "0123456789abcdef".repeat(4),
        "aAbBcCdD".repeat(8),
        "AbAbAbAb".repeat(8),
        "0".repeat(64),
        format!(
            "{}{}",
            "0123456789abcdef".repeat(2),
            "0123456789abcdef".repeat(2).to_uppercase()
        ),
    ];
    for body in patterns {
        let bad = format!("pyns_0123456789ab_{body}");
        assert!(
            w.svc
                .apply_bootstrap(&plan(vec![credential("x", &bad)]))
                .await
                .is_err(),
            "{body}"
        );
    }
    for i in 0..300 {
        let (_, full, _) = pyn_core::access::service_credential::generate().unwrap();
        let p = plan(vec![credential(&format!("real-{i}"), &full)]);
        assert!(p.validate().is_ok(), "a random secret was refused");
    }
}
