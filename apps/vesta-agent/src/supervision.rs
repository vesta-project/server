//! Agent side of `[process] supervision = "separate"`: find or start the per-server
//! supervisor, bind to it by launch-definition identity, and release it when idle.
//! The agent never launches the game itself in this mode and never stops it on exit.
#![allow(
    dead_code,
    reason = "attach/Release were serve-path helpers; Host still uses open_managed/observe/release"
)]
use crate::local_files::Result;
use std::{ffi::OsStr, path::Path, sync::Arc, time::Duration};
use vesta_control::{config::HostConfiguration, host::supervised_launch};
use vesta_state::StateDirectory;
use vesta_supervisor::{RemoteProcess, SupervisorClient, wire};

pub struct Attached {
    pub remote: RemoteProcess,
    pub state: StateDirectory,
}

pub fn attach(config: &HostConfiguration, source: &Path, base: &Path) -> Result<Attached> {
    attach_inner(config, source, base, false)
}

pub fn open_managed(config: &HostConfiguration) -> Result<RemoteProcess> {
    let mut attached = attach_inner(config, config.source(), config.base(), true)?;
    let (source, base) = (config.source().to_owned(), config.base().to_owned());
    attached
        .remote
        .manage_lifetime(move |client| spawn(client, &source, &base, true));
    Ok(attached.remote)
}

/// Prove the running generation without spawning, reconfiguring or releasing a supervisor.
pub fn observe_managed(config: &HostConfiguration) -> Result<Option<wire::Hello>> {
    let launch = supervised_launch(config).map_err(|error| error.code())?;
    let client = SupervisorClient::new(&launch.state)?;
    let Some(hello) = vesta_supervisor::probe(&client)? else {
        return Ok(None);
    };
    if hello.state != launch.state.path().to_string_lossy()
        || hello.launch_identity != launch.identity
    {
        return Err("host_supervisor_binding_mismatch");
    }
    wire::snapshot_from_wire(&hello.snapshot)?;
    Ok(Some(hello))
}

fn spawn(
    client: &SupervisorClient,
    source: &Path,
    base: &Path,
    managed: bool,
) -> Result<wire::Hello> {
    let executable = std::env::current_exe()
        .map_err(|_| "supervisor_executable_unavailable")?
        .with_file_name(format!("vesta-supervisor{}", std::env::consts::EXE_SUFFIX));
    let mut args = vec![
        OsStr::new("--host"),
        source.as_os_str(),
        OsStr::new("--base"),
        base.as_os_str(),
    ];
    if managed {
        args.insert(0, OsStr::new("--managed"));
    }
    let (mut child, hello) = vesta_supervisor::spawn_detached(
        client,
        &executable,
        &args,
        vesta_supervisor::Containment::RequireIndependent,
    )?;
    // Reap an exited supervisor while this Agent stays up. Agent exit ends
    // the waiter without affecting the supervisor or its game.
    let _ = std::thread::Builder::new()
        .name("vesta-supervisor-reaper".into())
        .spawn(move || {
            let _ = child.wait();
        });
    Ok(hello)
}

fn attach_inner(
    config: &HostConfiguration,
    source: &Path,
    base: &Path,
    managed: bool,
) -> Result<Attached> {
    let launch = supervised_launch(config).map_err(|e| e.code())?;
    launch
        .state
        .prepare()
        .map_err(|_| "supervisor_state_unavailable")?;
    let client = Arc::new(SupervisorClient::new(&launch.state)?);
    let hello = match vesta_supervisor::probe(&client)? {
        Some(hello) => hello,
        None => spawn(&client, source, base, managed)?,
    };
    let mut identity = launch.identity;
    if hello.launch_identity != identity
        && hello.snapshot.generation.is_none()
        && hello.snapshot.phase == wire::WirePhase::Stopped
        && !hello.health.orphan_running
        && !hello.health.launch_unresolved
        && !hello.health.observation_failed
        && hello.health.restart_pending_ms.is_none()
        && vesta_control::host::software_recovery_binding(config, &hello.launch_identity)
            .map_err(|e| e.code())?
    {
        identity = hello.launch_identity.clone();
    }
    let remote = RemoteProcess::attach_status(client, identity, hello)?;
    if remote.orphan_running() {
        // A game outlived an earlier supervisor: observable through its own logs only.
        eprintln!("supervisor_orphaned_game_running; degraded_no_stdin; start_refused");
    }
    Ok(Attached {
        remote,
        state: launch.state,
    })
}

