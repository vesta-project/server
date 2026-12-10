//! Host people, Host roles (presets) and the Host audit on `/v1`
//! (`host-people-v1`, `host-audit-v1`).
//!
//! The old `/v1/host/manage/{people,role-presets,capabilities}` on native
//! paths with today's rules: only the paths, the casing and the precondition
//! change. Every change takes the Host revision in `If-Match: "<revision>"`
//! instead of `expected_version` in the body (`428` without it, `412` with
//! `currentRevision` when it is stale); each reply carries the new `revision`.
use super::access::{access_error, version};
use super::*;
use vesta_control::machine::{
    host_audit::{HostAuditCursor, HostAuditSource},
    roles::RoleFields,
};

fn camel(value: serde_json::Value) -> serde_json::Value {
    crate::manage::backups_v1::camel(value)
}

fn invalid() -> Reply {
    failure(StatusCode::BAD_REQUEST, "invalid_request")
}

pub(super) fn dispatch(
    router: &HostRouter,
    device: &Device,
    method: &Method,
    path: &str,
    query: Option<&str>,
    if_match: Option<&str>,
    body: &[u8],
) -> Reply {
    let state = &router.identity.state;
    let actor = Actor::Account(device.account_id);
    if query.is_some() {
        return invalid();
    }
    let current = || state.snapshot().ok().map(|s| s.revision.to_string());
    let stale = || {
        let mut reply = routes::json(json!({"error":{
            "code":"precondition_failed","requestId":Uuid::new_v4(),"currentRevision":current()}}));
        *reply.status_mut() = StatusCode::PRECONDITION_FAILED;
        reply
    };
    let refused = |e: vesta_control::ControlError| {
        let reply = access_error(e);
        if reply.status() == StatusCode::PRECONDITION_FAILED {
            stale()
        } else {
            reply
        }
    };
    let expected = || -> Result<u64, Reply> {
        let Some(raw) = if_match else {
            return Err(failure(
                StatusCode::PRECONDITION_REQUIRED,
                "precondition_required",
            ));
        };
        let raw = raw.trim();
        let raw = raw
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .unwrap_or(raw);
        version(raw).map_err(|_| stale())
    };
    let person = |id: &str| {
        Uuid::parse_str(id).map_err(|_| failure(StatusCode::NOT_FOUND, "person_not_found"))
    };
    let role = |id: &str| {
        Uuid::parse_str(id).map_err(|_| failure(StatusCode::NOT_FOUND, "role_not_found"))
    };
    // A state reply `{version, <list>}` as `{items, next, revision}`.
    let listed = |value: serde_json::Value, list: &str| {
        routes::json(json!({
            "items": camel(value[list].clone()),
            "next": null,
            "revision": value["version"],
        }))
    };
    // A state reply `{version, <member>}` as `{<as>, revision}`.
    let written = |mut value: serde_json::Value, member: &str, name: &str| {
        let revision = value["version"].take();
        let mut reply = serde_json::Map::new();
        reply.insert(name.into(), camel(value[member].take()));
        reply.insert("revision".into(), revision);
        routes::json(serde_json::Value::Object(reply))
    };
    macro_rules! tri {
        ($e:expr) => {
            match $e {
                Ok(v) => v,
                Err(reply) => return reply,
            }
        };
    }
    let empty = body.is_empty();
    let segments: Vec<&str> = path
        .strip_prefix("/v1/host/")
        .unwrap_or_default()
        .split('/')
        .collect();
    match (method.as_str(), segments.as_slice()) {
        ("GET", ["people"]) if empty => match state.host_people(actor) {
            Ok(value) => listed(value, "people"),
            Err(e) => access_error(e),
        },
        ("PUT", ["people", account, "capabilities"]) => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Change {
                capabilities: Vec<String>,
            }
            let account = tri!(person(account));
            let Ok(input) = serde_json::from_slice::<Change>(body) else {
                return invalid();
            };
            let expected = tri!(expected());
            match state.set_host_capabilities(actor, account, expected, &input.capabilities) {
                Ok(value) => {
                    tri!(router.refresh_worker_policies(None));
                    written(value, "person", "person")
                }
                Err(e) => refused(e),
            }
        }
        ("GET", ["people", account, "memberships"]) if empty => {
            let account = tri!(person(account));
            match state.host_memberships(actor, account) {
                Ok(value) => listed(value, "memberships"),
                Err(e) => access_error(e),
            }
        }
        ("PUT", ["people", account, "memberships", server]) => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields, rename_all = "camelCase")]
            struct Change {
                // Required key; null removes the membership.
                role_id: Option<String>,
            }
            let account = tri!(person(account));
            let Ok(server) = Uuid::parse_str(server) else {
                return problem::reply(StatusCode::NOT_FOUND, "server_not_found");
            };
            let has_key = serde_json::from_slice::<serde_json::Value>(body)
                .ok()
                .is_some_and(|v| v.get("roleId").is_some());
            let input = match serde_json::from_slice::<Change>(body) {
                Ok(input) if has_key => input,
                _ => return invalid(),
            };
            let expected = tri!(expected());
            match state.set_host_membership(
                actor,
                account,
                server,
                expected,
                input.role_id.as_deref(),
            ) {
                Ok((snapshot, role)) => {
                    tri!(router.refresh_worker_policies(Some(server)));
                    routes::json(json!({
                        "serverId": server,
                        "roleId": role.map(EffectiveRole::id),
                        "revision": snapshot.revision.to_string(),
                    }))
                }
                Err(e) => refused(e),
            }
        }
        ("GET", ["roles"]) if empty => match state.role_presets(actor) {
            Ok(value) => listed(value, "presets"),
            Err(e) => access_error(e),
        },
        ("GET", ["roles", "capabilities"]) if empty => {
            match state.has_host_capability(actor, vesta_control::identity::Capability::HostView) {
                Ok(true) => routes::json(json!({
                    "items": access::catalog::capability_catalog()["capabilities"].clone(),
                    "next": null,
                })),
                Ok(false) => failure(StatusCode::FORBIDDEN, "management_forbidden"),
                Err(e) => access_error(e),
            }
        }
        ("POST", ["roles"]) => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields, rename_all = "camelCase")]
            struct Save {
                server_id: Uuid,
                role_id: String,
                #[serde(default)]
                default_for_new_servers: bool,
            }
            let Ok(input) = serde_json::from_slice::<Save>(body) else {
                return invalid();
            };
            let expected = tri!(expected());
            match state.save_role_preset(
                actor,
                input.server_id,
                &input.role_id,
                expected,
                input.default_for_new_servers,
            ) {
                Ok(value) => {
                    let mut reply = written(value, "preset", "role");
                    *reply.status_mut() = StatusCode::CREATED;
                    reply
                }
                Err(e) => refused(e),
            }
        }
        ("PATCH", ["roles", id]) => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields, rename_all = "camelCase")]
            struct Patch {
                name: Option<String>,
                rank: Option<i32>,
                capabilities: Option<Vec<vesta_control::machine::roles::Grant>>,
                default_for_new_servers: Option<bool>,
            }
            let id = tri!(role(id));
            let input = match serde_json::from_slice::<Patch>(body) {
                Ok(input)
                    if input.name.is_some()
                        || input.rank.is_some()
                        || input.capabilities.is_some()
                        || input.default_for_new_servers.is_some() =>
                {
                    input
                }
                _ => return invalid(),
            };
            let expected = tri!(expected());
            match state.patch_role_preset(
                actor,
                id,
                expected,
                RoleFields {
                    name: input.name,
                    rank: input.rank,
                    capabilities: input.capabilities,
                },
                input.default_for_new_servers,
            ) {
                Ok(value) => written(value, "preset", "role"),
                Err(e) => refused(e),
            }
        }
        ("DELETE", ["roles", id]) if empty => {
            let id = tri!(role(id));
            let expected = tri!(expected());
            match state.delete_role_preset(actor, id, expected) {
                Ok(value) => written(value, "id", "id"),
                Err(e) => refused(e),
            }
        }
        ("POST", ["roles", id, "apply"]) => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields, rename_all = "camelCase")]
            struct Apply {
                server_id: Uuid,
            }
            let id = tri!(role(id));
            let Ok(input) = serde_json::from_slice::<Apply>(body) else {
                return invalid();
            };
            let expected = tri!(expected());
            match state.apply_role_preset(actor, id, input.server_id, expected) {
                Ok(mut value) => {
                    tri!(router.refresh_worker_policies(Some(input.server_id)));
                    routes::json(json!({
                        "serverId": input.server_id,
                        "serverRole": camel(value["role"].take()),
                        "revision": value["version"].take(),
                    }))
                }
                Err(e) => refused(e),
            }
        }
        _ => invalid(),
    }
}

