//! Listener-free adapter for existing per-server management handlers.
use http::{Method, Response, StatusCode};
use vesta_control::worker::{ServerSubject, ServerWorker};

/// Only server-relative management suffixes and allowlisted metadata cross this
/// boundary. Host authentication, cookies and forwarding headers are absent.
pub struct WorkerRequest<'a> {
    pub method: &'a Method,
    pub path: &'a str,
    pub query: Option<&'a str>,
    pub body: &'a [u8],
    pub idempotency_key: Option<&'a str>,
    pub if_match: Option<&'a str>,
    pub if_none_match: Option<&'a str>,
    pub range: Option<&'a str>,
    pub if_range: Option<&'a str>,
}
/// Caller must already have authenticated the subject at the host boundary.
/// This is never mounted directly as a public subject-taking HTTP endpoint.
pub fn dispatch(
    worker: &dyn ServerWorker,
    subject: ServerSubject,
    request: WorkerRequest<'_>,
) -> Response<impl hyper::body::Body<Data = hyper::body::Bytes, Error = std::io::Error> + Send> {
    dispatch_inner(worker, subject, request)
}
fn dispatch_inner(
    worker: &dyn ServerWorker,
    subject: ServerSubject,
    request: WorkerRequest<'_>,
) -> crate::Reply {
    let host = match worker.authorize(subject) {
        Ok(host) => host,
        Err(e) => return crate::manage::management_error(e),
    };
    dispatch_authorized(&host, request)
}
fn dispatch_authorized(
    host: &vesta_control::host::NetworkHost,
    request: WorkerRequest<'_>,
) -> crate::Reply {
    let suffix = request.path.trim_start_matches('/');
    if suffix.is_empty()
        || suffix.contains('?')
        || suffix.contains('#')
        || suffix.split('/').any(|p| p == "." || p == "..")
        || suffix.contains('%')
    {
        return crate::manage::error(StatusCode::BAD_REQUEST, "invalid_request");
    }
    // Identity and SFTP belong to the host. Never expose the legacy authority
    // management endpoints or allow local per-server enrollment through a worker.
    if ["roles", "users", "devices", "invitations", "sftp"]
        .iter()
        .any(|p| suffix == *p || suffix.starts_with(&format!("{p}/")))
    {
        return crate::manage::error(StatusCode::FORBIDDEN, "management_forbidden");
    }
    // The caller's own projection on this server (server, principal, roles and
    // granted capabilities), computed from the trusted subject the host just
    // authorized, in the same shape as the per-server session projection.
    if suffix == "session" {
        if *request.method != http::Method::GET
            || request.query.is_some()
            || !request.body.is_empty()
        {
            return crate::manage::error(StatusCode::BAD_REQUEST, "invalid_request");
        }
        return match host.with_policy(|policy| {
            host.management()
                .session_projection("trusted-worker", policy)
        }) {
            Ok(Ok(value)) => crate::manage::ok(value),
            Ok(Err(e)) => crate::manage::management_error(e),
            Err(_) => {
                crate::manage::error(StatusCode::SERVICE_UNAVAILABLE, "temporarily_unavailable")
            }
        };
    }
    let path = format!("/api/v3/manage/{suffix}");
    if !crate::manage::implemented(&path) {
        return crate::manage::error(StatusCode::NOT_FOUND, "not_found");
    }
    if request.body.len() > 4 * 1024 * 1024 {
        return crate::manage::error(StatusCode::PAYLOAD_TOO_LARGE, "request_too_large");
    }
    let request = crate::manage::Request {
        tls_fingerprint: None,
        method: request.method,
        path: &path,
        query: request.query,
        // A private non-credential marker; the request-scoped facade authenticates
        // the supplied trusted subject and rechecks durable worker generation.
        authorization: Some("trusted-worker"),
        idempotency: request.idempotency_key,
        bytes: request.body,
        if_match: request.if_match,
        if_none_match: request.if_none_match,
        range: request.range,
        if_range: request.if_range,
    };
    crate::manage::dispatch(host, request)
}

