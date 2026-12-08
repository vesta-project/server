//! `PATCH /v1/servers/{id}`: the Host-held settings of one server.
//!
//! Startup and default access are edited in one Host state transaction, each
//! with its own authorization. `enabled` starts or stops the server's worker,
//! which no transaction covers, so it must be sent on its own.
use super::access::access_error;
use super::*;
use sha2::{Digest, Sha256};
use vesta_control::machine::{
    registry::Visibility,
    server_settings::{ServerSettingsPatch, ServerSettingsView},
    startup::{StartupAction, StartupSettings},
};

fn action_name(action: StartupAction) -> &'static str {
    match action {
        StartupAction::RestorePrevious => "restorePrevious",
        StartupAction::StayStopped => "stayStopped",
        StartupAction::Sleep => "sleep",
        StartupAction::Start => "start",
    }
}

fn action(value: &serde_json::Value) -> Option<StartupAction> {
    Some(match value.as_str()? {
        "restorePrevious" => StartupAction::RestorePrevious,
        "stayStopped" => StartupAction::StayStopped,
        "sleep" => StartupAction::Sleep,
        "start" => StartupAction::Start,
        _ => return None,
    })
}

fn representation(server: Uuid, view: &ServerSettingsView) -> serde_json::Value {
    let mut value = json!({"enabled": view.enabled});
    if let Some(startup) = view.startup {
        value["startup"] = json!({
            "onAgentStart": action_name(startup.on_agent_start),
            "startDelaySeconds": startup.start_delay_seconds,
        });
    }
    if let Some(access) = &view.default_access {
        value["defaultAccess"] = json!({
            "defaultRoleId": access.default_role_id,
            "visibility": access.visibility,
        });
    }
    // The validator covers exactly what this caller can see of this server.
    let digest = Sha256::digest(
        serde_json::to_vec(&json!({"server": server, "settings": value})).expect("JSON"),
    );
    value["revision"] = json!(format!("\"{digest:x}\""));
    value
}

/// Startup settings a server without saved ones would report.
fn fallback(router: &HostRouter, server: Uuid) -> StartupSettings {
    let worker = router
        .workers
        .lock()
        .ok()
        .and_then(|workers| workers.iter().find(|w| w.server_id() == server).cloned());
    StartupSettings {
        on_agent_start: worker
            .as_deref()
            .map(ServerWorker::configured_startup)
            .unwrap_or_default(),
        start_delay_seconds: 0,
    }
}

/// The caller's settings view with its `revision` (the `If-Match` validator),
/// for the workspace summary.
pub(super) fn view(
    router: &HostRouter,
    device: &Device,
    server: Uuid,
) -> Option<serde_json::Value> {
    let view = router
        .identity
        .state
        .server_settings(
            Actor::Account(device.account_id),
            server,
            fallback(router, server),
        )
        .ok()?;
    Some(representation(server, &view))
}

enum Edit {
    Enabled(bool),
    Settings(ServerSettingsPatch),
}

fn bad(code: &str) -> Reply {
    problem::reply(StatusCode::BAD_REQUEST, code)
}

