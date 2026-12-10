//! Tier-1 item 10: pack apply data-loss guards on the Host wire.
use super::*;
use sha2::{Digest, Sha256};
use std::sync::Arc;

fn send(
    host: &Host,
    auth: &str,
    method: &str,
    path: &str,
    headers: &str,
    body: &[u8],
) -> (u16, Value, http::HeaderMap) {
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
        let value = serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null);
        return (status, value, wire.3.clone());
    }
}

fn if_match(tag: &str) -> String {
    format!("If-Match: \"{tag}\"\r\n")
}

/// Ready fixture server with its worker imported.
fn ready_server(host: &Host, name: &str) -> (String, Uuid, std::path::PathBuf) {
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
    let game = host
        .router
        .imports()
        .unwrap()
        .servers_root()
        .join(&server)
        .join("game");
    (server, server_id, game)
}

fn draft_revision(host: &Host, server: &str) -> String {
    let (status, view, _) = send(
        host,
        &host.owner,
        "GET",
        &format!("/v1/servers/{server}/pack/draft"),
        "",
        b"",
    );
    assert_eq!(status, 200, "{view}");
    view["draft"]["revision"].as_str().unwrap().to_owned()
}

/// Stage `bytes` at `root`/`rel` on the draft; returns the new draft revision.
fn stage_draft_file(host: &Host, server: &str, root: &str, rel: &str, bytes: &[u8]) -> String {
    let revision = draft_revision(host, server);
    let sha = format!("{:x}", Sha256::digest(bytes));
    let begin = json!({"purpose":"packDraftFile","size":bytes.len(),"sha256":sha}).to_string();
    let uploads = format!("/v1/servers/{server}/uploads");
    static KEYS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let key = format!(
        "Idempotency-Key: pack-apply-upload-{:04}\r\n",
        KEYS.fetch_add(1, Ordering::SeqCst)
    );
    let (status, upload, _) = send(host, &host.owner, "POST", &uploads, &key, begin.as_bytes());
    assert_eq!(status, 201, "{upload}");
    let upload_id = upload["uploadId"].as_str().unwrap().to_owned();
    let range = format!(
        "Content-Range: bytes 0-{}/{}\r\n",
        bytes.len() - 1,
        bytes.len()
    );
    let (status, progress, _) = send(
        host,
        &host.owner,
        "PUT",
        &format!("{uploads}/{upload_id}"),
        &range,
        bytes,
    );
    assert_eq!(status, 200, "{progress}");
    let encoded = rel.replace('/', "%2F");
    let file = format!("/v1/servers/{server}/pack/draft/files?root={root}&path={encoded}");
    let attach = json!({"uploadId": upload_id}).to_string();
    let (status, draft, _) = send(
        host,
        &host.owner,
        "PUT",
        &file,
        &if_match(&revision),
        attach.as_bytes(),
    );
    assert_eq!(status, 200, "{draft}");
    draft["revision"].as_str().unwrap().to_owned()
}

fn plan_draft(host: &Host, server: &str, revision: &str) -> Value {
    let body = json!({"source":"draft","revision":revision}).to_string();
    let (status, plan, _) = send(
        host,
        &host.owner,
        "POST",
        &format!("/v1/servers/{server}/pack/plans"),
        "",
        body.as_bytes(),
    );
    assert_eq!(status, 201, "{plan}");
    plan
}

