//! Agent-side view of a supervisor-owned game with the same guarded semantics the
//! operation runner uses for a local `GameProcess`.
//!
//! Each guard runs after an authenticated connection is prepared and immediately
//! before its request is written; the supervisor then performs the effect without
//! further authorization. The window between guard and native effect is therefore one
//! local request write plus supervisor scheduling, not connection setup or retries.
//! A request that was written but whose reply was lost is uncertain, never denied.
//! The agent's console capture mirrors the supervisor ring: lost upstream output is
//! preserved as a gap, and a player-list write happens only when the mirror is current.
use crate::{
    Result,
    client::{self, SupervisorClient},
    server::stream,
    wire::{self, Op, Reply},
};
use std::{
    sync::{Arc, Mutex, mpsc},
    thread::JoinHandle,
    time::{Duration, Instant},
};
use vesta_game_runtime::{
    console::ConsoleCapture,
    process::{
        GenerationId, GuardedError, GuardedInput, ProcessPhase, ProcessSnapshot, RuntimeError,
        WaitOutcome,
    },
};

const SYNC_INTERVAL: Duration = Duration::from_millis(50);
const SYNC_WAIT: Duration = Duration::from_secs(2);
const START_WAIT: Duration = Duration::from_secs(10);
const MAX_COMMAND_BYTES: usize = 1024;

/// Supervisor console position already mirrored into the local capture. Ingestion and
/// a player-list horizon both hold this lock, so neither interleaves with the other.
struct Mirror {
    console: ConsoleCapture,
    cursor: u64,
    /// Local console cursor after which the named generation's output begins.
    /// `None` inside means the boundary was already mirrored past and is unknown.
    floor: Option<(GenerationId, Option<u64>)>,
}
impl Mirror {
    fn latest(&self) -> std::result::Result<u64, RuntimeError> {
        self.console
            .snapshot(0, 1)
            .map(|page| page.latest_cursor)
            .map_err(|_| RuntimeError::ObserveFailed)
    }
}

type Respawn = Box<dyn Fn(&SupervisorClient) -> Result<wire::Hello> + Send>;

pub struct RemoteProcess {
    client: Arc<SupervisorClient>,
    launch_identity: String,
    state: String,
    supervisor_pid: u32,
    supervisor_version: Option<String>,
    respawn: Option<Respawn>,
    released: bool,
    restart: Option<crate::RestartPolicy>,
    shutdown_directory: vesta_state::artifacts::ArtifactDirectory,
    observed_generation: Option<GenerationId>,
    final_shutdown: bool,
    mirror: Arc<Mutex<Mirror>>,
    console: ConsoleCapture,
    snapshot: ProcessSnapshot,
    synced: Option<Instant>,
    health: wire::Health,
    floor: Option<(GenerationId, Option<u64>)>,
    writer: Option<JoinHandle<()>>,
}
impl std::fmt::Debug for RemoteProcess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteProcess")
            .field("snapshot", &self.snapshot)
            .field("health", &self.health)
            .finish_non_exhaustive()
    }
}

/// Map a supervisor refusal to the runtime classification it carries, if any.
fn classify(code: &str) -> Option<RuntimeError> {
    use RuntimeError::*;
    [
        InvalidLaunch,
        InvalidCommand,
        InvalidTimeout,
        AlreadyOwned,
        StaleGeneration,
        UnsupportedStop,
        GenerationUnavailable,
        SpawnFailed,
        ThreadFailed,
        StartupUncertain,
        ObserveFailed,
        KillFailed,
        StdinBusy,
        StdinUnavailable,
    ]
    .into_iter()
    .find(|error| error.code() == code)
}
fn classify_offline_code(code: &str) -> &'static str {
    match code {
        "offline_stale_generation" => "offline_stale_generation",
        "offline_process_unproven" => "offline_process_unproven",
        "offline_bind_failed" => "offline_bind_failed",
        "offline_release_uncertain" => "offline_release_uncertain",
        _ => "offline_configuration_failed",
    }
}

/// Refusals that prove nothing was spawned or written.
fn refused_without_effect(code: &str) -> Option<RuntimeError> {
    match code {
        "supervisor_launch_mismatch"
        | "supervisor_crash_loop"
        | "supervisor_orphan_running"
        | "supervisor_launch_unresolved"
        | "supervisor_shutting_down" => Some(RuntimeError::AlreadyOwned),
        // The list precondition refused before writing: retry later, no effect.
        "supervisor_console_unmirrored" => Some(RuntimeError::StdinBusy),
        _ => classify(code).filter(|error| {
            !matches!(
                error,
                RuntimeError::StartupUncertain | RuntimeError::ThreadFailed
            )
        }),
    }
}

