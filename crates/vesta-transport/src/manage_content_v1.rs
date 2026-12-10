//! Native v1 content of one server (mods, plugins, resource packs, shaders
//! and datapacks), under `/v1/servers/{id}/content`.
//!
//! An item is named by its path, percent-encoded as one segment
//! (`content/mods%2Fsodium.jar`). Every change is one content change in the
//! server's operations collection (`content-<changeId>`): it applies at once
//! while the game is stopped (`200`) and waits for the game to stop while it
//! runs (`202`). Updates are planned, reviewed, then applied with the plan's
//! digest; the review is the confirmation. Success bodies are bare camelCase
//! JSON; refusals use management codes and the Host turns them into problem
//! details.
#![allow(
    clippy::result_large_err,
    reason = "early error replies are returned directly as HTTP responses"
)]
use super::*;
use sha2::{Digest, Sha256};
use std::sync::{LazyLock, Mutex};
use uuid::Uuid;
use vesta_control::{
    content::{ContentEntry, ContentKind, ContentMutation, Provider, ProviderClient},
    files::{ContentOperation, ContentOperationFilter, FileError, content_kind_of_path},
    identity::Subject,
};

/// The credential a Host-authorized worker accepts for its own subject.
const TRUSTED: &str = "trusted-worker";
const MAX_JSON_BYTES: usize = 64 * 1024;
/// Content changes carry this prefix in the operations collection.
pub(super) const OPERATION_PREFIX: &str = "content-";
/// A plan lasts ten minutes and is remembered 30 more, so applying it late
/// says it expired.
const PLAN_MS: i64 = 10 * 60 * 1000;
const KEEP_EXPIRED_MS: i64 = 30 * 60 * 1000;
const PLANS_PER_ACTOR: usize = 4;
const PLANS_PER_SERVER: usize = 32;
const MAX_UPDATES: usize = 32;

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
        (&Method::GET, ["content"]) if empty => call.list(),
        (&Method::POST, ["content"]) if simple => call.install(),
        (&Method::POST, ["content", "plans"]) if simple => call.plan(),
        (&Method::POST, ["content", "plans", id, "apply"]) if simple => call.apply(id),
        (&Method::GET, ["content", item]) if simple && empty => call.item(item),
        (&Method::PATCH, ["content", item]) if simple => call.toggle(item),
        (&Method::DELETE, ["content", item]) if simple && empty => call.remove(item),
        (&Method::POST, ["content", item, "identify"]) if simple => call.identify(item),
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
fn not_found() -> Reply {
    error(StatusCode::NOT_FOUND, "content_not_found")
}
/// File refusals with the native names clients branch on.
fn problem(e: FileError) -> Reply {
    match e {
        FileError::Conflict(Some(current)) => envelope(
            StatusCode::PRECONDITION_FAILED,
            json!({"error":{"code":"precondition_failed","currentSha256":current}}),
        ),
        // Another change to this item is already waiting.
        FileError::Conflict(None) => error(StatusCode::CONFLICT, "content_busy"),
        FileError::NotFound => not_found(),
        FileError::IntentsFull => error(StatusCode::CONFLICT, "content_queue_full"),
        FileError::IdempotencyConflict => error(StatusCode::CONFLICT, "idempotency_conflict"),
        other => super::files::file_error(other),
    }
}
fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}
fn hash(parts: &[&str]) -> String {
    let mut digest = Sha256::new();
    for part in parts {
        digest.update((part.len() as u64).to_be_bytes());
        digest.update(part.as_bytes());
    }
    format!("{:x}", digest.finalize())
}
fn sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}
/// A strong validator as sent in `If-Match`: the SHA-256, quoted or bare.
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
    if value.is_empty() || value.len() > 128 {
        return Err(invalid());
    }
    Ok(value)
}

/// An item id: the item's path with everything but unreserved characters
/// percent-encoded, so it is one path segment.
pub(super) fn item_id(path: &str) -> String {
    let mut out = String::with_capacity(path.len() + 8);
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}
/// The path an item id names, decoded once.
fn item_path(value: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(value.len());
    let mut input = value.bytes();
    while let Some(byte) = input.next() {
        if byte == b'%' {
            let a = (input.next()? as char).to_digit(16)?;
            let b = (input.next()? as char).to_digit(16)?;
            bytes.push((a * 16 + b) as u8);
        } else {
            bytes.push(byte);
        }
    }
    let text = String::from_utf8(bytes).ok()?;
    (!text.is_empty()
        && text.len() <= 1024
        && !text.chars().any(char::is_control)
        && vesta_control::files::RelativePath::parse(&text).is_ok())
    .then_some(text)
}

