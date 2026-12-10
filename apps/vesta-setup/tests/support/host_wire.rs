//! Owned-fixture Host client: pinned TLS 1.3 (resumption disabled), JSON requests and
//! the claim/sign-in primitives. Loopback only; no Mojang, no Minecraft.
use super::*;
use rustls::pki_types::{CertificateDer, ServerName, pem::PemObject};
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpStream,
    sync::Arc,
};

pub(crate) struct HostWire(BufReader<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>);

impl HostWire {
    /// Connects to the installation's endpoint, trusting only its own certificate,
    /// and proves that certificate is the one in the receipt.
    pub(crate) fn connect(receipt: &Receipt) -> Result<Self, &'static str> {
        let cert = fs::read(receipt.answers.root.join("private/certificate.pem"))
            .map_err(|_| "fixture certificate")?;
        let certificates = CertificateDer::pem_slice_iter(&cert)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| "fixture certificate")?;
        assert_eq!(
            hex::encode(Sha256::digest(certificates[0].as_ref())),
            receipt.tls_sha256
        );
        let mut roots = rustls::RootCertStore::empty();
        for certificate in certificates {
            roots.add(certificate).map_err(|_| "fixture certificate")?;
        }
        let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|_| "fixture TLS")?
        .with_root_certificates(roots)
        .with_no_client_auth();
        config.resumption = rustls::client::Resumption::disabled();
        config.enable_early_data = false;
        let socket = TcpStream::connect_timeout(
            &([127, 0, 0, 1], receipt.answers.port).into(),
            Duration::from_secs(2),
        )
        .map_err(|_| "fixture TCP unavailable")?;
        socket
            .set_read_timeout(Some(Duration::from_secs(10)))
            .map_err(|_| "fixture socket")?;
        socket
            .set_write_timeout(Some(Duration::from_secs(10)))
            .map_err(|_| "fixture socket")?;
        let connection = rustls::ClientConnection::new(
            Arc::new(config),
            ServerName::try_from("localhost").unwrap(),
        )
        .map_err(|_| "fixture TLS")?;
        let mut stream = rustls::StreamOwned::new(connection, socket);
        while stream.conn.is_handshaking() {
            stream
                .conn
                .complete_io(&mut stream.sock)
                .map_err(|_| "fixture TLS handshake")?;
        }
        Ok(Self(BufReader::new(stream)))
    }

    /// 32 bytes bound to this exact TLS connection for the claim exchange.
    pub(crate) fn exporter(&mut self) -> [u8; 32] {
        self.0
            .get_mut()
            .conn
            .export_keying_material([0; 32], vesta_host_client::EXPORTER_LABEL, Some(b""))
            .expect("TLS 1.3 exporter")
    }

    pub(crate) fn request(
        &mut self,
        method: &str,
        path: &str,
        body: &Value,
        authorization: Option<&str>,
    ) -> Result<(u16, Value), &'static str> {
        self.request_with(method, path, body, authorization, "")
    }

    /// `headers` are complete `Name: value\r\n` lines.
    pub(crate) fn request_with(
        &mut self,
        method: &str,
        path: &str,
        body: &Value,
        authorization: Option<&str>,
        headers: &str,
    ) -> Result<(u16, Value), &'static str> {
        let bytes = if body.is_null() {
            Vec::new()
        } else {
            serde_json::to_vec(body).unwrap()
        };
        let auth = authorization
            .map(|a| format!("Authorization: {a}\r\n"))
            .unwrap_or_default();
        let stream = self.0.get_mut();
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{auth}{headers}\r\n",
            bytes.len()
        )
        .map_err(|_| "fixture TLS write")?;
        stream.write_all(&bytes).map_err(|_| "fixture TLS write")?;
        stream.flush().map_err(|_| "fixture TLS write")?;
        let mut line = String::new();
        self.0
            .read_line(&mut line)
            .map_err(|_| "fixture TLS read")?;
        let status = line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .ok_or("fixture response status")?;
        let mut length = 0usize;
        loop {
            line.clear();
            self.0
                .read_line(&mut line)
                .map_err(|_| "fixture TLS read")?;
            if line == "\r\n" || line.is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                length = value
                    .trim()
                    .parse()
                    .map_err(|_| "fixture response length")?;
            }
        }
        if length > 1 << 20 {
            return Err("fixture response bound");
        }
        let mut body = vec![0; length];
        self.0
            .read_exact(&mut body)
            .map_err(|_| "fixture TLS read")?;
        Ok((status, serde_json::from_slice(&body).unwrap_or(Value::Null)))
    }
}

