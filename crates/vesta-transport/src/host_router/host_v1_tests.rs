//! Slice 4e-4 on the wire: creating and importing servers as Host operations,
//! uploads before a server exists, the import picker, the catalogue, Host
//! people and roles, and the Host audit. The created "game" is the inert test
//! fixture; nothing here launches Minecraft.
use super::super::{fake_env, fake_vanilla};
use super::*;

fn with(auth: &str, headers: &[(&str, &str)]) -> String {
    let mut out = auth.to_owned();
    for (name, value) in headers {
        out.push_str(&format!("\r\n{name}: {value}"));
    }
    out
}

fn code(value: &Value) -> &str {
    value["code"].as_str().unwrap_or_default()
}

impl Host {
    fn op_wait(&self, op: &str, done: impl Fn(&Value) -> bool) -> Value {
        let until = std::time::Instant::now() + Duration::from_secs(120);
        loop {
            let (status, value) = self.call_until(
                "GET",
                &format!("/v1/host/operations/{op}"),
                Value::Null,
                &self.owner,
                until,
            );
            assert_eq!(status, 200, "{value}");
            if done(&value) {
                return value;
            }
            assert!(std::time::Instant::now() < until, "did not settle: {value}");
            std::thread::sleep(Duration::from_millis(300));
        }
    }
    /// Raw request returning status, JSON body and the reply headers.
    fn raw_json(
        &self,
        method: &str,
        path: &str,
        headers: &str,
        body: &[u8],
    ) -> (u16, Value, http::HeaderMap) {
        let mut wire = self.wire();
        let (status, bytes, _) = wire.raw(method, path, headers, body);
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
            wire.3.clone(),
        )
    }
    fn stranger_account(&self) -> String {
        let (status, people) = self.call("GET", "/v1/host/people", Value::Null, &self.owner);
        assert_eq!(status, 200, "{people}");
        people["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["role"].is_null())
            .unwrap()["accountId"]
            .as_str()
            .unwrap()
            .to_owned()
    }
}

