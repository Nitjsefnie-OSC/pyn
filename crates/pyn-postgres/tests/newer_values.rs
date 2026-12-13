//! A release started on a database where a newer one wrote values it does not know.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use pyn_core::{
    AccessMode, AccessService, AccessStore, AuditAction, AuditQuery, AuditScope, AuditStore,
    MemoryLimitEvents, NewAuditEvent, RegistrationMode, RepoId, ServiceScope, StoredAction,
    SystemClock, UserId, integrity::verify_audit,
};
use pyn_postgres::PgMetadataStore;

async fn store() -> Arc<PgMetadataStore> {
    let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
    let store = PgMetadataStore::connect_in_scratch_schema(&url).await;
    Arc::new(store.unwrap())
}

async fn run(store: &PgMetadataStore, statements: &[&'static str]) {
    for statement in statements {
        sqlx::query(*statement).execute(store.pool()).await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn unknown_server_settings_start_at_the_strictest_value_and_can_be_set_again() {
    let pg = store().await;
    run(
        &pg,
        &[
            "ALTER TABLE server_settings DROP CONSTRAINT server_settings_access_mode_check",
            "INSERT INTO server_settings (initialised_at, registration, access_mode) VALUES (now(), 'by_vote', 'members')",
        ],
    )
    .await;
    let events = Arc::new(MemoryLimitEvents::new());
    let access = AccessService::new(pg.clone(), Arc::new(SystemClock), events)
        .with_setup_token("0123456789abcdef0123456789abcdef")
        .unwrap();
    assert!(access.load_setup().await.unwrap());
    assert_eq!(access.access_mode(), AccessMode::Private);
    assert_eq!(access.registration_mode(), RegistrationMode::Closed);

    let old = pg.set_access_mode(AccessMode::Public).await.unwrap();
    assert_eq!(old, Some(AccessMode::Private));
    let old = pg.set_registration_mode(RegistrationMode::Open).await;
    assert_eq!(old.unwrap(), Some(Some(RegistrationMode::Closed)));
    let read = pg.server_settings().await.unwrap().unwrap();
    assert_eq!(
        (read.access_mode, read.registration),
        (AccessMode::Public, Some(RegistrationMode::Open))
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_service_credential_keeps_the_scopes_this_release_knows() {
    let pg = store().await;
    run(
        &pg,
        &["INSERT INTO service_credentials (id, name, secret_hash, scopes, created_by, created_at)
           VALUES ('0123456789ab', 'provisioner', 'x', ARRAY['manage_moons', 'manage_limits'], 'root', now())"],
    )
    .await;
    let all = pg.list_service_credentials().await.unwrap();
    let scopes: Vec<_> = all.iter().flat_map(|c| c.scopes.iter().copied()).collect();
    assert_eq!(scopes, [ServiceScope::ManageLimits]);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn an_unknown_audit_action_is_listed_as_stored_and_still_verifies() {
    let pg = store().await;
    let scope = AuditScope::Repo(RepoId::new("game"));
    let at: DateTime<Utc> = "2026-01-01T00:00:00Z".parse().unwrap();
    for _ in 0..2 {
        let event = NewAuditEvent {
            at,
            actor: UserId::new("alice"),
            acting_admin: None,
            action: AuditAction::Checkout,
            path: None,
            detail: String::new(),
            times: Default::default(),
        };
        pg.record(&scope, event).await.unwrap();
    }
    let query = AuditQuery {
        limit: 10,
        ..AuditQuery::default()
    };
    let mut newest = pg.list(&scope, &query).await.unwrap().remove(0);
    newest.action = StoredAction::Other("moon_landed".into());
    sqlx::query("UPDATE audit_events SET action = 'moon_landed', hash = $2 WHERE id = $1")
        .bind(newest.id)
        .bind(newest.expected_hash(&scope))
        .execute(pg.pool())
        .await
        .unwrap();

    let mut listed = pg.list(&scope, &query).await.unwrap();
    let shown: Vec<_> = listed.iter().map(|e| e.action.to_string()).collect();
    assert_eq!(shown, ["moon_landed", "checkout"]);
    let across = pg.list_across(std::slice::from_ref(&scope), &query).await;
    assert_eq!(across.unwrap().len(), 2);
    listed.reverse();
    assert_eq!(verify_audit(&scope, &listed), []);
}