/// Host-only projection; the registry/session checks precede this call.
pub(crate) fn dispatch_host(
    worker: &dyn ServerWorker,
    subject: ServerSubject,
    mut request: WorkerRequest<'_>,
    tls: std::sync::Arc<crate::tls::Material>,
    peer: std::net::IpAddr,
    downloads: std::sync::Arc<crate::Downloads<vesta_control::pack_access::RealtimeSession>>,
) -> crate::Reply {
    let server = subject.server_id;
    let host = match worker.authorize(subject) {
        Ok(h) => h,
        Err(e) => return crate::manage::management_error(e),
    };
    // Imported/created workers have no per-server HTTPS listener to bind this
    // handle. Async management (software plans, Java and hosting) runs on the
    // owning host transport runtime for the lifetime of the host listener.
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        host.sftp().set_owner_runtime(runtime);
    }
    let path = request.path;
    let reply = if let Some(suffix) = path.strip_prefix("manage/") {
        if matches!(suffix, "pack/sync" | "pack/artifact") {
            if *request.method != Method::GET {
                return crate::manage::error(StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed");
            }
            crate::pack_sync::dispatch_legacy_paired(
                &host,
                suffix == "pack/sync",
                request.query,
                Some("trusted-worker"),
                crate::routes::Requester {
                    downloads: downloads.clone(),
                    peer,
                },
                &tls,
            )
        } else {
            request.path = suffix;
            dispatch_authorized(&host, request)
        }
    } else if matches!(path, "pack/status" | "status") && *request.method == Method::GET {
        // Only the read routes. Tickets are issued by the host router, and the
        // legacy per-server identity and ticket routes stay unreachable here.
        let mapped = if path == "status" {
            "/api/v3/status".to_owned()
        } else {
            format!("/api/v2/{path}")
        };
        crate::routes::dispatch(
            &host,
            &mapped,
            request.query,
            Some("trusted-worker"),
            request.body,
            crate::routes::Requester {
                downloads: downloads.clone(),
                peer,
            },
            tls.clone(),
        )
    } else if path == "discovery" && *request.method == Method::POST {
        match vesta_protocol::discovery::decode_request(request.body)
            .and_then(|r| host.discover(&r))
            .and_then(|m| vesta_protocol::discovery::encode_manifest(&m))
        {
            Ok(bytes) => crate::response(http::StatusCode::OK, bytes, "application/json"),
            Err(_) => crate::manage::error(http::StatusCode::BAD_REQUEST, "invalid_request"),
        }
    } else {
        crate::manage::error(http::StatusCode::NOT_FOUND, "not_found")
    };
    translate_reply(path, reply, server)
}

