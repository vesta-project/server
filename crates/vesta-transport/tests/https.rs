//! Host listener and update-health probe over real TLS. Standalone per-server
//! HTTPS composition was retired; Host-relevant coverage lives here and in
//! `host_router` unit fixtures.
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use rustls_pki_types::{ServerName, pem::PemObject};
use sha2::{Digest, Sha256};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpStream},
    path::Path,
    sync::Arc,
    time::Duration,
};
use tempfile::TempDir;
use vesta_control::config::TlsListener;
use vesta_control::machine::{HostState, imports::FolderBrowser};
use vesta_transport::{
    Transport, TransportShutdown, host_identity::HostIdentity, host_router::HostRouter,
};

const CERT: &[u8] = include_bytes!("fixtures/test-only-server.pem");
const KEY: &[u8] = include_bytes!("fixtures/test-only-server-key.pem");
const CA: &[u8] = include_bytes!("fixtures/test-only-ca.pem");
const ROTATED_CERT: &[u8] = include_bytes!("fixtures/test-only-rotated-server.pem");
const ROTATED_KEY: &[u8] = include_bytes!("fixtures/test-only-mismatched-key.pem");
const PROBE_PATH: &str = "/v1/setup/update-health";

type TlsStream = StreamOwned<ClientConnection, TcpStream>;

struct WireReply {
    status: u16,
    body: Vec<u8>,
}
impl WireReply {
    fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).unwrap_or(serde_json::Value::Null)
    }
}

fn fingerprint(pem: &[u8]) -> String {
    let der = rustls_pki_types::CertificateDer::from_pem_slice(pem).unwrap();
    hex::encode(Sha256::digest(der.as_ref()))
}

fn connect(address: SocketAddr, trusted: bool) -> std::io::Result<TlsStream> {
    let mut roots = RootCertStore::empty();
    if trusted {
        roots
            .add(rustls_pki_types::CertificateDer::from_pem_slice(CA).unwrap())
            .unwrap();
    }
    let mut config =
        ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
    config.resumption = rustls::client::Resumption::disabled();
    let socket = TcpStream::connect(address)?;
    socket.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut stream = StreamOwned::new(
        ClientConnection::new(Arc::new(config), ServerName::try_from("localhost").unwrap())
            .unwrap(),
        socket,
    );
    while stream.conn.is_handshaking() {
        stream.conn.complete_io(&mut stream.sock)?;
    }
    Ok(stream)
}

fn read_reply(stream: impl Read) -> std::io::Result<WireReply> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let status = line
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| std::io::Error::other("status"))?
        .parse()
        .map_err(std::io::Error::other)?;
    let mut len = 0usize;
    loop {
        line.clear();
        reader.read_line(&mut line)?;
        if line == "\r\n" {
            break;
        }
        if let Some((_, v)) = line.split_once(':')
            && line.to_ascii_lowercase().starts_with("content-length:")
        {
            len = v.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0; len];
    reader.read_exact(&mut body)?;
    Ok(WireReply { status, body })
}

fn request(address: SocketAddr, method: &str, path: &str, body: &[u8]) -> WireReply {
    let mut stream = connect(address, true).unwrap();
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .unwrap();
    stream.write_all(body).unwrap();
    stream.flush().unwrap();
    read_reply(stream).unwrap()
}

fn write_tls_material(base: &Path) {
    std::fs::write(base.join("cert.pem"), CERT).unwrap();
    std::fs::write(base.join("key.pem"), KEY).unwrap();
}

fn host_listener(base: &Path) -> TlsListener {
    write_tls_material(base);
    TlsListener::host(
        "127.0.0.1".parse().unwrap(),
        25500,
        base.join("cert.pem"),
        base.join("key.pem"),
    )
    .unwrap()
    .on_ephemeral_port()
}

fn start_host(base: &Path) -> (Transport, SocketAddr) {
    let state =
        HostState::open(base.join("host-state"), Arc::new(vesta_state::SystemClock)).unwrap();
    let identity = Arc::new(HostIdentity::new(state).unwrap());
    let router = HostRouter::new(
        identity,
        "Fixture host".into(),
        Arc::new(FolderBrowser::new(vec![], vec![base.join("host-state")]).unwrap()),
    );
    let transport = Transport::start_host(router, &host_listener(base)).unwrap();
    let address = transport.local_addr();
    (transport, address)
}

fn probe_transport(base: &Path) -> (Transport, SocketAddr, String) {
    let pin = fingerprint(CERT);
    let listener = host_listener(base);
    let data = vesta_transport::LocalUpdateProbe {
        protocol: 1,
        nonce: "1".repeat(32),
        manifest_sha256: "2".repeat(64),
        tls_sha256: pin.clone(),
        observation: vesta_control::onboarding::consumer::Observation {
            installation_id: "3".repeat(32),
            server_id: "00000000-0000-4000-8000-000000000001".into(),
            state_schema: vesta_state::CURRENT_SCHEMA_VERSION,
            supervisor_ipc: 1,
            configuration_sha256: "4".repeat(64),
            launch_sha256: "5".repeat(64),
        },
    };
    let transport = Transport::start_local_probe(data, &listener, &pin).unwrap();
    let address = transport.local_addr();
    (transport, address, pin)
}

