//! Native v1 automations and notifications of one server, under
//! `/v1/servers/{id}/automations` and `/v1/servers/{id}/notifications`.
//!
//! An automation's runs are operations (`automation-<runId>`, kind
//! `automation`); their steps are `GET operations/{id}/steps`. A suspended
//! run waits in `recovery_required` and is discarded with
//! `POST operations/{id}/resolve {"choice":"discard"}`. Definitions use the
//! same schema as before with camelCase member names (`timeoutSecs`,
//! `onFailure`); script parameters and branch values are passed through
//! unchanged. External alert sinks stay Host-local configuration: the
//! settings route reports their delivery only.
#![allow(
    clippy::result_large_err,
    reason = "early error replies are returned directly as HTTP responses"
)]
use super::*;
use sha2::{Digest, Sha256};
use uuid::Uuid;
use vesta_control::{
    ControlError, IdentityErrorCode,
    automation::{
        Mutation, MutationError, MutationOutcome, Notification, Run, RunFilter, RunStep, Workflow,
        WorkflowDefinition,
    },
    identity::Subject,
};

const TRUSTED: &str = "trusted-worker";
const MAX_JSON_BYTES: usize = 70 * 1024;
/// Automation runs carry this prefix in the operations collection.
pub(super) const OPERATION_PREFIX: &str = "automation-";

pub(crate) struct Request<'a> {
    pub server: Uuid,
    pub method: &'a Method,
    /// The path after `/v1/servers/{id}/`.
    pub path: &'a str,
    pub query: Option<&'a str>,
    pub if_match: Option<&'a str>,
    pub idempotency_key: Option<&'a str>,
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
    let call = Call {
        host,
        subject: &subject,
        request: &request,
    };
    let segments = request.path.split('/').collect::<Vec<_>>();
    let simple = request.query.is_none();
    let empty = request.body.is_empty();
    let mut reply = match (request.method, segments.as_slice()) {
        (&Method::GET, ["automations"]) if empty => call.list(),
        (&Method::POST, ["automations"]) if simple => call.create(),
        (&Method::GET, ["automations", id]) if simple && empty => call.get(id),
        (&Method::PATCH, ["automations", id]) if simple => call.patch(id),
        (&Method::DELETE, ["automations", id]) if simple && empty => call.delete(id),
        (&Method::POST, ["automations", id, "run"]) if simple => call.run(id),
        (&Method::GET, ["notifications"]) if empty => call.notifications(),
        (&Method::POST, ["notifications", "read"]) if simple => call.read(),
        (&Method::GET, ["notifications", "settings"]) if simple && empty => call.settings(),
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
fn with_header(mut reply: Reply, name: http::HeaderName, value: &str) -> Reply {
    if let Ok(value) = http::HeaderValue::from_str(value) {
        reply.headers_mut().insert(name, value);
    }
    reply
}
fn hash(parts: &[&str]) -> String {
    let mut digest = Sha256::new();
    for part in parts {
        digest.update((part.len() as u64).to_be_bytes());
        digest.update(part.as_bytes());
    }
    format!("{:x}", digest.finalize())
}
/// Refusals with the native names clients branch on.
fn control_problem(value: ControlError, missing: &'static str, precondition: bool) -> Reply {
    match value {
        ControlError::Rejected {
            code: IdentityErrorCode::Forbidden,
            ..
        } => error(StatusCode::FORBIDDEN, "management_forbidden"),
        ControlError::Rejected {
            code: IdentityErrorCode::InvalidRequest,
            ..
        } => invalid(),
        ControlError::Rejected {
            code: IdentityErrorCode::NotFound,
            ..
        } => error(StatusCode::NOT_FOUND, missing),
        ControlError::Rejected {
            code: IdentityErrorCode::Conflict,
            ..
        } if precondition => error(StatusCode::PRECONDITION_FAILED, "precondition_failed"),
        ControlError::Rejected {
            code: IdentityErrorCode::Conflict,
            ..
        } => error(StatusCode::CONFLICT, "automation_conflict"),
        _ => error(StatusCode::SERVICE_UNAVAILABLE, "temporarily_unavailable"),
    }
}
fn mutation_problem(value: MutationError, missing: &'static str, precondition: bool) -> Reply {
    match value {
        MutationError::Control(e) => control_problem(e, missing, precondition),
        MutationError::IdempotencyConflict => error(StatusCode::CONFLICT, "idempotency_conflict"),
        _ => error(StatusCode::SERVICE_UNAVAILABLE, "temporarily_unavailable"),
    }
}
/// The revision sent in `If-Match`, quoted or bare.
fn revision(value: Option<&str>) -> Result<i64, Reply> {
    let Some(value) = value else {
        return Err(error(
            StatusCode::PRECONDITION_REQUIRED,
            "precondition_required",
        ));
    };
    let value = value.trim();
    let value = value
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .unwrap_or(value);
    value
        .parse::<i64>()
        .ok()
        .filter(|v| *v >= 0 && v.to_string() == value)
        .ok_or_else(|| error(StatusCode::PRECONDITION_FAILED, "precondition_failed"))
}
fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
}

