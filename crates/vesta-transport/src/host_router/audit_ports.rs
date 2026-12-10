//! Tier-1 item 9: audit projection leak guard on control and GET /audit.
use super::*;
use vesta_control::machine::owners::{Actor, ServerRole};
use vesta_control::worker::ServerSubject;
use vesta_state::audit::{AuditActor, AuditLog, AuditRecord};

fn send(host: &Host, auth: &str, method: &str, path: &str) -> (u16, Value, http::HeaderMap) {
    refusal_send(host, auth, method, path, "", b"")
}

fn owner_subject(host: &Host, server: Uuid) -> ServerSubject {
    let device = host.state.device(host.devices.0).unwrap().unwrap();
    let policy = host.state.worker_policy(server).unwrap();
    let grant = policy
        .grants
        .iter()
        .find(|g| g.device_id == device.device_id)
        .expect("owner grant");
    ServerSubject {
        host_id: policy.host_id,
        server_id: server,
        account_id: device.account_id,
        device_id: device.device_id,
        generation: policy.generation,
        issued_at_ms: host.state.now_ms(),
        expires_at_ms: host.state.now_ms() + 30_000,
        capabilities: grant.capabilities.clone(),
    }
}

fn audit_log(host: &Host, server: Uuid) -> AuditLog {
    let handle = host.router.import_worker(server).unwrap();
    let subject = owner_subject(host, server);
    let policy = host.state.worker_policy(server).unwrap();
    handle.sync_policy(policy).unwrap();
    let network = handle.authorize(subject).unwrap();
    AuditLog::new(network.database().clone()).unwrap()
}

fn assert_audit_keys(item: &Value) {
    let object = item.as_object().unwrap();
    assert_eq!(object.len(), 5, "{item}");
    for key in ["atMs", "action", "outcome", "actor", "target"] {
        assert!(object.contains_key(key), "missing {key} in {item}");
    }
}

/// Control-level projection and GET /v1/servers/{id}/audit withhold untrusted
/// text, keep only safe relative targets, refuse Viewer, and page with `next`.
#[test]
fn v1_audit_withholds_untrusted_fields_and_pages_safely() {
    let host = create_host(Arc::new(FakeInstaller::default()));
    let server = refusal_server(&host, "AuditLeak", ServerRole::Viewer);
    let server_id: Uuid = server.parse().unwrap();
    let path = format!("/v1/servers/{server}/audit");
    let marker = "private-path-and-sensitive-value";
    let audit = audit_log(&host, server_id);
    let device = host.state.device(host.devices.0).unwrap().unwrap();
    let principal = device.account_id.to_string();
    let device_id = device.device_id.to_string();

    audit
        .append_record(
            &AuditRecord::new(
                AuditActor::system(marker.into()).unwrap(),
                marker.into(),
                marker.into(),
                marker.into(),
                None,
                [("detail".into(), Some(marker.into()))],
            )
            .unwrap(),
        )
        .unwrap();

    let (status, page, _) = send(&host, &host.owner, "GET", &format!("{path}?limit=1"));
    assert_eq!(status, 200, "{page}");
    let body = page.to_string();
    assert!(!body.contains(marker), "{page}");
    let item = &page["items"][0];
    assert_eq!(item["action"], "other");
    assert_eq!(item["outcome"], "other");
    assert_audit_keys(item);
    let next = page["next"].as_str().expect("next cursor");
    let (status, empty, _) = send(
        &host,
        &host.owner,
        "GET",
        &format!("{path}?cursor={next}&limit=1"),
    );
    assert_eq!(status, 200, "{empty}");
    assert!(empty["items"].as_array().unwrap().is_empty(), "{empty}");
    assert!(empty["next"].is_null(), "{empty}");

    for target in [
        "config/example.toml",
        "../private/secret",
        "C:/private/secret",
    ] {
        audit
            .append_record(
                &AuditRecord::new(
                    AuditActor::new(principal.clone(), device_id.clone(), "files".into()).unwrap(),
                    "files.write".into(),
                    "file".into(),
                    "success".into(),
                    None,
                    [
                        ("path".into(), Some(target.into())),
                        ("sha256".into(), Some("private-hash-marker".into())),
                    ],
                )
                .unwrap(),
            )
            .unwrap();
    }
    let (status, page, _) = send(&host, &host.owner, "GET", &format!("{path}?limit=3"));
    assert_eq!(status, 200, "{page}");
    let body = page.to_string();
    assert!(!body.contains("private-hash-marker"), "{page}");
    assert!(!body.contains("../private/secret"), "{page}");
    assert!(!body.contains("C:/private/secret"), "{page}");
    let items = page["items"].as_array().unwrap();
    assert_eq!(items.len(), 3, "{page}");
    for item in items {
        assert_audit_keys(item);
    }
    assert_eq!(items[0]["target"], "config/example.toml", "{page}");
    assert!(items[1]["target"].is_null(), "{page}");
    assert!(items[2]["target"].is_null(), "{page}");
    assert!(
        items[0]["actor"]["displayName"].is_string()
            || items[0]["actor"]["principalId"].is_string(),
        "{page}"
    );

    audit
        .append_record(
            &AuditRecord::new(
                AuditActor::new(principal, device_id, "management".into()).unwrap(),
                "management.permissions.mutate".into(),
                "roles/viewer".into(),
                "success".into(),
                None,
                [],
            )
            .unwrap(),
        )
        .unwrap();
    let (status, page, _) = send(&host, &host.owner, "GET", &format!("{path}?limit=1"));
    assert_eq!(status, 200, "{page}");
    assert_eq!(page["items"][0]["target"], "Viewer", "{page}");

    let (status, problem, _) = send(&host, &host.stranger, "GET", &path);
    assert_eq!(status, 403, "{problem}");
    assert_eq!(problem["code"], "management_forbidden");

    // Viewer still has no AuditView after an explicit role bump check.
    let revision = host.state.snapshot().unwrap().revision;
    let account = host
        .state
        .device(host.devices.1)
        .unwrap()
        .unwrap()
        .account_id;
    host.state
        .set_server_role(
            Actor::LocalRecovery,
            server_id,
            account,
            Some(ServerRole::Viewer),
            revision,
        )
        .unwrap();
    let (status, problem, _) = send(&host, &host.stranger, "GET", &path);
    assert_eq!(
        (status, problem["code"].as_str()),
        (403, Some("management_forbidden"))
    );
}
