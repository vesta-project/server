use super::*;

#[test]
fn removed_server_lifecycle_routes_preserve_ids_and_backup_choices() {
    let host = create_host(Arc::new(FakeInstaller::default()));
    let owner = host.state.snapshot().unwrap().primary_account_id.unwrap();
    let root = host.router.imports().unwrap().servers_root();
    let register = |name: &str, port| {
        let id = Uuid::new_v4();
        host.state
            .register_server(
                Actor::Account(owner),
                &ServerEntry {
                    server_id: id,
                    name: name.to_owned(),
                    game_port: port,
                    state: ServerState::Stopped,
                    visibility: Visibility::Private,
                },
                host.state.snapshot().unwrap().revision,
            )
            .unwrap();
        let dir = root.join(id.to_string());
        std::fs::create_dir_all(dir.join("game")).unwrap();
        std::fs::write(
            dir.join("game/server.properties"),
            format!("motd=Hello\nserver-port={port}\n"),
        )
        .unwrap();
        std::fs::create_dir_all(dir.join("backups/repository")).unwrap();
        std::fs::write(dir.join("backups/repository/marker"), b"backup").unwrap();
        id
    };
    let host_path = "/v1/host";
    let (status, initial) = host.call("GET", host_path, Value::Null, &host.owner);
    assert_eq!(status, 200);
    assert_eq!(initial["removedServerRetentionDays"], 7);
    for cap in [
        "removed-servers",
        "server-purge",
        "removed-server-retention",
    ] {
        assert!(
            initial["capabilities"]
                .as_array()
                .unwrap()
                .contains(&json!(cap))
        );
    }
    assert_eq!(
        host.call(
            "PATCH",
            host_path,
            json!({"removedServerRetentionDays": 0}),
            &host.owner
        )
        .0,
        400
    );
    assert_eq!(
        host.call(
            "PATCH",
            host_path,
            json!({"removedServerRetentionDays": 3}),
            &host.stranger
        )
        .0,
        403
    );
    let port = free_port();
    let id = register("Survival", port);
    let path = format!("/v1/servers/{id}");
    let removed_path = format!("/v1/removed-servers/{id}");
    let restore_path = format!("{removed_path}/restore");
    let list = "/v1/removed-servers";
    let (status, removed, _) = v1(&host, "DELETE", &path, &host.owner, "", b"");
    assert_eq!(status, 200, "{removed}");
    let (status, settings) = host.call(
        "PATCH",
        host_path,
        json!({"removedServerRetentionDays": 3}),
        &host.owner,
    );
    assert_eq!(status, 200, "{settings}");
    assert_eq!(settings["removedServerRetentionDays"], 3);
    assert_eq!(host.call("GET", list, Value::Null, &host.stranger).0, 403);
    let (status, page) = host.call("GET", list, Value::Null, &host.owner);
    assert_eq!(status, 200, "{page}");
    let row = &page["items"][0];
    assert_eq!(row["removalId"], json!(id));
    assert_eq!(row["purgeAfter"], removed["purgeAfter"]);
    assert_eq!(row["state"], "restorable");
    assert!(page["next"].is_null());

    register("Survival", port);
    register("Survival (restored)", free_port());
    let keyed = |method, path: &str, key: Uuid, auth: &str, body: Value| {
        let headers = format!("Content-Type: application/json\r\nIdempotency-Key: {key}\r\n");
        let (status, value, _) = v1(
            &host,
            method,
            path,
            auth,
            &headers,
            &serde_json::to_vec(&body).unwrap(),
        );
        (status, value)
    };
    let restore = Uuid::new_v4();
    assert_eq!(
        keyed("POST", &restore_path, restore, &host.stranger, json!({})).0,
        403
    );
    let (status, blocked) = keyed(
        "POST",
        &restore_path,
        Uuid::new_v4(),
        &host.owner,
        json!({"gamePort":port}),
    );
    assert_eq!(status, 409, "{blocked}");
    assert_eq!(blocked["code"], "game_port_in_use");
    let (status, restored) = keyed("POST", &restore_path, restore, &host.owner, json!({}));
    assert_eq!(status, 200, "{restored}");
    assert_eq!(restored["serverId"], json!(id));
    assert_eq!(restored["removalId"], json!(id));
    assert_eq!(restored["name"], "Survival (restored 2)");
    assert_ne!(restored["gamePort"], port);
    let dir = root.join(id.to_string());
    assert!(
        std::fs::read_to_string(dir.join("game/server.properties"))
            .unwrap()
            .ends_with(&format!("server-port={}\n", restored["gamePort"]))
    );
    assert_eq!(
        keyed("POST", &restore_path, restore, &host.owner, json!({})),
        (200, restored)
    );
    assert_eq!(
        keyed(
            "POST",
            &restore_path,
            restore,
            &host.owner,
            json!({"name":"New"})
        )
        .0,
        409
    );

    // Removed again, then purged with the backups kept (the default).
    let (status, second, _) = v1(&host, "DELETE", &path, &host.owner, "", b"");
    assert_eq!(status, 200, "{second}");
    let matching = |removal: &Value| {
        format!(
            "If-Match: \"{}\"\r\n",
            removal["revision"].as_str().unwrap()
        )
    };
    let (status, accepted, _) = v1(
        &host,
        "DELETE",
        &removed_path,
        &host.owner,
        &matching(&second),
        b"",
    );
    assert_eq!(status, 202, "{accepted}");
    assert_eq!(accepted["keepBackups"], true);
    let retained = root.with_file_name("retained-backups");
    let wait_for_empty_list = || {
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        loop {
            let (_, page) = host.call("GET", list, Value::Null, &host.owner);
            if page["items"] == json!([]) {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "{page}");
            std::thread::sleep(Duration::from_millis(400));
        }
    };
    wait_for_empty_list();
    assert!(retained.join(id.to_string()).join("marker").is_file());

    // `keepBackups=false` discards the backups with the server.
    let discard = register("Discard", free_port());
    let (status, removal, _) = v1(
        &host,
        "DELETE",
        &format!("/v1/servers/{discard}"),
        &host.owner,
        "",
        b"",
    );
    assert_eq!(status, 200, "{removal}");
    let purge_path = format!("/v1/removed-servers/{discard}");
    let (status, receipt, _) = v1(
        &host,
        "DELETE",
        &format!("{purge_path}?keepBackups=false"),
        &host.owner,
        &matching(&removal),
        b"",
    );
    assert_eq!(status, 202, "{receipt}");
    assert_eq!(receipt["keepBackups"], false);
    wait_for_empty_list();
    assert!(retained.join(id.to_string()).join("marker").is_file());
    assert!(!retained.join(discard.to_string()).exists());
    let (status, gone, _) = v1(
        &host,
        "POST",
        &format!("{purge_path}/restore"),
        &host.owner,
        &format!("Idempotency-Key: {}\r\n", Uuid::new_v4()),
        b"",
    );
    assert_eq!(status, 410, "{gone}");
    assert_eq!(gone["code"], "removal_gone");
    assert_eq!(
        host.state.server(id).unwrap().unwrap().state,
        ServerState::Deleted
    );
}

