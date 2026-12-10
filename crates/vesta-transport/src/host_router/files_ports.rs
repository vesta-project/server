//! Tier-1 item 11: files protected reads, path refusals, properties redaction,
//! and upload finish replay on the Host wire.
use super::*;
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::time::Instant;
use vesta_control::machine::owners::ServerRole;

fn send(
    host: &Host,
    auth: &str,
    method: &str,
    path: &str,
    headers: &str,
    body: &[u8],
) -> (u16, Vec<u8>, http::HeaderMap) {
    let until = std::time::Instant::now() + Duration::from_secs(65);
    loop {
        let mut wire = host.wire();
        let (status, bytes, _) = wire.raw(
            method,
            path,
            &format!("Authorization: {auth}\r\n{headers}"),
            body,
        );
        if status == 429 && std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_secs(2));
            continue;
        }
        return (status, bytes, wire.3.clone());
    }
}

fn send_json(
    host: &Host,
    auth: &str,
    method: &str,
    path: &str,
    headers: &str,
    body: &[u8],
) -> (u16, Value, http::HeaderMap) {
    let (status, bytes, headers) = send(host, auth, method, path, headers, body);
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        headers,
    )
}

fn code(value: &Value) -> &str {
    value["code"].as_str().unwrap_or_default()
}

