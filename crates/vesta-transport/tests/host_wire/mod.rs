//! Shared Host-listener wire helpers for plumbing security ports.
//! Shared module for Host plumbing integration tests (`mod host_wire`).
#![allow(dead_code)]

use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use rustls_pki_types::{ServerName, pem::PemObject};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpStream},
    path::Path,
    sync::Arc,
    time::Duration,
};
use tempfile::TempDir;
use vesta_control::config::{HostConfiguration, ListenerDescription, TlsListener};
use vesta_control::machine::{HostState, imports::FolderBrowser};
use vesta_transport::{
    Transport, TransportShutdown, host_identity::HostIdentity, host_router::HostRouter,
};

pub const CERT: &[u8] = include_bytes!("../fixtures/test-only-server.pem");
pub const KEY: &[u8] = include_bytes!("../fixtures/test-only-server-key.pem");
pub const CA: &[u8] = include_bytes!("../fixtures/test-only-ca.pem");
pub const ROTATED_CERT: &[u8] = include_bytes!("../fixtures/test-only-rotated-server.pem");
/// Matches [`ROTATED_CERT`] (EC). Mismatched only against the original RSA [`CERT`].
pub const ROTATED_KEY: &[u8] = include_bytes!("../fixtures/test-only-mismatched-key.pem");

pub type TlsStream = StreamOwned<ClientConnection, TcpStream>;

pub struct WireReply {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

impl WireReply {
    pub fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).unwrap_or(serde_json::Value::Null)
    }

    pub fn error_code(&self) -> String {
        let value = self.json();
        value
            .pointer("/error/code")
            .or_else(|| value.get("code"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_owned()
    }

    pub fn assert_error(&self, status: u16, code: &str) {
        assert_eq!(
            self.status,
            status,
            "body={}",
            String::from_utf8_lossy(&self.body)
        );
        assert_eq!(
            self.error_code(),
            code,
            "body={}",
            String::from_utf8_lossy(&self.body)
        );
    }
}

/// Listener knobs for Host wire tests. High peer budgets by default so
/// connection-cap and keepalive cases are not rate-limited first.
#[derive(Clone, Debug)]
pub struct HostLimits {
    pub max_connections: u16,
    pub max_request_bytes: u32,
    pub request_timeout_seconds: u16,
    pub peer_requests_per_minute: u32,
    pub peer_connections_per_minute: u32,
}

impl Default for HostLimits {
    fn default() -> Self {
        Self {
            max_connections: 64,
            // TOML listener parse caps at MAX_REQUEST_BYTES (1 MiB).
            max_request_bytes: 1_048_576,
            request_timeout_seconds: 30,
            peer_requests_per_minute: 1000,
            peer_connections_per_minute: 1000,
        }
    }
}

pub struct HostFixture {
    pub temp: TempDir,
    pub transport: Option<Transport>,
    pub address: SocketAddr,
    pub state_dir: std::path::PathBuf,
}

impl HostFixture {
    pub fn start(limits: HostLimits) -> Self {
        let temp = TempDir::new().unwrap();
        let base = temp.path();
        let state_dir = base.join("host-state");
        let state = HostState::open(&state_dir, Arc::new(vesta_state::SystemClock)).unwrap();
        let identity = Arc::new(HostIdentity::new(state).unwrap());
        let router = HostRouter::new(
            identity,
            "Fixture host".into(),
            Arc::new(FolderBrowser::new(vec![], vec![state_dir.clone()]).unwrap()),
        );
        let listener = listener_with_limits(base, &limits);
        let transport = Transport::start_host(router, &listener).unwrap();
        let address = transport.local_addr();
        Self {
            temp,
            transport: Some(transport),
            address,
            state_dir,
        }
    }

    pub fn transport(&self) -> &Transport {
        self.transport.as_ref().unwrap()
    }

    pub fn stream(&self) -> TlsStream {
        connect(self.address, true).unwrap()
    }

    pub fn stream_any(&self) -> TlsStream {
        connect_any(self.address).unwrap()
    }

    pub fn request(&self, method: &str, path: &str, body: &[u8]) -> WireReply {
        let mut stream = self.stream();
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

    pub fn raw(&self, request: &[u8]) -> WireReply {
        let mut stream = self.stream();
        stream.write_all(request).unwrap();
        stream.flush().unwrap();
        read_reply(stream).unwrap()
    }

    pub fn shutdown(mut self) -> TransportShutdown {
        self.transport
            .take()
            .unwrap()
            .shutdown(Duration::from_secs(5))
            .unwrap()
    }
}

pub fn fingerprint(pem: &[u8]) -> String {
    let der = rustls_pki_types::CertificateDer::from_pem_slice(pem).unwrap();
    hex::encode(Sha256::digest(der.as_ref()))
}

pub fn peer_fingerprint(stream: &TlsStream) -> String {
    hex::encode(Sha256::digest(
        stream.conn.peer_certificates().unwrap()[0].as_ref(),
    ))
}

pub fn write_tls_material(base: &Path) {
    std::fs::write(base.join("cert.pem"), CERT).unwrap();
    std::fs::write(base.join("key.pem"), KEY).unwrap();
}

pub fn listener_with_limits(base: &Path, limits: &HostLimits) -> TlsListener {
    write_tls_material(base);
    let document = format!(
        "schema-version = 1\n\
[paths]\n\
state = 'worker-state'\n\
game = 'game'\n\
scan-roots = ['game']\n\
launch-definition = 'launch.toml'\n\
[pack]\n\
name = 'Fixture'\n\
version = '1'\n\
revision = 1\n\
minimum-revision = 1\n\
minecraft-version = '1.21.1'\n\
[pack-access]\n\
mode = 'minecraft'\n\
[listener]\n\
mode = 'tls'\n\
bind = '127.0.0.1'\n\
port = 25500\n\
certificate = 'cert.pem'\n\
private-key = 'key.pem'\n\
max-connections = {}\n\
max-request-bytes = {}\n\
request-timeout-seconds = {}\n\
peer-requests-per-minute = {}\n\
peer-connections-per-minute = {}\n",
        limits.max_connections,
        limits.max_request_bytes,
        limits.request_timeout_seconds,
        limits.peer_requests_per_minute,
        limits.peer_connections_per_minute,
    );
    let config =
        HostConfiguration::parse_toml(document.as_bytes(), base, Path::new("server.toml")).unwrap();
    let ListenerDescription::Tls(listener) = config.listener() else {
        panic!("expected TLS fixture listener");
    };
    listener.on_ephemeral_port()
}

pub fn start_host_with_limits(limits: HostLimits) -> HostFixture {
    HostFixture::start(limits)
}

pub fn connect(address: SocketAddr, trusted: bool) -> std::io::Result<TlsStream> {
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
    handshake(address, config)
}

/// Accept any server certificate (rotated fixture is self-signed).
pub fn connect_any(address: SocketAddr) -> std::io::Result<TlsStream> {
    let mut config =
        ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AcceptAny))
            .with_no_client_auth();
    config.resumption = rustls::client::Resumption::disabled();
    handshake(address, config)
}

