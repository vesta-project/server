use super::*;
use std::sync::Weak;
use vesta_control::machine::removed::{self, RemoveRequest};

pub(super) fn start_janitor(app: Weak<Application>) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(5));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            let Some(router) = app.upgrade().map(|app| app.router.clone()) else {
                return;
            };
            if router.is_stopping() {
                return;
            }
            let _ = tokio::task::spawn_blocking(move || {
                enablement::reap(&router);
                if let Some(jobs) = router.imports() {
                    let state = &router.identity.state;
                    if removed::purge_expired(state, jobs.servers_root(), state.now_ms())
                        .is_ok_and(|purged| purged > 0)
                    {
                        router.storage.refresh();
                    }
                }
            })
            .await;
        }
    });
}

pub(super) fn removed_routes(
    router: &HostRouter,
    device: &Device,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &http::HeaderMap,
    bytes: &[u8],
) -> Reply {
    let state = &router.identity.state;
    match state.host_role(device.account_id) {
        Ok(Some(_)) => (),
        Ok(None) => return failure(StatusCode::FORBIDDEN, "forbidden"),
        Err(_) => return failure(StatusCode::SERVICE_UNAVAILABLE, "host_unavailable"),
    }
    let Some(jobs) = router.imports() else {
        return failure(StatusCode::SERVICE_UNAVAILABLE, "unavailable");
    };
    let servers = jobs.servers_root();
    let reply = |value| routes::json(value);
    if *method == Method::GET && path == "/v1/host/servers/removed" {
        let cursor = match query {
            None => None,
            Some(raw) => match raw.strip_prefix("cursor=").filter(|s| !s.is_empty()) {
                Some(cursor) => Some(cursor),
                None => return failure(StatusCode::BAD_REQUEST, "invalid_request"),
            },
        };
        return match removed::list_page(state, servers, device.account_id, cursor) {
            Ok(mut value) => {
                decorate(router, jobs, &mut value);
                reply(value)
            }
            Err(e) => error(e),
        };
    }
    let Some(suffix) = path.strip_prefix("/v1/host/servers/removed/") else {
        return failure(StatusCode::NOT_FOUND, "not_found");
    };
    let (id, action) = suffix.split_once('/').unwrap_or((suffix, ""));
    // `removed/{id}/` is not another spelling of purge; only the audited row is.
    if suffix.contains('/') && action.is_empty() {
        return failure(StatusCode::NOT_FOUND, "not_found");
    }
    let Ok(id) = Uuid::parse_str(id) else {
        return failure(StatusCode::NOT_FOUND, "not_found");
    };
    let headers = headers.get_all("idempotency-key");
    let mut values = headers.iter();
    let key = values
        .next()
        .and_then(|v| v.to_str().ok())
        .and_then(|v| Uuid::parse_str(v).ok());
    let Some(key) = key.filter(|_| values.next().is_none()) else {
        return failure(StatusCode::BAD_REQUEST, "idempotency_key_required");
    };
    let _guard = match router.removal_lock.lock() {
        Ok(guard) => guard,
        Err(_) => return failure(StatusCode::SERVICE_UNAVAILABLE, "unavailable"),
    };
    match (method, action) {
        (&Method::POST, "restore") => {
            let request = match parse(bytes) {
                Ok(request) => request,
                Err(reply) => return reply,
            };
            removed::restore_remote(state, servers, device.account_id, id, key, &request)
                .map(reply)
                .unwrap_or_else(error)
        }
        (&Method::DELETE, "") => {
            let request = match parse(bytes) {
                Ok(request) => request,
                Err(reply) => return reply,
            };
            let measured = router
                .storage
                .removed_size(id)
                .or_else(|| router.storage.active_size(id));
            match removed::queue_purge(
                state,
                servers,
                device.account_id,
                id,
                key,
                &request,
                measured,
            ) {
                Ok(value) => {
                    router.storage.refresh();
                    accepted(value)
                }
                Err(e) => error(e),
            }
        }
        _ => failure(StatusCode::NOT_FOUND, "not_found"),
    }
}

