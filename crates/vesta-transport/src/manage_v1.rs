//! Native v1 power and operations of one server, under `/v1/servers/{id}`.
//!
//! Success bodies are bare camelCase JSON. Refusals reuse the management
//! codes; the Host turns them into problem details for these routes.
#![allow(
    clippy::result_large_err,
    reason = "early error replies are returned directly as HTTP responses"
)]
use super::*;
use uuid::Uuid;

pub(crate) struct Request<'a> {
    pub server: Uuid,
    pub method: &'a Method,
    /// The path after `/v1/servers/{id}/`.
    pub path: &'a str,
    pub query: Option<&'a str>,
    pub idempotency_key: Option<&'a str>,
    pub body: &'a [u8],
}

/// The caller's subject is already authorized for this server by the Host.
pub(crate) fn dispatch(host: &NetworkHost, request: Request<'_>) -> Reply {
    let Request {
        server,
        method,
        path,
        query,
        idempotency_key,
        body,
    } = request;
    let segments = path.split('/').collect::<Vec<_>>();
    match (method, segments.as_slice()) {
        (&Method::POST, ["power"]) if query.is_none() => power(host, server, idempotency_key, body),
        (&Method::GET, ["operations"]) if body.is_empty() => list(host, server, query),
        // Content changes (`content-…`) and automation runs (`automation-…`).
        (&Method::GET, ["operations", id, "steps"]) if body.is_empty() => {
            match super::automation_v1::owns(id) {
                Some(run) => super::automation_v1::steps(host, run, query),
                // Only automation runs have steps.
                None => error(StatusCode::NOT_FOUND, "operation_not_found"),
            }
        }
        (&Method::GET, ["operations", id])
            if query.is_none()
                && body.is_empty()
                && (super::content_v1::owns(id).is_some()
                    || super::automation_v1::owns(id).is_some()) =>
        {
            match super::content_v1::owns(id) {
                Some(change) => super::content_v1::get_operation(host, server, change),
                None => super::automation_v1::get_operation(
                    host,
                    server,
                    super::automation_v1::owns(id).unwrap_or_default(),
                ),
            }
        }
        (&Method::POST, ["operations", id, "cancel"])
            if query.is_none()
                && (super::content_v1::owns(id).is_some()
                    || super::automation_v1::owns(id).is_some()) =>
        {
            if !body.is_empty() && decode::<Empty>(body).is_none() {
                return error(StatusCode::BAD_REQUEST, "invalid_request");
            }
            match super::content_v1::owns(id) {
                Some(change) => super::content_v1::cancel_operation(host, server, change),
                None => super::automation_v1::cancel_operation(
                    host,
                    server,
                    super::automation_v1::owns(id).unwrap_or_default(),
                ),
            }
        }
        (&Method::POST, ["operations", id, "resolve"])
            if query.is_none()
                && (super::content_v1::owns(id).is_some()
                    || super::automation_v1::owns(id).is_some()) =>
        {
            match super::content_v1::owns(id) {
                Some(change) => super::content_v1::resolve_operation(host, change),
                None => super::automation_v1::resolve_operation(
                    host,
                    server,
                    super::automation_v1::owns(id).unwrap_or_default(),
                    body,
                ),
            }
        }
        (&Method::GET, ["operations", id])
            if query.is_none() && body.is_empty() && super::resource_packs_v1::owns(id) =>
        {
            super::resource_packs_v1::get_operation(host, server, id)
        }
        (&Method::POST, ["operations", id, "cancel"])
            if query.is_none() && super::resource_packs_v1::owns(id) =>
        {
            if !body.is_empty() && decode::<Empty>(body).is_none() {
                return error(StatusCode::BAD_REQUEST, "invalid_request");
            }
            super::resource_packs_v1::cancel_operation(host, server, id)
        }
        (&Method::POST, ["operations", id, "resolve"])
            if query.is_none() && super::resource_packs_v1::owns(id) =>
        {
            super::resource_packs_v1::resolve_operation(host, server, id, body)
        }
        (&Method::GET, ["operations", id]) if query.is_none() && body.is_empty() => {
            match (backup_job(id), software_job(id)) {
                (Some(job), _) => super::backups_v1::get_operation(host, server, job),
                (_, Some(job)) => super::software_v1::get_operation(host, server, job),
                _ => get(host, server, id),
            }
        }
        (&Method::POST, ["operations", id, "cancel"]) if query.is_none() => {
            match (backup_job(id), software_job(id)) {
                (Some(_), _) | (_, Some(_))
                    if !body.is_empty() && decode::<Empty>(body).is_none() =>
                {
                    error(StatusCode::BAD_REQUEST, "invalid_request")
                }
                (Some(job), _) => super::backups_v1::cancel_operation(host, server, job),
                (_, Some(job)) => super::software_v1::cancel_operation(host, server, job),
                _ => cancel(host, server, id, body),
            }
        }
        (&Method::POST, ["operations", id, "resolve"]) if query.is_none() => {
            if let Some(job) = software_job(id) {
                return super::software_v1::resolve_operation(host, server, job);
            }
            match backup_job(id) {
                Some(job) => super::backups_v1::resolve(host, server, job, idempotency_key, body),
                // Journal operations needing recovery are resolved by their own areas.
                None => match tasks_subject(host) {
                    Err(reply) => reply,
                    Ok(subject) => match operation_id(id) {
                        Err(reply) => reply,
                        Ok(id) => match host
                            .runtime()
                            .operations_service()
                            .activity_get(&subject, &id)
                        {
                            Ok(Some(_)) => error(StatusCode::CONFLICT, "operation_not_recoverable"),
                            Ok(None) => error(StatusCode::NOT_FOUND, "operation_not_found"),
                            Err(e) => operation_error(e),
                        },
                    },
                },
            }
        }
        _ => error(StatusCode::BAD_REQUEST, "invalid_request"),
    }
}

