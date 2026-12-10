//! Native v1 software of one server, under `/v1/servers/{id}/software`.
//!
//! A change is planned, reviewed, then applied: `POST software/plans`
//! answers the plan and its digest, and `POST software/plans/{planId}/apply`
//! with `If-Match: "<digest>"` runs exactly that plan as an operation
//! (`software-<jobId>` in the server's operations collection). The review is
//! the confirmation: there is no token on the wire. Success bodies are bare
//! camelCase JSON; refusals use management codes and the Host turns them
//! into problem details.
#![allow(
    clippy::result_large_err,
    reason = "early error replies are returned directly as HTTP responses"
)]
use super::*;
use uuid::Uuid;
use vesta_control::{
    files::{FileError, RemoteFileMutation, UploadId},
    identity::Subject,
    software::{Change, JarSource, Job, PlanApplyError, PlanRequest, SoftwareError, UploadedJar},
};

/// The credential a Host-authorized worker accepts for its own subject.
const TRUSTED: &str = "trusted-worker";
const MAX_JSON_BYTES: usize = 16 * 1024;
/// Software jobs carry this prefix in the operations collection.
pub(super) const OPERATION_PREFIX: &str = "software-";

pub(crate) struct Request<'a> {
    pub server: Uuid,
    pub method: &'a Method,
    /// The path after `/v1/servers/{id}/`.
    pub path: &'a str,
    pub query: Option<&'a str>,
    pub if_match: Option<&'a str>,
    pub body: &'a [u8],
}

/// The caller's subject is already authorized for this server by the Host.
pub(crate) fn dispatch(host: &NetworkHost, request: Request<'_>) -> Reply {
    let subject = match host.management().authenticate(TRUSTED) {
        Ok(subject) => subject,
        Err(e) => return management_error(e),
    };
    if request.body.len() > MAX_JSON_BYTES {
        return error(StatusCode::PAYLOAD_TOO_LARGE, "request_too_large");
    }
    let segments = request.path.split('/').collect::<Vec<_>>();
    let simple = request.query.is_none();
    let mut reply = match (request.method, segments.as_slice()) {
        (&Method::GET, ["software"]) if simple && request.body.is_empty() => view(host, &subject),
        (&Method::GET, ["software", "releases"]) if request.body.is_empty() => {
            releases(host, &subject, request.query)
        }
        (&Method::POST, ["software", "plans"]) if simple => plan(host, &subject, request.body),
        (&Method::POST, ["software", "plans", id, "apply"]) if simple => {
            apply(host, &subject, request.server, id, &request)
        }
        _ => invalid(),
    };
    reply.headers_mut().remove("x-vesta-api-version");
    reply.headers_mut().remove("x-vesta-request-id");
    reply
}

fn invalid() -> Reply {
    error(StatusCode::BAD_REQUEST, "invalid_request")
}
fn native(status: StatusCode, value: Value) -> Reply {
    response(
        status,
        serde_json::to_vec(&value).expect("JSON"),
        "application/json",
    )
}
/// Native names for the refusals a client branches on.
fn problem(e: SoftwareError) -> Reply {
    use SoftwareError::*;
    match e {
        Forbidden => error(StatusCode::FORBIDDEN, "management_forbidden"),
        InvalidRequest | Install(vesta_server_install::InstallError::InvalidInput) => invalid(),
        Busy => error(StatusCode::CONFLICT, "software_busy"),
        RecoveryRequired => error(StatusCode::CONFLICT, "software_recovery_required"),
        PreviousUnavailable => error(StatusCode::CONFLICT, "software_previous_unavailable"),
        // Only while planning: the software changed under the plan being made.
        RevisionConflict => error(StatusCode::CONFLICT, "software_revision_conflict"),
        IdempotencyConflict => error(StatusCode::CONFLICT, "idempotency_conflict"),
        PlanExpired => error(StatusCode::GONE, "plan_expired"),
        ConfirmationInvalid => error(StatusCode::NOT_FOUND, "plan_not_found"),
        PackFailure(code) => error(StatusCode::CONFLICT, code),
        other => error(StatusCode::SERVICE_UNAVAILABLE, other.code()),
    }
}
/// Without a software runtime (a server whose launch Vesta does not manage)
/// the caller still needs the permission the routes need.
fn unavailable(host: &NetworkHost) -> Reply {
    match host
        .management()
        .authorize(TRUSTED, Capability::ContentInstall, None)
    {
        Ok(_) => error(
            StatusCode::SERVICE_UNAVAILABLE,
            "software_runtime_unavailable",
        ),
        Err(e) => management_error(e),
    }
}