/// `GET /v1/host/audit?cursor=&limit=`: the destructive-call record and the
/// Host change log, newest first. Host owners only (the route's scope).
pub(super) fn audit(router: &HostRouter, query: Option<&str>) -> Reply {
    let (mut after, mut limit) = (None, 50u32);
    let mut seen = std::collections::HashSet::new();
    for (name, value) in url::form_urlencoded::parse(query.unwrap_or("").as_bytes()) {
        if !seen.insert(name.clone()) {
            return invalid();
        }
        match name.as_ref() {
            "limit" => match value.parse::<u32>() {
                Ok(n) if (1..=100).contains(&n) && n.to_string() == value => limit = n,
                _ => return invalid(),
            },
            "cursor" => match parse_cursor(&value) {
                Some(cursor) => after = Some(cursor),
                None => return invalid(),
            },
            _ => return invalid(),
        }
    }
    let (entries, more) = match router.identity.state.host_audit(after, limit) {
        Ok(page) => page,
        Err(_) => return failure(StatusCode::SERVICE_UNAVAILABLE, "audit_unavailable"),
    };
    let next = more
        .then(|| entries.last().map(|e| cursor_text(e.cursor())))
        .flatten();
    let items: Vec<_> = entries
        .iter()
        .map(|e| {
            json!({
                "id": format!("{}-{}", e.source.as_str(), e.sequence),
                "source": e.source.as_str(),
                "action": e.action,
                "actor": e.actor,
                "deviceId": e.device_id,
                "target": e.target,
                "at": chrono::DateTime::from_timestamp_millis(e.at_ms)
                    .map(|d| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
                "status": e.status,
                "revision": e.revision.map(|r| r.to_string()),
            })
        })
        .collect();
    routes::json(json!({"items": items, "next": next}))
}

fn cursor_text(cursor: HostAuditCursor) -> String {
    let source = match cursor.source {
        HostAuditSource::Call => 'c',
        HostAuditSource::Change => 'h',
    };
    format!("{}.{source}.{}", cursor.at_ms, cursor.sequence)
}

fn parse_cursor(text: &str) -> Option<HostAuditCursor> {
    let mut parts = text.split('.');
    let (at, source, sequence) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() {
        return None;
    }
    let number = |s: &str| {
        s.parse::<i64>()
            .ok()
            .filter(|n| *n >= 0 && n.to_string() == s)
    };
    Some(HostAuditCursor {
        at_ms: number(at)?,
        source: match source {
            "c" => HostAuditSource::Call,
            "h" => HostAuditSource::Change,
            _ => return None,
        },
        sequence: number(sequence)?,
    })
}
