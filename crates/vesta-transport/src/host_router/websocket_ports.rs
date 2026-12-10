//! Tier-1 item 8: Host WebSocket revocation, origin, codec, and connection accounting.
use super::*;
use tokio_tungstenite::tungstenite::{
    Message,
    protocol::{Role, WebSocket, frame::coding::CloseCode},
};
use vesta_control::config::{HostConfiguration, ListenerDescription};
use vesta_control::identity::Capability;
use vesta_control::machine::owners::{Actor, ServerRole};
use vesta_control::machine::roles::{Effect, Override};

type Peer = WebSocket<rustls::StreamOwned<rustls::ClientConnection, std::net::TcpStream>>;

fn upgrade_headers(auth: &str) -> String {
    format!(
        "Authorization: {auth}\r\nConnection: upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n"
    )
}

fn open_stream(host: &Host, auth: &str, path: &str) -> Result<Peer, (u16, Value)> {
    let mut wire = host.wire();
    let (status, bytes, _) = wire.raw("GET", path, &upgrade_headers(auth), b"");
    if status != 101 {
        return Err((
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        ));
    }
    let stream = wire.0.into_inner();
    let _ = stream
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(12)));
    Ok(WebSocket::from_raw_socket(stream, Role::Client, None))
}

fn read_json(peer: &mut Peer) -> Value {
    for _ in 0..12 {
        match peer.read().unwrap() {
            Message::Text(text) => return serde_json::from_str(&text).unwrap(),
            Message::Ping(_) => {
                peer.flush().unwrap();
            }
            other => panic!("expected JSON notice, got {other:?}"),
        }
    }
    panic!("too many control frames before a JSON notice");
}

fn expect_close(peer: &mut Peer, codes: &[CloseCode]) {
    for _ in 0..16 {
        match peer.read() {
            Ok(Message::Close(Some(frame))) => {
                assert!(
                    codes.contains(&frame.code),
                    "close {:?} not in {codes:?}",
                    frame.code
                );
                return;
            }
            Ok(Message::Close(None)) => panic!("close without code"),
            Ok(Message::Ping(_)) => {
                peer.flush().unwrap();
            }
            Ok(Message::Text(text)) => {
                let value: Value = serde_json::from_str(&text).unwrap();
                assert!(
                    matches!(
                        value["type"].as_str(),
                        Some("heartbeat")
                            | Some("status")
                            | Some("console.available")
                            | Some("metrics.snapshot")
                            | Some("files.available")
                            | Some("files.append")
                            | Some("resources.changed")
                            | Some("hello")
                    ),
                    "{value}"
                );
            }
            Ok(other) => panic!("expected close, got {other:?}"),
            Err(error) => panic!("read failed before close: {error}"),
        }
    }
    panic!("socket stayed open");
}

fn ready_server(host: &Host, name: &str) -> String {
    refusal_server(host, name, ServerRole::Admin)
}

fn seed_follow_file(host: &Host, server: &str) {
    let game = host
        .router
        .imports()
        .unwrap()
        .servers_root()
        .join(server)
        .join("game");
    std::fs::create_dir_all(game.join("config")).unwrap();
    std::fs::write(game.join("config/follow.txt"), b"follow-seed").unwrap();
}