#[test]
fn v1_create_is_one_operation_applied_with_its_digest() {
    let host = create_host(Arc::new(FakeInstaller::default()));
    let (_, info) = host.call("GET", "/v1/host", Value::Null, &host.owner);
    for capability in [
        "server-create-v1",
        "catalogue-v1",
        "host-people-v1",
        "host-audit-v1",
    ] {
        assert!(
            info["capabilities"]
                .as_array()
                .unwrap()
                .contains(&json!(capability)),
            "{capability}"
        );
    }
    let port = free_port();
    let body = json!({"source":"new","name":"Fresh","minecraftVersion":"26.1",
        "software":{"kind":"vanilla","build":null,"loaderVersion":null},
        "gamePort":port,"memoryMiB":1024});
    // A key is required; fields of another source are refused; the EULA is
    // never part of the request.
    let (status, error) = host.call("POST", "/v1/servers", body.clone(), &host.owner);
    assert_eq!(
        (status, code(&error)),
        (400, "idempotency_key_required"),
        "{error}"
    );
    let keyed = with(&host.owner, &[("Idempotency-Key", "create-v1-key-0001")]);
    let mut mixed = body.clone();
    mixed["uploadId"] = json!(Uuid::new_v4());
    assert_eq!(host.call("POST", "/v1/servers", mixed, &keyed).0, 400);
    let mut eula = body.clone();
    eula["eulaAccepted"] = json!(true);
    assert_eq!(host.call("POST", "/v1/servers", eula, &keyed).0, 400);
    // Someone without `host.servers.create` is refused.
    let stranger = with(&host.stranger, &[("Idempotency-Key", "create-v1-key-0002")]);
    let (status, error) = host.call("POST", "/v1/servers", body.clone(), &stranger);
    assert_eq!((status, code(&error)), (403, "forbidden"), "{error}");

    let (status, started, headers) = host.raw_json(
        "POST",
        "/v1/servers",
        &format!(
            "Authorization: {}\r\nIdempotency-Key: create-v1-key-0001\r\nContent-Type: application/json\r\n",
            host.owner
        ),
        &serde_json::to_vec(&body).unwrap(),
    );
    assert_eq!(status, 202, "{started}");
    let op = started["operationId"].as_str().unwrap().to_owned();
    assert!(op.starts_with("create-"), "{op}");
    assert_eq!(started["kind"], "server.create");
    assert_eq!(
        headers.get("location").unwrap(),
        &format!("/v1/host/operations/{op}")
    );
    // The same key and body return the same operation; another body conflicts.
    let (status, again) = host.call("POST", "/v1/servers", body.clone(), &keyed);
    assert_eq!(
        (status, again["operationId"].as_str()),
        (202, Some(op.as_str()))
    );
    let mut other = body.clone();
    other["name"] = json!("Other");
    let (status, error) = host.call("POST", "/v1/servers", other, &keyed);
    assert_eq!((status, code(&error)), (409, "idempotency_conflict"));

    let reviewed = host.op_wait(&op, |o| o["state"] != "planning");
    assert_eq!(reviewed["state"], "review", "{reviewed}");
    let review = &reviewed["review"];
    let digest = review["digest"].as_str().unwrap().to_owned();
    assert!(review.get("confirmation").is_none());
    assert_eq!(review["summary"]["name"], "Fresh");
    assert_eq!(reviewed["cancellable"], true);
    // The stranger cannot read it.
    assert_eq!(
        host.call(
            "GET",
            &format!("/v1/host/operations/{op}"),
            Value::Null,
            &host.stranger
        )
        .0,
        403
    );
    let apply = format!("/v1/host/operations/{op}/apply");
    // `eulaAccepted` only records consent for this fake inert server. It never
    // launches Minecraft, so nothing is actually agreed to.
    let accept = json!({"acknowledgedWarnings":review["warnings"],"eulaAccepted":true});
    let (status, error) = host.call(
        "POST",
        &apply,
        accept.clone(),
        &with(&host.owner, &[("Idempotency-Key", "apply-v1-key-0001")]),
    );
    assert_eq!(
        (status, code(&error)),
        (428, "precondition_required"),
        "{error}"
    );
    let (status, error) = host.call(
        "POST",
        &apply,
        accept.clone(),
        &with(
            &host.owner,
            &[
                ("Idempotency-Key", "apply-v1-key-0001"),
                ("If-Match", "\"not-it\""),
            ],
        ),
    );
    assert_eq!(
        (status, code(&error)),
        (412, "precondition_failed"),
        "{error}"
    );
    let quoted = format!("\"{digest}\"");
    let (status, error) = host.call(
        "POST",
        &apply,
        json!({"acknowledgedWarnings":review["warnings"],"eulaAccepted":false}),
        &with(
            &host.owner,
            &[
                ("Idempotency-Key", "apply-v1-key-0002"),
                ("If-Match", &quoted),
            ],
        ),
    );
    assert_eq!((status, code(&error)), (400, "eula_required"), "{error}");
    let applying = with(
        &host.owner,
        &[
            ("Idempotency-Key", "apply-v1-key-0003"),
            ("If-Match", &quoted),
        ],
    );
    let (status, applied) = host.call("POST", &apply, accept.clone(), &applying);
    assert_eq!(status, 202, "{applied}");
    let server = applied["serverId"].as_str().unwrap().to_owned();
    // A retry with the same key is the same apply.
    let (status, again) = host.call("POST", &apply, accept.clone(), &applying);
    assert_eq!(
        (status, again["serverId"].as_str()),
        (202, Some(server.as_str())),
        "{again}"
    );
    let ready = host.op_wait(&op, |o| !matches!(o["state"].as_str(), Some("applying")));
    assert_eq!(ready["state"], "ready", "{ready}");
    assert!(ready["review"]["digest"].is_null());
    assert_eq!(ready["serverId"], server);
    // The created server's folder holds the owner's recorded acceptance.
    let eula = std::fs::read_to_string(
        host.temp
            .path()
            .join("servers")
            .join(&server)
            .join("game/eula.txt"),
    )
    .unwrap();
    assert!(eula.contains("eula=true"));
    // Unknown and malformed operations.
    for path in [
        format!("/v1/host/operations/create-{}", Uuid::new_v4()),
        "/v1/host/operations/backup-1".to_owned(),
        "/v1/host/operations/create-not-a-uuid".to_owned(),
    ] {
        let (status, error) = host.call("GET", &path, Value::Null, &host.owner);
        assert_eq!(
            (status, code(&error)),
            (404, "operation_not_found"),
            "{path}"
        );
    }
    let (status, _, headers) = host.raw_json(
        "PUT",
        &format!("/v1/host/operations/{op}"),
        &format!("Authorization: {}\r\n", host.owner),
        b"",
    );
    assert_eq!(
        (status, headers.get("allow").unwrap()),
        (405, &http::HeaderValue::from_static("GET"))
    );
}