/// One request on its own connection.
pub(crate) fn host_json(
    receipt: &Receipt,
    method: &str,
    path: &str,
    body: &Value,
    authorization: Option<&str>,
) -> Result<(u16, Value), &'static str> {
    HostWire::connect(receipt)?.request(method, path, body, authorization)
}

pub(crate) fn signed(key: &Ed25519KeyPair, domain: &str, payload: Value) -> String {
    vesta_host_client::encode(
        key.sign(&vesta_host_client::requests::signing_bytes(
            domain, &payload,
        ))
        .as_ref(),
    )
}

/// Sign in with an enrolled device key (no code, no Mojang) and return the bearer.
pub(crate) fn host_session(
    wire: &mut HostWire,
    host_id: &str,
    device_id: &str,
    key: &Ed25519KeyPair,
) -> String {
    let (status, challenge) = wire
        .request(
            "POST",
            "/v1/host/sessions/challenge",
            &json!({"deviceId":device_id}),
            None,
        )
        .expect("session challenge");
    assert_eq!(status, 200, "{challenge}");
    let signature = signed(
        key,
        "vesta.host.session.v1",
        json!({"hostId":host_id,"deviceId":device_id,"challengeId":challenge["challengeId"],"nonce":challenge["nonce"],"expiresAt":challenge["expiresAt"]}),
    );
    let (status, session) = wire
        .request(
            "POST",
            "/v1/host/sessions",
            &json!({"deviceId":device_id,"challengeId":challenge["challengeId"],"signature":signature}),
            None,
        )
        .expect("session");
    assert_eq!(status, 200, "{session}");
    session["session"].as_str().unwrap().to_owned()
}

/// Redeems a Host setup code on `wire` up to the account step and returns the
/// confirmed PAKE token plus the exchange id. The account proof itself needs a
/// signed-in Minecraft profile, which no owned fixture has.
pub(crate) fn pake_claim_exchange(
    wire: &mut HostWire,
    receipt: &Receipt,
    host_id: &str,
    code: &str,
    device_public: [u8; 32],
) -> (String, String) {
    use vesta_host_client::{Client, Finished, Purpose, SetupCode, Started};
    let (client, start) = Client::start(
        &SetupCode::parse(code).expect("setup code"),
        Purpose::Claim,
        None,
        host_id.to_owned(),
        device_public,
    );
    let (status, started) = wire
        .request(
            "POST",
            "/v1/host/pake/start",
            &serde_json::to_value(&start).unwrap(),
            None,
        )
        .expect("pake start");
    assert_eq!(status, 200, "{started}");
    let started: Started = serde_json::from_value(started).unwrap();
    let exchange = serde_json::to_value(&started.exchange_id)
        .unwrap()
        .as_str()
        .expect("exchange id text")
        .to_owned();
    let exporter = wire.exporter();
    let (confirmation, finish) = client
        .finish(&started, &receipt.tls_sha256, &exporter)
        .expect("pake finish input");
    let (status, finished) = wire
        .request(
            "POST",
            "/v1/host/pake/finish",
            &serde_json::to_value(finish).unwrap(),
            None,
        )
        .expect("pake finish");
    assert_eq!(status, 200, "{finished}");
    let token = confirmation
        .verify(serde_json::from_value::<Finished>(finished).unwrap())
        .expect("pake confirmation");
    (token.to_string(), exchange)
}

pub(crate) fn device_key_text(public: &[u8]) -> String {
    vesta_host_client::encode(public)
}