fn valid_command(line: &str) -> bool {
    !line.trim().is_empty()
        && line.len() <= MAX_COMMAND_BYTES
        && !line
            .chars()
            .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
}

impl RemoteProcess {
    pub fn replace_stopped_launch(
        &mut self,
        identity: String,
        document_sha256: String,
        hold_token: String,
    ) -> Result<()> {
        if self.snapshot.phase != ProcessPhase::Stopped
            || self.snapshot.generation.is_some()
            || self.writer.is_some()
        {
            return Err("supervisor_launch_replacement_refused");
        }
        // Refresh identity for an explicit recovery after an ambiguous prior reply.
        let hello = match self.client.call(Op::Hello, SYNC_WAIT)? {
            Reply::Hello(value) => value,
            _ => return Err("supervisor_invalid_response"),
        };
        if hello.state != self.state {
            return Err("supervisor_launch_mismatch");
        }
        match self.client.call(
            Op::ReloadLaunch {
                expected_identity: hello.launch_identity,
                identity: identity.clone(),
                document_sha256,
                hold_token,
            },
            START_WAIT,
        )? {
            Reply::Configured => {
                self.launch_identity = identity;
                self.synced = None;
                Ok(())
            }
            Reply::Refused { .. } => Err("supervisor_launch_replacement_refused"),
            _ => Err("supervisor_invalid_response"),
        }
    }
    pub fn configure_offline(
        &mut self,
        configuration: Option<vesta_game_runtime::offline::Configuration>,
    ) -> Result<Vec<std::net::IpAddr>> {
        if self.released && configuration.is_some() {
            self.ensure_available()?;
        }
        if self.released || self.final_shutdown {
            return if configuration.is_none() {
                Ok(Vec::new())
            } else {
                Err("supervisor_shutting_down")
            };
        }
        let cleanup = configuration.is_none();
        match self.client.call(
            Op::Offline {
                expected_generation: self.snapshot.generation.map(|g| g.to_hex()),
                configuration,
            },
            SYNC_WAIT,
        ) {
            Ok(Reply::Offline { wakes }) if wakes.len() <= 16 => Ok(wakes),
            Ok(Reply::Refused { code }) => Err(classify_offline_code(&code)),
            Err(_) if cleanup && self.final_snapshot().is_ok() => Ok(Vec::new()),
            _ => Err("offline_configuration_failed"),
        }
    }
    /// Attach to a running supervisor bound to the same launch definition. Nothing is
    /// launched; an existing generation is adopted for observation and control.
    pub fn attach(client: Arc<SupervisorClient>, launch_identity: String) -> Result<Self> {
        let hello = crate::probe(&client)?.ok_or(client::NOT_RUNNING)?;
        Self::attach_status(client, launch_identity, hello)
    }

    pub fn attach_status(
        client: Arc<SupervisorClient>,
        launch_identity: String,
        hello: wire::Hello,
    ) -> Result<Self> {
        if hello.launch_identity != launch_identity {
            return Err("supervisor_launch_mismatch");
        }
        let console = ConsoleCapture::new();
        let snapshot = wire::snapshot_from_wire(&hello.snapshot)?;
        let directory = vesta_state::StateDirectory::new(&hello.state, None)
            .and_then(|state| state.supervisor())
            .map_err(|_| "supervisor_state_unavailable")?;
        let mut remote = Self {
            client,
            launch_identity,
            state: hello.state,
            supervisor_pid: hello.supervisor_pid,
            supervisor_version: hello.supervisor_version,
            respawn: None,
            released: false,
            restart: None,
            shutdown_directory: directory,
            observed_generation: snapshot.generation,
            final_shutdown: false,
            mirror: Arc::new(Mutex::new(Mirror {
                console: console.clone(),
                cursor: 0,
                floor: None,
            })),
            console,
            snapshot,
            synced: None,
            health: hello.health,
            floor: None,
            writer: None,
        };
        remote.sync(true).map_err(|_| "supervisor_not_running")?;
        Ok(remote)
    }