#[test]
fn v1_cancel_resolve_and_start_act_on_the_operation() {
    let host = create_host(Arc::new(FakeInstaller::default()));
    let body = json!({"source":"new","name":"Cancelled","minecraftVersion":"26.1",
        "software":{"kind":"vanilla","build":null,"loaderVersion":null},
        "gamePort":free_port(),"memoryMiB":1024});
    let (status, started) = host.call(
        "POST",
        "/v1/servers",
        body,
        &with(&host.owner, &[("Idempotency-Key", "cancel-v1-key-0001")]),
    );
    assert_eq!(status, 202, "{started}");
    let op = started["operationId"].as_str().unwrap().to_owned();
    host.op_wait(&op, |o| o["state"] == "review");
    // Nothing to resume; an unknown choice is refused.
    let resolve = format!("/v1/host/operations/{op}/resolve");
    let (status, error) = host.call("POST", &resolve, json!({"choice":"resume"}), &host.owner);
    assert_eq!(
        (status, code(&error)),
        (409, "operation_conflict"),
        "{error}"
    );
    let (status, error) = host.call("POST", &resolve, json!({"choice":"discard"}), &host.owner);
    assert_eq!(
        (status, code(&error)),
        (409, "recovery_choice_unavailable"),
        "{error}"
    );
    // Starting before anything was created conflicts.
    assert_eq!(
        host.call(
            "POST",
            &format!("/v1/host/operations/{op}/start"),
            Value::Null,
            &host.owner
        )
        .0,
        409
    );
    let (status, cancelled) = host.call(
        "POST",
        &format!("/v1/host/operations/{op}/cancel"),
        Value::Null,
        &host.owner,
    );
    assert_eq!(status, 200, "{cancelled}");
    assert_eq!(cancelled["state"], "cancelled");
    assert_eq!(cancelled["cancellable"], false);
}

