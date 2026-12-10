//! Native v1 hosted resource pack of one server, under
//! `/v1/servers/{id}/resource-packs` (authenticated). The anonymous player
//! download `/v1/servers/{id}/resource-packs/{sha256}.zip` is
//! `public_resource_packs.rs` and does not change.
//!
//! The draft is edited with its revision as the validator
//! (`If-Match: "<revision>"`), pack archives reach it through the shared
//! uploads (`POST uploads {purpose:"resourcePack"}`), a build is an operation,
//! and activation is planned, reviewed, then applied:
//! `POST resource-packs/plans` answers the plan and its digest, and
//! `POST resource-packs/plans/{planId}/apply` with `If-Match: "<digest>"`
//! writes exactly that plan to `server.properties`. The review is the
//! confirmation: no token reaches the wire. An activation that was
//! interrupted is an operation in `recovery_required`, settled with
//! `POST operations/{id}/resolve`.
#![allow(
    clippy::result_large_err,
    reason = "early error replies are returned directly as HTTP responses"
)]
use super::files::{decimal, hash as sha_hex};
use super::pack_v1::camel;
use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use sha2::{Digest, Sha256};
use std::result::Result;
use uuid::Uuid;
use vesta_control::{
    identity::Subject,
    resource_packs::hosting::{self, ActivationApplyError, Job, Release},
};

/// The credential a Host-authorized worker accepts for its own subject.
const TRUSTED: &str = "trusted-worker";
const MAX_JSON_BYTES: usize = 64 * 1024;
/// Resource pack upload ids carry this prefix, so the shared upload routes
/// can tell them from file and pack uploads.
pub(super) const UPLOAD_PREFIX: &str = "rp-";
/// The upload purpose served here.
pub(super) const PURPOSE: &str = "resourcePack";
/// Build jobs in the operations collection.
pub(super) const BUILD_PREFIX: &str = "resource-pack-build-";
/// An activation that has not settled, in the operations collection.
pub(super) const ACTIVATION_PREFIX: &str = "resource-pack-activation-";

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

/// The caller's subject is already authorized for this server by the Host;
/// the hosting service checks the owner role, `pack.edit` and `config.edit`.
pub(crate) fn dispatch(host: &NetworkHost, request: Request<'_>) -> Reply {
    let subject = match host.management().authenticate(TRUSTED) {
        Ok(subject) => subject,
        Err(e) => return management_error(e),
    };
    if request.body.len() > MAX_JSON_BYTES {
        return error(StatusCode::PAYLOAD_TOO_LARGE, "request_too_large");
    }
    Call {
        host,
        subject: &subject,
        request: &request,
    }
    .route()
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
fn no_content() -> Reply {
    response(StatusCode::NO_CONTENT, Vec::new(), "application/json")
}
fn with_header(mut reply: Reply, name: http::HeaderName, value: &str) -> Reply {
    if let Ok(value) = http::HeaderValue::from_str(value) {
        reply.headers_mut().insert(name, value);
    }
    reply
}

/// A hosting refusal. Callers map the context-dependent ones (`Conflict`,
/// `NotFound`) first.
fn hosting_error(e: hosting::Error) -> Reply {
    use hosting::Error::*;
    match e {
        Forbidden => error(StatusCode::FORBIDDEN, "management_forbidden"),
        NotFound => error(StatusCode::NOT_FOUND, e.code()),
        Invalid => error(StatusCode::BAD_REQUEST, e.code()),
        Conflict => error(StatusCode::CONFLICT, e.code()),
        IdempotencyConflict => error(StatusCode::CONFLICT, "idempotency_conflict"),
        Busy | Confirmation | StoppedRequired | RecoveryRequired | TargetChanged => {
            error(StatusCode::CONFLICT, e.code())
        }
        Limit => error(StatusCode::INSUFFICIENT_STORAGE, e.code()),
        Build(_) | Unavailable => error(StatusCode::SERVICE_UNAVAILABLE, e.code()),
    }
}

/// `If-Match` with one strong validator, quoted or bare.
fn validator(value: Option<&str>) -> Result<&str, Reply> {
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
    if value.is_empty() || value.len() > 128 || !value.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(invalid());
    }
    Ok(value)
}
/// An empty body or `{}`.
fn empty(body: &[u8]) -> bool {
    body.is_empty() || matches!(decode::<Value>(body), Some(Value::Object(m)) if m.is_empty())
}
/// 32 lowercase hex: the hosting service's ids.
fn hex32(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn snake_key(key: &str) -> String {
    let mut out = String::with_capacity(key.len() + 4);
    for c in key.chars() {
        if c.is_ascii_uppercase() {
            out.push('_');
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}
fn snake(value: Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, value)| (snake_key(&key), snake(value)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.into_iter().map(snake).collect()),
        other => other,
    }
}
/// A key bound to this server, the caller and `parts`.
fn derived(host: &NetworkHost, subject: &Subject, intent: &str, parts: &[&[u8]]) -> String {
    let mut digest = Sha256::new();
    for part in [
        host.management().server_id().as_bytes(),
        subject.principal.as_str().as_bytes(),
        subject.device.as_str().as_bytes(),
        b"v1-resource-packs",
        intent.as_bytes(),
    ]
    .into_iter()
    .chain(parts.iter().copied())
    {
        digest.update((part.len() as u64).to_be_bytes());
        digest.update(part);
    }
    format!("http:{:x}", digest.finalize())
}

/// A release as the wire shows it: no internal artifact name or build report.
fn release_view(release: &Release) -> Value {
    json!({
        "releaseId": release.id,
        "draftRevision": release.draft_revision,
        "packId": release.pack_id,
        "url": release.url,
        "sha256": release.artifact.sha256(),
        "sha1": release.artifact.sha1(),
        "size": release.artifact.size(),
        "settings": camel(serde_json::to_value(&release.settings).unwrap_or(Value::Null)),
    })
}
fn draft_reply(draft: &hosting::Draft) -> Reply {
    let value = json!({
        "revision": draft.revision,
        "packId": draft.pack_id,
        "settings": draft
            .settings
            .as_ref()
            .map(|s| camel(serde_json::to_value(s).unwrap_or(Value::Null))),
    });
    with_header(
        native(StatusCode::OK, value),
        http::header::ETAG,
        &format!("\"{}\"", draft.revision),
    )
}

struct Call<'a> {
    host: &'a NetworkHost,
    subject: &'a Subject,
    request: &'a Request<'a>,
}

