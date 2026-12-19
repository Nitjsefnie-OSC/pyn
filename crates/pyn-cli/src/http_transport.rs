//! The HTTP transport: the server's API over blocking HTTP(S).

use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{Context, Result};
use pyn_proto as api;
use reqwest::Url;
use reqwest::blocking::Client;
use reqwest::header::HeaderValue;
use reqwest::redirect::Policy;

use crate::approvals::NotApproved;
use crate::plaintext::{self, Refused};
use crate::transport::{Auth, Call, Reply, Transport};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// For a command that can go on without the server.
pub const SHORT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Limits the wait for a response and each read of a body, not the whole transfer, so large downloads proceed.
const STALL_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_REDIRECTS: usize = 10;

/// Where this run's server address came from, to say how to change it when it cannot be reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    Flag,
    Env,
    Workspace,
    UserConfig,
    Default,
    CloneAddress,
}

static ORIGIN: OnceLock<Origin> = OnceLock::new();

pub fn set_origin(origin: Origin) {
    let _ = ORIGIN.set(origin);
}

/// The server could not be connected to, or did not answer. Says where its address came from.
#[derive(Debug)]
pub struct Unreachable {
    message: String,
    /// Why, when no server answers there; `None` for one that does, and for an address that is not one.
    pub offline: Option<&'static str>,
}

impl std::fmt::Display for Unreachable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// The address without a user name and password.
fn shown(base: &str) -> String {
    match Url::parse(base) {
        Ok(mut url) if !url.username().is_empty() || url.password().is_some() => {
            let _ = url.set_username("");
            let _ = url.set_password(None);
            url.as_str().trim_end_matches('/').to_string()
        }
        _ => base.to_string(),
    }
}

fn unreachable(base: &str, origin: Option<Origin>) -> String {
    let shown = shown(base);
    const SAVE: &str = "`pyn config set --global server <url>`";
    let how = match origin {
        Some(Origin::Flag) => {
            format!(" (from --server); correct the flag, or save the address with {SAVE}")
        }
        Some(Origin::Env) => " (from PYN_SERVER); correct or unset that variable".to_string(),
        Some(Origin::Workspace) => " (from this workspace's settings); change it with \
             `pyn config set server <url>`"
            .to_string(),
        Some(Origin::UserConfig) => {
            format!(" (from your user configuration); change it with {SAVE}")
        }
        Some(Origin::Default) => {
            format!(" (the default, as none is configured); set yours with {SAVE}")
        }
        Some(Origin::CloneAddress) => " (from the clone address); check the address".to_string(),
        None => format!("; change it with {SAVE}"),
    };
    format!("cannot connect to the pyn server at {shown}{how}")
}

