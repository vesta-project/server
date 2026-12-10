//! Item 5: TLS version floor, reload failure matrix, rotation success, hash-only.
mod host_wire;

use host_wire::{
    CERT, HostLimits, KEY, ROTATED_CERT, ROTATED_KEY, connect, fingerprint, peer_fingerprint,
    read_reply, start_host_with_limits, write_tls_material,
};
use std::{
    io::{Read, Write},
    net::TcpStream,
    sync::Arc,
    time::Duration,
};
use tempfile::TempDir;
use vesta_control::config::TlsListener;
use vesta_control::machine::{HostState, imports::FolderBrowser};
use vesta_transport::{
    Transport, TransportError, host_identity::HostIdentity, host_router::HostRouter,
};

#[test]
fn tls_below_12_is_rejected_and_mismatched_key_fails_start() {
    let f = start_host_with_limits(HostLimits::default());
    // Minimal TLS 1.1 ClientHello offering no TLS 1.2/1.3.
    let mut hello = vec![3, 2];
    hello.extend_from_slice(&[0; 32]);
    hello.extend_from_slice(&[0, 0, 2, 0, 0x2f, 1, 0]);
    let mut handshake = vec![1, 0, 0, hello.len() as u8];
    handshake.extend(hello);
    let mut record = vec![22, 3, 2, 0, handshake.len() as u8];
    record.extend(handshake);
    let mut socket = TcpStream::connect(f.address).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    socket.write_all(&record).unwrap();
    let mut alert = [0; 7];
    socket.read_exact(&mut alert).unwrap();
    assert_eq!(alert[0], 21, "must send a TLS alert, not HTTP");
    assert_eq!(alert[5], 2, "fatal alert");
    assert!(matches!(alert[6], 40 | 70), "alert {}", alert[6]);

    // Original RSA cert + EC rotated key → start fails.
    let temp = TempDir::new().unwrap();
    let base = temp.path();
    std::fs::write(base.join("cert.pem"), CERT).unwrap();
    std::fs::write(base.join("key.pem"), ROTATED_KEY).unwrap();
    let state =
        HostState::open(base.join("host-state"), Arc::new(vesta_state::SystemClock)).unwrap();
    let identity = Arc::new(HostIdentity::new(state).unwrap());
    let router = HostRouter::new(
        identity,
        "Fixture host".into(),
        Arc::new(FolderBrowser::new(vec![], vec![base.join("host-state")]).unwrap()),
    );
    let listener = TlsListener::host(
        "127.0.0.1".parse().unwrap(),
        25500,
        base.join("cert.pem"),
        base.join("key.pem"),
    )
    .unwrap()
    .on_ephemeral_port();
    assert_eq!(
        Transport::start_host(router, &listener).unwrap_err().code(),
        "tls_material_unavailable"
    );
    let _ = f.shutdown();
}

#[test]
fn tls_only_plaintext_never_receives_http() {
    let f = start_host_with_limits(HostLimits::default());
    assert!(connect(f.address, false).is_err());
    let mut socket = TcpStream::connect(f.address).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(4)))
        .unwrap();
    socket
        .write_all(b"GET /v1/host/discovery HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .unwrap();
    let mut bytes = [0; 128];
    if let Ok(n) = socket.read(&mut bytes) {
        assert!(!bytes[..n].starts_with(b"HTTP/"));
    }
    let _ = f.shutdown();
}

