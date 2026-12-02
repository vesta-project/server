//! Tiny, stable Host update coordinator (`vesta-updater`).
//!
//! Responsibilities (intentionally narrow so this binary almost never changes):
//! 1. Re-verify Ed25519 signature, SHA-256 hashes, and anti-rollback floor against
//!    its own pinned/root-owned trust state before touching any active release.
//! 2. Install verified payloads into immutable `releases/<ver>/`.
//! 3. Stop ONLY `vesta-agent` (never touching `vesta-supervisor` or live games).
//! 4. Snapshot `host.db` + server DBs, flip `current` pointer, run readiness trial
//!    (requiring reattachment to every previously live supervisor generation), and
//!    automatically roll back + restore DB snapshots on any failure.
//!
//! Modes:
//! - `vesta-updater apply --request <json> --install-root <dir> --state-dir <dir> --systemd-unit <unit>` (Linux)
//! - `vesta-updater status --install-root <dir> --state-dir <dir>`
//! - `vesta-updater run --install-root <dir> --host-config <host.toml> --state-dir <dir>` (Windows/portable runner)
//! - `vesta-updater serve-socket --socket <path> --install-root <dir> --state-dir <dir> [--systemd-unit <unit>]` (Linux systemd socket helper)
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Child, Command, ExitCode, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use vesta_update::{
    CutoverRequest, ReleaseLayout, UpdaterRuntime, UpdaterState, confirm_activation,
    confirm_recovery, ensure_no_pending_cutover, execute_cutover, load_updater_state,
    provision_updater_state, restore_recovery_pointer, trust_installed_bundle,
};
#[cfg(target_os = "linux")]
mod linux_socket;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    match dispatch(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("vesta-updater: {msg}");
            ExitCode::FAILURE
        }
    }
}

fn flag_value(args: &[String], flag: &str) -> Option<String> {
    args.windows(2).find(|w| w[0] == flag).map(|w| w[1].clone())
}

fn require_path(args: &[String], flag: &str) -> Result<PathBuf, String> {
    flag_value(args, flag)
        .map(PathBuf::from)
        .ok_or_else(|| format!("missing required argument {flag}"))
}

