//! Item 2: duplicate Authorization, any Cookie, and ?session= are refused.
mod host_wire;

use host_wire::{HostLimits, start_host_with_limits};

/// A syntactically valid bearer shape (43 chars) that is not a live session.
const FAKE_BEARER: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

#[test]
fn bearer_domains_duplicate_headers_and_cookie_query_credentials_are_refused() {
    let f = start_host_with_limits(HostLimits::default());

    // Duplicate Authorization on a session route → 401 invalid_session.
    f.raw(
        format!(
            "GET /v1/events HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {FAKE_BEARER}\r\nAuthorization: Bearer {FAKE_BEARER}\r\nConnection: close\r\n\r\n"
        )
        .as_bytes(),
    )
    .assert_error(401, "invalid_session");

    // Any Cookie header → 400 invalid_request (host_router cookie refuse).
    f.raw(
        b"GET /v1/host/discovery HTTP/1.1\r\nHost: localhost\r\nCookie: session=not-a-credential\r\nConnection: close\r\n\r\n",
    )
    .assert_error(400, "invalid_request");

    // ?session= on a no-query route is never a credential → 400.
    f.request("GET", &format!("/v1/events?session={FAKE_BEARER}"), b"")
        .assert_error(400, "invalid_request");

    // Same query on discovery (also no query) → 400, never authenticates.
    f.request(
        "GET",
        &format!("/v1/host/discovery?session={FAKE_BEARER}"),
        b"",
    )
    .assert_error(400, "invalid_request");

    let _ = f.shutdown();
}
