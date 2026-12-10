//! Content management is capability-gated independently of owner software control.
use super::{Request, decode, error, management_error, ok};
use crate::Reply;
use http::{Method, StatusCode};
use serde::Deserialize;
use vesta_control::{content::*, host::NetworkHost, identity::Capability};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Install {
    #[serde(default)]
    pub kind: ContentKind,
    pub provider: String,
    pub project_id: String,
    pub version_id: String,
    pub path: Option<String>,
    pub expected_sha256: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Cancel {
    id: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Identify {
    path: String,
}
fn value(result: vesta_control::files::Result<impl serde::Serialize>) -> Reply {
    match result {
        Ok(result) => match serde_json::to_value(result) {
            Ok(result) => ok(result),
            Err(_) => error(StatusCode::SERVICE_UNAVAILABLE, "temporarily_unavailable"),
        },
        Err(error) => super::files::file_error(error),
    }
}
pub(super) fn dispatch(host: &NetworkHost, request: Request<'_>) -> Reply {
    #[cfg(feature = "latency-probe")]
    vesta_control::latency_probe::begin();
    let Some(token) = request.authorization else {
        return error(StatusCode::UNAUTHORIZED, "management_session_invalid");
    };
    let subject = match host.management().authenticate(token) {
        Ok(subject) => subject,
        Err(e) => return management_error(e),
    };
    let summary = request.method == Method::GET
        && request.path == "/api/v3/manage/content"
        && request.query == Some("view=summary");
    if (request.query.is_some() && !summary)
        || request.if_match.is_some()
        || request.if_none_match.is_some()
        || request.range.is_some()
        || request.if_range.is_some()
        || request.bytes.len() > 65536
    {
        return error(StatusCode::BAD_REQUEST, "invalid_request");
    }
    let action = request
        .path
        .strip_prefix("/api/v3/manage/")
        .unwrap_or_default();
    if action == "content" && request.method == Method::GET {
        if !request.bytes.is_empty() {
            return error(StatusCode::BAD_REQUEST, "invalid_request");
        }
        let (family, version) = match host.software().map(|s| s.content_target()).transpose() {
            Ok(value) => value.unwrap_or((None, None)),
            Err(_) => {
                return error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "software_state_unavailable",
                );
            }
        };
        let world = match host.files().world(&subject) {
            Ok(world) => world,
            Err(e) => return super::files::file_error(e),
        };
        #[cfg(feature = "latency-probe")]
        let inventory_start = std::time::Instant::now();
        let result = host.files().content_inventory_view(
            &subject,
            family,
            version.unwrap_or_else(|| host.configuration().pack().minecraft_version().into()),
            &world,
            summary,
        );
        // The machine identifies newly observed content in the background.
        if !summary && let Ok(inventory) = &result {
            host.files().identify_unknown_in_background(inventory);
        }
        #[cfg(feature = "latency-probe")]
        let inventory_ns = inventory_start.elapsed().as_nanos();
        #[allow(unused_mut)]
        let mut reply = value(result);
        #[cfg(feature = "latency-probe")]
        {
            let metrics = vesta_control::latency_probe::finish();
            let data = serde_json::json!({"inventory_ns":inventory_ns,"metrics":metrics});
            reply.headers_mut().insert(
                "x-vesta-latency-probe",
                http::HeaderValue::from_str(&data.to_string()).unwrap(),
            );
        }
        return reply;
    }
    if request.method != Method::POST {
        return error(StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed");
    }
    if let Err(e) = host
        .management()
        .authorize(token, Capability::ContentInstall, None)
    {
        return management_error(e);
    }
    // Preserve pre-body admission: malformed requests must not bypass a missing
    // file capability or reach provider work under content.install alone.
    let write_capability = match action {
        "content/install" => Some(Capability::FilesCreate),
        "content/update" => Some(Capability::FilesOverwrite),
        _ => None,
    };
    if let Some(capability) = write_capability
        && let Err(e) = host.files().check_remote_surface(&subject, &[capability])
    {
        return super::files::file_error(e);
    }
    let Some(key) = super::key(
        request.idempotency,
        host.database().server_id(),
        subject.device.as_str(),
        request.path,
    ) else {
        return error(StatusCode::BAD_REQUEST, "idempotency_key_required");
    };
    if action == "content/mutate" {
        let Some(input) = decode::<ContentMutation>(request.bytes) else {
            return error(StatusCode::BAD_REQUEST, "invalid_request");
        };
        if matches!(
            &input,
            ContentMutation::Enable {
                kind: ContentKind::Datapack,
                ..
            } | ContentMutation::Disable {
                kind: ContentKind::Datapack,
                ..
            }
        ) {
            return error(
                StatusCode::CONFLICT,
                "content_datapack_toggle_requires_world",
            );
        }
        return value(
            host.files()
                .content_mutate(host.runtime(), &subject, &key, input),
        );
    }
    if action == "content/cancel" {
        let Some(input) = decode::<Cancel>(request.bytes) else {
            return error(StatusCode::BAD_REQUEST, "invalid_request");
        };
        return value(
            host.files()
                .content_cancel_remote(&subject, &input.id, &key),
        );
    }
    if action == "content/identify" {
        let Some(input) = decode::<Identify>(request.bytes) else {
            return error(StatusCode::BAD_REQUEST, "invalid_request");
        };
        return value(host.files().content_identify(&subject, &input.path));
    }
    if matches!(action, "content/install" | "content/update") {
        let Some(input) = decode::<Install>(request.bytes) else {
            return error(StatusCode::BAD_REQUEST, "invalid_request");
        };
        if (action == "content/update") != (input.path.is_some() && input.expected_sha256.is_some())
            || (input.path.is_some() != input.expected_sha256.is_some())
        {
            return error(StatusCode::BAD_REQUEST, "invalid_request");
        }
        let replace = input.path.as_deref().zip(input.expected_sha256.as_deref());
        return match install(
            host,
            &subject,
            &key,
            Install {
                kind: input.kind,
                provider: input.provider.clone(),
                project_id: input.project_id.clone(),
                version_id: input.version_id.clone(),
                path: None,
                expected_sha256: None,
            },
            replace,
            super::files::file_error,
        ) {
            Ok(change) => value(Ok(change)),
            Err(reply) => reply,
        };
    }
    error(StatusCode::BAD_REQUEST, "invalid_request")
}

/// The provider install both API versions share: resolve, download, then
/// stage the file (applied now while the game is stopped). `replace` names
/// the file an update overwrites and its current SHA-256.
#[allow(
    clippy::result_large_err,
    reason = "early error replies are returned directly as HTTP responses"
)]
pub(super) fn install(
    host: &NetworkHost,
    subject: &vesta_control::identity::Subject,
    key: &str,
    input: Install,
    replace: Option<(&str, &str)>,
    file_error: fn(vesta_control::files::FileError) -> Reply,
) -> std::result::Result<ContentChange, Reply> {
    let provider = match input.provider.as_str() {
        "modrinth" => Provider::Modrinth,
        "curseforge" => Provider::Curseforge,
        _ => return Err(error(StatusCode::BAD_REQUEST, "invalid_request")),
    };
    let (family, _version) = match host.software().map(|s| s.content_target()).transpose() {
        Ok(value) => value.unwrap_or((None, None)),
        Err(_) => {
            return Err(error(
                StatusCode::SERVICE_UNAVAILABLE,
                "software_state_unavailable",
            ));
        }
    };
    let world_name = if input.kind == ContentKind::Datapack {
        match host.files().world(subject) {
            Ok(world) => world.name,
            Err(e) => return Err(file_error(e)),
        }
    } else {
        String::new()
    };
    let directory = match input.kind.directory(family.as_deref(), &world_name) {
        Ok(dir) => dir,
        Err(ContentError::ModsUnsupported) => {
            return Err(error(StatusCode::CONFLICT, "content_mods_unsupported"));
        }
        Err(ContentError::PluginsUnsupported) => {
            return Err(error(StatusCode::CONFLICT, "content_plugins_unsupported"));
        }
        Err(_) => return Err(error(StatusCode::BAD_REQUEST, "invalid_request")),
    };
    let providers = UreqProviderClient::configured();
    let http = UreqDownloadHttp::default();
    let registry = TrustedSourceRegistry::default();
    let installer = ContentInstaller::new(host.files(), &providers, &http, &registry);
    installer
        .install_content(
            host.runtime(),
            subject,
            key,
            &InstallRequest::Provider {
                provider,
                project_id: input.project_id,
                version_id: input.version_id,
            },
            input.kind,
            &directory,
            replace,
        )
        .map_err(|e| match e {
            ContentError::ProviderNotConfigured => error(
                StatusCode::SERVICE_UNAVAILABLE,
                "content_provider_not_configured",
            ),
            ContentError::UrlRefusal { rule, item } => {
                super::pack_error(vesta_control::packs::ReleaseError::Refusal {
                    code: "content_pack_source_unsafe",
                    rule,
                    item,
                })
            }
            ContentError::File(e) => file_error(e),
            ContentError::TooLarge => error(StatusCode::PAYLOAD_TOO_LARGE, "pack_too_large"),
            ContentError::DownloadUnavailable { .. } => error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "content_pack_download_unavailable",
            ),
            ContentError::HashMismatch => {
                error(StatusCode::BAD_GATEWAY, "content_pack_hash_mismatch")
            }
            ContentError::InvalidMetadata => {
                error(StatusCode::BAD_GATEWAY, "content_pack_metadata_invalid")
            }
            ContentError::UnsafeFilename
            | ContentError::DisallowedUrl
            | ContentError::TooManyRedirects => {
                error(StatusCode::BAD_GATEWAY, "content_pack_source_unsafe")
            }
            ContentError::DownloadFailed => {
                error(StatusCode::BAD_GATEWAY, "content_pack_download_failed")
            }
            ContentError::InvalidRequest => error(StatusCode::BAD_REQUEST, "invalid_request"),
            _ => error(StatusCode::SERVICE_UNAVAILABLE, "temporarily_unavailable"),
        })
}
