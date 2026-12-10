//! Local development restart only. Never kills processes or clears recovery evidence.
//! Live entry points fail fast: per-server `agent serve` is retired. Legacy
//! helpers stay for a Host-based follow-up and are allowed dead outside tests.
#![allow(
    dead_code,
    reason = "legacy per-server restart body retained until Host-based vesta-dev"
)]
use super::executable;
use fs2::FileExt;
use serde_json::Value;
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use vesta_control::config::{HostConfiguration, Supervision};
use vesta_state::{StateDirectory, artifacts::ArtifactName};

type Result<T> = std::result::Result<T, String>;
#[cfg(windows)]
type AgentChild = super::detached::Process;
#[cfg(not(windows))]
type AgentChild = Child;
const WAIT: Duration = Duration::from_secs(90);
const PER_SERVER_DEV_AGENT_RETIRED: &str =
    "per-server dev agents are retired (`agent serve`); use `vesta-agent host` instead";
#[cfg(test)]
mod live_tests;

pub(super) fn guarded(path: &Path) -> Result<()> {
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err("restart requires absolute paths without parent traversal".into());
    }
    for ancestor in path.ancestors() {
        let meta = fs::symlink_metadata(ancestor).map_err(|_| "restart path is unavailable")?;
        if meta.file_type().is_symlink() {
            return Err("restart refuses linked paths".into());
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if meta.file_attributes() & 0x400 != 0 {
                return Err("restart refuses reparse points".into());
            }
        }
    }
    Ok(())
}

fn read_document(path: &Path) -> Result<Vec<u8>> {
    guarded(path)?;
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|f| f.take(65_537).read_to_end(&mut bytes))
        .map_err(|_| "restart configuration unavailable")?;
    if bytes.len() > 65_536 {
        return Err("restart configuration exceeds limit".into());
    }
    Ok(bytes)
}

struct Agent {
    binary: PathBuf,
    root: PathBuf,
    id: String,
    base: PathBuf,
}
impl Agent {
    fn command(&self) -> Command {
        let mut command = Command::new(&self.binary);
        command.current_dir(&self.base).stdin(Stdio::null());
        command
    }
    fn manage(&self, op: &str) -> Result<Value> {
        let output = self
            .command()
            .args(["manage", &self.id, op, "--json", "--install-root"])
            .arg(&self.root)
            .output()
            .map_err(|_| "cannot run staged management command")?;
        if !output.status.success() {
            return Err(format!(
                "{op} failed{}; check vesta manage {} status --install-root \"{}\"",
                diagnostic_suffix(&output.stderr),
                self.id,
                self.root.display()
            ));
        }
        // Only status emits structured data; lifecycle commands acknowledge completion.
        if op == "status" {
            serde_json::from_slice(&output.stdout)
                .map_err(|_| "invalid local status response".into())
        } else {
            Ok(Value::Null)
        }
    }
}