fn handshake(address: SocketAddr, config: ClientConfig) -> std::io::Result<TlsStream> {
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

pub fn read_reply(stream: impl Read) -> std::io::Result<WireReply> {
    read_buffered_reply(&mut BufReader::new(stream))
}

pub fn read_buffered_reply(reader: &mut impl BufRead) -> std::io::Result<WireReply> {
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let status = line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| std::io::Error::other("no HTTP status"))?;
    let mut headers = BTreeMap::new();
    loop {
        line.clear();
        reader.read_line(&mut line)?;
        if line == "\r\n" {
            break;
        }
        if line.is_empty() {
            return Err(std::io::Error::other("short HTTP headers"));
        }
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| std::io::Error::other("invalid HTTP header"))?;
        headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
    }
    assert!(
        !headers
            .keys()
            .any(|name| name.starts_with("access-control-")),
        "CORS must be absent"
    );
    let size: usize = if status == 204 || status == 304 || (100..200).contains(&status) {
        0
    } else {
        headers.get("content-length").unwrap().parse().unwrap()
    };
    assert!(size <= 16 * 1024 * 1024);
    let mut body = vec![0; size];
    reader.read_exact(&mut body)?;
    Ok(WireReply {
        status,
        headers,
        body,
    })
}

#[derive(Debug)]
struct AcceptAny;

impl rustls::client::danger::ServerCertVerifier for AcceptAny {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls_pki_types::CertificateDer<'_>,
        _intermediates: &[rustls_pki_types::CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls_pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls_pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls_pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}
