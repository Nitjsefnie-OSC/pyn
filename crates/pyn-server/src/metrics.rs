//! Prometheus metrics, served on a listener of their own. Labels hold only fixed words and route templates.
//! The names and labels are a contract (docs/configuration.md): add, never rename.

use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use axum::Router;
use axum::extract::{Request, State};
use axum::http::header::CONTENT_TYPE;
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use prometheus_client::encoding::text::encode;
use prometheus_client::metrics::counter::Counter;
use prometheus_client::metrics::family::{Family, MetricConstructor};
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::metrics::histogram::Histogram;
use prometheus_client::metrics::info::Info;
use prometheus_client::registry::Registry;
use pyn_core::{
    AuditAction, AuditEvent, AuditQuery, AuditScope, AuditStore, EmailMessage, EmailSender,
    KeyPage, Keying, MailerKind, NewAuditEvent, ObjectId, ObjectRead, ObjectReader, ObjectStore,
    PynError, Result, Stored, UserId, WebhookStore,
};
use pyn_postgres::PgMetadataStore;
use pyn_proto as api;
use tokio::task::JoinHandle;

use crate::AppState;
use crate::observe::RouteInfo;

const CONTENT: &str = "application/openmetrics-text; version=1.0.0; charset=utf-8";
const LATENCY_BUCKETS: [f64; 10] = [0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 10.0];
/// How long a scrape waits for the webhook backlog before leaving it out.
const BACKLOG_TIMEOUT: Duration = Duration::from_secs(2);

const LOCK_OPERATIONS: [&str; 5] = ["acquire", "renew", "release", "force_release", "expire"];
const STORE_OPERATIONS: [&str; 6] = ["put", "read", "stat", "delete", "list", "assemble"];
const DELIVERY_RESULTS: [&str; 2] = ["delivered", "failed"];
const MAIL_RESULTS: [&str; 2] = ["sent", "failed"];