#[test]
fn destructive_calls_record_account_device_target_and_outcome() {
    let host = create_host(Arc::new(FakeInstaller::default()));
    let owner = host.state.snapshot().unwrap().primary_account_id.unwrap();
    let stranger = host.state.device(host.devices.1).unwrap().unwrap();
    let id = Uuid::new_v4();
    host.state
        .register_server(
            Actor::Account(owner),
            &ServerEntry {
                server_id: id,
                name: "Survival".to_owned(),
                game_port: free_port(),
                state: ServerState::Stopped,
                visibility: Visibility::Private,
            },
            host.state.snapshot().unwrap().revision,
        )
        .unwrap();
    std::fs::create_dir_all(
        host.router
            .imports()
            .unwrap()
            .servers_root()
            .join(id.to_string())
            .join("game"),
    )
    .unwrap();
    let path = format!("/v1/servers/{id}");
    assert_eq!(v1(&host, "DELETE", &path, &host.stranger, "", b"").0, 403);
    let (status, removed, _) = v1(&host, "DELETE", &path, &host.owner, "", b"");
    assert_eq!(status, 200, "{removed}");

    let calls = host.state.destructive_calls(10).unwrap();
    assert_eq!(calls.len(), 2);
    let (allowed, refused) = (&calls[0], &calls[1]);
    assert_eq!(
        (
            refused.action.as_str(),
            refused.account_id,
            refused.device_id
        ),
        ("server.remove", stranger.account_id, host.devices.1)
    );
    assert_eq!(refused.status, Some(403));
    assert_eq!(
        (
            allowed.action.as_str(),
            allowed.account_id,
            allowed.device_id
        ),
        ("server.remove", owner, host.devices.0)
    );
    assert_eq!(allowed.target, path);
    assert_eq!(allowed.status, Some(200));
    assert!(allowed.at_ms > 0 && allowed.at_ms >= refused.at_ms);
}

