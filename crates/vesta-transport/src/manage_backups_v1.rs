//! Native v1 backups of one server, under `/v1/servers/{id}/backups`.
//!
//! Backups are the restore points and safety snapshots in the repository.
//! Long work (run, verify, restore) answers `202` with an operation in the
//! server's operations collection; backup jobs appear there as
//! `backup-<jobId>`. Success bodies are bare camelCase JSON; refusals use
//! management codes and the Host turns them into problem details.
#![allow(
    clippy::result_large_err,
    reason = "early error replies are returned directly as HTTP responses"
)]
use super::automation::{backup_failure, backup_job, profile, restore_path, safe_backup_code};
use super::*;
use sha2::{Digest, Sha256};
use uuid::Uuid;
use vesta_control::{
    backups::{BackupError, Backups, Job, JobKind, JobState, LimitsDocument, PolicyDocument},
    identity::Subject,
};

/// The credential a Host-authorized worker accepts for its own subject.
const TRUSTED: &str = "trusted-worker";
const MAX_JSON_BYTES: usize = 70 * 1024;
/// Backup operations carry this prefix in the operations collection.
pub(super) const OPERATION_PREFIX: &str = "backup-";

pub(crate) struct Request<'a> {
    pub server: Uuid,
    pub method: &'a Method,
    /// The path after `/v1/servers/{id}/`.
    pub path: &'a str,
    pub query: Option<&'a str>,
    pub idempotency_key: Option<&'a str>,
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
    let call = Call {
        host,
        subject: &subject,
        request: &request,
    };
    let segments = request.path.split('/').collect::<Vec<_>>();
    let mut reply = match (request.method, segments.as_slice()) {
        (&Method::GET, ["backups"]) => call.list(),
        (&Method::POST, ["backups"]) => call.run(),
        (&Method::GET, ["backups", "settings"]) => call.settings(),
        (&Method::PATCH, ["backups", "settings"]) => call.patch_settings(),
        (&Method::DELETE, ["backups", "settings"]) => call.reset_settings(),
        (&Method::GET, ["backups", "storage"]) => call.storage(),
        (&Method::GET | &Method::POST, ["backups", "export"]) => call.export(),
        (&Method::GET, ["backups", id]) => call.get(id),
        (&Method::GET, ["backups", id, "metadata"]) => call.get_metadata(id),
        (&Method::PATCH, ["backups", id, "metadata"]) => call.patch_metadata(id),
        (&Method::DELETE, ["backups", id]) => call.delete(id),
        (&Method::POST, ["backups", id, "verify"]) => call.verify(id),
        (&Method::POST, ["backups", id, "restore"]) => call.restore(id),
        _ => invalid(),
    };
    reply.headers_mut().remove("x-vesta-api-version");
    reply.headers_mut().remove("x-vesta-request-id");
    reply
}

struct Call<'a> {
    host: &'a NetworkHost,
    subject: &'a Subject,
    request: &'a Request<'a>,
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
fn problem(e: BackupError) -> Reply {
    match e {
        BackupError::UnknownSnapshot => error(StatusCode::NOT_FOUND, "backup_not_found"),
        BackupError::UnknownJob => error(StatusCode::NOT_FOUND, "operation_not_found"),
        BackupError::Disabled => error(StatusCode::CONFLICT, "backups_not_configured"),
        BackupError::UnknownProfile => error(StatusCode::CONFLICT, "backup_profile_unknown"),
        BackupError::Forbidden => error(StatusCode::FORBIDDEN, "management_forbidden"),
        BackupError::IdempotencyConflict => error(StatusCode::CONFLICT, "idempotency_conflict"),
        BackupError::PolicyConflict => {
            error(StatusCode::PRECONDITION_FAILED, "precondition_failed")
        }
        BackupError::GameRunning => error(StatusCode::CONFLICT, "game_running"),
        other => backup_failure(other),
    }
}

