//! Structured logging: the log format, request and operation ids, the access log and the optional audit log lines.

use std::collections::hash_map::RandomState;
use std::future::Future;
use std::hash::{BuildHasher, Hasher};
use std::str::FromStr;
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use async_trait::async_trait;
use axum::Extension;
use axum::extract::rejection::RawPathParamsRejection;
use axum::extract::{MatchedPath, RawPathParams, Request};
use axum::http::{HeaderValue, header};
use axum::middleware::Next;
use axum::response::Response;
use http_body::Body as _;
use pyn_core::correlation::{self, Correlation};
use pyn_core::{
    AuditAction, AuditEvent, AuditQuery, AuditScope, AuditStore, NewAuditEvent, RepoPath, Result,
    UserId,
};
use tracing::Instrument;
use tracing_subscriber::fmt::MakeWriter;

use crate::AppState;
use crate::client::Client;

pub use pyn_core::correlation::{OPERATION_ID_HEADER, REQUEST_ID_HEADER};
const MAX_REQUEST_ID: usize = 128;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum LogFormat {
    #[default]
    Text,
    Json,
}

impl FromStr for LogFormat {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, String> {
        match s {
            "text" => Ok(Self::Text),
            "json" => Ok(Self::Json),
            _ => Err("PYN_LOG_FORMAT must be text or json".into()),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct LogConfig {
    pub access: bool,
    pub client: bool,
    /// Whether webhooks and outbound calls carry the request and operation ids.
    pub outbound_ids: bool,
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            access: true,
            client: false,
            outbound_ids: true,
        }
    }
}

/// A subscriber writing `format` lines to `writer`; json is one flat object per line.
pub fn subscriber<W>(
    format: LogFormat,
    filter: tracing_subscriber::EnvFilter,
    writer: W,
) -> Box<dyn tracing::Subscriber + Send + Sync>
where
    W: for<'w> MakeWriter<'w> + Send + Sync + 'static,
{
    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(writer);
    match format {
        LogFormat::Text => Box::new(builder.finish()),
        LogFormat::Json => Box::new(builder.json().flatten_event(true).finish()),
    }
}

/// Visible ASCII only, bounded, so a caller cannot smuggle control characters into the logs.
pub(crate) fn well_formed(id: &str) -> bool {
    !id.is_empty() && id.len() <= MAX_REQUEST_ID && id.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

fn generate_id() -> String {
    let hasher = RandomState::new();
    let mut out = String::with_capacity(32);
    for salt in [1u64, 2] {
        let mut h = hasher.build_hasher();
        h.write_u64(salt);
        out.push_str(&format!("{:016x}", h.finish()));
    }
    out
}

/// A UUID, for a request whose client names no operation.
fn generate_operation_id() -> String {
    let random = generate_id();
    let mut out = String::with_capacity(36);
    for (i, c) in random.chars().enumerate() {
        if matches!(i, 8 | 12 | 16 | 20) {
            out.push('-');
        }
        out.push(match i {
            12 => '4',
            16 => ['8', '9', 'a', 'b']
                .into_iter()
                .nth(c.to_digit(16).unwrap_or(0) as usize % 4)
                .unwrap_or('8'),
            _ => c,
        });
    }
    out
}

/// The id the caller sent in `header`, when it has the shape of one.
fn supplied_id(request: &Request, header: &str) -> Option<String> {
    let id = request.headers().get(header)?.to_str().ok()?;
    well_formed(id).then(|| id.to_string())
}

tokio::task_local! {
    static ACCOUNT: Arc<OnceLock<String>>;
}

/// The id of the request in flight, for its error body.
pub(crate) fn request_id() -> Option<String> {
    correlation::current().and_then(|c| c.request_id)
}

/// Runs one pass of a periodic job under its own operation id, so its log lines and audit events share it.
pub(crate) async fn job<F: Future>(job: &'static str, work: F) -> F::Output {
    let operation_id = generate_operation_id();
    let span = tracing::info_span!("job", job, %operation_id);
    let ids = Correlation {
        request_id: None,
        operation_id,
        outbound: false,
    };
    correlation::scope(ids, work).instrument(span).await
}

/// `work` under the ids and log span of its caller, for a task the request does not wait for.
pub(crate) fn follow<F: Future>(work: F) -> impl Future<Output = F::Output> {
    correlation::carry(work).instrument(tracing::Span::current())
}

/// Records the signed-in account for the access log of the request in flight.
pub(crate) fn note_account(user: &UserId) {
    let _ = ACCOUNT.try_with(|slot| {
        let _ = slot.set(user.to_string());
    });
}

/// What the matched route tells the access log: its template and the repository it names.
#[derive(Clone)]
pub(crate) struct RouteInfo {
    pub(crate) template: String,
    repo: Option<String>,
}

/// Runs inside the router so the matched route is known; passes it outward on the response.
pub(crate) async fn route_info(
    params: Result<RawPathParams, RawPathParamsRejection>,
    request: Request,
    next: Next,
) -> Response {
    let repo = params.ok().and_then(|p| {
        let get = |key| {
            p.iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| v.to_string())
        };
        Some(format!("{}/{}", get("owner")?, get("name")?))
    });
    let template = request
        .extensions()
        .get::<MatchedPath>()
        .map_or_else(|| "unmatched".into(), |m| m.as_str().to_string());
    let mut response = next.run(request).await;
    response
        .extensions_mut()
        .insert(RouteInfo { template, repo });
    response
}

/// Outermost layer: the request and operation ids, their span and the access log line (not for `/healthz` and `/readyz`, which health checks poll); `LogConfig` comes from an `Extension` layer.
pub(crate) async fn request_log(
    Extension(config): Extension<LogConfig>,
    client: Client,
    request: Request,
    next: Next,
) -> Response {
    let id = supplied_id(&request, REQUEST_ID_HEADER).unwrap_or_else(generate_id);
    let operation =
        supplied_id(&request, OPERATION_ID_HEADER).unwrap_or_else(generate_operation_id);
    let method = request.method().clone();
    let probe = matches!(request.uri().path(), "/healthz" | "/readyz");
    let user_agent = (config.access && config.client)
        .then(|| {
            request
                .headers()
                .get(header::USER_AGENT)
                .and_then(|v| v.to_str().ok())
                .map(|v| v.chars().take(256).collect::<String>())
        })
        .flatten();
    let span = tracing::info_span!("request", request_id = %id, operation_id = %operation);
    let slot = Arc::new(OnceLock::new());
    let started = Instant::now();
    let ids = Correlation {
        request_id: Some(id.clone()),
        operation_id: operation.clone(),
        outbound: config.outbound_ids,
    };
    let mut response = correlation::scope(ids, ACCOUNT.scope(slot.clone(), next.run(request)))
        .instrument(span.clone())
        .await;
    let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    if config.access && !probe {
        let route = response.extensions().get::<RouteInfo>().cloned();
        let bytes = response.body().size_hint().exact();
        let client_ip = config.client.then_some(client.0).flatten();
        span.in_scope(|| {
            tracing::info!(
                target: "access",
                request_id = %id,
                operation_id = %operation,
                %method,
                route = route.as_ref().map_or("unmatched", |r| r.template.as_str()),
                status = response.status().as_u16(),
                latency_ms,
                response_bytes = bytes,
                account = slot.get().map(String::as_str),
                repo = route.as_ref().and_then(|r| r.repo.as_deref()),
                client_ip = client_ip.as_deref(),
                user_agent = user_agent.as_deref(),
                "request"
            );
        });
    }
    for (header, id) in [(REQUEST_ID_HEADER, id), (OPERATION_ID_HEADER, operation)] {
        if let Ok(value) = HeaderValue::from_str(&id) {
            response.headers_mut().insert(header, value);
        }
    }
    response
}

/// Writes each recorded audit event as a log line with target `audit`: scope, actor, acting administrator, action and
/// path, never the detail. An agent token's events stay out, as its names are private to the person.
pub struct LoggedAudit(pub Arc<dyn AuditStore>);

#[async_trait]
impl AuditStore for LoggedAudit {
    async fn record(&self, scope: &AuditScope, event: NewAuditEvent) -> Result<()> {
        self.record_all(scope, vec![event]).await
    }

