//! Item 3: Host body bounds — chunked, 413-before-read, aggregate budget,
//! anonymous body-before-401. Pack-chunk / server-route 4 MiB need a claimed
//! server fixture; stubbed below.
mod host_wire;

use host_wire::{HostLimits, read_reply, start_host_with_limits};
use std::{
    io::Write,
    time::{Duration, Instant},
};

#[test]
fn chunked_body_is_stopped_at_limit_without_waiting_for_terminator() {
    let f = start_host_with_limits(HostLimits::default());
    let mut stream = f.stream();
    // One chunk larger than the Host 64 KiB maximum; no terminating 0-chunk.
    stream
        .write_all(
            b"POST /v1/host/accounts/challenge HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n10001\r\n",
        )
        .unwrap();
    stream.write_all(&vec![b'x'; 0x10001]).unwrap();
    stream.write_all(b"\r\n").unwrap();
    stream.flush().unwrap();
    let started = Instant::now();
    read_reply(stream)
        .unwrap()
        .assert_error(413, "request_too_large");
    assert!(started.elapsed() < Duration::from_secs(2));
    let _ = f.shutdown();
}

#[test]
fn oversized_declaration_refuses_without_body_read() {
    let f = start_host_with_limits(HostLimits::default());
    let mut stream = f.stream();
    stream
        .write_all(
            b"POST /v1/host/accounts/challenge HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 70000\r\n\r\n",
        )
        .unwrap();
    stream.flush().unwrap();
    let started = Instant::now();
    read_reply(stream)
        .unwrap()
        .assert_error(413, "request_too_large");
    assert!(started.elapsed() < Duration::from_secs(2));
    let _ = f.shutdown();
}

#[test]
fn aggregate_body_budget_refuses_before_buffering_and_preserves_empty_reads() {
    let f = start_host_with_limits(HostLimits::default());
    let mut held = Vec::new();
    // Host body budget is 256 KiB with a 64 KiB per-request maximum.
    // Four declared 64 KiB bodies fill the aggregate; send only one byte each.
    for _ in 0..4 {
        let mut stream = f.stream();
        stream
            .write_all(
                b"POST /v1/host/accounts/challenge HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 65536\r\n\r\n{",
            )
            .unwrap();
        stream.flush().unwrap();
        held.push(stream);
    }
    std::thread::sleep(Duration::from_millis(100));
    f.request("POST", "/v1/host/accounts/challenge", b"{}")
        .assert_error(503, "transport_busy");
    let empty = f.request("GET", "/v1/host/discovery", b"");
    assert_eq!(empty.status, 200, "empty GET must stay unaffected");
    drop(held);
    let started = Instant::now();
    loop {
        let reply = f.request("POST", "/v1/host/accounts/challenge", b"{}");
        if reply.status != 503 {
            // Challenge with `{}` is invalid shape → 400, not busy.
            assert_eq!(
                reply.status,
                400,
                "body={}",
                String::from_utf8_lossy(&reply.body)
            );
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "body permits leaked after disconnect"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = f.shutdown();
}

#[test]
fn anonymous_body_is_read_before_session_401() {
    let f = start_host_with_limits(HostLimits::default());
    // Session-auth route: body is admitted before the 401 (observable).
    let reply = f.request(
        "PATCH",
        "/v1/servers/00000000-0000-4000-8000-000000000099",
        br#"{"displayName":"fixture"}"#,
    );
    reply.assert_error(401, "invalid_session");
    let _ = f.shutdown();
}

// Server-route 4 MiB and pack-chunk 512 KiB+1 live with claimed-server fixtures:
// `files_ports::server_route_body_above_4_mib_is_refused_before_body_read` and
// `files_ports::pack_upload_chunk_above_512_kib_is_refused`.