/// Object keys `snake_case` to `camelCase`, at every depth.
pub(crate) fn camel(value: Value) -> Value {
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
        Value::Array(items) => Value::Array(items.into_iter().map(camel).collect()),
        other => other,
    }
}
/// Object keys `camelCase` to `snake_case`, at every depth. Keys that already
/// hold `_` are refused, so each wire name has exactly one spelling.
pub(super) fn snake(value: Value) -> Option<Value> {
    Some(match value {
        Value::Object(fields) => {
            let mut out = serde_json::Map::new();
            for (key, value) in fields {
                if key.contains('_') {
                    return None;
                }
                let mut name = String::with_capacity(key.len() + 4);
                for c in key.chars() {
                    if c.is_ascii_uppercase() {
                        name.push('_');
                        name.push(c.to_ascii_lowercase());
                    } else {
                        name.push(c);
                    }
                }
                out.insert(name, snake(value)?);
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.into_iter().map(snake).collect::<Option<_>>()?),
        other => other,
    })
}

pub(super) fn operation_link(server: Uuid, job: &str) -> String {
    format!("/v1/servers/{server}/operations/{OPERATION_PREFIX}{job}")
}
fn operation_kind(job: &Job) -> &'static str {
    match job.kind.as_str() {
        "backup" => "backup.create",
        "verify" => "backup.verify",
        "restore" => "backup.restoreAsNew",
        "restore_in_place" => "backup.restoreInPlace",
        _ => "other",
    }
}
/// v1 operation kinds and the stored kinds they stand for.
pub(super) fn stored_kinds(kind: &str) -> Option<&'static [&'static str]> {
    Some(match kind {
        "backup" => &["backup", "verify", "restore", "restore_in_place"],
        "backup.create" => &["backup"],
        "backup.verify" => &["verify"],
        "backup.restoreAsNew" => &["restore"],
        "backup.restoreInPlace" => &["restore_in_place"],
        _ => return None,
    })
}
/// v1 operation states and the stored job states they stand for.
pub(super) fn stored_states(state: &str) -> Option<&'static [&'static str]> {
    Some(match state {
        "active" => &[
            "awaiting_confirmation",
            "queued",
            "running",
            "recovery_required",
        ],
        "finished" => &["succeeded", "failed", "uncertain"],
        "queued" => &["awaiting_confirmation", "queued"],
        "running" => &["running"],
        "succeeded" => &["succeeded"],
        "failed" => &["failed", "uncertain"],
        "recovery_required" => &["recovery_required"],
        _ => return None,
    })
}

/// One backup job as an operation. Results use the old closed projections,
/// so no host path or unrelated engine fact reaches the wire beyond them.
pub(super) fn operation(host: &NetworkHost, server: Uuid, job: &Job) -> Value {
    let legacy = backup_job(host, TRUSTED, job);
    let state = match job.state {
        JobState::AwaitingConfirmation => "queued",
        JobState::Queued => "queued",
        JobState::Running => "running",
        JobState::Succeeded => "succeeded",
        JobState::Failed | JobState::Uncertain => "failed",
        JobState::RecoveryRequired => "recovery_required",
    };
    let result = match legacy.get("result") {
        Some(Value::Object(fields)) if !fields.is_empty() => {
            let mut fields = fields.clone();
            // The point names: `backupId` for the snapshot a job made or read.
            if let Some(id) = fields.remove("snapshot_id") {
                fields.insert("backup_id".into(), id);
            }
            fields.remove("mode");
            camel(Value::Object(fields))
        }
        _ => Value::Null,
    };
    let recovery = (job.state == JobState::RecoveryRequired).then(|| {
        let safety = job
            .result
            .as_ref()
            .and_then(|r| r["safety_snapshot_id"].as_str())
            .filter(|id| vesta_control::backups::engine::valid_snapshot_id(id));
        let mut choices = vec!["keepCurrent"];
        if safety.is_some() {
            choices.push("restoreSafetySnapshot");
        }
        json!({"choices": choices, "safetySnapshotId": safety})
    });
    let updated = [Some(job.created_at), job.started_at, job.finished_at]
        .into_iter()
        .flatten()
        .max();
    json!({
        "operationId": format!("{OPERATION_PREFIX}{}", job.id),
        "kind": operation_kind(job),
        "state": state,
        "progressPercent": null,
        "cancelRequested": false,
        "cancellable": false,
        "createdAtMs": job.created_at,
        "startedAtMs": job.started_at,
        "updatedAtMs": updated,
        "finishedAtMs": job.finished_at,
        "actor": {"principalId": job.requested_by},
        "summary": {
            "profile": job.profile,
            "backupId": job.target_snapshot.clone().or_else(|| job.snapshot_id.clone()),
        },
        "outcome": job.error_code.as_deref().map(|code| json!({"code": safe_backup_code(code)})),
        "result": result,
        "recovery": recovery,
        "links": {"self": operation_link(server, &job.id)},
    })
}
fn accepted(host: &NetworkHost, server: Uuid, backups: &Backups, id: &str) -> Reply {
    let link = operation_link(server, id);
    let mut reply = match backups.job(id) {
        Ok(Some(job)) => native(StatusCode::ACCEPTED, operation(host, server, &job)),
        // Admitted; a failed read must not suggest submitting again.
        _ => native(
            StatusCode::ACCEPTED,
            json!({"operationId": format!("{OPERATION_PREFIX}{id}"), "links": {"self": link}}),
        ),
    };
    if let Ok(value) = http::HeaderValue::from_str(&link) {
        reply.headers_mut().insert(http::header::LOCATION, value);
    }
    reply
}