    /// The canonical state directory and launch identity this supervisor serves.
    pub fn binding(&self) -> (&str, &str) {
        (&self.state, &self.launch_identity)
    }

    /// The local mirror of the supervisor's console ring.
    pub fn console(&self) -> ConsoleCapture {
        self.console.clone()
    }

    /// A game from an earlier supervisor is alive (or unobservable) without stdin.
    pub fn orphan_running(&self) -> bool {
        self.health.orphan_running
    }

    /// Local console cursor after which `generation`'s output begins, if known.
    pub fn console_floor(&self, generation: GenerationId) -> Option<u64> {
        self.floor
            .filter(|(g, _)| *g == generation)
            .and_then(|(_, floor)| floor)
    }

    /// Suspend autosave under a supervisor-owned lease for an online backup.
    pub fn save_suspend(
        &self,
        generation: GenerationId,
        lease: Duration,
        autosave_baseline: Option<bool>,
    ) -> Result<(String, bool)> {
        crate::save::suspend(&self.client, generation, lease, autosave_baseline)
    }
    pub fn save_renew(&self, generation: GenerationId, token: &str, lease: Duration) -> Result<()> {
        crate::save::renew(&self.client, generation, token, lease)
    }
    pub fn save_resume(&self, generation: GenerationId, token: &str) -> Result<bool> {
        crate::save::resume(&self.client, generation, token)
    }

    /// Push the agent's current trusted crash-restart policy to the supervisor.
    pub fn configure(&mut self, restart: Option<crate::RestartPolicy>) -> Result<()> {
        self.restart = restart.clone();
        self.send_restart_policy()
    }

    fn send_restart_policy(&self) -> Result<()> {
        match self.client.call(
            Op::Configure {
                restart: self.restart.clone().map(crate::RestartPolicy::to_wire),
            },
            SYNC_WAIT,
        )? {
            Reply::Configured => Ok(()),
            _ => Err("supervisor_configure_refused"),
        }
    }

    pub fn manage_lifetime(
        &mut self,
        spawn: impl Fn(&SupervisorClient) -> Result<wire::Hello> + Send + 'static,
    ) {
        self.respawn = Some(Box::new(spawn));
    }

    pub fn supervisor_version(&self) -> Option<&str> {
        self.supervisor_version
            .as_deref()
            .filter(|_| !self.released)
    }

    /// Only the supervisor can approve release. Durable ownership stays in place
    /// while a game, uncertain generation, pending restart or maintenance hold exists.
    pub fn release_idle(&mut self) {
        if self.respawn.is_none()
            || self.released
            || self.final_shutdown
            || self.snapshot.generation.is_some()
            || self.health.observation_failed
            || self.health.launch_unresolved
        {
            return;
        }
        if self.client.call(Op::Shutdown, SYNC_WAIT) == Ok(Reply::ShuttingDown) {
            self.released = true;
            // The reply precedes teardown. The lock outlives the endpoint and
            // any in-flight requests, including a stopped worker's file handles.
            let _ = self.wait_for_release();
        }
    }

