//! Tier-1 item 6: pack ticket recheck at redemption after authority changes.
use super::*;
use sha2::{Digest, Sha256};
use vesta_control::machine::owners::{Actor, ServerRole};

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

/// Ready server with one published client pack and custom client mode on.
fn published_pack(host: &Host, name: &str) -> (String, Uuid, String, String) {
    let job = host.create_plan(new_body(name, None, Some(1024)));
    let (status, accepted) = host.create_apply(&job, &format!("{name}-create-key"), json!({}));
    assert_eq!(status, 202, "{accepted}");
    let id = accepted["operationId"].as_str().unwrap().to_owned();
    let ready = host.create_wait(&id, Duration::from_secs(60), |j| {
        !matches!(j["state"].as_str(), Some("applying" | "starting"))
    });
    assert_eq!(ready["state"], "ready", "{ready}");
    let server = accepted["serverId"].as_str().unwrap().to_owned();
    let server_id: Uuid = server.parse().unwrap();
    host.router.import_worker(server_id).expect("worker");
    let root = format!("/v1/servers/{server}");
    let base = format!("{root}/pack");
    let if_match = |tag: &str| format!("If-Match: \"{tag}\"\r\n");

    let (status, view, _) = send_json(host, &host.owner, "GET", &format!("{base}/draft"), "", b"");
    assert_eq!(status, 200, "{view}");
    let r0 = view["draft"]["revision"].as_str().unwrap().to_owned();
    let rename = br#"{"name":"Ticket pack"}"#;
    let (status, draft, _) = send_json(
        host,
        &host.owner,
        "PATCH",
        &format!("{base}/draft"),
        &if_match(&r0),
        rename,
    );
    assert_eq!(status, 200, "{draft}");
    let r1 = draft["revision"].as_str().unwrap().to_owned();

    let bytes = br#"{"ticket":"artifact"}"#;
    let sha = format!("{:x}", Sha256::digest(bytes));
    let begin = json!({"purpose":"packDraftFile","size":bytes.len(),"sha256":sha}).to_string();
    let uploads = format!("{root}/uploads");
    let (status, upload, _) = send_json(
        host,
        &host.owner,
        "POST",
        &uploads,
        "Idempotency-Key: ticket-upload-0001\r\n",
        begin.as_bytes(),
    );
    assert_eq!(status, 201, "{upload}");
    let upload_id = upload["uploadId"].as_str().unwrap().to_owned();
    let staged = format!("{uploads}/{upload_id}");
    let range = format!(
        "Content-Range: bytes 0-{}/{}\r\n",
        bytes.len() - 1,
        bytes.len()
    );
    let (status, _, _) = send(host, &host.owner, "PUT", &staged, &range, bytes);
    assert_eq!(status, 200);
    let file = format!("{base}/draft/files?root=overrides&path=config%2Fticket.json");
    let attach = json!({"uploadId": upload_id}).to_string();
    let (status, draft, _) = send_json(
        host,
        &host.owner,
        "PUT",
        &file,
        &if_match(&r1),
        attach.as_bytes(),
    );
    assert_eq!(status, 200, "{draft}");
    let r2 = draft["revision"].as_str().unwrap().to_owned();

    let body = json!({"source":"draft","revision":r2}).to_string();
    let (status, plan, _) = send_json(
        host,
        &host.owner,
        "POST",
        &format!("{base}/plans"),
        "",
        body.as_bytes(),
    );
    assert_eq!(status, 201, "{plan}");
    let digest = plan["digest"].as_str().unwrap().to_owned();
    let apply = format!("{base}/plans/{}/apply", plan["planId"].as_str().unwrap());
    let (status, op, _) = send_json(host, &host.owner, "POST", &apply, &if_match(&digest), b"");
    assert_eq!(status, 202, "{op}");
    let op_id = op["operationId"].as_str().unwrap().to_owned();
    let operation = format!("{root}/operations/{op_id}");
    let until = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let (status, value, _) = send_json(host, &host.owner, "GET", &operation, "", b"");
        assert_eq!(status, 200, "{value}");
        if !matches!(value["state"].as_str(), Some("queued" | "running")) {
            assert_eq!(value["state"], "succeeded", "{value}");
            break;
        }
        assert!(std::time::Instant::now() < until, "{value}");
        std::thread::sleep(Duration::from_millis(250));
    }

    let (status, preview, _) = send_json(
        host,
        &host.owner,
        "POST",
        &format!("{base}/preview"),
        "",
        json!({"draftRevision": r2}).to_string().as_bytes(),
    );
    assert_eq!(status, 200, "{preview}");
    let publish = json!({
        "draftRevision": r2,
        "reviewSha256": preview["reviewSha256"],
        "requiredUpdate": false,
    })
    .to_string();
    let (status, release, _) = send_json(
        host,
        &host.owner,
        "POST",
        &format!("{base}/releases"),
        &if_match("0"),
        publish.as_bytes(),
    );
    assert_eq!(status, 201, "{release}");
    let (status, summary, headers) = send_json(host, &host.owner, "GET", &base, "", b"");
    assert_eq!(status, 200, "{summary}");
    let tag = headers["etag"]
        .to_str()
        .unwrap()
        .trim_matches('"')
        .to_owned();
    let (status, summary, headers) = send_json(
        host,
        &host.owner,
        "PATCH",
        &base,
        &if_match(&tag),
        br#"{"minimumRelease":"1"}"#,
    );
    assert_eq!(status, 200, "{summary}");
    let tag = headers["etag"]
        .to_str()
        .unwrap()
        .trim_matches('"')
        .to_owned();
    let (status, _, _) = send_json(
        host,
        &host.owner,
        "PATCH",
        &base,
        &if_match(&tag),
        br#"{"clientMode":{"mode":"custom","allowCustomContent":false,"requireUpdate":false}}"#,
    );
    assert_eq!(status, 200);

    let nonce = "0".repeat(32);
    let (status, statement, _) = send_json(
        host,
        &host.owner,
        "GET",
        &format!("{base}/sync?installed=0&nonce={nonce}"),
        "",
        b"",
    );
    assert_eq!(status, 200, "{statement}");
    use base64::{Engine, engine::general_purpose::STANDARD};
    let payload: Value = serde_json::from_slice(
        &STANDARD
            .decode(statement["payloadBase64"].as_str().unwrap())
            .unwrap(),
    )
    .unwrap();
    let sha = payload["sha256"].as_str().unwrap().to_owned();
    let revision = payload["revision"].as_str().unwrap().to_owned();
    (server, server_id, sha, revision)
}