/// `GET software`: what the server runs now and whether it can roll back.
fn view(host: &NetworkHost, subject: &Subject) -> Reply {
    let Some(software) = host.software() else {
        if let Err(e) = host
            .management()
            .authorize(TRUSTED, Capability::ContentInstall, None)
        {
            return management_error(e);
        }
        return native(
            StatusCode::OK,
            json!({"available":false,"unavailableReason":"software_runtime_unavailable",
                "revision":null,"current":null,"previous":null,"rollbackAvailable":false,
                "recoveryRequired":false,"catalog":[]}),
        );
    };
    match software.view_v1(subject) {
        Ok(value) => native(StatusCode::OK, value),
        Err(e) => problem(e),
    }
}

/// `GET software/releases?kind=&version=&cursor=&limit=`: the versions a
/// software offers, or with `version` that version's builds, paged.
fn releases(host: &NetworkHost, subject: &Subject, query: Option<&str>) -> Reply {
    let Some(query) = query.filter(|q| !q.is_empty() && q.len() <= 512) else {
        return invalid();
    };
    let (mut kind, mut version, mut cursor, mut limit) = (None, None, None, None);
    for field in query.split('&') {
        let Some((name, value)) = field.split_once('=') else {
            return invalid();
        };
        let slot = match name {
            "kind" => &mut kind,
            "version" => &mut version,
            "cursor" => &mut cursor,
            "limit" => &mut limit,
            _ => return invalid(),
        };
        if slot.is_some() {
            return invalid();
        }
        *slot = Some(value);
    }
    let Some(kind) = kind.and_then(|k| {
        serde_json::from_value::<vesta_server_install::Software>(json!(k))
            .ok()
            .map(|software| (k, software))
    }) else {
        return invalid();
    };
    // Version identifiers never contain URL delimiters or escapes.
    if version.is_some_and(|v| {
        v.is_empty()
            || v.len() > 128
            || !v
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    }) {
        return invalid();
    }
    let limit = match limit {
        None => 100,
        Some(value) => match value
            .parse::<usize>()
            .ok()
            .filter(|v| (1..=200).contains(v) && v.to_string() == value)
        {
            Some(limit) => limit,
            None => return invalid(),
        },
    };
    // A cursor belongs to one software and version.
    let scope = format!("{}.{}.", kind.0, version.unwrap_or(""));
    let offset = match cursor {
        None => 0,
        Some(value) => match value
            .strip_prefix(&scope)
            .filter(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|v| v.parse::<usize>().ok())
        {
            Some(offset) => offset,
            None => return invalid(),
        },
    };
    let Some(software) = host.software() else {
        return unavailable(host);
    };
    let service = software.clone();
    let actor = subject.clone();
    let software_kind = kind.1;
    let items = match version.map(str::to_owned) {
        None => super::hosting::run_async(host, async move {
            service.versions(&actor, software_kind).await
        })
        .map(|versions| {
            versions
                .into_iter()
                .map(|version| json!({ "version": version }))
                .collect::<Vec<_>>()
        }),
        Some(version) => super::hosting::run_async(host, async move {
            service.releases(&actor, software_kind, &version).await
        })
        .map(|releases| {
            releases
                .into_iter()
                .map(|r| json!({"id": r.id, "build": r.build, "loaderVersion": r.loader_version}))
                .collect::<Vec<_>>()
        }),
    };
    let items = match items {
        Ok(items) => items,
        Err(e) => return problem(e),
    };
    let page = items
        .iter()
        .skip(offset)
        .take(limit)
        .cloned()
        .collect::<Vec<_>>();
    let next = (offset + limit < items.len()).then(|| format!("{scope}{}", offset + limit));
    native(
        StatusCode::OK,
        json!({"kind": kind.0, "version": version, "items": page, "next": next}),
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Install {
    software: vesta_server_install::Software,
    version: String,
    #[serde(default)]
    build: Option<u32>,
    #[serde(default)]
    loader_version: Option<String>,
    #[serde(default)]
    experimental: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct CustomJar {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    upload_id: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Nothing {}

/// The plan body: `{change, ...}` with the members that change takes.
fn change(host: &NetworkHost, subject: &Subject, body: &[u8]) -> Result<Change, Reply> {
    let Some(Value::Object(mut fields)) = decode::<Value>(body) else {
        return Err(invalid());
    };
    let Some(Value::String(kind)) = fields.remove("change") else {
        return Err(invalid());
    };
    let rest = Value::Object(fields);
    let parse = |value: Value| -> Result<Install, Reply> {
        serde_json::from_value(value).map_err(|_| invalid())
    };
    let request = |input: Install| PlanRequest {
        software: input.software,
        version: input.version,
        build: input.build,
        loader_version: input.loader_version,
        experimental: input.experimental,
    };
    Ok(match kind.as_str() {
        "install" => Change::Install(request(parse(rest)?)),
        "update" => Change::Update(request(parse(rest)?)),
        "rollback" | "restoreManaged" => {
            serde_json::from_value::<Nothing>(rest).map_err(|_| invalid())?;
            if kind == "rollback" {
                Change::Rollback
            } else {
                Change::RestoreManaged
            }
        }
        "customJar" => {
            let input: CustomJar = serde_json::from_value(rest).map_err(|_| invalid())?;
            match (input.path, input.upload_id) {
                (Some(path), None) => Change::CustomJar(JarSource::Path(path)),
                (None, Some(id)) => {
                    Change::CustomJar(JarSource::Upload(uploaded(host, subject, &id)?))
                }
                _ => return Err(invalid()),
            }
        }
        _ => return Err(invalid()),
    })
}

/// A finished upload of a jar (`POST uploads` with `purpose: "file"`).
fn uploaded(host: &NetworkHost, subject: &Subject, id: &str) -> Result<UploadedJar, Reply> {
    let not_found = || error(StatusCode::NOT_FOUND, "upload_not_found");
    let parsed = UploadId::parse(id).map_err(|_| not_found())?;
    match host.files().upload_status(subject, &parsed) {
        Ok(status) if status.received == status.size => Ok(UploadedJar {
            upload_id: id.to_owned(),
            path: status.path.as_str().to_owned(),
            size: status.size,
            sha256: status.sha256,
        }),
        Ok(_) => Err(error(StatusCode::CONFLICT, "upload_incomplete")),
        Err(FileError::NotFound) => Err(not_found()),
        Err(e) => Err(super::files::file_error(e)),
    }
}

/// `POST software/plans`: plan a change. Nothing changes.
fn plan(host: &NetworkHost, subject: &Subject, body: &[u8]) -> Reply {
    let Some(software) = host.software() else {
        return unavailable(host);
    };
    // The same check every software call makes, before any upload is read.
    if let Err(e) = software.view_v1(subject) {
        return problem(e);
    }
    let change = match change(host, subject, body) {
        Ok(change) => change,
        Err(reply) => return reply,
    };
    // Only installs and updates ask a provider; the rest read local state.
    let planned = if matches!(change, Change::Install(_) | Change::Update(_)) {
        let service = software.clone();
        let actor = subject.clone();
        super::hosting::run_async(host, async move { service.plan_v1(&actor, change).await })
    } else {
        software.plan_v1_local(subject, change)
    };
    match planned {
        Ok(plan) => {
            let mut reply = native(StatusCode::CREATED, plan.value);
            if let Ok(tag) = http::HeaderValue::from_str(&format!("\"{}\"", plan.digest)) {
                reply.headers_mut().insert(http::header::ETAG, tag);
            }
            reply
        }
        Err(e) => problem(e),
    }
}

/// `POST software/plans/{planId}/apply` with `If-Match: "<digest>"`.
fn apply(
    host: &NetworkHost,
    subject: &Subject,
    server: Uuid,
    id: &str,
    request: &Request<'_>,
) -> Reply {
    // The plan is the whole request: no body, or `{}`.
    if !request.body.is_empty() && decode::<Nothing>(request.body).is_none() {
        return invalid();
    }
    let Ok(plan) = Uuid::parse_str(id) else {
        return error(StatusCode::NOT_FOUND, "plan_not_found");
    };
    let Some(given) = request.if_match else {
        return error(StatusCode::PRECONDITION_REQUIRED, "precondition_required");
    };
    let given = given.trim();
    let given = given
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .unwrap_or(given);
    if given.is_empty() || given.len() > 128 {
        return invalid();
    }
    let Some(software) = host.software() else {
        return unavailable(host);
    };
    let plan = plan.to_string();
    // An uploaded jar is written to its path just before the switch, once
    // every check on the plan passed. The plan id scopes the write's key.
    let commit = |jar: &UploadedJar| -> Result<(), Reply> {
        let Ok(upload) = UploadId::parse(&jar.upload_id) else {
            return Err(error(StatusCode::NOT_FOUND, "upload_not_found"));
        };
        let files = host.files();
        match files.upload_status(subject, &upload) {
            Ok(status)
                if status.path.as_str() == jar.path
                    && status.sha256.eq_ignore_ascii_case(&jar.sha256)
                    && status.received == status.size => {}
            Ok(_) => return Err(error(StatusCode::PRECONDITION_FAILED, "plan_stale")),
            Err(FileError::NotFound) => {
                return Err(error(StatusCode::NOT_FOUND, "upload_not_found"));
            }
            Err(e) => return Err(super::files::file_error(e)),
        }
        let Some(key) = super::key(
            Some(&format!("software-plan-{plan}")),
            host.management().server_id(),
            subject.device.as_str(),
            "/v1/servers/software/plans/apply",
        ) else {
            return Err(invalid());
        };
        match files.mutate_remote(subject, &key, RemoteFileMutation::Finish { id: &upload }) {
            Ok(_) => Ok(()),
            Err(FileError::Conflict(None)) => Err(error(StatusCode::CONFLICT, "upload_incomplete")),
            Err(FileError::Conflict(Some(_))) => {
                Err(error(StatusCode::PRECONDITION_FAILED, "plan_stale"))
            }
            Err(FileError::NotFound) => Err(error(StatusCode::NOT_FOUND, "upload_not_found")),
            Err(e) => Err(super::files::file_error(e)),
        }
    };
    match software.apply_v1(subject, &plan, given, commit) {
        Ok(job) => accepted(server, &job, subject.principal.as_str()),
        Err(PlanApplyError::NotFound) => error(StatusCode::NOT_FOUND, "plan_not_found"),
        Err(PlanApplyError::Expired) => error(StatusCode::GONE, "plan_expired"),
        Err(PlanApplyError::PreconditionFailed) => {
            error(StatusCode::PRECONDITION_FAILED, "precondition_failed")
        }
        Err(PlanApplyError::Stale) => error(StatusCode::PRECONDITION_FAILED, "plan_stale"),
        Err(PlanApplyError::NotApplicable) => {
            error(StatusCode::CONFLICT, "software_java_incompatible")
        }
        Err(PlanApplyError::Software(e)) => problem(e),
        Err(PlanApplyError::Commit(reply)) => reply,
    }
}

pub(super) fn accepted(server: Uuid, job: &Job, principal: &str) -> Reply {
    let value = operation(server, job, principal);
    let link = operation_link(server, &job.id);
    let mut reply = native(StatusCode::ACCEPTED, value);
    if let Ok(value) = http::HeaderValue::from_str(&link) {
        reply.headers_mut().insert(http::header::LOCATION, value);
    }
    reply
}

pub(super) fn operation_link(server: Uuid, job: &str) -> String {
    format!("/v1/servers/{server}/operations/{OPERATION_PREFIX}{job}")
}
fn operation_kind(kind: &str) -> &'static str {
    match kind {
        "apply" => "software.apply",
        "rollback" => "software.rollback",
        "custom_jar" => "software.customJar",
        "restore_managed" => "software.restoreManaged",
        "java_select" => "software.javaSelect",
        "java_download" => "software.javaDownload",
        _ => "other",
    }
}
/// v1 operation kinds and the stored kinds they stand for.
pub(super) fn stored_kinds(kind: &str) -> Option<&'static [&'static str]> {
    Some(match kind {
        "software" => &[],
        "software.apply" => &["apply"],
        "software.rollback" => &["rollback"],
        "software.customJar" => &["custom_jar"],
        "software.restoreManaged" => &["restore_managed"],
        "software.javaSelect" => &["java_select"],
        "software.javaDownload" => &["java_download"],
        _ => return None,
    })
}
/// v1 operation states and the stored job states they stand for.
pub(super) fn stored_states(state: &str) -> Option<&'static [&'static str]> {
    Some(match state {
        "active" => &["queued", "staging", "activating", "recovery_required"],
        "finished" => &["succeeded", "failed"],
        "queued" => &["queued"],
        "running" => &["staging", "activating"],
        "succeeded" => &["succeeded"],
        "failed" => &["failed"],
        "recovery_required" => &["recovery_required"],
        _ => return None,
    })
}

/// One software job as an operation.
pub(super) fn operation(server: Uuid, job: &Job, principal: &str) -> Value {
    let state = match job.state.as_str() {
        "queued" => "queued",
        "staging" | "activating" => "running",
        "succeeded" => "succeeded",
        "recovery_required" => "recovery_required",
        _ => "failed",
    };
    let finished = matches!(state, "succeeded" | "failed");
    json!({
        "operationId": format!("{OPERATION_PREFIX}{}", job.id),
        "kind": operation_kind(&job.kind),
        "state": state,
        "progressPercent": null,
        "cancelRequested": false,
        "cancellable": false,
        "createdAtMs": job.created_at_ms,
        "updatedAtMs": job.updated_at_ms,
        "finishedAtMs": finished.then_some(job.updated_at_ms),
        "actor": {"principalId": principal},
        "summary": {"warnings": job.warnings},
        "outcome": job.error.as_deref().map(|code| json!({"code": code})),
        // A software change that stopped part-way is recovered by rolling
        // back: `POST software/plans {"change":"rollback"}`.
        "recovery": (state == "recovery_required").then(|| json!({"choices": ["rollback"]})),
        "links": {"self": operation_link(server, &job.id)},
    })
}

/// `GET operations/software-{jobId}`.
pub(super) fn get_operation(host: &NetworkHost, server: Uuid, job: &str) -> Reply {
    read_job(host, server, job, |_, value| native(StatusCode::OK, value))
}

/// `POST operations/software-{jobId}/cancel`: software jobs cannot be
/// stopped part-way. A finished one has nothing left to stop (`200`).
pub(super) fn cancel_operation(host: &NetworkHost, server: Uuid, job: &str) -> Reply {
    read_job(host, server, job, |job, value| {
        if matches!(job.state.as_str(), "succeeded" | "failed") {
            native(StatusCode::OK, value)
        } else {
            error(StatusCode::CONFLICT, "operation_not_cancellable")
        }
    })
}

/// `POST operations/software-{jobId}/resolve`: recovery is a rollback plan.
pub(super) fn resolve_operation(host: &NetworkHost, server: Uuid, job: &str) -> Reply {
    read_job(host, server, job, |_, _| {
        error(StatusCode::CONFLICT, "operation_not_recoverable")
    })
}

fn read_job(
    host: &NetworkHost,
    server: Uuid,
    job: &str,
    then: impl FnOnce(&Job, Value) -> Reply,
) -> Reply {
    let subject = match host.management().authenticate(TRUSTED) {
        Ok(subject) => subject,
        Err(e) => return management_error(e),
    };
    let Some(software) = host.software() else {
        return unavailable(host);
    };
    match software.job_v1(&subject, job) {
        Ok(Some((job, principal))) => {
            let value = operation(server, &job, &principal);
            then(&job, value)
        }
        Ok(None) => error(StatusCode::NOT_FOUND, "operation_not_found"),
        Err(e) => problem(e),
    }
}

pub(super) struct ListFilter<'a> {
    pub kinds: &'a [&'a str],
    pub states: &'a [&'a str],
    pub actor_me: bool,
    pub newest: bool,
    pub limit: usize,
    pub cursor: Option<&'a str>,
}

