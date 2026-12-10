//! Tier-1 item 7: per-route exact capability and pack-only refusal sweep.
use super::*;
use vesta_control::identity::Capability;
use vesta_control::machine::owners::{Actor, ServerRole};
use vesta_control::machine::roles::{Effect, Grant, Override, RoleFields};

struct Route {
    area: &'static str,
    method: &'static str,
    /// Path under `/v1/servers/{id}/`.
    suffix: &'static str,
    capability: Capability,
    /// Body for POST/PUT/PATCH/DELETE when the owner exercises the route.
    owner_body: &'static [u8],
    owner_headers: &'static str,
    /// Status the owner is allowed (2xx family).
    owner_ok: fn(u16) -> bool,
}

fn ok_2xx(status: u16) -> bool {
    (200..300).contains(&status)
}

fn ok_get(status: u16) -> bool {
    status == 200
}

fn routes() -> Vec<Route> {
    vec![
        Route {
            area: "power",
            method: "POST",
            suffix: "power",
            capability: Capability::LifecycleStart,
            owner_body: br#"{"action":"start"}"#,
            owner_headers: "Idempotency-Key: cap-power-start-0001\r\nContent-Type: application/json\r\n",
            owner_ok: ok_2xx,
        },
        Route {
            area: "operations",
            method: "GET",
            suffix: "operations",
            capability: Capability::TasksView,
            owner_body: b"",
            owner_headers: "",
            owner_ok: ok_get,
        },
        Route {
            area: "console",
            method: "GET",
            suffix: "console?limit=20",
            capability: Capability::ConsoleRead,
            owner_body: b"",
            owner_headers: "",
            owner_ok: ok_get,
        },
        Route {
            area: "players",
            method: "GET",
            suffix: "players",
            capability: Capability::PlayersView,
            owner_body: b"",
            owner_headers: "",
            owner_ok: ok_get,
        },
        Route {
            area: "pack",
            method: "GET",
            suffix: "pack/draft",
            capability: Capability::PackEdit,
            owner_body: b"",
            owner_headers: "",
            owner_ok: ok_get,
        },
        Route {
            area: "files",
            method: "GET",
            suffix: "files",
            capability: Capability::FilesList,
            owner_body: b"",
            owner_headers: "",
            owner_ok: ok_get,
        },
        Route {
            area: "members",
            method: "GET",
            suffix: "members",
            capability: Capability::PrincipalsView,
            owner_body: b"",
            owner_headers: "",
            owner_ok: ok_get,
        },
        Route {
            area: "roles",
            method: "GET",
            suffix: "roles",
            capability: Capability::PrincipalsView,
            owner_body: b"",
            owner_headers: "",
            owner_ok: ok_get,
        },
        Route {
            area: "invitations",
            method: "GET",
            suffix: "invitations",
            capability: Capability::InvitationsCreate,
            owner_body: b"",
            owner_headers: "",
            owner_ok: ok_get,
        },
        Route {
            area: "metrics",
            method: "GET",
            suffix: "metrics/settings",
            capability: Capability::MetricsView,
            owner_body: b"",
            owner_headers: "",
            owner_ok: ok_get,
        },
        Route {
            area: "audit",
            method: "GET",
            suffix: "audit?limit=20",
            capability: Capability::AuditView,
            owner_body: b"",
            owner_headers: "",
            owner_ok: ok_get,
        },
    ]
}

fn grant_admin(host: &Host, server: Uuid, account: Uuid) {
    let revision = host.state.snapshot().unwrap().revision;
    host.state
        .set_server_role(
            Actor::LocalRecovery,
            server,
            account,
            Some(ServerRole::Admin),
            revision,
        )
        .unwrap();
}

fn clear_overrides(host: &Host, server: Uuid, account: Uuid) {
    let revision = host.state.snapshot().unwrap().revision;
    host.state
        .set_capability_overrides(Actor::LocalRecovery, server, account, revision, &[])
        .unwrap();
}

