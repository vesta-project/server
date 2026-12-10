//! Native v1 pack of one server, under `/v1/servers/{id}/pack`.
//!
//! The client pack's draft is edited with its revision as the validator
//! (`If-Match: "<revision>"`), files reach the draft through the shared
//! uploads (`POST uploads` with a pack `purpose`), and an install is planned,
//! reviewed, then applied: `POST pack/plans` answers the plan and its digest,
//! and `POST pack/plans/{planId}/apply` with `If-Match: "<digest>"` runs
//! exactly that plan as a software operation. The review is the
//! confirmation: no token reaches the wire. Success bodies are bare camelCase
//! JSON; refusals use management codes and the Host turns them into problem
//! details.
#![allow(
    clippy::result_large_err,
    reason = "early error replies are returned directly as HTTP responses"
)]
use super::files::{decimal, hash as sha_hex, query};
use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use sha2::{Digest, Sha256};
use std::result::Result;
use uuid::Uuid;
use vesta_control::{
    identity::Subject,
    packs::{PackMutation, ReleaseError, workspace::*},
};

/// The credential a Host-authorized worker accepts for its own subject.
const TRUSTED: &str = "trusted-worker";
/// JSON bodies: a draft manifest, or a small file written inline.
const MAX_JSON_BYTES: usize = 2 * 1024 * 1024;
/// Pack upload ids carry this prefix, so the shared upload routes can tell
/// them from file uploads.
pub(super) const UPLOAD_PREFIX: &str = "pack-";
/// The largest chunk the pack staging accepts.
const CHUNK_BYTES: usize = 512 * 1024;
/// Upload purposes served here.
pub(super) const PURPOSES: [&str; 2] = ["packDraftFile", "packArchive"];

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
    let call = Call {
        host,
        subject: &subject,
        request: &request,
    };
    let reply = if request.body.len() > MAX_JSON_BYTES {
        error(StatusCode::PAYLOAD_TOO_LARGE, "request_too_large")
    } else {
        call.route()
    };
    finish(reply)
}

/// Native replies: no v3 envelope headers, and camelCase error extensions.
fn finish(mut reply: Reply) -> Reply {
    reply.headers_mut().remove("x-vesta-api-version");
    reply.headers_mut().remove("x-vesta-request-id");
    if reply.status().is_client_error() || reply.status().is_server_error() {
        let converted = match reply.body() {
            crate::ReplyBody::Bytes(bytes) => serde_json::from_slice::<Value>(bytes)
                .ok()
                .map(|value| serde_json::to_vec(&camel(value)).expect("JSON")),
            _ => None,
        };
        if let Some(bytes) = converted {
            let length = bytes.len();
            *reply.body_mut() = crate::ReplyBody::Bytes(bytes.into());
            reply
                .headers_mut()
                .insert(http::header::CONTENT_LENGTH, length.into());
        }
    }
    reply
}

fn invalid() -> Reply {
    error(StatusCode::BAD_REQUEST, "invalid_request")
}
fn native(status: StatusCode, value: Value) -> Reply {
    response(
        status,
        serde_json::to_vec(&camel(value)).expect("JSON"),
        "application/json",
    )
}
fn no_content() -> Reply {
    response(StatusCode::NO_CONTENT, Vec::new(), "application/json")
}
fn value(result: std::result::Result<impl serde::Serialize, ReleaseError>) -> Reply {
    match result {
        Ok(v) => match serde_json::to_value(v) {
            Ok(v) => native(StatusCode::OK, v),
            Err(_) => error(StatusCode::SERVICE_UNAVAILABLE, "temporarily_unavailable"),
        },
        Err(e) => pack_error(e),
    }
}
fn upload_not_found() -> Reply {
    error(StatusCode::NOT_FOUND, "upload_not_found")
}

