//! Item 4: Host listener connection caps, timeouts, keepalive, headers.
mod host_wire;

use host_wire::{HostLimits, connect, read_buffered_reply, read_reply, start_host_with_limits};
use std::{
    io::{BufReader, Read, Write},
    net::TcpStream,
    time::{Duration, Instant},
};

#[test]
fn connection_cap_and_slow_client_timeout_fail_closed() {
    let f = start_host_with_limits(HostLimits {
        max_connections: 1,
        request_timeout_seconds: 1,
        ..HostLimits::default()
    });
    let mut first = f.stream();
    first.write_all(b"GET /v1/").unwrap();
    first.flush().unwrap();
    assert!(
        connect(f.address, true).is_err(),
        "no second connection admitted"
    );
    let started = Instant::now();
    let mut byte = [0; 1];
    assert!(!matches!(first.read(&mut byte), Ok(1)));
    assert!(started.elapsed() < Duration::from_secs(3));
    let reply = f.request("GET", "/v1/host/discovery", b"");
    assert_eq!(reply.status, 200);
    let _ = f.shutdown();
}

#[test]
fn incomplete_tls_negotiation_has_a_deadline_independent_of_long_requests() {
    let f = start_host_with_limits(HostLimits {
        max_connections: 16,
        request_timeout_seconds: 300,
        ..HostLimits::default()
    });
    let mut held = Vec::new();
    for _ in 0..8 {
        let mut socket = TcpStream::connect(f.address).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(8)))
            .unwrap();
        socket.write_all(&[0x16, 0x03, 0x03]).unwrap();
        held.push(socket);
    }
    let started = Instant::now();
    for socket in &mut held {
        let mut byte = [0];
        match socket.read(&mut byte) {
            Ok(0) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
                ) => {}
            result => panic!("incomplete handshake retained its slot: {result:?}"),
        }
    }
    assert!(started.elapsed() < Duration::from_secs(8));
    assert_eq!(f.request("GET", "/v1/host/discovery", b"").status, 200);
    let _ = f.shutdown();
}

#[test]
fn tls_only_churn_exhausts_pre_handshake_peer_budget() {
    let f = start_host_with_limits(HostLimits {
        peer_connections_per_minute: 120,
        ..HostLimits::default()
    });
    let mut successes = 0;
    for _ in 0..140 {
        match connect(f.address, true) {
            Ok(stream) => {
                successes += 1;
                drop(stream);
            }
            Err(_) => break,
        }
    }
    assert!(successes > 0 && successes <= 126, "successes={successes}");
    assert!(
        connect(f.address, true).is_err(),
        "headers are not required to consume peer budget"
    );
    let _ = f.shutdown();
}

#[test]
fn incomplete_request_body_hits_the_configured_timeout() {
    let f = start_host_with_limits(HostLimits {
        request_timeout_seconds: 1,
        ..HostLimits::default()
    });
    let mut stream = f.stream();
    stream
        .write_all(
            b"POST /v1/host/accounts/challenge HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n{",
        )
        .unwrap();
    stream.flush().unwrap();
    let started = Instant::now();
    let mut bytes = [0; 128];
    match stream.read(&mut bytes) {
        Ok(0) | Err(_) => {}
        Ok(n) => assert!(String::from_utf8_lossy(&bytes[..n]).starts_with("HTTP/1.1 408")),
    }
    assert!(started.elapsed() < Duration::from_secs(3));
    // Body permit released: a following empty GET is fine; a small POST is not 503.
    assert_eq!(f.request("GET", "/v1/host/discovery", b"").status, 200);
    let after = f.request("POST", "/v1/host/accounts/challenge", b"{}");
    assert_ne!(
        after.status, 503,
        "body permit leaked after incomplete timeout"
    );
    let _ = f.shutdown();
}

#[test]
fn keepalive_request_count_is_bounded_including_pipelined_heads() {
    let f = start_host_with_limits(HostLimits::default());
    let mut stream = f.stream();
    let request = b"GET /v1/host/discovery HTTP/1.1\r\nHost: localhost\r\n\r\n";
    for _ in 0..33 {
        stream.write_all(request).unwrap();
    }
    stream.flush().unwrap();
    let mut reader = BufReader::new(stream);
    for index in 0..32 {
        let reply = read_buffered_reply(&mut reader).unwrap();
        assert_eq!(reply.status, 200);
        assert_eq!(
            reply.headers.get("connection").map(String::as_str),
            (index == 31).then_some("close")
        );
    }
    let mut byte = [0; 1];
    assert!(
        !matches!(reader.read(&mut byte), Ok(1)),
        "request cap did not close the connection"
    );
    let _ = f.shutdown();
}

#[test]
fn keepalive_idle_slot_expires_and_releases_connection_capacity() {
    let f = start_host_with_limits(HostLimits {
        max_connections: 1,
        request_timeout_seconds: 1,
        ..HostLimits::default()
    });
    let mut stream = f.stream();
    stream
        .write_all(b"GET /v1/host/discovery HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .unwrap();
    stream.flush().unwrap();
    assert_eq!(read_reply(&mut stream).unwrap().status, 200);
    let started = Instant::now();
    let mut byte = [0; 1];
    assert!(!matches!(stream.read(&mut byte), Ok(1)));
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(f.request("GET", "/v1/host/discovery", b"").status, 200);
    let _ = f.shutdown();
}

#[test]
fn header_count_and_header_bytes_are_bounded() {
    let f = start_host_with_limits(HostLimits::default());
    for request in [
        format!(
            "GET /v1/host/discovery HTTP/1.1\r\nHost: localhost\r\nX-Large: {}\r\n\r\n",
            "x".repeat(20 * 1024)
        ),
        format!(
            "GET /v1/host/discovery HTTP/1.1\r\nHost: localhost\r\n{}\r\n",
            (0..80)
                .map(|i| format!("X-{i}: fixture\r\n"))
                .collect::<String>()
        ),
    ] {
        let mut stream = f.stream();
        let _ = stream.write_all(request.as_bytes());
        let _ = stream.flush();
        let mut bytes = [0; 512];
        match stream.read(&mut bytes) {
            Ok(0) | Err(_) => {}
            Ok(n) => {
                let response = String::from_utf8_lossy(&bytes[..n]);
                assert!(
                    response.starts_with("HTTP/1.1 431") || response.starts_with("HTTP/1.1 400"),
                    "unexpected head refusal: {response}"
                );
                assert!(!response.to_ascii_lowercase().contains("access-control-"));
                assert!(!response.contains("xxxx"));
            }
        }
    }
    let _ = f.shutdown();
}