/// The caller's `Idempotency-Key`, scoped to this server, the caller and the
/// intent, in the backup service's form (principal prefix, under 200 bytes).
pub(super) fn backup_key(
    host: &NetworkHost,
    subject: &Subject,
    key: Option<&str>,
    intent: &str,
) -> Result<String, Reply> {
    let Some(key) = key else {
        return Err(error(StatusCode::BAD_REQUEST, "idempotency_key_required"));
    };
    if !(16..=128).contains(&key.len()) || !key.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(invalid());
    }
    let mut digest = Sha256::new();
    for part in [
        host.management().server_id(),
        subject.principal.as_str(),
        subject.device.as_str(),
        "v1-backups",
        intent,
        key,
    ] {
        digest.update((part.len() as u64).to_be_bytes());
        digest.update(part.as_bytes());
    }
    Ok(format!(
        "{}:v1:{:x}",
        subject.principal.as_str(),
        digest.finalize()
    ))
}

/// One backup point, as listed.
fn point(value: &vesta_control::backups::engine::BackupPoint, head: bool, pinned: bool) -> Value {
    json!({
        "backupId": value.id,
        "time": value.time,
        "profile": value.profile,
        "kind": if value.safety { "safety" } else { "restorePoint" },
        "parentId": value.parent_id,
        "label": value.label,
        "kept": value.kept,
        "pinned": pinned,
        "head": head,
    })
}

fn metadata(value: &vesta_control::backups::engine::BackupPoint) -> Reply {
    let mut reply = response(StatusCode::OK, value.metadata_bytes(), "application/json");
    reply.headers_mut().insert(
        http::header::ETAG,
        http::HeaderValue::from_str(&format!("\"{}\"", value.metadata_revision()))
            .expect("hex metadata ETag"),
    );
    reply
}