fn accepted(value: serde_json::Value) -> Reply {
    let mut reply = routes::json(value);
    *reply.status_mut() = StatusCode::ACCEPTED;
    reply
}

fn remove_reply(record: &removed::Removed) -> Reply {
    if record.permanently {
        accepted(record.purge_reply())
    } else {
        routes::json(record.reply())
    }
}
fn may_remove(router: &HostRouter, device: &Device) -> bool {
    router
        .identity
        .state
        .has_host_capability(
            Actor::Account(device.account_id),
            vesta_control::identity::Capability::HostServersRemove,
        )
        .is_ok_and(|allowed| allowed)
}

pub(super) fn dispatch(router: &HostRouter, device: &Device, path: &str, bytes: &[u8]) -> Reply {
    if !may_remove(router, device) {
        return failure(StatusCode::FORBIDDEN, "forbidden");
    }
    let Some(id) = path
        .strip_prefix("/v1/host/servers/")
        .and_then(|s| Uuid::parse_str(s).ok())
    else {
        return failure(StatusCode::NOT_FOUND, "not_found");
    };
    let req: RemoveRequest = match serde_json::from_slice(bytes) {
        Ok(v) => v,
        Err(_) => return failure(StatusCode::BAD_REQUEST, "invalid_request"),
    };
    let _lock = match router.removal_lock.lock() {
        Ok(v) => v,
        Err(_) => return failure(StatusCode::SERVICE_UNAVAILABLE, "unavailable"),
    };
    match remove(router, device, id, &req, true, error) {
        Ok(record) => remove_reply(&record),
        Err(reply) => reply,
    }
}

/// `DELETE /v1/servers/{id}`: no body and no typed name. The removal is always
/// soft; the reply names it (`removalId`, `revision`, `purgeAfter`) so the
/// launcher can offer Undo. An `Idempotency-Key` (UUID) is optional; with it a
/// repeat returns the same removal.
pub(super) fn remove_v1(
    router: &HostRouter,
    device: &Device,
    path: &str,
    query: Option<&str>,
    headers: &http::HeaderMap,
    bytes: &[u8],
) -> Reply {
    if !may_remove(router, device) {
        return failure(StatusCode::FORBIDDEN, "forbidden");
    }
    if query.is_some() || !bytes.is_empty() {
        return failure(StatusCode::BAD_REQUEST, "invalid_request");
    }
    let Some(id) = path
        .strip_prefix("/v1/servers/")
        .and_then(|s| Uuid::parse_str(s).ok())
    else {
        return failure(StatusCode::NOT_FOUND, "server_not_found");
    };
    let key = match idempotency_key(headers) {
        Ok(key) => key.unwrap_or_else(Uuid::new_v4),
        Err(reply) => return reply,
    };
    let _lock = match router.removal_lock.lock() {
        Ok(v) => v,
        Err(_) => return failure(StatusCode::SERVICE_UNAVAILABLE, "unavailable"),
    };
    // The receipt keeps the name the server had; nothing is compared with it.
    let name = match router.identity.state.server(id) {
        Ok(Some(entry)) => entry.name,
        Ok(None) => return failure(StatusCode::NOT_FOUND, "server_not_found"),
        Err(_) => return failure(StatusCode::SERVICE_UNAVAILABLE, "host_unavailable"),
    };
    let req = RemoveRequest {
        confirm_name: name,
        idempotency_key: key,
        permanently: false,
        keep_backups: None,
    };
    match remove(router, device, id, &req, false, |e| {
        v1_error(e, "server_not_found")
    }) {
        Ok(record) => routes::json(record.removal()),
        Err(reply) => reply,
    }
}

/// A single `Idempotency-Key` UUID, or none.
fn idempotency_key(headers: &http::HeaderMap) -> Result<Option<Uuid>, Reply> {
    let values = headers.get_all("idempotency-key");
    let mut values = values.iter();
    let Some(first) = values.next() else {
        return Ok(None);
    };
    match first.to_str().ok().and_then(|v| Uuid::parse_str(v).ok()) {
        Some(key) if values.next().is_none() => Ok(Some(key)),
        _ => Err(failure(StatusCode::BAD_REQUEST, "idempotency_key_required")),
    }
}

