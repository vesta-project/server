//! Creating and importing servers on `/v1` (`server-create-v1`, `catalogue-v1`).
//!
//! `POST /v1/servers` starts one Host operation that plans the new server
//! (resolving software, reviewing a pack, inspecting a folder) and then waits
//! in `review`. `POST /v1/host/operations/{opId}/apply` with
//! `If-Match: "<digest>"` applies exactly what was reviewed. The jobs, their
//! durable recovery and every check are the existing create and import jobs;
//! only the wire changes. The EULA is never accepted implicitly: apply needs
//! `eulaAccepted: true` from the owner, as before.
use super::*;
use std::collections::HashMap;
use vesta_control::machine::imports::{self as domain, jobs};

const CREATE: &str = "create-";
const IMPORT: &str = "import-";
/// Remembered `POST /v1/servers` receipts, per Host (in memory).
const RECEIPTS: usize = 512;
const RECEIPT_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// `Idempotency-Key` receipts for `POST /v1/servers`: the same key and body
/// from the same device return the same operation; another body is `409`.
#[derive(Default)]
pub(super) struct Receipts(Mutex<HashMap<(Uuid, String), Receipt>>);
struct Receipt {
    digest: [u8; 32],
    operation: String,
    at: std::time::Instant,
}

fn invalid() -> Reply {
    problem::reply(StatusCode::BAD_REQUEST, "invalid_request")
}

fn native(status: StatusCode, value: serde_json::Value) -> Reply {
    let mut reply = routes::json(value);
    *reply.status_mut() = status;
    reply
}

fn binding(router: &HostRouter, device: &Device) -> Result<OwnerBinding, Reply> {
    let snapshot = router
        .identity
        .state
        .snapshot()
        .map_err(|_| problem::reply(StatusCode::SERVICE_UNAVAILABLE, "host_unavailable"))?;
    Ok(OwnerBinding {
        host_id: snapshot.host_id.to_string(),
        account_id: device.account_id.to_string(),
        device_id: device.device_id.to_string(),
    })
}

fn is_owner(router: &HostRouter, device: &Device) -> bool {
    router
        .identity
        .state
        .host_role(device.account_id)
        .ok()
        .flatten()
        .is_some()
}

/// One `Idempotency-Key` of 16 to 128 visible ASCII characters.
fn idempotency_key(headers: &http::HeaderMap) -> Result<String, Reply> {
    let mut values = headers.get_all("idempotency-key").iter();
    let key = values
        .next()
        .and_then(|v| v.to_str().ok())
        .filter(|v| (16..=128).contains(&v.len()) && v.bytes().all(|b| b.is_ascii_graphic()));
    match key {
        Some(key) if values.next().is_none() => Ok(key.to_owned()),
        _ => Err(problem::reply(
            StatusCode::BAD_REQUEST,
            "idempotency_key_required",
        )),
    }
}

/// Query parameters, each at most once and only from `allowed`.
fn params(query: Option<&str>, allowed: &[&str]) -> Result<HashMap<String, String>, Reply> {
    let mut found = HashMap::new();
    for (name, value) in url::form_urlencoded::parse(query.unwrap_or("").as_bytes()) {
        if !allowed.contains(&name.as_ref())
            || found
                .insert(name.into_owned(), value.into_owned())
                .is_some()
        {
            return Err(invalid());
        }
    }
    Ok(found)
}

fn job_problem(error: JobError) -> Reply {
    let status = match error.code() {
        "forbidden" => StatusCode::FORBIDDEN,
        "import_job_not_found" | "create_job_not_found" => {
            return problem::reply(StatusCode::NOT_FOUND, "operation_not_found");
        }
        "not_supported_yet" => StatusCode::NOT_IMPLEMENTED,
        "invalid_request"
        | "eula_required"
        | "warnings_unacknowledged"
        | "source_stop_confirmation_required" => StatusCode::BAD_REQUEST,
        "confirmation_invalid" => {
            return problem::reply(StatusCode::PRECONDITION_FAILED, "precondition_failed");
        }
        "plan_expired" => StatusCode::GONE,
        "unavailable"
        | "import_jobs_saturated"
        | "create_jobs_saturated"
        | "worker_unavailable"
        | "host_stopping" => StatusCode::SERVICE_UNAVAILABLE,
        "conflict" => return problem::reply(StatusCode::CONFLICT, "operation_conflict"),
        _ => StatusCode::CONFLICT,
    };
    problem::reply(status, error.code())
}

