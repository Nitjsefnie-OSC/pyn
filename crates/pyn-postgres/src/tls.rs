//! TLS rules for the database connection: a database on another machine needs TLS, and TLS 1.3 unless allowed.
//!
//! sqlx cannot set a minimum protocol version, so a handshake of our own checks the database before sqlx connects.

use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use pyn_core::{PynError, Result};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, aws_lc_rs};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};
use sqlx::postgres::{PgConnectOptions, PgSslMode};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const SSL_REQUEST: [u8; 8] = [0, 0, 0, 8, 4, 210, 22, 47];

/// How far the connection to a database on another machine may fall short of TLS 1.3.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DatabaseTls {
    pub allow_tls12: bool,
    pub allow_plaintext: bool,
    pub allow_unverified: bool,
}

fn storage(message: impl Into<String>) -> PynError {
    PynError::Storage(message.into())
}

/// The `hostaddr` sqlx would connect to instead of the host name.
fn hostaddr(url: &str) -> Option<String> {
    url.split_once('?')
        .and_then(|(_, query)| {
            query
                .split('&')
                .rev()
                .find_map(|pair| pair.strip_prefix("hostaddr="))
        })
        .map(str::to_string)
        .or_else(|| std::env::var("PGHOSTADDR").ok())
}

/// A database on another machine, as the address and port to reach it, with the options sqlx would use.
struct Remote {
    options: PgConnectOptions,
    address: String,
}

/// `None` for a local socket or loopback address, and for a URL sqlx itself will reject.
fn remote(url: &str) -> Option<Remote> {
    let options = PgConnectOptions::from_str(url).ok()?;
    if options.get_socket().is_some() || options.get_host().starts_with('/') {
        return None;
    }
    let address = hostaddr(url).unwrap_or_else(|| {
        let host = options.get_host();
        host.trim_start_matches('[')
            .trim_end_matches(']')
            .to_string()
    });
    (!pyn_tls::is_loopback_host(&address)).then_some(Remote { options, address })
}

/// The part of the rules that needs no network: another machine needs TLS and a verified certificate, each with an opt-out.
pub fn check_url(url: &str, tls: DatabaseTls) -> std::result::Result<(), String> {
    match remote(url) {
        Some(r)
            if !tls.allow_plaintext && matches!(r.options.get_ssl_mode(), PgSslMode::Disable) =>
        {
            Err("the database is on another machine and sslmode=disable turns TLS off; remove it, or set PYN_DATABASE_ALLOW_PLAINTEXT=true to connect without TLS".into())
        }
        Some(_) if !tls.allow_unverified && unverified_remote(url, tls) => {
            Err("the database is on another machine and its TLS certificate would not be verified, so the peer is not authenticated; use sslmode=verify-full (with sslrootcert for a private authority) in PYN_DATABASE_URL, or set PYN_DATABASE_ALLOW_UNVERIFIED=true to keep the encrypted but unauthenticated connection".into())
        }
        _ => Ok(()),
    }
}

/// A database on another machine whose certificate sqlx will not verify: below `verify-ca`, TLS is on.
pub fn unverified_remote(url: &str, tls: DatabaseTls) -> bool {
    remote(url).is_some_and(|r| match r.options.get_ssl_mode() {
        PgSslMode::Require => true,
        PgSslMode::Prefer | PgSslMode::Allow => !tls.allow_plaintext,
        _ => false,
    })
}

fn warn_unverified_once() {
    static WARNED: std::sync::Once = std::sync::Once::new();
    WARNED.call_once(|| {
        tracing::warn!(
            "the database is on another machine and its TLS certificate is not verified, so the connection is encrypted but the peer is not authenticated; use sslmode=verify-full with sslrootcert in PYN_DATABASE_URL"
        );
    });
}

