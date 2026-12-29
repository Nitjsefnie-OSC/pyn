//! `/metrics`: a listener of its own, the documented names, and labels that never carry who or what was asked for.

use std::fs::File;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::{TimeZone, Utc};
use http_body_util::BodyExt;
use pyn_core::memory::{
    MemoryAccessStore, MemoryAuditStore, MemoryMetadataStore, MemoryObjectStore, MemoryWebhookStore,
};
use pyn_core::{
    AccessConfig, AccessService, AccessStore, ChunkedBackend, ManualClock, MappedBackend,
    ObjectBackend, RepoPath, Repositories, Rules, UserId, WebhookStore,
};
use pyn_server::auth::BearerAuth;
use pyn_server::metrics::{MeteredAudit, MeteredStore, Metrics, Sources, instrument};
use pyn_server::shutdown::Drain;
use pyn_server::{AppState, lock_stream_api, router};
use pyn_testkit::server::bound_addr;
use tower::ServiceExt;

use crate::failing_webhooks::FailingWebhooks;

async fn get(app: &Router, uri: &str) -> (StatusCode, String) {
    let request = Request::get(uri).body(Body::empty()).unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&body).into_owned())
}

#[track_caller]
fn has(text: &str, line: &str) {
    assert!(text.lines().any(|l| l == line), "no `{line}` in:\n{text}");
}