// ---- definitions: the stored schema with camelCase member names ----------

/// Members whose contents are the user's own (script parameters, a branch's
/// compared value) are passed through unchanged.
fn opaque(key: &str) -> bool {
    matches!(key, "params" | "value")
}
fn camel_key(key: &str) -> String {
    let mut out = String::with_capacity(key.len());
    let mut upper = false;
    for c in key.chars() {
        if c == '_' {
            upper = true;
        } else if upper {
            out.extend(c.to_uppercase());
            upper = false;
        } else {
            out.push(c);
        }
    }
    out
}
/// Stored JSON as sent on v1.
pub(super) fn camel(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (camel_key(k), if opaque(k) { v.clone() } else { camel(v) }))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(camel).collect()),
        other => other.clone(),
    }
}
/// A v1 definition in the stored schema. Snake-case member names are
/// refused, so each schema member has one spelling on v1.
fn snake(value: Value) -> Option<Value> {
    Some(match value {
        Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                if k.contains('_') {
                    return None;
                }
                let mut key = String::with_capacity(k.len() + 4);
                for c in k.chars() {
                    if c.is_ascii_uppercase() {
                        key.push('_');
                        key.push(c.to_ascii_lowercase());
                    } else {
                        key.push(c);
                    }
                }
                let v = if opaque(&key) { v } else { snake(v)? };
                out.insert(key, v);
            }
            Value::Object(out)
        }
        Value::Array(items) => {
            Value::Array(items.into_iter().map(snake).collect::<Option<Vec<_>>>()?)
        }
        other => other,
    })
}
fn definition(value: Value) -> Option<WorkflowDefinition> {
    serde_json::from_value(snake(value)?).ok()
}

fn automation_view(server: Uuid, value: &Workflow, detailed: bool) -> Value {
    let mut view = json!({
        "automationId": value.id,
        "name": value.name,
        "enabled": value.enabled,
        "executionPrincipalId": value.execution_principal.as_str(),
        "trigger": camel(&json!(value.definition.trigger)),
        "createdAtMs": value.created_at,
        "updatedAtMs": value.updated_at,
        "revision": value.revision,
        "links": {"self": format!("/v1/servers/{server}/automations/{}", value.id)},
    });
    if detailed {
        view["definition"] = camel(&json!(value.definition));
    }
    view
}
fn automation_reply(server: Uuid, status: StatusCode, value: &Workflow) -> Reply {
    let reply = with_header(
        native(status, automation_view(server, value, true)),
        http::header::ETAG,
        &format!("\"{}\"", value.revision),
    );
    if status == StatusCode::CREATED {
        with_header(
            reply,
            http::header::LOCATION,
            &format!("/v1/servers/{server}/automations/{}", value.id),
        )
    } else {
        reply
    }
}

// ---- runs as operations ----------------------------------------------------

