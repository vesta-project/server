//! Disposable host binary signal smoke test. Never uses an installed host or profile.
#![cfg(unix)]
use std::{
    fs,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
struct OwnedChild(Child);
impl Drop for OwnedChild {
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}
#[test]
fn host_binary_drains_cleanly_on_sigterm_and_sigint() {
    for signal in ["TERM", "INT"] {
        let temp = tempfile::tempdir().unwrap();
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../crates/vesta-transport/tests/fixtures");
        fs::copy(
            fixtures.join("test-only-server.pem"),
            temp.path().join("certificate.pem"),
        )
        .unwrap();
        fs::copy(
            fixtures.join("test-only-server-key.pem"),
            temp.path().join("key.pem"),
        )
        .unwrap();
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        fs::write(temp.path().join("host.toml"),format!("state='host-state'\ncertificate='certificate.pem'\nprivate-key='key.pem'\nbind='127.0.0.1'\nport={port}\nlocal-only=true\n")).unwrap();
        let mut child = OwnedChild(
            Command::new(env!("CARGO_BIN_EXE_vesta-agent"))
                .arg("host")
                .arg(temp.path().join("host.toml"))
                .current_dir(temp.path())
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let ready = Instant::now() + Duration::from_secs(15);
        while TcpStream::connect(("127.0.0.1", port)).is_err() {
            if let Some(status) = child.0.try_wait().unwrap() {
                let mut errors = String::new();
                child
                    .0
                    .stderr
                    .as_mut()
                    .unwrap()
                    .read_to_string(&mut errors)
                    .unwrap();
                panic!("host exited before ready: {status} {errors}");
            }
            assert!(Instant::now() < ready, "disposable host did not bind");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            Command::new("kill")
                .arg(format!("-{signal}"))
                .arg(child.0.id().to_string())
                .status()
                .unwrap()
                .success()
        );
        let until = Instant::now() + Duration::from_secs(8);
        let status = loop {
            if let Some(status) = child.0.try_wait().unwrap() {
                break status;
            }
            assert!(
                Instant::now() < until,
                "host failed to drain after {signal}"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        let mut errors = String::new();
        child
            .0
            .stderr
            .as_mut()
            .unwrap()
            .read_to_string(&mut errors)
            .unwrap();
        assert!(status.success(), "{signal}: {errors}");
        assert!(errors.contains("host_shutdown_complete"), "{errors}");
        let state = vesta_control::machine::HostState::open(
            temp.path().join("host-state"),
            std::sync::Arc::new(vesta_state::SystemClock),
        )
        .unwrap();
        assert!(state.snapshot().unwrap().primary_account_id.is_none());
        state.database().close().unwrap();
    }
}
use std::path::Path;

#[cfg(target_os = "linux")]
#[test]
fn candidate_recovers_state_and_confirms_serving_only_after_authorization() {
    check_trial_activation(false);
}

#[cfg(target_os = "linux")]
#[test]
fn candidate_cannot_acknowledge_activation_with_an_unavailable_managed_worker() {
    check_trial_activation(true);
}

#[cfg(target_os = "linux")]
fn check_trial_activation(worker_unavailable: bool) {
    use std::os::unix::net::UnixStream;

    let temp = tempfile::tempdir().unwrap();
    let base = temp.path();
    fs::create_dir(base.join("servers")).unwrap();
    let server_id = uuid::Uuid::new_v4();
    let server_dir = base.join("servers").join(server_id.to_string());
    fs::create_dir(&server_dir).unwrap();
    let removal_marker = server_dir.join("removed.json");
    let removal = serde_json::json!({
        "serverId": server_id, "name": "Trial fixture", "removedAt": "2026-12-01T00:00:00Z",
        "removedBy": uuid::Uuid::new_v4(), "restoreUntil": "2026-12-02T00:00:00Z",
        "removedMs": 1, "restoreUntilMs": 2,
    });
    fs::write(&removal_marker, serde_json::to_vec(&removal).unwrap()).unwrap();
    if worker_unavailable {
        use vesta_control::machine::{
            HostState,
            owners::Actor,
            registry::{ServerEntry, ServerState, Visibility},
        };
        let state = HostState::open(
            base.join("host-state"),
            std::sync::Arc::new(vesta_state::SystemClock),
        )
        .unwrap();
        let owner = uuid::Uuid::new_v4();
        state
            .claim(owner, "Disposable trial device", [8; 32])
            .unwrap();
        state
            .register_server(
                Actor::Account(owner),
                &ServerEntry {
                    server_id,
                    name: "Unavailable suspended worker".into(),
                    game_port: 25565,
                    state: ServerState::Registered,
                    visibility: Visibility::Private,
                },
                state.snapshot().unwrap().revision,
            )
            .unwrap();
        state.database().close().unwrap();
        fs::write(
            server_dir.join("host.toml"),
            b"invalid fixture configuration",
        )
        .unwrap();
    }
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../crates/vesta-transport/tests/fixtures")
        .canonicalize()
        .unwrap();
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let config = format!(
        "state='host-state'\ncertificate='{}'\nprivate-key='{}'\nbind='127.0.0.1'\nport={port}\nlocal-only=true\n",
        fixtures.join("test-only-server.pem").display(),
        fixtures.join("test-only-server-key.pem").display()
    );
    fs::write(base.join("host.toml"), config).unwrap();
    let receipt_path = base.join("trial.json");
    let journal = base.join("transaction.json");
    fs::write(&journal, b"{}").unwrap();
    let mut child = OwnedChild(
        Command::new(env!("CARGO_BIN_EXE_vesta-agent"))
            .args(["host", "host.toml"])
            .current_dir(base)
            .env("VESTA_UPDATE_TRIAL_FILE", &receipt_path)
            .env("VESTA_UPDATE_TRIAL_TOKEN", "disposable-trial")
            .env("VESTA_UPDATE_TRIAL_STATE_DIR", base)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    let receipt: vesta_update::TrialReceipt = loop {
        if let Ok(bytes) = fs::read(&receipt_path) {
            break serde_json::from_slice(&bytes).unwrap();
        }
        assert!(child.0.try_wait().unwrap().is_none());
        assert!(
            Instant::now() < deadline,
            "candidate did not report readiness"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(
        !base.join("java").exists(),
        "candidate mutated runtime directories during readiness"
    );
    let mut tls = TcpStream::connect(("127.0.0.1", port)).unwrap();
    tls.write_all(b"GET / HTTP/1.0\r\n\r\n").unwrap();
    let mut local = UnixStream::connect(base.join("host-state/host-local.sock")).unwrap();
    let request = br#"{"operation":"status"}"#;
    local
        .write_all(&(request.len() as u32).to_be_bytes())
        .unwrap();
    local.write_all(request).unwrap();
    assert!(!receipt.serving);
    let mut updater = vesta_update::UpdaterState {
        schema: 1,
        release_key: "00".repeat(32),
        channel: "stable".into(),
        sequence_floor: 1,
        last_seen_ms: 1,
        last_outcome: Some(vesta_update::UpdateOutcome {
            state: "completed".into(),
            active_version: receipt.version,
            previous_version: None,
            failed_version: None,
            reason: None,
            updated_at_ms: 1,
        }),
    };
    vesta_update::save_updater_state(base, &updater).unwrap();
    let mut response = [0; 4];
    let closed_timeout = Some(Duration::from_millis(150));
    tls.set_read_timeout(closed_timeout).unwrap();
    local.set_read_timeout(closed_timeout).unwrap();
    assert!(
        matches!(tls.read(&mut response), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
    );
    assert!(
        matches!(local.read(&mut response), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
    );
    assert!(
        removal_marker.is_file(),
        "removal recovery ran during the trial"
    );

    updater.last_outcome.as_mut().unwrap().state = "activating".into();
    vesta_update::save_updater_state(base, &updater).unwrap();
    if worker_unavailable {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = child.0.try_wait().unwrap() {
                assert!(!status.success());
                break;
            }
            assert!(
                Instant::now() < deadline,
                "candidate stayed up with an unavailable worker"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        let current: vesta_update::TrialReceipt =
            serde_json::from_slice(&fs::read(receipt_path).unwrap()).unwrap();
        assert!(!current.serving);
        assert!(journal.is_file());
        return;
    }
    local
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    local.read_exact(&mut response).unwrap();
    let mut reply = vec![0; u32::from_be_bytes(response) as usize];
    local.read_exact(&mut reply).unwrap();
    let reply: serde_json::Value = serde_json::from_slice(&reply).unwrap();
    assert_eq!(reply["data"]["hostId"], receipt.host_id);
    assert!(
        !removal_marker.exists(),
        "removal recovery did not resume after commit"
    );
    tls.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    match tls.read(&mut response) {
        Ok(_) => (),
        Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => (),
        Err(error) => panic!("TLS listener did not resume accepting: {error}"),
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let current: vesta_update::TrialReceipt =
            serde_json::from_slice(&fs::read(&receipt_path).unwrap()).unwrap();
        if current.serving {
            assert_eq!(current.host_id, receipt.host_id);
            assert!(journal.is_file());
            break;
        }
        assert!(
            Instant::now() < deadline,
            "candidate never confirmed that it was serving"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}