/// The URL to give sqlx, after checking what the database offers; local databases are returned untouched.
pub(crate) async fn secured_url(url: &str, tls: DatabaseTls) -> Result<String> {
    check_url(url, tls).map_err(storage)?;
    if unverified_remote(url, tls) {
        warn_unverified_once();
    }
    let Some(remote) = remote(url) else {
        return Ok(url.to_string());
    };
    let mode = remote.options.get_ssl_mode();
    let upgrade = !tls.allow_plaintext && matches!(mode, PgSslMode::Prefer | PgSslMode::Allow);
    // sqlx treats `allow` as no TLS at all.
    let no_tls = !upgrade && matches!(mode, PgSslMode::Disable | PgSslMode::Allow);
    if !no_tls {
        let required = upgrade || !matches!(mode, PgSslMode::Prefer);
        check_offer(&remote, tls.allow_tls12, required).await?;
    }
    if !upgrade {
        return Ok(url.to_string());
    }
    // The last sslmode in the query wins.
    let join = if url.contains('?') { '&' } else { '?' };
    Ok(format!("{url}{join}sslmode=require"))
}

async fn check_offer(remote: &Remote, allow_tls12: bool, required: bool) -> Result<()> {
    tokio::time::timeout(PROBE_TIMEOUT, offer(remote, allow_tls12, required))
        .await
        .map_err(|_| storage("the database did not answer the TLS check in time"))?
}

async fn offer(remote: &Remote, allow_tls12: bool, required: bool) -> Result<()> {
    let unreachable = |e: std::io::Error| storage(format!("cannot reach the database: {e}"));
    let port = remote.options.get_port();
    let mut tcp = TcpStream::connect((remote.address.as_str(), port))
        .await
        .map_err(unreachable)?;
    tcp.write_all(&SSL_REQUEST).await.map_err(unreachable)?;
    let mut answer = [0];
    tcp.read_exact(&mut answer).await.map_err(unreachable)?;
    if answer != *b"S" {
        return if required {
            Err(storage(
                "the database offers no TLS; set PYN_DATABASE_ALLOW_PLAINTEXT=true to connect to it without",
            ))
        } else {
            Ok(())
        };
    }
    if allow_tls12 {
        return Ok(());
    }
    let host = remote.options.get_host();
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let name = ServerName::try_from(host.to_string())
        .map_err(|_| storage("the database host name is not valid"))?;
    let provider = Arc::new(aws_lc_rs::default_provider());
    let config = ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| storage(format!("TLS setup failed: {e}")))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(VersionOnly(provider)))
        .with_no_client_auth();
    match TlsConnector::from(Arc::new(config))
        .connect(name, tcp)
        .await
    {
        Ok(mut stream) => {
            let _ = stream.shutdown().await;
            Ok(())
        }
        Err(e) if pyn_tls::version_refused(&e) => Err(storage(
            "the database offers no TLS 1.3; set PYN_DATABASE_ALLOW_TLS12=true to allow TLS 1.2",
        )),
        Err(e) => Err(storage(format!("the database TLS handshake failed: {e}"))),
    }
}

/// Accepts any certificate: this handshake only learns the protocol version and carries no data. sqlx verifies
/// the certificate of the real connections as `sslmode` says.
#[derive(Debug)]
struct VersionOnly(Arc<CryptoProvider>);

