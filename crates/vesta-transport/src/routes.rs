use super::{Reply, Shared, error, rate_limited, response};
use http::{Method, Request, StatusCode};
use http_body_util::BodyExt;
use hyper::body::{Body, Incoming};
use serde::Deserialize;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use vesta_control::{
    host::NetworkHost,
    identity::{
        PasswordVerificationStatus,
        minecraft::{ChallengeId, MinecraftName, MinecraftUuid},
    },
    packs::ArtifactFormat,
};
use vesta_protocol::discovery::{self, Failure};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Password {
    password: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Player {
    uuid: String,
    name: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Completion {
    challenge: String,
    #[serde(default)]
    device_name: Option<String>,
    #[serde(default)]
    public_key: Option<String>,
    #[serde(default)]
    invitation_code: Option<String>,
}

pub(super) fn fixed_refusal(path: &str) -> Option<Reply> {
    if path.starts_with("/api/v2/manage/") || path == "/api/v2/manage" {
        return Some(error(StatusCode::FORBIDDEN, "management_unavailable"));
    }
    if path.starts_with("/api/v1/") || path == "/api/v1" {
        return Some(error(StatusCode::GONE, "legacy_endpoint_removed"));
    }
    None
}

/// Capacity classification only. Authentication, rate limits and route guards
/// still run normally; unknown paths/methods cannot claim reserved capacity.
pub(super) fn control_request(method: &Method, path: &str, query: Option<&str>) -> bool {
    method == Method::POST
        && query.is_none()
        && matches!(
            path,
            "/api/v3/manage/lifecycle/sleep"
                | "/api/v3/manage/lifecycle/stop"
                | "/api/v3/manage/lifecycle/kill"
                | "/api/v3/manage/lifecycle/restart"
                | "/api/v3/auth/session/challenge"
                | "/api/v3/auth/session"
                | "/api/v3/manage/session/challenge"
                | "/api/v3/manage/session"
        )
}

pub(super) fn pack_review_request(method: &Method, path: &str) -> bool {
    method == Method::POST
        && matches!(
            path,
            "/api/v3/manage/pack/install/plan"
                | "/api/v3/manage/pack/install/apply"
                | "/api/v3/manage/pack/archive/inspect"
                | "/api/v3/manage/pack/draft/uploads/finish"
        )
}

/// Inventory scans, provider lookups and archive work cannot occupy the status worker.
/// This changes capacity only; all authentication and route guards still apply.
pub(super) fn pack_work_request(method: &Method, path: &str) -> bool {
    if method == Method::GET {
        matches!(
            path,
            "/api/v3/manage/content"
                | "/api/v3/manage/pack/server-link/update"
                | "/api/v3/manage/pack/suggestions"
        )
    } else if method == Method::POST {
        matches!(
            path,
            "/api/v3/manage/pack/install/plan"
                | "/api/v3/manage/pack/install/apply"
                | "/api/v3/manage/pack/preview"
                | "/api/v3/manage/pack/draft/add"
                | "/api/v3/manage/pack/draft/import"
                | "/api/v3/manage/pack/archive/inspect"
                | "/api/v3/manage/pack/draft/uploads/finish"
                | "/api/v3/manage/pack/provider/publish"
        )
    } else {
        false
    }
}

fn body_reservation(headers: &http::HeaderMap, maximum: usize) -> usize {
    headers
        .get(http::header::CONTENT_LENGTH)
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.parse::<usize>().ok())
        .map_or(maximum, |length| length.min(maximum))
}
#[cfg(test)]
mod upload_budget_regression {
    use super::*;
    #[test]
    fn concurrent_chunks_fit_without_claiming_two_megabytes_each() {
        let mut headers = http::HeaderMap::new();
        headers.insert(http::header::CONTENT_LENGTH, "699200".parse().unwrap());
        let bytes = body_reservation(&headers, 2 * 1024 * 1024);
        let budget = tokio::sync::Semaphore::new(
            super::super::REQUEST_BODY_BUDGET - super::super::CONTROL_BODY_BUDGET,
        );
        let a = budget.try_acquire_many(bytes as u32).unwrap();
        let b = budget.try_acquire_many(bytes as u32).unwrap();
        let c = budget.try_acquire_many(bytes as u32).unwrap();
        assert_eq!(body_reservation(&http::HeaderMap::new(), 2048), 2048);
        drop((a, b, c));
        assert_eq!(
            budget.available_permits(),
            super::super::REQUEST_BODY_BUDGET - super::super::CONTROL_BODY_BUDGET
        );
        headers.insert(http::header::CONTENT_LENGTH, "999999999".parse().unwrap());
        assert_eq!(body_reservation(&headers, 2048), 2048);
        headers.insert(http::header::CONTENT_LENGTH, "0".parse().unwrap());
        assert_eq!(body_reservation(&headers, 2048), 0);
    }
}

pub(super) async fn route(
    request: Request<Incoming>,
    state: Arc<Shared>,
    peer: std::net::SocketAddr,
) -> Reply {
    let original_path = request.uri().path();
    let auth_alias = matches!(
        original_path,
        "/api/v3/auth/device/enroll"
            | "/api/v3/auth/minecraft/challenge"
            | "/api/v3/auth/minecraft/complete"
            | "/api/v3/auth/session/challenge"
            | "/api/v3/auth/session"
            | "/api/v3/auth/password"
    );
    let path = if auth_alias {
        original_path.replacen("/api/v3/auth/", "/api/v3/manage/", 1)
    } else {
        original_path.to_owned()
    };
    let method = request.method().clone();
    let operational = super::manage::implemented(&path)
        || path == "/api/v3/manage/session" && method == Method::GET;
    let idempotency = if request.headers().get_all("idempotency-key").iter().count() == 1 {
        request
            .headers()
            .get("idempotency-key")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    } else {
        None
    };
    let conditional_header = |name: &str| -> Result<Option<String>, ()> {
        if !(super::manage::permission_endpoint(&path)
            || super::manage::file_endpoint(&path)
            || super::manage::presentation::implemented(&path)
            || name == "if-none-match"
                && (super::manage::metrics_endpoint(&path)
                    || path == "/api/v3/manage/server/status"))
        {
            return Ok(None);
        }
        let count = request.headers().get_all(name).iter().count();
        match count {
            0 => Ok(None),
            1 => request
                .headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(|v| Some(v.to_owned()))
                .ok_or(()),
            _ => Err(()),
        }
    };
    let (Ok(if_match), Ok(if_none_match), Ok(range), Ok(if_range)) = (
        conditional_header("if-match"),
        conditional_header("if-none-match"),
        conditional_header("range"),
        conditional_header("if-range"),
    ) else {
        return super::manage::error(StatusCode::BAD_REQUEST, "invalid_request");
    };
    let management = path == "/api/v3/manage" || path.starts_with("/api/v3/manage/");
    let management_public = method == Method::POST
        && matches!(
            path.as_str(),
            "/api/v3/manage/pair"
                | "/api/v3/manage/session/challenge"
                | "/api/v3/manage/session"
                | "/api/v3/manage/minecraft/challenge"
                | "/api/v3/manage/minecraft/complete"
                | "/api/v3/manage/device/enroll"
                | "/api/v3/manage/password"
        );
    let public_pack = super::public_resource_packs::implemented(&path);
    let recognized = management
        || public_pack
        || matches!(
            (method.as_str(), path.as_str()),
            (
                "POST",
                "/api/v2/discovery"
                    | "/api/v2/auth/password"
                    | "/api/v2/auth/minecraft/challenge"
                    | "/api/v2/auth/minecraft/complete"
                    | "/api/v2/pack/ticket"
                    | "/api/v2/realtime/ticket"
            ) | (
                "GET",
                "/api/v2/pack/status"
                    | "/api/v2/pack/artifact"
                    | "/api/v2/realtime"
                    | "/api/v3/status"
            )
        );
    if !recognized {
        if path == "/api/v3/status" {
            return super::manage::error(StatusCode::NOT_FOUND, "endpoint_not_found");
        }
        return error(StatusCode::NOT_FOUND, "endpoint_not_found");
    }
    use super::realtime::StreamKind;
    let stream = match (&method, path.as_str()) {
        (&Method::GET, "/api/v3/manage/console/stream") => Some(StreamKind::Console),
        (&Method::GET, "/api/v3/manage/files/follow") => Some(StreamKind::FileFollow),
        (&Method::GET, "/api/v3/manage/metrics/stream") => Some(StreamKind::Metrics),
        (&Method::GET, "/api/v2/realtime") => Some(StreamKind::Pack),
        _ => None,
    };
    if let Some(kind) = stream {
        return super::realtime::upgrade(request, state, kind, None).await;
    }
    let error = |status, code| {
        if operational || path == "/api/v3/status" {
            super::manage::error(status, code)
        } else {
            error(status, code)
        }
    };
    let query = request.uri().query().map(str::to_owned);
    if !operational && path != "/api/v2/pack/status" && query.is_some() {
        return error(StatusCode::BAD_REQUEST, "invalid_request");
    }
    // Exactly one observed Authorization field; never accept query/cookie secrets.
    let authorization =
        bearer(request.headers()).map(|secret| zeroize::Zeroizing::new(secret.to_owned()));
    if management && !management_public && authorization.is_none() {
        return error(StatusCode::UNAUTHORIZED, "management_session_invalid");
    }
    if (method == Method::POST
        || (method == Method::PATCH && path == "/api/v3/manage/config/server-properties"))
        && !matches!(
            path.as_str(),
            "/api/v2/pack/ticket" | "/api/v2/realtime/ticket"
        )
        && request
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            != Some("application/json")
    {
        return error(StatusCode::BAD_REQUEST, "invalid_request");
    }
    if request.headers().contains_key("cookie") {
        return error(StatusCode::BAD_REQUEST, "invalid_request");
    }
    if ((super::manage::hosting::implemented(&path)
        && matches!(method, Method::POST | Method::PATCH))
        || (super::manage::permission_endpoint(&path)
            && (method == Method::POST
                || (method == Method::PUT && path != "/api/v3/manage/server/icon")
                || method == Method::PATCH
                || (method == Method::DELETE && path.starts_with("/api/v3/manage/roles/"))))
        || ((super::manage::automation_endpoint(&path)
            || super::manage::presentation::implemented(&path))
            && matches!(
                method,
                Method::POST | Method::PUT | Method::DELETE | Method::PATCH
            )))
        && (request.headers().get_all("content-type").iter().count() != 1
            || request
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                != Some("application/json"))
    {
        return error(StatusCode::BAD_REQUEST, "invalid_request");
    }
    if path == "/api/v3/manage/server/icon"
        && method == Method::PUT
        && (request.headers().get_all("content-type").iter().count() != 1
            || request
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                != Some("image/png"))
    {
        return error(StatusCode::BAD_REQUEST, "invalid_request");
    }
    let control = control_request(&method, &path, query.as_deref());
    let maximum = if request
        .extensions()
        .get::<super::PackBodyBudget>()
        .is_some()
    {
        // Authenticated pack metadata and 512 KiB upload chunks share the existing
        // byte semaphore. The urgent control budget remains separate.
        state.max_body.max(2 * 1024 * 1024)
    } else if control {
        state.max_body.min(super::CONTROL_BODY_MAXIMUM)
    } else {
        state.max_body
    };
    if request
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        .is_some_and(|n| n > maximum as u64)
    {
        return error(StatusCode::PAYLOAD_TOO_LARGE, "request_too_large");
    }
    // Known lengths reserve actual bytes; chunked bodies reserve the full maximum. Empty reads do
    // not compete with uploads; unknown/chunked bodies cannot bypass admission.
    let body_permit = if request.body().is_end_stream() {
        None
    } else {
        let budget = if control {
            &state.control_bodies
        } else {
            &state.bodies
        };
        match budget
            .clone()
            .try_acquire_many_owned(body_reservation(request.headers(), maximum) as u32)
        {
            Ok(permit) => Some(permit),
            Err(_) => {
                return super::with_retry_after(
                    error(StatusCode::SERVICE_UNAVAILABLE, "transport_busy"),
                    Duration::from_secs(1),
                );
            }
        }
    };
    let review_clock = request
        .extensions()
        .get::<super::PackReviewBudget>()
        .and_then(|_| request.extensions().get::<Arc<super::ConnectionDeadline>>())
        .cloned();
    let mut body = request.into_body();
    let mut bytes = zeroize::Zeroizing::new(Vec::with_capacity(if body_permit.is_some() {
        body_permit
            .as_ref()
            .map_or(0, |permit| permit.num_permits())
    } else {
        0
    }));
    while let Some(frame) = body.frame().await {
        let Ok(frame) = frame else {
            return error(StatusCode::BAD_REQUEST, "invalid_request");
        };
        if let Ok(data) = frame.into_data() {
            if data.len() > maximum.saturating_sub(bytes.len()) {
                return error(StatusCode::PAYLOAD_TOO_LARGE, "request_too_large");
            }
            bytes.extend_from_slice(&data);
        } else {
            return error(StatusCode::BAD_REQUEST, "invalid_request");
        }
    }
    if (method == Method::GET
        || matches!(
            path.as_str(),
            "/api/v2/pack/ticket" | "/api/v2/realtime/ticket"
        ))
        && !bytes.is_empty()
    {
        return error(StatusCode::BAD_REQUEST, "invalid_request");
    }
    if let Some(clock) = review_clock
        && !clock.pack_review()
    {
        return super::manage::error(StatusCode::SERVICE_UNAVAILABLE, "temporarily_unavailable");
    }
    state.jobs.reap(false).await;
    let host = state.host.clone();
    let downloads = Requester {
        downloads: state.downloads.clone(),
        peer: peer.ip(),
    };
    let tls = state.tls.clone();
    let public_downloads = state.public_downloads.clone();
    let jobs = if control_request(&method, &path, query.as_deref()) {
        state.control_jobs.reap(false).await;
        &state.control_jobs
    } else if (path.starts_with("/api/v3/manage/content/") && method == Method::POST)
        || super::manage::hosting::implemented(&path)
        || pack_work_request(&method, &path)
    {
        state.install_jobs.reap(false).await;
        &state.install_jobs
    } else {
        &state.jobs
    };
    let storage = state.storage.clone();
    let version3 = operational || path == "/api/v3/status";
    jobs.execute_for(version3, move || {
        // Blocking work outlives a cancelled HTTP waiter: its bytes and permit
        // must have the same owner, rather than releasing the budget too early.
        let _body_permit = body_permit;
        if public_pack {
            return super::public_resource_packs::dispatch(&host, &method, &path, public_downloads);
        }
        if crate::pack_sync::implemented(&path) {
            return crate::pack_sync::dispatch(
                &host,
                &method,
                &path,
                query.as_deref(),
                authorization.as_ref().map(|s| s.as_str()),
                downloads,
                &tls,
            );
        }
        if path == "/api/v3/manage/storage" {
            return storage.reply(
                &host,
                &method,
                query.as_deref(),
                authorization.as_deref().map(String::as_str),
            );
        }
        if operational {
            let fingerprint = if path == "/api/v3/manage/invitations" && method == Method::POST {
                tls.fingerprint().ok()
            } else {
                None
            };
            return super::manage::dispatch(
                &host,
                super::manage::Request {
                    tls_fingerprint: fingerprint.as_deref(),
                    method: &method,
                    path: &path,
                    query: query.as_deref(),
                    authorization: authorization.as_ref().map(|secret| secret.as_str()),
                    idempotency: idempotency.as_deref(),
                    bytes: &bytes,
                    if_match: if_match.as_deref(),
                    if_none_match: if_none_match.as_deref(),
                    range: range.as_deref(),
                    if_range: if_range.as_deref(),
                },
            );
        }
        if management {
            return manage_dispatch(
                &host,
                &path,
                management_public,
                authorization.as_ref().map(|secret| secret.as_str()),
                &bytes,
            );
        }
        dispatch(
            &host,
            &path,
            query.as_deref(),
            authorization.as_ref().map(|secret| secret.as_str()),
            &bytes,
            downloads,
            tls,
        )
    })
    .await
}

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
pub(crate) fn dispatch(
    host: &NetworkHost,
    path: &str,
    query: Option<&str>,
    authorization: Option<&str>,
    bytes: &[u8],
    downloads: Requester,
    tls: Arc<crate::tls::Material>,
) -> Reply {
    if path == "/api/v3/status" {
        let runtime = host.runtime();
        let presentation = match host.sleep().public_presentation(runtime) {
            Ok(v) => v,
            Err(code) => return super::manage::error(StatusCode::SERVICE_UNAVAILABLE, code),
        };
        return json(
            serde_json::json!({"api_version":"3","server_id":host.management().server_id(),"state":presentation.state,"motd":presentation}),
        );
    }
    if matches!(path, "/api/v2/discovery" | "/api/v2/pack/status") {
        let admitted = host.with_policy(|p| {
            host.sessions()
                .authorize_info(authorization, Instant::now(), p)
        });
        if !matches!(admitted, Ok(Ok(()))) {
            return error(StatusCode::UNAUTHORIZED, "pack_session_invalid");
        }
    }
    match path {
        "/api/v2/discovery" => {
            let manifest = discovery::decode_request(bytes)
                .and_then(|request| host.discover(&request))
                .and_then(|manifest| discovery::encode_manifest(&manifest));
            match manifest {
                Ok(bytes) => {
                    let Ok(fingerprint) = tls.fingerprint() else {
                        return error(StatusCode::SERVICE_UNAVAILABLE, "tls_material_unavailable");
                    };
                    let mut reply = response(StatusCode::OK, bytes, "application/json");
                    // Keep the strict versioned manifest unchanged. This is descriptive
                    // leaf DER SHA-256, not a trust grant or an SPKI identity.
                    reply.headers_mut().insert(
                        "x-vesta-tls-sha256-fingerprint",
                        http::HeaderValue::from_str(&fingerprint).expect("hex fingerprint"),
                    );
                    reply
                }
                Err(e) => response(
                    StatusCode::BAD_REQUEST,
                    discovery::encode_failure(&Failure { error: e.code() })
                        .expect("fixed failure encoding"),
                    "application/json",
                ),
            }
        }
        "/api/v2/pack/status" => {
            let installed = match query
                .and_then(|q| q.strip_prefix("installed="))
                .filter(|s| !s.is_empty() && s.len() <= 20 && s.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|s| s.parse::<u64>().ok())
            {
                Some(n) => n,
                None => return error(StatusCode::BAD_REQUEST, "invalid_request"),
            };
            match host.releases().offered() {
                Ok(None) => json(serde_json::json!({"published": false})),
                Ok(Some(release)) => json(
                    serde_json::json!({"published": true, "name": host.configuration().pack().name(), "version": host.configuration().pack().version(), "revision": release.revision(), "minimum_revision": release.minimum_revision(), "display_version": release.display_version(), "status": release.status_for(installed).wire()}),
                ),
                Err(_) => error(StatusCode::SERVICE_UNAVAILABLE, "pack_unavailable"),
            }
        }
        "/api/v2/auth/password" => {
            let Ok(input) = serde_json::from_slice::<Password>(bytes) else {
                return error(StatusCode::BAD_REQUEST, "invalid_request");
            };
            let secret = zeroize::Zeroizing::new(input.password);
            if secret.len() > 1024 {
                return error(StatusCode::BAD_REQUEST, "invalid_request");
            }
            let Some(passwords) = host.passwords() else {
                return error(StatusCode::FORBIDDEN, "pack_access_denied");
            };
            let Ok(verification) = passwords.verify(secret.as_bytes().to_vec()) else {
                return error(StatusCode::SERVICE_UNAVAILABLE, "pack_access_unavailable");
            };
            match verification.status() {
                PasswordVerificationStatus::RateLimited => {
                    // The composed production KDF gate refills verification at
                    // one token per second; this is a retry hint, not a reservation.
                    return rate_limited("password_rate_limited", Duration::from_secs(1));
                }
                PasswordVerificationStatus::Busy => {
                    return error(StatusCode::SERVICE_UNAVAILABLE, "password_busy");
                }
                _ => {}
            }
            match host.with_policy(|policy| policy.grant_password(&verification)) {
                Ok(Some(_)) => {
                    let Some(token) = authorization else {
                        return error(StatusCode::UNAUTHORIZED, "device_session_required");
                    };
                    match host.with_policy(|policy| {
                        host.management()
                            .grant_password(token, &verification, policy)
                    }) {
                        Ok(Ok(())) => json(
                            serde_json::json!({"session":token,"expires_in":900,"granted":true}),
                        ),
                        _ => error(StatusCode::FORBIDDEN, "pack_access_denied"),
                    }
                }
                _ => error(StatusCode::FORBIDDEN, "pack_access_denied"),
            }
        }
        "/api/v2/auth/minecraft/challenge" => {
            let Ok(input) = serde_json::from_slice::<Player>(bytes) else {
                return error(StatusCode::BAD_REQUEST, "invalid_request");
            };
            let (Ok(uuid), Ok(name)) = (
                MinecraftUuid::parse(&input.uuid),
                MinecraftName::parse(&input.name),
            ) else {
                return error(StatusCode::BAD_REQUEST, "invalid_request");
            };
            match host.minecraft().issue(uuid, name) {
                Ok(challenge) => json(
                    serde_json::json!({"challenge": challenge.challenge_id().as_str(), "server_hash": challenge.server_hash().as_str(), "expires_in": challenge.lifetime().as_secs()}),
                ),
                Err(e) => minecraft_error(e.code()),
            }
        }
        "/api/v2/auth/minecraft/complete" => {
            let Ok(input) = serde_json::from_slice::<Completion>(bytes) else {
                return error(StatusCode::BAD_REQUEST, "invalid_request");
            };
            let Ok(challenge) = ChallengeId::parse(&input.challenge) else {
                return error(StatusCode::BAD_REQUEST, "invalid_request");
            };
            match host.minecraft().complete(&challenge) {
                Ok(Some(profile)) => {
                    let (Some(name), Some(key)) = (input.device_name, input.public_key) else {
                        return error(StatusCode::BAD_REQUEST, "invalid_request");
                    };
                    match host.management().enroll_pack_profile_with_invitation(
                        profile,
                        &name,
                        &key,
                        input.invitation_code.as_deref(),
                    ) {
                        Ok(device) => json(
                            serde_json::json!({"device_id":device.device_id,"role":device.role}),
                        ),
                        Err(e) => management_error(e),
                    }
                }
                Ok(None) => error(StatusCode::FORBIDDEN, "pack_access_denied"),
                Err(e) => minecraft_error(e.code()),
            }
        }
        "/api/v2/pack/ticket" | "/api/v2/realtime/ticket" => {
            let secret = authorization.unwrap_or("");
            match host.with_policy(|p| {
                host.sessions().issue_ticket_for(
                    secret,
                    if path == "/api/v2/realtime/ticket" {
                        vesta_control::pack_access::TicketPurpose::Realtime
                    } else {
                        vesta_control::pack_access::TicketPurpose::Download
                    },
                    Instant::now(),
                    p,
                )
            }) {
                Ok(Ok(ticket)) => json(serde_json::json!({"ticket": ticket.expose()})),
                Ok(Err(vesta_control::pack_access::PackAccessError::Invalid)) => {
                    error(StatusCode::UNAUTHORIZED, "pack_session_invalid")
                }
                _ => error(StatusCode::SERVICE_UNAVAILABLE, "pack_session_unavailable"),
            }
        }
        "/api/v2/pack/artifact" => {
            let secret = authorization.unwrap_or("");
            // A session bearer and its download tickets share one session reference.
            let Ok(Ok((reference, _))) = host.with_policy(|p| {
                host.sessions()
                    .authenticate_reference(secret, Instant::now(), p)
                    .or_else(|_| host.sessions().redeem_download(secret, Instant::now(), p))
            }) else {
                return error(StatusCode::UNAUTHORIZED, "pack_session_invalid");
            };
            let release = match host.releases().offered() {
                Ok(Some(r)) => r,
                Ok(None) => return error(StatusCode::NOT_FOUND, "pack_not_published"),
                Err(_) => return error(StatusCode::SERVICE_UNAVAILABLE, "pack_unavailable"),
            };
            let Some(permit) = downloads.downloads.acquire(reference, downloads.peer) else {
                return error(StatusCode::SERVICE_UNAVAILABLE, "download_busy");
            };
            let artifact = release.artifact();
            let Ok(file) = host.releases().artifacts().open_pinned(artifact) else {
                return error(StatusCode::SERVICE_UNAVAILABLE, "pack_unavailable");
            };
            let content_type = match artifact.format() {
                ArtifactFormat::Vesta => "application/vnd.vesta.pack",
                ArtifactFormat::Catalogue => "application/vnd.vesta.catalogue+json",
                ArtifactFormat::Zip | ArtifactFormat::Mrpack => "application/zip",
            };
            let Ok(body) = super::ArtifactBody::new(file, artifact, permit) else {
                return error(StatusCode::SERVICE_UNAVAILABLE, "pack_unavailable");
            };
            let mut reply = http::Response::builder()
                .status(StatusCode::OK)
                .header("content-type", content_type)
                .header("content-length", artifact.size())
                .header("cache-control", "no-store")
                .body(super::ReplyBody::Artifact(Box::new(body)))
                .expect("fixed artifact headers");
            let etag = format!("\"{}\"", artifact.sha256().to_hex());
            let Ok(etag) = http::HeaderValue::from_str(&etag) else {
                return error(StatusCode::SERVICE_UNAVAILABLE, "pack_unavailable");
            };
            reply.headers_mut().insert("etag", etag);
            reply
        }
        _ => error(StatusCode::NOT_FOUND, "endpoint_not_found"),
    }
}
fn minecraft_error(code: &'static str) -> Reply {
    let error = |status, category| super::manage::error_with_reason(status, category, code);
    match code {
        // Production challenge issuance/completion refill one token per second.
        "minecraft_rate_limited" => rate_limited("minecraft_rate_limited", Duration::from_secs(1)),
        "minecraft_busy" => error(StatusCode::SERVICE_UNAVAILABLE, "minecraft_busy"),
        _ => error(StatusCode::SERVICE_UNAVAILABLE, "minecraft_unavailable"),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeviceChallenge {
    device_id: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ManagementSession {
    device_id: String,
    nonce: String,
    signature: String,
}
pub(crate) fn management_error(e: vesta_control::identity::management::ManagementError) -> Reply {
    use vesta_control::identity::management::ManagementError;
    let status = match e {
        ManagementError::PairInvalid | ManagementError::SessionInvalid => StatusCode::UNAUTHORIZED,
        ManagementError::InvalidRequest => StatusCode::BAD_REQUEST,
        ManagementError::Forbidden => StatusCode::FORBIDDEN,
        ManagementError::Saturated | ManagementError::Unavailable => {
            StatusCode::SERVICE_UNAVAILABLE
        }
    };
    error(status, e.code())
}
fn manage_dispatch(
    host: &NetworkHost,
    path: &str,
    public: bool,
    authorization: Option<&str>,
    bytes: &[u8],
) -> Reply {
    let management = host.management();
    if public && path == "/api/v3/manage/password" {
        return managed_password(host, authorization, bytes);
    }
    account_dispatch(
        management,
        host.minecraft(),
        path,
        public,
        authorization,
        bytes,
    )
}
fn managed_password(host: &NetworkHost, authorization: Option<&str>, bytes: &[u8]) -> Reply {
    let management = host.management();
    let Some(token) = authorization else {
        return error(StatusCode::UNAUTHORIZED, "device_session_required");
    };
    let Ok(input) = serde_json::from_slice::<Password>(bytes) else {
        return error(StatusCode::BAD_REQUEST, "invalid_request");
    };
    let Some(passwords) = host.passwords() else {
        return error(StatusCode::FORBIDDEN, "pack_access_denied");
    };
    let verification = match passwords.verify(input.password.into_bytes()) {
        Ok(v) => v,
        Err(_) => {
            return error(StatusCode::SERVICE_UNAVAILABLE, "pack_session_unavailable");
        }
    };
    match host.with_policy(|p| management.grant_password(token, &verification, p)) {
        Ok(Ok(())) => json(serde_json::json!({"granted":true})),
        _ => error(StatusCode::FORBIDDEN, "pack_access_denied"),
    }
}
pub(crate) fn account_dispatch(
    management: &vesta_control::identity::management::ManagementAccess,
    minecraft: &vesta_control::identity::minecraft::MinecraftChallenges,
    path: &str,
    public: bool,
    authorization: Option<&str>,
    bytes: &[u8],
) -> Reply {
    if !public {
        return match authorization.map_or(
            Err(vesta_control::identity::management::ManagementError::SessionInvalid),
            |token| {
                management.authorize(token, vesta_control::identity::Capability::StatusView, None)
            },
        ) {
            Ok(_) => error(StatusCode::NOT_IMPLEMENTED, "not_implemented"),
            Err(e) => management_error(e),
        };
    }
    match path {
        "/api/v3/manage/device/enroll" => {
            error(StatusCode::UNAUTHORIZED, "management_session_invalid")
        }
        "/api/v3/manage/pair" => {
            // A code attaches access to the current account; it is never a
            // replacement for account authentication. The transaction below
            // rechecks identity/revocation and owns invitation consumption.
            let Some(token) = authorization else {
                return error(StatusCode::UNAUTHORIZED, "management_session_invalid");
            };
            if let Err(e) = management.authenticate(token) {
                return management_error(e);
            }
            let Ok(input) = serde_json::from_slice::<InvitationRedemption>(bytes) else {
                return error(StatusCode::BAD_REQUEST, "invalid_request");
            };
            match management.enroll_for(
                &input.code,
                &input.device_name,
                &input.public_key,
                Some(token),
            ) {
                Ok(enrolled) => json(serde_json::json!({
                    "server_id": enrolled.server_id, "principal_id": enrolled.principal_id,
                    "device_id": enrolled.device_id, "role": enrolled.role,
                })),
                Err(e) => management_error(e),
            }
        }
        "/api/v3/manage/minecraft/challenge" => {
            let Ok(input) = serde_json::from_slice::<Player>(bytes) else {
                return error(StatusCode::BAD_REQUEST, "invalid_request");
            };
            let (Ok(uuid), Ok(name)) = (
                MinecraftUuid::parse(&input.uuid),
                MinecraftName::parse(&input.name),
            ) else {
                return error(StatusCode::BAD_REQUEST, "invalid_request");
            };
            match minecraft.issue_management(uuid, name) {
                Ok(c) => json(
                    serde_json::json!({"challenge": c.challenge_id().as_str(), "server_hash": c.server_hash().as_str(), "expires_in": c.lifetime().as_secs()}),
                ),
                Err(e) => minecraft_error(e.code()),
            }
        }
        "/api/v3/manage/minecraft/complete" => {
            let Ok(input) = serde_json::from_slice::<MinecraftEnrollment>(bytes) else {
                return error(StatusCode::BAD_REQUEST, "invalid_request");
            };
            let Ok(challenge) = ChallengeId::parse(&input.challenge) else {
                return error(StatusCode::UNAUTHORIZED, "management_session_invalid");
            };
            match minecraft.complete_management(&challenge) {
                Ok(Some(profile)) => match management.enroll_minecraft_with_invitation(
                    profile,
                    &input.device_name,
                    &input.public_key,
                    input.invitation_code.as_deref(),
                ) {
                    Ok(enrolled) => json(
                        serde_json::json!({"device_id": enrolled.device_id,"role": enrolled.role}),
                    ),
                    Err(e) => management_error(e),
                },
                Ok(None) => error(StatusCode::UNAUTHORIZED, "management_session_invalid"),
                Err(e) => minecraft_error(e.code()),
            }
        }
        "/api/v3/manage/session/challenge" => {
            let Ok(input) = serde_json::from_slice::<DeviceChallenge>(bytes) else {
                return error(StatusCode::BAD_REQUEST, "invalid_request");
            };
            match management.challenge(&input.device_id) {
                Ok(nonce) => json(
                    serde_json::json!({"server_id": management.server_id(), "nonce": nonce.expose(), "expires_in_seconds": 60, "purpose": vesta_control::identity::management::SESSION_PURPOSE}),
                ),
                Err(e) => management_error(e),
            }
        }
        "/api/v3/manage/session" => {
            let Ok(input) = serde_json::from_slice::<ManagementSession>(bytes) else {
                return error(StatusCode::BAD_REQUEST, "invalid_request");
            };
            match management.session(&input.device_id, &input.nonce, &input.signature) {
                Ok(token) => json(
                    serde_json::json!({"server_id": management.server_id(), "token": token.secret.expose(), "expires_at_ms": token.expires_at_ms}),
                ),
                Err(e) => management_error(e),
            }
        }
        _ => error(StatusCode::NOT_FOUND, "not_found"),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InvitationRedemption {
    code: String,
    device_name: String,
    public_key: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MinecraftEnrollment {
    #[serde(default)]
    invitation_code: Option<String>,
    challenge: String,
    device_name: String,
    public_key: String,
}

/// Exactly one syntactically valid bearer. No query, cookie or duplicate fallback.
pub(super) fn bearer(headers: &http::HeaderMap) -> Option<&str> {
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
