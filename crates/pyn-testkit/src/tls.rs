//! TLS peers for tests: one that reads a client's ClientHello, and one that handshakes with chosen versions.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

pub use rustls::ProtocolVersion;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::{ServerConfig, ServerConnection};

pub const X25519MLKEM768: u16 = 0x11ec;
pub const X25519: u16 = 0x001d;
pub const SECP256R1: u16 = 0x0017;
pub const SECP384R1: u16 = 0x0018;

/// What the client says before TLS starts.
#[derive(Debug, Clone, Copy)]
pub enum Before {
    Nothing,
    PostgresSslRequest,
    SmtpStartTls,
}

/// The key exchange groups a ClientHello lists and those it sends key shares for, in its order.
#[derive(Debug)]
pub struct Offer {
    pub groups: Vec<u16>,
    pub shares: Vec<u16>,
}

pub struct HelloServer {
    pub port: u16,
    offer: Receiver<std::io::Result<Offer>>,
}

impl HelloServer {
    pub fn start(before: Before) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (send, offer) = channel();
        std::thread::spawn(move || {
            let read = listener.accept().and_then(|(sock, _)| serve(sock, before));
            let _ = send.send(read);
        });
        Self { port, offer }
    }

    /// Panics unless the client offered the hybrid group first and kept the classical ones. Call after the client failed.
    pub fn assert_hybrid_first(self) {
        let offer = self
            .offer
            .recv_timeout(Duration::from_secs(10))
            .expect("no client connected")
            .expect("no ClientHello");
        assert_eq!(
            offer.groups,
            [X25519MLKEM768, SECP384R1, X25519, SECP256R1],
            "supported_groups"
        );
        // The classical share that rides along is the library's choice among the offered groups.
        assert_eq!(offer.shares.len(), 2, "key_share");
        assert_eq!(offer.shares[0], X25519MLKEM768, "key_share");
        assert!(
            [SECP384R1, X25519, SECP256R1].contains(&offer.shares[1]),
            "key_share"
        );
    }
}

fn prelude(sock: &mut TcpStream, before: Before) -> std::io::Result<()> {
    sock.set_read_timeout(Some(Duration::from_secs(10)))?;
    match before {
        Before::Nothing => {}
        Before::PostgresSslRequest => {
            sock.read_exact(&mut [0; 8])?;
            sock.write_all(b"S")?;
        }
        Before::SmtpStartTls => {
            let mut lines = BufReader::new(sock.try_clone()?);
            sock.write_all(b"220 test ESMTP\r\n")?;
            lines.read_line(&mut String::new())?;
            sock.write_all(b"250-test\r\n250 STARTTLS\r\n")?;
            lines.read_line(&mut String::new())?;
            sock.write_all(b"220 go ahead\r\n")?;
        }
    }
    Ok(())
}

/// The protocol versions a `TlsServer` accepts.
#[derive(Debug, Clone, Copy)]
pub enum Speaks {
    Tls12Only,
    Tls13,
}

