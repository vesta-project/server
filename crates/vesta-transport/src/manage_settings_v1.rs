//! Native v1 settings documents of one server, under `/v1/servers/{id}`:
//! `appearance` (name, description, icons), `motd`, `sleep`, `eula`,
//! `properties`, `java` and `audit`. `sftp` stays the Host's: it answers 403
//! for everyone, as the old per-server route does.
//!
//! Each document has its own revision. Reads return it (and, where the
//! document is the whole reply, as a strong `ETag`); every write takes
//! `If-Match` with it: missing is `428`, stale is `412` with
//! `currentRevision`. A write sent again with the same `If-Match` and body
//! returns the first result where the document's store keeps receipts.
//! There are no confirmation tokens: the EULA is accepted only by a request
//! that says `accepted: true`, and security-weakening properties apply in one
//! request (the launcher warns while editing).
#![allow(
    clippy::result_large_err,
    reason = "early error replies are returned directly as HTTP responses"
)]
use super::backups_v1::{camel, snake};
use super::*;
use std::collections::BTreeMap;
use uuid::Uuid;
use vesta_control::{
    files::FileError,
    identity::{
        Subject,
        management::permissions::{
            AccessPatch, PermissionError, PermissionMutation, PermissionQuery,
            branding::{IconSource, MAX_ICON_BYTES, ServerPatch, icon_etag},
        },
    },
    motd::{Document, PublicInputs, State},
    software::{JavaTarget, SoftwareError},
};

/// The credential a Host-authorized worker accepts for its own subject.
const TRUSTED: &str = "trusted-worker";
const MAX_JSON_BYTES: usize = 64 * 1024;

pub(crate) struct Request<'a> {
    pub server: Uuid,
    pub method: &'a Method,
    /// The path after `/v1/servers/{id}/`.
    pub path: &'a str,
    pub query: Option<&'a str>,
    pub idempotency_key: Option<&'a str>,
    pub if_match: Option<&'a str>,
    pub if_none_match: Option<&'a str>,
    pub body: &'a [u8],
}