fn sha(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn ready_server(host: &Host, name: &str, role: ServerRole) -> (String, std::path::PathBuf) {
    let server = refusal_server(host, name, role);
    let game = host
        .router
        .imports()
        .unwrap()
        .servers_root()
        .join(&server)
        .join("game");
    (server, game)
}

fn follow_status(host: &Host, auth: &str, server: &str, path: &str) -> u16 {
    let upgrade = format!(
        "{auth}\r\nConnection: upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n"
    );
    let mut wire = host.wire();
    let (status, _, _) = wire.raw(
        "GET",
        &format!("/v1/servers/{server}/files/follow?path={path}"),
        &format!("Authorization: {upgrade}"),
        b"",
    );
    status
}

/// Suspected bug: a lost-reply retry of the finishing PUT must replay, not 404.
#[test]
fn upload_finish_lost_reply_retry_replays_instead_of_404() {
    let host = create_host(Arc::new(FakeInstaller::default()));
    let (server, game) = ready_server(&host, "UploadReplay", ServerRole::Viewer);
    std::fs::create_dir_all(game.join("notes")).unwrap();
    let payload = b"abcdef";
    let begin = json!({
        "purpose": "file",
        "path": "notes/upload.txt",
        "size": payload.len(),
        "sha256": sha(payload)
    });
    let key = |name: &str| format!("Idempotency-Key: files-ports-{name}\r\n");
    let (status, begun, _) = send_json(
        &host,
        &host.owner,
        "POST",
        &format!("/v1/servers/{server}/uploads"),
        &key("begin-0001"),
        &serde_json::to_vec(&begin).unwrap(),
    );
    assert_eq!(status, 201, "{begun}");
    let id = begun["uploadId"].as_str().unwrap().to_owned();
    let range = format!(
        "Content-Range: bytes 0-{}/{}\r\n",
        payload.len() - 1,
        payload.len()
    );
    let (status, progress, _) = send_json(
        &host,
        &host.owner,
        "PUT",
        &format!("/v1/servers/{server}/uploads/{id}"),
        &range,
        payload,
    );
    assert_eq!(status, 200, "{progress}");
    assert_eq!(progress["received"], payload.len());

    let finish =
        format!("/v1/servers/{server}/files/content?path=notes%2Fupload.txt&uploadId={id}");
    let finish_headers = format!("If-None-Match: *\r\n{}", key("finish-0001"));
    let (status, first, _) = send_json(&host, &host.owner, "PUT", &finish, &finish_headers, b"");
    assert_eq!(status, 200, "{first}");
    assert_eq!(first["sha256"], sha(payload));
    assert_eq!(
        std::fs::read(game.join("notes/upload.txt")).unwrap(),
        payload
    );
    assert_eq!(
        send_json(
            &host,
            &host.owner,
            "GET",
            &format!("/v1/servers/{server}/uploads/{id}"),
            "",
            b""
        )
        .0,
        404
    );

    // Lost-reply retry of the same finishing PUT must replay the receipt.
    let (status, again, _) = send_json(&host, &host.owner, "PUT", &finish, &finish_headers, b"");
    assert_eq!(status, 200, "{again}");
    assert_eq!(again["sha256"], first["sha256"], "{again}");
    assert_eq!(again["path"], first["path"], "{again}");
    assert_eq!(
        std::fs::read(game.join("notes/upload.txt")).unwrap(),
        payload
    );
}

/// Protected documents and hard-linked aliases refuse on the new read routes.
#[test]
fn protected_files_and_aliases_refuse_on_new_read_routes() {
    let host = create_host(Arc::new(FakeInstaller::default()));
    let (server, game) = ready_server(&host, "ProtectedReads", ServerRole::PackUser);
    std::fs::write(game.join("whitelist.json"), b"private").unwrap();
    std::fs::hard_link(game.join("whitelist.json"), game.join("alias.log")).unwrap();

    for name in ["whitelist.json", "alias.log"] {
        let encoded = name;
        for (path, headers, owner_ok) in [
            (
                format!("files/content?path={encoded}"),
                "Range: bytes=0-1\r\n",
                400u16,
            ),
            (
                format!("files/content?path={encoded}&lines=1"),
                "",
                // lines uses the v1 problem mapper: protected → 403, linked → 400.
                if name == "whitelist.json" { 403 } else { 400 },
            ),
        ] {
            let (status, problem, _) = send_json(
                &host,
                &host.owner,
                "GET",
                &format!("/v1/servers/{server}/{path}"),
                headers,
                b"",
            );
            assert_eq!(status, owner_ok, "{name} owner {path}: {problem}");
            assert!(
                matches!(
                    code(&problem),
                    "invalid_request" | "file_path_protected" | "file_path_linked"
                ),
                "{name} owner {path}: {problem}"
            );
            let (status, problem, _) = send_json(
                &host,
                &host.stranger,
                "GET",
                &format!("/v1/servers/{server}/{path}"),
                headers,
                b"",
            );
            assert_eq!(
                (status, code(&problem)),
                (403, "management_forbidden"),
                "{name} pack-user {path}: {problem}"
            );
        }
        assert_eq!(
            follow_status(&host, &host.owner, &server, name),
            400,
            "{name} owner follow"
        );
        assert_eq!(
            follow_status(&host, &host.stranger, &server, name),
            403,
            "{name} pack-user follow"
        );
    }
}

/// Path spellings that escape the game tree are refused with 400.
#[test]
fn file_path_refusal_set_is_rejected_on_content() {
    let host = create_host(Arc::new(FakeInstaller::default()));
    let (server, _) = ready_server(&host, "PathRefusal", ServerRole::Viewer);
    for path in [
        ".vesta/secrets",
        ".git/config",
        "/etc/passwd",
        "C:/Windows/win.ini",
        "config/a.txt:ads",
        "config/CON",
        "config/a.txt.",
    ] {
        let (status, problem, _) = send_json(
            &host,
            &host.owner,
            "GET",
            &format!("/v1/servers/{server}/files/content?path={path}"),
            "",
            b"",
        );
        assert_eq!(
            (status, code(&problem)),
            (400, "invalid_request"),
            "{path}: {problem}"
        );
    }
}

/// Secrets and unknown property values are redacted on the wire.
#[test]
fn properties_redaction_hides_secrets_on_the_wire() {
    let host = create_host(Arc::new(FakeInstaller::default()));
    let (server, game) = ready_server(&host, "PropsRedact", ServerRole::Viewer);
    let initial = b"# comment retained\r\nonline-mode=true\r\nmotd=old\r\nrcon.password=fixture-secret\r\nunknown=C:\\private\\data\r\naccepts-transfers=false\r\ngenerator-settings={}\r\nlevel-name=world\r\nmanagement-server-secret=fixture-management-secret\r\n";
    std::fs::write(game.join("server.properties"), initial).unwrap();
    let (status, doc, _) = send_json(
        &host,
        &host.owner,
        "GET",
        &format!("/v1/servers/{server}/properties"),
        "",
        b"",
    );
    assert_eq!(status, 200, "{doc}");
    let values = &doc["values"];
    assert_eq!(values["rcon.password"], "[redacted]", "{doc}");
    assert_eq!(values["management-server-secret"], "[redacted]", "{doc}");
    assert_eq!(values["unknown"], "[redacted]", "{doc}");
    assert_eq!(values["accepts-transfers"], false, "{doc}");
    assert_eq!(values["generator-settings"], "{}", "{doc}");
    assert_eq!(values["level-name"], "world", "{doc}");
    let wire = doc.to_string();
    assert!(!wire.contains("fixture-secret"), "{wire}");
    assert!(!wire.contains("fixture-management-secret"), "{wire}");
    assert!(!wire.contains(r"C:\\private"), "{wire}");
    assert!(!wire.contains(r"C:\private"), "{wire}");
}

/// Server-route bodies above 4 MiB are refused before the body is read.
#[test]
fn server_route_body_above_4_mib_is_refused_before_body_read() {
    use std::io::{BufRead, Write};
    let host = create_host(Arc::new(FakeInstaller::default()));
    let (server, _) = ready_server(&host, "Body4MiB", ServerRole::Viewer);
    let mut wire = host.wire();
    write!(
        wire.0.get_mut(),
        "POST /v1/servers/{server}/console HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nAuthorization: {}\r\nContent-Length: {}\r\n\r\n",
        host.owner,
        4 * 1024 * 1024 + 1
    )
    .unwrap();
    wire.0.get_mut().flush().unwrap();
    let started = Instant::now();
    let mut line = String::new();
    wire.0.read_line(&mut line).unwrap();
    assert!(line.contains(" 413 "), "{line}");
    assert!(started.elapsed() < Duration::from_secs(2));
}

/// A pack draft upload chunk of 512 KiB + 1 is refused with 413.
#[test]
fn pack_upload_chunk_above_512_kib_is_refused() {
    let host = create_host(Arc::new(FakeInstaller::default()));
    let (server, _) = ready_server(&host, "PackChunk", ServerRole::Viewer);
    let size = 512 * 1024 + 1;
    let sha = format!("{:x}", Sha256::digest(vec![b'x'; size]));
    let begin = json!({"purpose":"packDraftFile","size":size,"sha256":sha}).to_string();
    let uploads = format!("/v1/servers/{server}/uploads");
    let (status, upload, _) = send_json(
        &host,
        &host.owner,
        "POST",
        &uploads,
        "Idempotency-Key: pack-chunk-oversize-0001\r\n",
        begin.as_bytes(),
    );
    assert_eq!(status, 201, "{upload}");
    let upload_id = upload["uploadId"].as_str().unwrap();
    let range = format!("Content-Range: bytes 0-{}/{}\r\n", size - 1, size);
    let (status, error, _) = send_json(
        &host,
        &host.owner,
        "PUT",
        &format!("{uploads}/{upload_id}"),
        &range,
        &vec![b'x'; size],
    );
    assert_eq!(
        (status, code(&error)),
        (413, "request_too_large"),
        "{error}"
    );
}