fn openssl(dir: &Path, args: &str) {
    let out = Command::new("openssl")
        .current_dir(dir)
        .args(args.split(' '))
        .output()
        .expect("the openssl command is needed for these tests");
    assert!(
        out.status.success(),
        "openssl {args}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A server with a certificate for 127.0.0.1 from its own authority. It answers any HTTP request with 404.
pub struct TlsServer {
    pub port: u16,
    pki: tempfile::TempDir,
    negotiated: Receiver<Option<ProtocolVersion>>,
}

impl TlsServer {
    pub fn start(speaks: Speaks, before: Before) -> Self {
        let pki = tempfile::tempdir().unwrap();
        let dir = pki.path();
        std::fs::write(
            dir.join("leaf.cnf"),
            "subjectAltName=IP:127.0.0.1\nbasicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth\n",
        )
        .unwrap();
        let ec = "-newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes";
        openssl(
            dir,
            &format!("req -x509 {ec} -keyout ca.key -out ca.pem -subj /CN=ca.test -days 2"),
        );
        openssl(
            dir,
            &format!("req -new {ec} -keyout leaf.key -out leaf.csr -subj /CN=leaf.test"),
        );
        openssl(
            dir,
            "x509 -req -in leaf.csr -CA ca.pem -CAkey ca.key -CAcreateserial -out leaf.pem -days 2 -extfile leaf.cnf",
        );
        let cert = CertificateDer::from_pem_file(dir.join("leaf.pem")).unwrap();
        let key = PrivateKeyDer::from_pem_file(dir.join("leaf.key")).unwrap();
        let versions: &[_] = match speaks {
            Speaks::Tls12Only => &[&rustls::version::TLS12],
            Speaks::Tls13 => &[&rustls::version::TLS13],
        };
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let config = Arc::new(
            ServerConfig::builder_with_provider(provider)
                .with_protocol_versions(versions)
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![cert], key)
                .unwrap(),
        );
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (send, negotiated) = channel();
        std::thread::spawn(move || {
            while let Ok((sock, _)) = listener.accept() {
                let (config, send) = (config.clone(), send.clone());
                std::thread::spawn(move || handshake(sock, before, config, &send));
            }
        });
        Self {
            port,
            pki,
            negotiated,
        }
    }

    pub fn ca(&self) -> PathBuf {
        self.pki.path().join("ca.pem")
    }

    /// The version chosen for the next connection, even one the client then dropped; `None` when none was agreed.
    pub fn negotiated(&self) -> Option<ProtocolVersion> {
        self.negotiated
            .recv_timeout(Duration::from_secs(10))
            .expect("no client connected")
    }
}

fn handshake(
    mut sock: TcpStream,
    before: Before,
    config: Arc<ServerConfig>,
    send: &std::sync::mpsc::Sender<Option<ProtocolVersion>>,
) {
    if prelude(&mut sock, before).is_err() {
        return;
    }
    let mut tls = ServerConnection::new(config).unwrap();
    while tls.is_handshaking() {
        if tls.complete_io(&mut sock).is_err() {
            break;
        }
    }
    let _ = send.send(tls.protocol_version());
    if !tls.is_handshaking() {
        let mut stream = rustls::Stream::new(&mut tls, &mut sock);
        if stream.read(&mut [0; 4096]).is_ok_and(|n| n > 0) {
            let _ = stream.write_all(
                b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
            );
            tls.send_close_notify();
            let _ = tls.complete_io(&mut sock);
        }
    }
}

fn serve(mut sock: TcpStream, before: Before) -> std::io::Result<Offer> {
    prelude(&mut sock, before)?;
    let mut message = Vec::new();
    // A handshake message may span records: 1 type byte and 3 length bytes, then the body.
    while message.len() < 4
        || message.len() < 4 + u32::from_be_bytes([0, message[1], message[2], message[3]]) as usize
    {
        let mut header = [0; 5];
        sock.read_exact(&mut header)?;
        assert_eq!(header[0], 22, "not a TLS handshake record");
        let mut body = vec![0; usize::from(u16::from_be_bytes([header[3], header[4]]))];
        sock.read_exact(&mut body)?;
        message.extend(body);
    }
    Ok(parse(&message))
}

fn take<'a>(rest: &mut &'a [u8], n: usize) -> &'a [u8] {
    let (head, tail) = rest.split_at(n);
    *rest = tail;
    head
}

fn int(rest: &mut &[u8], bytes: usize) -> usize {
    take(rest, bytes)
        .iter()
        .fold(0, |n, b| n << 8 | usize::from(*b))
}

fn parse(message: &[u8]) -> Offer {
    let mut rest = message;
    assert_eq!(int(&mut rest, 1), 1, "not a ClientHello");
    take(&mut rest, 3 + 2 + 32);
    for length_bytes in [1, 2, 1] {
        let n = int(&mut rest, length_bytes);
        take(&mut rest, n);
    }
    let mut offer = Offer {
        groups: Vec::new(),
        shares: Vec::new(),
    };
    let n = int(&mut rest, 2);
    let mut extensions = take(&mut rest, n);
    while !extensions.is_empty() {
        let kind = int(&mut extensions, 2);
        let n = int(&mut extensions, 2);
        let mut data = take(&mut extensions, n);
        match kind {
            10 => {
                take(&mut data, 2);
                while !data.is_empty() {
                    offer.groups.push(int(&mut data, 2) as u16);
                }
            }
            51 => {
                take(&mut data, 2);
                while !data.is_empty() {
                    offer.shares.push(int(&mut data, 2) as u16);
                    let n = int(&mut data, 2);
                    take(&mut data, n);
                }
            }
            _ => {}
        }
    }
    offer
}
