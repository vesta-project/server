use super::{
    HostState,
    owners::{Actor, EffectiveRole, HostRole, ServerRole},
    registry::{ServerEntry, ServerState, Visibility},
};
use std::sync::{Arc, Barrier};
use uuid::Uuid;
use vesta_state::SystemClock;

fn open(path: &std::path::Path) -> HostState {
    HostState::open(path, Arc::new(SystemClock)).unwrap()
}
fn enroll(state: &HostState, account: Uuid, key: u8) -> super::owners::Device {
    state
        .write(|c| HostState::enroll_device_in(c, account, "Laptop", [key; 32], state.now_ms()))
        .unwrap()
}
fn register(state: &HostState, owner: Uuid, port: u16) -> ServerEntry {
    let server = ServerEntry {
        server_id: Uuid::new_v4(),
        name: "Survival".into(),
        game_port: port,
        state: ServerState::Stopped,
        visibility: Visibility::Private,
    };
    state
        .register_server(
            Actor::Account(owner),
            &server,
            state.snapshot().unwrap().revision,
        )
        .unwrap();
    server
}

#[test]
fn default_access_projects_only_safe_capabilities_and_keeps_revocations() {
    use crate::identity::Capability;

    let dir = tempfile::tempdir().unwrap();
    let state = open(dir.path());
    let owner = Uuid::new_v4();
    let linked = Uuid::new_v4();
    let unknown = Uuid::new_v4();
    state.claim(owner, "Owner", [1; 32]).unwrap();
    let device = enroll(&state, linked, 2);
    let actor = Actor::Account(owner);
    let server = register(&state, owner, 25565).server_id;
    let rev = || state.snapshot().unwrap().revision;
    let set = |role_id, visibility| {
        state.set_server_default_access(actor, server, rev(), role_id, visibility)
    };
    assert!(state.effective_role(linked, server).unwrap().is_none());
    assert!(set(None, Visibility::Public).is_err());
    for unsafe_role in [
        "owner",
        "administrator",
        "maintainer",
        "moderator",
        "viewer",
    ] {
        assert!(set(Some(unsafe_role), Visibility::Private).is_err());
    }
    state
        .set_host_capabilities(
            actor,
            linked,
            rev(),
            &["access-sources.manage".into(), "host.servers.remove".into()],
        )
        .unwrap();

    let old_generation = state.snapshot().unwrap().auth_generation;
    let set_reply = set(Some("pack-user"), Visibility::Private).unwrap();
    assert_eq!(set_reply["default_role_id"], "pack-user");
    assert_eq!(set_reply["eligible_roles"][0]["id"], "pack-user");
    assert_eq!(set_reply["eligible_roles"].as_array().unwrap().len(), 1);
    assert_eq!(
        state.snapshot().unwrap().auth_generation,
        old_generation + 1
    );
    assert_eq!(state.public_server_at_port(25565).unwrap(), None);
    assert_eq!(state.effective_role(unknown, server).unwrap(), None);
    let role = state.effective_role(linked, server).unwrap().unwrap();
    assert_eq!(role, EffectiveRole::Server(ServerRole::PackUser));
    assert_eq!(state.visible_servers(linked).unwrap().len(), 1);
    assert!(
        !state
            .server_access(actor, server)
            .unwrap()
            .iter()
            .any(|(id, _, _)| *id == linked)
    );
    let caps = state.server_capabilities(server, linked, role).unwrap();
    assert_eq!(
        caps,
        [
            Capability::PublicInfo,
            Capability::PackDownload,
            Capability::PackRealtime,
            Capability::PackAccess
        ]
        .into()
    );
    let policy = state.worker_policy(server).unwrap();
    let grant = policy
        .grants
        .iter()
        .find(|g| g.device_id == device.device_id)
        .unwrap();
    assert_eq!(grant.capabilities.len(), caps.len());
    assert!(
        caps.iter()
            .all(|cap| grant.capabilities.iter().any(|id| id == cap.id()))
    );
    assert!(
        state
            .server_default_access(Actor::Account(linked), server)
            .is_err()
    );
    let removal = super::removed::RemoveRequest {
        confirm_name: "Survival".into(),
        idempotency_key: Uuid::new_v4(),
        permanently: false,
        keep_backups: None,
    };
    assert!(matches!(
        super::removed::prepare(&state, linked, server, &removal, None, None),
        Err(error) if error.code() == "forbidden"
    ));

    state
        .assign_role(actor, server, linked, Some("viewer"), None, rev())
        .unwrap();
    let role = state.effective_role(linked, server).unwrap().unwrap();
    assert_eq!(role, EffectiveRole::Server(ServerRole::Viewer));
    let caps = state.server_capabilities(server, linked, role).unwrap();
    assert!(caps.contains(&Capability::StatusView));
    assert!(!caps.contains(&Capability::PackDownload));
    let delegated = Actor::Account(linked);
    let settings = state.server_default_access(delegated, server).unwrap();
    assert_eq!(settings["can_manage_visibility"], false);
    assert!(
        state
            .set_server_default_access(
                delegated,
                server,
                rev(),
                Some("pack-user"),
                Visibility::Public
            )
            .is_err()
    );
    assert!(
        state
            .set_server_default_access(delegated, server, rev(), None, Visibility::Private)
            .is_ok()
    );
    set(Some("pack-user"), Visibility::Public).unwrap();
    assert_eq!(
        state.public_server_at_port(25565).unwrap(),
        Some((state.snapshot().unwrap().host_id, server))
    );
    state
        .set_server_enabled(actor, server, false, Some(rev()))
        .unwrap();
    assert_eq!(state.public_server_at_port(25565).unwrap(), None);
    state
        .set_server_enabled(actor, server, true, Some(rev()))
        .unwrap();

    state
        .set_host_membership(actor, linked, server, rev(), None)
        .unwrap();
    assert_eq!(state.effective_role(linked, server).unwrap(), None);
    assert!(
        !state
            .worker_policy(server)
            .unwrap()
            .grants
            .iter()
            .any(|g| g.device_id == device.device_id)
    );
    assert_eq!(
        set(None, Visibility::Private).unwrap()["default_role_id"],
        serde_json::Value::Null
    );
    set(Some("pack-user"), Visibility::Public).unwrap();
    assert_eq!(state.effective_role(linked, server).unwrap(), None);
    state
        .set_server_role(actor, server, linked, Some(ServerRole::PackUser), rev())
        .unwrap();
    let explicit = state.effective_role(linked, server).unwrap().unwrap();
    assert!(
        state
            .server_capabilities(server, linked, explicit)
            .unwrap()
            .contains(&Capability::StatusView)
    );
}