pub(super) fn operation_link(server: Uuid, run: &str) -> String {
    format!("/v1/servers/{server}/operations/{OPERATION_PREFIX}{run}")
}
/// One run as an operation.
pub(super) fn operation(server: Uuid, run: &Run) -> Value {
    let state = match run.state.as_str() {
        "suspended" => "recovery_required",
        other => other,
    };
    json!({
        "operationId": format!("{OPERATION_PREFIX}{}", run.id),
        "kind": "automation",
        "state": state,
        "progressPercent": null,
        "cancelRequested": false,
        // A run stops at its step's timeout; it cannot be cancelled.
        "cancellable": false,
        "createdAtMs": run.started_at,
        "updatedAtMs": run.finished_at.unwrap_or(run.started_at),
        "finishedAtMs": run.finished_at,
        "actor": {"principalId": run.execution_principal.as_str()},
        "summary": {
            "automationId": run.workflow_id,
            "automationRevision": run.revision,
            "trigger": camel(&run.trigger),
            "currentStep": run.current_step,
            "attempt": run.attempt,
            "nextWakeAtMs": run.next_wake_at,
        },
        "outcome": run.outcome_code.as_deref().map(|code| json!({"code": code})),
        "recovery": (state == "recovery_required").then(|| json!({"choices": ["discard"]})),
        "links": {
            "self": operation_link(server, &run.id),
            "steps": format!("{}/steps", operation_link(server, &run.id)),
        },
    })
}
fn step_view(value: &RunStep) -> Value {
    json!({
        "index": value.index,
        "attempt": value.attempt,
        "state": value.state,
        "operationReference": value.operation_reference,
        "output": value.output,
        "errorCode": value.error_code,
        "startedAtMs": value.started_at,
        "finishedAtMs": value.finished_at,
    })
}
fn notification_view(value: &Notification) -> Value {
    json!({
        "id": value.id,
        "cursor": value.cursor,
        "createdAtMs": value.created_at,
        "severity": value.severity,
        "title": value.title,
        "body": value.body,
        "source": value.source,
        "read": value.read,
        "acknowledged": value.acknowledged,
    })
}

struct Call<'a> {
    host: &'a NetworkHost,
    subject: &'a Subject,
    request: &'a Request<'a>,
}