/// Asks an attached supervisor to exit once this agent is done, including on startup
/// failure paths. A running game keeps it alive; that refusal is normal and harmless.
pub struct Release(Option<StateDirectory>);
impl Release {
    pub fn new(state: StateDirectory) -> Self {
        Self(Some(state))
    }
    pub fn none() -> Self {
        Self(None)
    }
    /// Normal shutdown: release and report what happened.
    pub fn finish(mut self) {
        if let Some(state) = self.0.take() {
            if release(&state) {
                println!("supervisor_released");
            } else {
                println!("supervisor_retained");
            }
        }
    }
}
impl Drop for Release {
    fn drop(&mut self) {
        if let Some(state) = self.0.take() {
            let _ = release(&state);
        }
    }
}

/// Ask an idle supervisor to exit. A running game keeps it alive; that refusal is normal.
pub fn release(state: &StateDirectory) -> bool {
    let Ok(client) = SupervisorClient::new(state) else {
        return false;
    };
    matches!(
        client.call(wire::Op::Shutdown, Duration::from_secs(2)),
        Ok(wire::Reply::ShuttingDown)
    )
}

/// Operator resolution after a supervisor crashed between recording a launch intent
/// and its outcome. The operator confirms no game from that launch is still running;
/// the supervisor clears the intent only while no game or orphan is live. Nothing is
/// started, stopped or killed.
pub fn resolve_launch(root: &Path, name: &str, confirm: &str) -> Result<()> {
    if name != confirm {
        return Err("local_resolve_confirmation_mismatch");
    }
    request(root, name, wire::Op::ResolveLaunch, wire::Reply::Resolved)
}

/// Clear a tripped crash-loop breaker, crash history and any scheduled restart, so
/// opt-in crash restart applies again. Never starts or stops the game.
pub fn reset_restarts(root: &Path, name: &str) -> Result<()> {
    request(
        root,
        name,
        wire::Op::ResetRestarts,
        wire::Reply::RestartsReset,
    )
}

fn request(root: &Path, name: &str, op: wire::Op, expected: wire::Reply) -> Result<()> {
    let server = crate::servers::resolve(root, name)?;
    let config =
        HostConfiguration::load_file(&server.config, &server.directory).map_err(|e| e.code())?;
    let launch = supervised_launch(&config).map_err(|e| e.code())?;
    let client = SupervisorClient::new(&launch.state)?;
    match client.call(op, Duration::from_secs(5)) {
        Ok(reply) if reply == expected => Ok(()),
        Ok(wire::Reply::Refused { .. }) => Err("supervisor_request_refused"),
        Err(vesta_supervisor::client::NOT_RUNNING) => {
            Err("supervisor_not_running_start_serve_first")
        }
        _ => Err("supervisor_outcome_unknown_do_not_retry"),
    }
}

/// Initialize the host-selected repository, or the safe instance default.
pub fn backup_init(root: &Path, name: &str) -> Result<()> {
    let server = crate::servers::resolve(root, name)?;
    let config =
        HostConfiguration::load_file(&server.config, &server.directory).map_err(|e| e.code())?;
    let default_backups = vesta_control::config::BackupSettings::for_instance(config.base());
    let settings = config.backups().unwrap_or(&default_backups);
    let state = StateDirectory::new(config.state(), Some(config.game()))
        .map_err(|_| "local_state_refused")?;
    vesta_control::backups::initialize_repository(&state, settings, config.game())
}
