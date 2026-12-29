//! Server-wide bounds on a request: a time limit for ordinary routes, an idle limit on streamed bodies and a cap on
//! how many costly reads run at once.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use crate::lock_waiters::{self, LockWaiters};
use axum::BoxError;
use axum::Router;
use axum::body::{Body, Bytes, HttpBody};
use axum::extract::{Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header::RETRY_AFTER};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{IntoResponse, Response};
use http_body::{Frame, SizeHint};
use pyn_core::PynError;
use pyn_proto as api;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::{Instant, Sleep};

pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
pub const DEFAULT_BODY_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the first push to a repository waits for another one to finish.
const IMPORT_WAIT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone)]
pub struct RequestLimits {
    /// Time an ordinary route has to answer; `None` for no limit.
    pub request_timeout: Option<Duration>,
    /// Time a streamed upload body may sit without sending a byte; `None` for no limit.
    pub body_idle_timeout: Option<Duration>,
    /// Requests to the costly read routes that run at once.
    pub max_expensive: usize,
    /// Lock-event long-polls that wait at once, and per client address.
    pub max_lock_waiters: usize,
    pub max_lock_waiters_per_client: usize,
}

impl Default for RequestLimits {
    fn default() -> Self {
        let cores = std::thread::available_parallelism().map_or(2, |n| n.get());
        Self {
            request_timeout: Some(DEFAULT_REQUEST_TIMEOUT),
            body_idle_timeout: Some(DEFAULT_BODY_IDLE_TIMEOUT),
            max_expensive: cores * 4,
            max_lock_waiters: lock_waiters::DEFAULT_MAX_WAITERS,
            max_lock_waiters_per_client: lock_waiters::DEFAULT_MAX_WAITERS_PER_CLIENT,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
    Plain,
    Timed,
    Expensive,
    Streaming,
    /// A costly write: an idle limit on the body and no overall time limit. The handler takes the slot itself, once the
    /// caller is authenticated and the body is read, through `WriteSlots`.
    CostlyWrite,
    /// A read with a time limit until its response starts. The handler takes the slot itself and keeps it for as
    /// long as the body streams, through `WriteSlots`.
    Archive,
}

/// Where a route falls: streamed bodies get an idle limit, reads get a time limit, and some reads are also capped.
fn classify(method: &Method, path: &str) -> Class {
    let Some(rest) = path.strip_prefix("/v1/repos/") else {
        return Class::Plain;
    };
    let mut parts = rest.split('/').skip(2);
    let (first, second) = (parts.next(), parts.next());
    let third = parts.clone().next();
    let get = method == Method::GET;
    let post = method == Method::POST;
    if (first, second) == (Some("info"), Some("lfs")) {
        return match (parts.next(), parts.next()) {
            (Some("objects"), Some(_))
                if get || method == Method::PUT || method == Method::PATCH =>
            {
                Class::Streaming
            }
            _ if get => Class::Timed,
            _ => Class::Plain,
        };
    }
    match (first, second) {
        (Some("objects"), None) if method == Method::PUT => Class::Streaming,
        (Some("objects"), Some("chunk")) if method == Method::PUT => Class::Streaming,
        (Some("objects"), Some("assemble" | "packed")) if post => Class::Streaming,
        (Some("objects"), Some(_)) if get => Class::Streaming,
        (Some("push"), None | Some("packed")) if post => Class::CostlyWrite,
        (Some("merge"), None) if post => Class::CostlyWrite,
        (Some("pulls"), Some(_)) if post && third == Some("merge") => Class::CostlyWrite,
        (Some("pulls"), Some(_)) if get && third == Some("diff") => Class::Expensive,
        (Some("fetch"), None | Some("packed")) if post => Class::Expensive,
        (Some("merge"), Some("preview")) if post => Class::Expensive,
        (Some("archive"), None) if get => Class::Archive,
        (
            Some("history" | "verify" | "snapshot" | "summary" | "compare" | "diff" | "collisions"),
            None,
        ) if get => Class::Expensive,
        (Some("policy"), Some("preview")) if post => Class::Timed,
        (Some("objects"), Some("missing")) if post => Class::Timed,
        (_, _) if get => Class::Timed,
        _ => Class::Plain,
    }
}

/// When these limits answer 503 on a route, for the OpenAPI document; `None` where they add no refusal of note.
pub(crate) fn refusal_doc(method: &Method, path: &str) -> Option<&'static str> {
    if method == Method::GET && path.ends_with("/locks/events") {
        return Some(
            "server_busy: too many requests are already waiting for lock events, from this client or on the server; Retry-After says how many seconds to wait",
        );
    }
    if method == Method::POST && (path.ends_with("/push") || path.ends_with("/push/packed")) {
        return Some(
            "server_busy: no slot for a costly request freed in time, or another first push to a repository with no commits was still running; Retry-After says how many seconds to wait",
        );
    }
    match classify(method, path) {
        Class::Expensive => Some(
            "server_busy: no slot for a costly request freed in time; request_timeout: the request took too long; Retry-After says how many seconds to wait",
        ),
        Class::Archive => Some(
            "server_busy: no slot for a costly request freed in time; request_timeout: the archive did not start in time; Retry-After says how many seconds to wait",
        ),
        Class::CostlyWrite => Some(
            "server_busy: no slot for a costly request freed in time; Retry-After says how many seconds to wait",
        ),
        Class::Plain | Class::Timed | Class::Streaming => None,
    }
}

struct Shared {
    limits: RequestLimits,
    expensive: Arc<Semaphore>,
    /// One import at a time: the server has the memory for one of the largest.
    imports: Arc<Semaphore>,
    waiters: Arc<LockWaiters>,
}

/// Waits for a slot, or `None` when the request timeout passes first.
async fn acquire(shared: &Shared) -> Option<OwnedSemaphorePermit> {
    let wait = shared.expensive.clone().acquire_owned();
    let permit = match shared.limits.request_timeout {
        Some(t) => tokio::time::timeout(t, wait).await.ok()?,
        None => wait.await,
    };
    permit.ok()
}

/// Handed to a costly write route so it takes a slot after authentication and after its body is read.
#[derive(Clone)]
pub(crate) struct WriteSlots(Arc<Shared>);

impl WriteSlots {
    /// `ServerBusy` when no slot frees in time. A write holds the permit for its database and merge work only, an
    /// archive until its last byte is sent.
    pub(crate) async fn acquire(&self) -> Result<OwnedSemaphorePermit, PynError> {
        acquire(&self.0).await.ok_or(PynError::ServerBusy)
    }