/// The caller's subject is already authorized for this server by the Host.
pub(crate) fn dispatch(host: &NetworkHost, request: Request<'_>) -> Reply {
    let subject = match host.management().authenticate(TRUSTED) {
        Ok(subject) => subject,
        Err(e) => return management_error(e),
    };
    let icon_put = request.method == Method::PUT && request.path == "appearance/icon";
    let limit = if icon_put {
        MAX_ICON_BYTES
    } else {
        MAX_JSON_BYTES
    };
    if request.body.len() > limit {
        return error(StatusCode::PAYLOAD_TOO_LARGE, "request_too_large");
    }
    if request.query.is_some() && request.path != "audit" {
        return invalid();
    }
    let call = Call {
        host,
        subject: &subject,
        request: &request,
    };
    let segments = request.path.split('/').collect::<Vec<_>>();
    let empty = request.body.is_empty();
    let mut reply = match (request.method, segments.as_slice()) {
        (&Method::GET, ["appearance"]) if empty => call.appearance(),
        (&Method::PATCH, ["appearance"]) => call.appearance_patch(),
        (&Method::GET, ["appearance", "icon"]) if empty => call.icon(),
        (&Method::PUT, ["appearance", "icon"]) => call.icon_put(),
        (&Method::DELETE, ["appearance", "icon"]) if empty => call.icon_delete(),
        (&Method::GET, ["appearance", "game-icon"]) if empty => call.game_icon(),
        (&Method::GET, ["motd"]) if empty => call.motd(),
        (&Method::PATCH, ["motd"]) => call.motd_patch(),
        (&Method::POST, ["motd", "preview"]) => call.motd_preview(),
        (&Method::GET, ["sleep"]) if empty => call.sleep(),
        (&Method::PATCH, ["sleep"]) => call.sleep_patch(),
        (&Method::GET, ["eula"]) if empty => call.eula(),
        (&Method::PUT, ["eula"]) => call.eula_put(),
        (&Method::GET, ["properties"]) if empty => call.properties(),
        (&Method::PATCH, ["properties"]) => call.properties_patch(),
        (&Method::GET, ["access-sources"]) if empty => call.access_sources(),
        (&Method::PATCH, ["access-sources"]) => call.patch_access_sources(),
        (&Method::GET, ["java"]) if empty => call.java(),
        (&Method::PUT, ["java"]) => call.java_put(),
        (&Method::POST, ["java", "download"]) => call.java_download(),
        // SFTP belongs to the Host, as on the old route: a worker never
        // exposes its own listener or keys, whoever asks.
        (_, ["sftp", ..]) => error(StatusCode::FORBIDDEN, "management_forbidden"),
        (&Method::GET, ["audit"]) if empty => call.audit(),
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
/// A document with its revision as the strong `ETag`.
fn document(value: Value) -> Reply {
    let tag = value["revision"].as_str().map(|r| format!("\"{r}\""));
    let mut reply = native(StatusCode::OK, value);
    if let Some(tag) = tag.and_then(|t| http::HeaderValue::from_str(&t).ok()) {
        reply.headers_mut().insert(http::header::ETAG, tag);
    }
    reply
}
fn no_content() -> Reply {
    response(StatusCode::NO_CONTENT, Vec::new(), "application/json")
}
fn precondition_required() -> Reply {
    error(StatusCode::PRECONDITION_REQUIRED, "precondition_required")
}
/// `412` naming the revision the caller should read again (when known).
fn stale(current: Option<String>) -> Reply {
    envelope(
        StatusCode::PRECONDITION_FAILED,
        json!({"error":{"code":"precondition_failed","currentRevision":current}}),
    )
}
fn settings_invalid() -> Reply {
    error(StatusCode::UNPROCESSABLE_ENTITY, "settings_invalid")
}
fn decimal(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 19
        && value.bytes().all(|b| b.is_ascii_digit())
        && (value == "0" || !value.starts_with('0'))
}
fn permission_problem(e: PermissionError) -> Reply {
    match e {
        PermissionError::SessionInvalid => {
            error(StatusCode::UNAUTHORIZED, "management_session_invalid")
        }
        PermissionError::Forbidden => error(StatusCode::FORBIDDEN, "management_forbidden"),
        PermissionError::InvalidRequest => invalid(),
        PermissionError::NotFound => error(StatusCode::NOT_FOUND, "icon_not_found"),
        PermissionError::PreconditionFailed | PermissionError::Conflict => stale(None),
        PermissionError::IdempotencyConflict => error(StatusCode::CONFLICT, "idempotency_conflict"),
        PermissionError::Saturated | PermissionError::Unavailable => {
            error(StatusCode::SERVICE_UNAVAILABLE, "temporarily_unavailable")
        }
    }
}
fn file_problem(e: FileError) -> Reply {
    match e {
        FileError::Conflict(current) => stale(current),
        FileError::InvalidPath => settings_invalid(),
        other => super::files::file_error(other),
    }
}
fn software_problem(e: SoftwareError) -> Reply {
    match e {
        SoftwareError::Forbidden => error(StatusCode::FORBIDDEN, "management_forbidden"),
        SoftwareError::InvalidRequest => invalid(),
        SoftwareError::RevisionConflict => stale(None),
        SoftwareError::Busy => error(StatusCode::CONFLICT, "software_busy"),
        SoftwareError::RecoveryRequired => {
            error(StatusCode::CONFLICT, "software_recovery_required")
        }
        SoftwareError::IdempotencyConflict => error(StatusCode::CONFLICT, "idempotency_conflict"),
        other => error(StatusCode::SERVICE_UNAVAILABLE, other.code()),
    }
}
/// A Minecraft lifecycle state named as the summary's `lifecycle` does.
fn state_name(name: &str) -> Option<State> {
    serde_json::from_value(json!(name)).ok()
}

impl Call<'_> {
    /// The validator in `If-Match`, unquoted.
    fn if_match(&self) -> Result<String, Reply> {
        let Some(value) = self.request.if_match else {
            return Err(precondition_required());
        };
        let value = value.trim();
        let value = value
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .unwrap_or(value);
        if value.is_empty() || value.len() > 128 || !value.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(stale(None));
        }
        Ok(value.to_owned())
    }
    /// A receipt key for a conditional write: the same intent, validator and
    /// body give the same key, so a retried request returns the first result.
    fn derived_key(&self, intent: &str) -> Result<String, Reply> {
        use sha2::{Digest, Sha256};
        let mut hash = Sha256::new();
        for part in [
            intent.as_bytes(),
            self.request.if_match.unwrap_or_default().as_bytes(),
            self.request.if_none_match.unwrap_or_default().as_bytes(),
            self.request.body,
        ] {
            hash.update((part.len() as u64).to_be_bytes());
            hash.update(part);
        }
        super::key(
            Some(&format!("v1-{:x}", hash.finalize())),
            self.host.management().server_id(),
            self.subject.device.as_str(),
            &format!("/v1/servers/settings/{intent}"),
        )
        .ok_or_else(invalid)
    }
    fn authorize(&self, capability: Capability) -> Result<(), Reply> {
        self.host
            .management()
            .authorize(TRUSTED, capability, None)
            .map(|_| ())
            .map_err(management_error)
    }

    // ---- appearance -------------------------------------------------------

    fn appearance_value(&self) -> Result<Value, Reply> {
        let management = self.host.management();
        let value = management
            .permission_query(TRUSTED, PermissionQuery::Server)
            .map_err(permission_problem)?;
        let pack = self.host.configuration().pack();
        let name = value["name"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| {
                self.host
                    .configuration()
                    .registry_name()
                    .unwrap_or_else(|| pack.name())
                    .to_owned()
            });
        let description = value["description"]
            .as_str()
            .or_else(|| pack.description())
            .map(str::to_owned);
        let icon = management
            .branding_icon(TRUSTED)
            .map_err(permission_problem)?
            .map(|bytes| icon_etag(&bytes).trim_matches('"').to_owned());
        Ok(json!({
            "revision": value["revision"],
            "name": name,
            "description": description,
            "iconSource": value["icon_source"],
            "iconRevision": icon,
        }))
    }
    /// `GET appearance`.
    fn appearance(&self) -> Reply {
        match self.appearance_value() {
            Ok(value) => document(value),
            Err(reply) => reply,
        }
    }
    /// `PATCH appearance` `{name?, description?, iconSource?}`.
    fn appearance_patch(&self) -> Reply {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields, rename_all = "camelCase")]
        struct Patch {
            name: Option<String>,
            description: Option<String>,
            icon_source: Option<IconSource>,
        }
        let Some(patch) = decode::<Patch>(self.request.body) else {
            return invalid();
        };
        if patch.name.is_none() && patch.description.is_none() && patch.icon_source.is_none() {
            return invalid();
        }
        let revision = match self.if_match() {
            Ok(revision) => revision,
            Err(reply) => return reply,
        };
        if !decimal(&revision) {
            return self.appearance_stale();
        }
        let key = match self.derived_key("appearance") {
            Ok(key) => key,
            Err(reply) => return reply,
        };
        let command = PermissionMutation::Server(ServerPatch {
            expected_revision: revision,
            name: patch.name,
            description: patch.description,
            icon_source: patch.icon_source,
        });
        match self
            .host
            .management()
            .permission_mutate(TRUSTED, &key, command)
        {
            Ok(_) => self.appearance(),
            Err(PermissionError::PreconditionFailed | PermissionError::Conflict) => {
                self.appearance_stale()
            }
            Err(e) => permission_problem(e),
        }
    }
    fn appearance_stale(&self) -> Reply {
        match self.appearance_value() {
            Ok(value) => stale(value["revision"].as_str().map(str::to_owned)),
            Err(reply) => reply,
        }
    }
    /// An image reply with its own strong validator and `304` on a match.
    fn image(&self, bytes: Vec<u8>) -> Reply {
        let etag = icon_etag(&bytes);
        let not_modified = self.request.if_none_match.is_some_and(|value| {
            value
                .split(',')
                .map(str::trim)
                .any(|tag| tag == "*" || tag.strip_prefix("W/").unwrap_or(tag) == etag)
        });
        let mut reply = if not_modified {
            response(StatusCode::NOT_MODIFIED, Vec::new(), "image/png")
        } else {
            response(StatusCode::OK, bytes, "image/png")
        };
        reply
            .headers_mut()
            .insert("etag", etag.parse().expect("hex ETag"));
        reply.headers_mut().insert(
            "cache-control",
            http::HeaderValue::from_static("private, no-cache"),
        );
        reply.headers_mut().insert(
            "x-content-type-options",
            http::HeaderValue::from_static("nosniff"),
        );
        reply
    }
    /// `GET appearance/icon`: the launcher icon, or `404 icon_not_found`.
    fn icon(&self) -> Reply {
        if self.request.if_match.is_some() {
            return invalid();
        }
        match self.host.management().branding_icon(TRUSTED) {
            Ok(Some(bytes)) => self.image(bytes),
            Ok(None) => error(StatusCode::NOT_FOUND, "icon_not_found"),
            Err(e) => permission_problem(e),
        }
    }
    /// `GET appearance/game-icon`: the icon Minecraft shows in the server list.
    fn game_icon(&self) -> Reply {
        if self.request.if_match.is_some() {
            return invalid();
        }
        if let Err(reply) = self.authorize(Capability::StatusView) {
            return reply;
        }
        match self.host.files().game_icon() {
            Ok(Some(bytes)) => self.image(bytes),
            Ok(None) => error(StatusCode::NOT_FOUND, "icon_not_found"),
            Err(_) => error(StatusCode::SERVICE_UNAVAILABLE, "temporarily_unavailable"),
        }
    }
    /// `PUT appearance/icon` with the image as the body (at most 256 KiB).
    /// `If-Match: "<iconRevision>"` replaces that icon; `If-None-Match: *`
    /// sets one where there is none.
    fn icon_put(&self) -> Reply {
        if self.request.body.is_empty() {
            return invalid();
        }
        let expected = match (self.request.if_match, self.request.if_none_match) {
            (Some(_), Some(_)) => return invalid(),
            (None, Some("*")) => None,
            (None, Some(_)) => return invalid(),
            (None, None) => return precondition_required(),
            (Some(_), None) => match self.if_match() {
                Ok(value) if super::files::hash(&value) => Some(format!("\"{value}\"")),
                Ok(_) => return self.icon_stale(),
                Err(reply) => return reply,
            },
        };
        let key = match self.derived_key("appearance/icon") {
            Ok(key) => key,
            Err(reply) => return reply,
        };
        match self.host.management().permission_mutate(
            TRUSTED,
            &key,
            PermissionMutation::PutIcon(expected, self.request.body.to_vec()),
        ) {
            Ok(value) => {
                let tag = value["etag"].as_str().unwrap_or_default().to_owned();
                let mut reply = native(
                    StatusCode::OK,
                    json!({"iconRevision": tag.trim_matches('"')}),
                );
                if let Ok(tag) = http::HeaderValue::from_str(&tag) {
                    reply.headers_mut().insert(http::header::ETAG, tag);
                }
                reply
            }
            Err(PermissionError::PreconditionFailed) => self.icon_stale(),
            Err(PermissionError::InvalidRequest) => {
                error(StatusCode::UNPROCESSABLE_ENTITY, "icon_invalid")
            }
            Err(e) => permission_problem(e),
        }
    }
    /// `DELETE appearance/icon` with `If-Match: "<iconRevision>"`.
    fn icon_delete(&self) -> Reply {
        if self.request.if_none_match.is_some() {
            return invalid();
        }
        let expected = match self.if_match() {
            Ok(value) if super::files::hash(&value) => format!("\"{value}\""),
            Ok(_) => return self.icon_stale(),
            Err(reply) => return reply,
        };
        let key = match self.derived_key("appearance/icon/delete") {
            Ok(key) => key,
            Err(reply) => return reply,
        };
        match self.host.management().permission_mutate(
            TRUSTED,
            &key,
            PermissionMutation::DeleteIcon(expected),
        ) {
            Ok(_) => no_content(),
            Err(PermissionError::PreconditionFailed) => self.icon_stale(),
            Err(e) => permission_problem(e),
        }
    }
    fn icon_stale(&self) -> Reply {
        match self.host.management().branding_icon(TRUSTED) {
            Ok(icon) => stale(icon.map(|b| icon_etag(&b).trim_matches('"').to_owned())),
            Err(e) => permission_problem(e),
        }
    }

    // ---- MOTD ---------------------------------------------------------------

    fn motd_value(&self) -> Result<(Value, Document), Reply> {
        let policy = self
            .host
            .runtime()
            .operations_service()
            .motd_policy(self.subject)
            .map_err(operation_error)?;
        let mut states = serde_json::Map::new();
        for (state, presentation) in &policy.document.states {
            states.insert(
                state.name().to_owned(),
                camel(serde_json::to_value(presentation).expect("presentation JSON")),
            );
        }
        let value = json!({
            "revision": policy.revision.unwrap_or(0).to_string(),
            "states": states,
            "normalIconPng": policy.document.normal_icon_png,
            "loginMessage": policy.document.login_message,
            "placeholders": vesta_control::motd::PLACEHOLDERS,
        });
        Ok((value, policy.document))
    }
    /// `GET motd`. `states` is keyed by lifecycle state, named as in the
    /// server summary's `lifecycle`.
    fn motd(&self) -> Reply {
        match self.motd_value() {
            Ok((value, _)) => document(value),
            Err(reply) => reply,
        }
    }
    /// The saved document with a patch's members applied: `states` merges by
    /// state (each given state replaced whole), the others replace.
    fn motd_merge(base: &Document, patch: Value) -> Option<Document> {
        let Value::Object(patch) = patch else {
            return None;
        };
        if patch.is_empty() {
            return None;
        }
        let mut merged = serde_json::to_value(base).ok()?;
        for (name, value) in patch {
            match name.as_str() {
                "states" => {
                    let Value::Object(states) = value else {
                        return None;
                    };
                    for (state, presentation) in states {
                        let state = state_name(&state)?;
                        merged["states"][state.name()] = snake(presentation)?;
                    }
                }
                "normalIconPng" => merged["normal_icon_png"] = value,
                "loginMessage" => merged["login_message"] = value,
                _ => return None,
            }
        }
        serde_json::from_value(merged).ok()
    }
    /// `PATCH motd` `{states?, normalIconPng?, loginMessage?}`.
    fn motd_patch(&self) -> Reply {
        let Some(patch) = decode::<Value>(self.request.body) else {
            return invalid();
        };
        let revision = match self.if_match() {
            Ok(revision) => revision,
            Err(reply) => return reply,
        };
        let (current, base) = match self.motd_value() {
            Ok(value) => value,
            Err(reply) => return reply,
        };
        if current["revision"].as_str() != Some(revision.as_str()) {
            return stale(current["revision"].as_str().map(str::to_owned));
        }
        let Some(document) = Self::motd_merge(&base, patch) else {
            return invalid();
        };
        if !document.valid() {
            return settings_invalid();
        }
        let expected = revision
            .parse::<i64>()
            .ok()
            .filter(|r| *r > 0 && decimal(&revision));
        match self.host.runtime().operations_service().set_motd_policy(
            self.subject,
            expected,
            document,
        ) {
            Ok(_) => self.motd(),
            Err(OperationError::Rejected {
                code: OperationErrorCode::SourceRevisionUnavailable,
                ..
            }) => match self.motd_value() {
                Ok((value, _)) => stale(value["revision"].as_str().map(str::to_owned)),
                Err(reply) => reply,
            },
            Err(OperationError::Rejected {
                code: OperationErrorCode::InvalidRequest,
                ..
            }) => settings_invalid(),
            Err(e) => operation_error(e),
        }
    }
    /// `POST motd/preview` `{state, document?}`: how the saved document, with
    /// `document`'s members applied as `PATCH motd` would, renders in that
    /// state. Nothing is saved.
    fn motd_preview(&self) -> Reply {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Preview {
            state: String,
            #[serde(default)]
            document: Option<Value>,
        }
        let Some(input) = decode::<Preview>(self.request.body) else {
            return invalid();
        };
        let Some(state) = state_name(&input.state) else {
            return invalid();
        };
        if self.request.if_match.is_some() {
            return invalid();
        }
        let (_, base) = match self.motd_value() {
            Ok(value) => value,
            Err(reply) => return reply,
        };
        let document = match input.document {
            None => base,
            Some(patch) => match Self::motd_merge(&base, patch) {
                Some(document) => document,
                None => return invalid(),
            },
        };
        // Preview uses public configuration examples, never administrative
        // errors, private paths or caller-supplied diagnostic text.
        let pack = self.host.configuration().pack();
        let name = vesta_control::identity::management::permissions::branding::stored_name(
            self.host.database(),
        );
        let minecraft = self.host.minecraft_version();
        let inputs = PublicInputs {
            server_name: name
                .as_deref()
                .or_else(|| self.host.configuration().registry_name())
                .unwrap_or_else(|| pack.name()),
            minecraft_version: &minecraft,
            pack_name: pack.name(),
            pack_version: pack.version(),
            loader_version: pack.loader().map_or("vanilla", |loader| loader.version()),
            ..PublicInputs::default()
        };
        match document.render(state, &inputs) {
            Ok(rendered) => {
                let mut value = camel(serde_json::to_value(rendered).expect("rendered JSON"));
                value["state"] = json!(state.name());
                native(
                    StatusCode::OK,
                    json!({"preview": value, "placeholders": vesta_control::motd::PLACEHOLDERS}),
                )
            }
            Err(_) => settings_invalid(),
        }
    }

    // ---- sleep ----------------------------------------------------------------

    fn sleep_view(&self) -> Result<vesta_control::sleep::PolicyView, Reply> {
        self.host
            .sleep()
            .policy(self.subject)
            .map_err(|code| match code {
                "sleep_forbidden" => error(StatusCode::FORBIDDEN, "management_forbidden"),
                code => error(StatusCode::SERVICE_UNAVAILABLE, code),
            })
    }
    fn sleep_value(view: &vesta_control::sleep::PolicyView) -> Value {
        let policy = &view.policy;
        json!({
            "revision": view.revision.to_string(),
            "enabled": policy.enabled,
            "offlineStatus": policy.offline_status,
            "wakeOnJoin": policy.wake_on_join,
            "idleSeconds": policy.idle_seconds,
            "warningSeconds": policy.warning_seconds,
            "startCooldownSeconds": policy.start_cooldown_seconds,
            "gamePortKnown": view.port_available,
            "blocker": camel(serde_json::to_value(&view.sleep_blocker).expect("blocker JSON")),
        })
    }
    /// `GET sleep`. Startup behaviour lives in the server's settings
    /// (`PATCH /v1/servers/{id}` `startup`), not here.
    fn sleep(&self) -> Reply {
        match self.sleep_view() {
            Ok(view) => document(Self::sleep_value(&view)),
            Err(reply) => reply,
        }
    }
    /// `PATCH sleep` `{enabled?, offlineStatus?, wakeOnJoin?, idleSeconds?,
    /// warningSeconds?, startCooldownSeconds?}`.
    fn sleep_patch(&self) -> Reply {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields, rename_all = "camelCase")]
        struct Patch {
            enabled: Option<bool>,
            offline_status: Option<bool>,
            wake_on_join: Option<bool>,
            idle_seconds: Option<u32>,
            warning_seconds: Option<u32>,
            start_cooldown_seconds: Option<u32>,
        }
        let Some(patch) = decode::<Patch>(self.request.body) else {
            return invalid();
        };
        if patch.enabled.is_none()
            && patch.offline_status.is_none()
            && patch.wake_on_join.is_none()
            && patch.idle_seconds.is_none()
            && patch.warning_seconds.is_none()
            && patch.start_cooldown_seconds.is_none()
        {
            return invalid();
        }
        let revision = match self.if_match() {
            Ok(revision) => revision,
            Err(reply) => return reply,
        };
        let view = match self.sleep_view() {
            Ok(view) => view,
            Err(reply) => return reply,
        };
        let Some(expected) = revision
            .parse::<i64>()
            .ok()
            .filter(|r| *r == view.revision && decimal(&revision))
        else {
            return stale(Some(view.revision.to_string()));
        };
        let mut policy = view.policy;
        if let Some(v) = patch.enabled {
            policy.enabled = v;
        }
        if let Some(v) = patch.offline_status {
            policy.offline_status = v;
        }
        if let Some(v) = patch.wake_on_join {
            policy.wake_on_join = v;
        }
        if let Some(v) = patch.idle_seconds {
            policy.idle_seconds = v;
        }
        if let Some(v) = patch.warning_seconds {
            policy.warning_seconds = v;
        }
        if let Some(v) = patch.start_cooldown_seconds {
            policy.start_cooldown_seconds = v;
        }
        match self.host.sleep().configure(self.subject, expected, policy) {
            Ok(view) => document(Self::sleep_value(&view)),
            Err("sleep_forbidden") => error(StatusCode::FORBIDDEN, "management_forbidden"),
            Err("sleep_policy_stale_revision") => match self.sleep_view() {
                Ok(view) => stale(Some(view.revision.to_string())),
                Err(reply) => reply,
            },
            Err("sleep_policy_invalid") => settings_invalid(),
            Err(code) => error(StatusCode::SERVICE_UNAVAILABLE, code),
        }
    }

    // ---- EULA ---------------------------------------------------------------

    /// `GET eula`: `{accepted, revision}`. `revision` is the file's SHA-256,
    /// or `absent` before there is one.
    fn eula(&self) -> Reply {
        match self.host.files().eula_document(self.subject) {
            Ok((accepted, revision)) => {
                document(json!({"accepted": accepted, "revision": revision}))
            }
            Err(e) => file_problem(e),
        }
    }
    /// `PUT eula` `{accepted}` with `If-Match`. Only this request records an
    /// answer, and only the one it carries.
    fn eula_put(&self) -> Reply {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Consent {
            accepted: bool,
        }
        let Some(input) = decode::<Consent>(self.request.body) else {
            return invalid();
        };
        let revision = match self.if_match() {
            Ok(revision) => revision,
            Err(reply) => return reply,
        };
        let key = match self.derived_key("eula") {
            Ok(key) => key,
            Err(reply) => return reply,
        };
        match self
            .host
            .files()
            .set_eula_if(self.subject, &key, input.accepted, &revision)
        {
            Ok(_) => self.eula(),
            Err(e) => file_problem(e),
        }
    }

    // ---- server.properties ----------------------------------------------------

    fn properties_value(&self) -> Result<Value, Reply> {
        let read = vesta_control::config::ServerPropertiesEditor::new(self.host.files())
            .read(self.subject)
            .map_err(file_problem)?;
        Ok(json!({"values": read["values"], "revision": read["sha256"]}))
    }
}