impl Call<'_> {
    fn server(&self) -> Uuid {
        self.request.server
    }
    fn key(&self, intent: &str) -> Result<String, Reply> {
        if self.request.idempotency_key.is_none() {
            return Err(error(StatusCode::BAD_REQUEST, "idempotency_key_required"));
        }
        super::key(
            self.request.idempotency_key,
            self.host.management().server_id(),
            self.subject.device.as_str(),
            intent,
        )
        .ok_or_else(|| error(StatusCode::BAD_REQUEST, "idempotency_key_required"))
    }
    /// A key for a change already bound to a revision: the same change sent
    /// again replays its answer instead of failing the precondition.
    fn derived_key(&self, intent: &str, id: &str, revision: i64) -> String {
        format!(
            "v1:{}",
            hash(&[
                intent,
                self.host.management().server_id(),
                id,
                &revision.to_string(),
                &hash(&[&String::from_utf8_lossy(self.request.body)]),
            ])
        )
    }
    fn reload(&self, status: StatusCode, id: &str) -> Reply {
        match self.host.automation().get_workflow(self.subject, id) {
            Ok(value) => automation_reply(self.server(), status, &value),
            Err(e) => control_problem(e, "automation_not_found", false),
        }
    }

    /// `GET automations?limit=&cursor=`, in id order.
    fn list(&self) -> Reply {
        let (mut limit, mut cursor) = (None, None);
        if let Some(query) = self.request.query {
            if query.is_empty() || query.len() > 512 {
                return invalid();
            }
            for field in query.split('&') {
                let Some((name, value)) = field.split_once('=') else {
                    return invalid();
                };
                let slot = match name {
                    "limit" => &mut limit,
                    "cursor" => &mut cursor,
                    _ => return invalid(),
                };
                if slot.is_some() {
                    return invalid();
                }
                *slot = Some(value);
            }
        }
        let limit = match limit {
            None => 50,
            Some(value) => match value
                .parse::<usize>()
                .ok()
                .filter(|v| (1..=100).contains(v) && v.to_string() == value)
            {
                Some(limit) => limit,
                None => return invalid(),
            },
        };
        let scope = format!("{}.v1-automations.", self.host.management().server_id());
        let after = match cursor {
            None => None,
            Some(value) => match value.strip_prefix(&scope).filter(|id| valid_id(id)) {
                Some(after) => Some(after),
                None => return invalid(),
            },
        };
        let mut rows = match self
            .host
            .automation()
            .list_workflows(self.subject, after, limit + 1)
        {
            Ok(rows) => rows,
            Err(e) => return control_problem(e, "automation_not_found", false),
        };
        let more = rows.len() > limit;
        rows.truncate(limit);
        let next = more
            .then(|| rows.last())
            .flatten()
            .map(|row| format!("{scope}{}", row.id));
        let items = rows
            .iter()
            .map(|row| automation_view(self.server(), row, false))
            .collect::<Vec<_>>();
        native(StatusCode::OK, json!({"items": items, "next": next}))
    }

    /// `POST automations` `{name, executionPrincipalId, definition, enabled}`.
    fn create(&self) -> Reply {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields, rename_all = "camelCase")]
        struct Body {
            name: String,
            execution_principal_id: String,
            definition: Value,
            #[serde(default)]
            enabled: bool,
        }
        let key = match self.key("/v1/servers/automations") {
            Ok(key) => key,
            Err(reply) => return reply,
        };
        let Some(body) = decode::<Body>(self.request.body) else {
            return invalid();
        };
        let Some(definition) = definition(body.definition) else {
            return invalid();
        };
        match self.host.automation().apply_idempotent(
            self.subject,
            &key,
            Mutation::Create {
                name: body.name,
                execution_principal: body.execution_principal_id,
                definition,
                enabled: body.enabled,
            },
        ) {
            Ok(MutationOutcome::Workflow { workflow_id, .. }) => {
                self.reload(StatusCode::CREATED, &workflow_id)
            }
            Ok(_) => error(StatusCode::SERVICE_UNAVAILABLE, "temporarily_unavailable"),
            Err(e) => mutation_problem(e, "automation_not_found", false),
        }
    }

    /// `GET automations/{id}`: the automation with its definition; the ETag
    /// is its revision.
    fn get(&self, id: &str) -> Reply {
        if !valid_id(id) {
            return error(StatusCode::NOT_FOUND, "automation_not_found");
        }
        self.reload(StatusCode::OK, id)
    }

    /// `PATCH automations/{id}` with `If-Match: "<revision>"`: any of
    /// `{name, executionPrincipalId, definition, enabled}`, in one change.
    fn patch(&self, id: &str) -> Reply {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields, rename_all = "camelCase")]
        struct Body {
            name: Option<String>,
            execution_principal_id: Option<String>,
            definition: Option<Value>,
            enabled: Option<bool>,
        }
        if !valid_id(id) {
            return error(StatusCode::NOT_FOUND, "automation_not_found");
        }
        let expected = match revision(self.request.if_match) {
            Ok(revision) => revision,
            Err(reply) => return reply,
        };
        let Some(body) = decode::<Body>(self.request.body) else {
            return invalid();
        };
        let definition = match body.definition.map(definition) {
            Some(None) => return invalid(),
            Some(Some(definition)) => Some(definition),
            None => None,
        };
        let key = self.derived_key("v1-automation-patch", id, expected);
        match self.host.automation().apply_idempotent(
            self.subject,
            &key,
            Mutation::Patch {
                id: id.into(),
                expected_revision: expected,
                name: body.name,
                execution_principal: body.execution_principal_id,
                definition,
                enabled: body.enabled,
            },
        ) {
            Ok(_) => self.reload(StatusCode::OK, id),
            Err(e) => mutation_problem(e, "automation_not_found", true),
        }
    }

    /// `DELETE automations/{id}` with `If-Match: "<revision>"`. Its runs'
    /// history stays in the operations collection.
    fn delete(&self, id: &str) -> Reply {
        if !valid_id(id) {
            return error(StatusCode::NOT_FOUND, "automation_not_found");
        }
        let expected = match revision(self.request.if_match) {
            Ok(revision) => revision,
            Err(reply) => return reply,
        };
        let key = self.derived_key("v1-automation-delete", id, expected);
        match self.host.automation().apply_idempotent(
            self.subject,
            &key,
            Mutation::Delete {
                id: id.into(),
                expected_revision: expected,
            },
        ) {
            Ok(_) => response(StatusCode::NO_CONTENT, Vec::new(), "application/json"),
            Err(e) => mutation_problem(e, "automation_not_found", true),
        }
    }

    /// `POST automations/{id}/run`: start a manual automation now. `202`
    /// with the run; `409 automation_run_skipped` while a run of it is
    /// still going.
    fn run(&self, id: &str) -> Reply {
        if !valid_id(id) {
            return error(StatusCode::NOT_FOUND, "automation_not_found");
        }
        if !self.request.body.is_empty() && decode::<Empty>(self.request.body).is_none() {
            return invalid();
        }
        let key = match self.key(&format!("/v1/servers/automations/{id}/run")) {
            Ok(key) => key,
            Err(reply) => return reply,
        };
        match self.host.automation().apply_idempotent(
            self.subject,
            &key,
            Mutation::RunManual { id: id.into() },
        ) {
            Ok(MutationOutcome::Run {
                run_id: Some(run), ..
            }) => match self.host.automation().get_run(self.subject, &run) {
                Ok(run) => with_header(
                    native(StatusCode::ACCEPTED, operation(self.server(), &run)),
                    http::header::LOCATION,
                    &operation_link(self.server(), &run.id),
                ),
                Err(e) => control_problem(e, "operation_not_found", false),
            },
            Ok(MutationOutcome::Run { run_id: None, .. }) => {
                error(StatusCode::CONFLICT, "automation_run_skipped")
            }
            Ok(_) => error(StatusCode::SERVICE_UNAVAILABLE, "temporarily_unavailable"),
            Err(e) => mutation_problem(e, "automation_not_found", false),
        }
    }

    /// `GET notifications?unread=&cursor=&limit=`: the inbox after a cursor,
    /// oldest first. `next` continues a full page; `resume` is where to ask
    /// for newer entries later. Items' numeric `cursor` is what
    /// `notifications/read` takes.
    fn notifications(&self) -> Reply {
        let (mut unread, mut limit, mut cursor) = (None, None, None);
        if let Some(query) = self.request.query {
            if query.is_empty() || query.len() > 512 {
                return invalid();
            }
            for field in query.split('&') {
                let Some((name, value)) = field.split_once('=') else {
                    return invalid();
                };
                let slot = match name {
                    "unread" => &mut unread,
                    "limit" => &mut limit,
                    "cursor" => &mut cursor,
                    _ => return invalid(),
                };
                if slot.is_some() {
                    return invalid();
                }
                *slot = Some(value);
            }
        }
        let unread = match unread {
            None | Some("false") => false,
            Some("true") => true,
            Some(_) => return invalid(),
        };
        let limit = match limit {
            None => 50,
            Some(value) => match value
                .parse::<usize>()
                .ok()
                .filter(|v| (1..=100).contains(v) && v.to_string() == value)
            {
                Some(limit) => limit,
                None => return invalid(),
            },
        };
        let scope = format!("{}.v1-notifications.", self.host.management().server_id());
        let after = match cursor {
            None => 0,
            Some(value) => match value
                .strip_prefix(&scope)
                .filter(|v| !v.is_empty() && v.len() <= 18 && v.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|v| v.parse::<i64>().ok())
            {
                Some(after) => after,
                None => return invalid(),
            },
        };
        match self
            .host
            .automation()
            .notifications_v1(self.subject, after, limit, unread)
        {
            Ok((page, unread_count)) => native(
                StatusCode::OK,
                json!({
                    "items": page.notifications.iter().map(notification_view).collect::<Vec<_>>(),
                    "next": (page.notifications.len() == limit)
                        .then(|| format!("{scope}{}", page.next_cursor)),
                    "resume": format!("{scope}{}", page.next_cursor),
                    "unreadCount": unread_count,
                    // Entries before this were removed by retention.
                    "oldestCursor": page.oldest_cursor,
                }),
            ),
            Err(e) => control_problem(e, "notification_not_found", false),
        }
    }

    /// `POST notifications/read` `{upTo}`: everything up to and including
    /// that cursor is read for the caller (on all their devices). Sending it
    /// again changes nothing.
    fn read(&self) -> Reply {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields, rename_all = "camelCase")]
        struct Body {
            up_to: i64,
        }
        let Some(body) = decode::<Body>(self.request.body) else {
            return invalid();
        };
        match self
            .host
            .automation()
            .mark_read_up_to(self.subject, body.up_to)
        {
            Ok(unread) => native(
                StatusCode::OK,
                json!({"upTo": body.up_to, "unreadCount": unread}),
            ),
            Err(e) => control_problem(e, "notification_not_found", false),
        }
    }

    /// `GET notifications/settings`: how external alerts are being
    /// delivered. Sinks are configured on the Host itself, so this has no
    /// `PATCH`.
    fn settings(&self) -> Reply {
        match self
            .host
            .automation()
            .external_delivery_status(self.subject)
        {
            Ok(sinks) => native(
                StatusCode::OK,
                json!({
                    "configurable": false,
                    "delivery": sinks.iter().map(|s| json!({
                        "sinkId": s.sink_id,
                        "state": s.state,
                        "cursor": s.cursor,
                        "pendingCursor": s.pending_cursor,
                        "attempts": s.attempts,
                        "nextAttemptAtMs": s.next_attempt_at_ms,
                        "delivered": s.delivered,
                        "failed": s.failed,
                        "retentionGap": s.retention_gap,
                    })).collect::<Vec<_>>(),
                }),
            ),
            Err(e) => control_problem(e, "notification_not_found", false),
        }
    }
}

