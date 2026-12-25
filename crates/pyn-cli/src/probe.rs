//! Telling a pyn server from a git host for an `http(s)` clone address: ask the pyn API, fall back to git.

use std::time::Duration;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const TIMEOUT: Duration = Duration::from_secs(30);
const MAX_DOCUMENT: u64 = 16 << 20;
/// A route every pyn server documents in its public OpenAPI document.
const MARKER_PATH: &str = "/v1/registration";

/// What the probe of `<server>/openapi.json` found.
#[derive(Debug, PartialEq, Eq)]
pub enum Probe {
    PynServer,
    /// An answer that is not a pyn server's: a 404, another status or another document.
    NotPyn,
    /// No answer: refused, unreachable, timed out, or a server error.
    Failed(String),
}

#[derive(Debug, PartialEq, Eq)]
pub enum Host {
    Pyn,
    /// `inconclusive` carries why the probe gave no answer; unless git then answers there, that is the failure.
    Git {
        inconclusive: Option<String>,
    },
}

pub fn decide(probe: Probe) -> Host {
    match probe {
        Probe::PynServer => Host::Pyn,
        Probe::NotPyn => Host::Git { inconclusive: None },
        Probe::Failed(why) => Host::Git {
            inconclusive: Some(why),
        },
    }
}

/// Whether `body` is the OpenAPI document of a pyn server.
pub fn is_pyn_document(body: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v.get("paths")?.get(MARKER_PATH).cloned())
        .is_some()
}

/// Asks `server` for its OpenAPI document through git's `http.proxy` when set, then directly if that got no
/// answer: the pyn API client does not read `http.proxy`, so a pyn server may be reachable only without it.
pub fn run(server: &str, proxy: Option<&str>) -> Probe {
    match ask(server, proxy) {
        Probe::Failed(why) if proxy.is_some_and(|p| !p.is_empty()) => match ask(server, None) {
            Probe::PynServer => Probe::PynServer,
            _ => Probe::Failed(why),
        },
        answer => answer,
    }
}

/// `None` follows the proxy environment variables, an empty `proxy` turns proxies off.
fn ask(server: &str, proxy: Option<&str>) -> Probe {
    let Ok(mut url) =
        reqwest::Url::parse(&format!("{}/openapi.json", server.trim_end_matches('/')))
    else {
        return Probe::NotPyn;
    };
    let _ = url.set_username("");
    let _ = url.set_password(None);
    let mut builder = reqwest::blocking::Client::builder();
    match proxy {
        None => {}
        Some("") => builder = builder.no_proxy(),
        Some(p) => match reqwest::Proxy::all(p) {
            Ok(p) => {
                let env = pyn_gittransport::Env::process();
                let excepted = env.no_proxy().and_then(reqwest::NoProxy::from_string);
                builder = builder.proxy(p.no_proxy(excepted));
            }
            Err(_) => return Probe::Failed("invalid http.proxy".into()),
        },
    }
    let client = match builder
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(TIMEOUT)
        .tls_version_min(reqwest::tls::Version::TLS_1_3)
        .build()
    {
        Ok(c) => c,
        Err(e) => return Probe::Failed(e.to_string()),
    };
    match client.get(url).send() {
        Ok(r) if r.status().is_server_error() => {
            let status = r.status();
            // A pyn server that is not set up yet refuses this route too, naming why.
            if r.json::<pyn_proto::ErrorBody>()
                .is_ok_and(|e| e.code == "not_initialised")
            {
                Probe::PynServer
            } else {
                Probe::Failed(format!("server returned {status}"))
            }
        }
        Ok(r) if r.status().is_success() => {
            use std::io::Read;
            let mut bytes = Vec::new();
            let body = match r.take(MAX_DOCUMENT).read_to_end(&mut bytes) {
                Ok(_) => String::from_utf8_lossy(&bytes).into_owned(),
                Err(e) => return Probe::Failed(e.to_string()),
            };
            if is_pyn_document(&body) {
                Probe::PynServer
            } else {
                Probe::NotPyn
            }
        }
        Ok(_) => Probe::NotPyn,
        Err(e) => Probe::Failed(e.without_url().to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_pyn_document_or_a_failed_probe_changes_the_route() {
        assert_eq!(decide(Probe::PynServer), Host::Pyn);
        assert_eq!(decide(Probe::NotPyn), Host::Git { inconclusive: None });
        assert_eq!(
            decide(Probe::Failed("timed out".into())),
            Host::Git {
                inconclusive: Some("timed out".into())
            }
        );
    }

    #[test]
    fn a_pyn_document_names_a_pyn_route() {
        assert!(is_pyn_document(
            r#"{"openapi":"3.1.0","paths":{"/v1/registration":{}}}"#
        ));
        assert!(!is_pyn_document(
            r#"{"openapi":"3.1.0","paths":{"/pets":{}}}"#
        ));
        assert!(!is_pyn_document("<html>not found</html>"));
        assert!(!is_pyn_document("{}"));
    }
}