/// Enough properties PATCH admission for Host port preflight: body shape,
/// `If-Match`, and `config.edit`. Returns the requested `server-port` only
/// when the validator still matches the on-disk revision (a fresh write).
/// Replays and stale validators skip preflight and leave that to `dispatch`.
pub(crate) fn admit_properties_port(
    host: &NetworkHost,
    if_match: Option<&str>,
    body: &[u8],
) -> Result<Option<u16>, Reply> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Patch {
        values: BTreeMap<String, Value>,
    }
    let Some(patch) = decode::<Patch>(body) else {
        return Err(invalid());
    };
    if patch.values.is_empty() || patch.values.len() > 32 {
        return Err(invalid());
    }
    let subject = match host.management().authenticate(TRUSTED) {
        Ok(subject) => subject,
        Err(e) => return Err(management_error(e)),
    };
    let method = Method::PATCH;
    let server = Uuid::parse_str(host.management().server_id()).unwrap_or(Uuid::nil());
    let request = Request {
        server,
        method: &method,
        path: "properties",
        query: None,
        idempotency_key: None,
        if_match,
        if_none_match: None,
        body,
    };
    let call = Call {
        host,
        subject: &subject,
        request: &request,
    };
    let revision = call.if_match()?;
    if !super::files::hash(&revision) {
        return match call.properties_value() {
            Ok(value) => Err(stale(value["revision"].as_str().map(str::to_owned))),
            Err(reply) => Err(reply),
        };
    }
    call.authorize(Capability::ConfigEdit)?;
    let Some(port) = patch
        .values
        .get("server-port")
        .and_then(|value| {
            value
                .as_u64()
                .or_else(|| value.as_str()?.trim().parse().ok())
        })
        .and_then(|port| u16::try_from(port).ok())
        .filter(|port| *port > 0)
    else {
        return Ok(None);
    };
    let current = call.properties_value()?;
    if current["revision"].as_str() != Some(revision.as_str()) {
        // Stale or replayed validator: do not probe; `dispatch` decides.
        return Ok(None);
    }
    Ok(Some(port))
}