/// `If-Match` as one opaque strong validator; the quotes are optional.
pub(super) fn if_match(headers: &http::HeaderMap) -> Result<Option<String>, Reply> {
    let values = headers.get_all(http::header::IF_MATCH);
    let mut values = values.iter();
    let Some(first) = values.next() else {
        return Ok(None);
    };
    let value = first.to_str().ok().map(str::trim).unwrap_or_default();
    let value = value
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .unwrap_or(value);
    if values.next().is_some() || value.is_empty() || value.len() > 128 {
        return Err(failure(StatusCode::BAD_REQUEST, "invalid_request"));
    }
    Ok(Some(value.to_owned()))
}

/// Native codes for the refusals a v1 client branches on.
pub(super) fn v1_error(e: JobError, not_found: &'static str) -> Reply {
    match e.0 {
        "not_found" => failure(StatusCode::NOT_FOUND, not_found),
        "gone" => failure(StatusCode::GONE, "removal_gone"),
        "precondition_failed" => failure(StatusCode::PRECONDITION_FAILED, "precondition_failed"),
        _ => error(e),
    }
}

/// `/v1/removed-servers`: the list, Undo (restore) and purge.
#[allow(clippy::too_many_arguments)]
pub(super) fn removed_v1(
    router: &HostRouter,
    device: &Device,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &http::HeaderMap,
    bytes: &[u8],
) -> Reply {
    let state = &router.identity.state;
    let Some(jobs) = router.imports() else {
        return failure(StatusCode::SERVICE_UNAVAILABLE, "unavailable");
    };
    let servers = jobs.servers_root();
    let suffix = path.strip_prefix("/v1/removed-servers").unwrap_or_default();
    if suffix.is_empty() {
        if !bytes.is_empty() {
            return failure(StatusCode::BAD_REQUEST, "invalid_request");
        }
        let cursor = match query {
            None => None,
            Some(raw) => match raw.strip_prefix("cursor=").filter(|s| !s.is_empty()) {
                Some(cursor) => Some(cursor),
                None => return failure(StatusCode::BAD_REQUEST, "invalid_request"),
            },
        };
        let mut value = match removed::list_page(state, servers, device.account_id, cursor) {
            Ok(value) => value,
            Err(e) => return v1_error(e, "removal_not_found"),
        };
        decorate(router, jobs, &mut value);
        let items: Vec<_> = value["servers"]
            .as_array_mut()
            .map(std::mem::take)
            .unwrap_or_default()
            .into_iter()
            .map(|mut entry| {
                entry["removalId"] = entry["serverId"].clone();
                if let Some(fields) = entry.as_object_mut()
                    && let Some(until) = fields.remove("restoreUntil")
                {
                    fields.insert("purgeAfter".into(), until);
                }
                entry
            })
            .collect();
        return routes::json(json!({"items":items,"next":value["nextCursor"]}));
    }
    let rest = suffix.strip_prefix('/').unwrap_or_default();
    let (id, action) = rest.split_once('/').unwrap_or((rest, ""));
    let Ok(id) = Uuid::parse_str(id) else {
        return failure(StatusCode::NOT_FOUND, "removal_not_found");
    };
    let expected = match if_match(headers) {
        Ok(expected) => expected,
        Err(reply) => return reply,
    };
    match (method, action) {
        (&Method::POST, "restore") => {
            if query.is_some() {
                return failure(StatusCode::BAD_REQUEST, "invalid_request");
            }
            let key = match idempotency_key(headers) {
                Ok(Some(key)) => key,
                Ok(None) => return failure(StatusCode::BAD_REQUEST, "idempotency_key_required"),
                Err(reply) => return reply,
            };
            let request = if bytes.is_empty() {
                removed::RestoreRequest {
                    name: None,
                    game_port: None,
                }
            } else {
                match parse(bytes) {
                    Ok(request) => request,
                    Err(reply) => return reply,
                }
            };
            let Ok(_guard) = router.removal_lock.lock() else {
                return failure(StatusCode::SERVICE_UNAVAILABLE, "unavailable");
            };
            match removed::restore_removal(
                state,
                servers,
                device.account_id,
                id,
                key,
                &request,
                expected.as_deref(),
            ) {
                Ok(mut value) => {
                    value["removalId"] = json!(id);
                    router.storage.refresh();
                    routes::json(value)
                }
                Err(e) => v1_error(e, "removal_not_found"),
            }
        }
        (&Method::DELETE, "") => {
            if !bytes.is_empty() {
                return failure(StatusCode::BAD_REQUEST, "invalid_request");
            }
            let keep_backups = match query {
                None | Some("keepBackups=true") => true,
                Some("keepBackups=false") => false,
                Some(_) => return failure(StatusCode::BAD_REQUEST, "invalid_request"),
            };
            let Some(revision) = expected else {
                return failure(StatusCode::PRECONDITION_REQUIRED, "precondition_required");
            };
            let Ok(_guard) = router.removal_lock.lock() else {
                return failure(StatusCode::SERVICE_UNAVAILABLE, "unavailable");
            };
            let measured = router.storage.removed_size(id);
            match removed::purge_removal(
                state,
                servers,
                device.account_id,
                id,
                &revision,
                keep_backups,
                measured,
            ) {
                Ok(value) => {
                    router.storage.refresh();
                    accepted(value)
                }
                Err(e) => v1_error(e, "removal_not_found"),
            }
        }
        _ => failure(StatusCode::NOT_FOUND, "removal_not_found"),
    }
}

