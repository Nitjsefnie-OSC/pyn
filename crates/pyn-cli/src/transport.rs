//! The wire a pyn server is reached over: a request in, a status, headers and a streamed body out.

use crate::route::Route;
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::Serialize;
use serde::de::DeserializeOwned;

pub use reqwest::Method;

/// The most a JSON response may hold; downloads are streamed and not bound by it.
pub const MAX_JSON_BYTES: u64 = 256 << 20;

/// Who a request speaks as.
#[derive(Clone, Debug, Default)]
pub enum Auth {
    #[default]
    Anonymous,
    Token(String),
    /// A development identity, accepted only by servers that allow it.
    DevUser(String),
}

/// A request body read while it is sent, so it is never held whole; the first send of a call takes it.
#[derive(Clone)]
pub struct Stream(Arc<Mutex<Option<Box<dyn Read + Send>>>>);

impl Stream {
    pub fn take(&self) -> Result<Box<dyn Read + Send>> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .context("a streamed request body can be sent only once")
    }
}

/// One request to the server's API, independent of how it travels.
#[derive(Clone)]
pub struct Call {
    pub method: Method,
    path: String,
    pub query: Vec<(String, String)>,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
    /// Sent instead of `body` when set.
    pub stream: Option<Stream>,
    pub auth: Auth,
    encode_error: Option<String>,
}

impl Call {
    /// Only a `Route` names the path, so a name cannot be put into it unencoded.
    pub fn new(method: Method, path: impl Into<Route>) -> Self {
        let (path, refused) = path.into().into_parts();
        Self {
            method,
            path,
            query: Vec::new(),
            headers: Vec::new(),
            body: None,
            stream: None,
            auth: Auth::Anonymous,
            encode_error: refused,
        }
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    /// Appends query pairs from a list of `(key, value)` tuples.
    pub fn query<T: Serialize>(mut self, pairs: &T) -> Self {
        match serde_json::to_value(pairs) {
            Ok(serde_json::Value::Array(items)) => {
                for item in items {
                    match &item {
                        serde_json::Value::Array(kv) if let [k, v] = kv.as_slice() => {
                            self.query.push((scalar(k), scalar(v)));
                        }
                        _ => self.encode_error = Some("query pairs must be (key, value)".into()),
                    }
                }
            }
            Ok(_) => self.encode_error = Some("query must be a list of pairs".into()),
            Err(e) => self.encode_error = Some(e.to_string()),
        }
        self
    }

    pub fn header(mut self, name: &str, value: impl Into<String>) -> Self {
        self.headers.push((name.to_ascii_lowercase(), value.into()));
        self
    }

    pub fn body(mut self, bytes: Vec<u8>) -> Self {
        self.body = Some(bytes);
        self
    }

    pub fn stream(mut self, body: impl Read + Send + 'static) -> Self {
        self.stream = Some(Stream(Arc::new(Mutex::new(Some(Box::new(body))))));
        self
    }

    pub fn json<T: Serialize>(mut self, value: &T) -> Self {
        match serde_json::to_vec(value) {
            Ok(bytes) => {
                self.body = Some(bytes);
                self.headers
                    .push(("content-type".into(), "application/json".into()));
            }
            Err(e) => self.encode_error = Some(e.to_string()),
        }
        self
    }

    pub fn bearer_auth(mut self, token: &str) -> Self {
        self.auth = Auth::Token(token.to_string());
        self
    }

    /// The first encoding failure, reported when the call is sent.
    pub fn check(&self) -> Result<()> {
        match &self.encode_error {
            Some(e) => Err(anyhow!("{e}")),
            None => Ok(()),
        }
    }
}

fn scalar(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// A server's answer: status, headers (names lowercase) and a body read on demand.
pub struct Reply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    body: Box<dyn Read + Send>,
}

impl Reply {
    pub fn new(status: u16, headers: Vec<(String, String)>, body: Box<dyn Read + Send>) -> Self {
        Self {
            status,
            headers,
            body,
        }
    }

    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        let name = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(k, _)| *k == name)
            .map(|(_, v)| v.as_str())
    }

    pub fn bytes(mut self) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        self.body
            .read_to_end(&mut out)
            .context("reading the response body")?;
        Ok(out)
    }

    /// Decodes a JSON body of at most [`MAX_JSON_BYTES`].
    pub fn json<T: DeserializeOwned>(self) -> Result<T> {
        self.json_capped(MAX_JSON_BYTES)
    }

    fn json_capped<T: DeserializeOwned>(mut self, max: u64) -> Result<T> {
        let mut bytes = Vec::new();
        (&mut self.body)
            .take(max.saturating_add(1))
            .read_to_end(&mut bytes)
            .context("reading the response body")?;
        if bytes.len() as u64 > max {
            bail!("the server's response is larger than {max} bytes; refusing to read it");
        }
        serde_json::from_slice(&bytes).context("error decoding response body")
    }

    /// The body as text, cut after `max` bytes.
    pub fn text_prefix(mut self, max: u64) -> Result<String> {
        let mut bytes = Vec::new();
        (&mut self.body)
            .take(max)
            .read_to_end(&mut bytes)
            .context("reading the response body")?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// The body as a stream, for a response read as it arrives.
    pub fn into_reader(self) -> Box<dyn Read + Send> {
        self.body
    }

    pub fn copy_to(&mut self, out: &mut dyn Write) -> Result<u64> {
        Ok(std::io::copy(&mut self.body, out)?)
    }
}