impl Call<'_> {
    fn route(&self) -> Reply {
        let segments = self.request.path.split('/').collect::<Vec<_>>();
        let r = self.request;
        if r.query.is_some() {
            return invalid();
        }
        let bare = r.body.is_empty() && r.if_match.is_none();
        match (r.method, segments.as_slice()) {
            (&Method::GET, ["resource-packs"]) if bare => self.summary(),
            (&Method::GET, ["resource-packs", "draft"]) if bare => self.draft(),
            (&Method::PATCH, ["resource-packs", "draft"]) => self.patch_draft(),
            (&Method::POST, ["resource-packs", "builds"]) => self.build(),
            (&Method::POST, ["resource-packs", "plans"]) if r.if_match.is_none() => self.plan(),
            (&Method::POST, ["resource-packs", "plans", id, "apply"]) => self.apply(id),
            _ => invalid(),
        }
    }
    fn service(&self) -> &hosting::Handle {
        self.host.resource_packs()
    }

    /// `GET resource-packs`: the draft revision, the active release, the
    /// newest build and any activation that has not settled. The Host adds a
    /// strong ETag over this body.
    fn summary(&self) -> Reply {
        let status = match self.service().status(self.subject) {
            Ok(status) => status,
            Err(e) => return hosting_error(e),
        };
        let activation = match self.service().activation(self.subject) {
            Ok(a) => a,
            Err(e) => return hosting_error(e),
        };
        let server = self.request.server;
        native(
            StatusCode::OK,
            json!({
                "draftRevision": status.draft.revision,
                "packId": status.draft.pack_id,
                "configured": status.draft.settings.is_some(),
                "active": status.active.as_ref().map(release_view),
                "latestBuild": status.jobs.first().map(|job| build_operation(server, job)),
                "recoveryRequired": status.recovery_required,
                "activationOperationId": activation
                    .map(|a| format!("{ACTIVATION_PREFIX}{}", a.id)),
            }),
        )
    }

    /// `GET resource-packs/draft`: `{revision, packId, settings}` with
    /// `ETag: "<revision>"`.
    fn draft(&self) -> Reply {
        match self.service().status(self.subject) {
            Ok(status) => draft_reply(&status.draft),
            Err(e) => hosting_error(e),
        }
    }

    /// `PATCH resource-packs/draft` with `If-Match: "<revision>"`: replace
    /// the named settings members. The same request sent again with the same
    /// `If-Match` returns the first result.
    fn patch_draft(&self) -> Reply {
        const MEMBERS: [&str; 7] = [
            "publicOrigin",
            "minecraftVersion",
            "format",
            "description",
            "required",
            "prompt",
            "layers",
        ];
        let expected = match validator(self.request.if_match) {
            Ok(v) if decimal(v).is_some() => v.to_owned(),
            Ok(_) => return invalid(),
            Err(reply) => return reply,
        };
        let fields = match decode::<Value>(self.request.body) {
            Some(Value::Object(fields)) if !fields.is_empty() => fields,
            _ => return invalid(),
        };
        if fields.keys().any(|k| !MEMBERS.contains(&k.as_str())) {
            return invalid();
        }
        let current = match self.service().status(self.subject) {
            Ok(status) => status.draft,
            Err(e) => return hosting_error(e),
        };
        let staged_uploads = match fields.get("layers") {
            Some(layers) => match self.layers_still_staged(layers) {
                Ok(staged) => staged,
                Err(reply) => return reply,
            },
            None => false,
        };
        // Stale revision with an unused upload must not consume it. A replay
        // after a successful save finds uploads already finished and continues.
        if current.revision != expected && staged_uploads {
            return error(StatusCode::PRECONDITION_FAILED, "precondition_failed");
        }
        // Merge onto the draft as it is now. A retried request merges onto
        // its own result, so it names the same settings and replays.
        let mut settings = match current
            .settings
            .as_ref()
            .map(serde_json::to_value)
            .transpose()
        {
            Ok(Some(Value::Object(map))) => map,
            Ok(_) => serde_json::Map::new(),
            Err(_) => return invalid(),
        };
        // Validate the combined document before finishing any staged upload.
        if staged_uploads {
            let mut trial = settings.clone();
            for (name, member) in &fields {
                let member = if name == "layers" {
                    match self.layers_placeholders(member.clone()) {
                        Ok(layers) => layers,
                        Err(reply) => return reply,
                    }
                } else {
                    snake(member.clone())
                };
                trial.insert(snake_key(name), member);
            }
            if serde_json::from_value::<hosting::Settings>(Value::Object(trial)).is_err() {
                return invalid();
            }
        }
        for (name, member) in fields {
            let member = if name == "layers" {
                match self.layers(member) {
                    Ok(layers) => layers,
                    Err(reply) => return reply,
                }
            } else {
                snake(member)
            };
            settings.insert(snake_key(&name), member);
        }
        let Ok(settings) = serde_json::from_value::<hosting::Settings>(Value::Object(settings))
        else {
            return invalid();
        };
        let key = derived(
            self.host,
            self.subject,
            "draft",
            &[expected.as_bytes(), self.request.body],
        );
        match self.service().save(
            self.subject,
            &key,
            &hosting::Save {
                expected_revision: expected,
                settings,
            },
        ) {
            Ok(draft) => draft_reply(&draft),
            // Another revision, or this key used against a draft that moved on.
            Err(hosting::Error::Conflict | hosting::Error::IdempotencyConflict) => {
                error(StatusCode::PRECONDITION_FAILED, "precondition_failed")
            }
            Err(e) => hosting_error(e),
        }
    }
    /// True when a layers patch still names a staged upload that finish would consume.
    fn layers_still_staged(&self, layers: &Value) -> Result<bool, Reply> {
        let Value::Array(layers) = layers else {
            return Err(invalid());
        };
        for layer in layers {
            let layer = snake(layer.clone());
            let Some(source) = layer.get("source").and_then(Value::as_object) else {
                return Err(invalid());
            };
            if let Some(id) = source.get("upload_id").and_then(Value::as_str) {
                match status_of(self.host, self.subject, id) {
                    Ok(_) => return Ok(true),
                    Err(reply) if reply.status() == StatusCode::NOT_FOUND => {}
                    Err(reply) => return Err(reply),
                }
            }
        }
        Ok(false)
    }
    /// Shape-check layers without finishing uploads (placeholder SHA-256).
    fn layers_placeholders(&self, layers: Value) -> Result<Value, Reply> {
        self.layers_map(layers, false)
    }
    /// v1 layers to the domain's: a `{type:"upload", uploadId}` source takes
    /// a complete `resourcePack` upload and names its bytes by SHA-256.
    fn layers(&self, layers: Value) -> Result<Value, Reply> {
        self.layers_map(layers, true)
    }
    fn layers_map(&self, layers: Value, finish: bool) -> Result<Value, Reply> {
        let Value::Array(layers) = layers else {
            return Err(invalid());
        };
        let mut out = Vec::with_capacity(layers.len());
        for layer in layers {
            let mut layer = snake(layer);
            let source = layer
                .get_mut("source")
                .and_then(Value::as_object_mut)
                .ok_or_else(invalid)?;
            if let Some(id) = source.remove("upload_id") {
                let id = id.as_str().ok_or_else(invalid)?;
                if source.get("type").and_then(Value::as_str) != Some("upload")
                    || source.contains_key("sha256")
                {
                    return Err(invalid());
                }
                let sha = if finish {
                    finish_upload(self.host, self.subject, id)?
                } else {
                    "0".repeat(64)
                };
                source.insert("sha256".into(), json!(sha));
            }
            out.push(layer);
        }
        Ok(Value::Array(out))
    }

    /// `POST resource-packs/builds` with `If-Match: "<draft revision>"` and
    /// an `Idempotency-Key`: build the draft. `202` with the operation.
    fn build(&self) -> Reply {
        let expected = match validator(self.request.if_match) {
            Ok(v) if decimal(v).is_some() => v.to_owned(),
            Ok(_) => return invalid(),
            Err(reply) => return reply,
        };
        if !empty(self.request.body) {
            return invalid();
        }
        let Some(key) = self.request.idempotency_key else {
            return error(StatusCode::BAD_REQUEST, "idempotency_key_required");
        };
        if !(16..=128).contains(&key.len()) || !key.bytes().all(|b| b.is_ascii_graphic()) {
            return invalid();
        }
        let key = derived(self.host, self.subject, "build", &[key.as_bytes()]);
        match self.service().build(
            self.subject,
            &key,
            &hosting::BuildRequest {
                expected_revision: expected,
            },
        ) {
            Ok(job) => {
                let server = self.request.server;
                with_header(
                    native(StatusCode::ACCEPTED, build_operation(server, &job)),
                    http::header::LOCATION,
                    &operation_link(server, &format!("{BUILD_PREFIX}{}", job.id)),
                )
            }
            Err(hosting::Error::Conflict) => {
                error(StatusCode::PRECONDITION_FAILED, "precondition_failed")
            }
            Err(e) => hosting_error(e),
        }
    }

    /// `POST resource-packs/plans` `{releaseId}`: plan activating a built
    /// release. Nothing changes. `201` with `ETag: "<digest>"`.
    fn plan(&self) -> Reply {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields, rename_all = "camelCase")]
        struct Plan {
            release_id: String,
        }
        let Some(input) = decode::<Plan>(self.request.body) else {
            return invalid();
        };
        if !hex32(&input.release_id) {
            return error(StatusCode::NOT_FOUND, "resource_pack_not_found");
        }
        match self.service().plan_v1(self.subject, &input.release_id) {
            Ok(plan) => {
                let value = json!({
                    "planId": plan.plan_id,
                    "digest": plan.digest,
                    "expiresAt": plan.expires_at_ms,
                    "release": release_view(&plan.release),
                    "changes": {
                        "properties": plan.properties,
                        "previousPackUrl": plan.previous_url,
                        "takesOverExternalPack": plan.takes_over_external_pack,
                    },
                    "restartNeeded": true,
                });
                with_header(
                    native(StatusCode::CREATED, value),
                    http::header::ETAG,
                    &format!("\"{}\"", plan.digest),
                )
            }
            // The release was built from an older draft.
            Err(hosting::Error::Conflict) => {
                error(StatusCode::CONFLICT, "resource_pack_revision_conflict")
            }
            Err(e) => hosting_error(e),
        }
    }

    /// `POST resource-packs/plans/{planId}/apply` with `If-Match: "<digest>"`:
    /// write the reviewed plan to `server.properties`. Players get the pack
    /// when the game next starts.
    fn apply(&self, id: &str) -> Reply {
        if !empty(self.request.body) {
            return invalid();
        }
        if !hex32(id) {
            return error(StatusCode::NOT_FOUND, "plan_not_found");
        }
        let given = match validator(self.request.if_match) {
            Ok(given) => given,
            Err(reply) => return reply,
        };
        match self.service().apply_v1(self.subject, id, given) {
            Ok(applied) => native(
                StatusCode::OK,
                json!({
                    "release": release_view(&applied.release),
                    "restartNeeded": applied.restart_needed,
                }),
            ),
            Err(ActivationApplyError::NotFound) => error(StatusCode::NOT_FOUND, "plan_not_found"),
            Err(ActivationApplyError::Expired) => error(StatusCode::GONE, "plan_expired"),
            Err(ActivationApplyError::PreconditionFailed) => {
                error(StatusCode::PRECONDITION_FAILED, "precondition_failed")
            }
            Err(ActivationApplyError::Stale) => {
                error(StatusCode::PRECONDITION_FAILED, "plan_stale")
            }
            Err(ActivationApplyError::Hosting(e)) => hosting_error(e),
        }
    }
}