/// Revoking a device, removing a role, or disabling the server closes open
/// console/files/metrics/pack streams within seconds. Upgrades without the
/// stream capability are refused.
#[test]
fn host_streams_close_on_revoke_role_removal_and_disable() {
    let host = create_host(Arc::new(FakeInstaller::default()));
    let server = ready_server(&host, "WsRevoke");
    let server_id: Uuid = server.parse().unwrap();
    let account = host
        .state
        .device(host.devices.1)
        .unwrap()
        .unwrap()
        .account_id;
    seed_follow_file(&host, &server);

    let streams = [
        format!("/v1/servers/{server}/console/stream"),
        format!("/v1/servers/{server}/files/follow?path=config/follow.txt"),
        format!("/v1/servers/{server}/metrics/stream"),
        format!("/v1/servers/{server}/realtime?installed=0"),
    ];

    for (path, capability) in [
        (
            format!("/v1/servers/{server}/console/stream"),
            Capability::ConsoleRead,
        ),
        (
            format!("/v1/servers/{server}/files/follow?path=config/follow.txt"),
            Capability::FilesRead,
        ),
        (
            format!("/v1/servers/{server}/metrics/stream"),
            Capability::MetricsView,
        ),
    ] {
        let revision = host.state.snapshot().unwrap().revision;
        host.state
            .set_server_role(
                Actor::LocalRecovery,
                server_id,
                account,
                Some(ServerRole::Admin),
                revision,
            )
            .unwrap();
        let revision = host.state.snapshot().unwrap().revision;
        host.state
            .set_capability_overrides(
                Actor::LocalRecovery,
                server_id,
                account,
                revision,
                &[Override {
                    capability: capability.id().into(),
                    effect: Effect::Deny,
                }],
            )
            .unwrap();
        let err = open_stream(&host, &host.stranger, &path).err().unwrap();
        assert_eq!(err.0, 403, "{path} {err:?}");
        assert_eq!(err.1["code"], "management_forbidden");
        let revision = host.state.snapshot().unwrap().revision;
        host.state
            .set_capability_overrides(Actor::LocalRecovery, server_id, account, revision, &[])
            .unwrap();
    }

    // Role removal closes an open console stream.
    let revision = host.state.snapshot().unwrap().revision;
    host.state
        .set_server_role(
            Actor::LocalRecovery,
            server_id,
            account,
            Some(ServerRole::Admin),
            revision,
        )
        .unwrap();
    let mut peer = open_stream(
        &host,
        &host.stranger,
        &format!("/v1/servers/{server}/console/stream"),
    )
    .unwrap();
    let _ = read_json(&mut peer);
    let before = host.state.snapshot().unwrap().auth_generation;
    let revision = host.state.snapshot().unwrap().revision;
    host.state
        .set_server_role(Actor::LocalRecovery, server_id, account, None, revision)
        .unwrap();
    let after = host.state.snapshot().unwrap().auth_generation;
    assert!(
        after > before,
        "role removal must bump auth_generation ({before} -> {after})"
    );
    assert!(
        host.state
            .effective_role(account, server_id)
            .unwrap()
            .is_none(),
        "role must be cleared"
    );
    expect_close(&mut peer, &[CloseCode::Policy, CloseCode::Away]);

    // Disable closes open streams and refuses new upgrades.
    let revision = host.state.snapshot().unwrap().revision;
    host.state
        .set_server_role(
            Actor::LocalRecovery,
            server_id,
            account,
            Some(ServerRole::Admin),
            revision,
        )
        .unwrap();
    let mut peers = Vec::new();
    for path in &streams {
        let mut peer = open_stream(&host, &host.stranger, path).expect(path);
        let _ = read_json(&mut peer);
        peers.push(peer);
    }
    let version = host.state.snapshot().unwrap().revision.to_string();
    let (status, reply) = host.call(
        "PATCH",
        &format!("/v1/servers/{server}/manage/enabled"),
        json!({"expected_version": version, "enabled": false}),
        &host.owner,
    );
    assert_eq!(status, 200, "{reply}");
    // Disabling also shuts the server's worker down, so a stream's next read
    // can fail (1011) before the access poll closes it; either way it closes,
    // and a new upgrade is refused below.
    for mut peer in peers {
        expect_close(
            &mut peer,
            &[CloseCode::Policy, CloseCode::Away, CloseCode::Error],
        );
    }
    let err = open_stream(
        &host,
        &host.stranger,
        &format!("/v1/servers/{server}/console/stream"),
    )
    .err()
    .unwrap();
    assert_eq!(err.0, 409, "{err:?}");
    assert_eq!(err.1["code"], "server_disabled");

    // Re-enable, then device revoke closes streams.
    let version = host.state.snapshot().unwrap().revision.to_string();
    let (status, reply) = host.call(
        "PATCH",
        &format!("/v1/servers/{server}/manage/enabled"),
        json!({"expected_version": version, "enabled": true}),
        &host.owner,
    );
    assert_eq!(status, 200, "{reply}");
    let mut peers = Vec::new();
    for path in &streams {
        let mut peer = open_stream(&host, &host.owner, path).expect(path);
        let _ = read_json(&mut peer);
        peers.push(peer);
    }
    let (status, _) = host.call(
        "DELETE",
        &format!("/v1/host/devices/{}", host.devices.0),
        Value::Null,
        &host.owner,
    );
    assert_eq!(status, 204);
    for mut peer in peers {
        expect_close(&mut peer, &[CloseCode::Policy, CloseCode::Away]);
    }
}

/// Browser Origin headers are refused before the upgrade completes.
#[test]
fn host_stream_browser_origins_are_refused() {
    let host = create_host(Arc::new(FakeInstaller::default()));
    let server = ready_server(&host, "WsOrigin");
    let path = format!("/v1/servers/{server}/console/stream");
    for origin in [
        "https://untrusted.invalid",
        "null",
        "https://localhost",
        "",
        "https://first.invalid\r\nOrigin: https://second.invalid",
    ] {
        let headers = format!("{}Origin: {origin}\r\n", upgrade_headers(&host.owner));
        let mut wire = host.wire();
        let (status, bytes, _) = wire.raw("GET", &path, &headers, b"");
        assert_eq!(status, 403, "{origin}");
        let problem: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        assert_eq!(
            problem["code"], "management_forbidden",
            "{origin} {problem}"
        );
        assert!(
            !wire
                .3
                .keys()
                .any(|name| name.as_str().starts_with("access-control-")),
            "{origin}"
        );
        assert!(
            !String::from_utf8_lossy(&bytes).contains(host.owner.trim_start_matches("Bearer ")),
            "{origin}: leaked bearer"
        );
    }
    let mut peer = open_stream(&host, &host.owner, &path).unwrap();
    let _ = read_json(&mut peer);
}