#[test]
fn update_probe_replayed_nonce_is_refused_after_first_success() {
    let temp = TempDir::new().unwrap();
    let (transport, address, pin) = probe_transport(temp.path());
    let first = request(address, "GET", PROBE_PATH, b"");
    assert_eq!(first.status, 200);
    assert_eq!(first.json()["health"]["scope"]["tls_sha256"], pin);
    for _ in 0..2 {
        let replay = request(address, "GET", PROBE_PATH, b"");
        assert_eq!(replay.status, 410);
        assert_eq!(replay.json()["error"], "probe_consumed");
    }
    assert!(matches!(
        transport.shutdown(Duration::from_secs(5)).unwrap(),
        TransportShutdown::Complete
    ));
}

#[test]
fn update_probe_is_pinned_loopback_tls_and_has_no_management_or_mutation_routes() {
    let temp = TempDir::new().unwrap();
    let pin = fingerprint(CERT);
    let listener = host_listener(temp.path());
    let data = || vesta_transport::LocalUpdateProbe {
        protocol: 1,
        nonce: "1".repeat(32),
        manifest_sha256: "2".repeat(64),
        tls_sha256: pin.clone(),
        observation: vesta_control::onboarding::consumer::Observation {
            installation_id: "3".repeat(32),
            server_id: "00000000-0000-4000-8000-000000000001".into(),
            state_schema: vesta_state::CURRENT_SCHEMA_VERSION,
            supervisor_ipc: 1,
            configuration_sha256: "4".repeat(64),
            launch_sha256: "5".repeat(64),
        },
    };
    assert!(Transport::start_local_probe(data(), &listener, &"0".repeat(64)).is_err());
    let transport = Transport::start_local_probe(data(), &listener, &pin).unwrap();
    let address = transport.local_addr();
    let reply = request(address, "GET", PROBE_PATH, b"");
    assert_eq!(reply.status, 200);
    assert_eq!(reply.json()["nonce"], "1".repeat(32));
    assert_eq!(reply.json()["health"]["scope"]["tls_sha256"], pin);
    for path in [
        "/api/v3/setup/claim",
        "/api/v3/setup/apply",
        "/api/v3/manage/session",
        "/api/v3/manage/lifecycle/start",
        "/v1/host/discovery",
    ] {
        assert_eq!(request(address, "POST", path, b"{}").status, 404);
    }
    assert_eq!(
        request(address, "GET", "/v1/setup/update-health?unexpected=1", b"").status,
        400
    );
    assert_eq!(
        request(address, "GET", PROBE_PATH, b"unexpected").status,
        400
    );
    assert!(matches!(
        transport.shutdown(Duration::from_secs(5)).unwrap(),
        TransportShutdown::Complete
    ));
}

#[test]
fn host_discovery_answers_over_tls_and_refuses_untrusted_clients() {
    let temp = TempDir::new().unwrap();
    let (transport, address) = start_host(temp.path());
    let reply = request(address, "GET", "/v1/host/discovery", b"");
    assert_eq!(reply.status, 200);
    assert_eq!(reply.json()["protocol"], "host-v1");
    assert_eq!(reply.json()["contractId"], "vesta-api-v1");
    assert_eq!(reply.json()["fingerprint"], fingerprint(CERT));
    assert!(connect(address, false).is_err());
    assert!(matches!(
        transport.shutdown(Duration::from_secs(5)).unwrap(),
        TransportShutdown::Complete
    ));
}

#[test]
fn missing_or_invalid_tls_material_never_generates_trust_or_binds() {
    let temp = TempDir::new().unwrap();
    let base = temp.path();
    let state =
        HostState::open(base.join("host-state"), Arc::new(vesta_state::SystemClock)).unwrap();
    let identity = Arc::new(HostIdentity::new(state).unwrap());
    let router = HostRouter::new(
        identity,
        "Fixture host".into(),
        Arc::new(FolderBrowser::new(vec![], vec![base.join("host-state")]).unwrap()),
    );
    std::fs::write(base.join("cert.pem"), CERT).unwrap();
    std::fs::write(base.join("key.pem"), ROTATED_KEY).unwrap();
    let listener = TlsListener::host(
        "127.0.0.1".parse().unwrap(),
        25500,
        base.join("cert.pem"),
        base.join("key.pem"),
    )
    .unwrap()
    .on_ephemeral_port();
    assert!(Transport::start_host(router, &listener).is_err());
    assert!(!base.join("generated-cert.pem").exists());
}

#[test]
fn tls_reload_retains_identity_when_replacement_is_invalid() {
    let temp = TempDir::new().unwrap();
    let (transport, address) = start_host(temp.path());
    let before = transport.tls_fingerprint().unwrap();
    // A half-installed pair: the rotated certificate with the old key.
    // (ROTATED_KEY belongs to ROTATED_CERT, so that pair would be valid.)
    std::fs::write(temp.path().join("cert.pem"), ROTATED_CERT).unwrap();
    assert!(transport.reload_tls().is_err());
    assert!(transport.last_tls_reload_error().is_some());
    assert_eq!(transport.tls_fingerprint().unwrap(), before);
    let reply = request(address, "GET", "/v1/host/discovery", b"");
    assert_eq!(reply.status, 200);
    assert_eq!(reply.json()["fingerprint"], before);
    assert!(matches!(
        transport.shutdown(Duration::from_secs(5)).unwrap(),
        TransportShutdown::Complete
    ));
}