fn dispatch(args: &[String]) -> Result<(), String> {
    let Some(cmd) = args.first().map(String::as_str) else {
        return Err(
            "usage: vesta-updater <apply|status|run|serve-socket|provision-trust|restore-recovery-pointer|confirm-recovery|confirm-activation> [options]".into(),
        );
    };
    let rest = &args[1..];
    match cmd {
        "provision-trust" => {
            let state_dir = require_path(rest, "--state-dir")?;
            let trust = if let Some(bundle) = flag_value(rest, "--bundle-dir") {
                let install_root = require_path(rest, "--install-root")?;
                let key = flag_value(rest, "--release-key")
                    .ok_or("missing required argument --release-key")?;
                trust_installed_bundle(
                    &ReleaseLayout::new(install_root),
                    bundle.into(),
                    key,
                    now_ms(),
                )?
            } else {
                let descriptor = require_path(rest, "--descriptor")?;
                let bytes =
                    fs::read(descriptor).map_err(|_| "updater_trust_descriptor_unreadable")?;
                serde_json::from_slice(&bytes).map_err(|_| "updater_trust_descriptor_invalid")?
            };
            provision_trust(&state_dir, trust)
        }
        #[cfg(target_os = "linux")]
        "check-agent-start" => {
            let state_dir = require_path(rest, "--state-dir")?;
            check_agent_start(
                &state_dir,
                env::var("VESTA_UPDATE_CONTROLLED_START").as_deref() == Ok("1"),
            )
        }
        "restore-recovery-pointer" | "confirm-recovery" | "confirm-activation" => {
            let install_root = require_path(rest, "--install-root")?;
            let state_dir = require_path(rest, "--state-dir")?;
            #[cfg(target_os = "linux")]
            if state_dir.starts_with("/var/lib/vesta-updater") {
                linux_socket::validate_trust_directory(&state_dir)?;
            }
            let layout = ReleaseLayout::new(install_root);
            if cmd == "restore-recovery-pointer" {
                restore_recovery_pointer(&layout, &state_dir)?;
                #[cfg(target_os = "linux")]
                if state_dir == Path::new("/var/lib/vesta-updater") {
                    let unit = flag_value(rest, "--systemd-unit")
                        .unwrap_or_else(|| "vesta.service".into());
                    let dir = trial_dropin_dir(&unit)?;
                    clear_trial_dropin(&dir)?;
                }
                return Ok(());
            }
            if cmd == "confirm-activation" {
                let version = flag_value(rest, "--activated-version")
                    .ok_or("missing required argument --activated-version")?;
                return confirm_activation(&layout, &state_dir, &version);
            }
            let version = flag_value(rest, "--restored-version")
                .ok_or("missing required argument --restored-version")?;
            confirm_recovery(&layout, &state_dir, &version)
        }
        "status" => {
            let install_root = require_path(rest, "--install-root")?;
            let state_dir = require_path(rest, "--state-dir")?;
            let layout = ReleaseLayout::new(install_root);
            let current = layout.current()?;
            let previous = layout.previous()?;
            let state = load_updater_state(&state_dir)?;
            let out = serde_json::json!({
                "current": current,
                "previous": previous,
                "outcome": state.as_ref().and_then(|s| s.last_outcome.clone()),
                "transactionPending": ensure_no_pending_cutover(&state_dir).is_err(),
                "sequenceFloor": state.as_ref().map(|s| s.sequence_floor),
                "channel": state.as_ref().map(|s| s.channel.clone()),
            });
            println!("{}", serde_json::to_string_pretty(&out).unwrap());
            Ok(())
        }
        #[cfg(not(target_os = "linux"))]
        "apply" => Err("update_requires_supervised_runner".into()),
        #[cfg(target_os = "linux")]
        "apply" => {
            let request_path = require_path(rest, "--request")?;
            let install_root = require_path(rest, "--install-root")?;
            let state_dir = require_path(rest, "--state-dir")?;
            let systemd_unit = flag_value(rest, "--systemd-unit")
                .ok_or("update_requires_supervised_runner_or_systemd_unit")?;
            let timeout_secs: u64 = flag_value(rest, "--trial-timeout-secs")
                .and_then(|v| v.parse().ok())
                .unwrap_or(15);

            let bytes =
                fs::read(&request_path).map_err(|_| "cutover_request_unreadable".to_owned())?;
            let req: CutoverRequest =
                serde_json::from_slice(&bytes).map_err(|_| "cutover_request_invalid".to_owned())?;
            let layout = ReleaseLayout::new(install_root);

            linux_socket::validate_trust_directory(&state_dir)?;
            let mut rt = SystemdRuntime {
                unit: systemd_unit,
                state_dir: state_dir.clone(),
                dropin_dir: None,
            };
            let outcome = execute_cutover(
                &layout,
                &state_dir,
                &req,
                &mut rt,
                Duration::from_secs(timeout_secs),
                now_ms(),
            )?;
            println!("{}", serde_json::to_string(&outcome).unwrap());
            if outcome.state == "completed" {
                Ok(())
            } else {
                Err(outcome
                    .reason
                    .unwrap_or_else(|| "update_rolled_back".into()))
            }
        }
        "run" => {
            let install_root = require_path(rest, "--install-root")?;
            let host_config = require_path(rest, "--host-config")?;
            let state_dir = require_path(rest, "--state-dir")?;
            let timeout_secs: u64 = flag_value(rest, "--trial-timeout-secs")
                .and_then(|v| v.parse().ok())
                .unwrap_or(15);
            run_supervised_loop(
                &install_root,
                &host_config,
                &state_dir,
                Duration::from_secs(timeout_secs),
            )
        }
        #[cfg(target_os = "linux")]
        "serve-socket" => {
            let socket_path = require_path(rest, "--socket")?;
            let install_root = require_path(rest, "--install-root")?;
            let state_dir = require_path(rest, "--state-dir")?;
            let unit = flag_value(rest, "--systemd-unit").unwrap_or_else(|| "vesta.service".into());
            let timeout_secs: u64 = flag_value(rest, "--trial-timeout-secs")
                .and_then(|v| v.parse().ok())
                .unwrap_or(15);
            serve_linux_socket(
                &socket_path,
                &install_root,
                &state_dir,
                &unit,
                Duration::from_secs(timeout_secs),
            )
        }
        _ => Err(format!("unknown subcommand: {cmd}")),
    }
}