fn provider_view(value: &vesta_control::content::ContentProvider) -> Value {
    json!({"provider": value.provider, "projectId": value.project_id, "versionId": value.version_id})
}
fn kind_name(kind: ContentKind) -> &'static str {
    match kind {
        ContentKind::Mod => "mod",
        ContentKind::Plugin => "plugin",
        ContentKind::ResourcePack => "resource_pack",
        ContentKind::Shader => "shader",
        ContentKind::Datapack => "datapack",
    }
}
/// One inventory row.
fn item_view(item: &ContentEntry) -> Value {
    json!({
        "itemId": item_id(&item.path),
        "kind": kind_name(item.kind),
        "path": item.path,
        "filename": item.filename,
        "size": item.size,
        "enabled": item.enabled,
        "sha256": item.sha256,
        "provider": item.provider.as_ref().map(provider_view),
        "displayProvider": item.display_provider.as_ref().map(provider_view),
        "declared": item.declared.as_ref().map(|d| json!({
            "loader": d.loader, "side": d.side, "name": d.name,
            "version": d.version, "dependencies": d.dependencies,
        })),
        "modpackOwned": item.modpack_owned,
        "pending": item.pending,
        "pendingOperationId": item.pending_id.as_ref().map(|id| format!("{OPERATION_PREFIX}{id}")),
        "pendingError": item.pending_error,
    })
}