/// The v1 operation for a create or import job. The review's one-time
/// confirmation is its `digest`: apply sends it back in `If-Match`.
fn operation(kind: &str, mut job: serde_json::Value) -> serde_json::Value {
    let id = job["jobId"].as_str().unwrap_or_default().to_owned();
    let state = job["state"].as_str().unwrap_or_default().to_owned();
    let prefix = if kind == "server.import" {
        IMPORT
    } else {
        CREATE
    };
    let operation_id = format!("{prefix}{id}");
    if let Some(review) = job["review"].as_object_mut() {
        let digest = review.remove("confirmation").unwrap_or_default();
        review.insert("digest".into(), digest);
    }
    json!({
        "operationId": operation_id,
        "kind": kind,
        "state": state,
        "phase": job["phase"],
        "error": job["error"],
        "progress": job["progress"],
        "review": job["review"].take(),
        "serverId": job["serverId"],
        "cancellable": matches!(state.as_str(), "planning" | "review" | "blocked" | "applying" | "interrupted"),
        "links": {"self": format!("/v1/host/operations/{operation_id}")},
    })
}

fn accepted(value: serde_json::Value) -> Reply {
    let location = value["links"]["self"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let mut reply = native(StatusCode::ACCEPTED, value);
    if let Ok(location) = location.parse() {
        reply.headers_mut().insert(http::header::LOCATION, location);
    }
    reply
}

/// Current state of one operation of this device.
fn read(
    router: &HostRouter,
    binding: &OwnerBinding,
    operation_id: &str,
) -> Result<serde_json::Value, Reply> {
    if let Some(id) = operation_id.strip_prefix(CREATE) {
        let jobs = router.imports().ok_or_else(|| {
            problem::reply(StatusCode::SERVICE_UNAVAILABLE, "creates_unavailable")
        })?;
        let mut job = jobs.create_status(binding, id).map_err(job_problem)?;
        if job.state == "starting"
            && let Some(handle) = job.server_id.and_then(|s| router.owned_handle(s))
        {
            job = jobs
                .create_readiness(binding, id, &handle)
                .map_err(job_problem)?;
            router.refresh_server_states();
        }
        return Ok(operation("server.create", creates::job_json(&job)));
    }
    let id = operation_id.strip_prefix(IMPORT).unwrap_or_default();
    let jobs = router
        .imports()
        .ok_or_else(|| problem::reply(StatusCode::SERVICE_UNAVAILABLE, "imports_unavailable"))?;
    let mut job = jobs.status(binding, id).map_err(job_problem)?;
    if job.state == "starting"
        && let Some(handle) = job.server_id.and_then(|s| router.owned_handle(s))
    {
        job = jobs.readiness(binding, id, &handle).map_err(job_problem)?;
        router.refresh_server_states();
    }
    Ok(operation("server.import", imports::job_json(&job)))
}

/// `POST /v1/servers`: plan a new, restored, pack or imported server.
pub(super) fn create(
    router: &HostRouter,
    device: &Device,
    query: Option<&str>,
    headers: &http::HeaderMap,
    bytes: &[u8],
) -> Reply {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields, rename_all = "camelCase")]
    struct Body {
        source: String,
        name: String,
        #[serde(default)]
        game_port: Option<u16>,
        #[serde(default, rename = "memoryMiB")]
        memory_mib: Option<u64>,
        // new (and import, as a hint)
        #[serde(default)]
        minecraft_version: Option<String>,
        #[serde(default)]
        software: Option<serde_json::Value>,
        // modpack
        #[serde(default)]
        provider: Option<String>,
        #[serde(default)]
        project_id: Option<String>,
        #[serde(default)]
        version_id: Option<String>,
        // upload
        #[serde(default)]
        upload_id: Option<String>,
        // restore
        #[serde(default)]
        source_id: Option<String>,
        // import: one of these names the folder
        #[serde(default)]
        path: Option<String>,
        #[serde(default)]
        folder_token: Option<String>,
        #[serde(default)]
        launch_choice: Option<jobs::LaunchChoice>,
    }
    if query.is_some() {
        return invalid();
    }
    let key = match idempotency_key(headers) {
        Ok(key) => key,
        Err(reply) => return reply,
    };
    let Ok(body) = serde_json::from_slice::<Body>(bytes) else {
        return invalid();
    };
    let import = body.source == "import";
    if import && !is_owner(router, device) {
        return problem::reply(StatusCode::FORBIDDEN, "forbidden");
    }
    let binding = match binding(router, device) {
        Ok(b) => b,
        Err(reply) => return reply,
    };
    // Only the fields of the chosen source may be present.
    let present = |fields: &[bool]| fields.iter().filter(|f| **f).count();
    let new_fields = [body.software.is_some()];
    let pack_fields = [
        body.provider.is_some(),
        body.project_id.is_some(),
        body.version_id.is_some(),
    ];
    let upload_fields = [body.upload_id.is_some()];
    let restore_fields = [body.source_id.is_some()];
    let import_fields = [
        body.path.is_some(),
        body.folder_token.is_some(),
        body.launch_choice.is_some(),
    ];
    let others = |own: &str| {
        let mut n = 0;
        if own != "new" {
            n += present(&new_fields);
        }
        if own != "modpack" {
            n += present(&pack_fields);
        }
        if own != "upload" {
            n += present(&upload_fields);
        }
        if own != "restore" {
            n += present(&restore_fields);
        }
        if own != "import" {
            n += present(&import_fields);
        }
        if !matches!(own, "new" | "import") {
            n += usize::from(body.minecraft_version.is_some());
        }
        n
    };
    if !matches!(
        body.source.as_str(),
        "new" | "modpack" | "upload" | "restore" | "import"
    ) || others(&body.source) > 0
    {
        return invalid();
    }
    let mut digest = sha2::Sha256::default();
    sha2::Digest::update(&mut digest, bytes);
    let digest: [u8; 32] = sha2::Digest::finalize(digest).into();
    let Ok(mut receipts) = router.create_receipts.0.lock() else {
        return problem::reply(StatusCode::SERVICE_UNAVAILABLE, "unavailable");
    };
    receipts.retain(|_, r| r.at.elapsed() < RECEIPT_TTL);
    if let Some(receipt) = receipts.get(&(device.device_id, key.clone())) {
        if receipt.digest != digest {
            return problem::reply(StatusCode::CONFLICT, "idempotency_conflict");
        }
        let operation = receipt.operation.clone();
        drop(receipts);
        return match read(router, &binding, &operation) {
            Ok(value) => accepted(value),
            Err(reply) => reply,
        };
    }
    let started = if import {
        let Some(service) = router.imports.clone() else {
            return problem::reply(StatusCode::SERVICE_UNAVAILABLE, "imports_unavailable");
        };
        if let Err(error) = router.folders.refresh_roots() {
            return problem::reply(StatusCode::SERVICE_UNAVAILABLE, error.code());
        }
        let token = match (body.path, body.folder_token) {
            (Some(path), None) => match router.folders.check(&binding, &path) {
                Ok(check) if check.status == "ok" => check.folder_token.unwrap_or_default(),
                Ok(check) => {
                    return problem::reply(StatusCode::BAD_REQUEST, folder_status(check.status));
                }
                Err(e) => return problem::reply(StatusCode::BAD_REQUEST, e.code()),
            },
            (None, Some(token)) => token,
            _ => return invalid(),
        };
        let request = jobs::PlanRequest {
            folder_token: token,
            name: body.name,
            game_port: body.game_port,
            memory_mib: body.memory_mib,
            launch_choice: body.launch_choice,
            minecraft_version: body.minecraft_version,
        };
        let jobs = service.jobs.clone();
        match jobs.begin_plan(&binding, request) {
            Ok(accepted) => {
                let (worker, owner, id) = (jobs.clone(), binding.clone(), accepted.job_id.clone());
                imports::background(move || {
                    let _ = worker.run_plan(&owner, &id);
                });
                format!("{IMPORT}{}", accepted.job_id)
            }
            Err(e) => return job_problem(e),
        }
    } else {
        let Some(service) = creates::service(router) else {
            return problem::reply(StatusCode::SERVICE_UNAVAILABLE, "creates_unavailable");
        };
        let common =
            json!({"name": body.name, "gamePort": body.game_port, "memoryMiB": body.memory_mib});
        let mut value = common;
        let begun = match body.source.as_str() {
            "new" => {
                let (Some(version), Some(software)) = (body.minecraft_version, body.software)
                else {
                    return invalid();
                };
                value["kind"] = json!("new");
                value["minecraftVersion"] = json!(version);
                value["software"] = software;
                match serde_json::from_value::<jobs::NewServerRequest>(value) {
                    Ok(request) => service.jobs.begin_create(&binding, &request),
                    Err(_) => return invalid(),
                }
            }
            "restore" => {
                let Some(source) = body.source_id else {
                    return invalid();
                };
                value["kind"] = json!("restore");
                value["source"] = json!({"kind":"snapshot","sourceId":source});
                match serde_json::from_value::<jobs::RestoreServerRequest>(value) {
                    Ok(request) => service.jobs.begin_create_restore(&binding, &request),
                    Err(_) => return invalid(),
                }
            }
            source => {
                value["kind"] = json!("modpack");
                value["source"] = if source == "upload" {
                    let Some(upload) = body.upload_id else {
                        return invalid();
                    };
                    json!({"kind":"upload","uploadId":upload})
                } else {
                    let (Some(provider), Some(project), Some(version)) =
                        (body.provider, body.project_id, body.version_id)
                    else {
                        return invalid();
                    };
                    json!({"kind":"provider","provider":provider,"projectId":project,"versionId":version})
                };
                match serde_json::from_value::<jobs::ModpackServerRequest>(value) {
                    Ok(request) => service.jobs.begin_create_modpack(&binding, &request),
                    Err(_) => return invalid(),
                }
            }
        };
        let accepted = match begun {
            Ok(accepted) => accepted,
            Err(e) => return job_problem(e),
        };
        let (worker, owner, id) = (service, binding.clone(), accepted.job_id.clone());
        creates::background(move || {
            let _ = worker.jobs.run_create_plan(
                &owner,
                &id,
                worker.installer.as_ref(),
                worker.catalogue.as_ref(),
            );
        });
        format!("{CREATE}{}", accepted.job_id)
    };
    if receipts.len() >= RECEIPTS
        && let Some(oldest) = receipts
            .iter()
            .min_by_key(|(_, r)| r.at)
            .map(|(k, _)| k.clone())
    {
        receipts.remove(&oldest);
    }
    receipts.insert(
        (device.device_id, key),
        Receipt {
            digest,
            operation: started.clone(),
            at: std::time::Instant::now(),
        },
    );
    drop(receipts);
    match read(router, &binding, &started) {
        Ok(value) => accepted(value),
        Err(reply) => reply,
    }
}