impl Call<'_> {
    fn authorize(&self, capability: Capability) -> Result<(), Reply> {
        self.host
            .management()
            .authorize(TRUSTED, capability, None)
            .map(|_| ())
            .map_err(management_error)
    }
    fn backups(&self) -> Result<&Backups, Reply> {
        match self.host.backups() {
            Some(backups) if !backups.policy().profiles.is_empty() => Ok(backups),
            _ => Err(problem(BackupError::Disabled)),
        }
    }
    fn plain(&self) -> bool {
        self.request.query.is_none() && self.request.if_match.is_none()
    }
    fn json<T: serde::de::DeserializeOwned>(&self) -> Result<T, Reply> {
        decode(self.request.body).ok_or_else(invalid)
    }
    fn empty_body(&self) -> bool {
        self.request.body.is_empty() || decode::<Empty>(self.request.body).is_some()
    }
    /// The point with this id, from the repository's history.
    fn find(
        &self,
        backups: &Backups,
        id: &str,
    ) -> Result<vesta_control::backups::engine::BackupPoint, Reply> {
        if !vesta_control::backups::engine::valid_snapshot_id(id) {
            return Err(problem(BackupError::UnknownSnapshot));
        }
        backups
            .history()
            .map_err(problem)?
            .points
            .into_iter()
            .find(|p| p.id == id)
            .ok_or_else(|| problem(BackupError::UnknownSnapshot))
    }

    /// `GET backups?kind=restorePoint|safety&cursor=&limit=`: newest first.
    fn list(&self) -> Reply {
        if self.request.if_match.is_some() || !self.request.body.is_empty() {
            return invalid();
        }
        let Some(params) = super::files::query(self.request.query, &["kind", "cursor", "limit"])
        else {
            return invalid();
        };
        let safety = match params.get("kind").map(String::as_str) {
            None => None,
            Some("restorePoint") => Some(false),
            Some("safety") => Some(true),
            Some(_) => return invalid(),
        };
        let limit = match params.get("limit") {
            Some(s) => super::files::decimal(s).and_then(|n| usize::try_from(n).ok()),
            None => Some(50),
        };
        let Some(limit @ 1..=200) = limit else {
            return invalid();
        };
        if let Err(reply) = self.authorize(Capability::BackupsView) {
            return reply;
        }
        let server_key = self.host.management().server_id();
        let scope = format!("{server_key}.v1-backups.");
        let after = match params.get("cursor") {
            None => None,
            Some(cursor) => match cursor
                .strip_prefix(&scope)
                .filter(|id| vesta_control::backups::engine::valid_snapshot_id(id))
            {
                Some(id) => Some(id.to_owned()),
                None => return invalid(),
            },
        };
        let backups = match self.host.backups() {
            Some(backups) if !backups.policy().profiles.is_empty() => backups,
            // Not set up: an empty collection the client can offer to set up.
            _ => {
                return native(
                    StatusCode::OK,
                    json!({"items":[],"next":null,"configured":false,"recoveryRequired":false}),
                );
            }
        };
        let history = match backups.history() {
            Ok(history) => history,
            Err(e) => return problem(e),
        };
        let pinned = match backups.pinned_safety_snapshots() {
            Ok(pinned) => pinned,
            Err(e) => return problem(e),
        };
        let mut points = history
            .points
            .into_iter()
            .filter(|p| safety.is_none_or(|s| s == p.safety))
            .collect::<Vec<_>>();
        points.sort_by(|a, b| b.time.cmp(&a.time).then_with(|| b.id.cmp(&a.id)));
        let start = match &after {
            None => 0,
            Some(id) => match points.iter().position(|p| p.id == *id) {
                Some(at) => at + 1,
                None => return error(StatusCode::CONFLICT, "cursor_stale"),
            },
        };
        let page = points.iter().skip(start).take(limit).collect::<Vec<_>>();
        let next = (start + page.len() < points.len())
            .then(|| page.last().map(|p| format!("{scope}{}", p.id)))
            .flatten();
        let items = page
            .iter()
            .map(|p| {
                point(
                    p,
                    history.head.as_deref() == Some(p.id.as_str()),
                    pinned.contains(&p.id),
                )
            })
            .collect::<Vec<_>>();
        native(
            StatusCode::OK,
            json!({
                "items": items,
                "next": next,
                "configured": true,
                "recoveryRequired": backups.recovery_required(),
            }),
        )
    }

    /// `GET backups/{id}`.
    fn get(&self, id: &str) -> Reply {
        if !self.plain() || !self.request.body.is_empty() {
            return invalid();
        }
        if let Err(reply) = self.authorize(Capability::BackupsView) {
            return reply;
        }
        let backups = match self.backups() {
            Ok(backups) => backups,
            Err(_) => return problem(BackupError::UnknownSnapshot),
        };
        let found = match self.find(backups, id) {
            Ok(found) => found,
            Err(reply) => return reply,
        };
        let head = backups.history().ok().and_then(|h| h.head);
        let pinned = backups
            .pinned_safety_snapshots()
            .is_ok_and(|p| p.contains(&found.id));
        native(
            StatusCode::OK,
            point(&found, head.as_deref() == Some(id), pinned),
        )
    }

    fn get_metadata(&self, id: &str) -> Reply {
        if !self.plain() || !self.request.body.is_empty() {
            return invalid();
        }
        if let Err(reply) = self.authorize(Capability::BackupsView) {
            return reply;
        }
        match self.backups().and_then(|backups| self.find(backups, id)) {
            Ok(value) => metadata(&value),
            Err(reply) => reply,
        }
    }

    fn patch_metadata(&self, id: &str) -> Reply {
        if self.request.query.is_some() {
            return invalid();
        }
        if !vesta_control::backups::engine::valid_snapshot_id(id) {
            return problem(BackupError::UnknownSnapshot);
        }
        if let Err(reply) = self.authorize(Capability::BackupsRestore) {
            return reply;
        }
        let Some(tag) = self.request.if_match else {
            return error(StatusCode::PRECONDITION_REQUIRED, "precondition_required");
        };
        let Some(expected) = tag
            .strip_prefix('"')
            .and_then(|tag| tag.strip_suffix('"'))
            .filter(|tag| super::files::hash(tag))
        else {
            return problem(BackupError::PointConflict);
        };
        let update = match self.json::<vesta_control::backups::engine::PointUpdate>() {
            Ok(update) if update.label.is_some() || update.kept.is_some() => update,
            Ok(_) => return invalid(),
            Err(reply) => return reply,
        };
        let backups = match self.backups() {
            Ok(backups) => backups,
            Err(reply) => return reply,
        };
        let mut hash = Sha256::new();
        hash.update(expected);
        hash.update(self.request.body);
        let fallback = format!("metadata:{:x}", hash.finalize());
        let key = match backup_key(
            self.host,
            self.subject,
            self.request.idempotency_key.or(Some(&fallback)),
            &format!("metadata:{id}"),
        ) {
            Ok(key) => key,
            Err(reply) => return reply,
        };
        match backups.point_update_checked(self.subject, id, &update, &key, expected) {
            Ok(value) => metadata(&value),
            Err(error) => problem(error),
        }
    }

    /// `DELETE backups/{id}`: irreversible. A backup id names immutable
    /// contents, so it is its own precondition; no `If-Match` is needed.
    fn delete(&self, id: &str) -> Reply {
        if !self.plain() || !self.empty_body() {
            return invalid();
        }
        if let Err(reply) = self.authorize(Capability::BackupsConfigure) {
            return reply;
        }
        let backups = match self.backups() {
            Ok(backups) => backups,
            Err(_) => return problem(BackupError::UnknownSnapshot),
        };
        match backups.delete_point(self.subject, id) {
            Ok(()) => response(StatusCode::NO_CONTENT, Vec::new(), "application/json"),
            Err(e) => problem(e),
        }
    }

    /// `POST backups` `{profile?}`: back up now. The profile may be left out
    /// when the server has exactly one.
    fn run(&self) -> Reply {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Run {
            #[serde(default)]
            profile: Option<String>,
        }
        if !self.plain() {
            return invalid();
        }
        let input = match self.json::<Run>() {
            Ok(input) => input,
            Err(reply) => return reply,
        };
        if let Err(reply) = self.authorize(Capability::BackupsCreate) {
            return reply;
        }
        let key = match backup_key(self.host, self.subject, self.request.idempotency_key, "run") {
            Ok(key) => key,
            Err(reply) => return reply,
        };
        let backups = match self.backups() {
            Ok(backups) => backups,
            Err(reply) => return reply,
        };
        let name = match input.profile {
            Some(name) if profile(&name) => name,
            Some(_) => return invalid(),
            None => match backups.policy().profiles.as_slice() {
                [only] => only.name.clone(),
                _ => return error(StatusCode::BAD_REQUEST, "backup_profile_required"),
            },
        };
        match backups.submit(self.subject, &name, JobKind::Backup, Some(&key)) {
            Ok(id) => accepted(self.host, self.request.server, backups, &id),
            Err(e) => problem(e),
        }
    }

    /// `POST backups/{id}/verify`: check that backup's data is all present.
    fn verify(&self, id: &str) -> Reply {
        if !self.plain() || !self.empty_body() {
            return invalid();
        }
        if let Err(reply) = self.authorize(Capability::BackupsVerify) {
            return reply;
        }
        let key = match backup_key(
            self.host,
            self.subject,
            self.request.idempotency_key,
            &format!("verify:{id}"),
        ) {
            Ok(key) => key,
            Err(reply) => return reply,
        };
        let backups = match self.backups() {
            Ok(backups) => backups,
            Err(reply) => return reply,
        };
        let found = match self.find(backups, id) {
            Ok(found) => found,
            Err(reply) => return reply,
        };
        let Some(name) = found.profile.filter(|name| profile(name)) else {
            return problem(BackupError::UnknownProfile);
        };
        match backups.submit(
            self.subject,
            &name,
            JobKind::VerifySnapshot { snapshot: found.id },
            Some(&key),
        ) {
            Ok(job) => accepted(self.host, self.request.server, backups, &job),
            Err(e) => problem(e),
        }
    }

    /// `POST backups/{id}/restore` `{mode: "inPlace"|"asNew", paths?}`.
    ///
    /// `inPlace` is one request: the game must be stopped (`409 game_running`),
    /// a safety snapshot is taken first, and the operation result names it as
    /// `safetySnapshotId` so the client can offer Undo by restoring it.
    fn restore(&self, id: &str) -> Reply {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        enum Mode {
            InPlace,
            AsNew,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Restore {
            mode: Mode,
            #[serde(default)]
            paths: Vec<String>,
        }
        if !self.plain() {
            return invalid();
        }
        let input = match self.json::<Restore>() {
            Ok(input) => input,
            Err(reply) => return reply,
        };
        if input.paths.len() > 64 || !input.paths.iter().all(|p| restore_path(p)) {
            return invalid();
        }
        if let Err(reply) = self.authorize(Capability::BackupsRestore) {
            return reply;
        }
        let key = match backup_key(
            self.host,
            self.subject,
            self.request.idempotency_key,
            &format!("restore:{id}"),
        ) {
            Ok(key) => key,
            Err(reply) => return reply,
        };
        let backups = match self.backups() {
            Ok(backups) => backups,
            Err(reply) => return reply,
        };
        let found = match self.find(backups, id) {
            Ok(found) => found,
            Err(reply) => return reply,
        };
        let Some(name) = found.profile.filter(|name| profile(name)) else {
            return problem(BackupError::UnknownProfile);
        };
        let kind = match input.mode {
            Mode::InPlace => JobKind::RestoreInPlace {
                snapshot: found.id,
                paths: input.paths,
            },
            Mode::AsNew => JobKind::Restore {
                snapshot: found.id,
                paths: input.paths,
            },
        };
        let as_new = matches!(kind, JobKind::Restore { .. });
        match backups.submit(self.subject, &name, kind, Some(&key)) {
            Ok(job) => accepted(self.host, self.request.server, backups, &job),
            Err(BackupError::Disabled) if as_new => {
                error(StatusCode::CONFLICT, "backup_restore_target_unavailable")
            }
            Err(e) => problem(e),
        }
    }

    /// `GET backups/storage`: repository usage against its budgets. A read of
    /// the repository, so it stays apart from the settings document.
    fn storage(&self) -> Reply {
        if !self.plain() || !self.request.body.is_empty() {
            return invalid();
        }
        if let Err(reply) = self.authorize(Capability::BackupsView) {
            return reply;
        }
        let backups = match self.backups() {
            Ok(backups) => backups,
            Err(reply) => return reply,
        };
        match backups.storage() {
            Ok(status) => native(
                StatusCode::OK,
                camel(super::automation::storage_json(&status)),
            ),
            Err(BackupError::Busy) => {
                error(StatusCode::SERVICE_UNAVAILABLE, "temporarily_unavailable")
            }
            Err(e) => problem(e),
        }
    }

    /// The settings validator: the stored policy revision, or the Host's
    /// configuration while nothing is stored.
    fn settings_tag(revision: Option<i64>) -> String {
        match revision {
            Some(revision) => format!("\"policy-{revision}\""),
            None => "\"host-config\"".to_owned(),
        }
    }
    fn settings_reply(&self, backups: &Backups, status: StatusCode) -> Reply {
        let policy = backups.policy();
        let document = PolicyDocument::from_policy(&policy.profiles, &policy.limits);
        let repository = match &backups.settings().repository {
            vesta_control::config::BackupRepository::Local(_) => "local",
            vesta_control::config::BackupRepository::S3(_) => "s3",
        };
        let tag = Self::settings_tag(policy.revision);
        let mut reply = native(
            status,
            json!({
                "revision": tag.trim_matches('"'),
                "source": if policy.revision.is_some() { "stored" } else { "hostConfig" },
                "configured": !policy.profiles.is_empty(),
                "profiles": camel(json!(document.profiles)),
                "limits": camel(json!(document.limits)),
                "repository": {"kind": repository, "initialized": backups.repository_initialized()},
                "scheduleOwner": "automation",
                "safetySnapshots": {"keepLast": 5, "keepsPinned": true},
            }),
        );
        if let Ok(value) = http::HeaderValue::from_str(&tag) {
            reply.headers_mut().insert(http::header::ETAG, value);
        }
        reply
    }
    /// `If-Match` with the settings revision: required, checked by the backup
    /// service under its policy lock.
    fn expected_revision(&self) -> Result<Option<i64>, Reply> {
        let Some(given) = self.request.if_match else {
            return Err(error(
                StatusCode::PRECONDITION_REQUIRED,
                "precondition_required",
            ));
        };
        let given = given.trim();
        let given = given
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .unwrap_or(given);
        if given == "host-config" {
            return Ok(None);
        }
        let revision = given
            .strip_prefix("policy-")
            .and_then(super::files::decimal)
            .and_then(|n| i64::try_from(n).ok());
        // An unknown validator cannot match the current settings.
        revision
            .map(Some)
            .ok_or_else(|| error(StatusCode::PRECONDITION_FAILED, "precondition_failed"))
    }

    /// `GET backups/settings`: profiles, limits and repository readiness in
    /// one document with one revision.
    fn settings(&self) -> Reply {
        if !self.plain() || !self.request.body.is_empty() {
            return invalid();
        }
        if let Err(reply) = self.authorize(Capability::BackupsView) {
            return reply;
        }
        match self.host.backups() {
            Some(backups) => self.settings_reply(backups, StatusCode::OK),
            None => problem(BackupError::Disabled),
        }
    }

    /// `PATCH backups/settings` `{profiles?, limits?, initializeRepository?}`
    /// with `If-Match`. Missing members stay; `profiles` replaces the whole
    /// list. The policy and the repository set-up apply together.
    fn patch_settings(&self) -> Reply {
        if self.request.query.is_some() {
            return invalid();
        }
        let Some(Value::Object(mut body)) = decode::<Value>(self.request.body) else {
            return invalid();
        };
        let initialize = match body.remove("initializeRepository") {
            None => false,
            Some(Value::Bool(value)) => value,
            Some(_) => return invalid(),
        };
        if body.keys().any(|k| k != "profiles" && k != "limits")
            || (body.is_empty() && !initialize)
            || body.values().any(Value::is_null)
        {
            return invalid();
        }
        if let Err(reply) = self.authorize(Capability::BackupsConfigure) {
            return reply;
        }
        let Some(backups) = self.host.backups() else {
            return problem(BackupError::Disabled);
        };
        let expected = match self.expected_revision() {
            Ok(expected) => expected,
            Err(reply) => return reply,
        };
        let current = backups.policy();
        let mut document = PolicyDocument::from_policy(&current.profiles, &current.limits);
        if let Some(profiles) = body.remove("profiles") {
            match snake(profiles).and_then(|v| serde_json::from_value(v).ok()) {
                Some(profiles) => document.profiles = profiles,
                None => return invalid(),
            }
        }
        if let Some(limits) = body.remove("limits") {
            match snake(limits).and_then(|v| serde_json::from_value::<LimitsDocument>(v).ok()) {
                Some(limits) => document.limits = limits,
                None => return invalid(),
            }
        }
        // A retry of this exact change against this revision is the same change.
        let key = {
            let mut digest = Sha256::new();
            digest.update(self.subject.principal.as_str());
            digest.update(self.subject.device.as_str());
            digest.update(format!("{expected:?}"));
            digest.update(self.request.body);
            format!("v1-settings:{:x}", digest.finalize())
        };
        match backups.configure(self.subject, expected, &document, initialize, &key) {
            Ok(_) => self.settings_reply(backups, StatusCode::OK),
            Err(BackupError::Invalid) => {
                error(StatusCode::UNPROCESSABLE_ENTITY, "settings_invalid")
            }
            Err(e) => problem(e),
        }
    }

    /// `DELETE backups/settings` with `If-Match`: back to the Host's
    /// configuration.
    fn reset_settings(&self) -> Reply {
        if self.request.query.is_some() || !self.empty_body() {
            return invalid();
        }
        if let Err(reply) = self.authorize(Capability::BackupsConfigure) {
            return reply;
        }
        let Some(backups) = self.host.backups() else {
            return problem(BackupError::Disabled);
        };
        let expected = match self.expected_revision() {
            Ok(expected) => expected,
            Err(reply) => return reply,
        };
        match expected {
            // Nothing stored: already the Host's configuration, if it still is.
            None if backups.policy().revision.is_none() => {}
            None => return error(StatusCode::PRECONDITION_FAILED, "precondition_failed"),
            Some(revision) => {
                if let Err(e) = backups.reset_policy(self.subject, revision) {
                    return problem(e);
                }
            }
        }
        self.settings_reply(backups, StatusCode::OK)
    }

    /// `GET backups/export` (plain JSON) or `POST backups/export`
    /// `{passphrase}` (encrypted): the Host's credential-free control data.
    /// Owner only. Nothing is stored or replayed.
    fn export(&self) -> Reply {
        if !self.plain() {
            return invalid();
        }
        let body: &[u8] = if *self.request.method == Method::GET {
            if !self.request.body.is_empty() {
                return invalid();
            }
            b"{}"
        } else {
            self.request.body
        };
        if let Err(reply) = self.authorize(Capability::RecoveryExport) {
            return reply;
        }
        super::automation::recovery_export(self.host, self.subject, body)
    }
}