#[test]
fn default_access_fences_unsafe_changes_to_the_selected_role() {
    use super::roles::{Grant, RoleFields};
    use crate::{ControlError, IdentityErrorCode};

    let dir = tempfile::tempdir().unwrap();
    let state = open(dir.path());
    let owner = Uuid::new_v4();
    state.claim(owner, "Owner", [1; 32]).unwrap();
    let actor = Actor::Account(owner);
    let server = register(&state, owner, 25565).server_id;
    let rev = || state.snapshot().unwrap().revision;
    let capabilities = |id: &str| {
        Some(vec![Grant {
            capability: id.into(),
            scope: "*".into(),
        }])
    };
    let (_, role) = state
        .write_custom_role(
            actor,
            server,
            None,
            rev(),
            RoleFields {
                name: Some("Pack metadata".into()),
                rank: Some(5),
                capabilities: capabilities("public.info"),
            },
        )
        .unwrap();
    let role_id = role["id"].as_str().unwrap();
    let id = Uuid::parse_str(role_id).unwrap();
    state
        .set_server_default_access(actor, server, rev(), Some(role_id), Visibility::Public)
        .unwrap();
    let unsafe_edit = || RoleFields {
        capabilities: capabilities("console.read"),
        ..RoleFields::default()
    };
    assert!(matches!(
        state.write_custom_role(actor, server, Some(id), rev(), unsafe_edit()),
        Err(ControlError::Rejected {
            code: IdentityErrorCode::Forbidden,
            ..
        })
    ));
    assert!(matches!(
        state.delete_custom_role(actor, server, id, rev()),
        Err(ControlError::Rejected {
            code: IdentityErrorCode::RoleInUse,
            ..
        })
    ));
    state
        .set_server_default_access(actor, server, rev(), Some("pack-user"), Visibility::Public)
        .unwrap();
    assert!(
        state
            .write_builtin_role(actor, server, "pack-user", rev(), Some(unsafe_edit()))
            .is_err()
    );
    state.delete_custom_role(actor, server, id, rev()).unwrap();
}