/// snake_case keys to camelCase. The keys of a `files` map are paths and stay.
pub(super) fn camel(value: Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, value)| {
                    let opaque = key == "files"
                        && value
                            .as_object()
                            .is_some_and(|m| m.values().all(Value::is_string));
                    let mut upper = false;
                    let key = key
                        .chars()
                        .filter_map(|c| match c {
                            '_' => {
                                upper = true;
                                None
                            }
                            c if upper => {
                                upper = false;
                                Some(c.to_ascii_uppercase())
                            }
                            c => Some(c),
                        })
                        .collect::<String>();
                    (key, if opaque { value } else { camel(value) })
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.into_iter().map(camel).collect()),
        other => other,
    }
}
/// camelCase keys to the domain's snake_case. Request bodies carry no maps
/// keyed by user data, so every key is a field name.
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
/// A JSON object body in camelCase, as the domain's snake_case type.
fn body<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T, Reply> {
    let value = decode::<Value>(bytes).ok_or_else(invalid)?;
    serde_json::from_value(snake(value)).map_err(|_| invalid())
}
fn object(bytes: &[u8]) -> Result<serde_json::Map<String, Value>, Reply> {
    match decode::<Value>(bytes) {
        Some(Value::Object(map)) => Ok(map),
        _ => Err(invalid()),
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
/// A revision validator: a decimal.
fn revision_validator(value: Option<&str>) -> Result<String, Reply> {
    let value = validator(value)?;
    decimal(value).ok_or_else(invalid)?;
    Ok(value.to_owned())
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
        let simple = r.query.is_none();
        let bare = simple && r.body.is_empty() && r.if_match.is_none();
        match (r.method, segments.as_slice()) {
            (&Method::GET, ["pack"]) if bare => self.summary(),
            (&Method::PATCH, ["pack"]) if simple => self.patch_pack(),
            (&Method::GET, ["pack", "draft"]) if bare => self.draft(),
            (&Method::PATCH, ["pack", "draft"]) if simple => self.patch_draft(),
            (&Method::GET, ["pack", "draft", "files"]) if r.body.is_empty() => self.read_file(),
            (&Method::PUT, ["pack", "draft", "files"]) => self.write_file(),
            (&Method::DELETE, ["pack", "draft", "files"]) if r.body.is_empty() => self.trash_file(),
            (&Method::GET, ["pack", "draft", "icon"]) if bare => self.icon(),
            (&Method::PUT, ["pack", "draft", "icon"]) if simple => self.set_icon(),
            (&Method::POST, ["pack", "draft", "imports"]) if simple => self.import(),
            (&Method::POST, ["pack", "preview"]) if simple && r.if_match.is_none() => {
                self.preview()
            }
            (&Method::GET, ["pack", "releases"]) if bare => self.history(),
            (&Method::POST, ["pack", "releases"]) if simple => self.publish(),
            (&Method::POST, ["pack", "releases", "provider"]) if simple => self.publish_provider(),
            (&Method::GET, ["pack", "link"]) if bare => self.link(),
            (&Method::GET, ["pack", "link", "updates"]) if bare => self.link_updates(),
            (&Method::DELETE, ["pack", "link"]) if r.body.is_empty() && r.if_match.is_none() => {
                self.unlink()
            }
            (&Method::POST, ["pack", "plans"]) if simple && r.if_match.is_none() => self.plan(),
            (&Method::POST, ["pack", "plans", id, "apply"]) if simple => self.apply(id),
            (&Method::GET, ["pack", "suggestions"]) if bare => self.suggestions(),
            (&Method::POST, ["uploads", id, "inspect"]) if simple && r.if_match.is_none() => {
                self.inspect(id)
            }
            _ => invalid(),
        }
    }

    fn authorize(&self, capability: Capability) -> Result<(), Reply> {
        self.host
            .management()
            .authorize(TRUSTED, capability, None)
            .map(|_| ())
            .map_err(management_error)
    }
    fn workspace(&self) -> Result<PackWorkspace, Reply> {
        self.authorize(Capability::PackEdit)?;
        PackWorkspace::open(self.host.database())
            .map(|w| w.with_download_settings(self.host.configuration().downloads()))
            .map_err(pack_error)
    }
    /// The software family and Minecraft version the pack targets.
    fn target(&self) -> Result<(Option<String>, String), Reply> {
        match self.host.software().map(|s| s.content_target()).transpose() {
            Ok(v) => {
                let (family, mc) = v.unwrap_or_default();
                let mc = mc
                    .unwrap_or_else(|| self.host.configuration().pack().minecraft_version().into());
                Ok((family, mc))
            }
            Err(_) => Err(error(
                StatusCode::SERVICE_UNAVAILABLE,
                "software_state_unavailable",
            )),
        }
    }
    /// A replay key bound to this server, the caller and what the request
    /// changes: the same request against the same validator is the same
    /// change, so a retry returns the first result.
    fn key(&self, intent: &str, parts: &[&[u8]]) -> String {
        let mut digest = Sha256::new();
        for part in [
            self.host.management().server_id().as_bytes(),
            self.subject.principal.as_str().as_bytes(),
            self.subject.device.as_str().as_bytes(),
            b"v1-pack",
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
    fn providers(&self) -> vesta_control::content::UreqProviderClient {
        vesta_control::content::UreqProviderClient::configured()
    }
    /// What the server runs now, for suggestions and publication checks.
    fn mismatches(
        &self,
        workspace: &PackWorkspace,
        family: Option<String>,
        mc: &str,
    ) -> Result<Vec<PackSuggestion>, Reply> {
        let world = self
            .host
            .files()
            .world(self.subject)
            .map_err(super::files::file_error)?;
        let inventory = self
            .host
            .files()
            .content_inventory(self.subject, family, mc.to_owned(), &world)
            .map_err(super::files::file_error)?;
        workspace
            .server_mismatches(
                self.subject,
                mc,
                &inventory.items,
                inventory.truncated,
                &self.providers(),
            )
            .map_err(pack_error)
    }

    // --- Summary ---------------------------------------------------------

    /// The summary, exactly as `GET pack` serves it (its ETag is this body's hash).
    /// `release` is the latest published release (what `POST pack/releases`
    /// and `minimumRelease` are checked against); `offeredRelease` is the one
    /// players are offered now, or null when the client pack is off.
    fn summary_value(&self) -> Result<Value, Reply> {
        self.authorize(Capability::StatusView)?;
        let releases = self.host.releases();
        let offered = releases
            .offered()
            .map_err(|_| error(StatusCode::SERVICE_UNAVAILABLE, "temporarily_unavailable"))?;
        let current = releases.current().map_err(pack_error)?;
        // Reading the client pack needs `pack.edit`; without it only that
        // member is withheld.
        let client = match self
            .host
            .management()
            .authorize(TRUSTED, Capability::PackEdit, None)
        {
            Ok(_) => {
                let workspace = PackWorkspace::open(self.host.database()).map_err(pack_error)?;
                let config = workspace
                    .client_pack(self.subject, current.is_some())
                    .map_err(pack_error)?;
                serde_json::to_value(config).map_err(|_| invalid())?
            }
            Err(_) => Value::Null,
        };
        Ok(json!({
            "status": if current.is_some() { "published" } else { "unpublished" },
            "release": current.as_ref().map_or(0, |v| v.revision()).to_string(),
            "minimumRelease": current.as_ref().map_or(0, |v| v.minimum_revision()).to_string(),
            "offeredRelease": offered.as_ref().map(|v| v.revision().to_string()),
            "clientMode": camel(client),
        }))
    }
    fn summary(&self) -> Reply {
        match self.summary_value() {
            Ok(value) => {
                let bytes = serde_json::to_vec(&camel(value)).expect("JSON");
                let tag = format!("\"{:x}\"", Sha256::digest(&bytes));
                let mut reply = response(StatusCode::OK, bytes, "application/json");
                if let Ok(tag) = http::HeaderValue::from_str(&tag) {
                    reply.headers_mut().insert(http::header::ETAG, tag);
                }
                reply
            }
            Err(reply) => reply,
        }
    }
    /// `PATCH pack` `{clientMode}` or `{minimumRelease}` with `If-Match` the
    /// summary's ETag. One member per request: each is its own write.
    fn patch_pack(&self) -> Reply {
        let given = match validator(self.request.if_match) {
            Ok(given) => given.to_owned(),
            Err(reply) => return reply,
        };
        let fields = match object(self.request.body) {
            Ok(fields) if fields.len() == 1 => fields,
            Ok(_) => return invalid(),
            Err(reply) => return reply,
        };
        let current = match self.summary_value() {
            Ok(value) => value,
            Err(reply) => return reply,
        };
        let tag = format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(&camel(current.clone())).expect("JSON"))
        );
        if tag != given {
            return error(StatusCode::PRECONDITION_FAILED, "precondition_failed");
        }
        let release = current["release"]
            .as_str()
            .and_then(decimal)
            .unwrap_or_default();
        if let Some(mode) = fields.get("clientMode") {
            let Ok(config) = serde_json::from_value::<ClientPackConfig>(snake(mode.clone())) else {
                return invalid();
            };
            let workspace = match self.workspace() {
                Ok(w) => w,
                Err(reply) => return reply,
            };
            let key = self.key("client-mode", &[given.as_bytes(), self.request.body]);
            if let Err(e) = workspace.set_client_pack(self.subject, &key, &config) {
                return pack_error(e);
            }
        } else if let Some(minimum) = fields.get("minimumRelease") {
            let Some(minimum) = minimum.as_str().and_then(revision) else {
                return invalid();
            };
            if let Err(reply) = self.authorize(Capability::PackForceUpdate) {
                return reply;
            }
            let key = self.key("minimum", &[given.as_bytes(), self.request.body]);
            let mutation = match PackMutation::minimum(key, release, minimum) {
                Ok(m) => m,
                Err(e) => return pack_error(e),
            };
            let releases = self.host.releases();
            let done = match releases.remote_outcome(self.subject, &mutation) {
                Ok(Some(done)) => Ok(done),
                Ok(None) => releases.minimum_remote(self.subject, release, minimum, &mutation),
                Err(e) => Err(e),
            };
            if let Err(e) = done {
                return pack_error(e);
            }
        } else {
            return invalid();
        }
        self.summary()
    }

    // --- Draft -----------------------------------------------------------

    /// `GET pack/draft`: the workspace view. `draft.revision` is the
    /// validator the draft's changes take in `If-Match`.
    fn draft(&self) -> Reply {
        let (workspace, (_, mc)) = match self.workspace().and_then(|w| Ok((w, self.target()?))) {
            Ok(v) => v,
            Err(reply) => return reply,
        };
        value(workspace.view(self.subject, &mc, self.host.releases()))
    }
    fn draft_reply(draft: std::result::Result<PackDraft, ReleaseError>) -> Reply {
        match draft {
            Ok(draft) => {
                let tag = format!("\"{}\"", draft.revision);
                let mut reply = value(Ok::<_, ReleaseError>(draft));
                if let Ok(tag) = http::HeaderValue::from_str(&tag) {
                    reply.headers_mut().insert(http::header::ETAG, tag);
                }
                reply
            }
            Err(e) => pack_error(e),
        }
    }
    /// The draft's edit context: the workspace, the target version and the
    /// revision the caller read (`If-Match`).
    fn editing(&self) -> Result<(PackWorkspace, String, String), Reply> {
        let expected = revision_validator(self.request.if_match)?;
        let workspace = self.workspace()?;
        let (_, mc) = self.target()?;
        Ok((workspace, mc, expected))
    }
    /// `PATCH pack/draft`: replace the named manifest members.
    fn patch_draft(&self) -> Reply {
        const MEMBERS: [&str; 10] = [
            "name",
            "summary",
            "icon",
            "displayVersion",
            "minecraftVersion",
            "loader",
            "loaderVersion",
            "entries",
            "overrideFiles",
            "modpackLink",
        ];
        let (workspace, mc, expected) = match self.editing() {
            Ok(v) => v,
            Err(reply) => return reply,
        };
        let fields = match object(self.request.body) {
            Ok(fields) if !fields.is_empty() => fields,
            Ok(_) => return invalid(),
            Err(reply) => return reply,
        };
        if fields.keys().any(|k| !MEMBERS.contains(&k.as_str())) {
            return invalid();
        }
        let members = fields
            .into_iter()
            .map(|(name, member)| (snake_key(&name), snake(member)))
            .collect::<serde_json::Map<_, _>>();
        // The request is the change: a retry returns the first result.
        let key = self.key("draft", &[expected.as_bytes(), self.request.body]);
        Self::draft_reply(workspace.patch_draft_v1(self.subject, &mc, &key, &expected, &members))
    }
    /// `root` and `path` of a draft file.
    fn file_params(&self) -> Result<(String, String), Reply> {
        let params = query(self.request.query, &["root", "path"]).ok_or_else(invalid)?;
        match (params.get("root"), params.get("path")) {
            (Some(root), Some(path)) if !root.is_empty() && !path.is_empty() => {
                Ok((root.clone(), path.clone()))
            }
            _ => Err(invalid()),
        }
    }
    /// `GET pack/draft/files?root=&path=`: one override file's bytes.
    fn read_file(&self) -> Reply {
        if self.request.if_match.is_some() {
            return invalid();
        }
        let (root, path) = match self.file_params() {
            Ok(v) => v,
            Err(reply) => return reply,
        };
        let (workspace, (_, mc)) = match self.workspace().and_then(|w| Ok((w, self.target()?))) {
            Ok(v) => v,
            Err(reply) => return reply,
        };
        // A read names the revision it reads; retry if an edit lands in between.
        for _ in 0..3 {
            let draft = match workspace.read(self.subject, &mc) {
                Ok(draft) => draft,
                Err(e) => return pack_error(e),
            };
            match workspace.file_read(
                self.subject,
                &mc,
                &FileRead {
                    root: root.clone(),
                    path: path.clone(),
                    expected_revision: draft.revision,
                },
            ) {
                Err(ReleaseError::Conflict) => continue,
                other => return value(other),
            }
        }
        error(StatusCode::CONFLICT, "pack_draft_busy")
    }
    /// `PUT pack/draft/files?root=&path=` with `If-Match: "<revision>"`:
    /// `{contentBase64}`, `{uploadId}` (a finished `packDraftFile` upload),
    /// `{sha256}` (bytes already in the draft), `{type:"folder"}` or
    /// `{from}` (move the file at `from` here).
    fn write_file(&self) -> Reply {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Put {
            #[serde(default)]
            content_base64: Option<String>,
            #[serde(default)]
            upload_id: Option<String>,
            #[serde(default)]
            sha256: Option<String>,
            #[serde(default, rename = "type")]
            kind: Option<String>,
            #[serde(default)]
            from: Option<String>,
        }
        let (root, path) = match self.file_params() {
            Ok(v) => v,
            Err(reply) => return reply,
        };
        let (workspace, mc, expected) = match self.editing() {
            Ok(v) => v,
            Err(reply) => return reply,
        };
        let input = match body::<Put>(self.request.body) {
            Ok(input) => input,
            Err(reply) => return reply,
        };
        let change = match (
            input.content_base64,
            input.upload_id,
            input.sha256,
            input.kind.as_deref(),
            input.from,
        ) {
            (Some(content_base64), None, None, None, None) => FileOperation::Write {
                root,
                path,
                content_base64,
            },
            (None, Some(id), None, None, None) => {
                let receipt = match finish_upload(self.host, self.subject, &workspace, &id, false) {
                    Ok(receipt) => receipt,
                    Err(reply) => return reply,
                };
                FileOperation::Attach {
                    root,
                    path,
                    sha256: receipt.sha256,
                }
            }
            (None, None, Some(sha256), None, None) if sha_hex(&sha256) => {
                FileOperation::Attach { root, path, sha256 }
            }
            (None, None, None, Some("folder"), None) => FileOperation::Mkdir { root, path },
            (None, None, None, None, Some(from)) if !from.is_empty() => FileOperation::Rename {
                root,
                path: from,
                destination: path,
            },
            _ => return invalid(),
        };
        let key = self.key(
            "file",
            &[
                expected.as_bytes(),
                self.request.query.unwrap_or_default().as_bytes(),
                self.request.body,
            ],
        );
        Self::draft_reply(workspace.file_mutate(
            self.subject,
            &mc,
            &key,
            &FileMutation {
                expected_revision: expected,
                change,
            },
        ))
    }
    /// `DELETE pack/draft/files?root=&path=` with `If-Match`: to the draft's trash.
    fn trash_file(&self) -> Reply {
        let (root, path) = match self.file_params() {
            Ok(v) => v,
            Err(reply) => return reply,
        };
        let (workspace, mc, expected) = match self.editing() {
            Ok(v) => v,
            Err(reply) => return reply,
        };
        let key = self.key(
            "trash",
            &[
                expected.as_bytes(),
                self.request.query.unwrap_or_default().as_bytes(),
            ],
        );
        Self::draft_reply(workspace.file_mutate(
            self.subject,
            &mc,
            &key,
            &FileMutation {
                expected_revision: expected,
                change: FileOperation::Trash { root, path },
            },
        ))
    }
    /// `GET pack/draft/icon`: `{mimeType, contentBase64}`, or 404.
    fn icon(&self) -> Reply {
        let (workspace, (_, mc)) = match self.workspace().and_then(|w| Ok((w, self.target()?))) {
            Ok(v) => v,
            Err(reply) => return reply,
        };
        match workspace.icon(self.subject, &mc) {
            Ok(Some(icon)) => value(Ok::<_, ReleaseError>(icon)),
            Ok(None) => error(StatusCode::NOT_FOUND, "pack_icon_not_found"),
            Err(e) => pack_error(e),
        }
    }
    /// `PUT pack/draft/icon` with `If-Match`: `{contentBase64}` (PNG or JPEG,
    /// up to 256 KiB) or `{uploadId}`. `PATCH pack/draft {icon:null}` clears it.
    fn set_icon(&self) -> Reply {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Icon {
            #[serde(default)]
            content_base64: Option<String>,
            #[serde(default)]
            upload_id: Option<String>,
        }
        let (workspace, mc, expected) = match self.editing() {
            Ok(v) => v,
            Err(reply) => return reply,
        };
        let input = match body::<Icon>(self.request.body) {
            Ok(input) => input,
            Err(reply) => return reply,
        };
        let sha256 = match (input.content_base64, input.upload_id) {
            (Some(content_base64), None) => {
                let key = self.key("icon-bytes", &[self.request.body]);
                match workspace.upload(self.subject, &key, &UploadRequest { content_base64 }) {
                    Ok(sha) => sha,
                    Err(e) => return pack_error(e),
                }
            }
            (None, Some(id)) => {
                match finish_upload(self.host, self.subject, &workspace, &id, false) {
                    Ok(receipt) => receipt.sha256,
                    Err(reply) => return reply,
                }
            }
            _ => return invalid(),
        };
        let mut members = serde_json::Map::new();
        members.insert("icon".into(), json!(sha256));
        let key = self.key("icon", &[expected.as_bytes(), self.request.body]);
        Self::draft_reply(workspace.patch_draft_v1(self.subject, &mc, &key, &expected, &members))
    }
    /// `POST pack/draft/imports` with `If-Match`: bring content into the draft.
    fn import(&self) -> Reply {
        let (workspace, mc, expected) = match self.editing() {
            Ok(v) => v,
            Err(reply) => return reply,
        };
        let mut fields = match object(self.request.body) {
            Ok(fields) => fields,
            Err(reply) => return reply,
        };
        let Some(Value::String(source)) = fields.remove("source") else {
            return invalid();
        };
        let rest = snake(Value::Object(fields));
        let key = self.key("import", &[expected.as_bytes(), self.request.body]);
        let parse = |mut rest: Value, tag: &str| -> Result<ImportRequest, Reply> {
            rest["source"] = json!(tag);
            rest["expected_revision"] = json!(expected);
            serde_json::from_value(rest).map_err(|_| invalid())
        };
        let draft = match source.as_str() {
            "provider" | "unlink" | "published" => match parse(rest, &source) {
                Ok(input) => workspace.import(
                    self.subject,
                    &mc,
                    &key,
                    &input,
                    self.host.releases(),
                    &self.providers(),
                ),
                Err(reply) => return reply,
            },
            "upload" => {
                let Some(id) = rest.get("upload_id").and_then(Value::as_str) else {
                    return invalid();
                };
                if rest.as_object().is_some_and(|m| m.len() != 1) {
                    return invalid();
                }
                if let Err(reply) = finish_upload(self.host, self.subject, &workspace, id, true) {
                    return reply;
                }
                let input = ImportRequest::UploadedArchive {
                    expected_revision: expected.clone(),
                    upload_id: id.to_owned(),
                };
                workspace.import(
                    self.subject,
                    &mc,
                    &key,
                    &input,
                    self.host.releases(),
                    &self.providers(),
                )
            }
            "content" => {
                let mut rest = rest;
                rest["expected_revision"] = json!(expected);
                let Ok(input) = serde_json::from_value::<ProviderAdd>(rest) else {
                    return invalid();
                };
                workspace.add_provider(self.subject, &mc, &key, &input, &self.providers())
            }
            "entries" => {
                let mut rest = rest;
                rest["expected_revision"] = json!(expected);
                let Ok(input) = serde_json::from_value::<DraftAdd>(rest) else {
                    return invalid();
                };
                workspace.add(self.subject, &mc, &key, &input)
            }
            _ => return invalid(),
        };
        Self::draft_reply(draft)
    }
    /// `POST pack/preview` `{draftRevision, resolvedEntries?}`.
    fn preview(&self) -> Reply {
        if let Err(reply) = self
            .workspace()
            .and_then(|_| self.authorize(Capability::PackBuild))
        {
            return reply;
        }
        let input = match body::<PreviewRequest>(self.request.body) {
            Ok(input) => input,
            Err(reply) => return reply,
        };
        let (workspace, (family, mc)) = match self.workspace().and_then(|w| Ok((w, self.target()?)))
        {
            Ok(v) => v,
            Err(reply) => return reply,
        };
        let suggestions = match self.mismatches(&workspace, family, &mc) {
            Ok(v) => v,
            Err(reply) => return reply,
        };
        value(workspace.preview(
            self.subject,
            &mc,
            &input,
            self.host.releases(),
            &self.providers(),
            suggestions,
        ))
    }

    // --- Releases ----------------------------------------------------------

    fn history(&self) -> Reply {
        let workspace = match self.workspace() {
            Ok(w) => w,
            Err(reply) => return reply,
        };
        match workspace.history(self.subject) {
            Ok(items) => match serde_json::to_value(items) {
                Ok(items) => native(StatusCode::OK, json!({"items": items, "next": null})),
                Err(_) => error(StatusCode::SERVICE_UNAVAILABLE, "temporarily_unavailable"),
            },
            Err(e) => pack_error(e),
        }
    }
    fn published(
        outcome: std::result::Result<vesta_control::packs::PackOutcome, ReleaseError>,
    ) -> Reply {
        match outcome {
            Ok(outcome) => native(
                StatusCode::CREATED,
                json!({
                    "release": outcome.hosted_revision.to_string(),
                    "minimumRelease": outcome.minimum_revision.to_string(),
                }),
            ),
            Err(e) => pack_error(e),
        }
    }
    /// `POST pack/releases` with `If-Match: "<release>"`: build and publish
    /// the reviewed draft (`{draftRevision, resolvedEntries, reviewSha256,
    /// requiredUpdate, acknowledgeLowerVersion?}` from `POST pack/preview`).
    fn publish(&self) -> Reply {
        let expected = match revision_validator(self.request.if_match) {
            Ok(v) => v,
            Err(reply) => return reply,
        };
        if let Err(reply) = self.workspace().and_then(|_| {
            self.authorize(Capability::PackBuild)?;
            self.authorize(Capability::PackPublish)
        }) {
            return reply;
        }
        let mut fields = match object(self.request.body) {
            Ok(fields) => snake(Value::Object(fields)),
            Err(reply) => return reply,
        };
        if fields.get("expected_revision").is_some() {
            return invalid();
        }
        fields["expected_revision"] = json!(expected);
        let Ok(input) = serde_json::from_value::<WorkspacePublish>(fields) else {
            return invalid();
        };
        let (workspace, (family, mc)) = match self.workspace().and_then(|w| Ok((w, self.target()?)))
        {
            Ok(v) => v,
            Err(reply) => return reply,
        };
        let suggestions = match self.mismatches(&workspace, family, &mc) {
            Ok(v) => v,
            Err(reply) => return reply,
        };
        let key = self.key("publish", &[expected.as_bytes(), self.request.body]);
        Self::published(workspace.publish(
            self.subject,
            &mc,
            &key,
            &input,
            self.host.releases(),
            &self.providers(),
            &vesta_control::content::UreqDownloadHttp::default(),
            self.host.configuration().pack(),
            suggestions,
        ))
    }
    /// `POST pack/releases/provider` with `If-Match: "<release>"`: publish a
    /// pointer to a provider's pack (`{draftRevision, provider, projectId,
    /// versionId, requiredUpdate, acknowledgeLowerVersion}`).
    fn publish_provider(&self) -> Reply {
        let expected = match revision_validator(self.request.if_match) {
            Ok(v) => v,
            Err(reply) => return reply,
        };
        let mut fields = match object(self.request.body) {
            Ok(fields) => snake(Value::Object(fields)),
            Err(reply) => return reply,
        };
        if fields.get("expected_revision").is_some() {
            return invalid();
        }
        fields["expected_revision"] = json!(expected);
        let Ok(input) = serde_json::from_value::<ProviderPackPublish>(fields) else {
            return invalid();
        };
        let (workspace, (_, mc)) = match self.workspace().and_then(|w| Ok((w, self.target()?))) {
            Ok(v) => v,
            Err(reply) => return reply,
        };
        let key = self.key(
            "publish-provider",
            &[expected.as_bytes(), self.request.body],
        );
        Self::published(workspace.publish_provider_pack(
            self.subject,
            &mc,
            &key,
            &input,
            self.host.releases(),
        ))
    }

    // --- Server link -------------------------------------------------------

    /// `GET pack/link`: the modpack the server runs, or `404 pack_link_not_found`.
    fn link(&self) -> Reply {
        let workspace = match self.workspace() {
            Ok(w) => w,
            Err(reply) => return reply,
        };
        match workspace.server_link(self.subject) {
            Ok(Some(link)) => value(Ok::<_, ReleaseError>(link)),
            Ok(None) => error(StatusCode::NOT_FOUND, "pack_link_not_found"),
            Err(e) => pack_error(e),
        }
    }
    /// `GET pack/link/updates`: asks the provider for a newer version.
    fn link_updates(&self) -> Reply {
        let (workspace, (family, mc)) = match self.workspace().and_then(|w| Ok((w, self.target()?)))
        {
            Ok(v) => v,
            Err(reply) => return reply,
        };
        value(workspace.server_modpack_update(
            self.subject,
            &mc,
            family.as_deref(),
            &self.providers(),
        ))
    }
    /// `DELETE pack/link?removeOwnedFiles=`: stop following the modpack.
    /// With `removeOwnedFiles=true` the files it installed are removed when
    /// the server next restarts.
    fn unlink(&self) -> Reply {
        let remove = match query(self.request.query, &["removeOwnedFiles"]) {
            Some(params) => match params.get("removeOwnedFiles").map(String::as_str) {
                None | Some("false") => false,
                Some("true") => true,
                Some(_) => return invalid(),
            },
            None => return invalid(),
        };
        let workspace = match self.workspace() {
            Ok(w) => w,
            Err(reply) => return reply,
        };
        let _hold = match self.stopped() {
            Ok(hold) => hold,
            Err(reply) => return reply,
        };
        // Bound to the link being removed: unlinking a later link is a new change.
        let link = match workspace.server_link(self.subject) {
            Ok(Some(link)) => serde_json::to_vec(&link).unwrap_or_default(),
            Ok(None) => return error(StatusCode::NOT_FOUND, "pack_link_not_found"),
            Err(e) => return pack_error(e),
        };
        let key = self.key("unlink", &[&link, &[remove as u8]]);
        match workspace.unlink_server_modpack(
            self.subject,
            &key,
            &ServerModpackUnlink {
                remove_owned_files: remove,
            },
            self.host.files(),
        ) {
            Ok(outcome) => native(
                StatusCode::OK,
                json!({"state": outcome.state, "pendingIds": outcome.pending_ids}),
            ),
            Err(e) => pack_error(e),
        }
    }
    /// Excludes local and supervised starts while the modpack changes.
    fn stopped(&self) -> Result<std::sync::Arc<vesta_control::files::StoppedGuard>, Reply> {
        vesta_control::files::StoppedGuard::acquire(
            self.host.runtime(),
            self.host.database().directory(),
        )
        .map_err(|_| error(StatusCode::CONFLICT, "modpack_requires_stopped"))
    }

    // --- Install -----------------------------------------------------------

    /// `POST pack/plans` `{source, ..., analyze?}`: plan an install. Nothing
    /// changes on the server.
    fn plan(&self) -> Reply {
        let mut fields = match object(self.request.body) {
            Ok(fields) => fields,
            Err(reply) => return reply,
        };
        let analyze = match fields.remove("analyze") {
            None => false,
            Some(Value::Bool(v)) => v,
            Some(_) => return invalid(),
        };
        let Some(Value::String(tag)) = fields.remove("source") else {
            return invalid();
        };
        let workspace = match self.workspace() {
            Ok(w) => w,
            Err(reply) => return reply,
        };
        let mut rest = snake(Value::Object(fields));
        let source = match tag.as_str() {
            "provider" | "draft" | "published" => {
                rest["source"] = json!(tag);
                serde_json::from_value::<InstallSource>(rest)
            }
            "upload" => {
                if rest.get("upload_id").and_then(Value::as_str).is_none() {
                    return invalid();
                }
                rest["source"] = json!("uploaded_archive");
                serde_json::from_value::<InstallSource>(rest)
            }
            _ => return invalid(),
        };
        let Ok(source) = source else {
            return invalid();
        };
        let (family, mc) = match self.target() {
            Ok(v) => v,
            Err(reply) => return reply,
        };
        let _hold = match self.stopped() {
            Ok(hold) => hold,
            Err(reply) => return reply,
        };
        // Install authority before consuming an uploaded archive.
        if let Err(e) = workspace.require_install_authority(self.subject) {
            return pack_error(e);
        }
        if let InstallSource::UploadedArchive { upload_id } = &source
            && let Err(reply) = finish_upload(self.host, self.subject, &workspace, upload_id, true)
        {
            return reply;
        }
        match workspace.install_plan_v1(
            self.subject,
            &mc,
            family.as_deref(),
            &PackInstallRequest { analyze, source },
            self.host.files(),
            self.host.releases(),
            &self.providers(),
        ) {
            Ok(plan) => {
                let mut reply = response(
                    StatusCode::CREATED,
                    serde_json::to_vec(&plan.value).expect("JSON"),
                    "application/json",
                );
                if let Ok(tag) = http::HeaderValue::from_str(&format!("\"{}\"", plan.digest)) {
                    reply.headers_mut().insert(http::header::ETAG, tag);
                }
                reply
            }
            Err(e) => pack_error(e),
        }
    }
    /// `POST pack/plans/{planId}/apply` with `If-Match: "<digest>"` and
    /// `{choices?}`: run the reviewed plan as a software operation.
    fn apply(&self, id: &str) -> Reply {
        #[derive(Deserialize, Default)]
        #[serde(deny_unknown_fields)]
        struct Apply {
            #[serde(default)]
            choices: Vec<InstallChoice>,
        }
        let input = if self.request.body.is_empty() {
            Apply::default()
        } else {
            match body::<Apply>(self.request.body) {
                Ok(input) => input,
                Err(reply) => return reply,
            }
        };
        let Ok(plan) = Uuid::parse_str(id) else {
            return error(StatusCode::NOT_FOUND, "plan_not_found");
        };
        let given = match validator(self.request.if_match) {
            Ok(given) => given.to_owned(),
            Err(reply) => return reply,
        };
        let workspace = match self.workspace() {
            Ok(w) => w,
            Err(reply) => return reply,
        };
        let (family, mc) = match self.target() {
            Ok(v) => v,
            Err(reply) => return reply,
        };
        let Some(service) = self.host.software().cloned() else {
            return error(
                StatusCode::SERVICE_UNAVAILABLE,
                "software_state_unavailable",
            );
        };
        let plan = plan.to_string();
        let applied = |job: &str| match service.job_v1(self.subject, job) {
            Ok(Some((job, principal))) => {
                super::software_v1::accepted(self.request.server, &job, &principal)
            }
            Ok(None) => error(StatusCode::NOT_FOUND, "operation_not_found"),
            Err(e) => super::hosting::software_error(e),
        };
        // Applying again returns the same operation, even while it runs.
        match workspace.install_applied_job_v1(self.subject, &plan, &given) {
            Ok(Some(job)) => return applied(&job),
            Ok(None) => {}
            Err(e) => return apply_error(e),
        }
        let application = {
            // Starts stay excluded while the plan is checked against the server.
            let _hold = match self.stopped() {
                Ok(hold) => hold,
                Err(reply) => return reply,
            };
            match workspace.install_apply_v1(
                self.subject,
                &mc,
                family.as_deref(),
                &plan,
                &given,
                input.choices,
            ) {
                Ok(application) => application,
                Err(e) => return apply_error(e),
            }
        };
        if let Some(job) = &application.applied {
            return applied(job);
        }
        let work = vesta_control::software::PackWork {
            workspace: workspace.clone(),
            files: self.host.files().clone(),
            input: application.input,
            key: application.key,
        };
        let actor = self.subject.clone();
        let started =
            super::hosting::run_async(
                self.host,
                async move { service.apply_pack(&actor, work).await },
            );
        match started {
            Ok(job) => {
                if let Err(e) = workspace.track_install_job(self.subject, &job.id) {
                    return pack_error(e);
                }
                workspace.install_applied_v1(self.subject, &plan, &job.id);
                super::software_v1::accepted(
                    self.request.server,
                    &job,
                    self.subject.principal.as_str(),
                )
            }
            // The plan was checked above: the server changed under it since.
            Err(
                vesta_control::software::SoftwareError::ConfirmationInvalid
                | vesta_control::software::SoftwareError::RevisionConflict,
            ) => error(StatusCode::PRECONDITION_FAILED, "plan_stale"),
            Err(e) => super::hosting::software_error(e),
        }
    }

    // --- Suggestions and archives -------------------------------------------

    fn suggestions(&self) -> Reply {
        let (workspace, (family, mc)) = match self.workspace().and_then(|w| Ok((w, self.target()?)))
        {
            Ok(v) => v,
            Err(reply) => return reply,
        };
        let world = match self.host.files().world(self.subject) {
            Ok(w) => w,
            Err(e) => return super::files::file_error(e),
        };
        let inventory =
            match self
                .host
                .files()
                .content_inventory(self.subject, family, mc.clone(), &world)
            {
                Ok(v) => v,
                Err(e) => return super::files::file_error(e),
            };
        value(workspace.suggestions(
            self.subject,
            &mc,
            &inventory.items,
            inventory.truncated,
            &self.providers(),
        ))
    }
    /// `POST uploads/{uploadId}/inspect`: what a finished `packArchive`
    /// upload contains. Nothing changes.
    fn inspect(&self, id: &str) -> Reply {
        if !self.request.body.is_empty() && object(self.request.body).is_ok_and(|m| !m.is_empty()) {
            return invalid();
        }
        let workspace = match self.workspace() {
            Ok(w) => w,
            Err(reply) => return reply,
        };
        if !id.starts_with(UPLOAD_PREFIX) {
            return upload_not_found();
        }
        if let Err(reply) = finish_upload(self.host, self.subject, &workspace, id, true) {
            return reply;
        }
        let (_, mc) = match self.target() {
            Ok(v) => v,
            Err(reply) => return reply,
        };
        value(workspace.inspect_archive(
            self.subject,
            &mc,
            &InspectRequest {
                upload_id: id.to_owned(),
            },
            &self.providers(),
        ))
    }
}

/// A revision in a body: a decimal string.
fn revision(value: &str) -> Option<u64> {
    decimal(value).filter(|v| *v <= 9_007_199_254_740_991)
}

// --- Shared uploads with a pack purpose ------------------------------------

/// The key a pack upload's own steps replay with.
fn upload_key(subject: &Subject, parts: &[&[u8]]) -> String {
    let mut digest = Sha256::new();
    for part in [
        subject.principal.as_str().as_bytes(),
        subject.device.as_str().as_bytes(),
        b"v1-pack-upload",
    ]
    .into_iter()
    .chain(parts.iter().copied())
    {
        digest.update((part.len() as u64).to_be_bytes());
        digest.update(part);
    }
    format!("http:{:x}", digest.finalize())
}
fn upload_view(id: &str, status: &UploadStatus) -> Value {
    json!({
        "uploadId": id,
        "purpose": if status.archive { "packArchive" } else { "packDraftFile" },
        "size": status.size,
        "received": status.received,
        "sha256": status.sha256,
        "chunkSize": CHUNK_BYTES,
        "expiresAt": null,
    })
}
fn open(host: &NetworkHost) -> Result<PackWorkspace, Reply> {
    host.management()
        .authorize(TRUSTED, Capability::PackEdit, None)
        .map_err(management_error)?;
    PackWorkspace::open(host.database()).map_err(pack_error)
}
fn status_of(
    workspace: &PackWorkspace,
    subject: &Subject,
    id: &str,
) -> Result<UploadStatus, Reply> {
    if !id.starts_with(UPLOAD_PREFIX) {
        return Err(upload_not_found());
    }
    match workspace.upload_status(subject, id) {
        Ok(Some(status)) => Ok(status),
        Ok(None) => Err(upload_not_found()),
        Err(e) => Err(pack_error(e)),
    }
}

/// Finish a fully staged pack upload for its consumer. A `packDraftFile`
/// upload becomes a draft blob (its id is then used up; finishing it again
/// returns the same receipt); a `packArchive` stays for imports, inspection
/// and install plans.
fn finish_upload(
    host: &NetworkHost,
    subject: &Subject,
    workspace: &PackWorkspace,
    id: &str,
    archive: bool,
) -> Result<UploadReceipt, Reply> {
    if !id.starts_with(UPLOAD_PREFIX) || !identifier(id) {
        return Err(upload_not_found());
    }
    let _ = host;
    let key = upload_key(subject, &[b"finish", id.as_bytes()]);
    match workspace.upload_status(subject, id) {
        Ok(Some(status)) => {
            if status.archive != archive {
                return Err(error(StatusCode::CONFLICT, "upload_mismatch"));
            }
            if status.received != status.size {
                return Err(error(StatusCode::CONFLICT, "upload_incomplete"));
            }
        }
        // A finished file upload: only its first finish knows the receipt.
        Ok(None) if !archive => {}
        Ok(None) => return Err(upload_not_found()),
        Err(e) => return Err(pack_error(e)),
    }
    match workspace.upload_finish(subject, &key, id) {
        Ok(receipt) => Ok(receipt),
        Err(ReleaseError::State(_)) => Err(upload_not_found()),
        Err(ReleaseError::Conflict) => Err(error(StatusCode::CONFLICT, "upload_incomplete")),
        Err(e) => Err(pack_error(e)),
    }
}

/// `POST uploads {purpose:"packDraftFile"|"packArchive", size, sha256}`.
/// `idempotency` is the caller's key, already scoped to this route.
pub(super) fn begin_upload(
    host: &NetworkHost,
    subject: &Subject,
    server: Uuid,
    idempotency: &str,
    body_bytes: &[u8],
) -> Reply {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields, rename_all = "camelCase")]
    struct Begin {
        purpose: String,
        size: u64,
        sha256: String,
    }
    let workspace = match open(host) {
        Ok(w) => w,
        Err(reply) => return finish(reply),
    };
    let Some(input) = decode::<Begin>(body_bytes) else {
        return finish(invalid());
    };
    let archive = match input.purpose.as_str() {
        "packArchive" => true,
        "packDraftFile" => false,
        _ => return finish(invalid()),
    };
    if !sha_hex(&input.sha256) || input.size == 0 {
        return finish(invalid());
    }
    // The same key reserves the same upload.
    let id = format!(
        "{UPLOAD_PREFIX}{}",
        &upload_key(subject, &[b"id", idempotency.as_bytes()])[5..37]
    );
    let key = upload_key(subject, &[b"begin", idempotency.as_bytes()]);
    let begun = workspace.upload_begin(
        subject,
        &key,
        &UploadBegin {
            upload_id: id.clone(),
            total_size: input.size.to_string(),
            sha256: input.sha256,
            archive,
        },
    );
    if let Err(e) = begun {
        return finish(pack_error(e));
    }
    let status = match status_of(&workspace, subject, &id) {
        Ok(status) => status,
        Err(reply) => return finish(reply),
    };
    let mut reply = native(StatusCode::CREATED, upload_view(&id, &status));
    if let Ok(location) = http::HeaderValue::from_str(&format!("/v1/servers/{server}/uploads/{id}"))
    {
        reply.headers_mut().insert(http::header::LOCATION, location);
    }
    finish(reply)
}
/// `GET uploads/{id}` for a pack upload.
pub(super) fn upload_status(host: &NetworkHost, subject: &Subject, id: &str) -> Reply {
    let reply = open(host)
        .and_then(|workspace| status_of(&workspace, subject, id))
        .map(|status| native(StatusCode::OK, upload_view(id, &status)));
    finish(reply.unwrap_or_else(|reply| reply))
}
/// `PUT uploads/{id}` for a pack upload: one chunk at `start` of `total`.
pub(super) fn append(
    host: &NetworkHost,
    subject: &Subject,
    id: &str,
    (start, total): (u64, u64),
    bytes: &[u8],
) -> Reply {
    let reply = (|| {
        if bytes.len() > CHUNK_BYTES {
            return Err(error(StatusCode::PAYLOAD_TOO_LARGE, "request_too_large"));
        }
        let workspace = open(host)?;
        let status = status_of(&workspace, subject, id)?;
        if status.size != total {
            return Err(error(StatusCode::BAD_REQUEST, "content_range_invalid"));
        }
        let key = upload_key(
            subject,
            &[
                b"append",
                id.as_bytes(),
                &start.to_be_bytes(),
                &Sha256::digest(bytes),
            ],
        );
        match workspace.upload_chunk(
            subject,
            &key,
            &UploadChunk {
                upload_id: id.to_owned(),
                offset: start.to_string(),
                content_base64: STANDARD.encode(bytes),
            },
        ) {
            Ok(_) => {}
            // A gap, bytes past the end, or a finished upload.
            Err(ReleaseError::Conflict) => {
                return Err(error(StatusCode::CONFLICT, "upload_offset_conflict"));
            }
            Err(e) => return Err(pack_error(e)),
        }
        let status = status_of(&workspace, subject, id)?;
        Ok(native(StatusCode::OK, upload_view(id, &status)))
    })();
    finish(reply.unwrap_or_else(|reply| reply))
}
/// `DELETE uploads/{id}` for a pack upload.
pub(super) fn cancel_upload(host: &NetworkHost, subject: &Subject, id: &str) -> Reply {
    let reply = (|| {
        let workspace = open(host)?;
        status_of(&workspace, subject, id)?;
        let key = upload_key(subject, &[b"cancel", id.as_bytes()]);
        workspace
            .upload_cancel(subject, &key, id)
            .map_err(pack_error)?;
        Ok(no_content())
    })();
    finish(reply.unwrap_or_else(|reply| reply))
}

fn apply_error(e: InstallApplyError) -> Reply {
    match e {
        InstallApplyError::NotFound => error(StatusCode::NOT_FOUND, "plan_not_found"),
        InstallApplyError::Expired => error(StatusCode::GONE, "plan_expired"),
        InstallApplyError::PreconditionFailed => {
            error(StatusCode::PRECONDITION_FAILED, "precondition_failed")
        }
        InstallApplyError::Stale => error(StatusCode::PRECONDITION_FAILED, "plan_stale"),
        InstallApplyError::NotApplicable => error(StatusCode::CONFLICT, "pack_install_invalid"),
        InstallApplyError::InvalidChoices => invalid(),
        InstallApplyError::Release(e) => pack_error(e),
    }
}