#[test]
fn invalid_replacements_retain_last_good_certificate_and_redacted_error() {
    let f = start_host_with_limits(HostLimits::default());
    let transport = f.transport();
    let old = fingerprint(CERT);
    let base = f.temp.path();
    let partial_chain = [CERT, b"-----BEGIN CERTIFICATE-----\nYWJj\n"].concat();
    let oversized = vec![b'x'; 256 * 1024 + 1];
    let cases: &[(&[u8], &[u8])] = &[
        (CERT, b"not a private key"),
        (CERT, ROTATED_KEY),
        (&CERT[..CERT.len() / 2], KEY),
        (CERT, &KEY[..KEY.len() / 2]),
        (&partial_chain, KEY),
        (&oversized, KEY),
        (
            b"-----BEGIN CERTIFICATE-----\nYWJj\n-----END CERTIFICATE-----\n",
            KEY,
        ),
    ];
    for (cert, key) in cases {
        std::fs::write(base.join("cert.pem"), cert).unwrap();
        std::fs::write(base.join("key.pem"), key).unwrap();
        let error = transport.reload_tls().unwrap_err();
        assert_eq!(error.to_string(), "tls_material_unavailable");
        assert_eq!(transport.last_tls_reload_error(), Some(error));
        assert_eq!(transport.tls_fingerprint().unwrap(), old);
        let mut stream = f.stream();
        assert_eq!(peer_fingerprint(&stream), old);
        write!(
            stream,
            "GET /v1/host/discovery HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        stream.flush().unwrap();
        let reply = read_reply(stream).unwrap();
        assert_eq!(reply.status, 200);
        assert_eq!(reply.json()["fingerprint"], old);
    }
    std::fs::remove_file(base.join("cert.pem")).unwrap();
    assert_eq!(
        transport.reload_tls().unwrap_err().code(),
        "tls_material_unavailable"
    );
    assert_eq!(peer_fingerprint(&f.stream()), old);
    write_tls_material(base);
    assert!(transport.reload_tls().unwrap() || transport.last_tls_reload_error().is_none());
    // A second reload after restoring the good pair clears any recorded error.
    let _ = transport.reload_tls();
    assert!(transport.last_tls_reload_error().is_none());
    let _ = f.shutdown();
}

#[test]
fn rotation_changes_new_handshakes_and_discovery_but_preserves_open_stream() {
    // ROTATED_KEY matches ROTATED_CERT (EC pair). No separate rotated-key.pem exists.
    let f = start_host_with_limits(HostLimits::default());
    let transport = f.transport();
    assert!(!transport.reload_tls().unwrap());
    let local_fingerprint = transport.fingerprint_handle();
    let old = fingerprint(CERT);
    assert_eq!(local_fingerprint.current().unwrap(), old);
    let new = fingerprint(ROTATED_CERT);
    assert_ne!(old, new);
    let mut existing = f.stream();
    assert_eq!(peer_fingerprint(&existing), old);
    write!(
        existing,
        "GET /v1/host/discovery HTTP/1.1\r\nHost: localhost\r\n\r\n"
    )
    .unwrap();
    existing.flush().unwrap();
    let before = read_reply(&mut existing).unwrap();
    assert_eq!(before.status, 200);
    assert_eq!(before.json()["fingerprint"], old);

    let base = f.temp.path();
    std::fs::write(base.join("cert.pem"), ROTATED_CERT).unwrap();
    // Half-installed pair is rejected and remains retryable.
    assert_eq!(
        transport.reload_tls().unwrap_err().code(),
        "tls_material_unavailable"
    );
    assert_eq!(transport.tls_fingerprint().unwrap(), old);
    std::fs::write(base.join("key.pem"), ROTATED_KEY).unwrap();
    assert!(transport.reload_tls().unwrap());
    assert!(transport.last_tls_reload_error().is_none());
    assert_eq!(transport.tls_fingerprint().unwrap(), new);
    assert_eq!(local_fingerprint.current().unwrap(), new);
    assert!(!transport.reload_tls().unwrap());

    assert_eq!(peer_fingerprint(&f.stream_any()), new);
    write!(
        existing,
        "GET /v1/host/discovery HTTP/1.1\r\nHost: localhost\r\n\r\n"
    )
    .unwrap();
    existing.flush().unwrap();
    let mid = read_reply(&mut existing).unwrap();
    assert_eq!(mid.status, 200);
    assert_eq!(mid.json()["fingerprint"], new);
    assert_eq!(peer_fingerprint(&existing), old);

    let mut fresh = f.stream_any();
    write!(
        fresh,
        "GET /v1/host/discovery HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    fresh.flush().unwrap();
    let after = read_reply(fresh).unwrap();
    assert_eq!(after.status, 200);
    assert_eq!(after.json()["fingerprint"], new);
    let _ = f.shutdown();
}

#[test]
fn reload_hash_detects_change_even_with_unchanged_size_and_mtime() {
    let f = start_host_with_limits(HostLimits::default());
    let transport = f.transport();
    let path = f.temp.path().join("key.pem");
    let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
    let mut changed = KEY.to_vec();
    assert_eq!(changed.pop(), Some(b'\n'));
    changed.push(b' ');
    std::fs::write(&path, &changed).unwrap();
    std::fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(modified))
        .unwrap();
    assert_eq!(
        std::fs::metadata(&path).unwrap().modified().unwrap(),
        modified
    );
    assert_eq!(std::fs::metadata(&path).unwrap().len(), KEY.len() as u64);
    assert!(transport.reload_tls().unwrap());
    assert!(!transport.reload_tls().unwrap());
    assert_eq!(peer_fingerprint(&f.stream()), fingerprint(CERT));
    let _ = f.shutdown();
}

#[test]
fn missing_key_and_non_pem_key_fail_start() {
    fn try_start(base: &std::path::Path) -> Result<Transport, TransportError> {
        let state =
            HostState::open(base.join("host-state"), Arc::new(vesta_state::SystemClock)).unwrap();
        let identity = Arc::new(HostIdentity::new(state).unwrap());
        let router = HostRouter::new(
            identity,
            "Fixture host".into(),
            Arc::new(FolderBrowser::new(vec![], vec![base.join("host-state")]).unwrap()),
        );
        let listener = TlsListener::host(
            "127.0.0.1".parse().unwrap(),
            25500,
            base.join("cert.pem"),
            base.join("key.pem"),
        )
        .unwrap()
        .on_ephemeral_port();
        Transport::start_host(router, &listener)
    }

    let missing = TempDir::new().unwrap();
    std::fs::write(missing.path().join("cert.pem"), CERT).unwrap();
    assert_eq!(
        try_start(missing.path()).unwrap_err().code(),
        "tls_material_unavailable"
    );

    let garbage = TempDir::new().unwrap();
    std::fs::write(garbage.path().join("cert.pem"), CERT).unwrap();
    std::fs::write(garbage.path().join("key.pem"), b"not a PEM private key").unwrap();
    assert_eq!(
        try_start(garbage.path()).unwrap_err().code(),
        "tls_material_unavailable"
    );
}
