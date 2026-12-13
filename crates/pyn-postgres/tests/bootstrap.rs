//! Declarative bootstrap over the Postgres access store: idempotent, race-safe and refusing a changed secret.

use std::collections::BTreeSet;
use std::sync::Arc;

use pyn_core::{
    AccessService, AuditAction, AuditQuery, AuditScope, AuditStore, BOOTSTRAP_ACTOR, Bootstrap,
    BootstrapAdministrator, BootstrapCredential, Sensitive, ServiceScope, SystemClock, UserId,
};
use pyn_postgres::PgMetadataStore;

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const SECRET: &str =
    "pyns_0123456789ab_00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";
const OTHER: &str =
    "pyns_ba9876543210_ffeeddccbbaa99887766554433221100ffeeddccbbaa99887766554433221100";

async fn store() -> Arc<PgMetadataStore> {
    let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
    Arc::new(
        PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap(),
    )
}

fn copy_over(pg: &Arc<PgMetadataStore>) -> Arc<AccessService> {
    Arc::new(
        AccessService::new(
            pg.clone(),
            Arc::new(SystemClock),
            Arc::new(pyn_core::MemoryLimitEvents::new()),
        )
        .with_audit(pg.clone())
        .with_setup_token(TOKEN)
        .unwrap(),
    )
}

fn plan(secret: &str) -> Bootstrap {
    Bootstrap {
        administrator: Some(BootstrapAdministrator::with_password(
            "root",
            None,
            Sensitive::new("correct horse battery"),
        )),
        server: Default::default(),
        credentials: vec![BootstrapCredential {
            name: "provisioner".into(),
            secret: Sensitive::new(secret),
            scopes: BTreeSet::from([ServiceScope::ManageAccounts]),
            expires_at: None,
            allowed_sources: Vec::new(),
            rate_limit_per_minute: Some(120),
        }],
    }
}

async fn bootstrap_events(pg: &Arc<PgMetadataStore>) -> Vec<AuditAction> {
    let query = AuditQuery {
        limit: 100,
        ..Default::default()
    };
    pg.list(&AuditScope::Server, &query)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.actor.to_string() == BOOTSTRAP_ACTOR)
        .map(|e| e.action.known().unwrap())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn copies_starting_at_once_create_each_thing_once() {
    let pg = store().await;
    let plan = Arc::new(plan(SECRET));
    let copies: Vec<_> = (0..6).map(|_| copy_over(&pg)).collect();
    let tasks: Vec<_> = copies
        .iter()
        .map(|svc| {
            let (svc, plan) = (svc.clone(), plan.clone());
            tokio::spawn(async move { svc.apply_bootstrap(&plan).await })
        })
        .collect();
    let mut created = 0;
    let mut admins = 0;
    for task in tasks {
        let report = task.await.unwrap().unwrap();
        created += report.created.len();
        admins += usize::from(report.administrator.is_some());
    }
    assert_eq!((created, admins), (1, 1));

    let stored = pyn_core::AccessStore::list_service_credentials(pg.as_ref())
        .await
        .unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].created_by, UserId::new(BOOTSTRAP_ACTOR));
    assert_eq!(stored[0].rate_limit_per_minute, Some(120));
    assert!(copies[0].identify(SECRET).await.is_ok());

    let events = bootstrap_events(&pg).await;
    assert_eq!(
        events
            .iter()
            .filter(|a| **a == AuditAction::ServiceCredentialBootstrapped)
            .count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .filter(|a| **a == AuditAction::ServerSetupCompleted)
            .count(),
        1
    );

    // A restart is a no-op.
    let restart = copy_over(&pg).apply_bootstrap(&plan).await.unwrap();
    assert_eq!(restart.present, ["provisioner"]);
    assert_eq!(restart.administrator, None);
    assert_eq!(bootstrap_events(&pg).await.len(), events.len());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_changed_secret_under_an_existing_name_is_refused() {
    let pg = store().await;
    copy_over(&pg).apply_bootstrap(&plan(SECRET)).await.unwrap();
    let err = copy_over(&pg)
        .apply_bootstrap(&plan(OTHER))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("provisioner"), "{err}");
    assert!(
        !err.contains("ba9876543210") && !err.contains("ffeeddcc"),
        "{err}"
    );
    let svc = copy_over(&pg);
    assert!(svc.identify(OTHER).await.is_err());
    assert!(svc.identify(SECRET).await.is_ok());
}

fn random_secret() -> String {
    pyn_core::access::service_credential::generate().unwrap().1
}

fn named(name: &str, secret: &str) -> Bootstrap {
    let mut p = plan(secret);
    p.administrator = None;
    p.credentials[0].name = name.into();
    p
}

async fn race(
    pg: &Arc<PgMetadataStore>,
    plans: Vec<Bootstrap>,
) -> Vec<Result<pyn_core::BootstrapReport, pyn_core::PynError>> {
    let gate = Arc::new(tokio::sync::Barrier::new(plans.len()));
    let tasks: Vec<_> = plans
        .into_iter()
        .map(|p| {
            let (svc, gate) = (copy_over(pg), gate.clone());
            tokio::spawn(async move {
                gate.wait().await;
                svc.apply_bootstrap(&p).await
            })
        })
        .collect();
    let mut out = Vec::new();
    for t in tasks {
        out.push(t.await.unwrap());
    }
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs PYN_DATABASE_URL"]
async fn the_same_name_racing_between_the_check_and_the_insert_creates_it_once() {
    let pg = store().await;
    for round in 0..15 {
        let name = format!("race-{round}");
        let secret = random_secret();
        let results = race(&pg, (0..6).map(|_| named(&name, &secret)).collect()).await;
        let created: usize = results
            .iter()
            .map(|r| r.as_ref().unwrap().created.len())
            .sum();
        assert_eq!(created, 1, "round {round}");
    }
    let all = pyn_core::AccessStore::list_service_credentials(pg.as_ref())
        .await
        .unwrap();
    assert_eq!(all.len(), 15);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs PYN_DATABASE_URL"]
async fn two_names_racing_with_one_secret_leave_one_credential_and_a_clear_error() {
    let pg = store().await;
    for round in 0..15 {
        let secret = random_secret();
        let results = race(
            &pg,
            vec![
                named(&format!("left-{round}"), &secret),
                named(&format!("right-{round}"), &secret),
            ],
        )
        .await;
        let wins = results.iter().filter(|r| r.is_ok()).count();
        assert_eq!(wins, 1, "round {round}");
        let err = results
            .iter()
            .find_map(|r| r.as_ref().err())
            .unwrap()
            .to_string();
        assert!(err.contains("already used by another credential"), "{err}");
        assert!(!err.contains(&secret));
    }
    let all = pyn_core::AccessStore::list_service_credentials(pg.as_ref())
        .await
        .unwrap();
    assert_eq!(all.len(), 15);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_set_up_server_starts_without_the_administrator_password() {
    let pg = store().await;
    copy_over(&pg).apply_bootstrap(&plan(SECRET)).await.unwrap();
    let mut later = plan(SECRET);
    later.administrator = Some(BootstrapAdministrator {
        username: "root".into(),
        email: None,
        password: Arc::new(|| Err("[administrator]: cannot read password_file pw".into())),
    });
    later.server.registration = Some("nonsense".into());
    let report = copy_over(&pg).apply_bootstrap(&later).await.unwrap();
    assert_eq!(report.administrator, None);
    assert_eq!(report.present, ["provisioner"]);
}