// ---- the operations collection ------------------------------------------

/// v1 operation states and the stored run states they stand for.
fn stored_states(state: &str) -> Option<&'static [&'static str]> {
    Some(match state {
        "active" => &["queued", "running", "suspended"],
        "finished" => &["succeeded", "failed", "cancelled"],
        "queued" => &["queued"],
        "running" => &["running"],
        "recovery_required" => &["suspended"],
        "succeeded" => &["succeeded"],
        "failed" => &["failed"],
        "cancelled" => &["cancelled"],
        _ if vesta_control::operations::valid_activity_state(state) => &[],
        _ => return None,
    })
}
pub(super) fn is_kind(kind: &str) -> bool {
    kind == "automation"
}

/// `GET operations?kind=automation[&workflow=…]`: runs in start order, with
/// the journal's filters. `actor=me` means runs that act as the caller.
/// Needs `automation.view`.
pub(super) fn list_operations(host: &NetworkHost, server: Uuid, query: &str) -> Reply {
    let Some(query) = super::content_v1::list_query(query, true) else {
        return invalid();
    };
    if !is_kind(query.kind) || query.workflow.is_some_and(|id| !valid_id(id)) {
        return invalid();
    }
    let states = match query.state {
        None => &[
            "queued",
            "running",
            "suspended",
            "succeeded",
            "failed",
            "cancelled",
        ][..],
        Some(state) => match stored_states(state) {
            Some(states) => states,
            None => return invalid(),
        },
    };
    let subject = match host.management().authenticate(TRUSTED) {
        Ok(subject) => subject,
        Err(e) => return management_error(e),
    };
    let scope = format!(
        "{}.v1-automation-ops{}.",
        host.management().server_id(),
        if query.newest { "-n" } else { "" }
    );
    let after = match query.cursor {
        None => None,
        Some(cursor) => match cursor
            .strip_prefix(&scope)
            .and_then(|rest| rest.split_once('.'))
            .and_then(|(time, id)| Some((time.parse::<i64>().ok()?, id)))
            .filter(|(_, id)| valid_id(id))
        {
            Some(after) => Some(after),
            None => return invalid(),
        },
    };
    if states.is_empty() {
        return match host
            .management()
            .authorize(TRUSTED, Capability::AutomationView, None)
        {
            Ok(_) => native(StatusCode::OK, json!({"items": [], "next": null})),
            Err(e) => management_error(e),
        };
    }
    let mut rows = match host.automation().runs_page_v1(
        &subject,
        RunFilter {
            workflow_id: query.workflow,
            states,
            principal: query.actor_me.then_some(subject.principal.as_str()),
            newest: query.newest,
            after,
            limit: query.limit + 1,
        },
    ) {
        Ok(rows) => rows,
        Err(e) => return control_problem(e, "operation_not_found", false),
    };
    let more = rows.len() > query.limit;
    rows.truncate(query.limit);
    let next = more
        .then(|| rows.last())
        .flatten()
        .map(|row| format!("{scope}{}.{}", row.started_at, row.id));
    let items = rows
        .iter()
        .map(|row| operation(server, row))
        .collect::<Vec<_>>();
    native(StatusCode::OK, json!({"items": items, "next": next}))
}