#[tokio::test]
async fn requests_locks_objects_and_jobs_are_counted_without_names() {
    let t0 = Utc.with_ymd_and_hms(2030, 1, 1, 12, 0, 0).unwrap();
    let clock = Arc::new(ManualClock::new(t0));
    let metrics = Arc::new(Metrics::default());
    let users = Arc::new(MemoryAccessStore::new());
    let audit = Arc::new(MeteredAudit::new(
        Arc::new(MemoryAuditStore::new()),
        metrics.clone(),
    ));
    let counted = metrics.clone();
    let objects: Arc<dyn ObjectBackend> = Arc::new(ChunkedBackend::new(Arc::new(
        MappedBackend::new(Arc::new(MemoryObjectStore::new()), move |inner| {
            Arc::new(MeteredStore::new(inner, counted.clone()))
        }),
    )));
    let hooks = Arc::new(MemoryWebhookStore::new());
    let access = Arc::new(
        AccessService::new(
            users.clone(),
            clock.clone(),
            Arc::new(pyn_core::MemoryLimitEvents::new()),
        )
        .with_config(AccessConfig::default())
        .with_audit(audit.clone()),
    );
    let repos = Arc::new(Repositories::new(
        Arc::new(MemoryMetadataStore::new()),
        objects.clone(),
        audit,
        access.clone(),
        clock.clone(),
        Rules::empty(),
    ));
    let owner = UserId::new("secretowner");
    users.ensure_user(&owner, t0).await.unwrap();
    let identity = pyn_core::Identity {
        user: owner.clone(),
        credential: pyn_core::Credential::Session,
    };
    repos
        .create(&identity, &owner, "secretrepo", None, None)
        .await
        .unwrap();
    let service = repos
        .open("secretowner", "secretrepo")
        .await
        .unwrap()
        .service;
    let path = RepoPath::try_from("Content/secretfile.umap".to_string()).unwrap();
    service.checkout(&path, &owner, None).await.unwrap();
    service.release(&path, &owner).await.unwrap();
    service.checkout(&path, &owner, None).await.unwrap();
    clock.advance(chrono::Duration::minutes(1));
    service.renew(&[], &owner).await.unwrap();
    service.upload_blob(b"content".to_vec()).await.unwrap();

    let state = app_state(repos.clone(), objects, access);
    let api = instrument(router(state.clone()), metrics.clone());
    for uri in [
        "/v1/repos/secretowner/secretrepo",
        "/nowhere/secretowner",
        "/healthz",
        "/readyz",
    ] {
        get(&api, uri).await;
    }
    assert_eq!(get(&api, "/metrics").await.0, StatusCode::NOT_FOUND);

    let drain = Drain::default();
    clock.advance(chrono::Duration::days(30));
    let sweep = lock_stream_api::spawn_sweep(
        repos,
        Duration::from_millis(5),
        drain.clone(),
        metrics.clone(),
    );
    let scrape = pyn_server::metrics::router(
        metrics,
        Sources {
            state,
            database: None,
            webhooks: hooks.clone(),
        },
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    let text = loop {
        let (status, text) = get(&scrape, "/metrics").await;
        assert_eq!(status, StatusCode::OK);
        if text.contains("pyn_job_last_success_timestamp_seconds{job=\"lock_expiry\"}") {
            break text;
        }
        assert!(Instant::now() < deadline, "the sweep never ran:\n{text}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    drain.start();
    sweep.await.unwrap();

    for line in [
        "pyn_http_requests_total{method=\"GET\",route=\"/v1/repos/{owner}/{name}\",status=\"404\"} 1",
        "pyn_http_requests_total{method=\"GET\",route=\"unmatched\",status=\"404\"} 2",
        "pyn_lock_operations_total{operation=\"acquire\"} 2",
        "pyn_lock_operations_total{operation=\"renew\"} 1",
        "pyn_lock_operations_total{operation=\"release\"} 1",
        "pyn_lock_operations_total{operation=\"force_release\"} 0",
        "pyn_lock_operations_total{operation=\"expire\"} 1",
        "pyn_ready{check=\"metadata_store\"} 1",
        "pyn_ready{check=\"object_store\"} 1",
        "pyn_draining 0",
        "pyn_certificate_state{state=\"unchecked\"} 1",
        "pyn_webhook_deliveries_pending 0",
        "pyn_mail_messages_total{result=\"failed\"} 0",
        "pyn_webhook_delivery_attempts_total{result=\"failed\"} 0",
    ] {
        has(&text, line);
    }
    for name in [
        "pyn_build_info{version=",
        "pyn_http_request_duration_seconds_bucket{",
        "pyn_object_store_operations_total{operation=\"put\",result=\"ok\"}",
        "pyn_job_runs_total{job=\"lock_expiry\",result=\"ok\"}",
    ] {
        assert!(text.contains(name), "no `{name}` in:\n{text}");
    }
    // Not reported without a certificate check, an S3 bucket or a database pool.
    for absent in [
        "\npyn_certificate_days_left ",
        "\npyn_object_store_up ",
        "\npyn_db_pool_connections{",
        "secret",
        "healthz",
        "readyz",
    ] {
        assert!(!text.contains(absent), "`{absent}` in:\n{text}");
    }
    assert!(hooks.delivery_backlog().await.is_ok());
}

fn app_state(
    repos: Arc<Repositories>,
    objects: Arc<dyn ObjectBackend>,
    access: Arc<AccessService>,
) -> AppState {
    AppState {
        repos,
        objects,
        access: access.clone(),
        auth: Arc::new(BearerAuth { access }),
        dev_auth: None,
        trusted_proxies: Default::default(),
        updates: None,
        storage: Default::default(),
        certificate: Default::default(),
        ready: Default::default(),
    }
}

#[tokio::test(start_paused = true)]
async fn a_hanging_backlog_read_is_not_started_twice() {
    let clock = Arc::new(ManualClock::new(Utc::now()));
    let objects: Arc<dyn ObjectBackend> = Arc::new(ChunkedBackend::new(Arc::new(
        MappedBackend::new(Arc::new(MemoryObjectStore::new()), |inner| inner),
    )));
    let audit = Arc::new(MemoryAuditStore::new());
    let access = Arc::new(AccessService::new(
        Arc::new(MemoryAccessStore::new()),
        clock.clone(),
        Arc::new(pyn_core::MemoryLimitEvents::new()),
    ));
    let repos = Arc::new(Repositories::new(
        Arc::new(MemoryMetadataStore::new()),
        objects.clone(),
        audit,
        access.clone(),
        clock,
        Rules::empty(),
    ));
    let hooks = Arc::new(FailingWebhooks {
        hanging_backlog: Some(Default::default()),
        ..Default::default()
    });
    let scrape = pyn_server::metrics::router(
        Arc::new(Metrics::default()),
        Sources {
            state: app_state(repos, objects, access),
            database: None,
            webhooks: hooks.clone(),
        },
    );
    for _ in 0..3 {
        assert_eq!(get(&scrape, "/metrics").await.0, StatusCode::OK);
    }
    let reads = hooks.hanging_backlog.as_ref().unwrap();
    assert_eq!(reads.load(Ordering::SeqCst), 1);
}

struct Running(std::process::Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test]
async fn the_server_serves_metrics_on_their_own_address_only() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("out.log");
    let mut child = Running(
        Command::new(env!("CARGO_BIN_EXE_pyn-server"))
            .env_clear()
            .env("PYN_ADDR", "127.0.0.1:0")
            .env("PYN_METRICS_LISTEN", "127.0.0.1:0")
            .env("PYN_DATABASE_ALLOW_IN_MEMORY", "true")
            .env("PYN_DATA_ALLOW_IN_MEMORY", "true")
            .stdin(Stdio::null())
            .stdout(File::create(&log).unwrap())
            .stderr(File::create(dir.path().join("err.log")).unwrap())
            .spawn()
            .unwrap(),
    );
    let api = bound_addr(&mut child.0, &log).expect("the server started");
    let text = std::fs::read_to_string(&log).unwrap();
    let metrics = text
        .split_once("metrics listening on ")
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .expect("the metrics address is logged before the API one");
    let http = reqwest::Client::new();
    let get = |url: String| {
        let http = http.clone();
        async move {
            let response = http.get(url).send().await.unwrap();
            (response.status().as_u16(), response.text().await.unwrap())
        }
    };
    get(format!("http://{api}/v1/setup")).await;
    let (status, body) = get(format!("http://{metrics}/metrics")).await;
    assert_eq!(status, 200);
    has(
        &body,
        "pyn_http_requests_total{method=\"GET\",route=\"/v1/setup\",status=\"200\"} 1",
    );
    assert_ne!(get(format!("http://{api}/metrics")).await.0, 200);
    assert_eq!(get(format!("http://{metrics}/healthz")).await.0, 404);
}