fn access_caps(capability: Capability) -> Vec<Capability> {
    // Host members/roles/invitations gate on can_view, which ORs these.
    if matches!(
        capability,
        Capability::PrincipalsView
            | Capability::RolesCreate
            | Capability::RolesManage
            | Capability::RolesAssign
            | Capability::RolesRevoke
    ) {
        vec![
            Capability::PrincipalsView,
            Capability::RolesCreate,
            Capability::RolesManage,
            Capability::RolesAssign,
            Capability::RolesRevoke,
        ]
    } else {
        vec![capability]
    }
}

fn deny(host: &Host, server: Uuid, account: Uuid, capability: Capability) {
    let revision = host.state.snapshot().unwrap().revision;
    let overrides: Vec<Override> = access_caps(capability)
        .into_iter()
        .map(|c| Override {
            capability: c.id().into(),
            effect: Effect::Deny,
        })
        .collect();
    host.state
        .set_capability_overrides(Actor::LocalRecovery, server, account, revision, &overrides)
        .unwrap();
}

fn role_without(host: &Host, server: Uuid, account: Uuid, missing: Capability) -> String {
    let blocked = access_caps(missing);
    let caps: Vec<Grant> = Capability::ALL
        .iter()
        .copied()
        .filter(|c| {
            !blocked.contains(c)
                && c.delegable()
                && !c.local_only()
                && !c.host_scoped()
                && ServerRole::Admin.permits(*c)
        })
        .map(|c| Grant {
            capability: c.id().into(),
            scope: "*".into(),
        })
        .collect();
    let revision = host.state.snapshot().unwrap().revision;
    let (_, role) = host
        .state
        .write_custom_role(
            Actor::LocalRecovery,
            server,
            None,
            revision,
            RoleFields {
                name: Some(format!("Missing {}", missing.id())),
                rank: Some(35),
                capabilities: Some(caps),
            },
        )
        .unwrap();
    let id = role["id"].as_str().unwrap().to_owned();
    let revision = host.state.snapshot().unwrap().revision;
    host.state
        .set_server_role(Actor::LocalRecovery, server, account, None, revision)
        .unwrap();
    let revision = host.state.snapshot().unwrap().revision;
    host.state
        .assign_role(
            Actor::LocalRecovery,
            server,
            account,
            Some(&id),
            None,
            revision,
        )
        .unwrap();
    id
}