/// Called by the verified installer or a local operator with an independent pin.
fn provision_trust(state_dir: &Path, trust: UpdaterState) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        linux_socket::validate_state_path(state_dir, true)?;
        let state_path = state_dir.join("updater-state.json");
        if !matches!(fs::symlink_metadata(state_path), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
        {
            linux_socket::validate_trust_directory(state_dir)?;
        }
    }
    provision_updater_state(state_dir, trust)
}

/// Windows/portable runner: launches the active `releases/<ver>/vesta-agent` without
/// trapping it in a non-breakaway Job Object, watches for `<data-root>/updates/apply-request.json`,
/// and executes verified hot-swap + automatic rollback seamlessly.
fn run_supervised_loop(
    install_root: &Path,
    host_config: &Path,
    state_dir: &Path,
    trial_timeout: Duration,
) -> Result<(), String> {
    ensure_no_pending_cutover(state_dir)?;
    let layout = ReleaseLayout::new(install_root);
    layout.cleanup_old_updater();
    let data_root = host_config
        .parent()
        .ok_or("host_config_missing_parent")?
        .to_path_buf();
    let trigger_file = data_root.join("updates").join("apply-request.json");
    let response_file = data_root.join("updates").join("apply-result.json");

    let mut rt = ChildProcessRuntime {
        host_config: host_config.to_path_buf(),
        child: None,
    };

    let active_exe = layout.active_agent_executable()?;
    rt.start_restored_agent(&active_exe)?;

    loop {
        if trigger_file.is_file()
            && let Ok(bytes) = fs::read(&trigger_file)
        {
            let _ = fs::remove_file(&trigger_file);
            if let Ok(req) = serde_json::from_slice::<CutoverRequest>(&bytes) {
                let result =
                    execute_cutover(&layout, state_dir, &req, &mut rt, trial_timeout, now_ms());
                if let Ok(payload) = match &result {
                    Ok(outcome) => serde_json::to_vec_pretty(outcome),
                    Err(err) => serde_json::to_vec_pretty(&serde_json::json!({
                        "state": "failed",
                        "reason": err,
                        "updatedAtMs": now_ms(),
                    })),
                } {
                    let _ = fs::write(&response_file, payload);
                }
                if let Err(recovery) = ensure_no_pending_cutover(state_dir) {
                    // Keep ownership until the child exits, including after a transient stop error.
                    while let Err(error) = rt.stop_agent() {
                        eprintln!("updater_recovery_waiting_for_agent_stop: {error}");
                        std::thread::sleep(Duration::from_secs(1));
                    }
                    return Err(recovery);
                }
            }
        }

        if let Some(child) = rt.child.as_mut() {
            match child.try_wait() {
                Ok(Some(status)) => {
                    if status.success() && !trigger_file.is_file() {
                        // Clean operator-initiated shutdown.
                        return Ok(());
                    }
                    // Unexpected crash: restart active release after short backoff.
                    std::thread::sleep(Duration::from_secs(2));
                    let exe = layout.active_agent_executable()?;
                    rt.start_restored_agent(&exe)?;
                }
                Ok(None) => {}
                Err(_) => return Err("agent_wait_failed".into()),
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Process-backed runtime (used on Windows `vesta-updater.exe run` and cross-platform tests).
/// Never assigns `vesta-agent` to a non-breakaway Job Object so `vesta-supervisor` can break away.
struct ChildProcessRuntime {
    host_config: PathBuf,
    child: Option<Child>,
}

trait StoppableChild {
    fn has_exited(&mut self) -> std::io::Result<bool>;
    fn kill_child(&mut self) -> std::io::Result<()>;
    fn wait_child(&mut self) -> std::io::Result<()>;
}

impl StoppableChild for Child {
    fn has_exited(&mut self) -> std::io::Result<bool> {
        self.try_wait().map(|status| status.is_some())
    }
    fn kill_child(&mut self) -> std::io::Result<()> {
        self.kill()
    }
    fn wait_child(&mut self) -> std::io::Result<()> {
        self.wait().map(|_| ())
    }
}

fn stop_child(child: &mut impl StoppableChild) -> Result<(), String> {
    if child.has_exited().map_err(|_| "agent_wait_failed")? {
        return Ok(());
    }
    if child.kill_child().is_err() {
        // A fresh observation must prove the process exited in the kill race.
        return match child.has_exited() {
            Ok(true) => Ok(()),
            _ => Err("agent_kill_failed".into()),
        };
    }
    child.wait_child().map_err(|_| "agent_wait_failed".into())
}

#[cfg(test)]
mod child_stop_tests {
    use super::*;
    use std::collections::VecDeque;

    #[cfg(target_os = "linux")]
    #[test]
    fn restored_child_must_answer_the_configured_host_status_probe() {
        use std::os::unix::fs::PermissionsExt;
        let fixture = tempfile::tempdir().unwrap();
        let state = fixture.path();
        let agent = state.join("fixture-agent");
        fs::write(&agent, b"#!/bin/sh\nif [ \"$1\" = host ]; then exec /bin/sleep 10; fi\n[ \"$1\" = host-status ] && [ \"$2\" = --json ] && [ \"$3\" = --state ] && [ -f \"$4/serving\" ]\n").unwrap();
        fs::set_permissions(&agent, fs::Permissions::from_mode(0o700)).unwrap();
        let mut runtime = ChildProcessRuntime {
            host_config: state.join("host.toml"),
            child: None,
        };
        runtime.start_restored_agent(&agent).unwrap();
        let unavailable = runtime.verify_restored_agent(&agent, state, Duration::from_millis(200));
        fs::write(state.join("serving"), b"").unwrap();
        let available = runtime.verify_restored_agent(&agent, state, Duration::from_secs(2));
        runtime.stop_agent().unwrap();
        assert_eq!(unavailable.unwrap_err(), "restored_agent_probe_timeout");
        assert_eq!(available, Ok(()));
    }

    struct FakeChild {
        observations: VecDeque<std::io::Result<bool>>,
        kill_fails: bool,
        wait_fails: bool,
        kills: usize,
        waits: usize,
    }
    impl StoppableChild for FakeChild {
        fn has_exited(&mut self) -> std::io::Result<bool> {
            self.observations.pop_front().unwrap()
        }
        fn kill_child(&mut self) -> std::io::Result<()> {
            self.kills += 1;
            if self.kill_fails {
                Err(std::io::Error::other("kill"))
            } else {
                Ok(())
            }
        }
        fn wait_child(&mut self) -> std::io::Result<()> {
            self.waits += 1;
            if self.wait_fails {
                Err(std::io::Error::other("wait"))
            } else {
                Ok(())
            }
        }
    }
    fn child(
        observations: Vec<std::io::Result<bool>>,
        kill_fails: bool,
        wait_fails: bool,
    ) -> FakeChild {
        FakeChild {
            observations: observations.into(),
            kill_fails,
            wait_fails,
            kills: 0,
            waits: 0,
        }
    }
    #[test]
    fn stop_requires_observed_exit_and_propagates_errors() {
        let mut exited = child(vec![Ok(true)], false, false);
        assert_eq!(stop_child(&mut exited), Ok(()));
        assert_eq!((exited.kills, exited.waits), (0, 0));
        let mut running = child(vec![Ok(false)], false, false);
        assert_eq!(stop_child(&mut running), Ok(()));
        assert_eq!((running.kills, running.waits), (1, 1));
        let mut race = child(vec![Ok(false), Ok(true)], true, false);
        assert_eq!(stop_child(&mut race), Ok(()));
        let mut kill = child(vec![Ok(false), Ok(false)], true, false);
        assert_eq!(stop_child(&mut kill).unwrap_err(), "agent_kill_failed");
        let mut wait = child(vec![Ok(false)], false, true);
        assert_eq!(stop_child(&mut wait).unwrap_err(), "agent_wait_failed");
        let mut observe = child(vec![Err(std::io::Error::other("observe"))], false, false);
        assert_eq!(stop_child(&mut observe).unwrap_err(), "agent_wait_failed");
        assert_eq!(observe.kills, 0);
    }
}

impl UpdaterRuntime for ChildProcessRuntime {
    fn stop_agent(&mut self) -> Result<(), String> {
        if let Some(child) = self.child.as_mut() {
            stop_child(child)?;
        }
        self.child = None;
        Ok(())
    }

    fn start_candidate_agent(
        &mut self,
        agent_exe: &Path,
        trial_file: &Path,
        trial_token: &str,
        state_dir: &Path,
    ) -> Result<(), String> {
        let child = Command::new(agent_exe)
            .arg("host")
            .arg(&self.host_config)
            .env("VESTA_UPDATE_TRIAL_FILE", trial_file)
            .env("VESTA_UPDATE_TRIAL_TOKEN", trial_token)
            .env("VESTA_UPDATE_TRIAL_STATE_DIR", state_dir)
            .stdin(Stdio::null())
            .spawn()
            .map_err(|_| "candidate_spawn_failed".to_owned())?;
        self.child = Some(child);
        Ok(())
    }

    fn start_restored_agent(&mut self, agent_exe: &Path) -> Result<(), String> {
        let child = Command::new(agent_exe)
            .arg("host")
            .arg(&self.host_config)
            .stdin(Stdio::null())
            .spawn()
            .map_err(|_| "restored_agent_spawn_failed".to_owned())?;
        self.child = Some(child);
        Ok(())
    }

    fn verify_restored_agent(
        &mut self,
        agent: &Path,
        state: &Path,
        timeout: Duration,
    ) -> Result<(), String> {
        probe_restored_agent(self, agent, state, timeout)
    }

    fn candidate_exited(&mut self) -> Result<Option<i32>, String> {
        let child = self.child.as_mut().ok_or("agent_process_unavailable")?;
        child
            .try_wait()
            .map(|status| status.map(|status| status.code().unwrap_or(-1)))
            .map_err(|_| "agent_wait_failed".into())
    }
}

fn probe_restored_agent(
    runtime: &mut dyn UpdaterRuntime,
    agent: &Path,
    state: &Path,
    timeout: Duration,
) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(code) = runtime.candidate_exited()? {
            return Err(format!("restored_agent_exited:{code}"));
        }
        let mut probe = Command::new(agent)
            .args(["host-status", "--json", "--state"])
            .arg(state)
            .env_remove("VESTA_INSTALLATION_ROOT")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| "restored_agent_probe_spawn_failed")?;
        loop {
            match probe.try_wait() {
                Ok(Some(status)) if status.success() => {
                    return match runtime.candidate_exited()? {
                        Some(code) => Err(format!("restored_agent_exited:{code}")),
                        None => Ok(()),
                    };
                }
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(50))
                }
                Ok(None) => {
                    stop_child(&mut probe)?;
                    return Err("restored_agent_probe_timeout".into());
                }
                Err(_) => {
                    stop_child(&mut probe)?;
                    return Err("restored_agent_probe_wait_failed".into());
                }
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err("restored_agent_probe_timeout".into())
}

/// Linux systemd runtime: stops/starts `vesta.service` (`KillMode=process`, `SendSIGKILL=no`)
/// so detached `vesta-supervisor` + Minecraft Java processes are never signalled.
#[cfg(target_os = "linux")]
struct SystemdRuntime {
    unit: String,
    state_dir: PathBuf,
    dropin_dir: Option<PathBuf>,
}

#[cfg(target_os = "linux")]
fn check_agent_start(state_dir: &Path, controlled_start: bool) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    if !controlled_start {
        return ensure_no_pending_cutover(state_dir);
    }
    let path = state_dir.join("agent-start.lock");
    let lock_meta =
        fs::symlink_metadata(&path).map_err(|_| "updater_controlled_start_not_active")?;
    let state_meta =
        fs::symlink_metadata(state_dir).map_err(|_| "updater_controlled_start_not_active")?;
    if !lock_meta.is_file()
        || lock_meta.mode() & 0o077 != 0
        || !state_meta.is_dir()
        || state_meta.mode() & 0o022 != 0
        || state_meta.uid() != lock_meta.uid()
    {
        return Err("updater_controlled_start_not_active".into());
    }
    let lock = fs::File::open(path).map_err(|_| "updater_controlled_start_not_active")?;
    match lock.try_lock_shared() {
        Err(std::fs::TryLockError::WouldBlock) => Ok(()),
        _ => Err("updater_controlled_start_not_active".into()),
    }
}

#[cfg(target_os = "linux")]
fn lock_agent_start(state_dir: &Path) -> Result<fs::File, String> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let unavailable = |_| "updater_agent_start_lock_unavailable";
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .truncate(false)
        .open(state_dir.join("agent-start.lock"))
        .map_err(unavailable)?;
    lock.set_permissions(fs::Permissions::from_mode(0o600))
        .map_err(unavailable)?;
    lock.try_lock()
        .map_err(|_| "updater_agent_start_lock_unavailable")?;
    Ok(lock)
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn stale_controlled_start_cannot_bypass_recovery() {
    let state = tempfile::tempdir().unwrap();
    let state = state.path();
    fs::write(state.join("transaction.json"), b"{}").unwrap();
    assert!(check_agent_start(state, false).is_err());
    let started = lock_agent_start(state).unwrap();
    assert!(check_agent_start(state, true).is_ok());
    use std::os::unix::fs::PermissionsExt;
    started
        .set_permissions(fs::Permissions::from_mode(0o640))
        .unwrap();
    assert!(
        check_agent_start(state, true).is_err(),
        "a group-accessible held lock grants no authority"
    );
    drop(started);
    assert_eq!(
        check_agent_start(state, true).unwrap_err(),
        "updater_controlled_start_not_active"
    );
    fs::remove_file(state.join("transaction.json")).unwrap();
    assert!(check_agent_start(state, false).is_ok());
    assert!(check_agent_start(state, true).is_err());
}

#[cfg(target_os = "linux")]
fn trial_dropin_dir(unit: &str) -> Result<PathBuf, String> {
    if !unit.ends_with(".service")
        || !unit
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-@".contains(&byte))
    {
        return Err("systemd_unit_invalid".into());
    }
    Ok(Path::new("/run/systemd/system").join(format!("{unit}.d")))
}

#[cfg(target_os = "linux")]
fn clear_trial_dropin(dir: &Path) -> Result<(), String> {
    match fs::remove_file(dir.join("99-vesta-update-trial.conf")) {
        Ok(()) => (),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
        Err(_) => return Err("systemd_trial_dropin_remove_failed".into()),
    }
    reload_systemd()
}

#[cfg(target_os = "linux")]
impl SystemdRuntime {
    fn controlled_start(&mut self, trial_settings: &str) -> Result<(), String> {
        let dir = trial_dropin_dir(&self.unit)?;
        fs::create_dir_all(&dir).map_err(|_| "systemd_dropin_create_failed")?;
        let conf = format!(
            "[Service]\nEnvironment=VESTA_UPDATE_CONTROLLED_START=1\nRestart=no\n{trial_settings}"
        );
        self.dropin_dir = Some(dir.clone());
        fs::write(dir.join("99-vesta-update-trial.conf"), conf)
            .map_err(|_| "systemd_dropin_write_failed")?;
        reload_systemd()?;
        let _lock = lock_agent_start(&self.state_dir)?;
        let status = Command::new("systemctl")
            .args(["start", &self.unit])
            .status()
            .map_err(|_| "systemctl_start_failed")?;
        if !status.success() || self.candidate_exited()?.is_some() {
            return Err("systemctl_start_nonzero".into());
        }
        Ok(())
    }

    fn clear_trial_dropin(&mut self) -> Result<(), String> {
        if let Some(dir) = &self.dropin_dir {
            clear_trial_dropin(dir)?;
            self.dropin_dir = None;
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
fn reload_systemd() -> Result<(), String> {
    let status = Command::new("systemctl")
        .arg("daemon-reload")
        .status()
        .map_err(|_| "systemd_daemon_reload_failed")?;
    if !status.success() {
        return Err("systemd_daemon_reload_failed".into());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
impl Drop for SystemdRuntime {
    fn drop(&mut self) {
        let _ = self.clear_trial_dropin();
    }
}

#[cfg(target_os = "linux")]
impl UpdaterRuntime for SystemdRuntime {
    fn trial_receipt_path(&self, _state_dir: &Path) -> Result<PathBuf, String> {
        let directory = Path::new("/run/vesta-updater-trials");
        linux_socket::validate_state_path(directory, true)?;
        if !directory.exists() {
            fs::create_dir(directory).map_err(|_| "updater_trial_dir_failed")?;
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(directory, fs::Permissions::from_mode(0o755))
                .map_err(|_| "updater_trial_dir_permissions_failed")?;
        }
        Ok(directory.join(format!("trial-{}.json", std::process::id())))
    }

    fn stop_agent(&mut self) -> Result<(), String> {
        let status = Command::new("systemctl")
            .args(["stop", &self.unit])
            .status()
            .map_err(|_| "systemctl_stop_failed".to_owned())?;
        if status.success() {
            self.clear_trial_dropin()
        } else {
            Err("systemctl_stop_nonzero".into())
        }
    }

    fn start_candidate_agent(
        &mut self,
        _agent_exe: &Path,
        trial_file: &Path,
        trial_token: &str,
        state_dir: &Path,
    ) -> Result<(), String> {
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(trial_file)
                .map_err(|_| "updater_trial_file_create_failed")?;
            let status = Command::new("chgrp")
                .args(["--", "vesta"])
                .arg(trial_file)
                .status()
                .map_err(|_| "updater_trial_group_failed")?;
            if !status.success() {
                return Err("updater_trial_group_failed".into());
            }
            fs::set_permissions(trial_file, fs::Permissions::from_mode(0o660))
                .map_err(|_| "updater_trial_file_permissions_failed")?;
        }
        let conf = format!(
            "Environment=VESTA_UPDATE_TRIAL_FILE={}\nEnvironment=VESTA_UPDATE_TRIAL_TOKEN={}\nEnvironment=VESTA_UPDATE_TRIAL_STATE_DIR={}\nEnvironment=VESTA_UPDATE_TRIAL_PRECREATED=1\nReadWritePaths={}\n",
            trial_file.display(),
            trial_token,
            state_dir.display(),
            trial_file.display(),
        );
        self.controlled_start(&conf)
    }

    fn start_restored_agent(&mut self, _agent_exe: &Path) -> Result<(), String> {
        self.controlled_start("")?;
        self.clear_trial_dropin()
    }

    fn finish_trial(&mut self) -> Result<(), String> {
        self.clear_trial_dropin()
    }

    fn verify_restored_agent(
        &mut self,
        agent: &Path,
        state: &Path,
        timeout: Duration,
    ) -> Result<(), String> {
        probe_restored_agent(self, agent, state, timeout)
    }

    fn candidate_exited(&mut self) -> Result<Option<i32>, String> {
        let output = Command::new("systemctl")
            .args(["is-active", "--quiet", &self.unit])
            .status()
            .map_err(|_| "systemctl_agent_observation_failed")?;
        match output.code() {
            Some(0) => Ok(None),
            Some(3 | 4) => Ok(output.code()),
            _ => Err("systemctl_agent_observation_failed".into()),
        }
    }
}

#[cfg(target_os = "linux")]
fn serve_linux_socket(
    socket_path: &Path,
    install_root: &Path,
    state_dir: &Path,
    unit: &str,
    trial_timeout: Duration,
) -> Result<(), String> {
    use std::io::{Read, Write};
    let listener = linux_socket::from_systemd(socket_path)?;
    linux_socket::validate_trust_directory(state_dir)?;
    let layout = ReleaseLayout::new(install_root);

    let (mut stream, _) = listener
        .accept()
        .map_err(|_| "updater_socket_accept_failed")?;
    linux_socket::require_root_peer(&stream)?;
    {
        const MAX_REQUEST: usize = 256 * 1024;
        let mut buf = Vec::new();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .map_err(|_| "updater_socket_timeout_failed")?;
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .map_err(|_| "updater_socket_timeout_failed")?;
        (&mut stream)
            .take((MAX_REQUEST + 1) as u64)
            .read_to_end(&mut buf)
            .map_err(|_| "updater_socket_read_failed")?;
        if buf.len() > MAX_REQUEST {
            return Err("cutover_request_too_large".into());
        }
        let reply = match serde_json::from_slice::<CutoverRequest>(&buf) {
            Ok(req) => {
                let mut rt = SystemdRuntime {
                    unit: unit.to_owned(),
                    state_dir: state_dir.to_owned(),
                    dropin_dir: None,
                };
                match execute_cutover(&layout, state_dir, &req, &mut rt, trial_timeout, now_ms()) {
                    Ok(outcome) => serde_json::to_vec(&outcome).unwrap_or_default(),
                    Err(err) => serde_json::to_vec(&serde_json::json!({
                        "state": "failed",
                        "reason": err,
                    }))
                    .unwrap_or_default(),
                }
            }
            Err(_) => serde_json::to_vec(&serde_json::json!({
                "state": "failed",
                "reason": "cutover_request_invalid",
            }))
            .unwrap_or_default(),
        };
        stream
            .write_all(&reply)
            .map_err(|_| "updater_socket_reply_failed")?;
    }
    Ok(())
}