impl Call<'_> {
    /// `GET properties`: the typed values Vesta shows (secrets and unknown
    /// keys are not sent) and the file's SHA-256 as `revision`.
    fn properties(&self) -> Reply {
        match self.properties_value() {
            Ok(value) => document(value),
            Err(reply) => reply,
        }
    }
    /// `PATCH properties` `{values: {key: value}}` with `If-Match`. Applies in
    /// one request; the game reads it at its next start (`restartNeeded`).
    fn properties_patch(&self) -> Reply {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Patch {
            values: BTreeMap<String, Value>,
        }
        let Some(patch) = decode::<Patch>(self.request.body) else {
            return invalid();
        };
        if patch.values.is_empty() || patch.values.len() > 32 {
            return invalid();
        }
        let revision = match self.if_match() {
            Ok(revision) => revision,
            Err(reply) => return reply,
        };
        if !super::files::hash(&revision) {
            return match self.properties_value() {
                Ok(value) => stale(value["revision"].as_str().map(str::to_owned)),
                Err(reply) => reply,
            };
        }
        let key = match self.derived_key("properties") {
            Ok(key) => key,
            Err(reply) => return reply,
        };
        match vesta_control::config::ServerPropertiesEditor::new(self.host.files()).patch_now(
            self.subject,
            &key,
            patch.values,
            revision,
        ) {
            Ok(_) => match self.properties_value() {
                Ok(mut value) => {
                    value["restartNeeded"] = json!(true);
                    document(value)
                }
                Err(reply) => reply,
            },
            Err(e) => file_problem(e),
        }
    }

    fn access_document(&self, mut value: Value) -> Reply {
        let mut settings = camel(value["settings"].take());
        settings["revision"] = value["version"].take();
        document(settings)
    }

    fn access_sources(&self) -> Reply {
        match self
            .host
            .management()
            .permission_query(TRUSTED, PermissionQuery::Access)
        {
            Ok(value) => self.access_document(value),
            Err(error) => permission_problem(error),
        }
    }

    fn patch_access_sources(&self) -> Reply {
        if let Err(reply) = self.authorize(Capability::AccessSourcesManage) {
            return reply;
        }
        let expected = match self.if_match() {
            Ok(revision) => revision,
            Err(reply) => return reply,
        };
        let Some(Value::Object(body)) = decode::<Value>(self.request.body) else {
            return invalid();
        };
        if body.contains_key("expectedVersion") || body.contains_key("expected_version") {
            return invalid();
        }
        let Some(mut patch) = snake(Value::Object(body)) else {
            return invalid();
        };
        patch["expected_version"] = json!(expected);
        let Ok(patch) = serde_json::from_value::<AccessPatch>(patch) else {
            return invalid();
        };
        let key = match self.derived_key("access-sources") {
            Ok(key) => key,
            Err(reply) => return reply,
        };
        let service = self.host.management();
        match service.permission_mutate(TRUSTED, &key, PermissionMutation::Access(patch)) {
            Ok(value) => self.access_document(value),
            Err(PermissionError::PreconditionFailed) => stale(
                service
                    .permission_query(TRUSTED, PermissionQuery::Access)
                    .ok()
                    .and_then(|value| value["version"].as_str().map(str::to_owned)),
            ),
            Err(error) => permission_problem(error),
        }
    }

    // ---- Java -----------------------------------------------------------------

    fn java_service(&self) -> Result<&vesta_control::software::SoftwareHandle, Reply> {
        if let Err(e) = vesta_control::java::authorize(self.host.database(), self.subject) {
            return Err(software_problem(e));
        }
        self.host.software().ok_or_else(|| {
            error(
                StatusCode::SERVICE_UNAVAILABLE,
                "software_runtime_unavailable",
            )
        })
    }

    /// Queue the managed runtime download without changing the selected Java.
    fn java_download(&self) -> Reply {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Download {
            major: u32,
        }
        let Some(input) =
            decode::<Download>(self.request.body).filter(|input| (8..=99).contains(&input.major))
        else {
            return invalid();
        };
        if self.request.if_match.is_some() {
            return invalid();
        }
        let service = match self.java_service() {
            Ok(service) => service,
            Err(reply) => return reply,
        };
        let Some(key) = self.request.idempotency_key else {
            return error(StatusCode::BAD_REQUEST, "idempotency_key_required");
        };
        if !(16..=128).contains(&key.len()) {
            return invalid();
        }
        let Some(key) = super::key(
            Some(key),
            self.host.management().server_id(),
            self.subject.device.as_str(),
            "/v1/servers/java/download",
        ) else {
            return invalid();
        };
        match service.java_job(
            self.subject,
            None,
            Some((self.host.configuration().clone(), input.major)),
            &key,
        ) {
            Ok(job) => super::software_v1::accepted(
                self.request.server,
                &job,
                self.subject.principal.as_str(),
            ),
            Err(error) => software_problem(error),
        }
    }
    /// `GET java`: the runtimes on the Host, the selected one, and the
    /// software `revision` that `PUT java` takes in `If-Match`.
    fn java(&self) -> Reply {
        let service = match self.java_service() {
            Ok(service) => service,
            Err(reply) => return reply,
        };
        let (selected, status) = match (
            service.selected_java_path(self.subject),
            service.status(self.subject),
        ) {
            (Ok(selected), Ok(status)) => (selected, status),
            (Err(e), _) | (_, Err(e)) => return software_problem(e),
        };
        let config = self.host.configuration().clone();
        match super::hosting::run_async(self.host, async move {
            vesta_control::java::inventory(&config, &selected).await
        }) {
            Ok(inventory) => {
                let mut value = camel(serde_json::to_value(inventory).expect("inventory JSON"));
                value["revision"] = json!(status.revision.to_string());
                native(StatusCode::OK, value)
            }
            Err(e) => software_problem(e),
        }
    }
    /// `PUT java` `{runtime: {id} | {path} | {major}}` with `If-Match` on the
    /// software revision. Selecting runs as a software operation (`202`);
    /// `{major}` selects the managed runtime of that version, downloading it
    /// first when the Host does not have it yet.
    fn java_put(&self) -> Reply {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Runtime {
            id: Option<String>,
            path: Option<String>,
            major: Option<u32>,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Put {
            runtime: Runtime,
        }
        let Some(input) = decode::<Put>(self.request.body) else {
            return invalid();
        };
        let runtime = input.runtime;
        let given = [
            runtime.id.is_some(),
            runtime.path.is_some(),
            runtime.major.is_some(),
        ];
        if given.iter().filter(|g| **g).count() != 1
            || runtime.major.is_some_and(|m| !(8..=99).contains(&m))
        {
            return invalid();
        }
        let revision = match self.if_match() {
            Ok(revision) => revision,
            Err(reply) => return reply,
        };
        let service = match self.java_service() {
            Ok(service) => service,
            Err(reply) => return reply,
        };
        let current = match service.status(self.subject) {
            Ok(status) => status.revision,
            Err(e) => return software_problem(e),
        };
        let Some(expected) = revision
            .parse::<u64>()
            .ok()
            .filter(|r| *r == current && decimal(&revision))
        else {
            return stale(Some(current.to_string()));
        };
        let selected = match service.selected_java_path(self.subject) {
            Ok(selected) => selected,
            Err(e) => return software_problem(e),
        };
        let config = self.host.configuration().clone();
        let target = super::hosting::run_async(self.host, async move {
            use vesta_control::java;
            Ok(match (runtime.id, runtime.path, runtime.major) {
                (Some(id), _, _) => JavaTarget::Select(
                    java::select(&config, &selected, Some(&id), None)
                        .await?
                        .path
                        .into(),
                ),
                (_, Some(path), _) => JavaTarget::Select(
                    java::select(&config, &selected, None, Some(&path))
                        .await?
                        .path
                        .into(),
                ),
                (_, _, Some(major)) => {
                    let installed = java::inventory(&config, &selected)
                        .await?
                        .runtimes
                        .into_iter()
                        .find(|r| r.managed && r.major == major);
                    match installed {
                        Some(runtime) => JavaTarget::Select(runtime.path.into()),
                        None => JavaTarget::DownloadAndSelect(Box::new(config), major),
                    }
                }
                _ => return Err(SoftwareError::InvalidRequest),
            })
        });
        let target = match target {
            Ok(target) => target,
            Err(e) => return software_problem(e),
        };
        let key = match self.derived_key("java") {
            Ok(key) => key,
            Err(reply) => return reply,
        };
        match service.java_select_v1(self.subject, target, expected, &key) {
            Ok(job) => super::software_v1::accepted(
                self.request.server,
                &job,
                self.subject.principal.as_str(),
            ),
            Err(SoftwareError::RevisionConflict) => match service.status(self.subject) {
                Ok(status) => stale(Some(status.revision.to_string())),
                Err(e) => software_problem(e),
            },
            Err(e) => software_problem(e),
        }
    }

    // ---- audit ----------------------------------------------------------------

    /// `GET audit?cursor=&limit=`: the server's audit record, oldest first,
    /// with actors and targets redacted as for the old route.
    fn audit(&self) -> Reply {
        let server = self.host.management().server_id();
        let Some((after, limit)) = super::page(self.request.query, "v1-audit", server, 200) else {
            return invalid();
        };
        let Ok(after) = i64::try_from(after) else {
            return invalid();
        };
        let mut items =
            match self
                .host
                .runtime()
                .operations_service()
                .audit_notices(self.subject, after, limit)
            {
                Ok(items) => items,
                Err(e) => return operation_error(e),
            };
        let mut out = Vec::with_capacity(items.len());
        for item in &mut items {
            if let Err(e) = super::redact_actor(self.host, &mut item.actor) {
                return management_error(e);
            }
            if let Some(target) = &mut item.target {
                match super::redact_text(self.host, target) {
                    Ok(v) => *target = v,
                    Err(e) => return management_error(e),
                }
            }
            out.push(camel(json!({
                "at_ms": item.at_ms,
                "action": item.action,
                "outcome": item.outcome,
                "actor": &item.actor,
                "target": &item.target,
            })));
        }
        let next = (items.len() == limit)
            .then(|| {
                items
                    .last()
                    .map(|v| super::cursor(server, "v1-audit", &v.cursor))
            })
            .flatten();
        native(StatusCode::OK, json!({"items": out, "next": next}))
    }
}