pub(super) fn operation_link(server: Uuid, id: &str) -> String {
    format!("/v1/servers/{server}/operations/{OPERATION_PREFIX}{id}")
}
/// One content change as an operation.
pub(super) fn operation(server: Uuid, change: &ContentOperation) -> Value {
    let state = match change.state.as_str() {
        "pending" => "queued",
        "applied" => "succeeded",
        _ => "cancelled",
    };
    let result = (state == "succeeded").then(|| {
        json!({
            "itemId": item_id(change.target.as_deref().unwrap_or(&change.path)),
            "trashId": change.trash_id,
            "trashPath": change.trash_path,
        })
    });
    json!({
        "operationId": format!("{OPERATION_PREFIX}{}", change.id),
        "kind": format!("content.{}", change.action),
        "state": state,
        "progressPercent": null,
        "cancelRequested": false,
        // A hint: the cancel request rechecks who may cancel.
        "cancellable": state == "queued",
        // Content changes keep no timestamps.
        "createdAtMs": null,
        "updatedAtMs": null,
        "finishedAtMs": null,
        "actor": {"principalId": change.principal},
        "summary": {
            "itemId": item_id(&change.path),
            "path": change.path,
            "contentKind": kind_name(change.kind),
            "provider": change.provider.as_ref().map(provider_view),
        },
        // A waiting change whose last attempt failed stays queued and is
        // tried again when the game next stops.
        "outcome": change.error.as_deref().map(|code| json!({"code": code})),
        "result": result,
        "links": {"self": operation_link(server, &change.id)},
    })
}
fn read_change(
    host: &NetworkHost,
    subject: &Subject,
    id: &str,
) -> Result<Option<ContentOperation>, Reply> {
    host.files()
        .content_operations(
            subject,
            ContentOperationFilter {
                states: &["pending", "applied", "cancelled"],
                newest: false,
                after: None,
                limit: 1,
                actor_me: false,
                id: Some(id),
                actions: &[],
            },
        )
        .map(|mut rows| rows.pop())
        .map_err(problem)
}
/// `200` with the change once applied, `202` (and `Location`) while it
/// waits for the game to stop.
fn change_reply(host: &NetworkHost, server: Uuid, subject: &Subject, id: &str) -> Reply {
    match read_change(host, subject, id) {
        Ok(Some(change)) => {
            let value = operation(server, &change);
            if change.state == "pending" {
                with_header(
                    native(StatusCode::ACCEPTED, value),
                    http::header::LOCATION,
                    &operation_link(server, &change.id),
                )
            } else {
                native(StatusCode::OK, value)
            }
        }
        Ok(None) => error(StatusCode::SERVICE_UNAVAILABLE, "temporarily_unavailable"),
        Err(reply) => reply,
    }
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
    /// What the server runs, for the inventory and install folders.
    fn target(&self) -> Result<(Option<String>, String), Reply> {
        let (family, version) = match self.host.software().map(|s| s.content_target()).transpose() {
            Ok(value) => value.unwrap_or((None, None)),
            Err(_) => {
                return Err(error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "software_state_unavailable",
                ));
            }
        };
        let version =
            version.unwrap_or_else(|| self.host.configuration().pack().minecraft_version().into());
        Ok((family, version))
    }
    /// `content.install`, then the path-scoped file capability, before any
    /// body or provider work (as the old routes admit).
    fn admit(&self, capability: Capability) -> Result<(), Reply> {
        self.host
            .management()
            .authorize(TRUSTED, Capability::ContentInstall, None)
            .map_err(management_error)?;
        self.host
            .files()
            .check_remote_surface(self.subject, &[capability])
            .map_err(problem)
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

    /// `GET content?view=&limit=&cursor=`: the inventory, paged. `view=summary`
    /// skips hashing and archive metadata, for a fast first paint.
    fn list(&self) -> Reply {
        let (mut view, mut limit, mut cursor) = (None, None, None);
        if let Some(query) = self.request.query {
            if query.is_empty() || query.len() > 512 {
                return invalid();
            }
            for field in query.split('&') {
                let Some((name, value)) = field.split_once('=') else {
                    return invalid();
                };
                let slot = match name {
                    "view" => &mut view,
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
        let summary = match view {
            None | Some("full") => false,
            Some("summary") => true,
            Some(_) => return invalid(),
        };
        let limit = match limit {
            None => 200,
            Some(value) => match value
                .parse::<usize>()
                .ok()
                .filter(|v| (1..=500).contains(v) && v.to_string() == value)
            {
                Some(limit) => limit,
                None => return invalid(),
            },
        };
        let (family, version) = match self.target() {
            Ok(target) => target,
            Err(reply) => return reply,
        };
        let world = match self.host.files().world(self.subject) {
            Ok(world) => world,
            Err(e) => return problem(e),
        };
        let inventory = match self.host.files().content_inventory_view(
            self.subject,
            family,
            version,
            &world,
            summary,
        ) {
            Ok(inventory) => inventory,
            Err(e) => return problem(e),
        };
        if !summary {
            // The machine identifies newly observed content in the background.
            self.host.files().identify_unknown_in_background(&inventory);
        }
        // A cursor is bound to the server, the view and the listed paths: a
        // file added, removed or renamed between pages makes it stale.
        let paths = inventory
            .items
            .iter()
            .map(|item| item.path.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let scope = format!(
            "{}.v1-content{}.",
            self.host.management().server_id(),
            if summary { "-s" } else { "" }
        );
        let listing = &hash(&[&scope, &paths])[..16];
        let offset = match cursor {
            None => 0,
            Some(value) => {
                let Some((offset, tag)) = value
                    .strip_prefix(&scope)
                    .and_then(|rest| rest.split_once('.'))
                    .and_then(|(offset, tag)| Some((offset.parse::<usize>().ok()?, tag)))
                else {
                    return invalid();
                };
                if tag != listing || offset > inventory.items.len() {
                    return error(StatusCode::CONFLICT, "cursor_stale");
                }
                offset
            }
        };
        let end = (offset + limit).min(inventory.items.len());
        let items = inventory.items[offset..end]
            .iter()
            .map(item_view)
            .collect::<Vec<_>>();
        let next = (end < inventory.items.len()).then(|| format!("{scope}{end}.{listing}"));
        let caps = &inventory.capabilities;
        native(
            StatusCode::OK,
            json!({
                "items": items,
                "next": next,
                "minecraftVersion": inventory.minecraft_version,
                "software": inventory.software,
                "deferredWrites": inventory.deferred_writes,
                "needsRestart": inventory.needs_restart,
                "truncated": inventory.truncated,
                "capabilities": {
                    "list": caps.list, "install": caps.install, "update": caps.update,
                    "remove": caps.remove, "toggle": caps.toggle, "cancel": caps.cancel,
                    "datapackToggleOffline": caps.datapack_toggle_offline,
                    "datapackToggleRunning": caps.datapack_toggle_running,
                    "modsSupported": caps.mods_supported,
                    "pluginsSupported": caps.plugins_supported,
                },
            }),
        )
    }

    /// `GET content/{itemId}`: one item in full, with its hash as the ETag.
    fn item(&self, item: &str) -> Reply {
        let Some(path) = item_path(item) else {
            return not_found();
        };
        let (family, version) = match self.target() {
            Ok(target) => target,
            Err(reply) => return reply,
        };
        let world = match self.host.files().world(self.subject) {
            Ok(world) => world,
            Err(e) => return problem(e),
        };
        match self
            .host
            .files()
            .content_item(self.subject, family, version, &world, &path)
        {
            Ok(Some((item, _))) => {
                let reply = native(StatusCode::OK, item_view(&item));
                match &item.sha256 {
                    Some(sha) => with_header(reply, http::header::ETAG, &format!("\"{sha}\"")),
                    None => reply,
                }
            }
            Ok(None) => not_found(),
            Err(e) => problem(e),
        }
    }

    /// `POST content` `{kind?, provider, projectId, versionId}`: download a
    /// provider's file and add it.
    fn install(&self) -> Reply {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields, rename_all = "camelCase")]
        struct Body {
            #[serde(default)]
            kind: ContentKind,
            provider: String,
            project_id: String,
            version_id: String,
        }
        if let Err(reply) = self.admit(Capability::FilesCreate) {
            return reply;
        }
        let key = match self.key("/v1/servers/content") {
            Ok(key) => key,
            Err(reply) => return reply,
        };
        let Some(body) = decode::<Body>(self.request.body) else {
            return invalid();
        };
        match super::content::install(
            self.host,
            self.subject,
            &key,
            super::content::Install {
                kind: body.kind,
                provider: body.provider,
                project_id: body.project_id,
                version_id: body.version_id,
                path: None,
                expected_sha256: None,
            },
            None,
            problem,
        ) {
            Ok(change) => change_reply(self.host, self.server(), self.subject, &change.id),
            Err(reply) => reply,
        }
    }

    /// The item a change names, checked against `If-Match` before anything
    /// is staged. A retry of a change already sent skips the check: the
    /// file has changed by then, and the receipt answers it.
    fn changing(
        &self,
        item: &str,
        intent: &str,
    ) -> Result<(String, ContentKind, String, String), Reply> {
        let path = item_path(item).ok_or_else(not_found)?;
        let kind = content_kind_of_path(&path).ok_or_else(not_found)?;
        let expected = validator(self.request.if_match)?.to_owned();
        let key = self.key(intent)?;
        let replay = self
            .host
            .files()
            .content_key_used(self.subject, &key)
            .map_err(problem)?;
        if !replay {
            if !sha256_hex(&expected) {
                return Err(envelope(
                    StatusCode::PRECONDITION_FAILED,
                    json!({"error":{"code":"precondition_failed","currentSha256":null}}),
                ));
            }
            let current = self
                .host
                .files()
                .content_sha256(self.subject, &path)
                .map_err(problem)?;
            if current != expected {
                return Err(envelope(
                    StatusCode::PRECONDITION_FAILED,
                    json!({"error":{"code":"precondition_failed","currentSha256":current}}),
                ));
            }
        }
        Ok((path, kind, expected, key))
    }

    /// `PATCH content/{itemId}` `{enabled}` with `If-Match: "<sha256>"`.
    /// A jar is renamed to or from `.disabled`; datapacks toggle through the
    /// world (`PATCH worlds/active/datapacks/{id}`).
    fn toggle(&self, item: &str) -> Reply {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Body {
            enabled: bool,
        }
        if let Err(reply) = self.admit(Capability::FilesRename) {
            return reply;
        }
        let Some(body) = decode::<Body>(self.request.body) else {
            return invalid();
        };
        let (path, kind, expected, key) = match self.changing(item, "/v1/servers/content/toggle") {
            Ok(parts) => parts,
            Err(reply) => return reply,
        };
        if kind == ContentKind::Datapack {
            return error(
                StatusCode::CONFLICT,
                "content_datapack_toggle_requires_world",
            );
        }
        let disabled = path.ends_with(".disabled");
        if disabled != body.enabled {
            return error(StatusCode::CONFLICT, "content_unchanged");
        }
        let mutation = if body.enabled {
            ContentMutation::Enable {
                kind,
                path,
                expected_sha256: expected,
            }
        } else {
            ContentMutation::Disable {
                kind,
                path,
                expected_sha256: expected,
            }
        };
        match self
            .host
            .files()
            .content_mutate(self.host.runtime(), self.subject, &key, mutation)
        {
            Ok(change) => change_reply(self.host, self.server(), self.subject, &change.id),
            Err(e) => problem(e),
        }
    }

    /// `DELETE content/{itemId}` with `If-Match: "<sha256>"`: the file goes
    /// to the trash (`result.trashId`), a datapack folder to `content-trash`
    /// (`result.trashPath`). Undo restores the trash entry, or cancels the
    /// change while it waits.
    fn remove(&self, item: &str) -> Reply {
        if let Err(reply) = self.admit(Capability::FilesDelete) {
            return reply;
        }
        let (path, kind, expected, key) = match self.changing(item, "/v1/servers/content/remove") {
            Ok(parts) => parts,
            Err(reply) => return reply,
        };
        match self.host.files().content_mutate(
            self.host.runtime(),
            self.subject,
            &key,
            ContentMutation::Remove {
                kind,
                path,
                expected_sha256: expected,
            },
        ) {
            Ok(change) => change_reply(self.host, self.server(), self.subject, &change.id),
            Err(e) => problem(e),
        }
    }

    /// `POST content/{itemId}/identify`: look the item's bytes up with the
    /// providers. `{provider}` (null when no provider knows it).
    fn identify(&self, item: &str) -> Reply {
        if let Err(e) = self
            .host
            .management()
            .authorize(TRUSTED, Capability::ContentInstall, None)
        {
            return management_error(e);
        }
        if !self.request.body.is_empty() && decode::<Empty>(self.request.body).is_none() {
            return invalid();
        }
        let Some(path) = item_path(item) else {
            return not_found();
        };
        match self.host.files().content_identify(self.subject, &path) {
            Ok(found) => native(
                StatusCode::OK,
                json!({"itemId": item, "provider": found.as_ref().map(provider_view)}),
            ),
            Err(e) => problem(e),
        }
    }

    /// `POST content/plans` `{updates: [{itemId, sha256, provider, projectId,
    /// versionId}]}`: what updating those items would do. Nothing changes.
    fn plan(&self) -> Reply {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Body {
            updates: Vec<UpdateBody>,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields, rename_all = "camelCase")]
        struct UpdateBody {
            item_id: String,
            sha256: String,
            provider: String,
            project_id: String,
            version_id: String,
        }
        if let Err(reply) = self.admit(Capability::FilesOverwrite) {
            return reply;
        }
        let Some(body) = decode::<Body>(self.request.body) else {
            return invalid();
        };
        if body.updates.is_empty() || body.updates.len() > MAX_UPDATES {
            return invalid();
        }
        let providers = vesta_control::content::UreqProviderClient::configured();
        let mut updates = Vec::with_capacity(body.updates.len());
        let mut changes = Vec::with_capacity(body.updates.len());
        for update in body.updates {
            let provider = match update.provider.as_str() {
                "modrinth" => Provider::Modrinth,
                "curseforge" => Provider::Curseforge,
                _ => return invalid(),
            };
            let valid_id = |v: &str| {
                !v.is_empty()
                    && v.len() <= 128
                    && v.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            };
            if !sha256_hex(&update.sha256)
                || !valid_id(&update.project_id)
                || !valid_id(&update.version_id)
            {
                return invalid();
            }
            let Some(path) = item_path(&update.item_id) else {
                return not_found();
            };
            let Some(kind) = content_kind_of_path(&path) else {
                return not_found();
            };
            if updates.iter().any(|u: &Update| u.path == path) {
                return invalid();
            }
            let current = match self.host.files().content_sha256(self.subject, &path) {
                Ok(current) => current,
                Err(e) => return problem(e),
            };
            if current != update.sha256 {
                return envelope(
                    StatusCode::PRECONDITION_FAILED,
                    json!({"error":{"code":"precondition_failed","itemId":item_id(&path),"currentSha256":current}}),
                );
            }
            let (filename, size) =
                match resolve(&providers, provider, &update.project_id, &update.version_id) {
                    Ok(source) => source,
                    Err(reply) => return reply,
                };
            changes.push(json!({
                "itemId": item_id(&path),
                "path": path,
                "contentKind": kind_name(kind),
                // The file keeps its name; its bytes are replaced and the old
                // ones go to the trash.
                "from": {"sha256": current},
                "to": {
                    "provider": update.provider,
                    "projectId": update.project_id,
                    "versionId": update.version_id,
                    "filename": filename,
                    "size": size.map(|s| s.to_string()),
                },
            }));
            updates.push(Update {
                path,
                kind,
                sha256: current,
                provider: update.provider,
                project_id: update.project_id,
                version_id: update.version_id,
            });
        }
        let server = self.server().to_string();
        let changes = Value::Array(changes);
        let digest = hash(&["v1-content-plan", &server, &changes.to_string()]);
        let id = Uuid::new_v4().to_string();
        let now = now_ms();
        let expires = now + PLAN_MS;
        let Ok(mut plans) = PLANS.lock() else {
            return error(StatusCode::SERVICE_UNAVAILABLE, "temporarily_unavailable");
        };
        plans.retain(|p| p.expires_ms.saturating_add(KEEP_EXPIRED_MS) > now);
        let oldest = |plans: &Vec<Stored>, actor: Option<&Subject>| {
            plans
                .iter()
                .enumerate()
                .filter(|(_, p)| p.server == server && actor.is_none_or(|a| p.actor == *a))
                .min_by_key(|(_, p)| p.created_ms)
                .map(|(i, _)| i)
        };
        while plans
            .iter()
            .filter(|p| p.server == server && p.actor == *self.subject)
            .count()
            >= PLANS_PER_ACTOR
        {
            let Some(i) = oldest(&plans, Some(self.subject)) else {
                break;
            };
            plans.remove(i);
        }
        while plans.iter().filter(|p| p.server == server).count() >= PLANS_PER_SERVER {
            let Some(i) = oldest(&plans, None) else {
                break;
            };
            plans.remove(i);
        }
        plans.push(Stored {
            server,
            actor: self.subject.clone(),
            id: id.clone(),
            digest: digest.clone(),
            created_ms: now,
            expires_ms: expires,
            updates,
            applied: None,
        });
        drop(plans);
        with_header(
            native(
                StatusCode::CREATED,
                json!({"planId": id, "digest": digest, "expiresAt": expires, "changes": changes}),
            ),
            http::header::ETAG,
            &format!("\"{digest}\""),
        )
    }

    /// `POST content/plans/{planId}/apply` with `If-Match: "<digest>"`:
    /// update exactly the reviewed items. Each is one content change.
    fn apply(&self, id: &str) -> Reply {
        if !self.request.body.is_empty() && decode::<Empty>(self.request.body).is_none() {
            return invalid();
        }
        if let Err(reply) = self.admit(Capability::FilesOverwrite) {
            return reply;
        }
        let digest = match validator(self.request.if_match) {
            Ok(digest) => digest.to_owned(),
            Err(reply) => return reply,
        };
        let server = self.server().to_string();
        let now = now_ms();
        let (updates, applied) = {
            let Ok(mut plans) = PLANS.lock() else {
                return error(StatusCode::SERVICE_UNAVAILABLE, "temporarily_unavailable");
            };
            match find_plan(&mut plans, &server, id, self.subject, &digest, now) {
                Ok(found) => found,
                Err((status, code)) => return error(status, code),
            }
        };
        let ids = match applied {
            Some(ids) => ids,
            None => {
                // One key per plan and item: applying again (or after a
                // failure part-way) returns the changes already made.
                let keys = (0..updates.len())
                    .map(|index| {
                        format!(
                            "http:{}",
                            hash(&[
                                "v1-content-plan-apply",
                                &server,
                                self.subject.principal.as_str(),
                                self.subject.device.as_str(),
                                id,
                                &index.to_string(),
                            ])
                        )
                    })
                    .collect::<Vec<_>>();
                // The items must still be what was reviewed, apart from those
                // an earlier, interrupted apply already changed.
                for (update, key) in updates.iter().zip(&keys) {
                    match self.host.files().content_key_used(self.subject, key) {
                        Ok(true) => continue,
                        Ok(false) => {}
                        Err(e) => return problem(e),
                    }
                    match self.host.files().content_sha256(self.subject, &update.path) {
                        Ok(current) if current == update.sha256 => {}
                        Ok(_) | Err(FileError::NotFound) => {
                            return error(StatusCode::PRECONDITION_FAILED, "plan_stale");
                        }
                        Err(e) => return problem(e),
                    }
                }
                let mut ids = Vec::with_capacity(updates.len());
                for (update, key) in updates.iter().zip(&keys) {
                    match super::content::install(
                        self.host,
                        self.subject,
                        key,
                        super::content::Install {
                            kind: update.kind,
                            provider: update.provider.clone(),
                            project_id: update.project_id.clone(),
                            version_id: update.version_id.clone(),
                            path: None,
                            expected_sha256: None,
                        },
                        Some((&update.path, &update.sha256)),
                        problem,
                    ) {
                        Ok(change) => ids.push(change.id),
                        Err(reply) => return reply,
                    }
                }
                if let Ok(mut plans) = PLANS.lock()
                    && let Some(plan) = plans
                        .iter_mut()
                        .find(|p| p.server == server && p.id == id && p.actor == *self.subject)
                {
                    plan.applied = Some(ids.clone());
                }
                ids
            }
        };
        let mut operations = Vec::with_capacity(ids.len());
        let mut waiting = false;
        for change in &ids {
            match read_change(self.host, self.subject, change) {
                Ok(Some(change)) => {
                    waiting |= change.state == "pending";
                    operations.push(operation(self.server(), &change));
                }
                Ok(None) => {}
                Err(reply) => return reply,
            }
        }
        native(
            if waiting {
                StatusCode::ACCEPTED
            } else {
                StatusCode::OK
            },
            json!({"planId": id, "operations": operations}),
        )
    }
}

#[derive(Clone)]
struct Update {
    path: String,
    kind: ContentKind,
    sha256: String,
    provider: String,
    project_id: String,
    version_id: String,
}
struct Stored {
    server: String,
    actor: Subject,
    id: String,
    digest: String,
    created_ms: i64,
    expires_ms: i64,
    updates: Vec<Update>,
    /// The content changes the plan's apply made.
    applied: Option<Vec<String>>,
}
/// Update plans live in the Agent's memory: short-lived, bounded, lost on
/// restart.
static PLANS: LazyLock<Mutex<Vec<Stored>>> = LazyLock::new(|| Mutex::new(Vec::new()));

/// A plan's updates, and the content changes an earlier apply made.
type FoundPlan = (Vec<Update>, Option<Vec<String>>);

/// The plan the caller made, if it can still be applied with `digest`. A
/// plan is only ever found by its maker; one past its life (and not
/// applied) has expired.
fn find_plan(
    plans: &mut Vec<Stored>,
    server: &str,
    id: &str,
    actor: &Subject,
    digest: &str,
    now: i64,
) -> Result<FoundPlan, (StatusCode, &'static str)> {
    plans.retain(|p| p.expires_ms.saturating_add(KEEP_EXPIRED_MS) > now);
    let plan = plans
        .iter()
        .find(|p| p.server == server && p.id == id && p.actor == *actor)
        .ok_or((StatusCode::NOT_FOUND, "plan_not_found"))?;
    if plan.applied.is_none() && plan.expires_ms <= now {
        return Err((StatusCode::GONE, "plan_expired"));
    }
    if plan.digest != digest {
        return Err((StatusCode::PRECONDITION_FAILED, "precondition_failed"));
    }
    Ok((plan.updates.clone(), plan.applied.clone()))
}

/// Tests plan against made-up provider files instead of the network.
#[cfg(test)]
pub(crate) static TEST_SOURCES: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// The file a provider version would install: its name and size.
fn resolve(
    providers: &vesta_control::content::UreqProviderClient,
    provider: Provider,
    project_id: &str,
    version_id: &str,
) -> Result<(String, Option<u64>), Reply> {
    #[cfg(test)]
    if TEST_SOURCES.load(std::sync::atomic::Ordering::SeqCst) {
        return Ok((format!("{project_id}-{version_id}.zip"), Some(42)));
    }
    match providers.resolve(provider, project_id, version_id) {
        Ok(source) => Ok((source.filename, source.expected_size)),
        Err(vesta_control::content::ContentError::ProviderNotConfigured) => Err(error(
            StatusCode::SERVICE_UNAVAILABLE,
            "content_provider_not_configured",
        )),
        Err(vesta_control::content::ContentError::InvalidRequest) => Err(invalid()),
        Err(_) => Err(error(
            StatusCode::BAD_GATEWAY,
            "content_pack_metadata_invalid",
        )),
    }
}

// ---- the operations collection ------------------------------------------

/// v1 operation kinds and the content actions they stand for.
pub(super) fn stored_kinds(kind: &str) -> Option<&'static [&'static str]> {
    Some(match kind {
        "content" => &[],
        "content.install" => &["install"],
        "content.update" => &["update"],
        "content.remove" => &["remove"],
        "content.enable" => &["enable"],
        "content.disable" => &["disable"],
        _ => return None,
    })
}
/// v1 operation states and the stored change states they stand for. A
/// content change is never running, failed or awaiting recovery.
fn stored_states(state: &str) -> Option<&'static [&'static str]> {
    Some(match state {
        "active" | "queued" => &["pending"],
        "finished" => &["applied", "cancelled"],
        "succeeded" => &["applied"],
        "cancelled" => &["cancelled"],
        _ if vesta_control::operations::valid_activity_state(state) => &[],
        _ => return None,
    })
}