fn wait_operation(host: &Host, server: &str, op_id: &str) -> Value {
    let path = format!("/v1/servers/{server}/operations/{op_id}");
    let until = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let (status, value, _) = send(host, &host.owner, "GET", &path, "", b"");
        assert_eq!(status, 200, "{value}");
        if !matches!(value["state"].as_str(), Some("queued" | "running")) {
            return value;
        }
        assert!(std::time::Instant::now() < until, "{value}");
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn apply_plan(host: &Host, server: &str, plan: &Value, body: &[u8]) -> (u16, Value) {
    let apply = format!(
        "/v1/servers/{server}/pack/plans/{}/apply",
        plan["planId"].as_str().unwrap()
    );
    let matching = if_match(plan["digest"].as_str().unwrap());
    let (status, value, _) = send(host, &host.owner, "POST", &apply, &matching, body);
    (status, value)
}

fn software_jobs(host: &Host, server: &str) -> Vec<Value> {
    let (status, list, _) = send(
        host,
        &host.owner,
        "GET",
        &format!("/v1/servers/{server}/operations?kind=software"),
        "",
        b"",
    );
    assert_eq!(status, 200, "{list}");
    list["items"].as_array().cloned().unwrap_or_default()
}

fn pending_ids(link: &Value) -> Vec<Value> {
    link.get("pendingIds")
        .or_else(|| link.get("pending_ids"))
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default()
}

/// A file that appears after review is not overwritten; nothing is claimed installed.
#[test]
fn changed_destination_after_review_fails_without_identity_or_file_success() {
    let host = create_host(Arc::new(FakeInstaller::default()));
    let (server, server_id, game) = ready_server(&host, "PackConflict");
    let revision = stage_draft_file(&host, &server, "overrides", "mods/a.jar.disabled", b"pack");
    let plan = plan_draft(&host, &server, &revision);
    assert_eq!(plan["choicesRequired"], json!([]), "{plan}");
    std::fs::create_dir_all(game.join("mods")).unwrap();
    std::fs::write(game.join("mods/a.jar.disabled"), b"arrived after plan").unwrap();

    let (status, op) = apply_plan(&host, &server, &plan, b"");
    assert_eq!(status, 202, "{op}");
    let op_id = op["operationId"].as_str().unwrap().to_owned();
    let done = wait_operation(&host, &server, &op_id);
    assert_eq!(done["state"], "failed", "{done}");
    assert_eq!(
        std::fs::read(game.join("mods/a.jar.disabled")).unwrap(),
        b"arrived after plan"
    );

    let (status, linked, _) = send(
        &host,
        &host.owner,
        "GET",
        &format!("/v1/servers/{server}/pack/link"),
        "",
        b"",
    );
    assert_eq!(status, 200, "{linked}");
    assert_eq!(linked["state"], "staged_until_restart", "{linked}");
    assert!(linked["installed"].is_null(), "{linked}");
    assert!(!pending_ids(&linked).is_empty(), "{linked}");

    let (status, content, _) = send(
        &host,
        &host.owner,
        "GET",
        &format!("/v1/servers/{server}/content"),
        "",
        b"",
    );
    assert_eq!(status, 200, "{content}");
    let row = content["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["path"] == "mods/a.jar.disabled")
        .unwrap();
    assert_eq!(
        row.get("pendingError").or_else(|| row.get("pending_error")),
        Some(&json!("file_conflict")),
        "{row}"
    );

    let host = host.restart(fake_env(), Some(Arc::new(FakeInstaller::default())));
    host.router.import_worker(server_id).expect("worker");
    let done = wait_operation(&host, &server, &op_id);
    assert_eq!(done["state"], "failed", "{done}");
    let (status, linked, _) = send(
        &host,
        &host.owner,
        "GET",
        &format!("/v1/servers/{server}/pack/link"),
        "",
        b"",
    );
    assert_eq!(status, 200, "{linked}");
    assert_eq!(linked["state"], "staged_until_restart", "{linked}");
    assert!(linked["installed"].is_null(), "{linked}");
    assert!(!pending_ids(&linked).is_empty(), "{linked}");
    let game = host
        .router
        .imports()
        .unwrap()
        .servers_root()
        .join(&server)
        .join("game");
    assert_eq!(
        std::fs::read(game.join("mods/a.jar.disabled")).unwrap(),
        b"arrived after plan"
    );
}

/// Concurrent apply of one reviewed plan yields one job and one on-disk effect.
#[test]
fn concurrent_apply_of_one_reviewed_plan_has_one_job_and_one_effect() {
    let host = create_host(Arc::new(FakeInstaller::default()));
    let (server, _, game) = ready_server(&host, "PackConcurrent");
    let revision = stage_draft_file(
        &host,
        &server,
        "overrides",
        "config/retry.bin",
        b"exact bytes",
    );
    let plan = plan_draft(&host, &server, &revision);
    let apply = format!(
        "/v1/servers/{server}/pack/plans/{}/apply",
        plan["planId"].as_str().unwrap()
    );
    let matching = if_match(plan["digest"].as_str().unwrap());
    let address = host.transport.as_ref().unwrap().local_addr();
    let owner = host.owner.clone();
    let headers = format!("Authorization: {owner}\r\n{matching}");
    let apply_path = apply.clone();
    let (a, b) = std::thread::scope(|scope| {
        let headers_a = headers.clone();
        let path_a = apply_path.clone();
        let a = scope.spawn(move || {
            let mut wire = Wire::connect(address);
            wire.raw("POST", &path_a, &headers_a, b"")
        });
        let headers_b = headers;
        let path_b = apply_path;
        let b = scope.spawn(move || {
            let mut wire = Wire::connect(address);
            wire.raw("POST", &path_b, &headers_b, b"")
        });
        (a.join().unwrap(), b.join().unwrap())
    });
    let a_json = serde_json::from_slice::<Value>(&a.1).unwrap_or(Value::Null);
    let b_json = serde_json::from_slice::<Value>(&b.1).unwrap_or(Value::Null);
    assert!(
        matches!(a.0, 202 | 412) && matches!(b.0, 202 | 412),
        "a={} {} b={} {}",
        a.0,
        a_json,
        b.0,
        b_json
    );
    let accepted: Vec<_> = [(a.0, a_json), (b.0, b_json)]
        .into_iter()
        .filter(|(status, _)| *status == 202)
        .collect();
    assert!(!accepted.is_empty(), "at least one apply must be accepted");
    let op_ids: std::collections::BTreeSet<_> = accepted
        .iter()
        .map(|(_, body)| body["operationId"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(op_ids.len(), 1, "{op_ids:?}");
    let op_id = op_ids.into_iter().next().unwrap();
    let done = wait_operation(&host, &server, &op_id);
    assert_eq!(done["state"], "succeeded", "{done}");
    let jobs = software_jobs(&host, &server);
    let software: Vec<_> = jobs.iter().filter(|j| j["operationId"] == op_id).collect();
    assert_eq!(software.len(), 1, "{jobs:?}");
    assert_eq!(
        std::fs::read(game.join("config/retry.bin")).unwrap(),
        b"exact bytes"
    );
}

/// A modified owned file needs an explicit choice; `keep` preserves local bytes.
#[test]
fn modified_owned_binary_requires_choice_and_keep_preserves_bytes() {
    let host = create_host(Arc::new(FakeInstaller::default()));
    let (server, _, game) = ready_server(&host, "PackChoices");
    let revision = stage_draft_file(
        &host,
        &server,
        "overrides",
        "mods/managed.jar.disabled",
        b"base",
    );
    let plan = plan_draft(&host, &server, &revision);
    let (status, op) = apply_plan(&host, &server, &plan, b"");
    assert_eq!(status, 202, "{op}");
    let done = wait_operation(&host, &server, op["operationId"].as_str().unwrap());
    assert_eq!(done["state"], "succeeded", "{done}");
    assert_eq!(
        std::fs::read(game.join("mods/managed.jar.disabled")).unwrap(),
        b"base"
    );

    std::fs::write(game.join("mods/managed.jar.disabled"), b"user").unwrap();
    let revision = stage_draft_file(
        &host,
        &server,
        "overrides",
        "mods/managed.jar.disabled",
        b"author2",
    );
    let plan = plan_draft(&host, &server, &revision);
    let required = plan["choicesRequired"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(
        required.iter().any(|p| p == "mods/managed.jar.disabled"),
        "{plan}"
    );
    let jobs_before = software_jobs(&host, &server).len();
    let (status, refused) = apply_plan(&host, &server, &plan, br#"{"choices":[]}"#);
    assert!(status >= 400, "{refused}");
    assert_eq!(software_jobs(&host, &server).len(), jobs_before);

    let keep = json!({
        "choices": [{"path": "mods/managed.jar.disabled", "choice": "keep"}]
    })
    .to_string();
    let (status, op) = apply_plan(&host, &server, &plan, keep.as_bytes());
    assert_eq!(status, 202, "{op}");
    let done = wait_operation(&host, &server, op["operationId"].as_str().unwrap());
    assert_eq!(done["state"], "succeeded", "{done}");
    assert_eq!(
        std::fs::read(game.join("mods/managed.jar.disabled")).unwrap(),
        b"user"
    );

    let revision = draft_revision(&host, &server);
    let plan = plan_draft(&host, &server, &revision);
    let required = plan["choicesRequired"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let body = if required.is_empty() {
        Vec::new()
    } else {
        json!({
            "choices": required.iter().map(|path| json!({
                "path": path,
                "choice": "replace"
            })).collect::<Vec<_>>()
        })
        .to_string()
        .into_bytes()
    };
    let (status, op) = apply_plan(&host, &server, &plan, &body);
    assert_eq!(status, 202, "{op}");
    let done = wait_operation(&host, &server, op["operationId"].as_str().unwrap());
    assert_eq!(done["state"], "succeeded", "{done}");
    assert_eq!(
        std::fs::read(game.join("mods/managed.jar.disabled")).unwrap(),
        b"author2"
    );
}