/// A backup job's id in the operations collection (`backup-<jobId>`).
fn backup_job(id: &str) -> Option<&str> {
    id.strip_prefix(super::backups_v1::OPERATION_PREFIX)
        .filter(|job| uuid::Uuid::parse_str(job).is_ok())
}
/// A software job's id in the operations collection (`software-<jobId>`).
fn software_job(id: &str) -> Option<&str> {
    id.strip_prefix(super::software_v1::OPERATION_PREFIX)
        .filter(|job| uuid::Uuid::parse_str(job).is_ok())
}

fn native(status: StatusCode, value: Value) -> Reply {
    response(
        status,
        serde_json::to_vec(&value).expect("JSON"),
        "application/json",
    )
}

fn link(server: Uuid, id: &OperationId) -> String {
    format!("/v1/servers/{server}/operations/{}", id.as_str())
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Action {
    Start,
    Stop,
    Restart,
    Sleep,
    Wake,
    ForceStop,
}

impl Action {
    fn capability(self) -> Capability {
        match self {
            Self::Start | Self::Wake => Capability::LifecycleStart,
            Self::Stop | Self::Sleep => Capability::LifecycleStop,
            Self::Restart => Capability::LifecycleRestart,
            Self::ForceStop => Capability::LifecycleForceKill,
        }
    }
    /// The operation kind, as `GET operations?kind=` filters it.
    fn kind(self) -> &'static str {
        match self {
            Self::Start => "lifecycle.start",
            Self::Wake => "lifecycle.wake",
            Self::Stop => "lifecycle.stop",
            Self::Sleep => "lifecycle.sleep",
            Self::Restart => "lifecycle.restart",
            Self::ForceStop => "lifecycle.kill",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Power {
    action: Action,
    #[serde(default)]
    expected_generation: Option<String>,
}

/// `POST /v1/servers/{id}/power`: one lifecycle command, answered `202`
/// with its operation. Retries with the same `Idempotency-Key` and body get
/// the same operation; another body with that key is `409`.
fn power(host: &NetworkHost, server: Uuid, key: Option<&str>, body: &[u8]) -> Reply {
    let Some(input) = decode::<Power>(body) else {
        return error(StatusCode::BAD_REQUEST, "invalid_request");
    };
    let action = input.action;
    let subject = match host
        .management()
        .authorize("trusted-worker", action.capability(), None)
    {
        Ok(subject) => subject,
        Err(e) => return management_error(e),
    };
    if key.is_none() {
        return error(StatusCode::BAD_REQUEST, "idempotency_key_required");
    }
    // One scope for every action: reusing a key for another action conflicts.
    let Some(mut scoped_key) = super::key(
        key,
        host.management().server_id(),
        subject.device.as_str(),
        "/v1/servers/power",
    ) else {
        return error(StatusCode::BAD_REQUEST, "invalid_request");
    };
    let generation = match input.expected_generation.as_deref() {
        None => None,
        Some(value) => match GenerationId::parse_hex(value) {
            Ok(generation) => Some(generation),
            Err(_) => return error(StatusCode::BAD_REQUEST, "invalid_request"),
        },
    };
    let runtime = host.runtime();
    let command = match (action, generation) {
        (Action::Start | Action::Wake, None) => {
            let wake = action == Action::Wake;
            scoped_key = format!(
                "launcher-{}:{scoped_key}",
                if wake { "wake" } else { "start" }
            );
            // Replays remain recoverable after the successful state transition.
            if !host
                .sleep()
                .has_lifecycle_intent(runtime, &subject, &scoped_key)
                .unwrap_or(false)
            {
                let sleeping = matches!(
                    host.sleep().public_state(runtime),
                    Ok(vesta_control::motd::State::Sleeping)
                );
                if wake != sleeping {
                    return error(StatusCode::CONFLICT, "lifecycle_state_conflict");
                }
            }
            GameCommand::Start
        }
        // Stopping a sleeping server has no game generation to name.
        (Action::Stop, None) => GameCommand::StopSleeping,
        (Action::Stop, Some(expected_generation)) => GameCommand::Stop {
            expected_generation,
        },
        (Action::Restart, Some(expected_generation)) => GameCommand::Restart {
            expected_generation,
        },
        (Action::Sleep, Some(expected_generation)) => {
            if !host.sleep().available() {
                return error(StatusCode::CONFLICT, "sleep_listener_not_configured");
            }
            GameCommand::ManualSleep {
                expected_generation,
            }
        }
        (Action::ForceStop, Some(expected_generation)) => GameCommand::ForceKill {
            expected_generation,
        },
        _ => return error(StatusCode::BAD_REQUEST, "invalid_request"),
    };
    let mut value = match runtime.submit_game(&subject, command, &scoped_key) {
        Ok(Admission::Created(value) | Admission::Existing(value)) => value,
        Err(e) => return operation_error(e),
    };
    // Force stop is admitted awaiting confirmation. This request is the
    // caller's authorized, generation-bound intent, so the Host issues and
    // consumes the confirmation itself. Both steps recheck the live game
    // generation in the runtime's transaction: a restart since the caller
    // read the generation refuses the stop with 412.
    if value.state == OperationState::AwaitingConfirmation {
        let receipt = match runtime.issue_confirmation(&subject, &value.id, Duration::from_secs(30))
        {
            Ok(receipt) => receipt,
            Err(e) => return operation_error(e),
        };
        value = match runtime.confirm(&subject, &value.id, receipt.token) {
            Ok(value) => value,
            Err(e) => return operation_error(e),
        };
    }
    accepted(server, action.kind(), &value)
}

/// `202` with the admitted journal operation and its `Location`.
pub(super) fn accepted(server: Uuid, kind: &str, value: &OperationSummary) -> Reply {
    let location = link(server, &value.id);
    let mut reply = native(
        StatusCode::ACCEPTED,
        json!({
            "operationId": value.id.as_str(),
            "kind": kind,
            "state": value.state.as_str(),
            "progressPercent": value.progress_percent,
            "cancelRequested": value.cancel_requested,
            "createdAtMs": value.created_at_ms,
            "updatedAtMs": value.updated_at_ms,
            "finishedAtMs": value.finished_at_ms,
            "links": {"self": location},
        }),
    );
    if let Ok(location) = http::HeaderValue::from_str(&location) {
        reply.headers_mut().insert(http::header::LOCATION, location);
    }
    reply
}

fn camel(value: Value) -> Value {
    match value {
        Value::Object(fields) => Value::Object(
            fields
                .into_iter()
                .map(|(key, value)| {
                    let mut words = key.split('_');
                    let mut name = words.next().unwrap_or_default().to_owned();
                    for word in words {
                        let mut chars = word.chars();
                        if let Some(first) = chars.next() {
                            name.extend(first.to_uppercase());
                            name.push_str(chars.as_str());
                        }
                    }
                    (name, camel(value))
                })
                .collect(),
        ),
        other => other,
    }
}

/// One operation as the caller may see it, with redaction applied.
fn view(
    host: &NetworkHost,
    server: Uuid,
    subject: &vesta_control::identity::Subject,
    item: &(OperationSummary, OperationActivity),
) -> Result<Value, ManagementError> {
    let (summary, details) = item;
    let mine = matches!(
        &details.actor,
        ActivityActor::Principal { principal_id, .. } if *principal_id == subject.principal.as_str()
    );
    let mut value = camel(activity(host, item)?);
    // A hint for the UI; the cancel request rechecks everything.
    value["cancellable"] = json!(
        mine && !summary.state.is_terminal()
            && summary.state != OperationState::RecoveryRequired
            && !summary.cancel_requested
    );
    value["links"] = json!({"self": link(server, &summary.id)});
    Ok(value)
}

fn tasks_subject(host: &NetworkHost) -> Result<vesta_control::identity::Subject, Reply> {
    host.management()
        .authorize("trusted-worker", Capability::TasksView, None)
        .map_err(management_error)
}

/// `GET /v1/servers/{id}/operations?state=&kind=&actor=me&limit=&cursor=`.
fn list(host: &NetworkHost, server: Uuid, query: Option<&str>) -> Reply {
    // Content changes need `content.install` and automation runs
    // `automation.view`; each lists from its own store.
    let kind = query.and_then(|query| {
        query
            .split('&')
            .find_map(|field| field.strip_prefix("kind="))
    });
    if let Some(kind) = kind {
        if super::content_v1::stored_kinds(kind).is_some() {
            return super::content_v1::list_operations(host, server, query.unwrap_or_default());
        }
        if super::automation_v1::is_kind(kind) {
            return super::automation_v1::list_operations(host, server, query.unwrap_or_default());
        }
    }
    // Backup jobs need `backups.view`, not `tasks.view`: `kind=backup…`
    // lists them from their own journal.
    let backup_kinds = query.and_then(|query| {
        query
            .split('&')
            .filter_map(|field| field.strip_prefix("kind="))
            .find_map(super::backups_v1::stored_kinds)
    });
    if let Some(kinds) = backup_kinds {
        return list_jobs(host, server, query.unwrap_or_default(), kinds, Jobs::Backup);
    }
    // Software jobs need what every software call needs (the Host owner).
    let software_kinds = query.and_then(|query| {
        query
            .split('&')
            .filter_map(|field| field.strip_prefix("kind="))
            .find_map(super::software_v1::stored_kinds)
    });
    if let Some(kinds) = software_kinds {
        return list_jobs(
            host,
            server,
            query.unwrap_or_default(),
            kinds,
            Jobs::Software,
        );
    }
    // Resource pack builds and activations need what the hosted pack needs.
    let resource_pack_kinds = query.and_then(|query| {
        query
            .split('&')
            .filter_map(|field| field.strip_prefix("kind="))
            .find_map(super::resource_packs_v1::stored_kinds)
    });
    if let Some(kinds) = resource_pack_kinds {
        return list_jobs(
            host,
            server,
            query.unwrap_or_default(),
            kinds,
            Jobs::ResourcePack,
        );
    }
    let subject = match tasks_subject(host) {
        Ok(subject) => subject,
        Err(reply) => return reply,
    };
    let server_key = host.management().server_id();
    let (mut kind, mut state, mut actor_me, mut limit, mut after) = (None, None, false, None, None);
    let mut newest = None;
    if let Some(query) = query {
        if query.is_empty() || query.len() > 700 {
            return error(StatusCode::BAD_REQUEST, "invalid_request");
        }
        for field in query.split('&') {
            let Some((name, value)) = field.split_once('=') else {
                return error(StatusCode::BAD_REQUEST, "invalid_request");
            };
            let accepted = match name {
                "kind"
                    if kind.is_none() && vesta_control::operations::valid_activity_kind(value) =>
                {
                    kind = Some(value);
                    true
                }
                "state"
                    if state.is_none()
                        && vesta_control::operations::valid_activity_state(value) =>
                {
                    state = Some(value);
                    true
                }
                "actor" if !actor_me && value == "me" => {
                    actor_me = true;
                    true
                }
                "order" if newest.is_none() && matches!(value, "oldest" | "newest") => {
                    newest = Some(value == "newest");
                    true
                }
                "limit" if limit.is_none() => {
                    limit = value
                        .parse::<usize>()
                        .ok()
                        .filter(|v| (1..=100).contains(v) && v.to_string() == value);
                    limit.is_some()
                }
                "cursor" if after.is_none() => {
                    after = Some(value);
                    true
                }
                _ => false,
            };
            if !accepted {
                return error(StatusCode::BAD_REQUEST, "invalid_request");
            }
        }
    }
    let newest = newest.unwrap_or(false);
    // A cursor belongs to one order.
    let scope = format!(
        "{server_key}.v1-operations{}.",
        if newest { "-n" } else { "" }
    );
    let after = match after {
        None => 0,
        Some(value) => match value
            .strip_prefix(&scope)
            .filter(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|v| v.parse::<i64>().ok())
        {
            Some(after) => after,
            None => return error(StatusCode::BAD_REQUEST, "invalid_request"),
        },
    };
    let limit = limit.unwrap_or(50);
    let operations = host.runtime().operations_service();
    let mut items =
        match operations.activity_page(&subject, after, newest, limit + 1, kind, state, actor_me) {
            Ok(items) => items,
            Err(e) => return operation_error(e),
        };
    let more = items.len() > limit;
    items.truncate(limit);
    let next = more
        .then(|| items.last())
        .flatten()
        .map(|item| format!("{scope}{}", item.0.seq));
    match items
        .iter()
        .map(|item| view(host, server, &subject, item))
        .collect::<Result<Vec<_>, _>>()
    {
        Ok(items) => native(StatusCode::OK, json!({"items":items,"next":next})),
        Err(e) => management_error(e),
    }
}

/// Which job list a `kind` filter names.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Jobs {
    Backup,
    Software,
    ResourcePack,
}

/// `GET operations?kind=backup…` (or `kind=software…`,
/// `kind=resourcePack…`): the same parameters, over those jobs.
fn list_jobs(
    host: &NetworkHost,
    server: Uuid,
    query: &str,
    kinds: &'static [&'static str],
    jobs: Jobs,
) -> Reply {
    let stored_states = match jobs {
        Jobs::Software => super::software_v1::stored_states,
        Jobs::Backup => super::backups_v1::stored_states,
        Jobs::ResourcePack => super::resource_packs_v1::stored_states,
    };
    let invalid = || error(StatusCode::BAD_REQUEST, "invalid_request");
    if query.len() > 700 {
        return invalid();
    }
    let (mut kind, mut states, mut actor_me, mut newest, mut limit, mut cursor) =
        (false, None, false, None, None, None);
    for field in query.split('&') {
        let Some((name, value)) = field.split_once('=') else {
            return invalid();
        };
        let accepted = match name {
            "kind" if !kind => {
                kind = true;
                true
            }
            "state" if states.is_none() => {
                states = stored_states(value);
                states.is_some()
            }
            "actor" if !actor_me && value == "me" => {
                actor_me = true;
                true
            }
            "order" if newest.is_none() && matches!(value, "oldest" | "newest") => {
                newest = Some(value == "newest");
                true
            }
            "limit" if limit.is_none() => {
                limit = value
                    .parse::<usize>()
                    .ok()
                    .filter(|v| (1..=100).contains(v) && v.to_string() == value);
                limit.is_some()
            }
            "cursor" if cursor.is_none() => {
                cursor = Some(value);
                true
            }
            _ => false,
        };
        if !accepted {
            return invalid();
        }
    }
    let subject = match host.management().authenticate("trusted-worker") {
        Ok(subject) => subject,
        Err(e) => return management_error(e),
    };
    if jobs == Jobs::ResourcePack {
        return super::resource_packs_v1::list_operations(
            host,
            server,
            &subject,
            super::software_v1::ListFilter {
                kinds,
                states: states.unwrap_or(&[]),
                actor_me,
                newest: newest.unwrap_or(false),
                limit: limit.unwrap_or(50),
                cursor,
            },
        );
    }
    if jobs == Jobs::Software {
        return super::software_v1::list_operations(
            host,
            server,
            &subject,
            super::software_v1::ListFilter {
                kinds,
                states: states.unwrap_or(&[]),
                actor_me,
                newest: newest.unwrap_or(false),
                limit: limit.unwrap_or(50),
                cursor,
            },
        );
    }
    super::backups_v1::list_operations(
        host,
        server,
        &subject,
        super::backups_v1::ListFilter {
            kinds,
            states: states.unwrap_or(&[]),
            actor_me,
            newest: newest.unwrap_or(false),
            limit: limit.unwrap_or(50),
            cursor,
        },
    )
}

fn operation_id(id: &str) -> Result<OperationId, Reply> {
    OperationId::parse(id).map_err(|_| error(StatusCode::NOT_FOUND, "operation_not_found"))
}

fn read_one(
    host: &NetworkHost,
    server: Uuid,
    subject: &vesta_control::identity::Subject,
    id: &OperationId,
    status: StatusCode,
) -> Reply {
    match host
        .runtime()
        .operations_service()
        .activity_get(subject, id)
    {
        Ok(Some(item)) => match view(host, server, subject, &item) {
            Ok(value) => native(status, value),
            Err(e) => management_error(e),
        },
        Ok(None) => error(StatusCode::NOT_FOUND, "operation_not_found"),
        Err(e) => operation_error(e),
    }
}

/// `GET /v1/servers/{id}/operations/{opId}`.
fn get(host: &NetworkHost, server: Uuid, id: &str) -> Reply {
    let subject = match tasks_subject(host) {
        Ok(subject) => subject,
        Err(reply) => return reply,
    };
    match operation_id(id) {
        Ok(id) => read_one(host, server, &subject, &id, StatusCode::OK),
        Err(reply) => reply,
    }
}

/// `POST /v1/servers/{id}/operations/{opId}/cancel`. Only the caller who
/// started the operation may cancel it. `202` while the work stops, `200`
/// once it has nothing left to stop.
fn cancel(host: &NetworkHost, server: Uuid, id: &str, body: &[u8]) -> Reply {
    if !body.is_empty() && decode::<Empty>(body).is_none() {
        return error(StatusCode::BAD_REQUEST, "invalid_request");
    }
    let subject = match tasks_subject(host) {
        Ok(subject) => subject,
        Err(reply) => return reply,
    };
    let id = match operation_id(id) {
        Ok(id) => id,
        Err(reply) => return reply,
    };
    let operations = host.runtime().operations_service();
    match operations.activity_get(&subject, &id) {
        Ok(Some(_)) => {}
        Ok(None) => return error(StatusCode::NOT_FOUND, "operation_not_found"),
        Err(e) => return operation_error(e),
    }
    let status = match operations.request_cancel(&subject, &id) {
        Ok(vesta_control::operations::CancelOutcome::Requested(_)) => StatusCode::ACCEPTED,
        Ok(_) => StatusCode::OK,
        Err(e) => return operation_error(e),
    };
    read_one(host, server, &subject, &id, status)
}