fn folder_status(status: &str) -> &'static str {
    match status {
        "permission_needed" => "source_unreadable",
        "not_directory" => "folder_not_directory",
        "protected" => "folder_protected",
        _ => "folder_not_found",
    }
}

/// `/v1/host/operations/{opId}` and its `apply`, `cancel`, `resolve` and `start`.
pub(super) fn operations(
    router: &HostRouter,
    device: &Device,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &http::HeaderMap,
    bytes: &[u8],
) -> Reply {
    if query.is_some() {
        return invalid();
    }
    let rest = path
        .strip_prefix("/v1/host/operations/")
        .unwrap_or_default();
    let (operation_id, action) = rest.split_once('/').unwrap_or((rest, ""));
    let (import, id) = match (
        operation_id.strip_prefix(CREATE),
        operation_id.strip_prefix(IMPORT),
    ) {
        (Some(id), None) => (false, id),
        (None, Some(id)) => (true, id),
        _ => return problem::reply(StatusCode::NOT_FOUND, "operation_not_found"),
    };
    if Uuid::parse_str(id).is_err() {
        return problem::reply(StatusCode::NOT_FOUND, "operation_not_found");
    }
    if import && !is_owner(router, device) {
        return problem::reply(StatusCode::FORBIDDEN, "forbidden");
    }
    let binding = match binding(router, device) {
        Ok(b) => b,
        Err(reply) => return reply,
    };
    let Some(jobs) = router.imports() else {
        return problem::reply(StatusCode::SERVICE_UNAVAILABLE, "imports_unavailable");
    };
    let respond = |status: StatusCode| match read(router, &binding, operation_id) {
        Ok(value) if status == StatusCode::ACCEPTED => accepted(value),
        Ok(value) => native(status, value),
        Err(reply) => reply,
    };
    let empty = bytes.is_empty() || bytes == b"{}";
    match (method.as_str(), action) {
        ("GET", "") if bytes.is_empty() => respond(StatusCode::OK),
        ("POST", "cancel") if empty => {
            let result = if import {
                jobs.cancel(&binding, id)
            } else {
                jobs.create_cancel(&binding, id)
            };
            match result {
                Ok(_) => respond(StatusCode::OK),
                Err(e) => job_problem(e),
            }
        }
        ("POST", "resolve") => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Resolve {
                choice: String,
            }
            match serde_json::from_slice::<Resolve>(bytes) {
                Ok(r) if r.choice == "resume" => {}
                Ok(_) => {
                    return problem::reply(StatusCode::CONFLICT, "recovery_choice_unavailable");
                }
                Err(_) => return invalid(),
            }
            if import {
                match jobs.resume(&binding, id) {
                    Ok(job) => {
                        if job.state == "applying" {
                            imports::spawn_apply(jobs, &binding, id);
                        }
                        respond(StatusCode::ACCEPTED)
                    }
                    Err(e) => job_problem(e),
                }
            } else {
                let Some(service) = creates::service(router) else {
                    return problem::reply(StatusCode::SERVICE_UNAVAILABLE, "creates_unavailable");
                };
                match jobs.create_resume(&binding, id) {
                    Ok(job) => {
                        if job.state == "applying" {
                            creates::spawn_apply(&service, &binding, id);
                        }
                        respond(StatusCode::ACCEPTED)
                    }
                    Err(e) => job_problem(e),
                }
            }
        }
        ("POST", "start") if empty => {
            let status = if import {
                jobs.status(&binding, id).map(|j| (j.state, j.server_id))
            } else {
                jobs.create_status(&binding, id)
                    .map(|j| (j.state, j.server_id))
            };
            let (state, server) = match status {
                Ok(v) => v,
                Err(e) => return job_problem(e),
            };
            let Some(server) =
                server.filter(|_| matches!(state.as_str(), "ready" | "starting" | "online"))
            else {
                return problem::reply(StatusCode::CONFLICT, "operation_conflict");
            };
            let Ok(_admission) = router.removal_lock.lock() else {
                return problem::reply(StatusCode::SERVICE_UNAVAILABLE, "unavailable");
            };
            let handle = match router.import_worker(server) {
                Ok(handle) => handle,
                Err(e) => return job_problem(e),
            };
            let started = if import {
                jobs.start(&binding, id, &handle).map(|_| ())
            } else {
                jobs.create_start(&binding, id, &handle).map(|_| ())
            };
            if let Err(e) = started {
                return job_problem(e);
            }
            router.refresh_server_states();
            drop(_admission);
            respond(StatusCode::ACCEPTED)
        }
        ("POST", "apply") => apply(router, &binding, import, operation_id, id, headers, bytes),
        _ => invalid(),
    }
}

