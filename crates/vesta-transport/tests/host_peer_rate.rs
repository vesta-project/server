//! Item 14: peer rate keys on the socket address, ignores X-Forwarded-For.
mod host_wire;

use host_wire::{HostLimits, read_reply, start_host_with_limits};
use std::io::Write;

#[test]
fn peer_rate_limit_uses_socket_not_forwarding_headers() {
    let f = start_host_with_limits(HostLimits {
        peer_requests_per_minute: 60,
        ..HostLimits::default()
    });
    let mut limited = false;
    for index in 0..80 {
        let mut stream = f.stream();
        write!(
            stream,
            "GET /v1/host/discovery HTTP/1.1\r\nHost: localhost\r\nX-Forwarded-For: 192.0.2.{index}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        stream.flush().unwrap();
        let reply = read_reply(stream).unwrap();
        if reply.status == 429 {
            reply.assert_error(429, "rate_limited");
            assert!(reply.headers["retry-after"].parse::<u64>().unwrap() >= 1);
            limited = true;
            break;
        }
        assert_eq!(reply.status, 200);
    }
    assert!(
        limited,
        "expected socket-keyed rate limit within 80 requests"
    );
    let _ = f.shutdown();
}