// --- Operations ----------------------------------------------------------

pub(super) fn operation_link(server: Uuid, id: &str) -> String {
    format!("/v1/servers/{server}/operations/{id}")
}
fn build_state(job: &Job) -> &'static str {
    match job.state.as_str() {
        "queued" => "queued",
        "running" => "running",
        "completed" => "succeeded",
        _ => "failed",
    }
}
/// One build job as an operation.
fn build_operation(server: Uuid, job: &Job) -> Value {
    let state = build_state(job);
    let finished = matches!(state, "succeeded" | "failed");
    let id = format!("{BUILD_PREFIX}{}", job.id);
    json!({
        "operationId": id,
        "kind": "resourcePack.build",
        "state": state,
        "progressPercent": null,
        "cancelRequested": false,
        "cancellable": false,
        "createdAtMs": job.created_at_ms,
        "updatedAtMs": job.updated_at_ms,
        "finishedAtMs": finished.then_some(job.updated_at_ms),
        "actor": job.principal.as_ref().map(|p| json!({"principalId": p})),
        "summary": {"step": job.step},
        "outcome": job.error.as_deref().map(|code| json!({"code": code})),
        "result": job.release.as_ref().map(|r| json!({"release": release_view(r)})),
        "recovery": null,
        "links": {"self": operation_link(server, &id)},
    })
}
/// The activation that has not settled, as an operation. In
/// `recovery_required` it names the properties the owner decides on.
fn activation_operation(
    server: Uuid,
    activation: &hosting::Activation,
    properties: Option<&str>,
) -> Value {
    let id = format!("{ACTIVATION_PREFIX}{}", activation.id);
    let at = (activation.started_at_ms > 0).then_some(activation.started_at_ms);
    json!({
        "operationId": id,
        "kind": "resourcePack.activate",
        "state": if activation.recovery_required { "recovery_required" } else { "running" },
        "progressPercent": null,
        "cancelRequested": false,
        "cancellable": false,
        "createdAtMs": at,
        "updatedAtMs": at,
        "finishedAtMs": null,
        "actor": {"principalId": activation.principal},
        "summary": {"releaseId": activation.release.id},
        "outcome": null,
        "result": null,
        "recovery": activation.recovery_required.then(|| json!({
            "choices": ["keepCurrent"],
            "propertiesSha256": properties,
        })),
        "links": {"self": operation_link(server, &id)},
    })
}
fn subject(host: &NetworkHost) -> Result<Subject, Reply> {
    host.management()
        .authenticate(TRUSTED)
        .map_err(management_error)
}
/// The activation `id`, with the current properties hash when it needs recovery.
fn activation_view(host: &NetworkHost, server: Uuid, id: &str) -> Result<Value, Reply> {
    let subject = subject(host)?;
    let service = host.resource_packs();
    let activation = service
        .activation(&subject)
        .map_err(hosting_error)?
        .filter(|a| a.id == id)
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "operation_not_found"))?;
    let properties = if activation.recovery_required {
        Some(service.properties_sha256(&subject).map_err(hosting_error)?)
    } else {
        None
    };
    Ok(activation_operation(
        server,
        &activation,
        properties.as_deref(),
    ))
}
fn build_view(host: &NetworkHost, server: Uuid, id: &str) -> Result<(Job, Value), Reply> {
    let subject = subject(host)?;
    match host.resource_packs().job(&subject, id) {
        Ok(Some(job)) => {
            let value = build_operation(server, &job);
            Ok((job, value))
        }
        Ok(None) => Err(error(StatusCode::NOT_FOUND, "operation_not_found")),
        Err(e) => Err(hosting_error(e)),
    }
}