/// The common list parameters of a job list in the operations collection.
pub(super) struct ListQuery<'a> {
    pub kind: &'a str,
    pub state: Option<&'a str>,
    pub actor_me: bool,
    pub newest: bool,
    pub limit: usize,
    pub cursor: Option<&'a str>,
    /// `workflow=` (automation runs only).
    pub workflow: Option<&'a str>,
}
pub(super) fn list_query(query: &str, workflow: bool) -> Option<ListQuery<'_>> {
    if query.len() > 700 {
        return None;
    }
    let mut parsed = ListQuery {
        kind: "",
        state: None,
        actor_me: false,
        newest: false,
        limit: 50,
        cursor: None,
        workflow: None,
    };
    let (mut kind, mut order, mut limit) = (false, false, false);
    for field in query.split('&') {
        let (name, value) = field.split_once('=')?;
        match name {
            "kind" if !kind => {
                kind = true;
                parsed.kind = value;
            }
            "state" if parsed.state.is_none() => parsed.state = Some(value),
            "actor" if !parsed.actor_me && value == "me" => parsed.actor_me = true,
            "order" if !order && matches!(value, "oldest" | "newest") => {
                order = true;
                parsed.newest = value == "newest";
            }
            "limit" if !limit => {
                limit = true;
                parsed.limit = value
                    .parse::<usize>()
                    .ok()
                    .filter(|v| (1..=100).contains(v) && v.to_string() == value)?;
            }
            "cursor" if parsed.cursor.is_none() => parsed.cursor = Some(value),
            "workflow" if workflow && parsed.workflow.is_none() => parsed.workflow = Some(value),
            _ => return None,
        }
    }
    kind.then_some(parsed)
}