/// A run's id in the operations collection (`automation-<runId>`).
pub(super) fn owns(id: &str) -> Option<&str> {
    id.strip_prefix(OPERATION_PREFIX)
        .filter(|run| valid_id(run))
}
fn with_run(host: &NetworkHost, id: &str, then: impl FnOnce(&Subject, Run) -> Reply) -> Reply {
    let subject = match host.management().authenticate(TRUSTED) {
        Ok(subject) => subject,
        Err(e) => return management_error(e),
    };
    match host.automation().get_run(&subject, id) {
        Ok(run) => then(&subject, run),
        Err(e) => control_problem(e, "operation_not_found", false),
    }
}
/// `GET operations/automation-<runId>`: the run with the definition it ran
/// (`details.definition`, as of `summary.automationRevision`).
pub(super) fn get_operation(host: &NetworkHost, server: Uuid, id: &str) -> Reply {
    with_run(host, id, |_, run| {
        let mut view = operation(server, &run);
        view["details"] = json!({"definition": camel(&json!(run.definition))});
        native(StatusCode::OK, view)
    })
}
/// `POST operations/automation-<runId>/cancel`: a run cannot be stopped
/// part-way (`409`); once it has finished there is nothing to stop (`200`).
pub(super) fn cancel_operation(host: &NetworkHost, server: Uuid, id: &str) -> Reply {
    with_run(host, id, |_, run| {
        if run.finished_at.is_some()
            || matches!(run.state.as_str(), "succeeded" | "failed" | "cancelled")
        {
            native(StatusCode::OK, operation(server, &run))
        } else {
            error(StatusCode::CONFLICT, "operation_not_cancellable")
        }
    })
}
/// `POST operations/automation-<runId>/resolve` `{"choice":"discard"}`: a
/// suspended run is dropped. Discarding again answers the same.
pub(super) fn resolve_operation(host: &NetworkHost, server: Uuid, id: &str, body: &[u8]) -> Reply {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Body {
        choice: String,
    }
    let Some(body) = decode::<Body>(body) else {
        return invalid();
    };
    if body.choice != "discard" {
        return error(StatusCode::CONFLICT, "recovery_choice_unavailable");
    }
    with_run(host, id, |subject, run| {
        let key = format!(
            "v1:{}",
            hash(&[
                "v1-automation-discard",
                host.management().server_id(),
                &run.id
            ])
        );
        match host.automation().apply_idempotent(
            subject,
            &key,
            Mutation::Discard { id: run.id.clone() },
        ) {
            Ok(_) => get_operation(host, server, &run.id),
            Err(MutationError::Control(ControlError::Rejected {
                code: IdentityErrorCode::Conflict,
                ..
            })) => error(StatusCode::CONFLICT, "operation_not_recoverable"),
            Err(e) => mutation_problem(e, "operation_not_found", false),
        }
    })
}
/// `GET operations/automation-<runId>/steps?cursor=&limit=`: the run's step
/// attempts in order.
pub(super) fn steps(host: &NetworkHost, id: &str, query: Option<&str>) -> Reply {
    let (mut limit, mut cursor) = (None, None);
    if let Some(query) = query {
        if query.is_empty() || query.len() > 512 {
            return invalid();
        }
        for field in query.split('&') {
            let Some((name, value)) = field.split_once('=') else {
                return invalid();
            };
            let slot = match name {
                "limit" => &mut limit,
                "cursor" => &mut cursor,
                _ => return invalid(),
            };
            if slot.is_some() {
                return invalid();
            }
            *slot = Some(value);
        }
    }
    let limit = match limit {
        None => 50,
        Some(value) => match value
            .parse::<usize>()
            .ok()
            .filter(|v| (1..=100).contains(v) && v.to_string() == value)
        {
            Some(limit) => limit,
            None => return invalid(),
        },
    };
    let scope = format!("{}.v1-steps.{id}.", host.management().server_id());
    let after = match cursor {
        None => None,
        Some(value) => match value
            .strip_prefix(&scope)
            .filter(|v| !v.is_empty() && v.len() <= 5 && v.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|v| v.parse::<u16>().ok())
        {
            Some(after) => Some(after),
            None => return invalid(),
        },
    };
    let subject = match host.management().authenticate(TRUSTED) {
        Ok(subject) => subject,
        Err(e) => return management_error(e),
    };
    let mut rows = match host.automation().list_steps(&subject, id, after, limit + 1) {
        Ok(rows) => rows,
        Err(e) => return control_problem(e, "operation_not_found", false),
    };
    let more = rows.len() > limit;
    rows.truncate(limit);
    let next = more
        .then(|| rows.last())
        .flatten()
        .map(|row| format!("{scope}{}", row.index * 6 + usize::from(row.attempt)));
    native(
        StatusCode::OK,
        json!({"items": rows.iter().map(step_view).collect::<Vec<_>>(), "next": next}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn definitions_round_trip_with_camel_case_names_only() {
        let stored = json!({
            "trigger": {"kind": "cron", "expr": "0 4 * * *", "utc_offset_minutes": 60},
            "missed_policy": {"kind": "skip_and_notify"},
            "steps": [{
                "id": "a",
                "action": {"kind": "script_preset", "preset": "p", "params": {"keep_me": "x"}},
                "timeout_secs": 30,
                "retries": {"max_retries": 1, "backoff_secs": 5},
                "on_success": {"kind": "if_output_equals", "key": "k", "value": {"raw_key": 1}, "then_step": "a", "otherwise": null},
                "on_failure": {"kind": "goto", "step_id": "a"},
            }],
        });
        let wire = camel(&stored);
        assert_eq!(wire["trigger"]["utcOffsetMinutes"], 60);
        assert_eq!(wire["missedPolicy"]["kind"], "skip_and_notify");
        assert_eq!(wire["steps"][0]["timeoutSecs"], 30);
        assert_eq!(wire["steps"][0]["retries"]["maxRetries"], 1);
        assert_eq!(wire["steps"][0]["onFailure"]["stepId"], "a");
        assert_eq!(wire["steps"][0]["onSuccess"]["thenStep"], "a");
        // The user's own keys are untouched both ways.
        assert_eq!(wire["steps"][0]["action"]["params"]["keep_me"], "x");
        assert_eq!(wire["steps"][0]["onSuccess"]["value"]["raw_key"], 1);
        assert_eq!(snake(wire.clone()), Some(stored.clone()));
        assert!(definition(wire).is_some());
        // Stored spellings are refused on v1.
        assert_eq!(snake(stored), None);
    }

    #[test]
    fn suspended_runs_need_recovery_and_states_filter_strictly() {
        assert_eq!(stored_states("recovery_required"), Some(&["suspended"][..]));
        assert_eq!(stored_states("validating"), Some(&[][..]));
        assert_eq!(stored_states("bogus"), None);
        assert!(owns("automation-0f0e").is_some());
        assert!(owns("automation-").is_none());
        assert!(owns("automation-a/b").is_none());
        assert!(owns("backup-x").is_none());
    }
}