    fn wait_for_release(&self) -> Result<()> {
        let until = Instant::now() + SYNC_WAIT;
        let lock = crate::server::open_lock(&self.shutdown_directory)?;
        loop {
            match fs2::FileExt::try_lock_exclusive(&lock) {
                Ok(()) => return Ok(()),
                Err(error)
                    if error.raw_os_error() == fs2::lock_contended_error().raw_os_error()
                        && Instant::now() < until =>
                {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => return Err("supervisor_release_pending"),
            }
        }
    }

    /// Reopen an idle supervisor on demand, retaining the worker's console and
    /// the last exit snapshot. Never reopen merely because IPC became unavailable.
    pub fn ensure_available(&mut self) -> Result<()> {
        if !self.released {
            return Ok(());
        }
        self.wait_for_release()?;
        let hello = match crate::probe(&self.client)? {
            Some(hello) => hello,
            None => self.respawn.as_ref().ok_or("supervisor_unavailable")?(&self.client)?,
        };
        if hello.launch_identity != self.launch_identity || hello.state != self.state {
            return Err("supervisor_launch_mismatch");
        }
        self.supervisor_pid = hello.supervisor_pid;
        self.supervisor_version = hello.supervisor_version;
        self.health = hello.health;
        self.observed_generation = None;
        self.synced = None;
        self.released = false;
        let mut mirror = self
            .mirror
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        mirror.cursor = 0;
        mirror.floor = None;
        drop(mirror);
        self.send_restart_policy()
    }

    /// Supervisor conditions from the latest successful observation.
    pub fn health(&self) -> wire::Health {
        self.health
    }

    /// A launch intent without a recorded outcome blocks launching until resolved.
    pub fn launch_unresolved(&self) -> bool {
        self.health.launch_unresolved
    }

    /// Trusted protected-record context for passive metrics; no new IPC operation.
    pub fn metrics_record_source(&self) -> (&str, &str) {
        (&self.state, &self.launch_identity)
    }

    pub fn snapshot(&self) -> ProcessSnapshot {
        self.snapshot
    }

    /// Throttled observation. Lost contact or a supervisor-side observation failure is
    /// an observation failure, never "stopped".
    pub fn poll(&mut self) -> std::result::Result<ProcessSnapshot, RuntimeError> {
        self.reap_writer();
        if self.synced.is_some_and(|at| at.elapsed() < SYNC_INTERVAL) {
            return Ok(self.snapshot);
        }
        self.sync(false)
    }

    /// `force` waits for an in-progress player-list horizon; otherwise a busy mirror
    /// simply defers this observation.
    fn sync(&mut self, force: bool) -> std::result::Result<ProcessSnapshot, RuntimeError> {
        if self.final_shutdown || self.released {
            return Ok(self.snapshot);
        }
        let mirror = self.mirror.clone();
        let mut mirror = if force {
            mirror.lock().unwrap_or_else(|poison| poison.into_inner())
        } else {
            match mirror.try_lock() {
                Ok(mirror) => mirror,
                Err(std::sync::TryLockError::WouldBlock) => return Ok(self.snapshot),
                Err(std::sync::TryLockError::Poisoned(poison)) => poison.into_inner(),
            }
        };
        let page = match self.client.call(
            Op::Sync {
                after: mirror.cursor,
            },
            SYNC_WAIT,
        ) {
            Ok(Reply::Sync(page)) => page,
            Err(_) => {
                let snapshot = self.final_snapshot()?;
                self.snapshot = snapshot;
                self.synced = Some(Instant::now());
                self.final_shutdown = true;
                // Exit proof survives endpoint closure; upstream final console
                // lines may not have been mirrored, so expose an honest gap.
                let _ = self.console.mark_gap();
                return Ok(snapshot);
            }
            _ => return Err(RuntimeError::ObserveFailed),
        };
        let snapshot =
            wire::snapshot_from_wire(&page.snapshot).map_err(|_| RuntimeError::ObserveFailed)?;
        // Map the supervisor's launch boundary into the local mirror.
        let pending = match snapshot.generation {
            Some(generation) if mirror.floor.is_none_or(|(g, _)| g != generation) => {
                if mirror.cursor <= page.generation_floor {
                    Some(generation)
                } else {
                    mirror.floor = Some((generation, None));
                    None
                }
            }
            _ => None,
        };
        let mut pending = pending;
        for line in &page.lines {
            if let Some(generation) = pending
                && line.cursor > page.generation_floor
            {
                mirror.floor = Some((generation, Some(mirror.latest()?)));
                pending = None;
            }
            if line.cursor <= mirror.cursor {
                return Err(RuntimeError::ObserveFailed);
            }
            if line.cursor > mirror.cursor + 1 {
                // Output evicted from the supervisor ring before it was mirrored.
                mirror
                    .console
                    .mark_gap()
                    .map_err(|_| RuntimeError::ObserveFailed)?;
            }
            mirror
                .console
                .ingest(stream(line.stderr), &line.text, line.truncated)
                .map_err(|_| RuntimeError::ObserveFailed)?;
            mirror.cursor = line.cursor;
        }
        if let Some(generation) = pending {
            // Every mirrored line so far precedes this generation's launch.
            mirror.floor = Some((generation, Some(mirror.latest()?)));
        }
        self.floor = mirror.floor;
        self.snapshot = snapshot;
        if let Some(generation) = snapshot.generation {
            self.observed_generation = Some(generation);
        }
        self.health = page.health;
        self.synced = Some(Instant::now());
        if page.health.observation_failed {
            return Err(RuntimeError::ObserveFailed);
        }
        Ok(snapshot)
    }

    fn final_snapshot(&self) -> std::result::Result<ProcessSnapshot, RuntimeError> {
        if self.health.orphan_running
            || self.health.launch_unresolved
            || self.health.observation_failed
            || self.health.save_state_unknown
            || self.health.save_lease_stranded
            || self
                .writer
                .as_ref()
                .is_some_and(|writer| !writer.is_finished())
        {
            return Err(RuntimeError::ObserveFailed);
        }
        if crate::record::read(&self.shutdown_directory)
            .map_err(|_| RuntimeError::ObserveFailed)?
            .is_some()
            || crate::record::read_intent(&self.shutdown_directory)
                .map_err(|_| RuntimeError::ObserveFailed)?
                .is_some()
        {
            return Err(RuntimeError::ObserveFailed);
        }
        let receipt = crate::record::read_shutdown(&self.shutdown_directory)
            .map_err(|_| RuntimeError::ObserveFailed)?
            .ok_or(RuntimeError::ObserveFailed)?;
        if receipt.supervisor_pid != self.supervisor_pid
            || receipt.launch_identity != self.launch_identity
        {
            return Err(RuntimeError::ObserveFailed);
        }
        let exit = receipt
            .exit
            .as_ref()
            .map(wire::exit_from_wire)
            .transpose()
            .map_err(|_| RuntimeError::ObserveFailed)?;
        match (self.observed_generation, exit) {
            (Some(known), Some(exit)) if known == exit.generation => Ok(ProcessSnapshot {
                generation: None,
                phase: ProcessPhase::Stopped,
                output_failed: exit.output_failed,
                stdin_failed: exit.stdin_failed,
                last_exit: Some(exit),
            }),
            (None, None)
                if self.snapshot.generation.is_none() && self.snapshot.last_exit.is_none() =>
            {
                Ok(self.snapshot)
            }
            _ => Err(RuntimeError::ObserveFailed),
        }
    }

    fn reap_writer(&mut self) {
        if self.writer.as_ref().is_some_and(JoinHandle::is_finished)
            && let Some(writer) = self.writer.take()
        {
            let _ = writer.join();
        }
    }

    pub fn start_guarded<E>(
        &mut self,
        guard: impl FnOnce(ProcessSnapshot) -> std::result::Result<(), E>,
    ) -> std::result::Result<GenerationId, GuardedError<E>> {
        let mut snapshot = self.sync(true)?;
        if snapshot.generation.is_none()
            && self.supervisor_version() != Some(crate::RELEASE_VERSION)
        {
            self.release_idle();
        }
        if self.released {
            self.ensure_available()
                .map_err(|_| RuntimeError::SpawnFailed)?;
            snapshot = self.sync(true)?;
        }
        if self.final_shutdown {
            return Err(RuntimeError::GenerationUnavailable.into());
        }
        if snapshot.generation.is_some()
            || self.health.orphan_running
            || self.health.launch_unresolved
        {
            return Err(RuntimeError::AlreadyOwned.into());
        }
        let prepared = self
            .client
            .prepare()
            .map_err(|_| RuntimeError::SpawnFailed)?;
        guard(snapshot).map_err(GuardedError::Guard)?;
        let reply = prepared.send(
            Op::Start {
                launch_identity: self.launch_identity.clone(),
            },
            START_WAIT,
        );
        let _ = self.sync(true);
        match reply {
            Ok(Reply::Started { generation }) => {
                let generation = GenerationId::parse_hex(&generation)
                    .map_err(|_| RuntimeError::StartupUncertain)?;
                self.observed_generation = Some(generation);
                Ok(generation)
            }
            // Nothing was written: the guard's effect marker records a failed start.
            Err(error) if client::unsent(error) => Err(RuntimeError::SpawnFailed.into()),
            Ok(Reply::Refused { code }) => Err(refused_without_effect(&code)
                .unwrap_or(RuntimeError::StartupUncertain)
                .into()),
            _ => Err(RuntimeError::StartupUncertain.into()),
        }
    }

    /// Graceful stop and bounded wait; never escalates to kill.
    pub fn stop(
        &mut self,
        generation: GenerationId,
        timeout: Duration,
    ) -> std::result::Result<WaitOutcome, RuntimeError> {
        let wait_ms =
            u32::try_from(timeout.as_millis()).map_err(|_| RuntimeError::InvalidTimeout)?;
        if wait_ms > wire::MAX_WAIT_MS {
            return Err(RuntimeError::InvalidTimeout);
        }
        let reply = self.client.call(
            Op::Stop {
                generation: generation.to_hex(),
                wait_ms,
            },
            timeout,
        );
        let _ = self.sync(true);
        match reply {
            Err(error) if client::unsent(error) => Err(RuntimeError::StdinUnavailable),
            reply => outcome(reply),
        }
    }

    pub fn force_kill_guarded<E>(
        &mut self,
        generation: GenerationId,
        timeout: Duration,
        guard: impl FnOnce(ProcessSnapshot) -> std::result::Result<(), E>,
    ) -> std::result::Result<WaitOutcome, GuardedError<E>> {
        let wait_ms =
            u32::try_from(timeout.as_millis()).map_err(|_| RuntimeError::InvalidTimeout)?;
        if wait_ms > wire::MAX_WAIT_MS {
            return Err(RuntimeError::InvalidTimeout.into());
        }
        let snapshot = self.sync(true)?;
        if snapshot.generation != Some(generation) || snapshot.phase == ProcessPhase::Draining {
            return Err(RuntimeError::StaleGeneration.into());
        }
        let prepared = self
            .client
            .prepare()
            .map_err(|_| RuntimeError::KillFailed)?;
        guard(snapshot).map_err(GuardedError::Guard)?;
        let reply = prepared.send(
            Op::Kill {
                generation: generation.to_hex(),
                wait_ms,
            },
            timeout,
        );
        let _ = self.sync(true);
        match reply {
            Err(error) if client::unsent(error) => Err(RuntimeError::KillFailed.into()),
            Ok(Reply::Refused { code }) => Err(refused_without_effect(&code)
                .unwrap_or(RuntimeError::ThreadFailed)
                .into()),
            Ok(reply @ (Reply::Exited { .. } | Reply::TimedOut { .. })) => {
                outcome(Ok(reply)).map_err(GuardedError::Runtime)
            }
            // Written, reply lost: the kill may have happened. Never a no-effect failure.
            _ => Err(RuntimeError::ThreadFailed.into()),
        }
    }

    pub fn queue_stop_guarded<E, F>(
        &mut self,
        generation: GenerationId,
        guard: F,
    ) -> std::result::Result<GuardedInput<E>, RuntimeError>
    where
        E: Send + 'static,
        F: FnMut() -> std::result::Result<(), E> + Send + 'static,
    {
        self.poll()?;
        if self.snapshot.generation != Some(generation)
            || self.snapshot.phase == ProcessPhase::Draining
        {
            return Err(RuntimeError::StaleGeneration);
        }
        self.dispatch(
            Op::QueueStop {
                generation: generation.to_hex(),
            },
            guard,
        )
    }

    pub fn queue_command_guarded<E, F>(
        &mut self,
        generation: GenerationId,
        line: &str,
        guard: F,
    ) -> std::result::Result<GuardedInput<E>, RuntimeError>
    where
        E: Send + 'static,
        F: FnMut() -> std::result::Result<(), E> + Send + 'static,
    {
        if !valid_command(line) {
            return Err(RuntimeError::InvalidCommand);
        }
        self.require_running(generation)?;
        self.dispatch(
            Op::Command {
                generation: generation.to_hex(),
                line: line.to_owned(),
            },
            guard,
        )
    }
    pub fn queue_sleep_stop_guarded<E, F>(
        &mut self,
        generation: GenerationId,
        guard: F,
    ) -> std::result::Result<GuardedInput<E>, RuntimeError>
    where
        E: Send + 'static,
        F: FnMut() -> std::result::Result<(), E> + Send + 'static,
    {
        self.require_running(generation)?;
        self.dispatch(
            Op::SleepStop {
                generation: generation.to_hex(),
                expect_latest: 0,
            },
            guard,
        )
    }

    pub fn queue_list_guarded<E, F>(
        &mut self,
        generation: GenerationId,
        guard: F,
    ) -> std::result::Result<GuardedInput<E>, RuntimeError>
    where
        E: Send + 'static,
        F: FnMut() -> std::result::Result<(), E> + Send + 'static,
    {
        self.require_running(generation)?;
        self.dispatch(
            Op::List {
                generation: generation.to_hex(),
                // Replaced on the writer with the mirrored position held by the guard.
                expect_latest: 0,
            },
            guard,
        )
    }

    /// The supervisor recorded graceful admission when it acknowledged the write.
    pub fn acknowledge_guarded_stop(
        &mut self,
        generation: GenerationId,
    ) -> std::result::Result<(), RuntimeError> {
        if self.snapshot.generation == Some(generation)
            && self.snapshot.phase == ProcessPhase::Running
        {
            self.snapshot.phase = ProcessPhase::Stopping;
        }
        Ok(())
    }

    fn require_running(
        &mut self,
        generation: GenerationId,
    ) -> std::result::Result<(), RuntimeError> {
        self.poll()?;
        if self.snapshot.generation != Some(generation)
            || self.snapshot.phase != ProcessPhase::Running
        {
            return Err(RuntimeError::StaleGeneration);
        }
        Ok(())
    }

    /// One owned writer request at a time, like the local single stdin writer. On that
    /// worker: prepare the connection, run the guard, then send. For a player list the
    /// guard runs while the mirror is held, and the supervisor writes only if nothing
    /// was emitted after the mirrored position, so every later line follows the write.
    fn dispatch<E, F>(
        &mut self,
        op: Op,
        mut guard: F,
    ) -> std::result::Result<GuardedInput<E>, RuntimeError>
    where
        E: Send + 'static,
        F: FnMut() -> std::result::Result<(), E> + Send + 'static,
    {
        self.reap_writer();
        if self.writer.is_some() {
            return Err(RuntimeError::StdinBusy);
        }
        let (sender, receiver) = mpsc::sync_channel(1);
        let client = self.client.clone();
        let mirror = self.mirror.clone();
        let writer = std::thread::Builder::new()
            .name("vesta-supervisor-writer".into())
            .spawn(move || {
                let result = (|| {
                    let prepared = client
                        .prepare()
                        .map_err(|_| GuardedError::Runtime(RuntimeError::StdinUnavailable))?;
                    let op = match op {
                        Op::SleepStop { generation, .. } => {
                            let mirror = mirror.lock().unwrap_or_else(|poison| poison.into_inner());
                            guard().map_err(GuardedError::Guard)?;
                            Op::SleepStop {
                                generation,
                                expect_latest: mirror.cursor,
                            }
                        }
                        Op::List { generation, .. } => {
                            let mirror = mirror.lock().unwrap_or_else(|poison| poison.into_inner());
                            guard().map_err(GuardedError::Guard)?;
                            Op::List {
                                generation,
                                expect_latest: mirror.cursor,
                            }
                        }
                        op => {
                            guard().map_err(GuardedError::Guard)?;
                            op
                        }
                    };
                    match prepared.send(op, client::DELIVERY_WAIT) {
                        Ok(Reply::Delivered) => Ok(()),
                        Ok(Reply::Refused { code }) => Err(GuardedError::Runtime(
                            refused_without_effect(&code).unwrap_or(RuntimeError::ThreadFailed),
                        )),
                        Err(error) if client::unsent(error) => {
                            Err(GuardedError::Runtime(RuntimeError::StdinUnavailable))
                        }
                        // Sent with no reply: delivery is unknown, never denied.
                        _ => Err(GuardedError::Runtime(RuntimeError::ThreadFailed)),
                    }
                })();
                let _ = sender.send(result);
            })
            .map_err(|_| RuntimeError::ThreadFailed)?;
        self.writer = Some(writer);
        Ok(GuardedInput::from_receiver(receiver))
    }
}

fn outcome(reply: Result<Reply>) -> std::result::Result<WaitOutcome, RuntimeError> {
    match reply {
        Ok(Reply::Exited { exit }) => wire::exit_from_wire(&exit)
            .map(WaitOutcome::Exited)
            .map_err(|_| RuntimeError::ObserveFailed),
        Ok(Reply::TimedOut { snapshot }) => wire::snapshot_from_wire(&snapshot)
            .map(WaitOutcome::TimedOut)
            .map_err(|_| RuntimeError::ObserveFailed),
        Ok(Reply::Refused { code }) => Err(classify(&code).unwrap_or(RuntimeError::ObserveFailed)),
        _ => Err(RuntimeError::ObserveFailed),
    }
}

impl Drop for RemoteProcess {
    fn drop(&mut self) {
        // Bounded by the client's request deadlines; never detached.
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
        self.release_idle();
    }
}