#[test]
fn req_host_management_wire_grants_memberships_and_disables_one_server() {
    let host = create_host(Arc::new(FakeInstaller::default()));
    let owner = host.state.snapshot().unwrap().primary_account_id.unwrap();
    let target = host
        .state
        .device(host.devices.1)
        .unwrap()
        .unwrap()
        .account_id;
    let version = || host.state.snapshot().unwrap().revision.to_string();
    let actor = Actor::Account(owner);
    let server = Uuid::new_v4();
    host.state
        .register_server(
            actor,
            &ServerEntry {
                server_id: server,
                name: "Test server".into(),
                game_port: free_port(),
                state: ServerState::Stopped,
                visibility: Visibility::Private,
            },
            host.state.snapshot().unwrap().revision,
        )
        .unwrap();
    assert_eq!(
        host.call("GET", "/v1/host", Value::Null, &host.stranger).0,
        403
    );
    let owner_if_match = || format!("{}\r\nIf-Match: \"{}\"", host.owner, version());
    let (status, grants) = host.call(
        "PUT",
        &format!("/v1/host/people/{target}/capabilities"),
        json!({"capabilities":["host.settings.edit"]}),
        &owner_if_match(),
    );
    assert_eq!(status, 200, "{grants}");
    let (status, settings) = host.call(
        "PATCH",
        "/v1/host",
        json!({"name":"Updated"}),
        &host.stranger,
    );
    assert_eq!(status, 200, "{settings}");
    let (_, info) = host.call("GET", "/v1/host", Value::Null, &host.stranger);
    assert_eq!(
        info["hostCapabilities"],
        json!(["host.view", "host.settings.edit"])
    );
    let (_, catalog) = host.call(
        "GET",
        "/v1/host/roles/capabilities",
        Value::Null,
        &host.stranger,
    );
    let caps = catalog["items"].as_array().unwrap();
    for (id, layer) in [("devices.revoke", "host"), ("lifecycle.enable", "server")] {
        assert!(
            caps.iter()
                .any(|value| value["id"] == id && value["layer"] == layer)
        );
    }
    let path = format!("/v1/host/people/{target}/memberships/{server}");
    assert_eq!(host.call("PUT", &path, json!({}), &owner_if_match()).0, 400);
    let (status, _) = host.call("PUT", &path, json!({"roleId":"viewer"}), &owner_if_match());
    assert_eq!(status, 200);
    let path = format!("/v1/servers/{server}/manage/enabled");
    let patch = || json!({"expected_version":version(),"enabled":false});
    assert_eq!(host.call("PATCH", &path, patch(), &host.stranger).0, 403);
    let (status, reply) = host.call("PATCH", &path, patch(), &host.owner);
    assert_eq!(status, 200, "{reply}");
    let (_, cards) = host.call("GET", "/v1/servers", Value::Null, &host.stranger);
    assert_eq!(cards["items"][0]["state"], "disabled");
    assert_eq!(cards["items"][0]["enabled"], false);
    let (status, view) = host.call("GET", &path, Value::Null, &host.stranger);
    assert_eq!(status, 200, "{view}");
    assert_eq!(view["data"]["can_manage"], false);
    let (status, reply) = host.call(
        "GET",
        &format!("/v1/servers/{server}/appearance"),
        Value::Null,
        &host.stranger,
    );
    assert_eq!(status, 409);
    assert_eq!(reply["code"], "server_disabled");
}

#[test]
fn asterisk_form_requests_are_refused_without_dropping_the_connection() {
    let host = create_host(Arc::new(FakeInstaller::default()));
    let (status, _, _) = host.wire().raw("OPTIONS", "*", "", b"");
    assert_eq!(status, 400);
}

/// A v1 call with complete extra header lines; returns status, JSON and headers.
fn v1(
    host: &Host,
    method: &str,
    path: &str,
    auth: &str,
    extra: &str,
    body: &[u8],
) -> (u16, Value, http::HeaderMap) {
    let mut wire = host.wire();
    let (status, bytes, _) = wire.raw(
        method,
        path,
        &format!("Authorization: {auth}\r\n{extra}"),
        body,
    );
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        wire.3.clone(),
    )
}