/// Sizes and software facts for listed removed servers.
fn decorate(router: &HostRouter, jobs: &ImportJobs, value: &mut serde_json::Value) {
    if let Ok(facts) = jobs.server_facts()
        && let Some(entries) = value["servers"].as_array_mut()
    {
        for entry in entries {
            let id = entry["serverId"]
                .as_str()
                .and_then(|id| Uuid::parse_str(id).ok());
            if let Some(bytes) = id.and_then(|id| router.storage.removed_size(id)) {
                entry["bytes"] = json!(bytes);
            }
            if let Some(fact) = id.and_then(|id| facts.get(&id)) {
                entry["minecraftVersion"] = json!(fact.minecraft_version);
                entry["software"] = json!(
                    fact.software
                        .as_ref()
                        .map(|(kind, version)| json!({"kind":kind,"version":version}))
                );
            }
        }
    }
}

/// Stop the server's worker and move it to the removed servers. The caller
/// holds the removal lock. `confirmed` keeps the old route's typed-name check.
fn remove(
    router: &HostRouter,
    device: &Device,
    id: Uuid,
    req: &RemoveRequest,
    confirmed: bool,
    error: impl Fn(JobError) -> Reply,
) -> Result<removed::Removed, Reply> {
    let state = &router.identity.state;
    if state.server(id).is_ok_and(|entry| {
        entry.is_some_and(|entry| {
            entry.state == vesta_control::machine::registry::ServerState::Disabled
        })
    }) && let Err(reply) = enablement::finish_worker(router, id, Duration::from_secs(3))
    {
        return Err(reply);
    }
    let worker = router
        .workers
        .lock()
        .ok()
        .and_then(|w| w.iter().find(|w| w.server_id() == id).cloned());
    let branding_name = router.branding_name(id, worker.as_deref());
    let prepared = if confirmed {
        removed::prepare(
            state,
            device.account_id,
            id,
            req,
            router.storage.active_size(id),
            branding_name.as_deref(),
        )
    } else {
        removed::prepare_unconfirmed(state, device.account_id, id, req, branding_name.as_deref())
    };
    let (record, complete) = match prepared {
        Ok(v) => v,
        Err(e) => return Err(error(e)),
    };
    if complete {
        return Ok(record);
    }
    let Some(jobs) = router.imports() else {
        return Err(failure(StatusCode::SERVICE_UNAVAILABLE, "unavailable"));
    };
    if let Err(e) = removed::check_removable_path(jobs.servers_root(), &record) {
        return Err(error(e));
    }
    if let Some(worker) = worker {
        let subject = subject(router, worker.as_ref(), device)?;
        let network = match worker.authorize(subject) {
            Ok(v) => v,
            Err(_) => {
                return Err(failure(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "worker_unavailable",
                ));
            }
        };
        let busy=network.database().read(|c| {
            for (table,sql) in [
                ("software_jobs","SELECT EXISTS(SELECT 1 FROM software_jobs WHERE state IN ('queued','staging','activating','recovery_required'))"),
                ("backup_jobs","SELECT EXISTS(SELECT 1 FROM backup_jobs WHERE state IN ('awaiting_confirmation','queued','running'))")
            ] {
                let exists:bool=c.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name=?)",[table],|r| r.get(0))?;
                if exists && c.query_row(sql,[],|r|r.get::<_,bool>(0))? { return Ok(true); }
            }
            Ok(false)
        });
        if !matches!(busy, Ok(false)) {
            return Err(failure(StatusCode::CONFLICT, "server_busy"));
        }
        let runtime = network.runtime();
        let snapshot = match runtime.game_snapshot() {
            Ok(v) => v,
            Err(_) => {
                return Err(failure(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "worker_unavailable",
                ));
            }
        };
        if let Some(generation) = snapshot
            .generation
            .filter(|_| snapshot.phase != vesta_control::operations::ProcessPhase::Stopped)
        {
            let actor = vesta_control::identity::Subject {
                principal: vesta_control::identity::PrincipalId::parse(
                    &device.account_id.to_string(),
                )
                .unwrap(),
                device: vesta_control::identity::DeviceId::parse(&device.device_id.to_string())
                    .unwrap(),
            };
            if runtime
                .submit_game(
                    &actor,
                    vesta_control::operations::GameCommand::Stop {
                        expected_generation: generation,
                    },
                    &format!("remove-{}", req.idempotency_key),
                )
                .is_err()
            {
                return Err(failure(StatusCode::CONFLICT, "server_busy"));
            }
            let until = std::time::Instant::now() + Duration::from_secs(60);
            while !runtime
                .game_snapshot()
                .is_ok_and(|s| s.phase == vesta_control::operations::ProcessPhase::Stopped)
            {
                if std::time::Instant::now() >= until {
                    return Err(failure(StatusCode::CONFLICT, "server_busy"));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        // Keep the current durable policy while shutdown can still fail. Host
        // admission is locked here, and finish revokes Host access on commit.
    }
    let owned = router.owned.lock().ok().and_then(|mut w| {
        w.iter()
            .position(|w| w.handle().server_id() == id)
            .map(|i| w.remove(i))
    });
    if let Some(worker) = owned {
        match worker.shutdown(Duration::from_secs(60)) {
            Ok(vesta_control::worker::WorkerShutdown::Complete) => (),
            Ok(vesta_control::worker::WorkerShutdown::TimedOut(worker)) => {
                router.owned.lock().unwrap().push(*worker);
                return Err(failure(StatusCode::CONFLICT, "server_busy"));
            }
            Err(_) => {
                return Err(failure(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "worker_unavailable",
                ));
            }
        }
    }
    router
        .workers
        .lock()
        .unwrap()
        .retain(|w| w.server_id() != id);
    if let Err(e) = removed::finish(state, jobs.servers_root(), &record, req) {
        return Err(error(e));
    }
    router.storage.refresh();
    Ok(record)
}
pub(super) fn error(e: JobError) -> Reply {
    let status = match e.0 {
        "forbidden" => StatusCode::FORBIDDEN,
        "not_found" => StatusCode::NOT_FOUND,
        "gone" => StatusCode::GONE,
        "invalid_request" => StatusCode::BAD_REQUEST,
        "confirm_name_mismatch" => StatusCode::UNPROCESSABLE_ENTITY,
        "precondition_failed" | "plan_stale" => StatusCode::PRECONDITION_FAILED,
        "server_busy"
        | "idempotency_conflict"
        | "purging"
        | "game_port_in_use"
        | "port_state_unknown"
        | "port_unresolved"
        | "destination_conflict" => StatusCode::CONFLICT,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    };
    failure(status, e.0)
}