/// `POST operations/backup-{jobId}/resolve` `{choice}` for an in-place
/// restore that stopped after changing files. `keepCurrent` accepts the
/// files as they are (`200`); `restoreSafetySnapshot` restores the snapshot
/// taken just before it (`202`, a new operation; on success it also clears
/// the recovery).
pub(super) fn resolve(
    host: &NetworkHost,
    server: Uuid,
    job_id: &str,
    key: Option<&str>,
    body: &[u8],
) -> Reply {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    enum Choice {
        KeepCurrent,
        RestoreSafetySnapshot,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Resolve {
        choice: Choice,
    }
    let Some(input) = decode::<Resolve>(body) else {
        return invalid();
    };
    let subject = match host
        .management()
        .authorize(TRUSTED, Capability::BackupsRestore, None)
    {
        Ok(subject) => subject,
        Err(e) => return management_error(e),
    };
    let Some(backups) = host.backups() else {
        return error(StatusCode::NOT_FOUND, "operation_not_found");
    };
    let job = match backups.job(job_id) {
        Ok(Some(job)) => job,
        Ok(None) => return error(StatusCode::NOT_FOUND, "operation_not_found"),
        Err(e) => return problem(e),
    };
    if job.state != JobState::RecoveryRequired {
        return error(StatusCode::CONFLICT, "operation_not_recoverable");
    }
    match input.choice {
        Choice::KeepCurrent => match backups.resolve_recovery(&subject, job_id) {
            Ok(()) => match backups.job(job_id) {
                Ok(Some(job)) => native(StatusCode::OK, operation(host, server, &job)),
                _ => error(StatusCode::SERVICE_UNAVAILABLE, "temporarily_unavailable"),
            },
            Err(BackupError::UnknownJob) => {
                error(StatusCode::CONFLICT, "operation_not_recoverable")
            }
            Err(e) => problem(e),
        },
        Choice::RestoreSafetySnapshot => {
            let Some(safety) = job
                .result
                .as_ref()
                .and_then(|r| r["safety_snapshot_id"].as_str())
                .filter(|id| vesta_control::backups::engine::valid_snapshot_id(id))
                .map(str::to_owned)
            else {
                return error(StatusCode::CONFLICT, "safety_snapshot_missing");
            };
            let key = match backup_key(host, &subject, key, &format!("resolve:{job_id}")) {
                Ok(key) => key,
                Err(reply) => return reply,
            };
            match backups.submit(
                &subject,
                &job.profile,
                JobKind::RestoreInPlace {
                    snapshot: safety,
                    paths: Vec::new(),
                },
                Some(&key),
            ) {
                Ok(id) => accepted(host, server, backups, &id),
                Err(e) => problem(e),
            }
        }
    }
}

/// `GET operations/backup-{jobId}`.
pub(super) fn get_operation(host: &NetworkHost, server: Uuid, job_id: &str) -> Reply {
    if let Err(e) = host
        .management()
        .authorize(TRUSTED, Capability::BackupsView, None)
    {
        return management_error(e);
    }
    match host.backups().map(|b| b.job(job_id)) {
        Some(Ok(Some(job))) => native(StatusCode::OK, operation(host, server, &job)),
        Some(Err(e)) => problem(e),
        _ => error(StatusCode::NOT_FOUND, "operation_not_found"),
    }
}

/// `POST operations/backup-{jobId}/cancel`: backup jobs cannot be stopped
/// part-way. A finished one has nothing left to stop (`200`).
pub(super) fn cancel_operation(host: &NetworkHost, server: Uuid, job_id: &str) -> Reply {
    if let Err(e) = host
        .management()
        .authorize(TRUSTED, Capability::BackupsView, None)
    {
        return management_error(e);
    }
    match host.backups().map(|b| b.job(job_id)) {
        Some(Ok(Some(job))) if job.state.finished() => {
            native(StatusCode::OK, operation(host, server, &job))
        }
        Some(Ok(Some(_))) => error(StatusCode::CONFLICT, "operation_not_cancellable"),
        Some(Err(e)) => problem(e),
        _ => error(StatusCode::NOT_FOUND, "operation_not_found"),
    }
}

/// `GET operations?kind=backup…`: backup jobs, with the same filters and
/// paging as the journal's operations. Needs `backups.view`.
pub(super) fn list_operations(
    host: &NetworkHost,
    server: Uuid,
    subject: &Subject,
    filter: ListFilter<'_>,
) -> Reply {
    if let Err(e) = host
        .management()
        .authorize(TRUSTED, Capability::BackupsView, None)
    {
        return management_error(e);
    }
    let Some(backups) = host.backups() else {
        return native(StatusCode::OK, json!({"items":[],"next":null}));
    };
    let scope = format!(
        "{}.v1-backup-ops{}.",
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
    let jobs = match backups.jobs_page(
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
        .map(|job| format!("{scope}{}.{}", job.created_at, job.id));
    let items = jobs
        .iter()
        .map(|job| operation(host, server, job))
        .collect::<Vec<_>>();
    native(StatusCode::OK, json!({"items":items,"next":next}))
}
pub(super) struct ListFilter<'a> {
    pub kinds: &'a [&'a str],
    pub states: &'a [&'a str],
    pub actor_me: bool,
    pub newest: bool,
    pub limit: usize,
    pub cursor: Option<&'a str>,
}