thread_local! {
    static DEADLINE: std::cell::Cell<Option<std::time::Instant>> = const { std::cell::Cell::new(None) };
}

/// Runs `f` with every request on this thread limited to `limit` in total.
pub fn within<T>(limit: std::time::Duration, f: impl FnOnce() -> T) -> T {
    let before = DEADLINE.replace(Some(std::time::Instant::now() + limit));
    let out = f();
    DEADLINE.set(before);
    out
}

/// The time left for a request, or an error once the limit of [`within`] has run out.
pub fn time_left() -> Result<Option<std::time::Duration>> {
    match DEADLINE.get() {
        None => Ok(None),
        Some(at) => {
            let left = at.saturating_duration_since(std::time::Instant::now());
            ensure!(!left.is_zero(), "the server did not answer in time");
            Ok(Some(left))
        }
    }
}

/// Carries a [`Call`] to a pyn server and returns its [`Reply`], whatever the status.
pub trait Transport: Send + Sync {
    fn send(&self, call: Call) -> Result<Reply>;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(body: &[u8]) -> Reply {
        Reply::new(
            200,
            Vec::new(),
            Box::new(std::io::Cursor::new(body.to_vec())),
        )
    }

    #[test]
    fn a_json_body_over_the_cap_is_refused_and_one_at_it_is_read() {
        let body = br#"{"a":1}"#;
        let ok: serde_json::Value = reply(body).json_capped(body.len() as u64).unwrap();
        assert_eq!(ok["a"], 1);
        let err = reply(body)
            .json_capped::<serde_json::Value>(body.len() as u64 - 1)
            .unwrap_err()
            .to_string();
        assert!(err.contains("larger than"), "{err}");
    }
}

/// A transport that answers each request with the next canned body and remembers the queries.
#[cfg(test)]
pub mod canned {
    use std::sync::{Arc, Mutex};

    use super::{Call, Reply, Transport};
    use crate::client::Api;
    use anyhow::Result;

    pub struct Canned {
        bodies: Mutex<Vec<String>>,
        pub seen: Mutex<Vec<Vec<(String, String)>>>,
    }

    struct Shared(Arc<Canned>);

    impl Transport for Shared {
        fn send(&self, call: Call) -> Result<Reply> {
            self.0.seen.lock().unwrap().push(call.query.clone());
            let body = self.0.bodies.lock().unwrap().remove(0);
            Ok(Reply::new(
                200,
                Vec::new(),
                Box::new(std::io::Cursor::new(body.into_bytes())),
            ))
        }
    }

    pub fn api_with(bodies: Vec<String>) -> (Api, Arc<Canned>) {
        let canned = Arc::new(Canned {
            bodies: Mutex::new(bodies),
            seen: Mutex::new(Vec::new()),
        });
        let api = Api {
            transport: Box::new(Shared(canned.clone())),
            base: String::new(),
            token: None,
            user: None,
            repo: Some("o/r".into()),
            branch: None,
            follows_upstream: false,
            on_git: false,
            part_size: crate::transfer::DEFAULT_PART_SIZE,
        };
        (api, canned)
    }
}