/// PackUser, a deny override, and a custom role missing exactly one capability
/// each get 403 with no operation/audit side effect; the owner still gets 2xx.
/// Moderator can kick but not op/deop; metrics.view is required for capture
/// and the metrics stream upgrade.
#[test]
fn v1_each_server_route_checks_its_exact_capability() {
    let host = create_host(Arc::new(FakeInstaller::default()));
    let server = refusal_server(&host, "CapSweep", ServerRole::PackUser);
    let server_id: Uuid = server.parse().unwrap();
    let account = host
        .state
        .device(host.devices.1)
        .unwrap()
        .unwrap()
        .account_id;
    let base = format!("/v1/servers/{server}");

    for route in routes() {
        let path = format!("{base}/{}", route.suffix);
        let audit = refusal_audit(&host, &server);

        // PackUser member.
        let revision = host.state.snapshot().unwrap().revision;
        host.state
            .set_server_role(
                Actor::LocalRecovery,
                server_id,
                account,
                Some(ServerRole::PackUser),
                revision,
            )
            .unwrap();
        let (status, problem, _) = refusal_send(
            &host,
            &host.stranger,
            route.method,
            &path,
            route.owner_headers,
            route.owner_body,
        );
        assert_eq!(
            (status, problem["code"].as_str()),
            (403, Some("management_forbidden")),
            "pack-user {} {}",
            route.area,
            path
        );
        assert_nothing_done(&audit, &refusal_audit(&host, &server));

        // Deny override on Admin.
        grant_admin(&host, server_id, account);
        deny(&host, server_id, account, route.capability);
        let (status, problem, _) = refusal_send(
            &host,
            &host.stranger,
            route.method,
            &path,
            route.owner_headers,
            route.owner_body,
        );
        assert_eq!(
            (status, problem["code"].as_str()),
            (403, Some("management_forbidden")),
            "deny {} {}",
            route.area,
            path
        );
        assert_nothing_done(&audit, &refusal_audit(&host, &server));
        clear_overrides(&host, server_id, account);

        // Custom role missing exactly this capability.
        let _role = role_without(&host, server_id, account, route.capability);
        let (status, problem, _) = refusal_send(
            &host,
            &host.stranger,
            route.method,
            &path,
            route.owner_headers,
            route.owner_body,
        );
        assert_eq!(
            (status, problem["code"].as_str()),
            (403, Some("management_forbidden")),
            "missing {} {}",
            route.area,
            path
        );
        assert_nothing_done(&audit, &refusal_audit(&host, &server));

        // Owner still succeeds.
        let (status, value, _) = refusal_send(
            &host,
            &host.owner,
            route.method,
            &path,
            route.owner_headers,
            route.owner_body,
        );
        assert!(
            (route.owner_ok)(status),
            "owner {} {} -> {status} {value}",
            route.area,
            path
        );
    }

    // Moderator: kick allowed, op/deop forbidden; metrics without metrics.view.
    let revision = host.state.snapshot().unwrap().revision;
    host.state
        .set_server_role(
            Actor::LocalRecovery,
            server_id,
            account,
            Some(ServerRole::Moderator),
            revision,
        )
        .unwrap();
    // The owner power route above already started the game; a second start is
    // 412 binding_mismatch. Wait for the live generation instead.
    let generation = wait_generation(&host, &server, None);
    let kick = json!({"expectedGeneration": generation});
    let (status, kicked, _) = refusal_send(
        &host,
        &host.stranger,
        "POST",
        &format!("{base}/players/Steve/kick"),
        "Idempotency-Key: cap-mod-kick-000001\r\nContent-Type: application/json\r\n",
        kick.to_string().as_bytes(),
    );
    assert!(
        (200..300).contains(&status),
        "moderator kick -> {status} {kicked}"
    );
    let audit = refusal_audit(&host, &server);
    let op_body = json!({"expectedGeneration": generation}).to_string();
    for (method, path) in [
        ("PUT", format!("{base}/ops/Steve")),
        ("DELETE", format!("{base}/ops/Steve")),
    ] {
        let (status, problem, _) = refusal_send(
            &host,
            &host.stranger,
            method,
            &path,
            &format!("Idempotency-Key: cap-mod-ops-{method}\r\nContent-Type: application/json\r\n"),
            op_body.as_bytes(),
        );
        assert_eq!(
            (status, problem["code"].as_str()),
            (403, Some("management_forbidden")),
            "moderator {method} {path}"
        );
    }
    assert_nothing_done(&audit, &refusal_audit(&host, &server));

    // Role without metrics.view: capture and stream refused.
    let _ = role_without(&host, server_id, account, Capability::MetricsView);
    let (status, problem, _) = refusal_send(
        &host,
        &host.stranger,
        "GET",
        &format!("{base}/metrics/capture"),
        "",
        b"",
    );
    assert_eq!(
        (status, problem["code"].as_str()),
        (403, Some("management_forbidden")),
        "metrics capture without metrics.view"
    );
    let upgrade = "Connection: upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n";
    let (status, problem, _) = refusal_send(
        &host,
        &host.stranger,
        "GET",
        &format!("{base}/metrics/stream"),
        upgrade,
        b"",
    );
    assert_eq!(
        (status, problem["code"].as_str()),
        (403, Some("management_forbidden")),
        "metrics stream without metrics.view"
    );
}