impl ServerCertVerifier for VersionOnly {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        let algorithms = &self.0.signature_verification_algorithms;
        rustls::crypto::verify_tls12_signature(message, cert, dss, algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        let algorithms = &self.0.signature_verification_algorithms;
        rustls::crypto::verify_tls13_signature(message, cert, dss, algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sockets_and_loopback_are_local() {
        for url in [
            "postgres://u:p@localhost/pyn",
            "postgres://u:p@LOCALHOST:5433/pyn",
            "postgres://u:p@127.0.0.1:5432/pyn?sslmode=disable",
            "postgres://u:p@127.8.9.1/pyn",
            "postgres://u:p@[::1]:5432/pyn",
            "postgres:///pyn?host=/var/run/postgresql",
            "postgres://u@%2Fvar%2Frun%2Fpostgresql/pyn",
            "postgres://u:p@db.example.com/pyn?hostaddr=127.0.0.1",
        ] {
            assert!(remote(url).is_none(), "{url}");
        }
    }

    #[test]
    fn everything_else_is_another_machine() {
        for url in [
            "postgres://u:p@db:5432/pyn",
            "postgres://u:p@10.0.0.5/pyn",
            "postgres://u:p@[fd00::5]/pyn",
            "postgres://u:p@localhost/pyn?host=db.example.com",
            "postgres://u:p@localhost/pyn?hostaddr=10.0.0.5",
        ] {
            assert!(remote(url).is_some(), "{url}");
        }
    }

    #[test]
    fn disable_needs_the_opt_out_only_for_another_machine() {
        let strict = DatabaseTls::default();
        let url = "postgres://u:hunter2@db/pyn?sslmode=disable";
        let err = check_url(url, strict).unwrap_err();
        assert!(err.contains("PYN_DATABASE_ALLOW_PLAINTEXT"), "{err}");
        assert!(!err.contains("hunter2"));
        let allowed = DatabaseTls {
            allow_plaintext: true,
            ..strict
        };
        assert!(check_url(url, allowed).is_ok());
        assert!(check_url("postgres://u@localhost/pyn?sslmode=disable", strict).is_ok());
    }

    #[test]
    fn only_unverified_remote_urls_warn() {
        let strict = DatabaseTls::default();
        for url in [
            "postgres://u:p@db/pyn",
            "postgres://u:p@db/pyn?sslmode=prefer",
            "postgres://u:p@db/pyn?sslmode=require",
            "postgres://u:p@db/pyn?sslmode=require&sslrootcert=/ca.crt",
        ] {
            assert!(unverified_remote(url, strict), "{url}");
        }
        for url in [
            "postgres://u:p@db/pyn?sslmode=verify-ca",
            "postgres://u:p@db/pyn?sslmode=verify-full&sslrootcert=/ca.crt",
            "postgres://u:p@db/pyn?sslmode=disable",
            "postgres://u:p@localhost/pyn",
            "postgres://u:p@[::1]/pyn?sslmode=require",
            "postgres:///pyn?host=/var/run/postgresql",
        ] {
            assert!(!unverified_remote(url, strict), "{url}");
        }
        let plain = DatabaseTls {
            allow_plaintext: true,
            ..strict
        };
        assert!(!unverified_remote("postgres://u:p@db/pyn", plain));
        assert!(unverified_remote(
            "postgres://u:p@db/pyn?sslmode=require",
            plain
        ));
    }

    #[test]
    fn an_unverified_remote_needs_the_opt_out() {
        let strict = DatabaseTls::default();
        for url in [
            "postgres://u:hunter2@db/pyn",
            "postgres://u:hunter2@db/pyn?sslmode=require",
        ] {
            let err = check_url(url, strict).unwrap_err();
            assert!(err.contains("PYN_DATABASE_ALLOW_UNVERIFIED"), "{err}");
            assert!(err.contains("sslmode=verify-full"), "{err}");
            assert!(!err.contains("hunter2"));
            let allowed = DatabaseTls {
                allow_unverified: true,
                ..strict
            };
            assert!(check_url(url, allowed).is_ok());
        }
        for url in [
            "postgres://u:p@db/pyn?sslmode=verify-full&sslrootcert=/ca.crt",
            "postgres://u:p@localhost/pyn?sslmode=require",
            "postgres:///pyn?host=/var/run/postgresql",
        ] {
            assert!(check_url(url, strict).is_ok(), "{url}");
        }
    }

    #[tokio::test]
    async fn a_local_url_is_left_alone() {
        let url = "postgres://u:p@127.0.0.1:1/pyn";
        let secured = secured_url(url, DatabaseTls::default()).await.unwrap();
        assert_eq!(secured, url);
    }
}