#[test]
fn default_access_host_schema_v4_migration_preserves_memberships_and_removals() {
    let dir = tempfile::tempdir().unwrap();
    let state = open(dir.path());
    let owner = Uuid::new_v4();
    let player = Uuid::new_v4();
    let removed = Uuid::new_v4();
    let other = Uuid::new_v4();
    state.claim(owner, "Owner", [1; 32]).unwrap();
    for (account, key) in [(player, 2), (removed, 3), (other, 4)] {
        enroll(&state, account, key);
    }
    let actor = Actor::Account(owner);
    let server = register(&state, owner, 25565).server_id;
    for (account, role) in [
        (player, Some(ServerRole::Viewer)),
        (removed, Some(ServerRole::PackUser)),
        (removed, None),
    ] {
        state
            .set_server_role(
                actor,
                server,
                account,
                role,
                state.snapshot().unwrap().revision,
            )
            .unwrap();
    }
    state
        .write(|c| {
            c.execute_batch(
                "DROP TABLE machine_server_access_exclusions;
             ALTER TABLE machine_servers DROP COLUMN default_role_id;
             UPDATE machine_servers SET visibility='public';
             UPDATE machine_host SET schema_version=4;",
            )?;
            Ok(())
        })
        .unwrap();
    let before = state.snapshot().unwrap();
    let migrated = HostState::from_database(state.database().clone()).unwrap();
    let snapshot = migrated.snapshot().unwrap();
    assert_eq!(snapshot.schema_version, super::state::HOST_SCHEMA_VERSION);
    assert_eq!(snapshot.host_id, before.host_id);
    assert_eq!(snapshot.auth_generation, before.auth_generation + 1);
    assert_eq!(
        migrated.server(server).unwrap().unwrap().visibility,
        Visibility::Private
    );
    assert_eq!(
        migrated.server_default_access(actor, server).unwrap()["default_role_id"],
        serde_json::Value::Null
    );
    migrated
        .set_server_default_access(
            actor,
            server,
            snapshot.revision,
            Some("pack-user"),
            Visibility::Public,
        )
        .unwrap();
    assert_eq!(
        migrated.effective_role(player, server).unwrap(),
        Some(EffectiveRole::Server(ServerRole::Viewer))
    );
    assert_eq!(migrated.effective_role(removed, server).unwrap(), None);
    assert_eq!(
        migrated.effective_role(other, server).unwrap(),
        Some(EffectiveRole::Server(ServerRole::PackUser))
    );
}

