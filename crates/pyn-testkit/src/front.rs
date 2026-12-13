//! A stand-in for a proxy in front of a test server: it records each request's body, refuses a body over its cap with
//! a bare 413 as Cloudflare or nginx would, and fails chosen requests with a 502.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use axum::body::Body;
use axum::extract::Request;
use axum::http::{StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

/// One request as the front saw it.
#[derive(Debug, Clone)]
pub struct Seen {
    pub method: String,
    pub path: String,
    pub size: usize,
    /// SHA-256 hex of the body.
    pub digest: String,
    pub status: u16,
}

#[derive(Default)]
struct Failing {
    suffix: String,
    pass: usize,
    fail: usize,
}

/// Inactive until configured, so other tests keep streaming bodies.
#[derive(Default)]
pub struct Front {
    active: AtomicBool,
    cap: Mutex<Option<usize>>,
    failing: Mutex<Option<Failing>>,
    seen: Mutex<Vec<Seen>>,
    holding: Mutex<Option<String>>,
    held: AtomicUsize,
}

fn bare(status: StatusCode) -> Response {
    let text = format!("<html><body><h1>{status}</h1></body></html>");
    (status, [(header::CONTENT_TYPE, "text/html")], text).into_response()
}

impl Front {
    /// Starts recording requests.
    pub fn record(&self) {
        self.active.store(true, Ordering::SeqCst);
    }

    /// Refuses bodies over `bytes` with a 413 that carries no server error body.
    pub fn cap(&self, bytes: Option<usize>) {
        *self.cap.lock().unwrap() = bytes;
        self.record();
    }

    /// Lets the first `pass` requests whose path ends with `suffix` through, then answers the next `fail` with 502.
    pub fn fail(&self, suffix: &str, pass: usize, fail: usize) {
        *self.failing.lock().unwrap() = Some(Failing {
            suffix: suffix.to_string(),
            pass,
            fail,
        });
        self.record();
    }

    /// Keeps every request whose path contains `part` waiting until [`Front::let_go`].
    pub fn hold(&self, part: &str) {
        *self.holding.lock().unwrap() = Some(part.to_string());
        self.record();
    }

    pub fn let_go(&self) {
        *self.holding.lock().unwrap() = None;
    }

    /// Blocks until a request is being held.
    pub fn wait_held(&self) {
        while self.held.load(Ordering::SeqCst) == 0 {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    async fn wait_while_held(&self, path: &str) {
        let holds = || {
            let part = self.holding.lock().unwrap();
            part.as_ref().is_some_and(|part| path.contains(part))
        };
        while holds() {
            self.held.store(1, Ordering::SeqCst);
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    pub fn stop_failing(&self) {
        *self.failing.lock().unwrap() = None;
    }

    /// The requests seen since the last call, oldest first.
    pub fn take(&self) -> Vec<Seen> {
        std::mem::take(&mut *self.seen.lock().unwrap())
    }

    fn refusal(&self, path: &str, size: usize) -> Option<StatusCode> {
        if self.cap.lock().unwrap().is_some_and(|cap| size > cap) {
            return Some(StatusCode::PAYLOAD_TOO_LARGE);
        }
        let mut failing = self.failing.lock().unwrap();
        let f = failing.as_mut().filter(|f| path.ends_with(&f.suffix))?;
        if f.pass > 0 {
            f.pass -= 1;
            return None;
        }
        (f.fail > 0).then(|| {
            f.fail -= 1;
            StatusCode::BAD_GATEWAY
        })
    }

    /// The middleware: `axum::middleware::from_fn(move |req, next| front.clone().handle(req, next))`.
    pub async fn handle(&self, req: Request, next: Next) -> Response {
        if !self.active.load(Ordering::SeqCst) {
            return next.run(req).await;
        }
        self.wait_while_held(req.uri().path()).await;
        let (parts, body) = req.into_parts();
        let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        let mut seen = Seen {
            method: parts.method.to_string(),
            path: parts.uri.path().to_string(),
            size: bytes.len(),
            digest: crate::lfssrv::sha256_hex(&bytes),
            status: 0,
        };
        let response = match self.refusal(&seen.path, seen.size) {
            Some(status) => bare(status),
            None => {
                next.run(Request::from_parts(parts, Body::from(bytes)))
                    .await
            }
        };
        seen.status = response.status().as_u16();
        self.seen.lock().unwrap().push(seen);
        response
    }
}
