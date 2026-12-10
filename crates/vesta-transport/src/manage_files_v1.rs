//! Native v1 files, trash and uploads of one server, under `/v1/servers/{id}`.
//!
//! The path is one encoded `path` query parameter, decoded once and parsed with
//! `RelativePath`; the file layer keeps containment and protected-path checks.
//! Success bodies are bare camelCase JSON; refusals use the management codes
//! and the Host turns them into problem details.
#![allow(
    clippy::result_large_err,
    reason = "early error replies are returned directly as HTTP responses"
)]
use super::files::{decimal, decompress_flag, file_error, hash, query, ranged, relative};
use super::*;
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, time::UNIX_EPOCH};
use uuid::Uuid;
use vesta_control::{
    files::{
        BulkDeleteItem, EntryKind, FileError, MAX_READ_BYTES, MAX_UPLOAD_CHUNK_BYTES, RelativePath,
        RemoteFileMutation, UploadId, WritePrecondition, protected_minecraft_file,
    },
    identity::Subject,
};

/// The credential a Host-authorized worker accepts for its own subject.
const TRUSTED: &str = "trusted-worker";
/// JSON request bodies on these routes.
const MAX_JSON_BYTES: usize = 65_536;

pub(crate) struct Request<'a> {
    pub server: Uuid,
    pub method: &'a Method,
    /// The path after `/v1/servers/{id}/`.
    pub path: &'a str,
    pub query: Option<&'a str>,
    pub idempotency_key: Option<&'a str>,
    pub if_match: Option<&'a str>,
    pub if_none_match: Option<&'a str>,
    pub range: Option<&'a str>,
    pub if_range: Option<&'a str>,
    pub content_range: Option<&'a str>,
    pub body: &'a [u8],
}

