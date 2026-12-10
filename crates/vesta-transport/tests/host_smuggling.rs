//! Item 1: pipelined GET after a refused 413 body must not get 200.
mod host_wire;

use host_wire::{HostLimits, read_buffered_reply, start_host_with_limits};
use std::io::{BufReader, Read, Write};

#[test]
fn missing_content_length_post_is_empty_and_refused_body_cannot_pipeline() {
    let f = start_host_with_limits(HostLimits::default());
    // No Content-Length: treated as an empty body and refused by JSON parse.
    f.raw(b"POST /v1/host/accounts/challenge HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\n\r\n")
        .assert_error(400, "invalid_request");

    let mut stream = f.stream();
    let body = "x".repeat(70_000);
    write!(
        stream,
        "POST /v1/host/accounts/challenge HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 70000\r\n\r\n{body}GET /v1/host/discovery HTTP/1.1\r\nHost: localhost\r\n\r\n"
    )
    .unwrap();
    stream.flush().unwrap();
    let mut reader = BufReader::new(stream);
    let first = read_buffered_reply(&mut reader).unwrap();
    first.assert_error(413, "request_too_large");
    let mut rest = Vec::new();
    let _ = reader.read_to_end(&mut rest);
    assert!(
        !String::from_utf8_lossy(&rest).contains("HTTP/1.1 200"),
        "pipelined GET after 413 must not succeed; rest={}",
        String::from_utf8_lossy(&rest)
    );
    // Prefer Connection: close, but a hard stream end is also fail-closed.
    assert!(
        first
            .headers
            .get("connection")
            .is_some_and(|v| v.eq_ignore_ascii_case("close"))
            || rest.is_empty()
            || !String::from_utf8_lossy(&rest).contains("HTTP/1.1 200")
    );
    let _ = f.shutdown();
}