fn register_removable(host: &Host, name: &str) -> Uuid {
    let owner = host.state.snapshot().unwrap().primary_account_id.unwrap();
    let id = Uuid::new_v4();
    host.state
        .register_server(
            Actor::Account(owner),
            &ServerEntry {
                server_id: id,
                name: name.to_owned(),
                game_port: free_port(),
                state: ServerState::Stopped,
                visibility: Visibility::Private,
            },
            host.state.snapshot().unwrap().revision,
        )
        .unwrap();
    let dir = host
        .router
        .imports()
        .unwrap()
        .servers_root()
        .join(id.to_string());
    std::fs::create_dir_all(dir.join("game")).unwrap();
    std::fs::write(dir.join("game/marker"), b"world").unwrap();
    id
}

fn grant(host: &Host, capabilities: &[&str]) {
    let target = host
        .state
        .device(host.devices.1)
        .unwrap()
        .unwrap()
        .account_id;
    let (status, reply) = host.call(
        "PUT",
        &format!("/v1/host/people/{target}/capabilities"),
        json!({"capabilities":capabilities}),
        &format!(
            "{}\r\nIf-Match: \"{}\"",
            host.owner,
            host.state.snapshot().unwrap().revision
        ),
    );
    assert_eq!(status, 200, "{reply}");
}

