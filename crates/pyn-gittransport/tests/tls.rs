//! The key exchange the smart-HTTP and LFS client offers.

use crate::common::{connector, env};
use pyn_gittransport::exchange::list_remote_refs;
use pyn_gitwire::LsRefsOptions;
use pyn_testkit::tls::{Before, HelloServer, ProtocolVersion, Speaks, TlsServer};

#[test]
fn the_client_offers_the_hybrid_group_first() {
    let server = HelloServer::start(Before::Nothing);
    let home = tempfile::tempdir().unwrap();
    let url = format!("https://127.0.0.1:{}/repo.git", server.port);
    let listed = connector("", env(home.path()))
        .connect(&url, false)
        .and_then(|mut c| {
            list_remote_refs(&mut *c.transport, None, &LsRefsOptions::default()).map(drop)
        });
    assert!(listed.is_err());
    server.assert_hybrid_first();
}

#[test]
fn a_tls_1_2_remote_is_refused_unless_git_config_allows_it() {
    let remote = TlsServer::start(Speaks::Tls12Only, Before::Nothing);
    let home = tempfile::tempdir().unwrap();
    let base = format!("https://127.0.0.1:{}/", remote.port);
    let url = format!("{base}repo.git");
    let trust = format!("[http]\n\tsslCAInfo = {}\n", remote.ca().display()).replace('\\', "/");
    let list = |config: &str| {
        connector(config, env(home.path()))
            .connect(&url, false)
            .and_then(|mut c| {
                list_remote_refs(&mut *c.transport, None, &LsRefsOptions::default()).map(drop)
            })
            .unwrap_err()
            .to_string()
    };
    let err = list(&trust);
    assert!(err.contains("sslVersion tlsv1.2"), "{err}");
    assert_eq!(remote.negotiated(), None);

    // Scoped to this remote, the whole request goes through and the server's 404 comes back.
    let err = list(&format!(
        "{trust}[http \"{base}\"]\n\tsslVersion = tlsv1.2\n"
    ));
    assert!(err.contains("not found"), "{err}");
    assert_eq!(remote.negotiated(), Some(ProtocolVersion::TLSv1_2));

    let other = list(&format!(
        "{trust}[http \"https://elsewhere.example/\"]\n\tsslVersion = tlsv1.2\n"
    ));
    assert!(other.contains("sslVersion tlsv1.2"), "{other}");
}
