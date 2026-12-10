//! Shared HTTP reply helpers used by Host routing and pack sync.
use super::{Reply, response};
use http::StatusCode;
use std::sync::Arc;

/// Download admission for one request: the shared limiter and the socket peer.
pub(crate) struct Requester {
    pub(crate) downloads: Arc<super::Downloads<vesta_control::pack_access::RealtimeSession>>,
    pub(crate) peer: std::net::IpAddr,
}

pub(crate) fn json(value: serde_json::Value) -> Reply {
    response(
        StatusCode::OK,
        serde_json::to_vec(&value).expect("JSON value encoding"),
        "application/json",
    )
}

/// Exactly one syntactically valid bearer. No query, cookie or duplicate fallback.
pub(crate) fn bearer(headers: &http::HeaderMap) -> Option<&str> {
    if headers.get_all("authorization").iter().count() != 1 {
        return None;
    }
    headers
        .get("authorization")?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
        .filter(|v| {
            v.len() == 43
                && v.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
}