#[test]
fn v1_host_uploads_stage_resumable_chunks_before_a_server_exists() {
    use sha2::Digest;
    let host = create_host(Arc::new(FakeInstaller::default()));
    let pack = zip_bytes(&[
        ("modrinth.index.json", b"{}"),
        ("overrides/config/a.txt", b"some config for the pack"),
    ]);
    let sha = hex::encode(sha2::Sha256::digest(&pack));
    let begin = |auth: &str, body: Value| host.call("POST", "/v1/host/uploads", body, auth);
    // Host owners only, one purpose, a size up to 2 GiB.
    let request = json!({"purpose":"serverCreate","size":pack.len(),"sha256":sha});
    assert_eq!(begin(&host.stranger, request.clone()).0, 403);
    let (status, error) = begin(&host.owner, json!({"purpose":"file","size":10}));
    assert_eq!((status, code(&error)), (400, "upload_purpose_unsupported"));
    let (status, error) = begin(
        &host.owner,
        json!({"purpose":"serverCreate","size":3u64 * 1024 * 1024 * 1024}),
    );
    assert_eq!((status, code(&error)), (413, "request_too_large"));
    let (status, upload, headers) = host.raw_json(
        "POST",
        "/v1/host/uploads",
        &format!(
            "Authorization: {}\r\nContent-Type: application/json\r\n",
            host.owner
        ),
        &serde_json::to_vec(&request).unwrap(),
    );
    assert_eq!(status, 201, "{upload}");
    let id = upload["uploadId"].as_str().unwrap().to_owned();
    assert_eq!(
        headers.get("location").unwrap(),
        &format!("/v1/host/uploads/{id}")
    );
    assert_eq!(upload["received"], 0);
    assert_eq!(upload["purpose"], "serverCreate");
    let chunk = |start: usize, bytes: &[u8]| {
        let mut wire = host.wire();
        let (status, body, _) = wire.raw(
            "PUT",
            &format!("/v1/host/uploads/{id}"),
            &format!(
                "Authorization: {}\r\nContent-Type: application/octet-stream\r\nContent-Range: bytes {}-{}/{}\r\n",
                host.owner,
                start,
                start + bytes.len() - 1,
                pack.len()
            ),
            bytes,
        );
        (
            status,
            serde_json::from_slice::<Value>(&body).unwrap_or(Value::Null),
        )
    };
    let half = pack.len() / 2;
    let (status, staged) = chunk(0, &pack[..half]);
    assert_eq!(
        (status, staged["received"].as_u64()),
        (200, Some(half as u64)),
        "{staged}"
    );
    // The same bytes again are accepted; different ones or a gap are not.
    assert_eq!(chunk(0, &pack[..half]).1["received"], half);
    let mut changed = pack[..half].to_vec();
    changed[0] ^= 1;
    let (status, error) = chunk(0, &changed);
    assert_eq!((status, code(&error)), (409, "upload_offset_conflict"));
    let (status, error) = chunk(half + 1, &pack[half + 1..]);
    assert_eq!((status, code(&error)), (409, "upload_offset_conflict"));
    // Another device's view of it does not exist.
    assert_eq!(
        host.call(
            "GET",
            &format!("/v1/host/uploads/{id}"),
            Value::Null,
            &host.stranger
        )
        .0,
        403
    );
    let (status, resumed) = host.call(
        "GET",
        &format!("/v1/host/uploads/{id}"),
        Value::Null,
        &host.owner,
    );
    assert_eq!(
        (status, resumed["received"].as_u64()),
        (200, Some(half as u64))
    );
    let (status, done) = chunk(half, &pack[half..]);
    assert_eq!(status, 200, "{done}");
    assert_eq!(
        (done["complete"].as_bool(), done["sha256"].as_str()),
        (Some(true), Some(sha.as_str()))
    );
    // A resent final chunk changes nothing.
    assert_eq!(chunk(half, &pack[half..]).1["complete"], true);
    let (status, finished) = host.call(
        "GET",
        &format!("/v1/host/uploads/{id}"),
        Value::Null,
        &host.owner,
    );
    assert_eq!(
        (status, finished["sha256"].as_str()),
        (200, Some(sha.as_str()))
    );

    // The finished upload becomes a server.
    let (status, started) = host.call(
        "POST",
        "/v1/servers",
        json!({"source":"upload","name":"From upload","uploadId":id,"gamePort":free_port(),"memoryMiB":1024}),
        &with(&host.owner, &[("Idempotency-Key", "upload-v1-key-0001")]),
    );
    assert_eq!(status, 202, "{started}");
    let reviewed = host.op_wait(started["operationId"].as_str().unwrap(), |o| {
        o["state"] != "planning"
    });
    assert_eq!(reviewed["state"], "review", "{reviewed}");
    assert_eq!(
        reviewed["review"]["summary"]["pack"]["name"],
        "Uploaded Pack"
    );

    // A digest that does not match drops the upload.
    let (_, wrong) = begin(
        &host.owner,
        json!({"purpose":"serverCreate","size":4,"sha256":"0".repeat(64)}),
    );
    let wrong_id = wrong["uploadId"].as_str().unwrap();
    let mut wire = host.wire();
    let (status, body, _) = wire.raw(
        "PUT",
        &format!("/v1/host/uploads/{wrong_id}"),
        &format!(
            "Authorization: {}\r\nContent-Range: bytes 0-3/4\r\n",
            host.owner
        ),
        b"abcd",
    );
    assert_eq!(status, 409, "{}", String::from_utf8_lossy(&body));
    assert_eq!(
        host.call(
            "GET",
            &format!("/v1/host/uploads/{wrong_id}"),
            Value::Null,
            &host.owner
        )
        .0,
        404
    );
    // Discarding: unfinished or finished, then gone.
    let (_, other) = begin(&host.owner, json!({"purpose":"serverCreate","size":4}));
    let other = other["uploadId"].as_str().unwrap().to_owned();
    for upload in [&other, &id] {
        let path = format!("/v1/host/uploads/{upload}");
        assert_eq!(host.call("DELETE", &path, Value::Null, &host.owner).0, 204);
        assert_eq!(host.call("GET", &path, Value::Null, &host.owner).0, 404);
    }
    // A chunk without a range, or over the chunk size, is refused.
    let (status, body, _) = host.wire().raw(
        "PUT",
        &format!("/v1/host/uploads/{other}"),
        &format!("Authorization: {}\r\n", host.owner),
        b"abcd",
    );
    assert_eq!(status, 400, "{}", String::from_utf8_lossy(&body));
}