    async fn record_all(&self, scope: &AuditScope, events: Vec<NewAuditEvent>) -> Result<()> {
        self.0.record_all(scope, events.clone()).await?;
        self.appended(scope, &events);
        Ok(())
    }

    fn inner(&self) -> Option<&dyn AuditStore> {
        Some(self.0.as_ref())
    }

    fn appended(&self, scope: &AuditScope, events: &[NewAuditEvent]) {
        let quiet = matches!(scope, AuditScope::Account(_));
        for event in events {
            let of_token = matches!(
                event.action,
                AuditAction::TokenCreated | AuditAction::TokenRevoked
            );
            if quiet && of_token {
                continue;
            }
            tracing::info!(
                target: "audit",
                scope = %scope.key(),
                actor = %event.actor,
                acting_admin = event.acting_admin.as_ref().map(UserId::as_str),
                action = %event.action,
                path = event.path.as_ref().map(RepoPath::as_str),
                "audit"
            );
        }
    }

    async fn list(&self, scope: &AuditScope, query: &AuditQuery) -> Result<Vec<AuditEvent>> {
        self.0.list(scope, query).await
    }

    async fn list_across(
        &self,
        scopes: &[AuditScope],
        query: &AuditQuery,
    ) -> Result<Vec<(AuditScope, AuditEvent)>> {
        self.0.list_across(scopes, query).await
    }

    async fn actor_appears(&self, actor: &UserId) -> Result<bool> {
        self.0.actor_appears(actor).await
    }
}

/// Puts the request ids and access log around `router`.
pub(crate) fn layer(router: axum::Router, state: AppState, config: LogConfig) -> axum::Router {
    router
        .layer(axum::middleware::from_fn_with_state(state, request_log))
        .layer(Extension(config))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_id_shape() {
        assert!(well_formed("abc-123_X.y"));
        assert!(!well_formed(""));
        assert!(!well_formed("has space"));
        assert!(!well_formed("tab\t"));
        assert!(!well_formed("caf\u{e9}"));
        assert!(!well_formed(&"a".repeat(MAX_REQUEST_ID + 1)));
        assert!(well_formed(&"a".repeat(MAX_REQUEST_ID)));
        let id = generate_id();
        assert!(well_formed(&id) && id.len() == 32);
        assert_ne!(id, generate_id());
    }

    #[test]
    fn a_generated_operation_id_is_a_uuid() {
        let id = generate_operation_id();
        let parts: Vec<usize> = id.split('-').map(str::len).collect();
        assert_eq!(parts, [8, 4, 4, 4, 12]);
        assert!(id.bytes().all(|b| b == b'-' || b.is_ascii_hexdigit()));
        assert_eq!(&id[14..15], "4");
        assert!("89ab".contains(&id[19..20]));
        assert_ne!(id, generate_operation_id());
    }

    #[test]
    fn format_parses() {
        assert_eq!("json".parse(), Ok(LogFormat::Json));
        assert_eq!(LogFormat::default(), LogFormat::Text);
        assert!(
            "JSON"
                .parse::<LogFormat>()
                .unwrap_err()
                .contains("PYN_LOG_FORMAT")
        );
    }
}