/// An operation id served here: a build or an activation.
pub(super) fn owns(id: &str) -> bool {
    id.strip_prefix(BUILD_PREFIX)
        .or_else(|| id.strip_prefix(ACTIVATION_PREFIX))
        .is_some_and(hex32)
}

/// `GET operations/{id}` for a build or an activation.
pub(super) fn get_operation(host: &NetworkHost, server: Uuid, id: &str) -> Reply {
    let value = if let Some(job) = id.strip_prefix(BUILD_PREFIX) {
        build_view(host, server, job).map(|(_, value)| value)
    } else {
        activation_view(
            host,
            server,
            id.strip_prefix(ACTIVATION_PREFIX).unwrap_or(id),
        )
    };
    match value {
        Ok(value) => native(StatusCode::OK, value),
        Err(reply) => reply,
    }
}

/// `POST operations/{id}/cancel`: neither builds nor activations stop
/// part-way. A finished build has nothing left to stop (`200`).
pub(super) fn cancel_operation(host: &NetworkHost, server: Uuid, id: &str) -> Reply {
    if let Some(job) = id.strip_prefix(BUILD_PREFIX) {
        return match build_view(host, server, job) {
            Ok((job, value)) if matches!(build_state(&job), "succeeded" | "failed") => {
                native(StatusCode::OK, value)
            }
            Ok(_) => error(StatusCode::CONFLICT, "operation_not_cancellable"),
            Err(reply) => reply,
        };
    }
    match activation_view(
        host,
        server,
        id.strip_prefix(ACTIVATION_PREFIX).unwrap_or(id),
    ) {
        Ok(_) => error(StatusCode::CONFLICT, "operation_not_cancellable"),
        Err(reply) => reply,
    }
}