/// Missing members leave a setting as it is. `null` is refused, except
/// `defaultAccess.defaultRoleId: null`, which removes the default role.
/// Unknown members are refused.
fn edit(bytes: &[u8]) -> Result<Edit, Reply> {
    let body =
        serde_json::from_slice::<serde_json::Value>(bytes).map_err(|_| bad("invalid_request"))?;
    let fields = body.as_object().ok_or_else(|| bad("invalid_request"))?;
    if fields.is_empty()
        || fields
            .keys()
            .any(|k| !matches!(k.as_str(), "enabled" | "startup" | "defaultAccess"))
    {
        return Err(bad("invalid_request"));
    }
    if let Some(enabled) = fields.get("enabled") {
        if fields.len() > 1 {
            return Err(bad("settings_not_atomic"));
        }
        return enabled
            .as_bool()
            .map(Edit::Enabled)
            .ok_or_else(|| bad("invalid_request"));
    }
    let members = |name: &str, allowed: &[&str]| -> Result<Option<&serde_json::Map<_, _>>, Reply> {
        let Some(value) = fields.get(name) else {
            return Ok(None);
        };
        let object = value.as_object().ok_or_else(|| bad("invalid_request"))?;
        if object.is_empty() || object.keys().any(|k| !allowed.contains(&k.as_str())) {
            return Err(bad("invalid_request"));
        }
        Ok(Some(object))
    };
    let mut patch = ServerSettingsPatch::default();
    if let Some(startup) = members("startup", &["onAgentStart", "startDelaySeconds"])? {
        if let Some(value) = startup.get("onAgentStart") {
            patch.on_agent_start = Some(action(value).ok_or_else(|| bad("invalid_request"))?);
        }
        if let Some(value) = startup.get("startDelaySeconds") {
            patch.start_delay_seconds = Some(
                value
                    .as_u64()
                    .and_then(|v| u32::try_from(v).ok())
                    .filter(|v| *v <= 3600)
                    .ok_or_else(|| bad("invalid_request"))?,
            );
        }
    }
    if let Some(access) = members("defaultAccess", &["defaultRoleId", "visibility"])? {
        if let Some(value) = access.get("defaultRoleId") {
            patch.default_role_id = Some(match value {
                serde_json::Value::Null => None,
                serde_json::Value::String(id) if !id.is_empty() && id.len() <= 64 => {
                    Some(id.clone())
                }
                _ => return Err(bad("invalid_request")),
            });
        }
        if let Some(value) = access.get("visibility") {
            patch.visibility = Some(
                serde_json::from_value::<Visibility>(value.clone())
                    .map_err(|_| bad("invalid_request"))?,
            );
        }
    }
    Ok(Edit::Settings(patch))
}

pub(super) fn patch(
    app: &Application,
    device: &Device,
    path: &str,
    headers: &http::HeaderMap,
    bytes: &[u8],
) -> Reply {
    let router = &app.router;
    let state = &router.identity.state;
    let not_found = || problem::reply(StatusCode::NOT_FOUND, "server_not_found");
    let Ok(server) = Uuid::parse_str(path.trim_start_matches("/v1/servers/")) else {
        return not_found();
    };
    if !state
        .effective_role(device.account_id, server)
        .is_ok_and(|role| role.is_some())
    {
        return not_found();
    }
    let edit = match edit(bytes) {
        Ok(edit) => edit,
        Err(reply) => return reply,
    };
    if matches!(edit, Edit::Enabled(_))
        && let Some(reply) =
            app.check_update_barrier(&route_table::ENABLEMENT_FENCE, &Method::PATCH)
    {
        return reply;
    }
    let mut matches = headers.get_all(http::header::IF_MATCH).iter();
    let (Some(expected), None) = (matches.next(), matches.next()) else {
        return problem::reply(StatusCode::PRECONDITION_REQUIRED, "precondition_required");
    };
    // Serialize with removal and enablement, as the old setting routes do.
    let Ok(_admission) = router.removal_lock.lock() else {
        return problem::reply(StatusCode::SERVICE_UNAVAILABLE, "host_unavailable");
    };
    let actor = Actor::Account(device.account_id);
    let fallback = fallback(router, server);
    let current = match state.server_settings(actor, server, fallback) {
        Ok(view) => view,
        Err(error) => return access_error(error),
    };
    if expected.as_bytes()
        != representation(server, &current)["revision"]
            .as_str()
            .unwrap_or_default()
            .as_bytes()
    {
        return problem::reply(StatusCode::PRECONDITION_FAILED, "precondition_failed");
    }
    // Every write below also requires the Host revision the validator was
    // computed at, so the check above still holds when the change lands.
    let result = match edit {
        Edit::Enabled(turn_on) => {
            enablement::apply(router, device, server, current.revision, turn_on)
        }
        Edit::Settings(patch) => state
            .patch_server_settings(actor, server, current.revision, fallback, &patch)
            .map_err(access_error)
            .and_then(|_| {
                if patch.default_role_id.is_some() || patch.visibility.is_some() {
                    router.refresh_worker_policies(Some(server))
                } else {
                    Ok(())
                }
            }),
    };
    if let Err(reply) = result {
        return reply;
    }
    let after = match state.server_settings(actor, server, fallback) {
        Ok(view) => view,
        Err(error) => return access_error(error),
    };
    let value = representation(server, &after);
    let tag = value["revision"].as_str().unwrap_or_default().to_owned();
    let mut reply = routes::json(value);
    if let Ok(tag) = http::HeaderValue::from_str(&tag) {
        reply.headers_mut().insert(http::header::ETAG, tag);
    }
    reply
}