/// Unsolicited text/binary frames and ping floods close with 1008; oversize
/// frames close the socket.
#[test]
fn host_stream_codec_refuses_text_binary_oversize_and_ping_flood() {
    let host = create_host(Arc::new(FakeInstaller::default()));
    let server = ready_server(&host, "WsCodec");
    let path = format!("/v1/servers/{server}/console/stream");

    for message in [
        Message::Text("{\"command\":\"console\"}".into()),
        Message::Binary(vec![1]),
    ] {
        let mut peer = open_stream(&host, &host.owner, &path).unwrap();
        let _ = read_json(&mut peer);
        peer.send(message).unwrap();
        expect_close(&mut peer, &[CloseCode::Policy]);
    }

    let mut peer = open_stream(&host, &host.owner, &path).unwrap();
    let _ = read_json(&mut peer);
    peer.send(Message::Binary(vec![0; 1025])).unwrap();
    expect_close(&mut peer, &[CloseCode::Policy]);

    for message in [Message::Ping(vec![1]), Message::Pong(vec![1])] {
        let mut peer = open_stream(&host, &host.owner, &path).unwrap();
        let _ = read_json(&mut peer);
        for _ in 0..16 {
            peer.write(message.clone()).unwrap();
        }
        peer.flush().unwrap();
        let mut pongs = 0;
        loop {
            match peer.read().unwrap() {
                Message::Pong(_) => {
                    pongs += 1;
                    assert!(pongs <= 9);
                }
                Message::Close(Some(frame)) => {
                    assert_eq!(frame.code, CloseCode::Policy);
                    break;
                }
                Message::Text(_) | Message::Ping(_) => {}
                other => panic!("unexpected flood response: {other:?}"),
            }
        }
    }
}

/// An upgraded socket still counts against the Host listener connection limit.
#[test]
fn host_upgraded_socket_counts_against_listener_connection_limit() {
    let mut host = create_host(Arc::new(FakeInstaller::default()));
    let server = ready_server(&host, "WsCap");
    let path = format!("/v1/servers/{server}/console/stream");
    if let Some(transport) = host.transport.take() {
        let _ = transport.shutdown(Duration::from_secs(5));
    }
    let base = host.temp.path();
    let document = "schema-version = 1\n[paths]\nstate = 'host-state'\ngame = 'unused'\nscan-roots = ['unused']\nlaunch-definition = 'unused.toml'\n[pack]\nname = 'Host'\nversion = '1'\nrevision = 1\nminimum-revision = 1\nminecraft-version = '1.21.1'\n[pack-access]\nmode = 'minecraft'\n[listener]\nmode = 'tls'\nbind = '127.0.0.1'\nport = 25500\ncertificate = 'cert.pem'\nprivate-key = 'key.pem'\nmax-connections = 1\nmax-request-bytes = 1048576\nrequest-timeout-seconds = 30\npeer-requests-per-minute = 1000\n";
    let config =
        HostConfiguration::parse_toml(document.as_bytes(), base, std::path::Path::new("host.toml"))
            .unwrap();
    let ListenerDescription::Tls(listener) = config.listener() else {
        panic!("expected TLS listener");
    };
    host.transport = Some(
        crate::Transport::start_host(host.router.clone(), &listener.on_ephemeral_port()).unwrap(),
    );

    let mut peer = open_stream(&host, &host.owner, &path).unwrap();
    let _ = read_json(&mut peer);
    // Accept still returns a TCP socket when the cap is full, then drops it;
    // the TLS handshake is what must fail (matches the old connect() assertion).
    let addr = host.transport.as_ref().unwrap().local_addr();
    assert!(
        try_tls_connect(addr).is_err(),
        "upgrade bypassed the listener connection cap"
    );
    peer.close(None).unwrap();
    let _ = peer.read();
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    loop {
        if try_tls_connect(addr).is_ok() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "closed upgrade retained listener capacity"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn try_tls_connect(address: std::net::SocketAddr) -> std::io::Result<()> {
    use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
    use rustls_pki_types::{ServerName, pem::PemObject};
    use std::net::TcpStream;
    use std::sync::Arc;
    let mut roots = RootCertStore::empty();
    roots
        .add(
            rustls_pki_types::CertificateDer::from_pem_slice(include_bytes!(
                "../../tests/fixtures/test-only-ca.pem"
            ))
            .unwrap(),
        )
        .unwrap();
    let mut config =
        ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
    config.resumption = rustls::client::Resumption::disabled();
    let socket = TcpStream::connect_timeout(&address, Duration::from_millis(400))?;
    socket.set_read_timeout(Some(Duration::from_secs(2)))?;
    let mut stream = StreamOwned::new(
        ClientConnection::new(Arc::new(config), ServerName::try_from("localhost").unwrap())
            .unwrap(),
        socket,
    );
    while stream.conn.is_handshaking() {
        stream.conn.complete_io(&mut stream.sock)?;
    }
    Ok(())
}