/// `POST operations/resource-pack-activation-{id}/resolve`
/// `{choice:"keepCurrent", propertiesSha256}`: keep `server.properties` as
/// it is (the hash the operation's `recovery` names) and stop tracking the
/// activation. Nothing is written or started. Builds have no recovery.
pub(super) fn resolve_operation(host: &NetworkHost, server: Uuid, id: &str, body: &[u8]) -> Reply {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields, rename_all = "camelCase")]
    struct Resolve {
        choice: String,
        properties_sha256: String,
    }
    if let Some(job) = id.strip_prefix(BUILD_PREFIX) {
        return match build_view(host, server, job) {
            Ok(_) => error(StatusCode::CONFLICT, "operation_not_recoverable"),
            Err(reply) => reply,
        };
    }
    let id = id.strip_prefix(ACTIVATION_PREFIX).unwrap_or(id);
    let mut view = match activation_view(host, server, id) {
        Ok(view) => view,
        Err(reply) => return reply,
    };
    if view["state"] != "recovery_required" {
        return error(StatusCode::CONFLICT, "operation_not_recoverable");
    }
    let Some(input) = decode::<Resolve>(body) else {
        return invalid();
    };
    if input.choice != "keepCurrent" || !sha_hex(&input.properties_sha256) {
        return invalid();
    }
    let subject = match subject(host) {
        Ok(subject) => subject,
        Err(reply) => return reply,
    };
    match host
        .resource_packs()
        .keep_current_v1(&subject, id, &input.properties_sha256)
    {
        Ok(_) => {
            // Settled: the activation is no longer tracked.
            let now = view["createdAtMs"].clone();
            view["state"] = json!("failed");
            view["finishedAtMs"] = now;
            view["recovery"] = Value::Null;
            view["outcome"] = json!({"code": "resource_pack_activation_kept_current"});
            native(StatusCode::OK, view)
        }
        // The properties changed since the owner looked.
        Err(hosting::Error::Conflict) => {
            error(StatusCode::PRECONDITION_FAILED, "precondition_failed")
        }
        Err(hosting::Error::NotFound) => error(StatusCode::NOT_FOUND, "operation_not_found"),
        Err(e) => hosting_error(e),
    }
}

