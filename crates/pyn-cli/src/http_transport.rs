//! The HTTP transport: the server's API over blocking HTTP(S).

use std::io::Cursor;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result};
use pyn_gittransport::operation::{self, OPERATION_ID_HEADER};
use pyn_proto as api;
use reqwest::blocking::{Body, Client, RequestBuilder};
use reqwest::header::{HeaderMap, HeaderValue};
use reqwest::redirect::Policy;
use reqwest::{StatusCode, Url};

use crate::approvals::NotApproved;
use crate::plaintext::{self, Refused};
use crate::stall::{self, Failed, Progress, Watched};
use crate::transport::{Auth, Call, Reply, Transport};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// For a command that can go on without the server.
pub const SHORT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Limits the wait for a response and each read of a body, not the whole transfer, so large downloads proceed.
const STALL_TIMEOUT: Duration = Duration::from_secs(120);
/// A body over this is watched for progress, as sending it may take longer than the limit.
const WATCHED_BODY: usize = 256 * 1024;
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
    /// Without a timeout of its own, for watched sends; built when first needed.
    patient: OnceLock<Client>,
    connect_limit: Duration,
    stall: Duration,
    operation: fn() -> String,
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
        let http = client(limit, Some(STALL_TIMEOUT))?;
        let blocked = match plaintext::refusal(&base) {
            Ok(refused) => refused.map(Blocked::Plaintext),
            Err(e) => Some(Blocked::Unapproved(e.downcast::<NotApproved>()?)),
        };
        Ok(Self {
            http,
            patient: OnceLock::new(),
            connect_limit: limit,
            stall: STALL_TIMEOUT,
            operation: operation::current,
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

fn client(connect_limit: Duration, timeout: Option<Duration>) -> Result<Client> {
    let builder = Client::builder();
    // reqwest's 30 s default drops the connection while a busy server leaves a push unread; `STALL_TIMEOUT` governs.
    #[cfg(any(target_os = "android", target_os = "fuchsia", target_os = "linux"))]
    let builder = builder.tcp_user_timeout(None);
    builder
        .connect_timeout(connect_limit)
        .timeout(timeout)
        .redirect(redirects())
        .tls_version_min(reqwest::tls::Version::TLS_1_3)
        .build()
        .context("setting up the HTTP client")
}

fn sensitive(value: &str) -> Result<HeaderValue> {
    let mut v = HeaderValue::from_str(value)?;
    v.set_sensitive(true);
    Ok(v)
}

/// What is sent with a request besides its address.
enum Payload {
    None,
    Small(Vec<u8>),
    Large(Vec<u8>),
    Stream(Box<dyn std::io::Read + Send>),
}

impl HttpTransport {
    /// The request without its body; `query` is left out when a redirect already names the whole address.
    fn request(
        &self,
        http: &Client,
        call: &Call,
        url: &str,
        query: bool,
    ) -> Result<RequestBuilder> {
        let mut req = http
            .request(call.method.clone(), url)
            .header(OPERATION_ID_HEADER, (self.operation)());
        if query && !call.query.is_empty() {
            req = req.query(&call.query);
        }
        for (name, value) in &call.headers {
            req = req.header(name, value);
        }
        req = match &call.auth {
            Auth::Token(token) => req.header(
                reqwest::header::AUTHORIZATION,
                sensitive(&format!("Bearer {token}"))?,
            ),
            Auth::DevUser(user) => req.header(api::DEV_USER_HEADER, sensitive(user)?),
            Auth::Anonymous => req,
        };
        if let Some(left) = crate::transport::time_left()? {
            req = req.timeout(left);
        }
        Ok(req)
    }

    fn failed(&self, e: reqwest::Error) -> anyhow::Error {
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
            e.context(Unreachable { message, offline })
        } else if offline.is_some() {
            self.no_answer(e, offline)
        } else {
            e
        }
    }

    fn no_answer(&self, e: anyhow::Error, offline: Option<&'static str>) -> anyhow::Error {
        let message = format!("the pyn server at {} did not answer", shown(&self.base));
        e.context(Unreachable { message, offline })
    }

    fn patient(&self) -> Result<&Client> {
        if let Some(http) = self.patient.get() {
            return Ok(http);
        }
        let http = client(self.connect_limit, None)?;
        Ok(self.patient.get_or_init(|| http))
    }

    /// Sends a large or streamed body, following a 307 or 308 for bytes held here, which reqwest cannot replay.
    fn send_watched(&self, call: &Call, url: String, mut payload: Payload) -> Result<Reply> {
        let http = self.patient()?;
        let mut url = Url::parse(&url).ok();
        let mut target = format!("{}{}", self.base, call.path());
        let mut query = true;
        let mut hops = 0;
        loop {
            let progress = Progress::new();
            let mut req = self.request(http, call, &target, query)?;
            let held = match std::mem::replace(&mut payload, Payload::None) {
                Payload::Large(bytes) => {
                    let bytes: Arc<[u8]> = bytes.into();
                    let len = bytes.len() as u64;
                    let reader = Watched::new(Cursor::new(bytes.clone()), progress.clone());
                    req = req.body(Body::sized(reader, len));
                    Some(bytes)
                }
                Payload::Stream(stream) => {
                    req = req.body(Body::new(Watched::new(stream, progress.clone())));
                    None
                }
                Payload::Small(_) | Payload::None => None,
            };
            let head = match stall::send(req, &progress, self.stall) {
                Ok(head) => head,
                // reqwest loses an answer given before a read body was sent, so ask again with one held whole.
                Err(Failed::Http(e)) if e.is_body() && held.is_some() => {
                    let body = held.map(|bytes| bytes.to_vec()).unwrap_or_default();
                    let again = self.request(&self.http, call, &target, query)?.body(body);
                    let resp = again.send().map_err(|_| self.failed(e))?;
                    let (status, headers) = (resp.status(), resp.headers().clone());
                    return Ok(reply(status, &headers, Box::new(resp)));
                }
                Err(Failed::Http(e)) => return Err(self.failed(e)),
                Err(Failed::Stalled) => {
                    let why = format!("no progress for {} s", self.stall.as_secs());
                    let timed_out = std::io::Error::new(std::io::ErrorKind::TimedOut, why);
                    return Err(self.no_answer(timed_out.into(), Some("no answer in time")));
                }
            };
            if let (Some(bytes), 307 | 308) = (held, head.status.as_u16())
                && hops < MAX_REDIRECTS
                && let Some(from) = url.take()
                && let Some(to) = head
                    .headers
                    .get(reqwest::header::LOCATION)
                    .and_then(|l| l.to_str().ok())
                    .and_then(|l| from.join(l).ok())
                && stays_on_host(&from, &to)
            {
                target = to.to_string();
                query = false;
                url = Some(to);
                payload = Payload::Large(bytes.to_vec());
                hops += 1;
                continue;
            }
            return Ok(reply(head.status, &head.headers, head.body));
        }
    }
}

fn reply(status: StatusCode, headers: &HeaderMap, body: Box<dyn std::io::Read + Send>) -> Reply {
    let headers = headers
        .iter()
        .filter_map(|(k, v)| Some((k.as_str().to_string(), v.to_str().ok()?.to_string())))
        .collect();
    Reply::new(status.as_u16(), headers, body)
}

impl Transport for HttpTransport {
    fn send(&self, mut call: Call) -> Result<Reply> {
        match &self.blocked {
            Some(Blocked::Plaintext(refused)) => return Err(refused.clone().into()),
            Some(Blocked::Unapproved(not)) => return Err(not.clone().into()),
            None => {}
        }
        call.check()?;
        let url = format!("{}{}", self.base, call.path());
        let payload = match (call.stream.take(), call.body.take()) {
            (Some(stream), _) => Payload::Stream(stream.take()?),
            (None, Some(body)) if body.len() > WATCHED_BODY => Payload::Large(body),
            (None, Some(body)) => Payload::Small(body),
            (None, None) => Payload::None,
        };
        if matches!(payload, Payload::Large(_) | Payload::Stream(_)) {
            return self.send_watched(&call, url, payload);
        }
        let mut req = self.request(&self.http, &call, &url, true)?;
        if let Payload::Small(body) = payload {
            req = req.body(body);
        }
        let resp = req.send().map_err(|e| self.failed(e))?;
        let (status, headers) = (resp.status(), resp.headers().clone());
        Ok(reply(status, &headers, Box::new(resp)))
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
                let mut head = Vec::new();
                let mut buf = [0u8; 4096];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut buf) {
                        Ok(n) if n > 0 => head.extend_from_slice(&buf[..n]),
                        _ => break,
                    }
                }
                *seen.lock().unwrap() = String::from_utf8_lossy(&head).to_lowercase();
                hits.fetch_add(1, Ordering::SeqCst);
                let _ = stream.write_all(reply.as_bytes());
                // Closing with body bytes unread resets the connection on Windows.
                let _ = stream.shutdown(std::net::Shutdown::Write);
                std::thread::spawn(move || std::io::copy(&mut stream, &mut std::io::sink()));
            }
        });
        port
    }

    #[test]
    fn every_request_of_a_command_names_the_same_operation() {
        let seen = Arc::new(std::sync::Mutex::new(String::new()));
        let ok = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let port = serve(ok.into(), Arc::new(AtomicUsize::new(0)), seen.clone());
        let mut http = HttpTransport::new(format!("http://127.0.0.1:{port}")).unwrap();
        // The process's id is renewed by other tests.
        http.operation = || "one-command".into();
        let sent = "x-operation-id: one-command\r\n";
        let get = Call::new(reqwest::Method::GET, "/v1/me");
        let push = Call::new(reqwest::Method::POST, "/v1/pack").stream(Cursor::new(vec![b'y'; 8]));
        for call in [get, push] {
            http.send(call).unwrap();
            assert!(seen.lock().unwrap().contains(sent), "{sent}");
        }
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
    fn a_stalled_stream_closes_its_pipe() {
        let deaf = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = deaf.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let _held: Vec<_> = deaf.incoming().collect();
        });
        let mut http = HttpTransport::new(format!("http://127.0.0.1:{port}")).unwrap();
        http.stall = Duration::from_millis(500);
        let (reader, mut writer) = std::io::pipe().unwrap();
        let (tx, written) = std::sync::mpsc::channel();
        std::thread::spawn(move || tx.send(writer.write_all(&vec![0; 64 << 20])));
        let out = http.send(Call::new(reqwest::Method::POST, "/v1/push").stream(reader));
        let err = out.err().unwrap();
        assert!(err.downcast_ref::<Unreachable>().unwrap().offline.is_some());
        let written = written.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(written.unwrap_err().kind(), std::io::ErrorKind::BrokenPipe);
    }

    /// Gives one byte at a time, `gap` apart.
    struct Trickle {
        left: usize,
        gap: Duration,
    }

    impl Read for Trickle {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.left == 0 {
                return Ok(0);
            }
            std::thread::sleep(self.gap);
            self.left -= 1;
            buf[0] = b'x';
            Ok(1)
        }
    }

    /// Longer than reqwest's own 30 s limit on unacknowledged data, so the test cannot be shorter.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_server_busy_past_thirty_seconds_does_not_cut_an_upload() {
        const SIZE: usize = 32 << 20;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let mut stream = listener.accept().unwrap().0;
            std::thread::sleep(Duration::from_secs(45));
            let mut seen = Vec::new();
            let mut buf = vec![0u8; 1 << 16];
            while !seen.ends_with(b"0\r\n\r\n") {
                let n = stream.read(&mut buf).unwrap();
                if n == 0 {
                    return;
                }
                seen.extend_from_slice(&buf[..n]);
                seen.drain(..seen.len().saturating_sub(5));
            }
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\ndone");
        });
        let http = HttpTransport::new(format!("http://127.0.0.1:{port}")).unwrap();
        let body = std::io::Cursor::new(vec![b'x'; SIZE]);
        let call = Call::new(reqwest::Method::POST, "/v1/pack").stream(body);
        let mut answer = String::new();
        let mut reply = http.send(call).unwrap().into_reader();
        reply.read_to_string(&mut answer).unwrap();
        assert_eq!(answer, "done");
    }

    #[test]
    fn a_body_that_keeps_moving_outlasts_the_limit_and_silence_does_not() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let mut stream = listener.accept().unwrap().0;
            let mut seen = Vec::new();
            let mut buf = [0u8; 4096];
            while !seen.ends_with(b"0\r\n\r\n") {
                let n = stream.read(&mut buf).unwrap();
                seen.extend_from_slice(&buf[..n]);
            }
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\ndone");
            // The second connection is never answered.
            let _held = listener.accept();
            std::thread::sleep(Duration::from_secs(10));
        });
        let mut http = HttpTransport::new(format!("http://127.0.0.1:{port}")).unwrap();
        http.stall = Duration::from_millis(600);
        let call = |left| {
            let gap = Duration::from_millis(150);
            Call::new(reqwest::Method::POST, "/v1/pack").stream(Trickle { left, gap })
        };
        let mut body = String::new();
        let mut reply = http.send(call(10)).unwrap().into_reader();
        reply.read_to_string(&mut body).unwrap();
        assert_eq!(body, "done");

        let begun = std::time::Instant::now();
        let err = http.send(call(1)).err().unwrap();
        assert!(err.downcast_ref::<Unreachable>().unwrap().offline.is_some());
        assert!(begun.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_stalled_upload_is_sent_again() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(AtomicUsize::new(0));
        let counted = hits.clone();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for stream in listener.incoming() {
                held.push(stream.unwrap());
                counted.fetch_add(1, Ordering::SeqCst);
            }
        });
        let mut http = HttpTransport::new(format!("http://127.0.0.1:{port}")).unwrap();
        http.stall = Duration::from_millis(300);
        let api = crate::client::Api {
            transport: Box::new(http),
            base: String::new(),
            token: None,
            user: None,
            repo: None,
            branch: None,
            follows_upstream: false,
            on_git: false,
            part_size: crate::transfer::DEFAULT_PART_SIZE,
        };
        let call = Call::new(reqwest::Method::PUT, "/v1/blobs").body(vec![b'y'; 8 << 20]);
        assert!(crate::transfer::send_retrying(&api, call).is_err());
        assert_eq!(hits.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn a_large_body_follows_a_redirect_that_keeps_its_method() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let size = WATCHED_BODY + 1;
        let server = std::thread::spawn(move || {
            let mut lines = Vec::new();
            for answer in [
                "307 Temporary Redirect\r\nLocation: /moved\r\nContent-Length: 0",
                "200 OK\r\nContent-Length: 0",
            ] {
                let mut stream = listener.accept().unwrap().0;
                let (mut seen, mut buf) = (Vec::new(), [0u8; 4096]);
                while seen.iter().filter(|b| **b == b'y').count() < size {
                    let n = stream.read(&mut buf).unwrap();
                    assert!(n > 0, "the body was cut short");
                    seen.extend_from_slice(&buf[..n]);
                }
                let line = String::from_utf8_lossy(&seen);
                lines.push(line.lines().next().unwrap_or_default().to_string());
                let reply = format!("HTTP/1.1 {answer}\r\nConnection: close\r\n\r\n");
                stream.write_all(reply.as_bytes()).unwrap();
            }
            lines
        });
        let http = HttpTransport::new(format!("http://127.0.0.1:{port}")).unwrap();
        let call = Call::new(reqwest::Method::POST, "/v1/push").body(vec![b'y'; size]);
        assert_eq!(http.send(call).unwrap().status, 200);
        assert_eq!(
            server.join().unwrap(),
            ["POST /v1/push HTTP/1.1", "POST /moved HTTP/1.1"]
        );
    }

    #[test]
    fn an_answer_given_without_reading_a_large_body_is_returned() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                std::thread::spawn(move || {
                    let mut buf = [0u8; 4096];
                    let _ = stream.read(&mut buf);
                    let _ = stream.write_all(
                        b"HTTP/1.1 403 Forbidden\r\nContent-Length: 2\r\nConnection: close\r\n\r\nno",
                    );
                    let _ = stream.shutdown(std::net::Shutdown::Write);
                    std::thread::sleep(Duration::from_millis(500));
                });
            }
        });
        let http = HttpTransport::new(format!("http://127.0.0.1:{port}")).unwrap();
        for _ in 0..10 {
            let call = Call::new(reqwest::Method::POST, "/v1/push").body(vec![b'y'; 8 << 20]);
            let reply = http.send(call).unwrap();
            assert_eq!(reply.status, 403);
            assert_eq!(reply.bytes().unwrap(), b"no");
        }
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