/// Puts a worker's JSON reply in host terms: `server_id` fields carry the host's
/// server id, and URL fields that still point at a per-server listener path point
/// at this server's `/v1` path. Other text (console lines, MOTDs, file names,
/// player input) is never touched. Artifact and file bodies are left alone.
fn translate_reply(path: &str, mut reply: crate::Reply, server: uuid::Uuid) -> crate::Reply {
    use serde_json::Value;
    fn url_field(key: &str) -> bool {
        key == "url" || key.ends_with("_url") || key.ends_with("Url")
    }
    /// Only the path of a relative or absolute URL is considered.
    fn translate_url(url: &mut String, server: uuid::Uuid) {
        if url.contains("/v1/servers/") {
            return;
        }
        let start = if url.starts_with('/') {
            0
        } else if let Some(scheme) = url.find("://") {
            match url[scheme + 3..].find('/') {
                Some(at) => scheme + 3 + at,
                None => return,
            }
        } else {
            return;
        };
        for (old, new) in [
            ("/api/v3/manage/", "manage/"),
            ("/api/v2/pack/", "pack/"),
            ("/resource-packs/", "resource-packs/"),
        ] {
            if url[start..].starts_with(old) {
                url.replace_range(
                    start..start + old.len(),
                    &format!("/v1/servers/{server}/{new}"),
                );
                return;
            }
        }
    }
    fn rewrite(v: &mut Value, server: uuid::Uuid) {
        match v {
            Value::Object(map) => {
                for (key, value) in map {
                    match value {
                        _ if key == "server_id" => *value = serde_json::json!(server),
                        Value::String(url) if url_field(key) => translate_url(url, server),
                        _ => rewrite(value, server),
                    }
                }
            }
            Value::Array(a) => {
                for v in a {
                    rewrite(v, server)
                }
            }
            _ => {}
        }
    }
    // Preserve validators.
    if path != "manage/files/content"
        && reply
            .headers()
            .get("content-type")
            .is_some_and(|v| v == "application/json")
        && let crate::ReplyBody::Bytes(bytes) = reply.body_mut()
        && let Ok(mut value) = serde_json::from_slice::<Value>(bytes)
    {
        rewrite(&mut value, server);
        *bytes = serde_json::to_vec(&value).unwrap().into();
        let len = bytes.len();
        reply.headers_mut().insert("content-length", len.into());
    }
    reply
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{path::Path, sync::Arc, time::Duration};
    use uuid::Uuid;
    use vesta_control::{
        config::HostConfiguration,
        identity::{BuiltinRole, Capability},
        worker::*,
    };
    use vesta_state::{Clock, SystemClock};

    struct Fixture {
        worker: Option<Worker>,
        handle: WorkerHandle,
        subject: ServerSubject,
        policy: WorkerPolicy,
        _temp: tempfile::TempDir,
    }
    impl Fixture {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let base = temp.path();
            for dir in ["game/config", "private", "bin"] {
                std::fs::create_dir_all(base.join(dir)).unwrap();
            }
            std::fs::write(base.join("bin/inert"), b"").unwrap();
            std::fs::write(base.join("private/launch.toml"),"[minecraft]\nworking-directory = 'game'\n[launch]\nkind = 'native'\nexecutable = '../bin/inert'\nstop = 'console-stop'\n").unwrap();
            std::fs::write(base.join("game/config/test.txt"), b"worker content").unwrap();
            let document = "schema-version = 1\n[paths]\nstate = 'private-state'\ngame = 'game'\nscan-roots = ['game/config']\nlaunch-definition = 'private/launch.toml'\n[pack]\nname = 'Worker'\nversion = '1.0.0'\nrevision = 1\nminimum-revision = 1\nminecraft-version = '1.21.1'\nunresolved-disposition = 'embed-public'\n[pack-access]\nmode = 'minecraft'\n[listener]\nmode = 'disabled'\n[backups]\nrepository = 'backups'\n[backups.limits]\nmin-free-space = '0'\n[[backups.profile]]\nname = 'manual'\nmode = 'stopped'\nkeep-last = 3\n";
            let config =
                HostConfiguration::parse_toml(document.as_bytes(), base, Path::new("host.toml"))
                    .unwrap();
            std::fs::write(base.join("host.toml"), document).unwrap();
            let host = Uuid::new_v4();
            let server = Uuid::new_v4();
            let worker = Worker::open(config, Arc::new(SystemClock), None, host, server).unwrap();
            let handle = worker.handle();
            let now = SystemClock.millis();
            let subject = ServerSubject {
                host_id: host,
                server_id: server,
                account_id: Uuid::new_v4(),
                device_id: Uuid::new_v4(),
                generation: 1,
                issued_at_ms: now,
                expires_at_ms: now + 30_000,
                capabilities: BuiltinRole::Administrator
                    .capabilities()
                    .iter()
                    .map(|c| c.id().into())
                    .collect(),
            };
            let policy = WorkerPolicy {
                host_id: host,
                server_id: server,
                generation: 1,
                grants: vec![WorkerGrant {
                    account_id: subject.account_id,
                    device_id: subject.device_id,
                    role: ServerRole::Admin,
                    capabilities: subject.capabilities.clone(),
                }],
                whitelist_owners: Default::default(),
                whitelist_roles: Default::default(),
                activity_identities: Default::default(),
                access_sources_accounts: Default::default(),
            };
            assert!(handle.authorize(subject.clone()).is_err());
            handle.sync_policy(policy.clone()).unwrap();
            Self {
                worker: Some(worker),
                handle,
                subject,
                policy,
                _temp: temp,
            }
        }
        fn request(&self, subject: ServerSubject, path: &str, query: Option<&str>) -> crate::Reply {
            dispatch_inner(
                &self.handle,
                subject,
                WorkerRequest {
                    method: &Method::GET,
                    path,
                    query,
                    body: b"",
                    idempotency_key: None,
                    if_match: None,
                    if_none_match: None,
                    range: None,
                    if_range: None,
                },
            )
        }

        fn change_icon(
            &self,
            method: &Method,
            key: &str,
            png: &[u8],
            tag: Option<&str>,
        ) -> crate::Reply {
            dispatch_inner(
                &self.handle,
                self.subject.clone(),
                WorkerRequest {
                    method,
                    path: "server/icon",
                    query: None,
                    body: png,
                    idempotency_key: Some(key),
                    if_match: tag,
                    if_none_match: tag.is_none().then_some("*"),
                    range: None,
                    if_range: None,
                },
            )
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            assert!(matches!(
                self.worker
                    .take()
                    .unwrap()
                    .shutdown(Duration::from_secs(5))
                    .unwrap(),
                WorkerShutdown::Complete
            ));
        }
    }
    #[test]
    fn console_history_pages_latest_and_rotated_logs_with_stable_boundaries() {
        use std::io::Write;
        let f = Fixture::new();
        let logs = f._temp.path().join("game/logs");
        std::fs::create_dir(&logs).unwrap();
        let latest = logs.join("latest.log");
        std::fs::write(&latest, "one\r\ntwo\r\nthree\r\n").unwrap();
        let rotated = std::fs::File::create(logs.join("2000-01-01-2.log.gz")).unwrap();
        let mut gzip = flate2::write::GzEncoder::new(rotated, flate2::Compression::default());
        gzip.write_all(b"archive\n").unwrap();
        gzip.finish().unwrap();

        let page = |query: Option<&str>| {
            let reply = f.request(f.subject.clone(), "console", query);
            assert_eq!(reply.status(), http::StatusCode::OK);
            let crate::ReplyBody::Bytes(bytes) = reply.body() else {
                panic!("JSON reply");
            };
            serde_json::from_slice::<serde_json::Value>(bytes).unwrap()["data"].clone()
        };
        let initial = page(None);
        let first = initial["previous_cursor"].as_str().unwrap();
        std::fs::OpenOptions::new()
            .append(true)
            .open(latest)
            .unwrap()
            .write_all(b"four\n")
            .unwrap();
        let recent = page(Some(&format!("before={first}&limit=2")));
        assert_eq!(recent["items"][0]["text"], "two");
        assert_eq!(recent["items"][1]["text"], "three");
        let older = page(Some(&format!(
            "before={}",
            recent["previous_cursor"].as_str().unwrap()
        )));
        assert_eq!(older["items"][0]["text"], "one");
        let archive = page(Some(&format!(
            "before={}",
            older["previous_cursor"].as_str().unwrap()
        )));
        assert_eq!(archive["items"][0]["text"], "archive");
        assert!(archive["previous_cursor"].is_null());
        let invalid = f.request(
            f.subject.clone(),
            "console",
            Some(&format!("before={first}&cursor={first}")),
        );
        assert_eq!(invalid.status(), http::StatusCode::BAD_REQUEST);
    }

    #[test]
    fn host_translation_leaves_console_lines_and_motds_byte_identical() {
        let f = Fixture::new();
        let logs = f._temp.path().join("game/logs");
        std::fs::create_dir(&logs).unwrap();
        let line = "<Steve> try /api/v3/manage/files or /resource-packs/a.zip";
        std::fs::write(logs.join("latest.log"), format!("{line}\n")).unwrap();
        let server = f.subject.server_id;
        let body = |reply: crate::Reply| {
            let crate::ReplyBody::Bytes(bytes) = reply.body() else {
                panic!("JSON reply");
            };
            serde_json::from_slice::<serde_json::Value>(bytes).unwrap()
        };
        let anchor = body(f.request(f.subject.clone(), "console", None));
        let before = format!(
            "before={}",
            anchor["data"]["previous_cursor"].as_str().unwrap()
        );
        let reply = f.request(f.subject.clone(), "console", Some(&before));
        let console = body(translate_reply("manage/console", reply, server));
        assert_eq!(console["data"]["items"][0]["text"], line);

        // A URL field still moves to this server's /v1 path; the MOTD beside it does not.
        let published = crate::manage::ok(serde_json::json!({
            "url": "https://play.example:25500/resource-packs/a.zip",
            "motd": "Packs live at /resource-packs/a.zip",
        }));
        let published = body(translate_reply("manage/resource-packs", published, server));
        assert_eq!(
            published["data"]["url"],
            format!("https://play.example:25500/v1/servers/{server}/resource-packs/a.zip")
        );
        assert_eq!(
            published["data"]["motd"],
            "Packs live at /resource-packs/a.zip"
        );
    }

    #[test]
    fn trusted_worker_drives_console_files_players_pack_and_backups_without_bearer() {
        let f = Fixture::new();
        for (path, query) in [
            ("console", None),
            ("files", Some("path=config")),
            ("files/content", Some("path=config/test.txt")),
            ("players", None),
            ("pack", None),
            ("backups", None),
        ] {
            let reply = f.request(f.subject.clone(), path, query);
            if reply.status() != http::StatusCode::OK {
                if let crate::ReplyBody::Bytes(b) = reply.body() {
                    panic!("{path}: {} {}", reply.status(), String::from_utf8_lossy(b));
                }
                panic!("{path}: {}", reply.status());
            }
        }
        // No local identity or device credentials were minted by composition.
        let host = f.handle.authorize(f.subject.clone()).unwrap();
        assert_eq!(
            host.database()
                .read(
                    |c| Ok(c.query_row("SELECT count(*) FROM principals", [], |r| r
                        .get::<_, i64>(0))?)
                )
                .unwrap(),
            0
        );
        drop(host);
        for (path, body) in [
            ("files/mkdir", br#"{"path":"created-by-worker"}"#.as_slice()),
            ("backups/run", br#"{"profile":"manual"}"#.as_slice()),
        ] {
            let reply = dispatch_inner(
                &f.handle,
                f.subject.clone(),
                WorkerRequest {
                    method: &Method::POST,
                    path,
                    query: None,
                    body,
                    idempotency_key: Some("worker-test-idempotency-0001"),
                    if_match: None,
                    if_none_match: None,
                    range: None,
                    if_range: None,
                },
            );
            assert!(reply.status().is_success(), "{path}: {}", reply.status());
        }
        assert!(f._temp.path().join("game/created-by-worker").is_dir());
    }
    #[test]
    fn launcher_whitelist_activity_names_the_authenticated_host_member() {
        use vesta_control::{
            moderation::ModerationAction,
            operations::{Admission, GameCommand, GenerationId, Operations},
        };
        let f = Fixture::new();
        let mut policy = f.policy.clone();
        policy.activity_identities.insert(
            f.subject.device_id,
            WorkerActivityIdentity {
                display_name: "VerifiedAlex".into(),
                device_name: "Alex's launcher".into(),
            },
        );
        f.handle.sync_policy(policy).unwrap();
        let host = f.handle.authorize(f.subject.clone()).unwrap();
        let actor = host.management().authenticate("trusted-worker").unwrap();
        let ops = Operations::new(host.database().clone()).unwrap();
        let Admission::Created(operation) = ops
            .submit_game(
                &actor,
                GameCommand::Moderate {
                    expected_generation: GenerationId::parse_hex(
                        "11111111111111111111111111111111",
                    )
                    .unwrap(),
                    action: ModerationAction::WhitelistAdd {
                        player: "Steve".into(),
                    },
                },
                Some("launcher-whitelist-activity"),
            )
            .unwrap()
        else {
            panic!("expected a new operation");
        };
        let (_, activity) = ops.activity_get(&actor, &operation.id).unwrap().unwrap();
        let activity = serde_json::to_value(activity).unwrap();
        assert_eq!(
            activity["actor"],
            serde_json::json!({
                "principal_id": f.subject.account_id.to_string(),
                "display_name": "VerifiedAlex",
                "device_name": "Alex's launcher",
            })
        );
    }

    #[test]
    fn game_icon_read_distinguishes_projected_icons_and_honors_etags() {
        let f = Fixture::new();
        assert_eq!(
            f.request(f.subject.clone(), "server/game-icon", None)
                .status(),
            404
        );
        let host = f.handle.authorize(f.subject.clone()).unwrap();
        let game = std::fs::canonicalize(f._temp.path().join("game")).unwrap();
        let png = vesta_control::motd::fallback_icon();
        let db = host.database();
        db.write(|c| vesta_state::server_icon::store(c, Some(&game), Some(&png)))
            .unwrap();
        vesta_state::server_icon::reconcile(db.directory().path(), &game).unwrap();
        assert_eq!(
            f.request(f.subject.clone(), "server/game-icon", None)
                .status(),
            404
        );
        let path = game.join("server-icon.png");
        let manual = game.join("manual.png");
        std::fs::write(&manual, &png).unwrap();
        std::fs::rename(&manual, &path).unwrap();
        let response = f.request(f.subject.clone(), "server/game-icon", None);
        assert_eq!(response.status(), 200);
        let tag = response.headers()["etag"].to_str().unwrap();
        assert_eq!(f.handle.game_icon_etag().as_deref(), Some(tag));
        let response = dispatch_inner(
            &f.handle,
            f.subject.clone(),
            WorkerRequest {
                method: &Method::GET,
                path: "server/game-icon",
                query: None,
                body: b"",
                idempotency_key: None,
                if_match: None,
                if_none_match: Some(tag),
                range: None,
                if_range: None,
            },
        );
        assert_eq!(response.status(), 304);
        db.write(|c| vesta_state::server_icon::store(c, Some(&game), None))
            .unwrap();
        vesta_state::server_icon::reconcile(db.directory().path(), &game).unwrap();
        assert_eq!(std::fs::read(path).unwrap(), png);
    }

    fn manual_icon() -> Vec<u8> {
        use base64::{Engine, engine::general_purpose::STANDARD};
        // A 64x64 red PNG, distinct from the uploaded Vesta icon.
        STANDARD
            .decode(concat!(
                "iVBORw0KGgoAAAANSUhEUgAAAEAAAABACAYAAACqaXHeAAAAnklEQVR4nO3RsQ3AQBDDMO+/9GUM",
                "PhAV7A1rt92fTQ/QOkAX0DpAF9A6QBfQOkAX0DpAF9A6QBfQOkAX0DpAF9A6QBfQOkAX0DpAF9A6",
                "QBfQOkAX0DpAF9A6QBfQOkAX0DpAF9A6QBfQOkAX0DpAF9A6QBfQOkAX0DpAF9A6QBfQOkAX0DpA",
                "F9A6QBfQOkAX0DpAF9A6QBfQOuAeqCB9Q4jh0vohsdwAAAAASUVORK5CYII=",
            ))
            .unwrap()
    }

    #[test]
    fn uploaded_icon_stays_visible_until_projection_and_disk_changes_take_precedence() {
        use vesta_state::server_icon::{BACKUP_NAME, FILE_NAME, reconcile};
        let f = Fixture::new();
        let host = f.handle.authorize(f.subject.clone()).unwrap();
        let game = std::fs::canonicalize(f._temp.path().join("game")).unwrap();
        let path = game.join(FILE_NAME);
        let manual = manual_icon();
        let uploaded = vesta_control::motd::fallback_icon();
        let get = |leaf| f.request(f.subject.clone(), leaf, None);
        let stop = || reconcile(host.database().directory().path(), &game).unwrap();

        std::fs::write(&path, &manual).unwrap();
        assert_eq!(get("server/game-icon").status(), 200);
        assert!(
            f.change_icon(&Method::PUT, "upload-branding-icon", &uploaded, None)
                .status()
                .is_success()
        );
        // The process still owns the game: the old file is intact while the upload is staged.
        assert_eq!(std::fs::read(&path).unwrap(), manual);
        assert_eq!(get("server/game-icon").status(), 404);
        assert!(
            matches!(get("server/icon").body(), crate::ReplyBody::Bytes(bytes) if bytes == &uploaded)
        );
        stop();
        assert_eq!(std::fs::read(&path).unwrap(), uploaded);
        assert_eq!(std::fs::read(game.join(BACKUP_NAME)).unwrap(), manual);
        assert_eq!(get("server/game-icon").status(), 404);

        std::fs::remove_file(&path).unwrap();
        assert_eq!(get("server/icon").status(), 404);
        assert_eq!(f.handle.icon_etag(), None);
        stop();
        assert!(!path.exists());

        std::fs::write(&path, &manual).unwrap();
        assert!(
            matches!(get("server/game-icon").body(), crate::ReplyBody::Bytes(bytes) if bytes == &manual)
        );
        stop();
        assert_eq!(std::fs::read(&path).unwrap(), manual);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(get("server/game-icon").status(), 404);
        assert_eq!(get("server/icon").status(), 404);

        assert!(
            f.change_icon(&Method::PUT, "upload-after-removal", &uploaded, None)
                .status()
                .is_success()
        );
        assert!(
            matches!(get("server/icon").body(), crate::ReplyBody::Bytes(bytes) if bytes == &uploaded)
        );
        stop();
        assert_eq!(std::fs::read(&path).unwrap(), uploaded);
    }

    #[test]
    fn clearing_an_icon_ignores_the_current_manual_file_until_it_changes() {
        use vesta_state::server_icon::{FILE_NAME, reconcile};
        for upload in [false, true] {
            let f = Fixture::new();
            let host = f.handle.authorize(f.subject.clone()).unwrap();
            let game = std::fs::canonicalize(f._temp.path().join("game")).unwrap();
            let path = game.join(FILE_NAME);
            let manual = manual_icon();
            let uploaded = vesta_control::motd::fallback_icon();
            let get = |leaf| f.request(f.subject.clone(), leaf, None);

            std::fs::write(&path, &manual).unwrap();
            let mut current = get("server/game-icon");
            if upload {
                assert!(
                    f.change_icon(&Method::PUT, "upload-before-clear", &uploaded, None)
                        .status()
                        .is_success()
                );
                current = get("server/icon");
            }
            let tag = current.headers()["etag"].to_str().unwrap();
            assert!(
                f.change_icon(&Method::DELETE, "clear-branding-icon", b"", Some(tag))
                    .status()
                    .is_success()
            );
            reconcile(host.database().directory().path(), &game).unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), manual);
            assert_eq!(get("server/game-icon").status(), 404);
            assert_eq!(get("server/icon").status(), 404);

            std::fs::write(&path, &uploaded).unwrap();
            assert!(
                matches!(get("server/game-icon").body(), crate::ReplyBody::Bytes(bytes) if bytes == &uploaded)
            );
        }
    }

    #[test]
    fn image_preview_sniffs_content_and_enforces_the_byte_limit() {
        let f = Fixture::new();
        let preview = |path| f.request(f.subject.clone(), "files/image-preview", Some(path));
        let game = f._temp.path().join("game");
        std::fs::write(
            game.join("preview.bin"),
            vesta_control::motd::fallback_icon(),
        )
        .unwrap();
        let response = preview("path=preview.bin");
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["content-type"], "image/png");
        std::fs::write(game.join("active.png"), "<svg onload='alert(1)'/>").unwrap();
        assert_eq!(preview("path=active.png").status(), 415);
        std::fs::File::create(game.join("large.png"))
            .unwrap()
            .set_len(8 * 1024 * 1024 + 1)
            .unwrap();
        assert_eq!(preview("path=large.png").status(), 413);
    }

    #[test]
    fn host_owner_can_toggle_whitelist_sync_without_changing_access_sources() {
        let f = Fixture::new();
        assert_eq!(
            f.request(f.subject.clone(), "access-sources", None)
                .status(),
            403
        );
        let mut policy = f.policy.clone();
        policy.generation = 2;
        policy.access_sources_accounts.insert(f.subject.account_id);
        f.handle.sync_policy(policy.clone()).unwrap();
        let mut delegated = f.subject.clone();
        delegated.generation = policy.generation;
        assert_eq!(f.request(delegated, "access-sources", None).status(), 200);

        policy.generation = 3;
        policy.access_sources_accounts.clear();
        policy.grants[0].role = ServerRole::Owner;
        policy.grants[0].capabilities = BuiltinRole::Owner
            .capabilities()
            .iter()
            .filter(|capability| !capability.local_only())
            .map(|capability| capability.id().into())
            .collect();
        policy
            .whitelist_owners
            .insert(f.subject.account_id, "VerifiedOwner".into());
        f.handle.sync_policy(policy.clone()).unwrap();
        let mut subject = f.subject.clone();
        subject.generation = policy.generation;
        subject.capabilities = policy.grants[0].capabilities.clone();
        let response = f.request(subject.clone(), "access-sources", None);
        assert_eq!(response.status(), 200);
        let crate::ReplyBody::Bytes(bytes) = response.body() else {
            panic!("expected JSON");
        };
        let response: serde_json::Value = serde_json::from_slice(bytes).unwrap();
        let version = &response["data"]["version"];
        assert!(version.is_string(), "{response}");
        let patch = |key, body: serde_json::Value| {
            dispatch_inner(
                &f.handle,
                subject.clone(),
                WorkerRequest {
                    method: &Method::PATCH,
                    path: "access-sources",
                    query: None,
                    body: &serde_json::to_vec(&body).unwrap(),
                    idempotency_key: Some(key),
                    if_match: None,
                    if_none_match: None,
                    range: None,
                    if_range: None,
                },
            )
        };
        let denied = patch(
            "whitelist-worker-denied",
            serde_json::json!({"expected_version":version,"anonymous":"player"}),
        );
        assert_eq!(denied.status(), 403);
        let changed = patch(
            "whitelist-worker-toggle",
            serde_json::json!({"expected_version":version,"sync_whitelist":true}),
        );
        assert_eq!(changed.status(), 200);
        let crate::ReplyBody::Bytes(bytes) = changed.body() else {
            panic!("expected JSON");
        };
        let response: serde_json::Value = serde_json::from_slice(bytes).unwrap();
        assert_eq!(
            response["data"]["settings"]["sync_whitelist"], true,
            "{response}"
        );
        assert_eq!(
            response["data"]["settings"]["auto_whitelist_roles"],
            serde_json::json!(["*"])
        );
        let version = &response["data"]["version"];
        let invalid = patch(
            "whitelist-worker-invalid",
            serde_json::json!({
                "expected_version":version,"auto_whitelist_roles":["unknown"]
            }),
        );
        assert_eq!(invalid.status(), 400);
        let changed = patch(
            "whitelist-worker-roles",
            serde_json::json!({
                "expected_version":version,"auto_whitelist_roles":["owner","viewer"]
            }),
        );
        assert_eq!(changed.status(), 200);
    }

    #[test]
    fn role_sync_removes_only_the_stopped_server_entry_it_added() {
        let f = Fixture::new();
        let game = f._temp.path().join("game");
        std::fs::write(game.join("server.properties"), "online-mode=true\n").unwrap();
        let whitelist = game.join("whitelist.json");
        let manual = Uuid::new_v4();
        let automatic = Uuid::new_v4();
        std::fs::write(
            &whitelist,
            serde_json::to_vec(&serde_json::json!([
                {"uuid":manual,"name":"Manual"}
            ]))
            .unwrap(),
        )
        .unwrap();

        let mut policy = f.policy.clone();
        policy.generation += 1;
        policy.grants[0].role = ServerRole::Owner;
        policy.grants[0].capabilities = ServerRole::Owner
            .capabilities()
            .map(|c| c.id().into())
            .collect();
        policy
            .whitelist_roles
            .entry("viewer".into())
            .or_default()
            .extend([(manual, "Manual".into()), (automatic, "Automatic".into())]);
        f.handle.sync_policy(policy.clone()).unwrap();
        let mut subject = f.subject.clone();
        subject.generation = policy.generation;
        subject.capabilities = policy.grants[0].capabilities.clone();
        let response = f.request(subject.clone(), "access-sources", None);
        let crate::ReplyBody::Bytes(bytes) = response.body() else {
            panic!("expected JSON");
        };
        let value: serde_json::Value = serde_json::from_slice(bytes).unwrap();
        let body = serde_json::to_vec(&serde_json::json!({
            "expected_version":value["data"]["version"],"auto_whitelist_roles":["viewer"],
        }))
        .unwrap();
        let response = dispatch_inner(
            &f.handle,
            subject,
            WorkerRequest {
                method: &Method::PATCH,
                path: "access-sources",
                query: None,
                body: &body,
                idempotency_key: Some("whitelist-worker-select-viewer"),
                if_match: None,
                if_none_match: None,
                range: None,
                if_range: None,
            },
        );
        assert_eq!(response.status(), 200);
        let wait_for_list = |expected: &[&str]| {
            let until = std::time::Instant::now() + Duration::from_secs(8);
            loop {
                let names: Vec<_> = vesta_control::moderation::whitelist(&game)
                    .unwrap()
                    .into_iter()
                    .map(|entry| entry.name)
                    .collect();
                if names == expected {
                    break;
                }
                assert!(
                    std::time::Instant::now() < until,
                    "observed {names:?}, expected {expected:?}"
                );
                std::thread::sleep(Duration::from_millis(25));
            }
        };
        wait_for_list(&["Manual", "Automatic"]);
        policy.generation += 1;
        policy.whitelist_roles.get_mut("viewer").unwrap().clear();
        f.handle.sync_policy(policy).unwrap();
        wait_for_list(&["Manual"]);
    }

    #[test]
    fn trusted_worker_refuses_cross_server_stale_future_expired_and_missing_capability() {
        let f = Fixture::new();
        let mut wrong = f.subject.clone();
        wrong.server_id = Uuid::new_v4();
        assert_eq!(f.request(wrong, "console", None).status(), 401);
        for generation in [0, 2] {
            let mut s = f.subject.clone();
            s.generation = generation;
            assert_eq!(f.request(s, "console", None).status(), 401);
        }
        let mut expired = f.subject.clone();
        expired.expires_at_ms = expired.issued_at_ms;
        assert_eq!(f.request(expired, "console", None).status(), 401);
        let mut limited = f.subject.clone();
        limited
            .capabilities
            .retain(|c| c != Capability::ConsoleRead.id());
        assert_eq!(f.request(limited, "console", None).status(), 403);
        let mut policy = f.policy.clone();
        policy.generation = 2;
        f.handle.sync_policy(policy).unwrap();
        assert_eq!(f.request(f.subject.clone(), "console", None).status(), 401);
        assert!(f.handle.sync_policy(f.policy.clone()).is_err());
    }
    #[test]
    fn trusted_worker_rechecks_policy_on_retained_facade_and_refuses_legacy_identity_routes() {
        let f = Fixture::new();
        let facade = f.handle.authorize(f.subject.clone()).unwrap();
        assert!(
            facade
                .management()
                .authorize("no bearer", Capability::ConsoleRead, None)
                .is_ok()
        );
        assert_eq!(f.request(f.subject.clone(), "roles", None).status(), 403);
        let mut policy = f.policy.clone();
        policy.generation = 2;
        policy.grants.clear();
        f.handle.sync_policy(policy).unwrap();
        assert!(
            facade
                .management()
                .authorize("no bearer", Capability::ConsoleRead, None)
                .is_err()
        );
    }

    #[test]
    fn trusted_worker_restart_requires_sync_and_preserves_generation_floor() {
        let mut f = Fixture::new();
        let config = f
            .handle
            .authorize(f.subject.clone())
            .unwrap()
            .configuration()
            .clone();
        assert!(
            Worker::from_registry(
                None,
                config.clone(),
                Arc::new(SystemClock),
                None,
                f.subject.host_id
            )
            .unwrap()
            .is_none()
        );
        let mut policy = f.policy.clone();
        policy.generation = 2;
        f.handle.sync_policy(policy.clone()).unwrap();
        assert!(matches!(
            f.worker
                .take()
                .unwrap()
                .shutdown(Duration::from_secs(5))
                .unwrap(),
            WorkerShutdown::Complete
        ));
        let entry = vesta_control::machine::registry::ServerEntry {
            server_id: f.subject.server_id,
            name: "Worker".into(),
            game_port: 25565,
            state: vesta_control::machine::registry::ServerState::Stopped,
            visibility: vesta_control::machine::registry::Visibility::Private,
        };
        let worker = Worker::from_registry(
            Some(&entry),
            config,
            Arc::new(SystemClock),
            None,
            f.subject.host_id,
        )
        .unwrap()
        .unwrap();
        f.handle = worker.handle();
        f.worker = Some(worker);
        f.subject.generation = 2;
        assert!(f.handle.authorize(f.subject.clone()).is_err());
        assert!(f.handle.sync_policy(f.policy.clone()).is_err());
        f.handle.sync_policy(policy).unwrap();
        assert_eq!(f.request(f.subject.clone(), "console", None).status(), 200);
    }

    #[test]
    fn trusted_worker_host_owner_expansion_preserves_backup_restore_without_host_identity_authority()
     {
        let mut f = Fixture::new();
        f.subject.generation = 2;
        f.subject.capabilities = BuiltinRole::Owner
            .capabilities()
            .iter()
            .map(|c| c.id().into())
            .collect();
        let mut policy = f.policy.clone();
        policy.generation = 2;
        policy.grants[0].role = ServerRole::Owner;
        policy.grants[0].capabilities = f.subject.capabilities.clone();
        f.handle.sync_policy(policy).unwrap();
        let facade = f.handle.authorize(f.subject.clone()).unwrap();
        assert!(
            facade
                .management()
                .authorize("trusted", Capability::BackupsRestore, None)
                .is_ok()
        );
        assert!(
            facade
                .management()
                .authorize("trusted", Capability::SecurityManage, None)
                .is_err()
        );
    }
}