// Only fixed CLI/host diagnostic tokens are surfaced, never arbitrary log contents.
fn diagnostic_suffix(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .lines()
        .rev()
        .find_map(|line| {
            let (prefix, code) = line.trim().split_once(": ")?;
            if !matches!(
                prefix,
                "local_command_failed"
                    | "host_open_failed"
                    | "configuration_failed"
                    | "listener_failed"
                    | "supervisor_failed"
            ) {
                return None;
            }
            (code.len() <= 96
                && !code.is_empty()
                && code.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
            .then(|| format!(" ({code})"))
        })
        .unwrap_or_default()
}

fn log_diagnostic(path: &Path) -> String {
    let read = || -> std::io::Result<Vec<u8>> {
        let mut file = File::open(path)?;
        let length = file.metadata()?.len();
        file.seek(SeekFrom::Start(length.saturating_sub(8192)))?;
        let mut bytes = Vec::new();
        file.take(8192).read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    read()
        .map(|bytes| diagnostic_suffix(&bytes))
        .unwrap_or_default()
}

fn selected_id(list: &Value, target: &str) -> Result<String> {
    let list = list
        .as_array()
        .filter(|rows| rows.len() <= 4096)
        .ok_or("invalid server inventory")?;
    let mut matches = list
        .iter()
        .filter(|row| row["id"] == target || row["name"] == target);
    let id = matches
        .next()
        .and_then(|row| row["id"].as_str())
        .ok_or("server not found in selected registry")?;
    if matches.next().is_some()
        || id.len() != 36
        || !id.starts_with("srv_")
        || !id[4..]
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err("ambiguous or invalid server identity".into());
    }
    Ok(id.into())
}

fn was_running(status: &Value) -> Result<bool> {
    match (
        status["agent"].as_str(),
        status["state"].as_str(),
        &status["generation"],
    ) {
        (Some("online"), Some("stopped"), Value::Null) => Ok(false),
        (Some("online"), Some("running"), Value::String(generation)) if !generation.is_empty() => {
            Ok(true)
        }
        _ => Err(
            "restart requires a stable running or stopped game; wait for current work to finish"
                .into(),
        ),
    }
}

fn listener_mode(status: &Value, selected: Option<bool>) -> Result<bool> {
    match (status["localOnly"].as_bool(), selected) {
        (Some(actual), None) => Ok(actual),
        (Some(actual), Some(selected)) if actual == selected => Ok(actual),
        (Some(_), Some(_)) => Err("listener override differs from the running agent; restart preserves its mode".into()),
        (None, Some(selected)) => Ok(selected),
        (None, None) => Err("this older agent does not report its listener mode. Repeat with --configured-listener for normal TLS serving, or --local-only for local management only; nothing was stopped".into()),
    }
}

/// Wait for the managed agent lease, runtime owner and supervisor owner to release.
/// Hold all available locks together while checking recovery state; never unlink them.
fn quiescent(source: &Path, config: &HostConfiguration) -> Result<bool> {
    let directory = source.parent().ok_or("invalid server source")?;
    let lease = directory.with_extension("operator-lock");
    guarded(&lease)?;
    let lease = OpenOptions::new()
        .read(true)
        .write(true)
        .open(lease)
        .map_err(|_| "agent ownership lease unavailable")?;
    match FileExt::try_lock_exclusive(&lease) {
        Ok(()) => {}
        Err(e)
            if e.kind() == std::io::ErrorKind::WouldBlock
                || e.raw_os_error() == fs2::lock_contended_error().raw_os_error() =>
        {
            return Ok(false);
        }
        Err(_) => return Err("agent ownership cannot be checked".into()),
    }
    let state = StateDirectory::new(config.state(), Some(config.game()))
        .map_err(|_| "invalid state directory")?;
    let _runner = match state.acquire_runner_lock() {
        Ok(lock) => lock,
        Err(e) if e.code() == "state_runner_lock_held" => return Ok(false),
        Err(_) => return Err("runtime ownership cannot be checked".into()),
    };
    if config.supervision() == Supervision::Separate {
        let directory = state
            .supervisor()
            .map_err(|_| "supervisor state unavailable")?;
        let name = ArtifactName::new("supervisor.lock").map_err(|_| "invalid supervisor lock")?;
        let lock = directory
            .open(&name)
            .map_err(|_| "supervisor ownership unavailable")?;
        if let Some(lock) = lock.as_ref() {
            match FileExt::try_lock_exclusive(lock) {
                Ok(()) => {}
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.raw_os_error() == fs2::lock_contended_error().raw_os_error() =>
                {
                    return Ok(false);
                }
                Err(_) => return Err("supervisor ownership cannot be checked".into()),
            }
        }
        if vesta_supervisor::instance_busy(&state)
            .map_err(|_| "supervisor observation unavailable")?
        {
            return Err("supervisor or recorded game remains live; restart refused".into());
        }
    }
    recover_dev_marker(directory, config)?;
    Ok(true)
}

fn spawn(agent: &Agent, source: &Path, local_only: bool, logs: &Path) -> Result<AgentChild> {
    let _ = (agent, source, local_only, logs);
    Err(PER_SERVER_DEV_AGENT_RETIRED.into())
}

fn spawn_independent(command: &mut Command) -> Result<Child> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED: u32 = 0x0000_0008 | 0x0000_0200;
        command.creation_flags(DETACHED | 0x0100_0000);
        match command.spawn() {
            Ok(child) => return Ok(child),
            Err(_) if vesta_supervisor::pipe_security::job_allows_independent_lifetime() => {
                command.creation_flags(DETACHED);
            }
            Err(error) => {
                return Err(format!(
                    "this terminal prevents an independent agent launch ({error}). Run .\\dev.ps1 from a standalone PowerShell terminal"
                ));
            }
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    command
        .spawn()
        .map_err(|_| "cannot launch rebuilt agent".into())
}

/// Reject a terminal that cannot keep agents alive before building or opening a shell.
#[cfg(windows)]
pub(super) fn check_shell_lifetime() -> Result<()> {
    let mut command = Command::new(std::env::current_exe().map_err(|e| e.to_string())?);
    command.arg("--help").stdin(Stdio::null());
    check_launch(&mut command)
}

fn check_independent_launch(agent: &Agent) -> Result<()> {
    // Check the exact replacement binary and process containment before stopping
    // a working host. `version` opens no host, listener or game runtime.
    let mut command = agent.command();
    command.arg("version");
    check_launch(&mut command)
}

fn check_launch(command: &mut Command) -> Result<()> {
    command.stdout(Stdio::null()).stderr(Stdio::null());
    let mut child = spawn_independent(command)?;
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = child
            .try_wait()
            .map_err(|_| "cannot observe launch preflight")?
        {
            return if status.success() {
                Ok(())
            } else {
                Err("replacement launch preflight failed; nothing was stopped".into())
            };
        }
        if Instant::now() >= until {
            return Err("replacement launch preflight timed out; nothing was stopped".into());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

pub fn run(
    bin: &Path,
    session: &Path,
    root: &Path,
    target: &str,
    selected_mode: Option<bool>,
    default_mode: Option<bool>,
) -> Result<()> {
    let _ = (bin, session, root, target, selected_mode, default_mode);
    Err(PER_SERVER_DEV_AGENT_RETIRED.into())
}

fn run_body(
    bin: &Path,
    session: &Path,
    root: &Path,
    target: &str,
    selected_mode: Option<bool>,
    default_mode: Option<bool>,
) -> Result<()> {
    let root = if root.is_absolute() {
        root.to_owned()
    } else {
        std::env::current_dir()
            .map_err(|_| "working directory unavailable")?
            .join(root)
    };
    guarded(&root)?;
    let binary = bin.join(executable("vesta"));
    let output = Command::new(&binary)
        .args(["list", "--json", "--install-root"])
        .arg(&root)
        .stdin(Stdio::null())
        .output()
        .map_err(|_| "cannot list selected registry")?;
    if !output.status.success() {
        return Err("cannot inspect selected registry; nothing was stopped".into());
    }
    let id = selected_id(
        &serde_json::from_slice(&output.stdout).map_err(|_| "invalid registry response")?,
        target,
    )
    .map_err(|error| {
        format!(
            "{error}: {target}. List this registry with vesta list --install-root \"{}\"",
            root.display()
        )
    })?;
    let source = root.join("instances").join(&id).join("host.toml");
    let document = read_document(&source)?;
    let mut agent = Agent {
        binary,
        root,
        id,
        base: source.parent().unwrap().to_owned(),
    };
    let observed = agent.manage("status");
    let offline = observed.is_err();
    let status = match observed {
        Ok(status) => Some(status),
        Err(error) => {
            // A missing endpoint alone proves nothing. Agent-only recovery
            // requires an explicit listener choice and every ownership fence.
            let config = HostConfiguration::load_file(&source, &agent.base)
                .map_err(|_| "invalid host configuration")?;
            config
                .validate_host_paths()
                .map_err(|_| "invalid server paths")?;
            if selected_mode.or(default_mode).is_none() || !quiescent(&source, &config)? {
                return Err(error);
            }
            None
        }
    };
    let running = status
        .as_ref()
        .map(was_running)
        .transpose()?
        .unwrap_or(false);
    let observed_status = status.as_ref().unwrap_or(&Value::Null);
    let selection = selected_mode.or_else(|| {
        observed_status["localOnly"]
            .is_null()
            .then_some(default_mode)
            .flatten()
    });
    let local_only = listener_mode(observed_status, selection)?;
    if let Some(base) = status.as_ref().and_then(|s| s["launchBase"].as_str()) {
        agent.base = base.into();
    }
    guarded(&agent.base)?;
    let config = HostConfiguration::load_file(&source, &agent.base)
        .map_err(|_| "invalid host configuration")?;
    config
        .validate_host_paths()
        .map_err(|_| "invalid server paths")?;
    let launch = read_document(config.launch_definition())?;
    // Validate the complete staged build and launch before interrupting anything.
    let checked = agent
        .command()
        .args(["agent", "check-config"])
        .arg(&source)
        .output()
        .map_err(|_| "cannot validate rebuilt agent")?;
    if !checked.status.success() {
        return Err(format!(
            "configuration check failed{}; current agent unchanged. Check {}",
            diagnostic_suffix(&checked.stderr),
            source.display()
        ));
    }
    check_independent_launch(&agent)?;
    let logs = session
        .join("restarts")
        .join(uuid::Uuid::new_v4().to_string());
    println!(
        "Updating {}{}...",
        agent.id,
        if running {
            " and its running Minecraft process"
        } else {
            " (Minecraft stays stopped)"
        }
    );
    let mut shutdown_detail = String::new();
    if !offline {
        let stopped = agent
            .command()
            .args(["agent", "shutdown"])
            .arg(&source)
            .output()
            .map_err(|_| "cannot request graceful shutdown")?;
        if !stopped.status.success() {
            if String::from_utf8_lossy(&stopped.stderr)
                .contains("local_control_unsupported_request")
            {
                return Err("this agent predates graceful update support. Stop its terminal once with Ctrl+C, then run .\\dev.ps1 again".into());
            }
            // The acknowledgement can be lost after shutdown has completed. Observe
            // all ownership fences before deciding that a failed reply means failure.
            shutdown_detail = diagnostic_suffix(&stopped.stderr);
        }
    }
    let until = Instant::now() + WAIT;
    while !quiescent(&source, &config)? {
        if Instant::now() >= until {
            return Err(format!(
                "agent shutdown was not confirmed after 90 seconds{}; check vesta manage {} status --install-root \"{}\"",
                shutdown_detail,
                agent.id,
                agent.root.display()
            ));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if read_document(&source)? != document || read_document(config.launch_definition())? != launch {
        return Err("configuration changed during restart; left stopped for review".into());
    }
    launch_ready(&agent, &source, &logs, local_only, running)
}

/// A just-created instance has no previous runtime/lease files to inspect.
/// Serve itself acquires all ownership fences before opening its listener.
pub fn start_new(bin: &Path, session: &Path, root: &Path, local_only: Option<bool>) -> Result<()> {
    let _ = (bin, session, root, local_only);
    Err(PER_SERVER_DEV_AGENT_RETIRED.into())
}

fn start_new_body(bin: &Path, session: &Path, root: &Path, local_only: Option<bool>) -> Result<()> {
    let record = root.join("names/dev-server.json");
    let row: Value = serde_json::from_slice(&read_document(&record)?)
        .map_err(|_| "invalid new dev-server record")?;
    let id = row["instance"]
        .as_str()
        .filter(|id| {
            id.len() == 36
                && id.starts_with("srv_")
                && id[4..]
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
        .ok_or("invalid new dev-server identity")?;
    let base = root.join("instances").join(id);
    guarded(&base)?;
    let source = base.join("host.toml");
    let agent = Agent {
        binary: bin.join(executable("vesta")),
        root: root.into(),
        id: id.into(),
        base,
    };
    // A previous first-run waiter may have lost the ready response.
    if agent.manage("status").is_ok() {
        return run_body(bin, session, root, "dev-server", local_only, Some(false));
    }
    let checked = agent
        .command()
        .args(["agent", "check-config"])
        .arg(&source)
        .output()
        .map_err(|_| "cannot validate new dev-server")?;
    if !checked.status.success() {
        return Err(format!(
            "new dev-server configuration failed{}",
            diagnostic_suffix(&checked.stderr)
        ));
    }
    check_independent_launch(&agent)?;
    let logs = session
        .join("restarts")
        .join(uuid::Uuid::new_v4().to_string());
    launch_ready(&agent, &source, &logs, local_only.unwrap_or(false), false)
}

fn launch_ready(
    agent: &Agent,
    source: &Path,
    logs: &Path,
    local_only: bool,
    running: bool,
) -> Result<()> {
    println!("Starting agent. Log: {}", logs.join("agent.log").display());
    let mut child = spawn(agent, source, local_only, logs)?;
    let until = Instant::now() + WAIT;
    let ready = loop {
        if let Some(exit) = child
            .try_wait()
            .map_err(|_| "cannot observe rebuilt agent")?
        {
            return Err(format!(
                "updated agent exited ({exit}){}. Log: {}. Fix the reported cause and run .\\dev.ps1 again",
                log_diagnostic(&logs.join("agent.log")),
                logs.join("agent.log").display()
            ));
        }
        if let Ok(status) = agent.manage("status")
            && status["agentPid"].as_u64() == Some(u64::from(child.id()))
        {
            break status;
        }
        if Instant::now() >= until {
            return Err(format!(
                "rebuilt agent has not answered; process left running, inspect {}",
                logs.join("agent.log").display()
            ));
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    if was_running(&ready)? {
        return Err("game unexpectedly running before restoration; no start sent".into());
    }
    if running {
        agent.manage("start")?;
        let observed = agent.manage("status")?;
        if observed["agentPid"].as_u64() != Some(u64::from(child.id())) || !was_running(&observed)?
        {
            return Err(
                "start outcome not confirmed; inspect server status, no retry attempted".into(),
            );
        }
    }
    println!(
        "Rebuilt agent is online (PID {}). Minecraft {}. Log: {}",
        child.id(),
        if running {
            "started; game readiness may still be loading"
        } else {
            "remains stopped"
        },
        logs.join("agent.log").display()
    );
    Ok(())
}

// Only dev restart may recover this exact Windows in-process marker. The caller
// holds the agent and runtime leases. Windows runtime children enter kill-on-close
// jobs before resuming, and the executable census also waits for their termination.
fn recover_dev_marker(directory: &Path, config: &HostConfiguration) -> Result<()> {
    let pending = directory.join("operator-session-pending");
    match fs::symlink_metadata(&pending) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        _ => {}
    }
    let bytes = read_document(&pending)?;
    let supervised = b"vesta-owned-agent-session-v1: supervised-agent-only\n";
    let in_process = b"vesta-owned-agent-session-v1: shutdown-not-proven\n";
    let recoverable = if config.supervision() == Supervision::Separate {
        bytes == supervised
    } else if cfg!(windows) && bytes == in_process {
        let launch: toml::Value = toml::from_str(
            &String::from_utf8(read_document(config.launch_definition())?)
                .map_err(|_| "invalid launch encoding")?,
        )
        .map_err(|_| "invalid launch configuration")?;
        if launch["launch"]["kind"].as_str() != Some("native") {
            return Err("unproven non-native shutdown; restart refused".into());
        }
        let executable = launch["launch"]["executable"]
            .as_str()
            .and_then(|path| Path::new(path).file_name())
            .and_then(|name| name.to_str())
            .ok_or("launch executable unavailable")?;
        !process_named(executable)?
    } else {
        false
    };
    if !recoverable {
        return Err("shutdown was not proven; recovery marker preserved, restart refused".into());
    }
    let history = directory.join("operator-sessions");
    guarded(&history)?;
    let archived = history.join(format!("dev-recovered-{}", uuid::Uuid::new_v4()));
    fs::rename(&pending, archived).map_err(|_| "cannot archive recovered dev session")?;
    println!("Recovered stopped development session (shutdown marker archived).");
    Ok(())
}
#[cfg(windows)]
#[allow(unsafe_code)]
fn process_named(expected: &str) -> Result<bool> {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, ERROR_NO_MORE_FILES, GetLastError, INVALID_HANDLE_VALUE},
        System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
            TH32CS_SNAPPROCESS,
        },
    };
    // SAFETY: the snapshot is owned here, the process entry declares its buffer size,
    // and no process is opened, signalled or modified by this census.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return Err("process census unavailable; restart refused".into());
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut next = Process32FirstW(snapshot, &mut entry);
        loop {
            if next == 0 {
                let error = GetLastError();
                CloseHandle(snapshot);
                return if error == ERROR_NO_MORE_FILES {
                    Ok(false)
                } else {
                    Err("incomplete process census; restart refused".into())
                };
            }
            let count = entry
                .szExeFile
                .iter()
                .position(|value| *value == 0)
                .unwrap_or(entry.szExeFile.len());
            if String::from_utf16_lossy(&entry.szExeFile[..count]).eq_ignore_ascii_case(expected) {
                CloseHandle(snapshot);
                return Ok(true);
            }
            next = Process32NextW(snapshot, &mut entry);
        }
    }
}

#[cfg(not(windows))]
fn process_named(_: &str) -> Result<bool> {
    Err("unproven shutdown requires runtime recovery".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn error_details_are_fixed_tokens_not_arbitrary_log_lines() {
        assert_eq!(
            diagnostic_suffix(b"host_open_failed: game_invalid_launch\n"),
            " (game_invalid_launch)"
        );
        assert_eq!(
            diagnostic_suffix(b"local_command_failed: local_control_request_refused\n"),
            " (local_control_request_refused)"
        );
        for line in [
            "Authorization: bearer_secret",
            "player: arbitrary",
            "host_open_failed: secret with spaces",
            "host_open_failed: value/with/path",
        ] {
            assert!(diagnostic_suffix(line.as_bytes()).is_empty());
        }
    }
    #[test]
    fn ownership_locks_and_recovery_evidence_fence_relaunch() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp
            .path()
            .join("instances/srv_0123456789abcdef0123456789abcdef");
        fs::create_dir_all(directory.join("game/config")).unwrap();
        let source = directory.join("host.toml");
        let document = "schema-version=1\n[paths]\nstate='state'\ngame='game'\nscan-roots=['game/config']\nlaunch-definition='launch.toml'\n[pack]\nname='Fixture'\nversion='1'\nrevision=1\nminimum-revision=1\nminecraft-version='1.21.1'\n[pack-access]\nmode='minecraft'\n[listener]\nmode='disabled'\n";
        fs::write(&source, document).unwrap();
        let config = HostConfiguration::load_file(&source, &directory).unwrap();
        let state = StateDirectory::new(config.state(), Some(config.game())).unwrap();
        state.prepare().unwrap();
        let lease = File::create(directory.with_extension("operator-lock")).unwrap();
        FileExt::try_lock_exclusive(&lease).unwrap();
        assert!(!quiescent(&source, &config).unwrap());
        drop(lease);
        let owner = state.acquire_runner_lock().unwrap();
        assert!(!quiescent(&source, &config).unwrap());
        drop(owner);
        assert!(quiescent(&source, &config).unwrap());
        let marker = directory.join("operator-session-pending");
        fs::write(&marker, b"unproven shutdown").unwrap();
        assert!(quiescent(&source, &config).is_err());
        assert_eq!(fs::read(&marker).unwrap(), b"unproven shutdown");
        #[cfg(windows)]
        {
            fs::create_dir(directory.join("operator-sessions")).unwrap();
            let evidence = b"vesta-owned-agent-session-v1: shutdown-not-proven\n";
            fs::write(&marker, evidence).unwrap();
            let running = std::env::current_exe().unwrap();
            fs::write(
                directory.join("launch.toml"),
                format!(
                    "[launch]\nkind='native'\nexecutable={:?}\n",
                    running.to_str().unwrap()
                ),
            )
            .unwrap();
            assert!(quiescent(&source, &config).is_err());
            assert_eq!(fs::read(&marker).unwrap(), evidence);
            fs::write(
                directory.join("launch.toml"),
                "[launch]\nkind='native'\nexecutable='C:/vesta-dev-absent-fixture-7263a.exe'\n",
            )
            .unwrap();
            assert!(quiescent(&source, &config).unwrap());
            assert!(!marker.exists());
            let archived = fs::read_dir(directory.join("operator-sessions"))
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path();
            assert_eq!(fs::read(archived).unwrap(), evidence);
        }
    }
    #[test]
    fn only_stable_observations_decide_game_restoration() {
        assert!(
            !was_running(
                &serde_json::json!({"agent":"online","state":"stopped","generation":null})
            )
            .unwrap()
        );
        assert!(
            was_running(
                &serde_json::json!({"agent":"online","state":"running","generation":"generation"})
            )
            .unwrap()
        );
        for state in ["stopping", "draining", "unknown"] {
            assert!(
                was_running(
                    &serde_json::json!({"agent":"online","state":state,"generation":"generation"})
                )
                .is_err()
            );
        }
        assert!(
            was_running(&serde_json::json!({"agent":"online","state":"running","generation":null}))
                .is_err()
        );
    }
    #[test]
    fn preserve_listener_mode_and_require_legacy_choice() {
        for actual in [true, false] {
            let status = serde_json::json!({"localOnly":actual});
            assert_eq!(listener_mode(&status, None).unwrap(), actual);
            assert!(listener_mode(&status, Some(!actual)).is_err());
        }
        assert!(listener_mode(&Value::Null, None).is_err());
        assert!(listener_mode(&Value::Null, Some(true)).unwrap());
    }
    #[test]
    fn registry_selection_never_interprets_target_as_a_path() {
        let id = "srv_0123456789abcdef0123456789abcdef";
        let list = serde_json::json!([{"id":id,"name":"example"}]);
        assert_eq!(selected_id(&list, "example").unwrap(), id);
        assert_eq!(selected_id(&list, id).unwrap(), id);
        assert!(selected_id(&list, "../example").is_err());
        assert!(
            selected_id(
                &serde_json::json!([{"id":"../../escape","name":"example"}]),
                "example"
            )
            .is_err()
        );
    }
    #[test]
    fn per_server_dev_agent_paths_fail_fast_and_retain_legacy_bodies() {
        #[allow(clippy::type_complexity)]
        {
            let _: fn(&Path, &Path, &Path, &str, Option<bool>, Option<bool>) -> Result<()> =
                run_body;
            let _: fn(&Path, &Path, &Path, Option<bool>) -> Result<()> = start_new_body;
        }
        let root = Path::new(".");
        assert!(
            run(root, root, root, "dev-server", None, None)
                .unwrap_err()
                .contains("vesta-agent host")
        );
        assert!(
            start_new(root, root, root, None)
                .unwrap_err()
                .contains("vesta-agent host")
        );
        let agent = Agent {
            binary: root.to_owned(),
            root: root.to_owned(),
            id: "srv_0123456789abcdef0123456789abcdef".into(),
            base: root.to_owned(),
        };
        assert!(
            spawn(&agent, root, false, root)
                .err()
                .unwrap()
                .contains("vesta-agent host")
        );
    }
}