type Labels = Vec<(&'static str, String)>;
type Counters = Family<Labels, Counter>;
type Gauges = Family<Labels, Gauge>;

type BacklogRead = JoinHandle<Result<u64>>;

#[derive(Clone)]
struct Latency;

impl MetricConstructor<Histogram> for Latency {
    fn new_metric(&self) -> Histogram {
        Histogram::new(LATENCY_BUCKETS)
    }
}

fn label(name: &'static str, value: &str) -> Labels {
    vec![(name, value.into())]
}

fn pair(a: &'static str, x: &str, b: &'static str, y: &str) -> Labels {
    vec![(a, x.into()), (b, y.into())]
}

/// Everything this copy of the server counts. Counters restart at zero with the process.
pub struct Metrics {
    registry: Registry,
    http: Counters,
    latency: Family<Labels, Histogram, Latency>,
    locks: Counters,
    store: Counters,
    mail: Counters,
    deliveries: Counters,
    jobs: Counters,
    job_success: Family<Labels, Gauge<u64, AtomicU64>>,
    // Set when scraped.
    ready: Gauges,
    draining: Gauges,
    pool: Gauges,
    pool_max: Gauges,
    store_up: Gauges,
    certificate_days: Gauges,
    certificate_state: Gauges,
    backlog: Gauges,
    /// One scrape at a time; holds the backlog read that outlasted an earlier one.
    scrape: tokio::sync::Mutex<Option<BacklogRead>>,
}

impl Default for Metrics {
    fn default() -> Self {
        let mut registry = Registry::with_prefix("pyn");
        let http = Counters::default();
        let latency = Family::new_with_constructor(Latency);
        let locks = Counters::default();
        let store = Counters::default();
        let mail = Counters::default();
        let deliveries = Counters::default();
        let jobs = Counters::default();
        let job_success = Family::<Labels, Gauge<u64, AtomicU64>>::default();
        let ready = Gauges::default();
        let draining = Gauges::default();
        let pool = Gauges::default();
        let pool_max = Gauges::default();
        let store_up = Gauges::default();
        let certificate_days = Gauges::default();
        let certificate_state = Gauges::default();
        let backlog = Gauges::default();
        registry.register(
            "build",
            "The running build",
            Info::new(vec![("version", env!("CARGO_PKG_VERSION"))]),
        );
        registry.register("http_requests", "Requests answered", http.clone());
        registry.register(
            "http_request_duration_seconds",
            "Time to the start of an answer",
            latency.clone(),
        );
        registry.register("lock_operations", "Locks taken and ended", locks.clone());
        registry.register(
            "object_store_operations",
            "Calls to the object store",
            store.clone(),
        );
        registry.register("mail_messages", "Mail handed to the mailer", mail.clone());
        registry.register(
            "webhook_delivery_attempts",
            "Webhook delivery attempts",
            deliveries.clone(),
        );
        registry.register("job_runs", "Background job passes", jobs.clone());
        registry.register(
            "job_last_success_timestamp_seconds",
            "When a background job last succeeded",
            job_success.clone(),
        );
        registry.register("ready", "Whether a readiness check passes", ready.clone());
        registry.register(
            "draining",
            "Whether the server is shutting down",
            draining.clone(),
        );
        registry.register(
            "db_pool_connections",
            "Open database connections",
            pool.clone(),
        );
        registry.register(
            "db_pool_max_connections",
            "The most connections a database pool opens",
            pool_max.clone(),
        );
        registry.register(
            "object_store_up",
            "Whether the last probe of the S3 store passed",
            store_up.clone(),
        );
        registry.register(
            "certificate_days_left",
            "Days until the certificate at the public address expires",
            certificate_days.clone(),
        );
        registry.register(
            "certificate_state",
            "The result of the last certificate check",
            certificate_state.clone(),
        );
        registry.register(
            "webhook_deliveries_pending",
            "Webhook deliveries waiting, across all copies",
            backlog.clone(),
        );
        // A series that exists before its first failure lets an alert see that failure.
        for operation in LOCK_OPERATIONS {
            let _ = locks.get_or_create(&label("operation", operation));
        }
        for operation in STORE_OPERATIONS {
            for result in ["ok", "error"] {
                let _ = store.get_or_create(&pair("operation", operation, "result", result));
            }
        }
        for result in MAIL_RESULTS {
            let _ = mail.get_or_create(&label("result", result));
        }
        for result in DELIVERY_RESULTS {
            let _ = deliveries.get_or_create(&label("result", result));
        }
        Self {
            registry,
            http,
            latency,
            locks,
            store,
            mail,
            deliveries,
            jobs,
            job_success,
            ready,
            draining,
            pool,
            pool_max,
            store_up,
            certificate_days,
            certificate_state,
            backlog,
            scrape: tokio::sync::Mutex::new(None),
        }
    }
}

impl Metrics {
    /// `route` is the matched template or `unmatched`; an unknown method is `other`.
    fn request(&self, method: &Method, route: &str, status: StatusCode, took: Duration) {
        let method = match method.as_str() {
            m @ ("GET" | "HEAD" | "POST" | "PUT" | "PATCH" | "DELETE" | "OPTIONS") => m,
            _ => "other",
        };
        let mut labels = pair("method", method, "route", route);
        self.latency
            .get_or_create(&labels)
            .observe(took.as_secs_f64());
        labels.push(("status", status.as_u16().to_string()));
        self.http.get_or_create(&labels).inc();
    }

    fn lock_events(&self, events: &[NewAuditEvent]) {
        for event in events {
            let operation = match event.action {
                // A renewal is logged as a checkout; only its detail tells them apart.
                AuditAction::Checkout if event.detail == "renewed" => "renew",
                AuditAction::Checkout => "acquire",
                AuditAction::Release => "release",
                AuditAction::ForceUnlock => "force_release",
                _ => continue,
            };
            self.locks
                .get_or_create(&label("operation", operation))
                .inc();
        }
    }

    pub(crate) fn locks_expired(&self, count: usize) {
        self.locks
            .get_or_create(&label("operation", "expire"))
            .inc_by(count as u64);
    }

    pub(crate) fn deliveries(&self, delivered: usize, failed: usize) {
        for (result, count) in DELIVERY_RESULTS.into_iter().zip([delivered, failed]) {
            self.deliveries
                .get_or_create(&label("result", result))
                .inc_by(count as u64);
        }
    }

    /// Announces a job so both of its counters are there before the first run.
    pub(crate) fn job_started(&self, job: &str) {
        for result in ["ok", "error"] {
            let _ = self.jobs.get_or_create(&pair("job", job, "result", result));
        }
    }

    pub(crate) fn job_run(&self, job: &str, ok: bool) {
        let result = if ok { "ok" } else { "error" };
        self.jobs
            .get_or_create(&pair("job", job, "result", result))
            .inc();
        if ok {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            self.job_success.get_or_create(&label("job", job)).set(now);
        }
    }

    /// A refusal the store is right to give (too large, busy caller) is not a failure of the store.
    fn stored<T>(&self, operation: &str, out: Result<T>) -> Result<T> {
        let result = match &out {
            Err(PynError::Storage(_)) => "error",
            _ => "ok",
        };
        self.store
            .get_or_create(&pair("operation", operation, "result", result))
            .inc();
        out
    }

    async fn refresh(&self, sources: &Sources, backlog: &mut Option<BacklogRead>) {
        let state = &sources.state;
        let flag = |on: bool| i64::from(on);
        let draining = state.ready.drain.is_draining();
        self.draining.get_or_create(&Vec::new()).set(flag(draining));
        for check in crate::ready::checks(state).await {
            let ok = check.status == api::ReadinessCheckStatus::Ok;
            self.ready
                .get_or_create(&label("check", &check.name))
                .set(flag(ok));
        }
        for pool in sources.database.iter().flat_map(|d| d.pool_usage()) {
            let idle = pool.idle.min(pool.open);
            for (connections, count) in [("idle", idle), ("used", pool.open - idle)] {
                self.pool
                    .get_or_create(&pair("pool", pool.name, "state", connections))
                    .set(i64::from(count));
            }
            self.pool_max
                .get_or_create(&label("pool", pool.name))
                .set(i64::from(pool.max));
        }
        let storage = state.storage.settings();
        if storage.kind == api::StorageKind::S3 {
            let up = storage.status == api::StorageStatus::Ok;
            self.store_up.get_or_create(&Vec::new()).set(flag(up));
        }
        self.certificate(&state.certificate.settings());
        self.refresh_backlog(&sources.webhooks, backlog).await;
    }

    /// A read that outlasts the wait goes on and the last figure stands; no second one is started meanwhile.
    async fn refresh_backlog(
        &self,
        webhooks: &Arc<dyn WebhookStore>,
        running: &mut Option<BacklogRead>,
    ) {
        let read = running.get_or_insert_with(|| {
            let webhooks = webhooks.clone();
            tokio::spawn(pyn_core::workload::background(async move {
                webhooks.delivery_backlog().await
            }))
        });
        let Ok(done) = tokio::time::timeout(BACKLOG_TIMEOUT, read).await else {
            return;
        };
        *running = None;
        match done {
            Ok(Ok(pending)) => {
                self.backlog
                    .get_or_create(&Vec::new())
                    .set(i64::try_from(pending).unwrap_or(i64::MAX));
            }
            // A stale figure would hide the trouble; the series is left out instead.
            _ => {
                self.backlog.clear();
            }
        }
    }

    fn certificate(&self, report: &api::CertificateSettings) {
        use api::CertificateState as S;
        for (name, state) in [
            ("ok", S::Ok),
            ("expiring", S::Expiring),
            ("expired", S::Expired),
            ("unreachable", S::Unreachable),
            ("unchecked", S::Unchecked),
        ] {
            self.certificate_state
                .get_or_create(&label("state", name))
                .set(i64::from(report.state == state));
        }
        match report.days_left {
            Some(days) => {
                self.certificate_days.get_or_create(&Vec::new()).set(days);
            }
            None => {
                self.certificate_days.clear();
            }
        }
    }

    pub fn render(&self) -> std::result::Result<String, std::fmt::Error> {
        let mut out = String::new();
        encode(&mut out, &self.registry)?;
        Ok(out)
    }
}

/// Counts and times every request but the health probes; goes around the whole API router.
pub fn instrument(router: Router, metrics: Arc<Metrics>) -> Router {
    router.layer(axum::middleware::from_fn_with_state(metrics, count_request))
}

async fn count_request(
    State(metrics): State<Arc<Metrics>>,
    request: Request,
    next: Next,
) -> Response {
    if matches!(request.uri().path(), "/healthz" | "/readyz") {
        return next.run(request).await;
    }
    let method = request.method().clone();
    let started = Instant::now();
    let response = next.run(request).await;
    let route = response
        .extensions()
        .get::<RouteInfo>()
        .map_or("unmatched", |r| r.template.as_str());
    metrics.request(&method, route, response.status(), started.elapsed());
    response
}

/// What a scrape reads besides the counters.
#[derive(Clone)]
pub struct Sources {
    pub state: AppState,
    /// `None` with the in-memory store, which has no pool.
    pub database: Option<Arc<PgMetadataStore>>,
    pub webhooks: Arc<dyn WebhookStore>,
}

/// Only `/metrics`; bind it where the public cannot reach it.
pub fn router(metrics: Arc<Metrics>, sources: Sources) -> Router {
    Router::new()
        .route("/metrics", get(scrape))
        .with_state((metrics, sources))
}

async fn scrape(State((metrics, sources)): State<(Arc<Metrics>, Sources)>) -> Response {
    let mut backlog = metrics.scrape.lock().await;
    metrics.refresh(&sources, &mut backlog).await;
    match metrics.render() {
        Ok(body) => (StatusCode::OK, [(CONTENT_TYPE, CONTENT)], body).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

/// Counts the lock operations the audit log records.
pub struct MeteredAudit {
    inner: Arc<dyn AuditStore>,
    metrics: Arc<Metrics>,
}

impl MeteredAudit {
    pub fn new(inner: Arc<dyn AuditStore>, metrics: Arc<Metrics>) -> Self {
        Self { inner, metrics }
    }
}

#[async_trait]
impl AuditStore for MeteredAudit {
    fn inner(&self) -> Option<&dyn AuditStore> {
        Some(self.inner.as_ref())
    }

    fn appended(&self, scope: &AuditScope, events: &[NewAuditEvent]) {
        self.metrics.lock_events(events);
        self.inner.appended(scope, events);
    }

    async fn record(&self, scope: &AuditScope, event: NewAuditEvent) -> Result<()> {
        self.record_all(scope, vec![event]).await
    }

    async fn record_all(&self, scope: &AuditScope, events: Vec<NewAuditEvent>) -> Result<()> {
        self.inner.record_all(scope, events.clone()).await?;
        self.metrics.lock_events(&events);
        Ok(())
    }

    async fn list(&self, scope: &AuditScope, query: &AuditQuery) -> Result<Vec<AuditEvent>> {
        self.inner.list(scope, query).await
    }

    async fn list_across(
        &self,
        scopes: &[AuditScope],
        query: &AuditQuery,
    ) -> Result<Vec<(AuditScope, AuditEvent)>> {
        self.inner.list_across(scopes, query).await
    }

    async fn actor_appears(&self, actor: &UserId) -> Result<bool> {
        self.inner.actor_appears(actor).await
    }
}

/// Counts what the mailer sends and fails to send.
pub struct MeteredEmail {
    inner: Arc<dyn EmailSender>,
    metrics: Arc<Metrics>,
}

impl MeteredEmail {
    pub fn new(inner: Arc<dyn EmailSender>, metrics: Arc<Metrics>) -> Self {
        Self { inner, metrics }
    }
}

#[async_trait]
impl EmailSender for MeteredEmail {
    async fn send(&self, message: EmailMessage) -> Result<()> {
        let out = self.inner.send(message).await;
        if self.inner.kind() != MailerKind::None {
            let result = if out.is_ok() { "sent" } else { "failed" };
            self.metrics
                .mail
                .get_or_create(&label("result", result))
                .inc();
            tracing::info!(result, "email send");
        }
        out
    }

    fn kind(&self) -> MailerKind {
        self.inner.kind()
    }

    fn delivers(&self) -> bool {
        self.inner.delivers()
    }

    async fn check(&self) -> std::result::Result<(), String> {
        self.inner.check().await
    }
}

/// Counts one space's store calls. Every method is passed on, so none falls back to the trait's default.
pub struct MeteredStore {
    inner: Arc<dyn ObjectStore>,
    metrics: Arc<Metrics>,
}

impl MeteredStore {
    pub fn new(inner: Arc<dyn ObjectStore>, metrics: Arc<Metrics>) -> Self {
        Self { inner, metrics }
    }
}

#[async_trait]
impl ObjectStore for MeteredStore {
    async fn put_stream(
        &self,
        reader: ObjectReader,
        keying: Keying,
        max: Option<u64>,
    ) -> Result<ObjectId> {
        let out = self.inner.put_stream(reader, keying, max).await;
        self.metrics.stored("put", out)
    }

    async fn put_stream_tracked(
        &self,
        reader: ObjectReader,
        keying: Keying,
        max: Option<u64>,
    ) -> Result<Stored> {
        let out = self.inner.put_stream_tracked(reader, keying, max).await;
        self.metrics.stored("put", out)
    }

    async fn read(&self, hash: &ObjectId, range: Option<Range<u64>>) -> Result<Option<ObjectRead>> {
        let out = self.inner.read(hash, range).await;
        self.metrics.stored("read", out)
    }

    async fn exists(&self, hash: &ObjectId) -> Result<bool> {
        let out = self.inner.exists(hash).await;
        self.metrics.stored("stat", out)
    }

    async fn size(&self, hash: &ObjectId) -> Result<Option<u64>> {
        let out = self.inner.size(hash).await;
        self.metrics.stored("stat", out)
    }

    async fn delete(&self, hash: &ObjectId) -> Result<bool> {
        let out = self.inner.delete(hash).await;
        self.metrics.stored("delete", out)
    }

    async fn delete_manifest(&self, key: &ObjectId) -> Result<bool> {
        let out = self.inner.delete_manifest(key).await;
        self.metrics.stored("delete", out)
    }

    async fn put_manifest(&self, key: &ObjectId, bytes: Vec<u8>) -> Result<()> {
        let out = self.inner.put_manifest(key, bytes).await;
        self.metrics.stored("put", out)
    }

    async fn get_manifest(&self, key: &ObjectId) -> Result<Option<Vec<u8>>> {
        let out = self.inner.get_manifest(key).await;
        self.metrics.stored("read", out)
    }

    async fn assemble(&self, chunks: &[ObjectId], max: Option<u64>) -> Result<ObjectId> {
        let out = self.inner.assemble(chunks, max).await;
        self.metrics.stored("assemble", out)
    }

    async fn chunks_of(&self, hash: &ObjectId) -> Result<Vec<ObjectId>> {
        let out = self.inner.chunks_of(hash).await;
        self.metrics.stored("read", out)
    }

    async fn pieces_of(&self, hash: &ObjectId) -> Result<Vec<(ObjectId, u64)>> {
        let out = self.inner.pieces_of(hash).await;
        self.metrics.stored("read", out)
    }

    async fn list_keys(&self, after: Option<&str>, limit: usize) -> Result<KeyPage> {
        let out = self.inner.list_keys(after, limit).await;
        self.metrics.stored("list", out)
    }

    async fn put(&self, bytes: Vec<u8>) -> Result<ObjectId> {
        let out = self.inner.put(bytes).await;
        self.metrics.stored("put", out)
    }

    async fn put_chunk(&self, bytes: Vec<u8>) -> Result<ObjectId> {
        let out = self.inner.put_chunk(bytes).await;
        self.metrics.stored("put", out)
    }

    async fn get(&self, hash: &ObjectId) -> Result<Option<Vec<u8>>> {
        let out = self.inner.get(hash).await;
        self.metrics.stored("read", out)
    }

    async fn get_limited(&self, hash: &ObjectId, max: u64) -> Result<Option<Vec<u8>>> {
        let out = self.inner.get_limited(hash, max).await;
        self.metrics.stored("read", out)
    }
}