    /// The turn of a push that is an import, held until its answer is sent; taken before a slot, so imports that wait
    /// hold up nothing else. `ServerBusy` when the one before does not finish in time.
    pub(crate) async fn import_turn(&self) -> Result<OwnedSemaphorePermit, PynError> {
        let wait = self.0.imports.clone().acquire_owned();
        let turn = tokio::time::timeout(IMPORT_WAIT, wait).await;
        turn.ok().and_then(Result::ok).ok_or(PynError::ServerBusy)
    }
}

impl WriteSlots {
    /// How long a streamed answer may wait on a client that reads nothing; `None` for no limit.
    pub(crate) fn stall_limit(&self) -> Option<Duration> {
        self.0.limits.body_idle_timeout
    }
}

fn refusal(code: &str, message: &str) -> Response {
    let body = api::ErrorBody {
        code: code.into(),
        message: message.into(),
        blockers: None,
        pull_request: None,
        reason: None,
        methods: None,
        lock: None,
        request_id: crate::observe::request_id(),
    };
    let mut res = (StatusCode::SERVICE_UNAVAILABLE, crate::json::Json(body)).into_response();
    res.headers_mut().insert(RETRY_AFTER, HeaderValue::from(1));
    res
}

async fn limit(State(shared): State<Arc<Shared>>, mut request: Request, next: Next) -> Response {
    request.extensions_mut().insert(shared.waiters.clone());
    let class = classify(request.method(), request.uri().path());
    let limits = &shared.limits;
    match class {
        Class::Plain => next.run(request).await,
        Class::Streaming => {
            next.run(idle_limited(request, limits.body_idle_timeout))
                .await
        }
        Class::CostlyWrite => {
            let mut request = idle_limited(request, limits.body_idle_timeout);
            request.extensions_mut().insert(WriteSlots(shared.clone()));
            next.run(request).await
        }
        Class::Archive => {
            request.extensions_mut().insert(WriteSlots(shared.clone()));
            match limits.request_timeout {
                Some(t) => match tokio::time::timeout(t, next.run(request)).await {
                    Ok(response) => response,
                    Err(_) => refusal("request_timeout", "the request took too long"),
                },
                None => next.run(request).await,
            }
        }
        Class::Timed | Class::Expensive => {
            let _permit = if class == Class::Expensive {
                match acquire(&shared).await {
                    Some(permit) => Some(permit),
                    None => return refusal("server_busy", "the server is busy; retry shortly"),
                }
            } else {
                None
            };
            match limits.request_timeout {
                Some(t) => match tokio::time::timeout(t, next.run(request)).await {
                    Ok(response) => response,
                    Err(_) => refusal("request_timeout", "the request took too long"),
                },
                None => next.run(request).await,
            }
        }
    }
}

/// A body that fails when no frame arrives for `idle`; sizes are the wrapped body's.
struct IdleBody {
    inner: Body,
    idle: Duration,
    timer: Pin<Box<Sleep>>,
    /// The clock runs while the client is waited on, not while the server is busy with the frames it has.
    waiting: bool,
}

impl HttpBody for IdleBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        let this = self.get_mut();
        match Pin::new(&mut this.inner).poll_frame(cx) {
            Poll::Ready(frame) => {
                this.waiting = false;
                Poll::Ready(frame.map(|r| r.map_err(Into::into)))
            }
            Poll::Pending => {
                if !this.waiting {
                    this.waiting = true;
                    this.timer.as_mut().reset(Instant::now() + this.idle);
                }
                match this.timer.as_mut().poll(cx) {
                    Poll::Ready(()) => Poll::Ready(Some(Err(Box::new(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "the upload stalled",
                    ))))),
                    Poll::Pending => Poll::Pending,
                }
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

fn idle_limited(request: Request, idle: Option<Duration>) -> Request {
    let Some(idle) = idle else { return request };
    let (parts, inner) = request.into_parts();
    let timer = Box::pin(tokio::time::sleep(idle));
    let body = IdleBody {
        inner,
        idle,
        timer,
        waiting: false,
    };
    Request::from_parts(parts, Body::new(body))
}

/// Wraps `router` in the limits.
pub fn apply(router: Router, limits: RequestLimits) -> Router {
    let shared = Arc::new(Shared {
        expensive: Arc::new(Semaphore::new(limits.max_expensive.max(1))),
        imports: Arc::new(Semaphore::new(1)),
        waiters: Arc::new(LockWaiters::new(
            limits.max_lock_waiters.max(1),
            limits.max_lock_waiters_per_client.max(1),
        )),
        limits,
    });
    router.layer(from_fn_with_state(shared, limit))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::Extension;
    use axum::routing::{get, post, put};
    use tower::ServiceExt;

    use super::*;
    use crate::ApiError;

    const REPO: &str = "/v1/repos/o/n";

    #[tokio::test(start_paused = true)]
    async fn one_import_at_a_time_and_other_writes_still_get_slots() {
        let limits = RequestLimits {
            max_expensive: 2,
            ..RequestLimits::default()
        };
        let slots = WriteSlots(Arc::new(Shared {
            expensive: Arc::new(Semaphore::new(limits.max_expensive)),
            imports: Arc::new(Semaphore::new(1)),
            waiters: Arc::new(LockWaiters::new(1, 1)),
            limits,
        }));
        let turn = slots.import_turn().await.unwrap();
        let started = Instant::now();
        let busy = slots.import_turn().await.unwrap_err();
        assert!(matches!(busy, PynError::ServerBusy), "{busy}");
        assert_eq!(started.elapsed(), IMPORT_WAIT);
        assert!(slots.acquire().await.is_ok());
        drop(turn);
        assert!(slots.import_turn().await.is_ok());
    }

    #[test]
    fn routes_fall_in_their_classes() {
        let at = |m: Method, p: &str| classify(&m, &format!("{REPO}/{p}"));
        assert!(at(Method::PUT, "objects") == Class::Streaming);
        assert!(at(Method::PUT, "objects/chunk") == Class::Streaming);
        assert!(at(Method::POST, "objects/assemble") == Class::Streaming);
        assert!(at(Method::POST, "objects/packed") == Class::Streaming);
        assert!(at(Method::GET, "objects/abc") == Class::Streaming);
        assert!(at(Method::POST, "push") == Class::CostlyWrite);
        assert!(at(Method::POST, "pulls/7/merge") == Class::CostlyWrite);
        assert!(at(Method::POST, "pulls/7/comments") == Class::Plain);
        assert!(at(Method::GET, "pulls/7/diff") == Class::Expensive);
        assert!(at(Method::GET, "pulls/7/commits") == Class::Timed);
        assert!(at(Method::PUT, "info/lfs/objects/abc") == Class::Streaming);
        assert!(at(Method::GET, "info/lfs/objects/abc") == Class::Streaming);
        assert!(at(Method::PATCH, "info/lfs/objects/abc/tus") == Class::Streaming);
        assert!(at(Method::POST, "info/lfs/objects/batch") == Class::Plain);
        assert!(at(Method::GET, "info/lfs/locks") == Class::Timed);
        assert!(at(Method::POST, "fetch") == Class::Expensive);
        assert!(at(Method::POST, "fetch/packed") == Class::Expensive);
        assert!(at(Method::POST, "push/packed") == Class::CostlyWrite);
        assert!(at(Method::POST, "merge/preview") == Class::Expensive);
        assert!(at(Method::GET, "history") == Class::Expensive);
        assert!(at(Method::GET, "compare") == Class::Expensive);
        assert!(at(Method::GET, "diff") == Class::Expensive);
        assert!(at(Method::GET, "verify") == Class::Expensive);
        assert!(at(Method::GET, "snapshot") == Class::Expensive);
        assert!(at(Method::GET, "summary") == Class::Expensive);
        assert!(at(Method::GET, "collisions") == Class::Expensive);
        assert!(at(Method::GET, "archive") == Class::Archive);
        assert!(at(Method::GET, "files") == Class::Timed);
        assert!(at(Method::POST, "objects/missing") == Class::Timed);
        assert!(at(Method::POST, "merge") == Class::CostlyWrite);
        assert!(at(Method::POST, "checkin") == Class::Plain);
        assert!(classify(&Method::GET, "/healthz") == Class::Plain);
    }

    fn limits(timeout_ms: u64, max: usize) -> RequestLimits {
        RequestLimits {
            request_timeout: Some(Duration::from_millis(timeout_ms)),
            body_idle_timeout: Some(Duration::from_millis(100)),
            max_expensive: max,
            ..RequestLimits::default()
        }
    }

    async fn status(app: &Router, method: Method, path: &str) -> StatusCode {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .body(Body::empty())
            .unwrap();
        app.clone().oneshot(request).await.unwrap().status()
    }

    async fn slow() -> &'static str {
        tokio::time::sleep(Duration::from_millis(300)).await;
        "done"
    }

    #[tokio::test]
    async fn a_slow_ordinary_route_is_answered_with_a_timeout() {
        let app = apply(
            Router::new()
                .route("/v1/repos/o/n/files", get(slow))
                .route("/v1/repos/o/n/checkin", post(slow))
                .route("/v1/repos/o/n/objects", put(slow)),
            limits(50, 8),
        );
        let files = status(&app, Method::GET, "/v1/repos/o/n/files").await;
        assert_eq!(files, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            status(&app, Method::POST, "/v1/repos/o/n/checkin").await,
            StatusCode::OK,
            "writes are not cut off"
        );
        assert_eq!(
            status(&app, Method::PUT, "/v1/repos/o/n/objects").await,
            StatusCode::OK,
            "streamed routes have no time limit"
        );
    }

    #[tokio::test]
    async fn no_timeout_leaves_a_slow_route_alone() {
        let mut none = limits(50, 8);
        none.request_timeout = None;
        let app = apply(Router::new().route("/v1/repos/o/n/files", get(slow)), none);
        assert_eq!(
            status(&app, Method::GET, "/v1/repos/o/n/files").await,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn costly_reads_run_at_most_the_configured_number_at_once() {
        static RUNNING: AtomicUsize = AtomicUsize::new(0);
        static PEAK: AtomicUsize = AtomicUsize::new(0);
        async fn counted() -> &'static str {
            let now = RUNNING.fetch_add(1, Ordering::SeqCst) + 1;
            PEAK.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(40)).await;
            RUNNING.fetch_sub(1, Ordering::SeqCst);
            "ok"
        }
        let app = apply(
            Router::new().route("/v1/repos/o/n/summary", get(counted)),
            limits(5000, 2),
        );
        let calls = (0..8).map(|_| status(&app, Method::GET, "/v1/repos/o/n/summary"));
        for s in futures_util::future::join_all(calls).await {
            assert_eq!(s, StatusCode::OK);
        }
        assert_eq!(PEAK.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn costly_writes_share_the_slots_and_are_not_cut_off() {
        static RUNNING: AtomicUsize = AtomicUsize::new(0);
        static PEAK: AtomicUsize = AtomicUsize::new(0);
        async fn counted(
            Extension(slots): Extension<WriteSlots>,
        ) -> Result<&'static str, ApiError> {
            let _slot = slots.acquire().await?;
            let now = RUNNING.fetch_add(1, Ordering::SeqCst) + 1;
            PEAK.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(80)).await;
            RUNNING.fetch_sub(1, Ordering::SeqCst);
            Ok("ok")
        }
        let app = apply(
            Router::new().route("/v1/repos/o/n/push", post(counted)),
            limits(30, 2),
        );
        let calls = (0..4).map(|_| status(&app, Method::POST, "/v1/repos/o/n/push"));
        let got = futures_util::future::join_all(calls).await;
        assert!(PEAK.load(Ordering::SeqCst) <= 2);
        assert_eq!(got.iter().filter(|s| **s == StatusCode::OK).count(), 2);
        assert_eq!(
            got.iter()
                .filter(|s| **s == StatusCode::SERVICE_UNAVAILABLE)
                .count(),
            2
        );
    }

    #[tokio::test]
    async fn a_costly_write_holds_no_slot_while_its_body_is_pending() {
        async fn upload(Extension(slots): Extension<WriteSlots>, body: Body) -> StatusCode {
            let _ = axum::body::to_bytes(body, usize::MAX).await;
            match slots.acquire().await {
                Ok(_slot) => StatusCode::OK,
                Err(_) => StatusCode::SERVICE_UNAVAILABLE,
            }
        }
        let mut cfg = limits(200, 1);
        cfg.body_idle_timeout = Some(Duration::from_secs(30));
        let app = apply(
            Router::new()
                .route("/v1/repos/o/n/push", post(upload))
                .route("/v1/repos/o/n/summary", get(|| async { "ok" })),
            cfg,
        );
        let pending = futures_util::stream::pending::<Result<Bytes, std::io::Error>>();
        let request = Request::post("/v1/repos/o/n/push")
            .body(Body::from_stream(pending))
            .unwrap();
        let stalled = tokio::spawn({
            let app = app.clone();
            async move { app.oneshot(request).await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            status(&app, Method::GET, "/v1/repos/o/n/summary").await,
            StatusCode::OK
        );
        assert_eq!(
            status(&app, Method::POST, "/v1/repos/o/n/push").await,
            StatusCode::OK
        );
        stalled.abort();
    }

    #[tokio::test]
    async fn a_request_that_cannot_get_a_slot_in_time_is_refused() {
        let app = apply(
            Router::new().route("/v1/repos/o/n/summary", get(slow)),
            limits(100, 1),
        );
        let calls = (0..2).map(|_| status(&app, Method::GET, "/v1/repos/o/n/summary"));
        let mut got = futures_util::future::join_all(calls).await;
        got.sort_by_key(|s| s.as_u16());
        assert_eq!(got, [StatusCode::SERVICE_UNAVAILABLE; 2]);
    }

    #[tokio::test]
    async fn a_stalled_upload_body_is_cut_off() {
        async fn drain(body: Body) -> StatusCode {
            match axum::body::to_bytes(body, usize::MAX).await {
                Ok(_) => StatusCode::OK,
                Err(_) => StatusCode::BAD_REQUEST,
            }
        }
        let app = apply(
            Router::new().route("/v1/repos/o/n/objects", put(drain)),
            limits(5000, 2),
        );
        let stalled = futures_util::stream::once(async {
            tokio::time::sleep(Duration::from_millis(600)).await;
            Ok::<_, std::io::Error>(axum::body::Bytes::from_static(b"late"))
        });
        let request = Request::put("/v1/repos/o/n/objects")
            .body(Body::from_stream(stalled))
            .unwrap();
        let res = app.clone().oneshot(request).await.unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);

        let steady = futures_util::stream::iter([Ok::<_, std::io::Error>(
            axum::body::Bytes::from_static(b"quick"),
        )]);
        let request = Request::put("/v1/repos/o/n/objects")
            .body(Body::from_stream(steady))
            .unwrap();
        let res = app.oneshot(request).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn time_the_server_spends_on_a_body_is_not_a_stall() {
        use futures_util::StreamExt;
        async fn busy(body: Body) -> StatusCode {
            let mut frames = body.into_data_stream();
            frames.next().await;
            tokio::time::sleep(Duration::from_millis(400)).await;
            match frames.collect::<Vec<_>>().await.iter().all(Result::is_ok) {
                true => StatusCode::OK,
                false => StatusCode::BAD_REQUEST,
            }
        }
        let app = apply(
            Router::new().route("/v1/repos/o/n/objects", put(busy)),
            limits(5000, 2),
        );
        let chunks = futures_util::stream::once(async {
            Ok::<_, std::io::Error>(axum::body::Bytes::from_static(b"first"))
        })
        .chain(futures_util::stream::once(async {
            tokio::time::sleep(Duration::from_millis(40)).await;
            Ok(axum::body::Bytes::from_static(b"second"))
        }));
        let request = Request::put("/v1/repos/o/n/objects")
            .body(Body::from_stream(chunks))
            .unwrap();
        let res = app.oneshot(request).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
    }
}