#[test]
fn machine_concurrent_claims_have_exactly_one_primary() {
    let dir = tempfile::tempdir().unwrap();
    let state = open(dir.path());
    let gate = Arc::new(Barrier::new(2));
    // Independent database handles exercise SQLite transaction admission as well
    // as cloned handles' FIFO gate. Both are initialized before the race.
    let other = open(dir.path());
    let threads = [state.clone(), other]
        .into_iter()
        .enumerate()
        .map(|(i, state)| {
            let gate = gate.clone();
            std::thread::spawn(move || {
                gate.wait();
                let id = Uuid::new_v4();
                (id, state.claim(id, "Laptop", [i as u8 + 1; 32]))
            })
        })
        .collect::<Vec<_>>();
    let results = threads
        .into_iter()
        .map(|t| t.join().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(results.iter().filter(|(_, r)| r.is_ok()).count(), 1);
    let winner = results.iter().find(|(_, r)| r.is_ok()).unwrap().0;
    assert_eq!(state.snapshot().unwrap().primary_account_id, Some(winner));
    state
        .read(|c| {
            assert_eq!(
                c.query_row("SELECT count(*) FROM machine_accounts", [], |r| r
                    .get::<_, i64>(0))?,
                1
            );
            Ok(())
        })
        .unwrap();
}
#[test]
fn machine_owners_see_later_servers_and_grants_do_not_leak() {
    let dir = tempfile::tempdir().unwrap();
    let state = open(dir.path());
    let primary = Uuid::new_v4();
    let owner = Uuid::new_v4();
    let staff = Uuid::new_v4();
    state.claim(primary, "Primary", [1; 32]).unwrap();
    enroll(&state, owner, 2);
    enroll(&state, staff, 3);
    state
        .set_owner(
            Actor::Account(primary),
            owner,
            true,
            state.snapshot().unwrap().revision,
        )
        .unwrap();
    assert!(state.visible_servers(owner).unwrap().is_empty());
    let mut first = register(&state, primary, 25565);
    assert_eq!(
        state.visible_servers(owner).unwrap()[0].1,
        EffectiveRole::Owner
    );
    state
        .set_server_role(
            Actor::Account(owner),
            first.server_id,
            staff,
            Some(ServerRole::Admin),
            state.snapshot().unwrap().revision,
        )
        .unwrap();
    assert_eq!(
        state.effective_role(staff, first.server_id).unwrap(),
        Some(EffectiveRole::Server(ServerRole::Admin))
    );
    let blocked = ServerEntry {
        server_id: Uuid::new_v4(),
        ..first.clone()
    };
    assert!(
        state
            .register_server(
                Actor::Account(owner),
                &blocked,
                state.snapshot().unwrap().revision
            )
            .is_err()
    );
    first.state = ServerState::Deleted;
    state
        .update_server(
            Actor::Account(owner),
            &first,
            state.snapshot().unwrap().revision,
        )
        .unwrap();
    let second = register(&state, primary, 25565);
    assert_eq!(state.effective_role(staff, second.server_id).unwrap(), None);
    assert!(state.visible_servers(staff).unwrap().is_empty());
    assert_eq!(
        state.visible_servers(owner).unwrap()[0].0.server_id,
        second.server_id
    );
    assert!(
        state
            .register_server(
                Actor::Account(owner),
                &first,
                state.snapshot().unwrap().revision
            )
            .is_err()
    );
    // A two-server policy fixture exercises the future capacity seam directly.
    state
        .write(|c| {
            c.execute(
                "UPDATE machine_servers SET state='stopped',game_port=25566 WHERE server_id=?1",
                [first.server_id.to_string()],
            )?;
            Ok(())
        })
        .unwrap();
    assert_eq!(state.visible_servers(staff).unwrap().len(), 1);
    assert_eq!(state.effective_role(staff, second.server_id).unwrap(), None);
    assert!(
        state
            .set_server_role(
                Actor::Account(staff),
                second.server_id,
                owner,
                Some(ServerRole::Admin),
                state.snapshot().unwrap().revision
            )
            .is_err()
    );
}
#[test]
fn machine_primary_protection_transfer_and_revocation_generation() {
    let dir = tempfile::tempdir().unwrap();
    let state = open(dir.path());
    let primary = Uuid::new_v4();
    let owner = Uuid::new_v4();
    let device = state.claim(primary, "Primary", [1; 32]).unwrap();
    enroll(&state, owner, 2);
    state
        .set_owner(
            Actor::Account(primary),
            owner,
            true,
            state.snapshot().unwrap().revision,
        )
        .unwrap();
    let before = state.snapshot().unwrap();
    assert!(
        state
            .set_owner(Actor::Account(owner), primary, false, before.revision)
            .is_err()
    );
    assert!(
        state
            .set_owner(Actor::Account(primary), primary, false, before.revision)
            .is_err()
    );
    assert!(
        state
            .revoke_device(Actor::Account(owner), device.device_id)
            .is_err()
    );
    assert!(
        state
            .transfer_ownership(Actor::Account(owner), primary, before.revision)
            .is_err()
    );
    assert_eq!(state.snapshot().unwrap(), before);
    let after = state
        .revoke_device(Actor::Account(primary), device.device_id)
        .unwrap();
    assert_eq!(after.auth_generation, before.auth_generation + 1);
    assert!(state.active_device(device.device_id).unwrap().is_none());
    state
        .transfer_ownership(Actor::Account(primary), owner, after.revision)
        .unwrap();
    assert_eq!(
        state.host_role(owner).unwrap(),
        Some(HostRole::PrimaryOwner)
    );
    assert_eq!(state.host_role(primary).unwrap(), Some(HostRole::Owner));
    let new_device = enroll(&state, owner, 3);
    assert!(
        state
            .revoke_device(Actor::Account(primary), new_device.device_id)
            .is_err()
    );
    state
        .revoke_device(Actor::LocalRecovery, new_device.device_id)
        .unwrap();
}
#[test]
fn machine_restart_persists_identity_registry_grants_devices_and_counters() {
    let dir = tempfile::tempdir().unwrap();
    let state = open(dir.path());
    let primary = Uuid::new_v4();
    let staff = Uuid::new_v4();
    let device = state.claim(primary, "Primary", [1; 32]).unwrap();
    enroll(&state, staff, 2);
    let server = register(&state, primary, 25565);
    assert_ne!(state.snapshot().unwrap().host_id, server.server_id);
    assert_ne!(
        state.snapshot().unwrap().host_id.to_string(),
        state.database().server_id()
    );
    state
        .set_server_role(
            Actor::Account(primary),
            server.server_id,
            staff,
            Some(ServerRole::Moderator),
            state.snapshot().unwrap().revision,
        )
        .unwrap();
    state
        .revoke_device(Actor::Account(primary), device.device_id)
        .unwrap();
    let snapshot = state.snapshot().unwrap();
    state.database().close().unwrap();
    drop(state);
    let reopened = open(dir.path());
    assert_eq!(reopened.snapshot().unwrap(), snapshot);
    assert_eq!(reopened.server(server.server_id).unwrap(), Some(server));
    assert_eq!(
        reopened
            .effective_role(
                staff,
                reopened.visible_servers(staff).unwrap()[0].0.server_id
            )
            .unwrap(),
        Some(EffectiveRole::Server(ServerRole::Moderator))
    );
    assert!(reopened.active_device(device.device_id).unwrap().is_none());
    assert!(reopened.claim(Uuid::new_v4(), "Again", [5; 32]).is_err());
}
#[test]
fn machine_stale_revision_and_key_rebinding_roll_back() {
    let dir = tempfile::tempdir().unwrap();
    let state = open(dir.path());
    let primary = Uuid::new_v4();
    let other = Uuid::new_v4();
    state.claim(primary, "Primary", [1; 32]).unwrap();
    let before = state.snapshot().unwrap();
    assert!(
        state
            .write(|c| HostState::enroll_device_in(c, other, "Duplicate", [1; 32], state.now_ms()))
            .is_err()
    );
    assert_eq!(state.snapshot().unwrap(), before);
    enroll(&state, other, 2);
    assert!(
        state
            .set_owner(Actor::Account(primary), other, true, before.revision)
            .is_err()
    );
    assert_eq!(state.host_role(other).unwrap(), None);
}

#[test]
fn machine_counter_exhaustion_and_failed_enrollment_are_atomic() {
    let dir = tempfile::tempdir().unwrap();
    let state = open(dir.path());
    let primary = Uuid::new_v4();
    let device = state.claim(primary, "Primary", [1; 32]).unwrap();
    state
        .write(|c| {
            c.execute("UPDATE machine_host SET auth_generation=?1", [i64::MAX])?;
            Ok(())
        })
        .unwrap();
    let before = state.snapshot().unwrap();
    assert!(
        state
            .revoke_device(Actor::Account(primary), device.device_id)
            .is_err()
    );
    assert!(state.active_device(device.device_id).unwrap().is_some());
    assert_eq!(state.snapshot().unwrap(), before);
    let other = Uuid::new_v4();
    assert!(
        state
            .write(|c| HostState::enroll_device_in(c, other, "Other", [2; 32], state.now_ms()))
            .is_err()
    );
    assert_eq!(state.devices(Actor::Account(primary)).unwrap().len(), 1);
    assert_eq!(state.snapshot().unwrap(), before);
    state
        .read(|c| {
            assert_eq!(
                c.query_row(
                    "SELECT count(*) FROM machine_accounts WHERE account_id=?1",
                    [other.to_string()],
                    |r| r.get::<_, i64>(0)
                )?,
                0
            );
            Ok(())
        })
        .unwrap();
}

#[test]
fn removed_servers_revoke_grants_replay_restore_and_expire() {
    use super::removed::{self, RemoveRequest};
    let temp = tempfile::tempdir().unwrap();
    let state = open(&temp.path().join("host"));
    let owner = Uuid::new_v4();
    state.claim(owner, "Owner", [1; 32]).unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let server = register(&state, owner, port);
    let player = Uuid::new_v4();
    enroll(&state, player, 2);
    state
        .set_server_role(
            Actor::Account(owner),
            server.server_id,
            player,
            Some(ServerRole::PackUser),
            state.snapshot().unwrap().revision,
        )
        .unwrap();
    let servers = temp.path().join("servers");
    std::fs::create_dir_all(servers.join(server.server_id.to_string())).unwrap();
    let bad = RemoveRequest {
        confirm_name: "wrong".into(),
        idempotency_key: Uuid::new_v4(),
        permanently: false,
        keep_backups: None,
    };
    assert_eq!(
        removed::prepare(&state, owner, server.server_id, &bad, None, None)
            .err()
            .unwrap()
            .0,
        "confirm_name_mismatch"
    );
    assert_eq!(
        removed::prepare(&state, player, server.server_id, &bad, None, None)
            .err()
            .unwrap()
            .0,
        "forbidden"
    );
    let req = RemoveRequest {
        confirm_name: server.name.clone(),
        idempotency_key: Uuid::new_v4(),
        permanently: false,
        keep_backups: None,
    };
    let (record, done) =
        removed::prepare(&state, owner, server.server_id, &req, None, None).unwrap();
    assert!(!done);
    let mut renamed = server.clone();
    renamed.name = "Renamed".into();
    state
        .update_server(
            Actor::Account(owner),
            &renamed,
            state.snapshot().unwrap().revision,
        )
        .unwrap();
    assert_eq!(
        removed::prepare(&state, owner, server.server_id, &req, None, None)
            .err()
            .unwrap()
            .0,
        "confirm_name_mismatch"
    );
    state
        .update_server(
            Actor::Account(owner),
            &server,
            state.snapshot().unwrap().revision,
        )
        .unwrap();
    state
        .write(|c| {
            c.execute_batch("CREATE TABLE machine_import_jobs(server_id TEXT,state TEXT)")?;
            c.execute(
                "INSERT INTO machine_import_jobs VALUES(?,'applying')",
                [server.server_id.to_string()],
            )?;
            Ok(())
        })
        .unwrap();
    assert_eq!(
        removed::prepare(&state, owner, server.server_id, &req, None, None)
            .err()
            .unwrap()
            .0,
        "server_busy"
    );
    state
        .write(|c| {
            c.execute("DELETE FROM machine_import_jobs", [])?;
            Ok(())
        })
        .unwrap();
    removed::finish(&state, &servers, &record, &req).unwrap();
    assert!(state.visible_servers(owner).unwrap().is_empty());
    assert!(
        state
            .effective_role(player, server.server_id)
            .unwrap()
            .is_none()
    );
    let (replay, done) =
        removed::prepare(&state, owner, server.server_id, &req, None, None).unwrap();
    assert!(done);
    assert_eq!(record.removed_at, replay.removed_at);
    let root = temp.path().join("removed");
    assert_eq!(removed::list(&root).unwrap().len(), 1);
    removed::restore(&state, &servers, server.server_id).unwrap();
    assert_eq!(state.visible_servers(owner).unwrap().len(), 1);
    assert!(
        state
            .effective_role(player, server.server_id)
            .unwrap()
            .is_none()
    );
    let req = RemoveRequest {
        confirm_name: server.name,
        idempotency_key: Uuid::new_v4(),
        permanently: false,
        keep_backups: None,
    };
    let (record, _) = removed::prepare(&state, owner, server.server_id, &req, None, None).unwrap();
    removed::finish(&state, &servers, &record, &req).unwrap();
    removed::purge_expired(&state, &servers, record.restore_until_ms + 1).unwrap();
    assert!(removed::list(&root).unwrap().is_empty());
}
#[test]
fn removed_server_restart_reconciles_moves_and_resumes_permanent_purge() {
    use super::removed::{self, RemoveRequest};

    let temp = tempfile::tempdir().unwrap();
    let host_path = temp.path().join("host");
    let mut state = open(&host_path);
    let owner = Uuid::new_v4();
    state.claim(owner, "Owner", [1; 32]).unwrap();
    let server = register(&state, owner, 25565);
    let servers = temp.path().join("servers");
    let source = servers.join(server.server_id.to_string());
    let removed_root = temp.path().join("removed");
    std::fs::create_dir_all(source.join("backups/repository")).unwrap();
    std::fs::create_dir(&removed_root).unwrap();
    std::fs::write(source.join("backups/repository/point"), b"retained").unwrap();
    let request = RemoveRequest {
        permanently: true,
        keep_backups: None,
        idempotency_key: Uuid::new_v4(),
        confirm_name: server.name.clone(),
    };
    let (record, _) =
        removed::prepare(&state, owner, server.server_id, &request, None, None).unwrap();
    let staged = record.path(&removed_root);
    std::fs::write(
        source.join("removed.json"),
        serde_json::to_vec(&record).unwrap(),
    )
    .unwrap();
    std::fs::rename(&source, &staged).unwrap();

    // An interruption between the move and the registry commit is reversible.
    drop(state);
    state = open(&host_path);
    removed::reconcile(&state, &servers).unwrap();
    assert!(source.join("backups/repository/point").is_file());
    assert!(!source.join("removed.json").exists());
    assert!(!staged.exists());

    removed::finish(&state, &servers, &record, &request).unwrap();
    drop(state);
    state = open(&host_path);
    removed::reconcile(&state, &servers).unwrap();
    removed::purge_expired(&state, &servers, state.now_ms()).unwrap();
    assert!(!source.exists());
    assert!(!staged.exists());
    let retained = temp
        .path()
        .join("retained-backups")
        .join(server.server_id.to_string());
    assert_eq!(std::fs::read(retained.join("point")).unwrap(), b"retained");
    assert_eq!(
        state.server(server.server_id).unwrap().unwrap().state,
        ServerState::Deleted
    );
    assert!(
        removed::prepare(&state, owner, server.server_id, &request, None, None)
            .unwrap()
            .1
    );
}

#[test]
fn host_device_counts_exclude_revoked_devices() {
    let temp = tempfile::tempdir().unwrap();
    let state = open(temp.path());
    let owner = Uuid::new_v4();
    let device = state.claim(owner, "Owner", [1; 32]).unwrap();
    assert_eq!(state.active_device_counts().unwrap()[&owner.to_string()], 1);
    state
        .write(|c| {
            c.execute(
                "UPDATE machine_devices SET revoked_at_ms=1 WHERE account_id=?",
                [owner.to_string()],
            )?;
            Ok(())
        })
        .unwrap();
    assert!(
        !state
            .active_device_counts()
            .unwrap()
            .contains_key(&owner.to_string())
    );
    let _ = device;
}