/// v1 kinds and the operations they stand for (`build`, `activate`).
pub(super) fn stored_kinds(kind: &str) -> Option<&'static [&'static str]> {
    Some(match kind {
        "resourcePack" => &["build", "activate"],
        "resourcePack.build" => &["build"],
        "resourcePack.activate" => &["activate"],
        _ => return None,
    })
}
/// v1 states and the states they stand for.
pub(super) fn stored_states(state: &str) -> Option<&'static [&'static str]> {
    Some(match state {
        "active" => &["queued", "running", "recovery_required"],
        "finished" => &["succeeded", "failed"],
        "queued" => &["queued"],
        "running" => &["running"],
        "succeeded" => &["succeeded"],
        "failed" => &["failed"],
        "recovery_required" => &["recovery_required"],
        _ => return None,
    })
}

/// `GET operations?kind=resourcePack…`: builds and the activation that has
/// not settled, with the same filters and paging as the other job lists.
pub(super) fn list_operations(
    host: &NetworkHost,
    server: Uuid,
    subject: &Subject,
    filter: super::software_v1::ListFilter<'_>,
) -> Reply {
    let service = host.resource_packs();
    let mut items: Vec<(i64, String, Value)> = Vec::new();
    if filter.kinds.contains(&"build") {
        let jobs = match service.jobs_v1(subject) {
            Ok(jobs) => jobs,
            Err(e) => return hosting_error(e),
        };
        for job in jobs {
            if filter.actor_me && job.principal.as_deref() != Some(subject.principal.as_str()) {
                continue;
            }
            items.push((
                job.created_at_ms,
                format!("{BUILD_PREFIX}{}", job.id),
                build_operation(server, &job),
            ));
        }
    }
    if filter.kinds.contains(&"activate") {
        match service.activation(subject) {
            Ok(Some(activation))
                if !filter.actor_me || activation.principal == subject.principal.as_str() =>
            {
                match activation_view(host, server, &activation.id) {
                    Ok(value) => items.push((
                        activation.started_at_ms,
                        format!("{ACTIVATION_PREFIX}{}", activation.id),
                        value,
                    )),
                    Err(reply) => return reply,
                }
            }
            Ok(_) => {}
            Err(e) => return hosting_error(e),
        }
    }
    items.retain(|(_, _, value)| {
        filter.states.is_empty()
            || value["state"]
                .as_str()
                .is_some_and(|s| filter.states.contains(&s))
    });
    items.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    if filter.newest {
        items.reverse();
    }
    let scope = format!(
        "{}.v1-resource-pack-ops{}.",
        host.management().server_id(),
        if filter.newest { "-n" } else { "" }
    );
    if let Some(cursor) = filter.cursor {
        let after = cursor.strip_prefix(&scope).and_then(|rest| {
            let (at, id) = rest.split_once('.')?;
            Some((at.parse::<i64>().ok()?, id.to_owned()))
        });
        let Some((at, id)) = after.filter(|(_, id)| owns(id)) else {
            return invalid();
        };
        items.retain(|(t, i, _)| {
            if filter.newest {
                (*t, i) < (at, &id)
            } else {
                (*t, i) > (at, &id)
            }
        });
    }
    let more = items.len() > filter.limit;
    items.truncate(filter.limit);
    let next = more
        .then(|| items.last())
        .flatten()
        .map(|(at, id, _)| format!("{scope}{at}.{id}"));
    let items = items.into_iter().map(|(_, _, v)| v).collect::<Vec<_>>();
    native(StatusCode::OK, json!({"items": items, "next": next}))
}

