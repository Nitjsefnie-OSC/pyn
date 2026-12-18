//! The key exchange the database connection offers. Needs no database.

#[cfg(unix)]
use std::io::{Read, Write};
#[cfg(unix)]
use std::time::Duration;

#[cfg(unix)]
use pyn_postgres::DatabaseTls;
use pyn_postgres::PgMetadataStore;
use pyn_testkit::tls::{Before, HelloServer, ProtocolVersion, Speaks, TlsServer};

/// These tests are about TLS versions and plain text, not certificate checks.
fn lenient() -> DatabaseTls {
    DatabaseTls {
        allow_unverified: true,
        ..DatabaseTls::default()
    }
}

#[tokio::test]
async fn the_client_offers_the_hybrid_group_first() {
    let server = HelloServer::start(Before::PostgresSslRequest);
    let url = format!(
        "postgres://pyn@127.0.0.1:{}/pyn?sslmode=require",
        server.port
    );
    assert!(PgMetadataStore::connect(&url, false).await.is_err());
    server.assert_hybrid_first();
}

// 0.0.0.0 reaches this machine without being a loopback address, so it stands in for another host.
#[cfg(unix)]
#[tokio::test]
async fn a_database_elsewhere_needs_tls_1_3_unless_allowed() {
    let database = TlsServer::start(Speaks::Tls12Only, Before::PostgresSslRequest);
    let url = format!("postgres://pyn@0.0.0.0:{}/pyn", database.port);
    let refused = connect(&url, lenient()).await;
    assert!(refused.contains("PYN_DATABASE_ALLOW_TLS12"), "{refused}");
    assert_eq!(database.negotiated(), None);

    let allowed = DatabaseTls {
        allow_tls12: true,
        ..lenient()
    };
    // sqlx's own handshake follows; this peer is no database, so the connection still fails afterwards.
    let past = connect(&url, allowed).await;
    assert!(!past.contains("PYN_DATABASE_"), "{past}");
    // The check only asks whether TLS is offered; the next connection is sqlx's.
    assert_eq!(database.negotiated(), None);
    assert_eq!(database.negotiated(), Some(ProtocolVersion::TLSv1_2));

    let database = TlsServer::start(Speaks::Tls13, Before::PostgresSslRequest);
    let url = format!("postgres://pyn@0.0.0.0:{}/pyn", database.port);
    let past = connect(&url, lenient()).await;
    assert!(!past.contains("PYN_DATABASE_"), "{past}");
    assert_eq!(database.negotiated(), Some(ProtocolVersion::TLSv1_3));
}

#[cfg(unix)]
#[tokio::test]
async fn a_database_elsewhere_without_tls_needs_the_opt_out() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (send, asked) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        while let Ok((mut sock, _)) = listener.accept() {
            let mut first = [0; 8];
            if sock.read_exact(&mut first).is_ok() {
                // Answer "no TLS" to an SSLRequest; anything else is a clear-text startup.
                let tls = first == [0, 0, 0, 8, 4, 210, 22, 47];
                let _ = send.send(tls);
                if tls {
                    let _ = sock.write_all(b"N");
                }
            }
        }
    });
    let url = format!("postgres://pyn@0.0.0.0:{port}/pyn");
    let refused = connect(&url, lenient()).await;
    assert!(
        refused.contains("PYN_DATABASE_ALLOW_PLAINTEXT"),
        "{refused}"
    );
    assert!(
        asked.try_iter().all(|tls| tls),
        "nothing sent in clear text"
    );

    let disabled = format!("{url}?sslmode=disable");
    let refused = connect(&disabled, lenient()).await;
    assert!(
        refused.contains("PYN_DATABASE_ALLOW_PLAINTEXT"),
        "{refused}"
    );

    let opted_out = DatabaseTls {
        allow_plaintext: true,
        ..lenient()
    };
    let past = connect(&disabled, opted_out).await;
    assert!(!past.contains("PYN_DATABASE_"), "{past}");
    assert!(asked.try_iter().any(|tls| !tls), "a clear-text startup");
}

#[cfg(unix)]
async fn connect(url: &str, tls: DatabaseTls) -> String {
    let attempt = PgMetadataStore::connect_for_pruning(url, tls);
    match tokio::time::timeout(Duration::from_secs(20), attempt).await {
        Ok(Ok(_)) => panic!("the fake database is not a database"),
        Ok(Err(e)) => e.to_string(),
        Err(_) => "timed out".to_string(),
    }
}