fn apply(
    router: &HostRouter,
    binding: &OwnerBinding,
    import: bool,
    operation_id: &str,
    id: &str,
    headers: &http::HeaderMap,
    bytes: &[u8],
) -> Reply {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields, rename_all = "camelCase")]
    struct Apply {
        #[serde(default)]
        acknowledged_warnings: Vec<String>,
        eula_accepted: bool,
        #[serde(default)]
        source_stopped_confirmed: Option<bool>,
    }
    let key = match idempotency_key(headers) {
        Ok(key) => key,
        Err(reply) => return reply,
    };
    let Some(raw) = headers
        .get(http::header::IF_MATCH)
        .and_then(|v| v.to_str().ok())
    else {
        return problem::reply(StatusCode::PRECONDITION_REQUIRED, "precondition_required");
    };
    let digest = raw.trim();
    let digest = digest
        .strip_prefix('"')
        .and_then(|d| d.strip_suffix('"'))
        .unwrap_or(digest)
        .to_owned();
    let Ok(body) = serde_json::from_slice::<Apply>(bytes) else {
        return invalid();
    };
    if !import && body.source_stopped_confirmed.is_some() {
        return invalid();
    }
    let Some(jobs) = router.imports() else {
        return problem::reply(StatusCode::SERVICE_UNAVAILABLE, "imports_unavailable");
    };
    // The plan this operation reviewed. A replay of an accepted apply finds the
    // review cleared and is answered by the job store's own key check.
    let review = if import {
        jobs.status(binding, id)
            .map(|j| (j.state, j.review.map(|r| (r.plan_id, r.confirmation))))
    } else {
        jobs.create_status(binding, id)
            .map(|j| (j.state, j.review.map(|r| (r.plan_id, r.confirmation))))
    };
    let (state, review) = match review {
        Ok(v) => v,
        Err(e) => return job_problem(e),
    };
    let Some((plan_id, confirmation)) = review else {
        return problem::reply(StatusCode::CONFLICT, "operation_conflict");
    };
    if state == "review"
        && let Some(current) = &confirmation
        && !constant_time_eq(current.as_bytes(), digest.as_bytes())
    {
        return problem::reply(StatusCode::PRECONDITION_FAILED, "precondition_failed");
    }
    if import {
        let request = jobs::ApplyRequest {
            plan_id,
            confirmation: digest,
            acknowledged_warnings: body.acknowledged_warnings,
            eula_accepted: body.eula_accepted,
            source_stopped_confirmed: body.source_stopped_confirmed.unwrap_or(false),
        };
        match jobs.apply(binding, &request, &key) {
            Ok(accepted) => imports::spawn_apply(jobs, binding, &accepted.job_id),
            Err(e) => return job_problem(e),
        }
    } else {
        let Some(service) = creates::service(router) else {
            return problem::reply(StatusCode::SERVICE_UNAVAILABLE, "creates_unavailable");
        };
        let request = jobs::CreateApplyRequest {
            plan_id,
            confirmation: digest,
            acknowledged_warnings: body.acknowledged_warnings,
            eula_accepted: body.eula_accepted,
        };
        match jobs.create_apply(binding, &request, &key) {
            Ok(accepted) => creates::spawn_apply(&service, binding, &accepted.job_id),
            Err(e) => return job_problem(e),
        }
    }
    match read(router, binding, operation_id) {
        Ok(value) => accepted(value),
        Err(reply) => reply,
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

/// `GET /v1/host/folders`, `/v1/host/folders/candidates`,
/// `/v1/host/folders/inspection` and `/v1/host/resources` (Host owners).
pub(super) fn folders(
    router: &HostRouter,
    device: &Device,
    path: &str,
    query: Option<&str>,
) -> Reply {
    if let Err(error) = router.folders.refresh_roots() {
        return problem::reply(StatusCode::SERVICE_UNAVAILABLE, error.code());
    }
    let binding = match binding(router, device) {
        Ok(b) => b,
        Err(reply) => return reply,
    };
    let folder_problem = |e: domain::ImportError| {
        let status = match e {
            domain::ImportError::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
            domain::ImportError::UnknownRoot | domain::ImportError::NotFound => {
                StatusCode::NOT_FOUND
            }
            _ => StatusCode::BAD_REQUEST,
        };
        problem::reply(status, e.code())
    };
    match path {
        "/v1/host/folders" => {
            let params = match params(query, &["path", "root", "folderToken", "cursor"]) {
                Ok(p) => p,
                Err(reply) => return reply,
            };
            let cursor = params.get("cursor").cloned();
            let (path, root, token) = (
                params.get("path"),
                params.get("root"),
                params.get("folderToken"),
            );
            // No folder named: the roots to browse from.
            if path.is_none() && root.is_none() && token.is_none() {
                if cursor.is_some() {
                    return invalid();
                }
                return match router.folders.roots() {
                    Ok(roots) => routes::json(json!({
                        "items": roots.roots.into_iter().map(|r| json!({
                            "rootId": r.root_id, "label": r.label, "path": r.display_path,
                            "readable": r.readable, "kind": r.kind,
                        })).collect::<Vec<_>>(),
                        "next": null,
                        "revision": roots.revision.to_string(),
                    })),
                    Err(e) => folder_problem(e),
                };
            }
            let (token, status, shown, remediation) = match (path, root, token) {
                // An absolute path on the Host, as typed.
                (Some(path), None, None) => match router.folders.check(&binding, path) {
                    Ok(check) => (
                        check.folder_token,
                        check.status,
                        check.path,
                        check.remediation_command,
                    ),
                    Err(e) => return folder_problem(e),
                },
                // A path relative to one of the roots.
                (relative, Some(root), None) => match router.folders.resolve(
                    &binding,
                    &domain::ResolveRequest {
                        root_id: root.clone(),
                        relative_path: relative.cloned().unwrap_or_default(),
                    },
                ) {
                    Ok(resolved) => (
                        Some(resolved.folder_token),
                        "ok",
                        resolved.display_path,
                        None,
                    ),
                    Err(e) => return folder_problem(e),
                },
                (None, None, Some(token)) => (Some(token.clone()), "ok", String::new(), None),
                _ => return invalid(),
            };
            let Some(token) = token.filter(|_| status == "ok") else {
                if cursor.is_some() {
                    return invalid();
                }
                return routes::json(json!({
                    "path": shown, "status": status, "folderToken": null,
                    "remediationCommand": remediation, "items": [], "next": null,
                }));
            };
            match router.folders.list(
                &binding,
                &domain::ListRequest {
                    folder_token: token.clone(),
                    cursor,
                },
            ) {
                Ok(listed) => {
                    let parent = std::path::Path::new(&listed.display_path);
                    let items: Vec<_> = listed
                        .entries
                        .into_iter()
                        .map(|e| {
                            json!({
                                "name": e.name,
                                "path": parent.join(&e.name).display().to_string(),
                                "folderToken": e.folder_token,
                                "readable": e.readable,
                                "looksLikeServer": e.looks_like_server,
                                "remediationCommand": e.remediation_command,
                            })
                        })
                        .collect();
                    routes::json(json!({
                        "path": listed.display_path, "status": "ok", "folderToken": token,
                        "remediationCommand": null, "items": items, "next": listed.next_cursor,
                    }))
                }
                Err(e) => folder_problem(e),
            }
        }
        "/v1/host/folders/candidates" => {
            if query.is_some() {
                return invalid();
            }
            match domain::amp::candidates(
                &router.folders,
                &binding,
                &domain::CandidateScan::default(),
            ) {
                Ok(found) => routes::json(json!({
                    "items": found.candidates,
                    "warnings": found.warnings,
                    "next": null,
                })),
                Err(e) => folder_problem(e),
            }
        }
        "/v1/host/folders/inspection" => {
            let params = match params(query, &["path", "folderToken", "gamePort"]) {
                Ok(p) => p,
                Err(reply) => return reply,
            };
            let game_port = match params.get("gamePort").map(|p| p.parse::<u16>()) {
                None => None,
                Some(Ok(port)) if port > 0 => Some(port),
                Some(_) => return invalid(),
            };
            let token = match (params.get("path"), params.get("folderToken")) {
                (Some(path), None) => match router.folders.check(&binding, path) {
                    Ok(check) if check.status == "ok" => check.folder_token.unwrap_or_default(),
                    Ok(check) => {
                        return problem::reply(
                            StatusCode::BAD_REQUEST,
                            folder_status(check.status),
                        );
                    }
                    Err(e) => return folder_problem(e),
                },
                (None, Some(token)) => token.clone(),
                _ => return invalid(),
            };
            // This Host's own servers' ports never count as the source running.
            let managed_ports = match &router.imports {
                Some(service) => match service.jobs.managed_ports() {
                    Ok(ports) => ports,
                    Err(_) => {
                        return problem::reply(StatusCode::SERVICE_UNAVAILABLE, "unavailable");
                    }
                },
                None => Default::default(),
            };
            match domain::inspection::inspect(
                &router.folders,
                &binding,
                &domain::InspectRequest {
                    folder_token: token,
                    original_path: None,
                    destination: None,
                    game_port,
                    managed_ports,
                },
            ) {
                Ok(report) => routes::json(serde_json::to_value(report).expect("wire")),
                Err(e) => folder_problem(e),
            }
        }
        "/v1/host/resources" => {
            let params = match params(query, &["gamePort", "memoryMiB"]) {
                Ok(p) => p,
                Err(reply) => return reply,
            };
            let game_port = match params.get("gamePort").map(|p| p.parse::<u16>()) {
                None => None,
                Some(Ok(port)) if port > 0 => Some(port),
                Some(_) => return invalid(),
            };
            let memory = match params.get("memoryMiB").map(|m| m.parse::<u64>()) {
                None => None,
                Some(Ok(m)) => Some(m),
                Some(Err(_)) => return invalid(),
            };
            let Some(service) = &router.imports else {
                return problem::reply(StatusCode::SERVICE_UNAVAILABLE, "imports_unavailable");
            };
            match service.jobs.resource_plans(game_port, memory) {
                Ok((memory, port)) => routes::json(json!({"memory": memory, "port": port})),
                Err(e) => job_problem(e),
            }
        }
        _ => problem::reply(StatusCode::NOT_FOUND, "not_found"),
    }
}

/// `GET /v1/catalogue/{minecraft,software,defaults,restore-sources}`.
pub(super) fn catalogue(
    router: &HostRouter,
    device: &Device,
    path: &str,
    query: Option<&str>,
) -> Reply {
    use vesta_control::machine::creates;
    let name = path.strip_prefix("/v1/catalogue/").unwrap_or_default();
    if name == "restore-sources" {
        if query.is_some() {
            return invalid();
        }
        let Some(jobs) = router.imports() else {
            return problem::reply(StatusCode::SERVICE_UNAVAILABLE, "creates_unavailable");
        };
        let binding = match binding(router, device) {
            Ok(b) => b,
            Err(reply) => return reply,
        };
        return match jobs.restore_sources(&binding) {
            Ok(sources) => routes::json(json!({"items": sources, "next": null})),
            Err(e) => job_problem(e),
        };
    }
    let Some(catalogue) = router.catalogue.as_deref() else {
        return problem::reply(StatusCode::SERVICE_UNAVAILABLE, "creates_unavailable");
    };
    let result = match name {
        "minecraft" => {
            if query.is_some() {
                return invalid();
            }
            creates::minecraft(catalogue).map(|mut v| {
                let versions = v["versions"].take();
                json!({"items": versions, "next": null, "latestStable": v["latestStable"]})
            })
        }
        "software" => {
            let params = match params(query, &["minecraftVersion"]) {
                Ok(p) => p,
                Err(reply) => return reply,
            };
            let Some(version) = params.get("minecraftVersion") else {
                return invalid();
            };
            creates::software(catalogue, version).map(|mut v| {
                let kinds = v["kinds"].take();
                json!({"minecraftVersion": v["minecraftVersion"], "items": kinds, "next": null})
            })
        }
        "defaults" => {
            if query.is_some() {
                return invalid();
            }
            let Some(jobs) = router.imports() else {
                return problem::reply(StatusCode::SERVICE_UNAVAILABLE, "creates_unavailable");
            };
            creates::defaults(&router.identity.state, jobs, catalogue)
        }
        _ => return problem::reply(StatusCode::NOT_FOUND, "not_found"),
    };
    match result {
        Ok(value) => routes::json(value),
        Err(e) if e == JobError::INVALID => invalid(),
        Err(e) => problem::reply(StatusCode::SERVICE_UNAVAILABLE, e.code()),
    }
}