// --- Shared uploads with the resource pack purpose -------------------------

fn hosting_id(id: &str) -> Option<&str> {
    id.strip_prefix(UPLOAD_PREFIX).filter(|rest| hex32(rest))
}
fn upload_not_found() -> Reply {
    error(StatusCode::NOT_FOUND, "upload_not_found")
}
fn upload_view(upload: &hosting::Upload) -> Value {
    json!({
        "uploadId": format!("{UPLOAD_PREFIX}{}", upload.id),
        "purpose": PURPOSE,
        "size": decimal(&upload.size),
        "received": decimal(&upload.received),
        "sha256": upload.sha256,
        "chunkSize": hosting::UPLOAD_CHUNK_BYTES,
        "expiresAt": null,
    })
}
fn status_of(host: &NetworkHost, subject: &Subject, id: &str) -> Result<hosting::Upload, Reply> {
    let Some(hosting) = hosting_id(id) else {
        return Err(upload_not_found());
    };
    match host.resource_packs().upload_status(subject, hosting) {
        Ok(Some(upload)) => Ok(upload),
        Ok(None) => Err(upload_not_found()),
        Err(e) => Err(hosting_error(e)),
    }
}

/// Finish a complete upload into the draft's inputs and give its SHA-256.
/// The upload id is used up; finishing it again returns the same receipt.
fn finish_upload(host: &NetworkHost, subject: &Subject, id: &str) -> Result<String, Reply> {
    let Some(hosting) = hosting_id(id) else {
        return Err(upload_not_found());
    };
    let key = derived(host, subject, "finish", &[hosting.as_bytes()]);
    match host.resource_packs().upload_finish(subject, &key, hosting) {
        Ok(upload) => Ok(upload.sha256),
        Err(hosting::Error::NotFound) => Err(upload_not_found()),
        Err(hosting::Error::Conflict) => Err(error(StatusCode::CONFLICT, "upload_incomplete")),
        Err(e) => Err(hosting_error(e)),
    }
}