#[test]
fn v1_remove_is_soft_and_restore_is_its_undo() {
    let host = create_host(Arc::new(FakeInstaller::default()));
    let (_, info) = host.call("GET", "/v1/host", Value::Null, &host.owner);
    for cap in ["removed-servers-v1", "storage-cleanup-v1"] {
        assert!(
            info["capabilities"]
                .as_array()
                .unwrap()
                .contains(&json!(cap))
        );
    }
    assert!(
        info["hostCapabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("host.servers.purge"))
    );
    let id = register_removable(&host, "Survival");
    let path = format!("/v1/servers/{id}");

    // No body: no typed name, no `permanently`.
    let json = "Content-Type: application/json\r\n";
    let body = br#"{"confirmName":"Survival","permanently":true}"#;
    let (status, reply, _) = v1(&host, "DELETE", &path, &host.owner, json, body);
    assert_eq!(status, 400, "{reply}");
    assert_eq!(v1(&host, "DELETE", &path, &host.stranger, "", b"").0, 403);
    let (status, removal, _) = v1(&host, "DELETE", &path, &host.owner, "", b"");
    assert_eq!(status, 200, "{removal}");
    assert_eq!(removal["removalId"], json!(id));
    assert_eq!(removal["serverId"], json!(id));
    let revision = removal["revision"].as_str().unwrap().to_owned();
    assert!(removal["purgeAfter"].is_string() && removal["removedAt"].is_string());
    assert_eq!(
        host.state.server(id).unwrap().unwrap().state,
        ServerState::Deleted
    );
    // Audited like the old route, under the new path.
    let calls = host.state.destructive_calls(10).unwrap();
    assert_eq!(
        (
            calls[0].action.as_str(),
            calls[0].target.as_str(),
            calls[0].status
        ),
        ("server.remove", path.as_str(), Some(200))
    );
    // Gone from the servers: a second remove is a problem, not a crash.
    let (status, problem, headers) = v1(&host, "DELETE", &path, &host.owner, "", b"");
    assert_eq!(status, 404, "{problem}");
    assert_eq!(problem["code"], "server_not_found");
    assert_eq!(headers["content-type"], "application/problem+json");
    let (status, _, headers) = v1(&host, "PUT", &path, &host.owner, "", b"");
    assert_eq!(status, 405);
    assert_eq!(headers["allow"], "GET, PATCH, DELETE");

    // The list carries the removal and its validator.
    assert_eq!(
        v1(&host, "GET", "/v1/removed-servers", &host.stranger, "", b"").0,
        403
    );
    let (status, page, _) = v1(&host, "GET", "/v1/removed-servers", &host.owner, "", b"");
    assert_eq!(status, 200, "{page}");
    let item = &page["items"][0];
    assert_eq!(item["removalId"], json!(id));
    assert_eq!(item["revision"], json!(revision));
    assert_eq!(item["purgeAfter"], removal["purgeAfter"]);
    assert_eq!(item["state"], "restorable");
    assert!(item.get("restoreUntil").is_none());
    assert!(page["next"].is_null());
    let (status, _, headers) = v1(&host, "POST", "/v1/removed-servers", &host.owner, "", b"");
    assert_eq!(
        (status, &headers["allow"]),
        (405, &http::HeaderValue::from_static("GET"))
    );

    // Undo: needs a key, refuses a stale removal, then restores.
    let restore = format!("/v1/removed-servers/{id}/restore");
    let (status, problem, _) = v1(&host, "POST", &restore, &host.owner, "", b"");
    assert_eq!(
        (status, &problem["code"]),
        (400, &json!("idempotency_key_required"))
    );
    let key = format!("Idempotency-Key: {}\r\n", Uuid::new_v4());
    let stale = format!("{key}If-Match: \"{}\"\r\n", "0".repeat(32));
    let (status, problem, _) = v1(&host, "POST", &restore, &host.owner, &stale, b"");
    assert_eq!(
        (status, &problem["code"]),
        (412, &json!("precondition_failed"))
    );
    assert_eq!(
        v1(&host, "POST", &restore, &host.stranger, &key, b"").0,
        403
    );
    let current = format!("{key}If-Match: \"{revision}\"\r\n");
    let (status, restored, _) = v1(&host, "POST", &restore, &host.owner, &current, b"");
    assert_eq!(status, 200, "{restored}");
    assert_eq!(restored["removalId"], json!(id));
    assert_eq!(restored["name"], "Survival");
    assert_ne!(
        host.state.server(id).unwrap().unwrap().state,
        ServerState::Deleted
    );
    // The same key repeats the receipt.
    let (status, again, _) = v1(&host, "POST", &restore, &host.owner, &key, b"");
    assert_eq!(
        (status, again["restoredAt"].clone()),
        (200, restored["restoredAt"].clone())
    );

    // Removing again is a new removal with a new validator.
    let (status, second, _) = v1(&host, "DELETE", &path, &host.owner, "", b"");
    assert_eq!(status, 200, "{second}");
    assert_ne!(second["revision"], json!(revision));
}

#[test]
fn v1_purge_needs_the_removal_revision_and_its_own_capability() {
    let host = create_host(Arc::new(FakeInstaller::default()));
    let id = register_removable(&host, "Discard");
    let path = format!("/v1/servers/{id}");
    let (status, first, _) = v1(&host, "DELETE", &path, &host.owner, "", b"");
    assert_eq!(status, 200, "{first}");
    let purge = format!("/v1/removed-servers/{id}");
    let matching = |revision: &Value| format!("If-Match: \"{}\"\r\n", revision.as_str().unwrap());

    // Without If-Match: 428. Audited all the same.
    let (status, problem, _) = v1(&host, "DELETE", &purge, &host.owner, "", b"");
    assert_eq!(
        (status, &problem["code"]),
        (428, &json!("precondition_required"))
    );
    let calls = host.state.destructive_calls(10).unwrap();
    assert_eq!(
        (calls[0].action.as_str(), calls[0].status),
        ("server.purge", Some(428))
    );

    // A purge read before a restore and a new removal cannot reach the new one.
    let restore = format!("/v1/removed-servers/{id}/restore");
    let key = format!("Idempotency-Key: {}\r\n", Uuid::new_v4());
    assert_eq!(v1(&host, "POST", &restore, &host.owner, &key, b"").0, 200);
    let (status, second, _) = v1(&host, "DELETE", &path, &host.owner, "", b"");
    assert_eq!(status, 200, "{second}");
    let (status, problem, _) = v1(
        &host,
        "DELETE",
        &purge,
        &host.owner,
        &matching(&first["revision"]),
        b"",
    );
    assert_eq!(
        (status, &problem["code"]),
        (412, &json!("precondition_failed"))
    );
    let (_, page, _) = v1(&host, "GET", "/v1/removed-servers", &host.owner, "", b"");
    assert_eq!(page["items"][0]["state"], "restorable", "{page}");

    // Someone who may remove servers may not purge them.
    grant(&host, &["host.servers.remove"]);
    assert_eq!(
        v1(&host, "GET", "/v1/removed-servers", &host.stranger, "", b"").0,
        403
    );
    let (status, _, _) = v1(
        &host,
        "DELETE",
        &purge,
        &host.stranger,
        &matching(&second["revision"]),
        b"",
    );
    assert_eq!(status, 403);
    assert_eq!(
        v1(
            &host,
            "DELETE",
            &format!("{purge}?keepBackups=maybe"),
            &host.owner,
            &matching(&second["revision"]),
            b""
        )
        .0,
        400
    );

    // The delegated capability is enough, without being an owner.
    grant(&host, &["host.servers.remove", "host.servers.purge"]);
    let (status, page, _) = v1(&host, "GET", "/v1/removed-servers", &host.stranger, "", b"");
    assert_eq!(status, 200, "{page}");
    assert_eq!(page["items"][0]["revision"], second["revision"]);
    let (status, purging, _) = v1(
        &host,
        "DELETE",
        &purge,
        &host.stranger,
        &matching(&second["revision"]),
        b"",
    );
    assert_eq!(status, 202, "{purging}");
    assert_eq!(purging["removalId"], json!(id));
    assert_eq!(purging["keepBackups"], true);
    let calls = host.state.destructive_calls(10).unwrap();
    assert_eq!(
        (
            calls[0].action.as_str(),
            calls[0].target.as_str(),
            calls[0].status
        ),
        ("server.purge", purge.as_str(), Some(202))
    );
    // A repeat finds it purging, or already gone.
    let (status, again, _) = v1(
        &host,
        "DELETE",
        &purge,
        &host.owner,
        &matching(&second["revision"]),
        b"",
    );
    assert!(
        matches!(
            (status, again["code"].as_str()),
            (409, Some("purging")) | (410, Some("removal_gone"))
        ),
        "{status} {again}"
    );
}

#[test]
fn v1_removed_server_trailing_slashes_stay_inside_the_audit() {
    let host = create_host(Arc::new(FakeInstaller::default()));
    let id = register_removable(&host, "Discard");
    let (status, removal, _) = v1(
        &host,
        "DELETE",
        &format!("/v1/servers/{id}"),
        &host.owner,
        "",
        b"",
    );
    assert_eq!(status, 200, "{removal}");
    let audited = host.state.destructive_calls(10).unwrap().len();
    let tag = format!(
        "If-Match: \"{}\"\r\n",
        removal["revision"].as_str().unwrap()
    );
    // `{id}/` and `{id}/restore/` are not purge rows: nothing is deleted or audited.
    for path in [
        format!("/v1/removed-servers/{id}/"),
        format!("/v1/removed-servers/{id}/restore/"),
    ] {
        let status = v1(&host, "DELETE", &path, &host.owner, &tag, b"").0;
        assert!(matches!(status, 404 | 405), "{path} {status}");
    }
    assert_eq!(host.state.destructive_calls(10).unwrap().len(), audited);
    let (_, page, _) = v1(&host, "GET", "/v1/removed-servers", &host.owner, "", b"");
    assert_eq!(page["items"][0]["state"], "restorable", "{page}");
}

#[test]
fn asterisk_form_requests_are_refused_without_dropping_the_connection() {
    let host = create_host(Arc::new(FakeInstaller::default()));
    let (status, _, _) = host.wire().raw("OPTIONS", "*", "", b"");
    assert_eq!(status, 400);
}

#[test]
fn a_trailing_slash_does_not_purge_a_removed_server_outside_the_audit() {
    let host = create_host(Arc::new(FakeInstaller::default()));
    let owner = host.state.snapshot().unwrap().primary_account_id.unwrap();
    let id = Uuid::new_v4();
    host.state
        .register_server(
            Actor::Account(owner),
            &ServerEntry {
                server_id: id,
                name: "Discard".to_owned(),
                game_port: free_port(),
                state: ServerState::Stopped,
                visibility: Visibility::Private,
            },
            host.state.snapshot().unwrap().revision,
        )
        .unwrap();
    let root = host.router.imports().unwrap().servers_root();
    std::fs::create_dir_all(root.join(id.to_string()).join("game")).unwrap();
    let removal = json!({"confirmName":"Discard","idempotencyKey":Uuid::new_v4()});
    let (status, removed) = host.call(
        "DELETE",
        &format!("/v1/host/servers/{id}"),
        removal,
        &host.owner,
    );
    assert_eq!(status, 200, "{removed}");
    let audited = host.state.destructive_calls(10).unwrap().len();

    let headers = format!(
        "Authorization: {}\r\nContent-Type: application/json\r\nIdempotency-Key: {}\r\n",
        host.owner,
        Uuid::new_v4()
    );
    let body = serde_json::to_vec(&json!({"confirmName":"Discard","keepBackups":false})).unwrap();
    let path = format!("/v1/host/servers/removed/{id}/");
    let (status, _, _) = host.wire().raw("DELETE", &path, &headers, &body);
    assert_eq!(status, 404);
    assert_eq!(host.state.destructive_calls(10).unwrap().len(), audited);
    let (_, page) = host.call("GET", "/v1/host/servers/removed", Value::Null, &host.owner);
    assert_eq!(page["servers"][0]["serverId"], json!(id), "{page}");
}