/// `GET operations?kind=software…`: software jobs, with the same filters and
/// paging as the journal's operations. Needs what every software call needs.
pub(super) fn list_operations(
    host: &NetworkHost,
    server: Uuid,
    subject: &Subject,
    filter: ListFilter<'_>,
) -> Reply {
    let Some(software) = host.software() else {
        return match host
            .management()
            .authorize(TRUSTED, Capability::ContentInstall, None)
        {
            Ok(_) => native(StatusCode::OK, json!({"items":[],"next":null})),
            Err(e) => management_error(e),
        };
    };
    let scope = format!(
        "{}.v1-software-ops{}.",
        host.management().server_id(),
        if filter.newest { "-n" } else { "" }
    );
    let after = match filter.cursor {
        None => None,
        Some(cursor) => {
            let parsed = cursor.strip_prefix(&scope).and_then(|rest| {
                let (at, id) = rest.split_once('.')?;
                let at = at.parse::<i64>().ok()?;
                (Uuid::parse_str(id).is_ok()).then(|| (at, id.to_owned()))
            });
            match parsed {
                Some(after) => Some(after),
                None => return invalid(),
            }
        }
    };
    let jobs = match software.jobs_page_v1(
        subject,
        after.as_ref().map(|(at, id)| (*at, id.as_str())),
        filter.newest,
        filter.limit + 1,
        filter.kinds,
        filter.states,
        filter.actor_me.then_some(subject.principal.as_str()),
    ) {
        Ok(jobs) => jobs,
        Err(e) => return problem(e),
    };
    let more = jobs.len() > filter.limit;
    let jobs = &jobs[..jobs.len().min(filter.limit)];
    let next = more
        .then(|| jobs.last())
        .flatten()
        .map(|(job, _)| format!("{scope}{}.{}", job.created_at_ms, job.id));
    let items = jobs
        .iter()
        .map(|(job, principal)| operation(server, job, principal))
        .collect::<Vec<_>>();
    native(StatusCode::OK, json!({"items":items,"next":next}))
}
