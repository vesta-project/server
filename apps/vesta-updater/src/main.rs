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
//! - `vesta-updater apply --request <json> --install-root <dir> --state-dir <dir> [--host-config <host.toml>] [--systemd-unit <unit>] [--trial-timeout-secs 15]`
//! - `vesta-updater status --install-root <dir> --state-dir <dir>`
//! - `vesta-updater run --install-root <dir> --host-config <host.toml> --state-dir <dir>` (Windows/portable runner)
//! - `vesta-updater serve-socket --socket <path> --install-root <dir> --state-dir <dir> [--systemd-unit <unit>]` (Linux systemd socket helper)
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Child, Command, ExitCode, Stdio},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use vesta_update::{
    CutoverRequest, ReleaseLayout, UpdaterRuntime, UpdaterState, execute_cutover,
    load_updater_state, save_updater_state,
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
            "usage: vesta-updater <apply|status|run|serve-socket|provision-trust> [options]".into(),
        );
    };
    let rest = &args[1..];
    match cmd {
        "provision-trust" => {
            let state_dir = require_path(rest, "--state-dir")?;
            let descriptor = require_path(rest, "--descriptor")?;
            provision_trust(&state_dir, &descriptor)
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
                "sequenceFloor": state.as_ref().map(|s| s.sequence_floor),
                "channel": state.as_ref().map(|s| s.channel.clone()),
            });
            println!("{}", serde_json::to_string_pretty(&out).unwrap());
            Ok(())
        }
        "apply" => {
            let request_path = require_path(rest, "--request")?;
            let install_root = require_path(rest, "--install-root")?;
            let state_dir = require_path(rest, "--state-dir")?;
            let host_config = flag_value(rest, "--host-config").map(PathBuf::from);
            let systemd_unit = flag_value(rest, "--systemd-unit");
            let timeout_secs: u64 = flag_value(rest, "--trial-timeout-secs")
                .and_then(|v| v.parse().ok())
                .unwrap_or(15);

            let bytes =
                fs::read(&request_path).map_err(|_| "cutover_request_unreadable".to_owned())?;
            let req: CutoverRequest =
                serde_json::from_slice(&bytes).map_err(|_| "cutover_request_invalid".to_owned())?;
            let layout = ReleaseLayout::new(install_root);

            let outcome = if let Some(unit) = systemd_unit {
                #[cfg(target_os = "linux")]
                linux_socket::validate_trust_directory(&state_dir)?;
                let mut rt = SystemdRuntime {
                    unit,
                    dropin_dir: None,
                };
                execute_cutover(
                    &layout,
                    &state_dir,
                    &req,
                    &mut rt,
                    Duration::from_secs(timeout_secs),
                    now_ms(),
                )?
            } else {
                let host_config = host_config.ok_or("missing --host-config or --systemd-unit")?;
                let mut rt = ChildProcessRuntime {
                    host_config,
                    child: None,
                };
                let outcome = execute_cutover(
                    &layout,
                    &state_dir,
                    &req,
                    &mut rt,
                    Duration::from_secs(timeout_secs),
                    now_ms(),
                )?;
                // Intentionally detach the live healthy/restored child process on exit.
                std::mem::forget(rt.child.take());
                outcome
            };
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
fn provision_trust(state_dir: &Path, descriptor: &Path) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        linux_socket::validate_state_path(state_dir, true)?;
        let state_path = state_dir.join("updater-state.json");
        if !matches!(fs::symlink_metadata(state_path), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
        {
            linux_socket::validate_trust_directory(state_dir)?;
        }
    }
    let bytes = fs::read(descriptor).map_err(|_| "updater_trust_descriptor_unreadable")?;
    let mut trust: UpdaterState =
        serde_json::from_slice(&bytes).map_err(|_| "updater_trust_descriptor_invalid")?;
    if trust.schema != 1 || trust.last_outcome.is_some() {
        return Err("updater_trust_descriptor_invalid".into());
    }
    vesta_update::Trust::new(&trust.release_key, &trust.channel, trust.last_seen_ms)?;
    if let Some(existing) = load_updater_state(state_dir)? {
        if existing.schema != 1
            || !existing
                .release_key
                .eq_ignore_ascii_case(&trust.release_key)
            || existing.channel != trust.channel
        {
            return Err("updater_trust_conflicts_with_provisioned_state".into());
        }
        trust.sequence_floor = trust.sequence_floor.max(existing.sequence_floor);
        trust.last_seen_ms = trust.last_seen_ms.max(existing.last_seen_ms);
        trust.last_outcome = existing.last_outcome;
    }
    save_updater_state(state_dir, &trust)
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

impl UpdaterRuntime for ChildProcessRuntime {
    fn stop_agent(&mut self) -> Result<(), String> {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        Ok(())
    }

    fn start_candidate_agent(
        &mut self,
        agent_exe: &Path,
        trial_file: &Path,
        trial_token: &str,
    ) -> Result<(), String> {
        let child = Command::new(agent_exe)
            .arg("host")
            .arg(&self.host_config)
            .env("VESTA_UPDATE_TRIAL_FILE", trial_file)
            .env("VESTA_UPDATE_TRIAL_TOKEN", trial_token)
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

    fn candidate_exited(&mut self) -> Option<i32> {
        let child = self.child.as_mut()?;
        match child.try_wait() {
            Ok(Some(status)) => Some(status.code().unwrap_or(-1)),
            _ => None,
        }
    }
}

/// Linux systemd runtime: stops/starts `vesta.service` (`KillMode=process`, `SendSIGKILL=no`)
/// so detached `vesta-supervisor` + Minecraft Java processes are never signalled.
struct SystemdRuntime {
    unit: String,
    dropin_dir: Option<PathBuf>,
}

impl SystemdRuntime {
    fn clear_trial_dropin(&mut self) {
        if let Some(dir) = self.dropin_dir.take() {
            let _ = fs::remove_file(dir.join("99-vesta-update-trial.conf"));
            let _ = Command::new("systemctl").arg("daemon-reload").status();
        }
    }
}

impl Drop for SystemdRuntime {
    fn drop(&mut self) {
        self.clear_trial_dropin();
    }
}

impl UpdaterRuntime for SystemdRuntime {
    fn stop_agent(&mut self) -> Result<(), String> {
        self.clear_trial_dropin();
        let status = Command::new("systemctl")
            .args(["stop", &self.unit])
            .status()
            .map_err(|_| "systemctl_stop_failed".to_owned())?;
        if status.success() {
            Ok(())
        } else {
            Err("systemctl_stop_nonzero".into())
        }
    }

    fn start_candidate_agent(
        &mut self,
        _agent_exe: &Path,
        trial_file: &Path,
        trial_token: &str,
    ) -> Result<(), String> {
        let dropin_dir = PathBuf::from(format!("/run/systemd/system/{}.d", self.unit));
        fs::create_dir_all(&dropin_dir).map_err(|_| "systemd_dropin_create_failed")?;
        let conf = format!(
            "[Service]\nEnvironment=VESTA_UPDATE_TRIAL_FILE={}\nEnvironment=VESTA_UPDATE_TRIAL_TOKEN={}\n",
            trial_file.display(),
            trial_token
        );
        fs::write(dropin_dir.join("99-vesta-update-trial.conf"), conf)
            .map_err(|_| "systemd_dropin_write_failed")?;
        self.dropin_dir = Some(dropin_dir);
        let _ = Command::new("systemctl").arg("daemon-reload").status();
        let status = Command::new("systemctl")
            .args(["start", &self.unit])
            .status()
            .map_err(|_| "systemctl_start_failed".to_owned())?;
        if status.success() {
            Ok(())
        } else {
            Err("systemctl_start_nonzero".into())
        }
    }

    fn start_restored_agent(&mut self, _agent_exe: &Path) -> Result<(), String> {
        self.clear_trial_dropin();
        let status = Command::new("systemctl")
            .args(["start", &self.unit])
            .status()
            .map_err(|_| "systemctl_restore_failed".to_owned())?;
        if status.success() {
            Ok(())
        } else {
            Err("systemctl_restore_nonzero".into())
        }
    }

    fn candidate_exited(&mut self) -> Option<i32> {
        let output = Command::new("systemctl")
            .args(["is-active", "--quiet", &self.unit])
            .status()
            .ok()?;
        if !output.success() { Some(1) } else { None }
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