#[test]
fn v1_import_picker_is_bounded_and_imports_as_an_operation() {
    let host = Host::new(fake_env());
    fake_vanilla(&host);
    for n in 0..vesta_control::machine::imports::browse::PAGE_SIZE + 1 {
        std::fs::create_dir_all(host.temp.path().join(format!("imports/many/d{n:03}"))).unwrap();
    }
    let (_, info) = host.call("GET", "/v1/host", Value::Null, &host.owner);
    let capabilities = info["capabilities"].as_array().unwrap();
    assert!(capabilities.contains(&json!("server-create-v1")));
    // No create installer here: no catalogue.
    assert!(!capabilities.contains(&json!("catalogue-v1")));
    let (status, roots) = host.call("GET", "/v1/host/folders", Value::Null, &host.owner);
    assert_eq!(status, 200, "{roots}");
    assert!(
        roots["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["rootId"] == "r1")
    );
    assert_eq!(
        host.call("GET", "/v1/host/folders", Value::Null, &host.stranger)
            .0,
        403
    );
    let (status, listed) = host.call("GET", "/v1/host/folders?root=r1", Value::Null, &host.owner);
    assert_eq!(status, 200, "{listed}");
    let vanilla = listed["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["name"] == "vanilla")
        .unwrap()
        .clone();
    assert_eq!(vanilla["looksLikeServer"], true);
    // Pages of a bounded size, with an opaque cursor for the folder.
    let (_, many) = host.call(
        "GET",
        "/v1/host/folders?root=r1&path=many",
        Value::Null,
        &host.owner,
    );
    assert_eq!(
        many["items"].as_array().unwrap().len(),
        vesta_control::machine::imports::browse::PAGE_SIZE
    );
    let next = many["next"].as_str().unwrap().to_owned();
    let (status, rest) = host.call(
        "GET",
        &format!(
            "/v1/host/folders?folderToken={}&cursor={}",
            many["folderToken"].as_str().unwrap(),
            url::form_urlencoded::byte_serialize(next.as_bytes()).collect::<String>()
        ),
        Value::Null,
        &host.owner,
    );
    assert_eq!(
        (status, rest["items"].as_array().unwrap().len()),
        (200, 1),
        "{rest}"
    );
    assert!(rest["next"].is_null());
    // A typed absolute path; refusals keep their reasons.
    let absolute = vanilla["path"].as_str().unwrap();
    let typed = format!(
        "/v1/host/folders?path={}",
        url::form_urlencoded::byte_serialize(absolute.as_bytes()).collect::<String>()
    );
    let (status, checked) = host.call("GET", &typed, Value::Null, &host.owner);
    assert_eq!(
        (status, checked["status"].as_str()),
        (200, Some("ok")),
        "{checked}"
    );
    let missing = host.temp.path().join("imports/nowhere");
    let (status, gone) = host.call(
        "GET",
        &format!(
            "/v1/host/folders?path={}",
            url::form_urlencoded::byte_serialize(missing.display().to_string().as_bytes())
                .collect::<String>()
        ),
        Value::Null,
        &host.owner,
    );
    assert_eq!(
        (status, gone["status"].as_str()),
        (200, Some("not_found")),
        "{gone}"
    );
    for (path, expected) in [
        (
            "/v1/host/folders?path=relative%2Fpath",
            "folder_path_invalid",
        ),
        (
            "/v1/host/folders?root=r1&cursor=%2A%2A",
            "folder_cursor_invalid",
        ),
        ("/v1/host/folders?root=r1&root=r1", "invalid_request"),
        ("/v1/host/folders?other=1", "invalid_request"),
        ("/v1/host/folders?root=r1&path=..", "folder_path_invalid"),
        ("/v1/host/resources?gamePort=x", "invalid_request"),
    ] {
        let (status, error) = host.call("GET", path, Value::Null, &host.owner);
        assert_eq!((status, code(&error)), (400, expected), "{path} {error}");
    }
    let (status, unknown) = host.call(
        "GET",
        "/v1/host/folders?root=nope",
        Value::Null,
        &host.owner,
    );
    assert_eq!((status, code(&unknown)), (404, "import_root_unknown"));
    let (status, candidates) = host.call(
        "GET",
        "/v1/host/folders/candidates",
        Value::Null,
        &host.owner,
    );
    assert_eq!(
        (status, candidates["next"].is_null()),
        (200, true),
        "{candidates}"
    );
    let (status, inspected) = host.call(
        "GET",
        &format!(
            "/v1/host/folders/inspection?folderToken={}",
            vanilla["folderToken"].as_str().unwrap()
        ),
        Value::Null,
        &host.owner,
    );
    assert_eq!(status, 200, "{inspected}");
    let (status, resources) = host.call(
        "GET",
        "/v1/host/resources?memoryMiB=1024",
        Value::Null,
        &host.owner,
    );
    assert_eq!(status, 200, "{resources}");

    // The import: owners only, by path, one operation.
    let body = json!({"source":"import","name":"Imported","path":absolute,
        "gamePort":free_port(),"memoryMiB":1024});
    let (status, _) = host.call(
        "POST",
        "/v1/servers",
        body.clone(),
        &with(&host.stranger, &[("Idempotency-Key", "import-v1-key-0001")]),
    );
    assert_eq!(status, 403);
    let (status, started) = host.call(
        "POST",
        "/v1/servers",
        body,
        &with(&host.owner, &[("Idempotency-Key", "import-v1-key-0001")]),
    );
    assert_eq!(status, 202, "{started}");
    let op = started["operationId"].as_str().unwrap().to_owned();
    assert!(
        op.starts_with("import-") && started["kind"] == "server.import",
        "{started}"
    );
    let reviewed = host.op_wait(&op, |o| o["state"] != "planning");
    assert_eq!(reviewed["state"], "review", "{reviewed}");
    let review = &reviewed["review"];
    let digest = format!("\"{}\"", review["digest"].as_str().unwrap());
    // `eulaAccepted` only records consent for this fake inert server. It never
    // launches Minecraft, so nothing is actually agreed to.
    let (status, applied) = host.call(
        "POST",
        &format!("/v1/host/operations/{op}/apply"),
        json!({"acknowledgedWarnings":review["warnings"],"eulaAccepted":true,"sourceStoppedConfirmed":true}),
        &with(&host.owner, &[("Idempotency-Key", "import-apply-0001"), ("If-Match", &digest)]),
    );
    assert_eq!(status, 202, "{applied}");
    let done = host.op_wait(&op, |o| o["state"] != "applying");
    assert_eq!(done["state"], "ready", "{done}");
    assert!(done["serverId"].is_string());
}

#[test]
fn v1_catalogue_reads_are_conditional_and_need_create() {
    let host = create_host(Arc::new(FakeInstaller::default()));
    let (status, minecraft, headers) = host.raw_json(
        "GET",
        "/v1/catalogue/minecraft",
        &format!("Authorization: {}\r\n", host.owner),
        b"",
    );
    assert_eq!(status, 200, "{minecraft}");
    assert!(
        minecraft["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["id"] == "26.1")
    );
    assert!(minecraft["next"].is_null());
    let etag = headers.get("etag").unwrap().to_str().unwrap().to_owned();
    assert!(etag.starts_with('"'), "{etag}");
    let (status, _, _) = host.raw_json(
        "GET",
        "/v1/catalogue/minecraft",
        &format!("Authorization: {}\r\nIf-None-Match: {etag}\r\n", host.owner),
        b"",
    );
    assert_eq!(status, 304);
    let (status, software) = host.call(
        "GET",
        "/v1/catalogue/software?minecraftVersion=26.1",
        Value::Null,
        &host.owner,
    );
    assert_eq!(status, 200, "{software}");
    assert_eq!(software["minecraftVersion"], "26.1");
    assert!(
        software["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|k| k["kind"] == "vanilla")
    );
    for path in [
        "/v1/catalogue/software",
        "/v1/catalogue/software?x=1",
        "/v1/catalogue/minecraft?x=1",
    ] {
        assert_eq!(
            host.call("GET", path, Value::Null, &host.owner).0,
            400,
            "{path}"
        );
    }
    let (status, defaults) = host.call("GET", "/v1/catalogue/defaults", Value::Null, &host.owner);
    assert_eq!(status, 200, "{defaults}");
    assert!(defaults["gamePort"].is_u64(), "{defaults}");
    let (status, sources) = host.call(
        "GET",
        "/v1/catalogue/restore-sources",
        Value::Null,
        &host.owner,
    );
    assert_eq!(
        (status, sources["items"].is_array()),
        (200, true),
        "{sources}"
    );
    for path in [
        "/v1/catalogue/minecraft",
        "/v1/catalogue/defaults",
        "/v1/catalogue/restore-sources",
    ] {
        let (status, error) = host.call("GET", path, Value::Null, &host.stranger);
        assert_eq!((status, code(&error)), (403, "forbidden"), "{path}");
    }
    assert_eq!(
        host.call("POST", "/v1/catalogue/minecraft", json!({}), &host.owner)
            .0,
        405
    );
}

#[test]
fn v1_host_people_and_roles_take_the_revision_and_keep_permissions() {
    let host = create_host(Arc::new(FakeInstaller::default()));
    let (status, people, headers) = host.raw_json(
        "GET",
        "/v1/host/people",
        &format!("Authorization: {}\r\n", host.owner),
        b"",
    );
    assert_eq!(status, 200, "{people}");
    assert!(headers.get("etag").is_some());
    let revision = people["revision"].as_str().unwrap().to_owned();
    assert!(
        people["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["role"] == "primary_owner")
    );
    // Without Host access, refused.
    let (status, error) = host.call("GET", "/v1/host/people", Value::Null, &host.stranger);
    assert_eq!(
        (status, code(&error)),
        (403, "management_forbidden"),
        "{error}"
    );
    let stranger = host.stranger_account();
    let grants = format!("/v1/host/people/{stranger}/capabilities");
    let grant = json!({"capabilities":["host.view","host.presets.manage"]});
    let (status, error) = host.call("PUT", &grants, grant.clone(), &host.owner);
    assert_eq!((status, code(&error)), (428, "precondition_required"));
    let (status, error) = host.call(
        "PUT",
        &grants,
        grant.clone(),
        &with(&host.owner, &[("If-Match", "\"1\"")]),
    );
    assert_eq!(
        (status, code(&error)),
        (412, "precondition_failed"),
        "{error}"
    );
    assert_eq!(error["currentRevision"], revision);
    let (status, granted) = host.call(
        "PUT",
        &grants,
        grant,
        &with(&host.owner, &[("If-Match", &format!("\"{revision}\""))]),
    );
    assert_eq!(status, 200, "{granted}");
    assert_eq!(
        granted["person"]["capabilities"],
        json!(["host.view", "host.presets.manage"])
    );
    let revision = granted["revision"].as_str().unwrap().to_owned();
    // Now the stranger reads roles and the catalogue, but not people.
    let (status, roles) = host.call("GET", "/v1/host/roles", Value::Null, &host.stranger);
    assert_eq!(status, 200, "{roles}");
    assert_eq!(
        (
            roles["items"].as_array().map(Vec::len),
            roles["revision"].as_str()
        ),
        (Some(0), Some(revision.as_str()))
    );
    let (status, catalogue) = host.call(
        "GET",
        "/v1/host/roles/capabilities",
        Value::Null,
        &host.stranger,
    );
    assert_eq!((status, catalogue["items"].is_array()), (200, true));
    assert_eq!(
        host.call("GET", "/v1/host/people", Value::Null, &host.stranger)
            .0,
        403
    );
    let (status, memberships) = host.call(
        "GET",
        &format!("/v1/host/people/{stranger}/memberships"),
        Value::Null,
        &host.owner,
    );
    assert_eq!(
        (status, memberships["items"].as_array().map(Vec::len)),
        (200, Some(0)),
        "{memberships}"
    );
    for (method, path, body) in [
        (
            "PUT",
            "/v1/host/people/not-a-uuid/capabilities".to_owned(),
            json!({"capabilities":[]}),
        ),
        (
            "PATCH",
            format!("/v1/host/roles/{}", Uuid::new_v4()),
            json!({}),
        ),
        ("POST", "/v1/host/roles".into(), json!({"serverId":"x"})),
    ] {
        let (status, _) = host.call(
            method,
            &path,
            body,
            &with(&host.owner, &[("If-Match", &format!("\"{revision}\""))]),
        );
        assert!(matches!(status, 400 | 404), "{method} {path} {status}");
    }
    let (status, missing) = host.call(
        "DELETE",
        &format!("/v1/host/roles/{}", Uuid::new_v4()),
        Value::Null,
        &with(&host.owner, &[("If-Match", &format!("\"{revision}\""))]),
    );
    assert_eq!(status, 404, "{missing}");
    assert_eq!(
        host.call("PUT", "/v1/host/roles", json!({}), &host.owner).0,
        405
    );

    // The capability change and the refused delete are in the Host audit.
    let (status, audit) = host.call("GET", "/v1/host/audit", Value::Null, &host.owner);
    assert_eq!(status, 200, "{audit}");
    let actions: Vec<_> = audit["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| {
            (
                i["source"].as_str().unwrap().to_owned(),
                i["action"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert!(
        actions.contains(&("call".into(), "host.person.capabilities".into())),
        "{actions:?}"
    );
    assert!(
        actions.contains(&("change".into(), "host_capability_change".into())),
        "{actions:?}"
    );
    assert!(
        actions.contains(&("call".into(), "host.role.delete".into())),
        "{actions:?}"
    );
}

#[test]
fn v1_host_audit_pages_newest_first_and_is_owner_only() {
    let host = create_host(Arc::new(FakeInstaller::default()));
    let stranger = host.stranger_account();
    // Three refused capability changes: each call is recorded before it runs.
    for _ in 0..3 {
        host.call(
            "PUT",
            &format!("/v1/host/people/{stranger}/capabilities"),
            json!({"capabilities":[]}),
            &host.owner,
        );
    }
    let (status, all) = host.call("GET", "/v1/host/audit?limit=100", Value::Null, &host.owner);
    assert_eq!(status, 200, "{all}");
    let all = all["items"].as_array().unwrap().clone();
    assert!(all.len() >= 4, "{all:?}");
    let refused: Vec<_> = all
        .iter()
        .filter(|i| i["action"] == "host.person.capabilities")
        .collect();
    assert_eq!(refused.len(), 3);
    assert!(
        refused
            .iter()
            .all(|i| i["status"] == 428 && i["deviceId"].is_string())
    );
    let mut paged = Vec::new();
    let mut path = "/v1/host/audit?limit=2".to_owned();
    loop {
        let (status, page) = host.call("GET", &path, Value::Null, &host.owner);
        assert_eq!(status, 200, "{page}");
        paged.extend(page["items"].as_array().unwrap().iter().cloned());
        match page["next"].as_str() {
            Some(next) => path = format!("/v1/host/audit?limit=2&cursor={next}"),
            None => break,
        }
    }
    let ids = |items: &[Value]| items.iter().map(|i| i["id"].clone()).collect::<Vec<_>>();
    assert_eq!(ids(&paged), ids(&all));
    for path in [
        "/v1/host/audit?cursor=nope",
        "/v1/host/audit?cursor=1.x.2",
        "/v1/host/audit?limit=0",
        "/v1/host/audit?limit=101",
        "/v1/host/audit?other=1",
    ] {
        let (status, error) = host.call("GET", path, Value::Null, &host.owner);
        assert_eq!((status, code(&error)), (400, "invalid_request"), "{path}");
    }
    let (status, error) = host.call("GET", "/v1/host/audit", Value::Null, &host.stranger);
    assert_eq!((status, code(&error)), (403, "forbidden"), "{error}");
}

#[test]
fn v1_unchanged_host_paths_answer_problem_details_with_the_same_bodies() {
    let host = create_host(Arc::new(FakeInstaller::default()));
    let revoke = format!("/v1/host/devices/{}", Uuid::new_v4());
    for (method, path) in [
        ("GET", "/v1/host/owners"),
        ("GET", "/v1/host/devices"),
        ("DELETE", revoke.as_str()),
        ("POST", "/v1/host/link-codes"),
        ("POST", "/v1/host/ownership/challenge"),
    ] {
        let (status, error, headers) = host.raw_json(
            method,
            path,
            &format!("Authorization: {}\r\n", host.stranger),
            b"",
        );
        assert_eq!(
            (status, code(&error)),
            (403, "forbidden"),
            "{method} {path} {error}"
        );
        assert_eq!(
            headers.get("content-type").unwrap(),
            "application/problem+json",
            "{method} {path}"
        );
        assert_eq!(error["status"], 403);
    }
    // Success bodies keep their shape.
    let (status, owners) = host.call("GET", "/v1/host/owners", Value::Null, &host.owner);
    assert_eq!(
        (status, owners["owners"].is_array()),
        (200, true),
        "{owners}"
    );
    let (status, devices) = host.call("GET", "/v1/host/devices", Value::Null, &host.owner);
    assert_eq!(
        (status, devices["devices"].is_array()),
        (200, true),
        "{devices}"
    );
}

#[test]
fn v1_link_errors_are_problem_details_with_a_minimal_shape_for_anonymous_callers() {
    let host = create_host(Arc::new(FakeInstaller::default()));
    let path = format!("/v1/host/links/{}", Uuid::new_v4());
    // A caller holding only a PAKE capability: a code and a generic title.
    let (status, error, headers) = host.raw_json(
        "GET",
        &path,
        "Authorization: Pake not-a-capability\r\n",
        b"",
    );
    assert!(status == 401 || status == 403, "{status} {error}");
    assert_eq!(
        headers.get("content-type").unwrap(),
        "application/problem+json"
    );
    let mut fields: Vec<_> = error.as_object().unwrap().keys().cloned().collect();
    fields.sort();
    assert_eq!(fields, ["code", "title"], "{error}");
    assert_eq!(error["title"], "Request failed");
    // So does a caller with no credentials at all.
    let (status, error, _) = host.raw_json("GET", &path, "", b"");
    assert_eq!(status, 401, "{error}");
    let mut fields: Vec<_> = error.as_object().unwrap().keys().cloned().collect();
    fields.sort();
    assert_eq!(fields, ["code", "title"], "{error}");
    // A signed-in caller gets the full problem for the same route.
    let (status, error, headers) = host.raw_json(
        "GET",
        "/v1/host/links/not-a-uuid",
        &format!("Authorization: {}\r\n", host.owner),
        b"",
    );
    assert_eq!((status, code(&error)), (400, "invalid_request"), "{error}");
    assert_eq!(
        headers.get("content-type").unwrap(),
        "application/problem+json"
    );
    assert_eq!(error["status"], 400);
    assert!(error["type"].is_string() && error["requestId"].is_string());
}