/// Why no server answered the request, or `None` for any other failure, such as one of TLS.
fn offline_cause(error: &reqwest::Error) -> Option<&'static str> {
    use std::io::ErrorKind::*;
    if error.is_timeout() {
        return Some("no answer in time");
    }
    if !error.is_connect() {
        return None;
    }
    let mut current = Some(error as &(dyn std::error::Error + 'static));
    while let Some(e) = current {
        match e.downcast_ref::<std::io::Error>().map(|e| e.kind()) {
            Some(ConnectionRefused) => return Some("connection refused"),
            Some(HostUnreachable | NetworkUnreachable | NetworkDown) => {
                return Some("host or network unreachable");
            }
            // The connector's error has no public type.
            None if e.to_string() == "dns error" => return Some("server name not found"),
            _ => current = e.source(),
        }
    }
    None
}

/// Why every request is refused before it is made.
#[derive(Clone)]
enum Blocked {
    Plaintext(Refused),
    Unapproved(NotApproved),
}

pub struct HttpTransport {
    http: Client,
    base: String,
    blocked: Option<Blocked>,
}

/// Whether a redirect keeps to the same host (and may only upgrade to https), so credentials never travel elsewhere.
fn stays_on_host(from: &Url, to: &Url) -> bool {
    from.host_str() == to.host_str()
        && ((from.scheme() == to.scheme()
            && from.port_or_known_default() == to.port_or_known_default())
            || (from.scheme() == "http" && to.scheme() == "https"))
}

fn redirects() -> Policy {
    Policy::custom(|attempt| {
        let same = attempt
            .previous()
            .last()
            .is_some_and(|from| stays_on_host(from, attempt.url()));
        if attempt.previous().len() >= MAX_REDIRECTS || !same {
            attempt.stop()
        } else {
            attempt.follow()
        }
    })
}

impl HttpTransport {
    pub fn new(base: String) -> Result<Self> {
        Self::connecting_within(base, CONNECT_TIMEOUT)
    }

    pub fn connecting_within(base: String, limit: Duration) -> Result<Self> {
        let http = Client::builder()
            .connect_timeout(limit)
            .timeout(STALL_TIMEOUT)
            .redirect(redirects())
            .tls_version_min(reqwest::tls::Version::TLS_1_3)
            .build()
            .context("setting up the HTTP client")?;
        let blocked = match plaintext::refusal(&base) {
            Ok(refused) => refused.map(Blocked::Plaintext),
            Err(e) => Some(Blocked::Unapproved(e.downcast::<NotApproved>()?)),
        };
        Ok(Self {
            http,
            base,
            blocked,
        })
    }

    /// Refuses every request with `why`: the server is one the folder named and the person has not approved.
    pub fn blocked_by(mut self, why: NotApproved) -> Self {
        self.blocked = Some(Blocked::Unapproved(why));
        self
    }
}

fn sensitive(value: &str) -> Result<HeaderValue> {
    let mut v = HeaderValue::from_str(value)?;
    v.set_sensitive(true);
    Ok(v)
}

impl Transport for HttpTransport {
    fn send(&self, call: Call) -> Result<Reply> {
        match &self.blocked {
            Some(Blocked::Plaintext(refused)) => return Err(refused.clone().into()),
            Some(Blocked::Unapproved(not)) => return Err(not.clone().into()),
            None => {}
        }
        call.check()?;
        let url = format!("{}{}", self.base, call.path());
        let mut req = self.http.request(call.method, url);
        if !call.query.is_empty() {
            req = req.query(&call.query);
        }
        for (name, value) in call.headers {
            req = req.header(name, value);
        }
        req = match call.auth {
            Auth::Token(token) => req.header(
                reqwest::header::AUTHORIZATION,
                sensitive(&format!("Bearer {token}"))?,
            ),
            Auth::DevUser(user) => req.header(api::DEV_USER_HEADER, sensitive(&user)?),
            Auth::Anonymous => req,
        };
        if let Some(stream) = call.stream {
            req = req.body(reqwest::blocking::Body::new(stream.take()?));
        } else if let Some(body) = call.body {
            req = req.body(body);
        }
        if let Some(left) = crate::transport::time_left()? {
            req = req.timeout(left);
        }
        let resp = req.send().map_err(|e| {
            let refused = pyn_tls::version_refused(&e);
            // A builder error here is an address no request can be made to, such as one without `http://`.
            let unreached = e.is_connect() || e.is_builder();
            let offline = offline_cause(&e);
            let hide = unreached || offline.is_some();
            let mut e = anyhow::Error::from(if hide { e.without_url() } else { e });
            if refused {
                e = e.context("the server offers no TLS 1.3, which pyn requires; the proxy in front of it must enable it");
            }
            if unreached {
                let message = unreachable(&self.base, ORIGIN.get().copied());
                e = e.context(Unreachable { message, offline });
            } else if offline.is_some() {
                let message = format!("the pyn server at {} did not answer", shown(&self.base));
                e = e.context(Unreachable { message, offline });
            }
            e
        })?;
        let status = resp.status().as_u16();
        let headers = resp
            .headers()
            .iter()
            .filter_map(|(k, v)| Some((k.as_str().to_string(), v.to_str().ok()?.to_string())))
            .collect();
        Ok(Reply::new(status, headers, Box::new(resp)))
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn redirects_stay_on_the_host() {
        let cases = [
            ("http://a.example/x", "http://a.example/y", true),
            ("http://a.example/x", "https://a.example/y", true),
            ("https://a.example/x", "http://a.example/y", false),
            ("http://a.example/x", "http://b.example/y", false),
            ("http://a.example:80/x", "http://a.example:8080/y", false),
            ("http://127.0.0.1:1/x", "http://localhost:1/y", false),
        ];
        for (from, to, want) in cases {
            assert_eq!(stays_on_host(&url(from), &url(to)), want, "{from} {to}");
        }
    }

    fn serve(reply: String, hits: Arc<AtomicUsize>, seen: Arc<std::sync::Mutex<String>>) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                *seen.lock().unwrap() = String::from_utf8_lossy(&buf[..n]).to_lowercase();
                hits.fetch_add(1, Ordering::SeqCst);
                let _ = stream.write_all(reply.as_bytes());
            }
        });
        port
    }

    #[test]
    fn a_request_within_a_limit_gives_up_when_it_runs_out() {
        let silent = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = silent.local_addr().unwrap().port();
        let http = HttpTransport::new(format!("http://127.0.0.1:{port}")).unwrap();
        let begun = std::time::Instant::now();
        let out = crate::transport::within(std::time::Duration::from_millis(300), || {
            http.send(Call::new(reqwest::Method::GET, "/v1/me"))
        });
        let err = out.err().unwrap();
        assert!(err.downcast_ref::<Unreachable>().unwrap().offline.is_some());
        assert!(begun.elapsed() < std::time::Duration::from_secs(5));
    }

    #[test]
    fn credentials_are_not_sent_to_another_host_after_a_redirect() {
        let hits = Arc::new(AtomicUsize::new(0));
        let seen = Arc::new(std::sync::Mutex::new(String::new()));
        let other = serve(
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}".to_owned(),
            hits.clone(),
            seen.clone(),
        );
        let first_hits = Arc::new(AtomicUsize::new(0));
        let first = serve(
            format!(
                "HTTP/1.1 302 Found\r\nLocation: http://localhost:{other}/steal\r\nContent-Length: 0\r\n\r\n"
            ),
            first_hits.clone(),
            Arc::new(std::sync::Mutex::new(String::new())),
        );
        let http = HttpTransport::new(format!("http://127.0.0.1:{first}")).unwrap();
        let call = Call::new(reqwest::Method::GET, "/v1/me").bearer_auth("secret-token");
        let reply = http.send(call).unwrap();
        assert_eq!(reply.status, 302);
        assert_eq!(first_hits.load(Ordering::SeqCst), 1);
        assert_eq!(hits.load(Ordering::SeqCst), 0, "{}", seen.lock().unwrap());
    }
}