/// `POST uploads {purpose:"resourcePack", size, sha256}`. `idempotency` is
/// the caller's key, already scoped to this route.
pub(super) fn begin_upload(
    host: &NetworkHost,
    subject: &Subject,
    server: Uuid,
    idempotency: &str,
    body: &[u8],
) -> Reply {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields, rename_all = "camelCase")]
    struct Begin {
        purpose: String,
        size: u64,
        sha256: String,
    }
    let Some(input) = decode::<Begin>(body) else {
        return invalid();
    };
    if input.purpose != PURPOSE || !sha_hex(&input.sha256) || input.size == 0 {
        return invalid();
    }
    let key = derived(host, subject, "begin", &[idempotency.as_bytes()]);
    match host.resource_packs().upload_begin(
        subject,
        &key,
        &hosting::UploadBegin {
            size: input.size.to_string(),
            sha256: input.sha256,
        },
    ) {
        Ok(upload) => {
            // The same key returns the reservation; show what is staged now.
            let upload = match status_of(host, subject, &format!("{UPLOAD_PREFIX}{}", upload.id)) {
                Ok(now) => now,
                Err(reply) => return reply,
            };
            let id = format!("{UPLOAD_PREFIX}{}", upload.id);
            with_header(
                native(StatusCode::CREATED, upload_view(&upload)),
                http::header::LOCATION,
                &format!("/v1/servers/{server}/uploads/{id}"),
            )
        }
        Err(hosting::Error::Invalid) => invalid(),
        Err(e) => hosting_error(e),
    }
}
/// `GET uploads/{id}` for a resource pack upload.
pub(super) fn upload_status(host: &NetworkHost, subject: &Subject, id: &str) -> Reply {
    match status_of(host, subject, id) {
        Ok(upload) => native(StatusCode::OK, upload_view(&upload)),
        Err(reply) => reply,
    }
}
/// `PUT uploads/{id}`: one chunk at `start` of `total`, in order.
pub(super) fn append(
    host: &NetworkHost,
    subject: &Subject,
    id: &str,
    (start, total): (u64, u64),
    bytes: &[u8],
) -> Reply {
    let reply = (|| {
        if bytes.len() > hosting::UPLOAD_CHUNK_BYTES {
            return Err(error(StatusCode::PAYLOAD_TOO_LARGE, "request_too_large"));
        }
        let upload = status_of(host, subject, id)?;
        if decimal(&upload.size) != Some(total) {
            return Err(error(StatusCode::BAD_REQUEST, "content_range_invalid"));
        }
        let key = derived(
            host,
            subject,
            "append",
            &[
                upload.id.as_bytes(),
                &start.to_be_bytes(),
                &Sha256::digest(bytes),
            ],
        );
        match host.resource_packs().upload_chunk(
            subject,
            &key,
            &hosting::UploadChunk {
                upload_id: upload.id.clone(),
                offset: start.to_string(),
                content_base64: STANDARD.encode(bytes),
            },
        ) {
            Ok(_) => {}
            // A gap, or bytes past the end.
            Err(hosting::Error::Conflict) => {
                return Err(error(StatusCode::CONFLICT, "upload_offset_conflict"));
            }
            Err(e) => return Err(hosting_error(e)),
        }
        let upload = status_of(host, subject, id)?;
        Ok(native(StatusCode::OK, upload_view(&upload)))
    })();
    reply.unwrap_or_else(|reply| reply)
}
/// `DELETE uploads/{id}` for a resource pack upload.
pub(super) fn cancel_upload(host: &NetworkHost, subject: &Subject, id: &str) -> Reply {
    let upload = match status_of(host, subject, id) {
        Ok(upload) => upload,
        Err(reply) => return reply,
    };
    let key = derived(host, subject, "cancel", &[upload.id.as_bytes()]);
    match host
        .resource_packs()
        .upload_cancel(subject, &key, &upload.id)
    {
        Ok(_) => no_content(),
        Err(hosting::Error::NotFound) => upload_not_found(),
        Err(e) => hosting_error(e),
    }
}
