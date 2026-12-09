//! Fresh signed latest-release statements and revision-pinned downloads.
use crate::manage::{error, ok};
use crate::{Reply, routes::Requester, tls::Material};
use http::{Method, StatusCode};
use std::time::Instant;
use vesta_control::{host::NetworkHost, packs::ArtifactFormat};

pub(crate) fn implemented(path: &str) -> bool {
    matches!(
        path,
        "/api/v3/manage/pack/sync" | "/api/v3/manage/pack/artifact"
    )
}

pub(crate) fn dispatch(
    host: &NetworkHost,
    method: &Method,
    path: &str,
    query: Option<&str>,
    token: Option<&str>,
    requester: Requester,
    tls: &Material,
) -> Reply {
    if *method != Method::GET {
        return error(StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed");
    }
    dispatch_legacy_paired(host, path.ends_with("/sync"), query, token, requester, tls)
}

pub(crate) fn dispatch_legacy_paired(
    host: &NetworkHost,
    sync: bool,
    query: Option<&str>,
    token: Option<&str>,
    requester: Requester,
    tls: &Material,
) -> Reply {
    paired(host, sync, query, token, requester, tls, false)
}

pub(crate) fn dispatch_native(
    host: &NetworkHost,
    sync: bool,
    query: Option<&str>,
    requester: Requester,
    tls: &Material,
) -> Reply {
    paired(
        host,
        sync,
        query,
        Some("trusted-worker"),
        requester,
        tls,
        true,
    )
}

fn paired(
    host: &NetworkHost,
    sync: bool,
    query: Option<&str>,
    token: Option<&str>,
    requester: Requester,
    tls: &Material,
    native: bool,
) -> Reply {
    // Includes automatic/password pack roles; revocation is checked each time.
    let Ok(Ok((reference, _))) = host.with_policy(|p| {
        host.sessions()
            .authenticate_reference(token.unwrap_or(""), Instant::now(), p)
    }) else {
        return if native && !sync {
            error(StatusCode::UNAUTHORIZED, "pack_session_invalid")
        } else {
            error(StatusCode::FORBIDDEN, "pack_access_denied")
        };
    };
    let release = match host.releases().offered() {
        Ok(Some(r)) => r,
        Ok(None) => return error(StatusCode::NOT_FOUND, "pack_not_published"),
        Err(_) => return error(StatusCode::SERVICE_UNAVAILABLE, "pack_unavailable"),
    };
    let artifact = release.artifact();
    let pair = query.and_then(|q| q.split_once('&'));
    if sync {
        let Some((first, second)) = pair else {
            return error(StatusCode::BAD_REQUEST, "invalid_request");
        };
        let Some(installed) = first.strip_prefix("installed=").and_then(decimal) else {
            return error(StatusCode::BAD_REQUEST, "invalid_request");
        };
        let Some(nonce) = second
            .strip_prefix("nonce=")
            .filter(|v| v.len() == 32 && v.bytes().all(|b| b.is_ascii_hexdigit()))
        else {
            return error(StatusCode::BAD_REQUEST, "invalid_request");
        };
        if installed > release.revision() {
            return error(StatusCode::CONFLICT, "pack_rollback_rejected");
        }
        let format = match artifact.format() {
            ArtifactFormat::Vesta => "vestapack",
            ArtifactFormat::Mrpack => "mrpack",
            ArtifactFormat::Zip => "zip",
            ArtifactFormat::Catalogue => "catalogue",
        };
        let mut value = serde_json::json!({"server_id":host.management().protocol_server_id(),"revision":release.revision().to_string(),"minimum_revision":release.minimum_revision().to_string(),"sha256":artifact.sha256().to_hex(),"size":artifact.size().to_string(),"format":format,"installed_revision":installed.to_string(),"status":release.status_for(installed).wire(),"nonce":nonce});
        value["allow_custom_content"] =
            serde_json::json!(host.releases().allow_custom_content().unwrap_or(false));
        return match tls.sign_pack(&mut value) {
            // Only the outer fields change casing. The signed bytes, signing
            // context, certificate and server identity stay the same.
            Ok(v) if native => {
                let mut reply = crate::routes::json(serde_json::json!({
                    "payloadBase64": v["payload_base64"],
                    "certificateBase64": v["certificate_base64"],
                    "signatureBase64": v["signature_base64"],
                }));
                reply
                    .headers_mut()
                    .insert("cache-control", http::HeaderValue::from_static("no-store"));
                reply
            }
            Ok(v) => ok(v),
            Err(_) => error(
                StatusCode::SERVICE_UNAVAILABLE,
                "pack_signature_unavailable",
            ),
        };
    }
    // The existing artifact URL can still serve the current pack without a
    // selector. Paired sync pins both values from the verified statement.
    if !native || query.is_some() {
        let Some((first, second)) = pair else {
            return error(StatusCode::BAD_REQUEST, "invalid_request");
        };
        if first != format!("revision={}", release.revision())
            || second != format!("sha256={}", artifact.sha256().to_hex())
        {
            return error(StatusCode::PRECONDITION_FAILED, "pack_release_conflict");
        }
    }
    let Some(permit) = requester.downloads.acquire(reference, requester.peer) else {
        return error(StatusCode::SERVICE_UNAVAILABLE, "download_busy");
    };
    let Ok(file) = host.releases().artifacts().open_pinned(artifact) else {
        return error(StatusCode::SERVICE_UNAVAILABLE, "pack_unavailable");
    };
    let Ok(body) = crate::ArtifactBody::new(file, artifact, permit) else {
        return error(StatusCode::SERVICE_UNAVAILABLE, "pack_unavailable");
    };
    let content_type = if native {
        match artifact.format() {
            ArtifactFormat::Vesta => "application/vnd.vesta.pack",
            ArtifactFormat::Catalogue => "application/vnd.vesta.catalogue+json",
            ArtifactFormat::Zip | ArtifactFormat::Mrpack => "application/zip",
        }
    } else {
        "application/octet-stream"
    };
    let mut reply = http::Response::builder()
        .status(StatusCode::OK)
        .header("content-type", content_type)
        .header("content-length", artifact.size())
        .header("cache-control", "no-store")
        .body(crate::ReplyBody::Artifact(Box::new(body)))
        .expect("fixed headers");
    if native {
        reply.headers_mut().insert(
            http::header::ETAG,
            format!("\"{}\"", artifact.sha256().to_hex())
                .parse()
                .expect("hex hash ETag"),
        );
    }
    reply
}
fn decimal(value: &str) -> Option<u64> {
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n = value.parse::<u64>().ok()?;
    (n.to_string() == value).then_some(n)
}