/// `GET operations?kind=content…`: content changes in admission order, with
/// the journal's filters. Needs `content.install`.
pub(super) fn list_operations(host: &NetworkHost, server: Uuid, query: &str) -> Reply {
    let Some(query) = list_query(query, false) else {
        return invalid();
    };
    let Some(actions) = stored_kinds(query.kind) else {
        return invalid();
    };
    let states = match query.state {
        None => &["pending", "applied", "cancelled"][..],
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
        "{}.v1-content-ops{}.",
        host.management().server_id(),
        if query.newest { "-n" } else { "" }
    );
    let after = match query.cursor {
        None => None,
        Some(cursor) => match cursor
            .strip_prefix(&scope)
            .filter(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|v| v.parse::<i64>().ok())
        {
            Some(after) => Some(after),
            None => return invalid(),
        },
    };
    if states.is_empty() {
        // Still check who is asking before saying there is nothing.
        return match host
            .management()
            .authorize(TRUSTED, Capability::ContentInstall, None)
        {
            Ok(_) => native(StatusCode::OK, json!({"items": [], "next": null})),
            Err(e) => management_error(e),
        };
    }
    let mut rows = match host.files().content_operations(
        &subject,
        ContentOperationFilter {
            states,
            newest: query.newest,
            after,
            limit: query.limit + 1,
            actor_me: query.actor_me,
            id: None,
            actions,
        },
    ) {
        Ok(rows) => rows,
        Err(e) => return problem(e),
    };
    let more = rows.len() > query.limit;
    rows.truncate(query.limit);
    let next = more
        .then(|| rows.last())
        .flatten()
        .map(|row| format!("{scope}{}", row.seq));
    let items = rows
        .iter()
        .map(|row| operation(server, row))
        .collect::<Vec<_>>();
    native(StatusCode::OK, json!({"items": items, "next": next}))
}

