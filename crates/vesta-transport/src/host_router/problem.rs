//! Problem details for native v1 routes, including shared admission failures.
use super::*;

const MEDIA_TYPE: &str = "application/problem+json";

pub(super) fn reply(status: StatusCode, code: &str) -> Reply {
    with(status, code, Default::default())
}

/// A problem with extension members, such as the refusal `reason` a handler
/// already exposes. The standard members always win.
pub(super) fn with(
    status: StatusCode,
    code: &str,
    extensions: serde_json::Map<String, serde_json::Value>,
) -> Reply {
    let mut body = extensions;
    body.extend(
        json!({
            "type": format!("urn:vesta:problem:{code}"),
            "title": status.canonical_reason().unwrap_or("Request failed"),
            "status": status.as_u16(),
            "code": code,
            "requestId": Uuid::new_v4(),
        })
        .as_object()
        .expect("problem object")
        .clone(),
    );
    response(
        status,
        serde_json::to_vec(&body).expect("problem JSON"),
        MEDIA_TYPE,
    )
}

pub(super) fn normalize(reply: Reply) -> Reply {
    let status = reply.status();
    if !status.is_client_error() && !status.is_server_error()
        || reply
            .headers()
            .get(http::header::CONTENT_TYPE)
            .is_some_and(|v| v == MEDIA_TYPE)
    {
        return reply;
    }
    let body = match reply.body() {
        ReplyBody::Bytes(bytes) => serde_json::from_slice::<serde_json::Value>(bytes).ok(),
        _ => None,
    };
    let code = body
        .as_ref()
        .and_then(|body| {
            body.pointer("/error/code")
                .or_else(|| body.get("error"))
                .and_then(serde_json::Value::as_str)
        })
        .unwrap_or(match status {
            StatusCode::TOO_MANY_REQUESTS => "rate_limited",
            StatusCode::SERVICE_UNAVAILABLE => "host_unavailable",
            _ => "request_failed",
        });
    let extensions = body
        .as_ref()
        .and_then(|body| body.get("error"))
        .and_then(serde_json::Value::as_object)
        .map(|fields| {
            fields
                .iter()
                .filter(|(name, _)| !matches!(name.as_str(), "code" | "requestId"))
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect::<serde_json::Map<_, _>>()
        })
        .unwrap_or_default();
    let mut problem = with(status, code, extensions);
    for (name, value) in reply.headers() {
        if *name != http::header::CONTENT_TYPE && *name != http::header::CONTENT_LENGTH {
            problem.headers_mut().insert(name, value.clone());
        }
    }
    problem
}