fn issue_ticket(host: &Host, auth: &str, server: &str) -> String {
    let (status, issued, _) = send_json(
        host,
        auth,
        "POST",
        &format!("/v1/servers/{server}/pack/ticket"),
        "",
        b"",
    );
    assert_eq!(status, 200, "{issued}");
    format!("Bearer {}", issued["ticket"].as_str().unwrap())
}

fn redeem(host: &Host, ticket: &str, server: &str, revision: &str, sha: &str) -> (u16, Vec<u8>) {
    let path = format!("/v1/servers/{server}/pack/artifact?revision={revision}&sha256={sha}");
    let (status, bytes, _) = send(host, ticket, "GET", &path, "", b"");
    (status, bytes)
}

fn assert_refused_without_bytes(status: u16, bytes: &[u8], label: &str) {
    assert!(
        matches!(status, 401 | 403),
        "{label}: expected 401/403, got {status} {}",
        String::from_utf8_lossy(bytes)
    );
    assert!(
        bytes.is_empty()
            || serde_json::from_slice::<Value>(bytes)
                .ok()
                .is_some_and(|v| v.get("code").is_some()),
        "{label}: reply leaked artifact bytes ({})",
        bytes.len()
    );
    assert_ne!(
        format!("{:x}", Sha256::digest(bytes)),
        format!("{:x}", Sha256::digest(br#"{"ticket":"artifact"}"#)),
        "{label}: pack bytes were served"
    );
}

/// An old pack ticket must be rechecked at redemption: ban, private default
/// access with the role cleared, and device revoke each refuse the download
/// and return no artifact bytes.
#[test]
fn pack_ticket_is_rechecked_after_ban_private_access_and_device_revoke() {
    let host = create_host(Arc::new(FakeInstaller::default()));
    let (server, server_id, sha, revision) = published_pack(&host, "TicketRecheck");
    let account = host
        .state
        .device(host.devices.1)
        .unwrap()
        .unwrap()
        .account_id;
    let revision_host = host.state.snapshot().unwrap().revision;
    host.state
        .set_server_role(
            Actor::LocalRecovery,
            server_id,
            account,
            Some(ServerRole::PackUser),
            revision_host,
        )
        .unwrap();

    // --- ban between issue and redemption ---
    let ticket = issue_ticket(&host, &host.stranger, &server);
    let game = host
        .router
        .imports()
        .unwrap()
        .servers_root()
        .join(&server)
        .join("game");
    std::fs::write(
        game.join("banned-players.json"),
        json!([{"uuid": account}]).to_string(),
    )
    .unwrap();
    let (status, bytes) = redeem(&host, &ticket, &server, &revision, &sha);
    assert_refused_without_bytes(status, &bytes, "after ban");
    let _ = std::fs::remove_file(game.join("banned-players.json"));

    // --- default access private + role removed ---
    let access_path = format!("/v1/servers/{server}/manage/default-access");
    let (status, access) = host.call("GET", &access_path, Value::Null, &host.owner);
    assert_eq!(status, 200, "{access}");
    let (status, public) = host.call(
        "PUT",
        &access_path,
        json!({
            "default_role_id": "pack-user",
            "visibility": "public",
            "expected_version": access["data"]["version"],
        }),
        &host.owner,
    );
    assert_eq!(status, 200, "{public}");
    let ticket = issue_ticket(&host, &host.stranger, &server);
    let (status, cleared) = host.call(
        "PUT",
        &access_path,
        json!({
            "default_role_id": null,
            "visibility": "private",
            "expected_version": public["data"]["version"],
        }),
        &host.owner,
    );
    assert_eq!(status, 200, "{cleared}");
    let revision_host = host.state.snapshot().unwrap().revision;
    host.state
        .set_server_role(
            Actor::LocalRecovery,
            server_id,
            account,
            None,
            revision_host,
        )
        .unwrap();
    let (status, bytes) = redeem(&host, &ticket, &server, &revision, &sha);
    assert_refused_without_bytes(status, &bytes, "after private + role removed");

    // --- device revoke ---
    let revision_host = host.state.snapshot().unwrap().revision;
    host.state
        .set_server_role(
            Actor::LocalRecovery,
            server_id,
            account,
            Some(ServerRole::PackUser),
            revision_host,
        )
        .unwrap();
    let ticket = issue_ticket(&host, &host.stranger, &server);
    let (status, _) = host.call(
        "DELETE",
        &format!("/v1/host/devices/{}", host.devices.1),
        Value::Null,
        &host.owner,
    );
    assert_eq!(status, 204);
    let (status, bytes) = redeem(&host, &ticket, &server, &revision, &sha);
    assert_refused_without_bytes(status, &bytes, "after device revoke");
}
