//! Item 12: legacy /api/v* retirement over a real Host socket.
mod host_wire;

use host_wire::{HostLimits, start_host_with_limits};

#[test]
fn legacy_api_prefixes_are_retired_over_the_host_socket() {
    let f = start_host_with_limits(HostLimits::default());
    f.request("GET", "/api/v2/pack/status", b"")
        .assert_error(410, "legacy_endpoint_removed");
    f.request("POST", "/api/v3/manage/session", b"{}")
        .assert_error(410, "legacy_endpoint_removed");
    let _ = f.shutdown();
}