/// The caller's subject is already authorized for this server by the Host.
pub(crate) fn dispatch(host: &NetworkHost, request: Request<'_>) -> Reply {
    let subject = match host.management().authenticate(TRUSTED) {
        Ok(subject) => subject,
        Err(e) => return management_error(e),
    };
    let segments = request.path.split('/').collect::<Vec<_>>();
    let call = Call {
        host,
        subject: &subject,
        request: &request,
    };
    let mut reply = match (request.method, segments.as_slice()) {
        (&Method::GET, ["files"]) => call.list_or_stat(),
        (&Method::POST, ["files"]) => call.create_folder(),
        (&Method::PATCH, ["files"]) => call.rename(),
        (&Method::DELETE, ["files"]) => call.delete(),
        (&Method::GET, ["files", "content"]) => call.read(),
        (&Method::PUT, ["files", "content"]) => call.write(),
        (&Method::GET, ["files", "preview"]) => call.preview(),
        (&Method::GET, ["trash"]) => call.trash(),
        (&Method::POST, ["trash", id, "restore"]) => call.restore(id),
        (&Method::DELETE, ["trash", id]) => call.purge(id),
        (&Method::POST, ["uploads"]) => call.begin_upload(),
        (&Method::GET, ["uploads", id]) => call.upload_status(id),
        (&Method::PUT, ["uploads", id]) => call.append(id),
        (&Method::DELETE, ["uploads", id]) => call.cancel_upload(id),
        _ => invalid(),
    };
    // The v3 envelope headers do not belong on native replies.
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
fn with_etag(mut reply: Reply, sha256: &str) -> Reply {
    if let Ok(value) = http::HeaderValue::from_str(&format!("\"{sha256}\"")) {
        reply.headers_mut().insert(http::header::ETAG, value);
    }
    reply
}
fn no_content() -> Reply {
    response(StatusCode::NO_CONTENT, Vec::new(), "application/json")
}
/// File errors with native names for the cases clients branch on.
fn problem(e: FileError) -> Reply {
    match e {
        FileError::Conflict(current) => envelope(
            StatusCode::PRECONDITION_FAILED,
            json!({"error":{"code":"precondition_failed","currentSha256":current}}),
        ),
        FileError::NotFound => error(StatusCode::NOT_FOUND, "file_not_found"),
        FileError::NotDirectory => error(StatusCode::CONFLICT, "not_a_folder"),
        FileError::NotRegular => error(StatusCode::CONFLICT, "not_a_file"),
        FileError::ProtectedPath => error(StatusCode::FORBIDDEN, "file_path_protected"),
        other => file_error(other),
    }
}
/// A strong validator as sent in `If-Match`: the SHA-256, quoted or bare.
fn validator(value: &str) -> Option<&str> {
    let value = value.trim();
    let value = value
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .unwrap_or(value);
    hash(value).then_some(value)
}
/// Upload ids are single use, so a chunk or a cancel can carry its own
/// replay key: the same chunk at the same offset is the same request.
fn derived_key(parts: &[&[u8]]) -> String {
    let mut digest = Sha256::new();
    for part in parts {
        digest.update((part.len() as u64).to_be_bytes());
        digest.update(part);
    }
    format!("v1-upload:{:x}", digest.finalize())
}

impl Call<'_> {
    fn params(&self, allowed: &[&str]) -> Option<BTreeMap<String, String>> {
        query(self.request.query, allowed)
    }
    fn surface(&self, capabilities: &[Capability]) -> Result<(), Reply> {
        self.host
            .files()
            .check_remote_surface(self.subject, capabilities)
            .map_err(problem)
    }
    /// The caller's `Idempotency-Key`, scoped to this server, the caller's
    /// device and the route's intent.
    fn key(&self, intent: &str) -> Result<String, Reply> {
        let Some(key) = self.request.idempotency_key else {
            return Err(error(StatusCode::BAD_REQUEST, "idempotency_key_required"));
        };
        if !(16..=128).contains(&key.len()) || !key.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(invalid());
        }
        let mut digest = Sha256::new();
        for part in [
            self.host.management().server_id(),
            self.subject.principal.as_str(),
            self.subject.device.as_str(),
            "v1-files",
            intent,
            key,
        ] {
            digest.update((part.len() as u64).to_be_bytes());
            digest.update(part.as_bytes());
        }
        Ok(format!("v1:{:x}", digest.finalize()))
    }
    /// `If-Match: "<sha256>"` replaces that exact file; `If-None-Match: *`
    /// creates one. Exactly one is required.
    fn write_precondition(&self) -> Result<WritePrecondition, Reply> {
        match (self.request.if_match, self.request.if_none_match) {
            (Some(value), None) => validator(value)
                .map(|sha| WritePrecondition::Matches(sha.to_owned()))
                .ok_or_else(invalid),
            (None, Some(value)) if value.trim() == "*" => Ok(WritePrecondition::Absent),
            (None, None) => Err(error(
                StatusCode::PRECONDITION_REQUIRED,
                "precondition_required",
            )),
            _ => Err(invalid()),
        }
    }
    fn no_conditions(&self) -> bool {
        self.request.if_match.is_none()
            && self.request.if_none_match.is_none()
            && self.request.range.is_none()
            && self.request.if_range.is_none()
            && self.request.content_range.is_none()
    }
    fn json<T: serde::de::DeserializeOwned>(&self) -> Result<T, Reply> {
        if self.request.body.len() > MAX_JSON_BYTES {
            return Err(error(StatusCode::PAYLOAD_TOO_LARGE, "request_too_large"));
        }
        decode(self.request.body).ok_or_else(invalid)
    }
    fn path_param(params: &BTreeMap<String, String>) -> Result<RelativePath, Reply> {
        params
            .get("path")
            .and_then(|s| relative(s))
            .ok_or_else(invalid)
    }

    /// `GET files?path=&cursor=&limit=`: a folder's entries, paged, or one
    /// file's metadata. No `path` (or an empty one) is the server root.
    fn list_or_stat(&self) -> Reply {
        if !self.no_conditions() || !self.request.body.is_empty() {
            return invalid();
        }
        let Some(params) = self.params(&["path", "cursor", "limit"]) else {
            return invalid();
        };
        let limit = match params.get("limit") {
            Some(s) => decimal(s).and_then(|n| usize::try_from(n).ok()),
            None => Some(50),
        };
        let Some(limit @ 1..=100) = limit else {
            return invalid();
        };
        let directory = match params.get("path").map(String::as_str) {
            None | Some("") => None,
            Some(s) => match relative(s) {
                Some(path) => Some(path),
                None => return invalid(),
            },
        };
        if let Err(reply) = self.surface(&[Capability::FilesList]) {
            return reply;
        }
        let listing = match self
            .host
            .files()
            .list_editable(self.subject, directory.as_ref())
        {
            Ok(listing) => listing,
            Err(FileError::NotDirectory) if !params.contains_key("cursor") => {
                return self.stat(directory.as_ref().expect("a file is never the root"));
            }
            Err(e) => return problem(e),
        };
        let base = directory.as_ref().map_or("", RelativePath::as_str);
        let items = listing
            .entries
            .into_iter()
            .map(|e| {
                let path = if base.is_empty() {
                    e.name.clone()
                } else {
                    format!("{base}/{}", e.name)
                };
                let file = e.kind == EntryKind::File;
                json!({
                    "name": e.name,
                    "path": path,
                    "type": if file { "file" } else { "folder" },
                    "size": file.then_some(e.size),
                    "modifiedAtMs": e.modified_at
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .and_then(|d| i64::try_from(d.as_millis()).ok()),
                    "protected": file && directory.is_none() && protected_minecraft_file(&e.name),
                })
            })
            .collect::<Vec<_>>();
        match self.page(&format!("files:{base}"), items, &params, limit) {
            Ok((items, next)) => native(
                StatusCode::OK,
                json!({"path": base, "type": "folder", "items": items, "next": next}),
            ),
            Err(reply) => reply,
        }
    }
    /// A cursor is bound to this server, device, listing and its exact
    /// contents. If entries change while a client pages, the next page is
    /// `409 cursor_stale` and the client starts again.
    fn page(
        &self,
        scope: &str,
        items: Vec<Value>,
        params: &BTreeMap<String, String>,
        limit: usize,
    ) -> Result<(Vec<Value>, Option<String>), Reply> {
        let scope = format!(
            "{:x}",
            Sha256::digest(
                format!(
                    "{}:v1:{}:{scope}",
                    self.host.management().server_id(),
                    self.subject.device.as_str()
                )
                .as_bytes()
            )
        );
        let digest = format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(&items).expect("JSON"))
        );
        let prefix = format!("{}.{}.", &scope[..32], &digest[..32]);
        let after = match params.get("cursor") {
            None => 0,
            Some(value) if value.len() <= 128 => match value
                .strip_prefix(&prefix)
                .and_then(decimal)
                .and_then(|n| usize::try_from(n).ok())
                .filter(|n| *n <= items.len())
            {
                Some(n) => n,
                None => return Err(error(StatusCode::CONFLICT, "cursor_stale")),
            },
            Some(_) => return Err(invalid()),
        };
        let end = after.saturating_add(limit).min(items.len());
        let next = (end < items.len()).then(|| format!("{prefix}{end}"));
        Ok((items[after..end].to_vec(), next))
    }
    fn stat(&self, path: &RelativePath) -> Reply {
        if let Err(reply) = self.surface(&[Capability::FilesRead]) {
            return reply;
        }
        let protected = protected_minecraft_file(path.as_str());
        let size = if protected {
            self.host
                .files()
                .read_editable(self.subject, path, MAX_READ_BYTES)
                .map(|read| read.bytes().len() as u64)
        } else {
            self.host
                .files()
                .open_stream(self.subject, path)
                .map(|stream| stream.size())
        };
        match size {
            Ok(size) => native(
                StatusCode::OK,
                json!({
                    "name": path.as_str().rsplit('/').next().unwrap_or(path.as_str()),
                    "path": path.as_str(),
                    "type": "file",
                    "size": size,
                    "protected": protected,
                }),
            ),
            Err(e) => problem(e),
        }
    }

    /// `GET files/content?path=`: the file's bytes.
    ///
    /// - Up to 1 MiB: the whole file with `ETag: "<sha256>"` (the `If-Match`
    ///   a write takes) and `If-None-Match` answered with `304`.
    /// - Larger, or `decompress=1`: streamed, any size, with an opaque `ETag`.
    /// - `Range` (with `If-Range`) reads a bounded part, or resumes from `N-`.
    /// - `lines=N` returns a JSON page of whole lines instead: from the end
    ///   by default, or from `fromByte` in `direction` (`forward`/`backward`).
    fn read(&self) -> Reply {
        if self.request.if_match.is_some()
            || self.request.content_range.is_some()
            || !self.request.body.is_empty()
        {
            return invalid();
        }
        let Some(params) = self.params(&["path", "decompress", "lines", "fromByte", "direction"])
        else {
            return invalid();
        };
        let path = match Self::path_param(&params) {
            Ok(path) => path,
            Err(reply) => return reply,
        };
        let Some(decompressed) = decompress_flag(&params) else {
            return invalid();
        };
        if let Err(reply) = self.surface(&[Capability::FilesRead]) {
            return reply;
        }
        if params.contains_key("lines") {
            if self.request.range.is_some()
                || self.request.if_range.is_some()
                || self.request.if_none_match.is_some()
            {
                return invalid();
            }
            return self.lines(&path, &params, decompressed);
        }
        if params.contains_key("fromByte") || params.contains_key("direction") {
            return invalid();
        }
        if let Some(range) = self.request.range {
            if self.request.if_none_match.is_some() {
                return invalid();
            }
            // `bytes=N-` resumes a whole-file read; a closed range is bounded.
            if range.ends_with('-') && !range.contains(',') {
                return super::files::stream_file(
                    self.host,
                    self.subject,
                    &path,
                    decompressed,
                    Some(range),
                    self.request.if_range,
                    TRUSTED,
                );
            }
            return ranged(
                self.host,
                self.subject,
                &path,
                range,
                self.request.if_range,
                decompressed,
                TRUSTED,
            );
        }
        if self.request.if_range.is_some() {
            return invalid();
        }
        if !decompressed {
            match self
                .host
                .files()
                .read_editable(self.subject, &path, MAX_READ_BYTES)
            {
                Ok(read) => {
                    let tag = format!("\"{}\"", read.sha256());
                    let matched = self.request.if_none_match.is_some_and(|given| {
                        given.trim() == "*"
                            || given
                                .split(',')
                                .any(|v| v.trim().trim_start_matches("W/") == tag)
                    });
                    let mut reply = if matched {
                        response(
                            StatusCode::NOT_MODIFIED,
                            Vec::new(),
                            "application/octet-stream",
                        )
                    } else {
                        response(
                            StatusCode::OK,
                            read.bytes().to_vec(),
                            "application/octet-stream",
                        )
                    };
                    let headers = reply.headers_mut();
                    headers.insert(
                        "x-vesta-encoding",
                        http::HeaderValue::from_static(vesta_control::files::encoding_hint(
                            read.bytes(),
                        )),
                    );
                    headers.insert(
                        "x-vesta-file-size",
                        read.bytes().len().to_string().parse().expect("size"),
                    );
                    headers.insert("x-vesta-sha256", read.sha256().parse().expect("digest"));
                    headers.insert("cache-control", http::HeaderValue::from_static("no-store"));
                    return with_etag(reply, read.sha256());
                }
                Err(FileError::TooLarge) => {}
                Err(e) => return problem(e),
            }
        }
        if self.request.if_none_match.is_some() {
            return invalid();
        }
        super::files::stream_file(
            self.host,
            self.subject,
            &path,
            decompressed,
            None,
            None,
            TRUSTED,
        )
    }
    fn lines(
        &self,
        path: &RelativePath,
        params: &BTreeMap<String, String>,
        decompressed: bool,
    ) -> Reply {
        use base64::Engine;
        let limit = params
            .get("lines")
            .and_then(|s| decimal(s))
            .and_then(|n| usize::try_from(n).ok());
        let Some(limit @ 1..=vesta_control::files::MAX_TEXT_LINES) = limit else {
            return invalid();
        };
        let backwards = match params.get("direction").map(String::as_str) {
            Some("backward") => true,
            Some("forward") => false,
            None => !params.contains_key("fromByte"),
            _ => return invalid(),
        };
        let opened = if decompressed {
            self.host.files().open_decompressed(self.subject, path)
        } else {
            self.host.files().open_stream(self.subject, path)
        };
        let mut file = match opened {
            Ok(file) => file,
            Err(e) => return problem(e),
        };
        let from = match params.get("fromByte") {
            Some(s) => match decimal(s) {
                Some(n) => n,
                None => return invalid(),
            },
            None if backwards => file.size(),
            None => 0,
        };
        let page = match file.lines(from, limit, backwards) {
            Ok(page) => page,
            Err(e) => return problem(e),
        };
        match file.unchanged() {
            Ok(true) => native(
                StatusCode::OK,
                json!({
                    "bytesBase64": base64::engine::general_purpose::STANDARD.encode(&page.bytes),
                    "encoding": page.encoding,
                    "startByte": page.start,
                    "endByte": page.end,
                    "nextByte": (page.end < page.size).then_some(page.end),
                    "prevByte": (page.start > 0).then_some(page.start),
                    "size": page.size,
                    "etag": page.etag,
                }),
            ),
            Ok(false) => error(StatusCode::PRECONDITION_FAILED, "precondition_failed"),
            Err(e) => problem(e),
        }
    }

    /// `PUT files/content?path=[&uploadId=]` with `If-Match` or
    /// `If-None-Match: *` and an `Idempotency-Key`. The body is the new bytes,
    /// or empty with `uploadId` naming a finished upload for this path.
    fn write(&self) -> Reply {
        if self.request.range.is_some()
            || self.request.if_range.is_some()
            || self.request.content_range.is_some()
        {
            return invalid();
        }
        let Some(params) = self.params(&["path", "uploadId"]) else {
            return invalid();
        };
        let path = match Self::path_param(&params) {
            Ok(path) => path,
            Err(reply) => return reply,
        };
        let precondition = match self.write_precondition() {
            Ok(precondition) => precondition,
            Err(reply) => return reply,
        };
        let capability = match precondition {
            WritePrecondition::Absent => Capability::FilesCreate,
            WritePrecondition::Matches(_) => Capability::FilesOverwrite,
        };
        if let Err(reply) = self.surface(&[capability]) {
            return reply;
        }
        let key = match self.key("write") {
            Ok(key) => key,
            Err(reply) => return reply,
        };
        let files = self.host.files();
        if let Some(id) = params.get("uploadId") {
            if !self.request.body.is_empty() {
                return invalid();
            }
            let Ok(id) = UploadId::parse(id) else {
                return error(StatusCode::NOT_FOUND, "upload_not_found");
            };
            match files.upload_status(self.subject, &id) {
                Ok(status) if status.path == path && status.precondition == precondition => {}
                Ok(_) => return error(StatusCode::CONFLICT, "upload_mismatch"),
                Err(FileError::NotFound) => {
                    // Lost-reply retry: a successful finish retires the upload
                    // row, so ask the keyed mutation for its receipt before
                    // claiming the upload is unknown.
                    return match files.mutate_remote(
                        self.subject,
                        &key,
                        RemoteFileMutation::Finish { id: &id },
                    ) {
                        Ok(value) => self.written(&path, &value),
                        Err(FileError::NotFound) => {
                            error(StatusCode::NOT_FOUND, "upload_not_found")
                        }
                        Err(e) => problem(e),
                    };
                }
                Err(e) => return problem(e),
            }
            return match files.mutate_remote(
                self.subject,
                &key,
                RemoteFileMutation::Finish { id: &id },
            ) {
                Ok(value) => self.written(&path, &value),
                // A short or mismatched upload is not a stale file.
                Err(FileError::Conflict(None)) => error(StatusCode::CONFLICT, "upload_incomplete"),
                Err(e) => problem(e),
            };
        }
        if protected_minecraft_file(path.as_str()) {
            let WritePrecondition::Matches(expected) = &precondition else {
                return error(StatusCode::FORBIDDEN, "file_path_protected");
            };
            return match files.write_protected_now(
                self.subject,
                &path,
                expected,
                self.request.body,
                &key,
            ) {
                Ok(value) => self.written(&path, &value),
                Err(e) => problem(e),
            };
        }
        match files.mutate_remote(
            self.subject,
            &key,
            RemoteFileMutation::Write {
                path: &path,
                precondition: &precondition,
                bytes: self.request.body,
            },
        ) {
            Ok(value) => self.written(&path, &value),
            Err(e) => problem(e),
        }
    }
    fn written(&self, path: &RelativePath, value: &Value) -> Reply {
        let sha256 = value["sha256"].as_str().unwrap_or_default();
        let size = value["size"]
            .as_str()
            .and_then(|s| s.parse::<u64>().ok())
            .or_else(|| value["size"].as_u64());
        let mut body = json!({
            "path": path.as_str(),
            "sha256": sha256,
            "size": size,
            "trashId": value.get("trash").or_else(|| value.get("trash_id")).cloned().unwrap_or(Value::Null),
        });
        if value["restart_needed"] == true {
            body["restartNeeded"] = json!(true);
        }
        with_etag(native(StatusCode::OK, body), sha256)
    }

    /// `POST files` `{path, type:"folder"}`.
    fn create_folder(&self) -> Reply {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Create {
            path: String,
            #[serde(rename = "type")]
            kind: String,
        }
        if self.request.query.is_some() || !self.no_conditions() {
            return invalid();
        }
        let input = match self.json::<Create>() {
            Ok(input) => input,
            Err(reply) => return reply,
        };
        if input.kind != "folder" {
            return invalid();
        }
        let Some(path) = relative(&input.path) else {
            return invalid();
        };
        if let Err(reply) = self.surface(&[Capability::FilesMkdir]) {
            return reply;
        }
        let key = match self.key("folder") {
            Ok(key) => key,
            Err(reply) => return reply,
        };
        match self.host.files().mutate_remote(
            self.subject,
            &key,
            RemoteFileMutation::Mkdir { path: &path },
        ) {
            Ok(_) => native(
                StatusCode::CREATED,
                json!({"path": path.as_str(), "type": "folder"}),
            ),
            Err(e) => problem(e),
        }
    }

    /// `PATCH files?path=` `{path}`: move or rename a file, guarded by
    /// `If-Match: "<sha256>"`.
    fn rename(&self) -> Reply {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Move {
            path: String,
        }
        if self.request.if_none_match.is_some()
            || self.request.range.is_some()
            || self.request.if_range.is_some()
            || self.request.content_range.is_some()
        {
            return invalid();
        }
        let Some(params) = self.params(&["path"]) else {
            return invalid();
        };
        let from = match Self::path_param(&params) {
            Ok(path) => path,
            Err(reply) => return reply,
        };
        let input = match self.json::<Move>() {
            Ok(input) => input,
            Err(reply) => return reply,
        };
        let Some(to) = relative(&input.path) else {
            return invalid();
        };
        let Some(expected) = self.request.if_match else {
            return error(StatusCode::PRECONDITION_REQUIRED, "precondition_required");
        };
        let Some(expected) = validator(expected) else {
            return invalid();
        };
        if let Err(reply) = self.surface(&[Capability::FilesRename]) {
            return reply;
        }
        let key = match self.key("move") {
            Ok(key) => key,
            Err(reply) => return reply,
        };
        match self.host.files().mutate_remote(
            self.subject,
            &key,
            RemoteFileMutation::Rename {
                from: &from,
                to: &to,
                expected_sha256: expected,
            },
        ) {
            Ok(value) => self.written(&to, &value),
            Err(e) => problem(e),
        }
    }

    /// `DELETE files?path=` moves one file (`If-Match`) or folder
    /// (`recursive=true`) to the trash. `DELETE files` with
    /// `{items:[{path, sha256?, recursive?}]}` moves up to 100 in one batch
    /// with one receipt; each item reports its own result.
    fn delete(&self) -> Reply {
        if self.request.if_none_match.is_some()
            || self.request.range.is_some()
            || self.request.if_range.is_some()
            || self.request.content_range.is_some()
        {
            return invalid();
        }
        if let Err(reply) = self.surface(&[Capability::FilesDelete]) {
            return reply;
        }
        if self.request.query.is_none() {
            return self.delete_batch();
        }
        let Some(params) = self.params(&["path", "recursive"]) else {
            return invalid();
        };
        let path = match Self::path_param(&params) {
            Ok(path) => path,
            Err(reply) => return reply,
        };
        if !self.request.body.is_empty() {
            return invalid();
        }
        let recursive = match params.get("recursive").map(String::as_str) {
            None => false,
            Some("true") => true,
            Some(_) => return invalid(),
        };
        let expected = match (self.request.if_match, recursive) {
            (Some(value), false) => match validator(value) {
                Some(sha) => Some(sha),
                None => return invalid(),
            },
            (None, true) => None,
            (None, false) => {
                return error(StatusCode::PRECONDITION_REQUIRED, "precondition_required");
            }
            (Some(_), true) => return invalid(),
        };
        let key = match self.key("delete") {
            Ok(key) => key,
            Err(reply) => return reply,
        };
        let files = self.host.files();
        if let Some(expected) = expected {
            return match files.mutate_remote(
                self.subject,
                &key,
                RemoteFileMutation::Delete {
                    path: &path,
                    expected_sha256: expected,
                },
            ) {
                Ok(value) => native(
                    StatusCode::OK,
                    json!({"path": path.as_str(), "trashId": value["trash_id"]}),
                ),
                Err(e) => problem(e),
            };
        }
        let items = [BulkDeleteItem {
            path: path.as_str().to_owned(),
            expected_sha256: None,
            recursive: true,
        }];
        match files.delete_remote_batch(self.subject, &key, &items) {
            Ok(value) => {
                let result = &value["results"][0];
                match result["error_code"].as_str() {
                    None => native(
                        StatusCode::OK,
                        json!({"path": path.as_str(), "trashId": result["trash_id"]}),
                    ),
                    Some("file_not_found") => error(StatusCode::NOT_FOUND, "file_not_found"),
                    Some("file_not_directory") => error(StatusCode::CONFLICT, "not_a_folder"),
                    Some("file_path_protected") => {
                        error(StatusCode::FORBIDDEN, "file_path_protected")
                    }
                    Some(_) => error(StatusCode::CONFLICT, "delete_failed"),
                }
            }
            Err(e) => problem(e),
        }
    }
    fn delete_batch(&self) -> Reply {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Item {
            path: String,
            #[serde(default)]
            sha256: Option<String>,
            #[serde(default)]
            recursive: bool,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Batch {
            items: Vec<Item>,
        }
        if self.request.if_match.is_some() {
            return invalid();
        }
        let input = match self.json::<Batch>() {
            Ok(input) => input,
            Err(reply) => return reply,
        };
        if input
            .items
            .iter()
            .any(|item| item.sha256.as_deref().is_some_and(|s| !hash(s)))
        {
            return invalid();
        }
        let key = match self.key("delete-batch") {
            Ok(key) => key,
            Err(reply) => return reply,
        };
        let items = input
            .items
            .into_iter()
            .map(|item| BulkDeleteItem {
                path: item.path,
                expected_sha256: item.sha256,
                recursive: item.recursive,
            })
            .collect::<Vec<_>>();
        match self
            .host
            .files()
            .delete_remote_batch(self.subject, &key, &items)
        {
            Ok(value) => {
                let results = value["results"]
                    .as_array()
                    .map(|rows| {
                        rows.iter()
                            .map(|row| {
                                json!({
                                    "path": row["path"],
                                    "trashId": row["trash_id"],
                                    "error": row["error_code"],
                                })
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                native(
                    StatusCode::OK,
                    json!({"batchId": value["batch_id"], "items": results}),
                )
            }
            Err(e) => problem(e),
        }
    }

    /// `GET files/preview?path=`: a bounded image preview.
    fn preview(&self) -> Reply {
        if !self.no_conditions() || !self.request.body.is_empty() {
            return invalid();
        }
        let Some(params) = self.params(&["path"]) else {
            return invalid();
        };
        let path = match Self::path_param(&params) {
            Ok(path) => path,
            Err(reply) => return reply,
        };
        if let Err(reply) = self.surface(&[Capability::FilesRead]) {
            return reply;
        }
        match self.host.files().image_preview(self.subject, &path) {
            Ok(Some((bytes, mime))) => {
                let mut reply = response(StatusCode::OK, bytes, mime);
                reply.headers_mut().insert(
                    "x-content-type-options",
                    http::HeaderValue::from_static("nosniff"),
                );
                reply
                    .headers_mut()
                    .insert("cache-control", http::HeaderValue::from_static("no-store"));
                reply
            }
            Ok(None) => error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "unsupported_media_type"),
            Err(e) => problem(e),
        }
    }

    /// `GET trash?cursor=&limit=`: the caller's trashed files, oldest first.
    fn trash(&self) -> Reply {
        if !self.no_conditions() || !self.request.body.is_empty() {
            return invalid();
        }
        let Some(params) = self.params(&["cursor", "limit"]) else {
            return invalid();
        };
        let limit = match params.get("limit") {
            Some(s) => decimal(s).and_then(|n| usize::try_from(n).ok()),
            None => Some(50),
        };
        let Some(limit @ 1..=100) = limit else {
            return invalid();
        };
        if let Err(reply) = self.surface(&[Capability::FilesRead]) {
            return reply;
        }
        let entries = match self.host.files().trash_entries(self.subject) {
            Ok(entries) => entries,
            Err(e) => return problem(e),
        };
        let items = entries
            .into_iter()
            .map(|e| {
                json!({
                    "id": e.id,
                    "path": e.path.as_str(),
                    "type": if e.directory { "folder" } else { "file" },
                    "sha256": (!e.directory).then_some(e.sha256),
                    "size": e.size,
                    "trashedAtMs": e.trashed_at,
                    "expiresAtMs": e.expires_at,
                    "batchId": e.batch_id,
                })
            })
            .collect::<Vec<_>>();
        match self.page("trash", items, &params, limit) {
            Ok((items, next)) => native(StatusCode::OK, json!({"items": items, "next": next})),
            Err(reply) => reply,
        }
    }
    /// `POST trash/{id}/restore` puts the copy back where it was.
    fn restore(&self, id: &str) -> Reply {
        if self.request.query.is_some()
            || !self.no_conditions()
            || (!self.request.body.is_empty() && decode::<Empty>(self.request.body).is_none())
        {
            return invalid();
        }
        if let Err(reply) = self.surface(&[Capability::FilesCreate]) {
            return reply;
        }
        let key = match self.key("restore") {
            Ok(key) => key,
            Err(reply) => return reply,
        };
        match self.host.files().mutate_remote(
            self.subject,
            &key,
            RemoteFileMutation::Restore { id },
        ) {
            Ok(value) => native(
                StatusCode::OK,
                json!({
                    "id": id,
                    "sha256": value["sha256"],
                    "size": value["size"].as_str().and_then(|s| s.parse::<u64>().ok()),
                }),
            ),
            Err(FileError::NotFound) => error(StatusCode::NOT_FOUND, "trash_entry_not_found"),
            // Something now occupies the original path.
            Err(FileError::Conflict(_)) => error(StatusCode::CONFLICT, "restore_target_exists"),
            Err(e) => problem(e),
        }
    }
    /// `DELETE trash/{id}` removes the copy for good. Irreversible; audited.
    fn purge(&self, id: &str) -> Reply {
        if self.request.query.is_some() || !self.no_conditions() || !self.request.body.is_empty() {
            return invalid();
        }
        if let Err(reply) = self.surface(&[Capability::FilesDelete]) {
            return reply;
        }
        match self.host.files().purge_trash_entry(self.subject, id) {
            Ok(()) => no_content(),
            Err(FileError::NotFound) => error(StatusCode::NOT_FOUND, "trash_entry_not_found"),
            Err(e) => problem(e),
        }
    }

    fn upload_view(&self, id: &str, status: &vesta_control::files::UploadStatus) -> Value {
        json!({
            "uploadId": id,
            "purpose": "file",
            "path": status.path.as_str(),
            "size": status.size,
            "received": status.received,
            "chunkSize": MAX_UPLOAD_CHUNK_BYTES,
            "expiresAt": status.expires_at,
        })
    }
    fn upload_id(id: &str) -> Result<UploadId, Reply> {
        UploadId::parse(id).map_err(|_| error(StatusCode::NOT_FOUND, "upload_not_found"))
    }
    fn upload_problem(e: FileError) -> Reply {
        match e {
            FileError::NotFound => error(StatusCode::NOT_FOUND, "upload_not_found"),
            other => problem(other),
        }
    }

    /// `POST uploads` `{purpose:"file", path, size, sha256, expectedSha256?}`:
    /// reserve a private staging file. `expectedSha256` names the file the
    /// upload will replace; without it the upload creates a new file.
    fn begin_upload(&self) -> Reply {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields, rename_all = "camelCase")]
        struct Begin {
            purpose: String,
            path: String,
            size: u64,
            sha256: String,
            #[serde(default)]
            expected_sha256: Option<String>,
        }
        if self.request.query.is_some() || !self.no_conditions() {
            return invalid();
        }
        // Pack purposes stage into the pack draft's own uploads.
        if self.request.body.len() <= MAX_JSON_BYTES
            && decode::<Value>(self.request.body).is_some_and(|v| {
                v["purpose"]
                    .as_str()
                    .is_some_and(|p| super::pack_v1::PURPOSES.contains(&p))
            })
        {
            let key = match self.key("upload") {
                Ok(key) => key,
                Err(reply) => return reply,
            };
            return super::pack_v1::begin_upload(
                self.host,
                self.subject,
                self.request.server,
                &key,
                self.request.body,
            );
        }
        // Resource pack archives stage into the hosted pack's own uploads.
        if self.request.body.len() <= MAX_JSON_BYTES
            && decode::<Value>(self.request.body)
                .is_some_and(|v| v["purpose"].as_str() == Some(super::resource_packs_v1::PURPOSE))
        {
            let key = match self.key("upload") {
                Ok(key) => key,
                Err(reply) => return reply,
            };
            return super::resource_packs_v1::begin_upload(
                self.host,
                self.subject,
                self.request.server,
                &key,
                self.request.body,
            );
        }
        let input = match self.json::<Begin>() {
            Ok(input) => input,
            Err(reply) => return reply,
        };
        if input.purpose != "file" {
            return error(StatusCode::BAD_REQUEST, "upload_purpose_unsupported");
        }
        let Some(path) = relative(&input.path) else {
            return invalid();
        };
        if !hash(&input.sha256) || input.expected_sha256.as_deref().is_some_and(|s| !hash(s)) {
            return invalid();
        }
        let precondition = input
            .expected_sha256
            .map_or(WritePrecondition::Absent, WritePrecondition::Matches);
        let capability = match precondition {
            WritePrecondition::Absent => Capability::FilesCreate,
            WritePrecondition::Matches(_) => Capability::FilesOverwrite,
        };
        if let Err(reply) = self.surface(&[capability]) {
            return reply;
        }
        let key = match self.key("upload") {
            Ok(key) => key,
            Err(reply) => return reply,
        };
        let files = self.host.files();
        let value = match files.mutate_remote(
            self.subject,
            &key,
            RemoteFileMutation::Begin {
                path: &path,
                precondition: &precondition,
                total_size: input.size,
                sha256: &input.sha256,
            },
        ) {
            Ok(value) => value,
            Err(e) => return problem(e),
        };
        let Some(id) = value["upload_id"].as_str() else {
            return error(StatusCode::SERVICE_UNAVAILABLE, "temporarily_unavailable");
        };
        let status = match Self::upload_id(id).and_then(|parsed| {
            files
                .upload_status(self.subject, &parsed)
                .map_err(Self::upload_problem)
        }) {
            Ok(status) => status,
            Err(reply) => return reply,
        };
        let mut reply = native(StatusCode::CREATED, self.upload_view(id, &status));
        let location = format!("/v1/servers/{}/uploads/{id}", self.request.server);
        if let Ok(location) = http::HeaderValue::from_str(&location) {
            reply.headers_mut().insert(http::header::LOCATION, location);
        }
        reply
    }
    /// `GET uploads/{id}`: how much is staged, so a client can resume.
    fn upload_status(&self, id: &str) -> Reply {
        if self.request.query.is_some() || !self.no_conditions() || !self.request.body.is_empty() {
            return invalid();
        }
        if id.starts_with(super::pack_v1::UPLOAD_PREFIX) {
            return super::pack_v1::upload_status(self.host, self.subject, id);
        }
        if id.starts_with(super::resource_packs_v1::UPLOAD_PREFIX) {
            return super::resource_packs_v1::upload_status(self.host, self.subject, id);
        }
        if let Err(reply) = self.surface(&[Capability::FilesCreate, Capability::FilesOverwrite]) {
            return reply;
        }
        let parsed = match Self::upload_id(id) {
            Ok(id) => id,
            Err(reply) => return reply,
        };
        match self.host.files().upload_status(self.subject, &parsed) {
            Ok(status) => native(StatusCode::OK, self.upload_view(id, &status)),
            Err(e) => Self::upload_problem(e),
        }
    }
    /// `PUT uploads/{id}` with `Content-Range: bytes a-b/size`: stage one
    /// chunk of at most `chunkSize` bytes at offset `a`. Re-sending bytes
    /// that are already staged is accepted when they match.
    fn append(&self, id: &str) -> Reply {
        if self.request.query.is_some()
            || self.request.if_match.is_some()
            || self.request.if_none_match.is_some()
            || self.request.range.is_some()
            || self.request.if_range.is_some()
        {
            return invalid();
        }
        let Some((start, end, total)) = self.request.content_range.and_then(content_range) else {
            return error(StatusCode::BAD_REQUEST, "content_range_invalid");
        };
        if self.request.body.len() > MAX_UPLOAD_CHUNK_BYTES {
            return error(StatusCode::PAYLOAD_TOO_LARGE, "request_too_large");
        }
        if end - start + 1 != self.request.body.len() as u64 {
            return error(StatusCode::BAD_REQUEST, "content_range_invalid");
        }
        if id.starts_with(super::pack_v1::UPLOAD_PREFIX) {
            return super::pack_v1::append(
                self.host,
                self.subject,
                id,
                (start, total),
                self.request.body,
            );
        }
        if id.starts_with(super::resource_packs_v1::UPLOAD_PREFIX) {
            return super::resource_packs_v1::append(
                self.host,
                self.subject,
                id,
                (start, total),
                self.request.body,
            );
        }
        if let Err(reply) = self.surface(&[Capability::FilesCreate, Capability::FilesOverwrite]) {
            return reply;
        }
        let parsed = match Self::upload_id(id) {
            Ok(id) => id,
            Err(reply) => return reply,
        };
        let files = self.host.files();
        match files.upload_status(self.subject, &parsed) {
            Ok(status) if status.size == total => {}
            Ok(_) => return error(StatusCode::BAD_REQUEST, "content_range_invalid"),
            Err(e) => return Self::upload_problem(e),
        }
        let key = derived_key(&[
            b"append",
            id.as_bytes(),
            &start.to_be_bytes(),
            &Sha256::digest(self.request.body),
        ]);
        match files.mutate_remote(
            self.subject,
            &key,
            RemoteFileMutation::Append {
                id: &parsed,
                offset: start,
                bytes: self.request.body,
            },
        ) {
            Ok(_) => match files.upload_status(self.subject, &parsed) {
                Ok(status) => native(StatusCode::OK, self.upload_view(id, &status)),
                Err(e) => Self::upload_problem(e),
            },
            // A gap or bytes that differ from what is staged.
            Err(FileError::Conflict(_)) => error(StatusCode::CONFLICT, "upload_offset_conflict"),
            Err(e) => Self::upload_problem(e),
        }
    }
    /// `DELETE uploads/{id}`: discard the staged bytes and the reservation.
    fn cancel_upload(&self, id: &str) -> Reply {
        if self.request.query.is_some() || !self.no_conditions() || !self.request.body.is_empty() {
            return invalid();
        }
        if id.starts_with(super::pack_v1::UPLOAD_PREFIX) {
            return super::pack_v1::cancel_upload(self.host, self.subject, id);
        }
        if id.starts_with(super::resource_packs_v1::UPLOAD_PREFIX) {
            return super::resource_packs_v1::cancel_upload(self.host, self.subject, id);
        }
        if let Err(reply) = self.surface(&[Capability::FilesCreate, Capability::FilesOverwrite]) {
            return reply;
        }
        let parsed = match Self::upload_id(id) {
            Ok(id) => id,
            Err(reply) => return reply,
        };
        let key = derived_key(&[b"cancel", id.as_bytes()]);
        match self.host.files().mutate_remote(
            self.subject,
            &key,
            RemoteFileMutation::Abort { id: &parsed },
        ) {
            Ok(_) => no_content(),
            Err(e) => Self::upload_problem(e),
        }
    }
}

/// `bytes a-b/size` with `a <= b < size`.
pub(crate) fn content_range(value: &str) -> Option<(u64, u64, u64)> {
    let (range, total) = value.trim().strip_prefix("bytes ")?.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let (start, end, total) = (decimal(start)?, decimal(end)?, decimal(total)?);
    (start <= end && end < total).then_some((start, end, total))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_range_needs_a_closed_range_inside_the_size() {
        assert_eq!(content_range("bytes 0-9/10"), Some((0, 9, 10)));
        assert_eq!(content_range("bytes 5-5/6"), Some((5, 5, 6)));
        for bad in [
            "bytes 0-10/10",
            "bytes 9-1/10",
            "bytes */10",
            "bytes 0-/10",
            "0-9/10",
            "bytes 00-9/10",
        ] {
            assert_eq!(content_range(bad), None, "{bad}");
        }
    }

    #[test]
    fn validators_are_quoted_or_bare_sha256() {
        let sha = "a".repeat(64);
        assert_eq!(validator(&format!("\"{sha}\"")), Some(sha.as_str()));
        assert_eq!(validator(&sha), Some(sha.as_str()));
        assert_eq!(validator(&format!("W/\"{sha}\"")), None);
        assert_eq!(validator("\"abc\""), None);
    }
}