/// A content change's id in the operations collection (`content-<uuid>`).
pub(super) fn owns(id: &str) -> Option<&str> {
    id.strip_prefix(OPERATION_PREFIX)
        .filter(|change| Uuid::parse_str(change).is_ok())
}
fn with_change(
    host: &NetworkHost,
    id: &str,
    then: impl FnOnce(&Subject, ContentOperation) -> Reply,
) -> Reply {
    let subject = match host.management().authenticate(TRUSTED) {
        Ok(subject) => subject,
        Err(e) => return management_error(e),
    };
    match read_change(host, &subject, id) {
        Ok(Some(change)) => then(&subject, change),
        Ok(None) => error(StatusCode::NOT_FOUND, "operation_not_found"),
        Err(reply) => reply,
    }
}
/// `GET operations/content-<changeId>`.
pub(super) fn get_operation(host: &NetworkHost, server: Uuid, id: &str) -> Reply {
    with_change(host, id, |_, change| {
        native(StatusCode::OK, operation(server, &change))
    })
}
/// `POST operations/content-<changeId>/cancel`: a waiting change is dropped
/// (`200`, cancelled). One that already applied has nothing left to stop
/// (`200`); one being written now cannot be stopped (`409`). The caller who
/// sent it, or a Host owner, may cancel it.
pub(super) fn cancel_operation(host: &NetworkHost, server: Uuid, id: &str) -> Reply {
    with_change(host, id, |subject, change| {
        if change.state != "pending" {
            return native(StatusCode::OK, operation(server, &change));
        }
        match host.files().content_cancel_v1(subject, id) {
            Ok(()) => get_operation(host, server, id),
            Err(FileError::Conflict(_)) => error(StatusCode::CONFLICT, "operation_not_cancellable"),
            Err(e) => problem(e),
        }
    })
}
/// `POST operations/content-<changeId>/resolve`: content changes never need
/// recovery.
pub(super) fn resolve_operation(host: &NetworkHost, id: &str) -> Reply {
    with_change(host, id, |_, _| {
        error(StatusCode::CONFLICT, "operation_not_recoverable")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use vesta_control::identity::{DeviceId, PrincipalId};

    fn subject(principal: &str) -> Subject {
        Subject {
            principal: PrincipalId::parse(principal).unwrap(),
            device: DeviceId::parse("bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb").unwrap(),
        }
    }
    fn stored(actor: &Subject, expires_ms: i64) -> Stored {
        Stored {
            server: "s".into(),
            actor: actor.clone(),
            id: "p".into(),
            digest: "d".into(),
            created_ms: 0,
            expires_ms,
            updates: vec![Update {
                path: "mods/a.jar".into(),
                kind: ContentKind::Mod,
                sha256: "0".repeat(64),
                provider: "modrinth".into(),
                project_id: "x".into(),
                version_id: "y".into(),
            }],
            applied: None,
        }
    }

    #[test]
    fn item_ids_are_one_segment_and_decode_once() {
        assert_eq!(item_id("mods/sodium 1.jar"), "mods%2Fsodium%201.jar");
        assert_eq!(
            item_path("mods%2Fsodium%201.jar").as_deref(),
            Some("mods/sodium 1.jar")
        );
        assert_eq!(
            item_path(&item_id("world/datapacks/a.zip")).as_deref(),
            Some("world/datapacks/a.zip")
        );
        // Encoded once: a `%25` stays a literal percent sign.
        assert_eq!(
            item_path("mods%2F100%25.jar").as_deref(),
            Some("mods/100%.jar")
        );
        for bad in [
            "",
            "%2",
            "%zz",
            "..%2Fx.jar",
            "mods%2F..%2F..%2Fx.jar",
            "%00",
        ] {
            assert_eq!(item_path(bad), None, "{bad}");
        }
    }

    #[test]
    fn plans_apply_only_for_their_maker_digest_and_life() {
        let me = subject("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa");
        let other = subject("cccccccc-cccc-4ccc-8ccc-cccccccccccc");
        let mut plans = vec![stored(&me, 1_000)];
        let find = |plans: &mut Vec<Stored>, actor: &Subject, digest: &str, now: i64| {
            find_plan(plans, "s", "p", actor, digest, now).map(|(_, applied)| applied)
        };
        assert_eq!(find(&mut plans, &me, "d", 10), Ok(None));
        assert_eq!(
            find(&mut plans, &me, "stale", 10),
            Err((StatusCode::PRECONDITION_FAILED, "precondition_failed"))
        );
        // Somebody else's plan is not there for them.
        assert_eq!(
            find(&mut plans, &other, "d", 10),
            Err((StatusCode::NOT_FOUND, "plan_not_found"))
        );
        // Past its life it says so, for a while, then it is gone.
        assert_eq!(
            find(&mut plans, &me, "d", 1_000),
            Err((StatusCode::GONE, "plan_expired"))
        );
        assert_eq!(
            find(&mut plans, &me, "d", 1_000 + KEEP_EXPIRED_MS),
            Err((StatusCode::NOT_FOUND, "plan_not_found"))
        );
        // An applied plan answers with what it did, even once expired.
        let mut plans = vec![Stored {
            applied: Some(vec!["c1".into()]),
            ..stored(&me, 1_000)
        }];
        assert_eq!(
            find(&mut plans, &me, "d", 2_000),
            Ok(Some(vec!["c1".into()]))
        );
    }

    #[test]
    fn operation_filters_map_to_stored_changes() {
        assert_eq!(stored_kinds("content"), Some(&[][..]));
        assert_eq!(stored_kinds("content.remove"), Some(&["remove"][..]));
        assert_eq!(stored_kinds("backup"), None);
        assert_eq!(stored_states("active"), Some(&["pending"][..]));
        assert_eq!(
            stored_states("finished"),
            Some(&["applied", "cancelled"][..])
        );
        // Valid journal states a content change never has match nothing.
        assert_eq!(stored_states("running"), Some(&[][..]));
        assert_eq!(stored_states("bogus"), None);
        assert!(owns("content-0b7c4c1e-6f0e-4a55-9a3c-2f7f0d6d7b10").is_some());
        assert!(owns("content-x").is_none());
        let query = list_query(
            "kind=content&state=active&actor=me&order=newest&limit=5",
            false,
        )
        .unwrap();
        assert_eq!(
            (
                query.kind,
                query.state,
                query.actor_me,
                query.newest,
                query.limit
            ),
            ("content", Some("active"), true, true, 5)
        );
        for bad in [
            "state=active",
            "kind=content&kind=content",
            "kind=content&limit=0",
            "kind=content&limit=05",
            "kind=content&actor=you",
            "kind=content&workflow=w",
        ] {
            assert!(list_query(bad, false).is_none(), "{bad}");
        }
    }
}
