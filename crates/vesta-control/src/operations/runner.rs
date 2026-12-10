//! Trusted, closed, autonomously driven operation ownership.
//!
//! One driver owns the native process, exact claims and OS/DB owner. Ordinary
//! shutdown is observation-only; explicit system shutdown separately requests a
//! graceful stop while preserving the owner's reboot startup intent. A timeout
//! keeps the same JoinHandle and all native IO handles. Drop requests shutdown
//! and joins to real completion; an uncooperative child/writer can block forever.
use super::{
    Claim, FinishOutcome, GameCommand, OperationError, OperationErrorCode, OperationId, Operations,
    OperationsResult, OwnerSession, SourceRevision,
    game::{GameLifecycle, LiveGameView},
    players::{QueryDriver, QueryEndpoint},
};
use std::{
    fmt,
    sync::mpsc,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use vesta_game_runtime::process::{
    GenerationId, GuardedError, GuardedInput, LaunchSpec, ProcessPhase, ProcessSnapshot,
    RuntimeError, WaitOutcome,
};
use vesta_state::StateError;

const DRIVER_INTERVAL: Duration = Duration::from_millis(5);
// A quiet running game needs exit/readiness observation, not 200 polls/second.
// Admitted work increments Wake's version and interrupts this wait immediately.
const QUIET_RUNNING_INTERVAL: Duration = Duration::from_millis(25);
// Direct Operations callers that bypass RuntimeHandle still get picked up, but
// the idle driver does not acquire a SQLite writer transaction every 5 ms.
const IDLE_QUEUE_PROBE: Duration = Duration::from_secs(1);
const IDLE_WAKE_INTERVAL: Duration = Duration::from_millis(250);
const MAX_SHUTDOWN_WAIT: Duration = Duration::from_secs(300);
const DEFAULT_STOP_WAIT: Duration = Duration::from_secs(10);

// Pure completion policy used by Active::Exit. Draining, uncertainty and missing
// deadlines are never time-based evidence of returned/joined native work.
fn stop_deadline_elapsed(
    phase: ProcessPhase,
    uncertain: Option<&'static str>,
    deadline: Option<Instant>,
    now: Instant,
) -> bool {
    uncertain.is_none()
        && matches!(phase, ProcessPhase::Running | ProcessPhase::Stopping)
        && deadline.is_some_and(|deadline| now >= deadline)
}

/// Bounded ownership facts, not readiness, console data or execution authority.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RunnerStatus {
    pub dispatch_stopped: bool,
    pub driver_finished: bool,
    pub active_operation: Option<OperationId>,
    pub owned_generation: Option<GenerationId>,
    pub last_error_code: Option<&'static str>,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ShutdownOutcome {
    Complete,
    TimedOut(RunnerStatus),
}

#[derive(Default)]
struct Observation {
    active: Option<OperationId>,
    last_error: Option<&'static str>,
}
#[derive(Clone, Copy)]
struct PlayerCount {
    generation: GenerationId,
    online: u32,
    max: u32,
    observed_at_ms: i64,
    cursor: u64,
}

struct DriverState {
    // This is the kernel's exact shared stopping flag, not a delayed mirror.
    stopping: Arc<AtomicBool>,
    system_shutdown: AtomicBool,
    detaching: AtomicBool,
    system_admission_closed: AtomicBool,
    queue_pending: AtomicBool,
    wake: Arc<WorkWake>,
    observation: Mutex<Observation>,
    view: Arc<LiveGameView>,
    players: QueryEndpoint,
    ticks: super::tick_poll::Endpoint,
    console: vesta_game_runtime::console::ConsoleCapture,
    player_count: Mutex<Option<PlayerCount>>,
    metrics: tokio::sync::watch::Sender<i64>,
    offline: Mutex<OfflineDesired>,
}
#[derive(Default)]
struct WorkWake {
    version: Mutex<u64>,
    changed: Condvar,
}
impl WorkWake {
    fn version(&self) -> u64 {
        *self
            .version
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
    fn notify(&self) {
        let mut version = self
            .version
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *version = version.wrapping_add(1);
        self.changed.notify_all();
    }
    fn wait_for_change(&self, observed: u64, timeout: Duration) -> bool {
        let version = self
            .version
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if *version != observed {
            return true;
        }
        let (version, _) = self
            .changed
            .wait_timeout_while(version, timeout, |current| *current == observed)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *version != observed
    }
}
impl DriverState {
    fn new(
        owner: &OwnerSession,
        game: &GameLifecycle,
    ) -> (Arc<Self>, QueryDriver, super::tick_poll::Driver) {
        let stopping = owner.stop_flag();
        let (players, queries) = QueryDriver::new(
            owner.operations().clone(),
            stopping.clone(),
            game.view.clone(),
            game.console.clone(),
        );
        let (ticks, tick_driver) = super::tick_poll::Driver::new(
            owner.operations().clone(),
            stopping.clone(),
            game.view.clone(),
            game.console.clone(),
        );
        (
            Arc::new(Self {
                stopping,
                system_shutdown: AtomicBool::new(false),
                detaching: AtomicBool::new(false),
                system_admission_closed: AtomicBool::new(false),
                queue_pending: AtomicBool::new(true),
                wake: Arc::default(),
                observation: Mutex::new(Observation::default()),
                view: game.view.clone(),
                players,
                ticks,
                console: game.console.clone(),
                player_count: Mutex::new(None),
                metrics: tokio::sync::watch::channel(0).0,
                offline: Mutex::new(OfflineDesired::default()),
            }),
            queries,
            tick_driver,
        )
    }
    fn error(&self, code: &'static str) {
        let mut observation = self
            .observation
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        observation.last_error = Some(code);
    }
    fn active(&self, id: Option<OperationId>) {
        self.observation
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .active = id;
    }
    fn stop(&self) {
        self.stopping.store(true, Ordering::Release);
        self.wake.notify();
    }
    fn notify_queue(&self) {
        self.queue_pending.store(true, Ordering::Release);
        self.wake.notify();
    }
}
#[derive(Default)]
struct OfflineDesired {
    configuration: Option<vesta_game_runtime::offline::Configuration>,
    wakes: Vec<std::net::IpAddr>,
    error: Option<&'static str>,
}

/// Concrete trusted host composition. Only the literal LaunchSpec passed by
/// trusted host code is executable; operation input cannot select executable,
/// argv, cwd, URL, handler or authority. Console text is a bounded desired command,
/// not a launch option or authorization proof. Opening never starts a game
/// except by executing an already-admitted, currently authorized queued Start.
///
/// No manual tick is required. The bounded driver observes/polls and dispatches
/// the closed lifecycle/console enum. There is no arbitrary public registry.
pub struct OperationRuntime {
    operations: Operations,
    shared: Arc<DriverState>,
    // Never detached on timeout. Taking this is allowed only for actual join.
    driver: Option<JoinHandle<OperationsResult<()>>>,
    local: LocalRuntime,
    start_block: super::game::StartGate,
}

/// Trusted OS-local host adapter only. Not a Subject, credential or remote grant.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LocalAction {
    Start,
    Stop,
    Restart,
}

struct LocalRequest {
    command: LocalCommand,
    reply: mpsc::SyncSender<Result<(), &'static str>>,
}
#[allow(clippy::large_enum_variant)]
enum LocalCommand {
    Lifecycle(LocalAction),
    ReplaceLaunch(LaunchReplacement),
    EnsureSupervisor,
}

struct LaunchReplacement {
    launch: LaunchSpec,
    identity: String,
    staged: String,
    hold_token: Option<String>,
}

/// A bounded mailbox into the existing sole process owner. Host code must expose
/// this only through an authenticated same-account native local channel.
#[derive(Clone)]
pub struct LocalRuntime {
    sender: mpsc::SyncSender<LocalRequest>,
    wake: Arc<WorkWake>,
    shared: Arc<DriverState>,
}
impl LocalRuntime {
    /// Closed trusted host hook, unavailable to remote operation input.
    pub(crate) fn replace_stopped_launch(
        &self,
        launch: LaunchSpec,
        identity: String,
        staged: String,
        hold_token: Option<String>,
    ) -> Result<(), &'static str> {
        self.send(LocalCommand::ReplaceLaunch(LaunchReplacement {
            launch,
            identity,
            staged,
            hold_token,
        }))
    }
    /// Same trusted local adapter as lifecycle commands; never exposed by RuntimeHandle.
    pub fn query_players(
        &self,
        timeout: Duration,
    ) -> super::players::PlayerQueryResult<super::players::PlayerObservation> {
        self.shared.view.revision()?;
        let generation = self
            .shared
            .view
            .snapshot()?
            .generation
            .ok_or(super::players::PlayerQueryError::NotRunning)?;
        self.shared.players.query_local(generation, timeout)
    }
    pub fn game_snapshot(&self) -> OperationsResult<ProcessSnapshot> {
        self.shared.view.revision()?;
        self.shared.view.snapshot()
    }
    pub fn readiness(&self) -> OperationsResult<super::readiness::ReadinessView> {
        self.shared.view.readiness()
    }
    pub fn request(&self, action: LocalAction) -> Result<(), &'static str> {
        self.send(LocalCommand::Lifecycle(action))
    }

    fn send(&self, command: LocalCommand) -> Result<(), &'static str> {
        let (reply, receiver) = mpsc::sync_channel(1);
        self.sender
            .try_send(LocalRequest { command, reply })
            .map_err(|error| match error {
                mpsc::TrySendError::Full(_) => "local_runtime_busy",
                mpsc::TrySendError::Disconnected(_) => "local_runtime_unavailable",
            })?;
        // Wake an idle operation driver immediately; local work is not required
        // to wait for the fallback durable-queue scan.
        self.wake.notify();
        // Once queued the request is not cancelled by a caller timeout. Only the
        // sole owner produces an outcome; channel clients may lose that outcome.
        receiver.recv().map_err(|_| "local_runtime_unavailable")?
    }
}
impl fmt::Debug for OperationRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OperationRuntime")
            .field(
                "dispatch_stopped",
                &self.shared.stopping.load(Ordering::Acquire),
            )
            .field("driver_owned", &self.driver.is_some())
            .finish_non_exhaustive()
    }
}
/// Cloneable observations/admission, without local-owner commands or process ownership.
#[derive(Clone)]
pub struct RuntimeHandle {
    operations: Operations,
    local: LocalRuntime,
    shared: Arc<DriverState>,
    start_block: super::game::StartGate,
}
impl RuntimeHandle {
    pub(crate) fn ensure_supervisor(&self) -> Result<(), &'static str> {
        self.local.send(LocalCommand::EnsureSupervisor)
    }

    pub(crate) fn is_supervised(&self) -> bool {
        self.shared.view.is_supervised()
    }
    pub(crate) fn block_starts(&self) -> super::game::StartBlock {
        self.start_block.block()
    }
    /// Trusted host adapter only. Actual socket changes run in the sole game owner.
    pub(crate) fn configure_offline(
        &self,
        configuration: Option<vesta_game_runtime::offline::Configuration>,
    ) -> Result<Vec<std::net::IpAddr>, &'static str> {
        if let Some(config) = &configuration {
            config.validate()?;
        }
        let mut desired = self
            .shared
            .offline
            .lock()
            .map_err(|_| "offline_configuration_failed")?;
        desired.configuration = configuration;
        self.shared.wake.notify();
        let wakes = std::mem::take(&mut desired.wakes);
        desired.error.take().map_or(Ok(wakes), Err)
    }
    /// Check the server-owned live generation in the same admission writer,
    /// after exact retry retrieval and before creating a new operation.
    pub fn submit_game(
        &self,
        subject: &crate::identity::Subject,
        command: GameCommand,
        idempotency_key: &str,
    ) -> OperationsResult<super::Admission> {
        if self.shared.system_admission_closed.load(Ordering::Acquire) {
            return Err(OperationError::rejected(OperationErrorCode::OwnerStopping));
        }
        let result = self.operations.admit_with_view(
            subject,
            command.operation_type(),
            &command.canonical_input()?,
            Some(idempotency_key),
            Some(&self.shared.view),
            super::ModerationOrigin::Request,
        );
        if result.is_ok() {
            self.shared.notify_queue();
        }
        result
    }

    pub(crate) fn submit_whitelist_sync(
        &self,
        subject: &crate::identity::Subject,
        generation: GenerationId,
        change: &super::WhitelistSyncChange,
    ) -> OperationsResult<super::Admission> {
        if self.shared.system_admission_closed.load(Ordering::Acquire) {
            return Err(OperationError::rejected(OperationErrorCode::OwnerStopping));
        }
        use crate::moderation::ModerationAction;
        let action = if change.add {
            ModerationAction::WhitelistAdd {
                player: change.name.clone(),
            }
        } else {
            ModerationAction::WhitelistRemove {
                player: change.name.clone(),
            }
        };
        let command = GameCommand::Moderate {
            expected_generation: generation,
            action,
        };
        let key = format!("whitelist-sync:{}", uuid::Uuid::new_v4());
        let result = self.operations.admit_with_view(
            subject,
            command.operation_type(),
            &command.canonical_input()?,
            Some(&key),
            Some(&self.shared.view),
            super::ModerationOrigin::WhitelistSync(change),
        );
        if result.is_ok() {
            self.shared.notify_queue();
        }
        result
    }

    pub(crate) fn submit_moderation_expiry(
        &self,
        subject: &crate::identity::Subject,
        generation: GenerationId,
        player: String,
        id: i64,
    ) -> OperationsResult<super::Admission> {
        if self.shared.system_admission_closed.load(Ordering::Acquire) {
            return Err(OperationError::rejected(OperationErrorCode::OwnerStopping));
        }
        let command = GameCommand::Moderate {
            expected_generation: generation,
            action: crate::moderation::ModerationAction::Pardon { player },
        };
        let result = self.operations.admit_with_view(
            subject,
            command.operation_type(),
            &command.canonical_input()?,
            Some(&format!("moderation-expiry:{id}:{}", generation.to_hex())),
            Some(&self.shared.view),
            super::ModerationOrigin::Expiry(id),
        );
        if result.is_ok() {
            self.shared.notify_queue();
        }
        result
    }

    pub(super) fn notify_queued(&self) {
        self.shared.notify_queue();
    }

    pub(super) fn operations(&self) -> &Operations {
        &self.operations
    }
    pub(crate) fn source_revision(&self) -> OperationsResult<SourceRevision> {
        self.shared.view.revision()
    }
    pub(super) fn player_queries(&self) -> &QueryEndpoint {
        &self.shared.players
    }
    pub fn player_roster_revision(&self, generation: Option<GenerationId>) -> Option<u64> {
        self.shared.players.roster_revision(generation?)
    }
    pub fn last_player_count(&self, generation: Option<GenerationId>) -> Option<(u32, i64)> {
        let generation = generation?;
        if let Some(count) = self.shared.players.roster_count(generation).ok()? {
            return Some(count);
        }
        self.shared
            .player_count
            .lock()
            .ok()?
            .filter(|v| v.generation == generation)
            .map(|v| (v.online, v.observed_at_ms))
    }
    pub(crate) fn last_player_max(&self, generation: Option<GenerationId>) -> Option<u32> {
        let generation = generation?;
        self.shared
            .player_count
            .lock()
            .ok()?
            .filter(|count| count.generation == generation)
            .map(|count| count.max)
    }
    pub(super) fn remember_players(&self, value: &super::players::PlayerObservation) {
        if let Ok(mut count) = self.shared.player_count.lock()
            && self.shared.view.snapshot().ok().and_then(|v| v.generation)
                == Some(value.generation())
            && count.is_none_or(|v| {
                v.generation != value.generation() || v.cursor <= value.response_cursor()
            })
        {
            *count = Some(PlayerCount {
                generation: value.generation(),
                online: value.list().online(),
                max: value.list().max(),
                observed_at_ms: value.observed_at_ms(),
                cursor: value.response_cursor(),
            });
        }
    }
    /// Latest-only notification, not a data/authority queue. Subscribe before
    /// reading the initial snapshot to avoid racing a sampler publication.
    pub fn metrics_notifications(&self) -> tokio::sync::watch::Receiver<i64> {
        self.shared.metrics.subscribe()
    }
    pub(crate) fn metrics_published(&self, revision: i64) {
        self.shared.metrics.send_if_modified(|old| {
            if *old == revision {
                false
            } else {
                *old = revision;
                true
            }
        });
    }
    pub fn game_snapshot(&self) -> OperationsResult<ProcessSnapshot> {
        self.shared.view.snapshot()
    }
    pub(crate) fn metrics_poll(
        &self,
        generation: GenerationId,
        adapter: crate::metrics::ticks::Adapter,
        revision: i64,
    ) -> Option<std::sync::mpsc::Receiver<Result<crate::metrics::ticks::Observation, ()>>> {
        self.shared.ticks.submit(generation, adapter, revision)
    }
    pub(crate) fn metrics_identity(&self) -> Option<(GenerationId, u32, u64)> {
        self.shared.view.native_identity()
    }
    pub fn game_observation(&self) -> OperationsResult<(ProcessSnapshot, Option<u64>)> {
        self.shared.view.observation()
    }
    /// Separate-supervisor conditions (crash restart, orphan, unresolved launch);
    /// `None` when this agent owns the game process itself.
    pub fn supervision(&self) -> OperationsResult<Option<vesta_supervisor::wire::Health>> {
        self.shared.view.supervision()
    }
    pub fn supervisor_version(&self) -> OperationsResult<Option<String>> {
        self.shared.view.supervisor_version()
    }

    pub fn supervisor_update_pending(&self) -> OperationsResult<bool> {
        let running = self.game_snapshot()?.generation.is_some();
        let orphan = self
            .supervision()?
            .is_some_and(|health| health.orphan_running);
        Ok((running || orphan)
            && self.is_supervised()
            && self.supervisor_version()?.as_deref() != Some(vesta_supervisor::RELEASE_VERSION))
    }

    /// Starting/ready/degraded evidence for the current generation.
    pub fn readiness(&self) -> OperationsResult<super::readiness::ReadinessView> {
        self.shared.view.readiness()
    }
    pub fn operations_service(&self) -> &Operations {
        &self.operations
    }
    pub fn console_snapshot(
        &self,
        after: u64,
        limit: usize,
    ) -> Result<vesta_game_runtime::console::ConsolePage, vesta_game_runtime::console::ConsoleError>
    {
        self.shared.console.snapshot(after, limit)
    }

    pub fn console_before(
        &self,
        before: Option<u64>,
        limit: usize,
    ) -> Result<
        (
            vesta_game_runtime::console::ConsolePage,
            Option<vesta_game_runtime::console::ConsoleLine>,
        ),
        vesta_game_runtime::console::ConsoleError,
    > {
        self.shared.console.snapshot_before(before, limit)
    }
}
impl OperationRuntime {
    pub fn network_handle(&self) -> RuntimeHandle {
        RuntimeHandle {
            operations: self.operations.clone(),
            local: self.local.clone(),
            shared: self.shared.clone(),
            start_block: self.start_block.clone(),
        }
    }
    pub fn open(operations: Operations, launch: LaunchSpec) -> OperationsResult<Self> {
        Self::open_with_stop_timeout(operations, launch, DEFAULT_STOP_WAIT)
    }

    /// Trusted host timeout, never operation-selected launch/authority input. The
    /// stop deadline starts only after actual native-write acknowledgement.
    pub fn open_with_stop_timeout(
        operations: Operations,
        launch: LaunchSpec,
        stop_wait: Duration,
    ) -> OperationsResult<Self> {
        Self::open_lifecycle(operations, GameLifecycle::new(launch), stop_wait)
    }

    /// Drive a game owned by the separate supervisor. Shutting this runtime down
    /// never stops that game; it only ends this agent's observation and dispatch.
    pub fn open_supervised(
        operations: Operations,
        remote: vesta_supervisor::RemoteProcess,
        readiness: vesta_game_runtime::readiness::ReadinessConfig,
        gate: super::game::StartGate,
    ) -> OperationsResult<Self> {
        Self::open_lifecycle(
            operations,
            GameLifecycle::supervised(remote)
                .with_readiness(readiness)
                .with_start_gate(gate),
            DEFAULT_STOP_WAIT,
        )
    }

    /// An agent-owned game with trusted readiness settings.
    pub fn open_with_readiness(
        operations: Operations,
        launch: LaunchSpec,
        readiness: vesta_game_runtime::readiness::ReadinessConfig,
        gate: super::game::StartGate,
    ) -> OperationsResult<Self> {
        Self::open_lifecycle(
            operations,
            GameLifecycle::new(launch)
                .with_readiness(readiness)
                .with_start_gate(gate),
            DEFAULT_STOP_WAIT,
        )
    }

    fn open_lifecycle(
        operations: Operations,
        mut game: GameLifecycle,
        stop_wait: Duration,
    ) -> OperationsResult<Self> {
        if stop_wait > MAX_SHUTDOWN_WAIT {
            return Err(OperationError::rejected(OperationErrorCode::InvalidRequest));
        }
        // Kernel owner is from this exact DB, acquires one OS lock, reconciles,
        // and retains a runtime DB lease before any native or driver work.
        let owner = operations.open_owner()?;
        let _ = operations.prepare_server_icon();
        game.content_files = operations.content_files.clone();
        let operations = owner.operations().clone();
        let start_block = game.start_block.clone();
        let (shared, players, ticks) = DriverState::new(&owner, &game);
        let local_wake = shared.wake.clone();
        let (local_sender, local_receiver) = mpsc::sync_channel(1);
        let mut worker = Driver {
            local_receiver,
            owner,
            game,
            players,
            ticks,
            active: None,
            shared: shared.clone(),
            stop_wait,
            system_stop: SystemStop::default(),
            observation_uncertain: None,
            #[cfg(test)]
            after_dispatch: None,
        };
        let driver = thread::Builder::new()
            .name("vesta-operation-runner".into())
            .spawn(move || {
                // Driver's observation-only Drop retains every native child/IO
                // worker even during unwind. Panic never triggers auto-kill.
                let result =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| worker.run()));
                match result {
                    Ok(result) => result,
                    Err(_) => {
                        worker.shared.error("state_operation_worker_panicked");
                        worker.shared.stop();
                        Err(StateError::new("state_operation_worker_panicked").into())
                    }
                }
            })
            .map_err(|_| StateError::new("state_operation_worker_start_failed"))?;
        Ok(Self {
            operations,
            shared: shared.clone(),
            driver: Some(driver),
            start_block,
            local: LocalRuntime {
                sender: local_sender,
                wake: local_wake,
                shared: shared.clone(),
            },
        })
    }

    /// While set, every start (including restarts and local CLI starts) is refused
    /// with `maintenance_active`. Held by stopped-server backups.
    pub fn start_block(&self) -> super::game::StartGate {
        self.start_block.clone()
    }

    pub fn local_handle(&self) -> LocalRuntime {
        self.local.clone()
    }

    #[cfg(test)]
    pub(super) fn player_queries(&self) -> &QueryEndpoint {
        &self.shared.players
    }
    #[cfg(test)]
    pub(super) fn source_revision(&self) -> OperationsResult<SourceRevision> {
        self.shared.view.revision()
    }
    pub fn game_snapshot(&self) -> OperationsResult<ProcessSnapshot> {
        self.shared.view.snapshot()
    }
    pub fn status(&self) -> OperationsResult<RunnerStatus> {
        let observation = self
            .shared
            .observation
            .lock()
            .map_err(|_| StateError::new("state_operation_runner_unavailable"))?;
        Ok(RunnerStatus {
            dispatch_stopped: self.shared.stopping.load(Ordering::Acquire),
            driver_finished: self.driver.as_ref().is_none_or(JoinHandle::is_finished),
            active_operation: observation.active.clone(),
            owned_generation: self.shared.view.snapshot()?.generation,
            last_error_code: observation.last_error,
        })
    }
    /// Synchronously rejects new claims and delayed native effect gates. Does
    /// not claim that a callback, child or IO thread has actually returned.
    pub fn request_shutdown(&self) {
        self.shared.stop();
    }

    /// Explicit machine/service stop. Close admission now; the sole process
    /// owner sends the fixed graceful stop once earlier native work returns.
    /// Ordinary `shutdown` remains observation-only. This path never records an
    /// owner's manual Stop, so the durable reboot-resume intent is preserved.
    pub(crate) fn request_system_quiescence(&self) {
        self.shared
            .system_admission_closed
            .store(true, Ordering::Release);
        self.shared.stop();
    }

    pub(crate) fn allow_detach(&self) {
        self.shared.detaching.store(true, Ordering::Release);
        self.shared.wake.notify();
    }

    pub fn request_system_shutdown(&self) {
        self.shared.system_shutdown.store(true, Ordering::Release);
        self.request_system_quiescence();
    }

    pub(crate) fn is_shutdown_complete(&self) -> bool {
        self.driver.as_ref().is_none_or(JoinHandle::is_finished)
    }

    /// Bounded observation only. A timeout leaves the exact driver, owner lease,
    /// claims and native handles attached to this runtime for later observation.
    pub fn shutdown(&mut self, timeout: Duration) -> OperationsResult<ShutdownOutcome> {
        if timeout > MAX_SHUTDOWN_WAIT {
            return Err(OperationError::rejected(OperationErrorCode::InvalidRequest));
        }
        let until = Instant::now()
            .checked_add(timeout)
            .ok_or_else(|| OperationError::rejected(OperationErrorCode::InvalidRequest))?;
        self.request_shutdown();
        loop {
            if self.driver.as_ref().is_none_or(JoinHandle::is_finished) {
                if let Some(handle) = self.driver.take() {
                    return handle
                        .join()
                        .map_err(|_| StateError::new("state_operation_worker_panicked"))?
                        .map(|()| ShutdownOutcome::Complete);
                }
                return Ok(ShutdownOutcome::Complete);
            }
            let now = Instant::now();
            if now >= until {
                return Ok(ShutdownOutcome::TimedOut(self.status()?));
            }
            thread::sleep(DRIVER_INTERVAL.min(until.saturating_duration_since(now)));
        }
    }
}
impl Drop for OperationRuntime {
    fn drop(&mut self) {
        self.request_shutdown();
        if let Some(handle) = self.driver.take() {
            // Deliberately unbounded. No timeout, detach, synthetic completion or
            // native stop/kill is an acceptable last-resort ownership substitute.
            let _ = handle.join();
        }
    }
}

#[derive(Clone, Copy)]
enum AfterExit {
    Complete,
    Restart,
    ReleaseSupervisor,
}

enum Active {
    CommandWrite {
        claim: Claim,
        receipt: GuardedInput<OperationError>,
    },
    StopWrite {
        claim: Claim,
        generation: GenerationId,
        receipt: GuardedInput<OperationError>,
        after_exit: AfterExit,
    },
    Exit {
        claim: Claim,
        generation: GenerationId,
        uncertain: Option<&'static str>,
        stop_deadline: Option<Instant>,
        after_exit: AfterExit,
    },
}
impl Active {
    fn id(&self) -> &OperationId {
        match self {
            Self::CommandWrite { claim, .. }
            | Self::StopWrite { claim, .. }
            | Self::Exit { claim, .. } => claim.id(),
        }
    }
}
#[derive(Default)]
struct SystemStop {
    attempted: bool,
    receipt: Option<(GenerationId, GuardedInput<OperationError>)>,
}

struct Driver {
    local_receiver: mpsc::Receiver<LocalRequest>,
    owner: OwnerSession,
    game: GameLifecycle,
    players: QueryDriver,
    ticks: super::tick_poll::Driver,
    active: Option<Active>,
    shared: Arc<DriverState>,
    stop_wait: Duration,
    system_stop: SystemStop,
    // Sticky loss of native observation proof. A later successful poll cannot
    // retroactively turn an uncertain effect into a known timeout/success.
    // Typed native classification, never a database error namespace.
    observation_uncertain: Option<RuntimeError>,
    #[cfg(test)]
    after_dispatch: Option<fn(&mut Driver)>,
}
impl Driver {
    fn note_observation_failure(&mut self, error: RuntimeError) {
        self.observation_uncertain.get_or_insert(error);
        self.game.view.invalidate_revision();
        self.shared.error(error.code());
        self.shared.stop();
    }

    fn retain_observation_failure(&self, first_failure: &mut Option<OperationError>) {
        if let Some(error) = self.observation_uncertain {
            first_failure.get_or_insert_with(|| OperationError::from(error));
        }
    }

    fn run(&mut self) -> OperationsResult<()> {
        let mut offline_tick: Option<Instant> = None;
        let mut icon_tick: Option<Instant> = None;
        let mut last_queue_probe = Instant::now();
        let mut first_failure: Option<OperationError> =
            self.observation_uncertain.map(OperationError::from);
        loop {
            // Capture before observing/dispatching so a concurrent admission
            // between an empty scan and the idle wait cannot be missed.
            let wake_version = self.shared.wake.version();
            if let Err(error) = self.game.observe() {
                self.note_observation_failure(error);
                // No stale Running/Stopping snapshot can expire a stop deadline.
                // Exact claims stay owned until later real exit + every IO join.
                first_failure.get_or_insert_with(|| OperationError::from(error));
            }
            if let Err(error) = self.game.publish() {
                self.shared.error(error.code());
                self.shared.stop();
                first_failure.get_or_insert(error);
            }
            // Observation only: readiness failures never stop dispatch or effects.
            let _ = self.game.track_readiness();
            if self.observation_uncertain.is_none()
                && !self.shared.stopping.load(Ordering::Acquire)
                && icon_tick.is_none_or(|at| at.elapsed() >= Duration::from_secs(1))
            {
                icon_tick = Some(Instant::now());
                self.game.refresh_stopped_icon();
            }
            if offline_tick.is_none_or(|at| at.elapsed() >= Duration::from_millis(250)) {
                offline_tick = Some(Instant::now());
                let configuration = self
                    .shared
                    .offline
                    .lock()
                    .ok()
                    .and_then(|desired| desired.configuration.clone());
                // Never bind to a live generation, even when desired policy persists.
                let configuration = if self.game.process.snapshot().generation.is_none()
                    && self.observation_uncertain.is_none()
                    && !self.shared.stopping.load(Ordering::Acquire)
                {
                    configuration
                } else {
                    None
                };
                let result = self.game.configure_offline(configuration);
                if let Ok(mut desired) = self.shared.offline.lock() {
                    match result {
                        Ok(wakes) => {
                            let remaining = 16usize.saturating_sub(desired.wakes.len());
                            desired.wakes.extend(wakes.into_iter().take(remaining));
                        }
                        Err(code) => desired.error = Some(code),
                    }
                }
            }
            if let Err(error) = self.advance() {
                self.shared.error(error.code());
                self.shared.stop();
                first_failure.get_or_insert(error);
            }
            if let Some(error) = self.players.advance(
                &mut self.game,
                self.active.is_none() && !self.ticks.writer_pending(),
                self.observation_uncertain.is_some(),
            ) {
                self.note_observation_failure(error);
                first_failure.get_or_insert_with(|| OperationError::from(error));
            }
            if let Some(error) = self.ticks.advance(
                &mut self.game,
                self.active.is_none() && !self.players.writer_pending(),
                self.observation_uncertain.is_some(),
            ) {
                self.note_observation_failure(error);
                first_failure.get_or_insert_with(|| OperationError::from(error));
            }
            self.shared
                .active(self.active.as_ref().map(|active| active.id().clone()));
            if !self.owner.healthy() {
                self.shared.stop();
            }
            if let Ok(request) = self.local_receiver.try_recv() {
                let result = if self.shared.stopping.load(Ordering::Acquire)
                    || self.observation_uncertain.is_some()
                {
                    Err("local_runtime_unavailable")
                } else if self.active.is_some()
                    || self.players.writer_pending()
                    || self.ticks.writer_pending()
                {
                    Err("local_runtime_busy")
                } else {
                    match request.command {
                        LocalCommand::ReplaceLaunch(replacement) => {
                            self.game.replace_stopped_launch(
                                replacement.launch,
                                replacement.identity,
                                replacement.staged,
                                replacement.hold_token,
                            )
                        }
                        LocalCommand::Lifecycle(action) => self.execute_local(action),
                        LocalCommand::EnsureSupervisor => self.game.ensure_supervisor(),
                    }
                };
                let _ = request.reply.send(result);
                // Do not dispatch another effect in the same observation cycle.
                continue;
            }
            if self.active.is_none()
                && !self.players.writer_pending()
                && !self.ticks.writer_pending()
                && !self.shared.queue_pending.load(Ordering::Acquire)
                && !self.shared.stopping.load(Ordering::Acquire)
                && last_queue_probe.elapsed() >= IDLE_QUEUE_PROBE
            {
                last_queue_probe = Instant::now();
                // RuntimeHandle admissions wake immediately. This bounded,
                // read-only check discovers queued work admitted through the
                // lower-level Operations facade or another owner path.
                match self.owner.has_queued() {
                    Ok(true) => self.shared.notify_queue(),
                    Ok(false) => {}
                    Err(error) => {
                        self.shared.error(error.code());
                        self.shared.stop();
                        first_failure.get_or_insert(error);
                    }
                }
            }
            if self.shared.stopping.load(Ordering::Acquire) {
                self.owner.stop_claiming();
                if self.shared.system_shutdown.load(Ordering::Acquire)
                    && let Err(error) = self.advance_system_shutdown()
                {
                    self.shared.error(error.code());
                    first_failure.get_or_insert(error);
                }
                let can_detach = !self.shared.system_admission_closed.load(Ordering::Acquire)
                    || self.shared.detaching.load(Ordering::Acquire);
                if !self.game.is_local()
                    && can_detach
                    && !self.shared.system_shutdown.load(Ordering::Acquire)
                    && let Some(Active::Exit { claim, .. }) = self.active.take()
                {
                    // The supervisor, not this agent, owns the game. Waiting for its
                    // exit could block shutdown forever; the outcome is unknown here.
                    if let Err(error) = self.owner.finish(
                        claim,
                        FinishOutcome::Uncertain {
                            code: "game_supervised_outcome_unobserved",
                        },
                    ) {
                        first_failure.get_or_insert(error);
                    }
                }
                if self.active.is_none()
                    && (can_detach || self.shared.system_shutdown.load(Ordering::Acquire))
                    && !self.game.retains_native_child()
                    && self.system_stop.receipt.is_none()
                    && (!self.shared.system_shutdown.load(Ordering::Acquire)
                        || self.game.process.snapshot().generation.is_none())
                    && !self.ticks.writer_pending()
                {
                    if self.game.configure_offline(None).is_err() {
                        first_failure.get_or_insert_with(|| {
                            StateError::new("state_offline_release_uncertain").into()
                        });
                    }
                    return first_failure.map_or(Ok(()), Err);
                }
            } else if self.active.is_none()
                && !self.players.writer_pending()
                && !self.ticks.writer_pending()
                && self.shared.queue_pending.swap(false, Ordering::AcqRel)
            {
                match self.owner.claim_next_with_revision(&self.game.revision()) {
                    Ok(Some(claim)) => {
                        self.shared.active(Some(claim.id().clone()));
                        let result = self.execute(claim);
                        // The claim scan may have consumed several queued rows
                        // before finding one runnable operation. Scan again once
                        // this operation has completed to preserve queue order.
                        self.shared.queue_pending.store(true, Ordering::Release);
                        #[cfg(test)]
                        if let Some(probe) = self.after_dispatch.take() {
                            probe(self);
                        }
                        // Internal native polls can lose observation proof while
                        // execute records the task outcome and returns Ok. Keep
                        // that typed failure even if later polls/joins succeed.
                        self.retain_observation_failure(&mut first_failure);
                        if let Err(error) = result {
                            self.shared.error(error.code());
                            self.shared.stop();
                            first_failure.get_or_insert(error);
                        }
                    }
                    Ok(None) => (),
                    Err(error) => {
                        // An ordinary shutdown can set the exact owner stopping
                        // flag between this loop's dispatch check and the claim.
                        // That refusal is clean stop, not a driver failure: no
                        // claim was taken and no effect gate was reached. Every
                        // other error, and any prior failure, is preserved.
                        match error {
                            OperationError::Rejected {
                                code: OperationErrorCode::OwnerStopping,
                                ..
                            } => self.shared.stop(),
                            error => {
                                self.shared.error(error.code());
                                self.shared.stop();
                                first_failure.get_or_insert(error);
                            }
                        }
                    }
                }
            }
            let quiet = self.active.is_none()
                && !self.players.writer_pending()
                && !self.ticks.writer_pending()
                && !self.shared.stopping.load(Ordering::Acquire);
            if quiet {
                let interval = if self.game.process.snapshot().generation.is_none() {
                    IDLE_WAKE_INTERVAL
                } else {
                    QUIET_RUNNING_INTERVAL
                };
                self.shared.wake.wait_for_change(wake_version, interval);
            } else {
                thread::sleep(DRIVER_INTERVAL);
            }
        }
    }

    fn advance_system_shutdown(&mut self) -> OperationsResult<()> {
        if let Some((generation, mut receipt)) = self.system_stop.receipt.take() {
            match receipt.try_result() {
                None => self.system_stop.receipt = Some((generation, receipt)),
                Some(Ok(())) => self.game.process.acknowledge_guarded_stop(generation)?,
                Some(Err(GuardedError::Guard(error))) => return Err(error),
                Some(Err(GuardedError::Runtime(error))) => {
                    // The supervisor can independently receive the same OS
                    // shutdown and refuse a duplicate request. Keep observing
                    // the exact generation; no refusal is proof of its exit.
                    self.shared.error(error.code());
                }
            }
        }
        if self.system_stop.attempted
            || self.active.is_some()
            || self.players.writer_pending()
            || self.ticks.writer_pending()
            || self.observation_uncertain.is_some()
        {
            return Ok(());
        }
        let snapshot = self.game.process.snapshot();
        let Some(generation) = snapshot.generation else {
            return Ok(());
        };
        self.system_stop.attempted = true;
        // A prior completed native stop already owns delivery. Never send it a
        // second time or reclassify a user-requested stop as a reboot resume.
        if snapshot.phase != ProcessPhase::Running {
            return Ok(());
        }
        let audit = self.owner.operations().audit.clone();
        let guard = move || {
            use vesta_state::audit::{AuditActor, AuditRecord};
            audit.append_record(&AuditRecord::of(
                AuditActor::system("machine-shutdown".into())?,
                "system.game.stop".into(),
                generation.to_hex(),
                "admitted".into(),
                None,
            )?)?;
            Ok::<(), OperationError>(())
        };
        match self.game.process.queue_stop_guarded(generation, guard) {
            Ok(receipt) => self.system_stop.receipt = Some((generation, receipt)),
            Err(error) => self.shared.error(error.code()),
        }
        Ok(())
    }

    fn execute_local(&mut self, action: LocalAction) -> Result<(), &'static str> {
        use vesta_state::audit::{AuditActor, AuditRecord};
        let audit = |outcome: &str| {
            let record = AuditRecord::of(
                AuditActor::system("os-local-cli".into()).map_err(|_| "local_audit_failed")?,
                match action {
                    LocalAction::Start => "local.game.start",
                    LocalAction::Stop => "local.game.stop",
                    LocalAction::Restart => "local.game.restart",
                }
                .into(),
                "configured-game".into(),
                outcome.into(),
                None,
            )
            .map_err(|_| "local_audit_failed")?;
            self.owner
                .operations()
                .audit
                .append_record(&record)
                .map_err(|_| "local_audit_failed")?;
            Ok::<(), &'static str>(())
        };
        audit("admitted")?;
        let result = self.local_effect(action);
        if result.is_ok() {
            let db = &self.owner.operations().db;
            db.write(|c| {
                crate::sleep::lifecycle_finished_in(
                    c,
                    db.server_id(),
                    db.clock().millis(),
                    // Every local action leaves sleep; a start or restart also
                    // records that the game should come back after a restart.
                    match action {
                        LocalAction::Start => "game.start",
                        LocalAction::Stop => "game.stop",
                        LocalAction::Restart => "game.restart",
                    },
                )
            })
            .map_err(|_| "local_outcome_uncertain")?;
            if action == LocalAction::Stop {
                self.game.release_idle_supervisor();
            }
        }
        // Audit failures after an effect are explicitly uncertain, never a retry permit.
        let record = AuditRecord::of(
            AuditActor::system("os-local-cli".into()).map_err(|_| "local_audit_failed")?,
            "local.game.outcome".into(),
            "configured-game".into(),
            if result.is_ok() {
                "succeeded"
            } else {
                "refused_or_failed"
            }
            .into(),
            None,
        )
        .map_err(|_| "local_audit_failed")?;
        self.owner
            .operations()
            .audit
            .append_record(&record)
            .map_err(|_| "local_outcome_uncertain")?;
        result
    }

    fn local_effect(&mut self, action: LocalAction) -> Result<(), &'static str> {
        if !self.owner.healthy() {
            return Err("local_runtime_unavailable");
        }
        if action != LocalAction::Start {
            let generation = self
                .game
                .process
                .snapshot()
                .generation
                .ok_or("local_game_not_running")?;
            match self.game.process.stop(generation, self.stop_wait) {
                Ok(WaitOutcome::Exited(_)) => {}
                Ok(WaitOutcome::TimedOut(_)) => {
                    let _ = self.game.publish();
                    return Err("local_stop_timed_out_no_force_kill");
                }
                Err(error) => {
                    if error == RuntimeError::ObserveFailed {
                        self.note_observation_failure(error);
                    }
                    let _ = self.game.publish();
                    return Err("local_graceful_stop_failed");
                }
            }
        }
        if action != LocalAction::Stop {
            let result = self.game.start(|_| {
                if self.shared.stopping.load(Ordering::Acquire) || !self.owner.healthy() {
                    Err(OperationError::rejected(OperationErrorCode::OwnerStopping))
                } else {
                    Ok(())
                }
            });
            if matches!(
                result,
                Err(GuardedError::Runtime(RuntimeError::ObserveFailed))
            ) {
                self.note_observation_failure(RuntimeError::ObserveFailed);
            }
            self.game.publish().map_err(|_| "local_outcome_uncertain")?;
            result.map_err(|_| "local_start_refused")?;
        }
        self.game.publish().map_err(|_| "local_outcome_uncertain")
    }

    fn execute(&mut self, claim: Claim) -> OperationsResult<()> {
        let command = match self.owner.begin_run(&claim, &self.game.revision()) {
            Ok(command) => command,
            Err(error) => return self.refused(claim, error),
        };
        let command = match command {
            GameCommand::Moderate {
                expected_generation,
                action,
            } => GameCommand::Console {
                expected_generation,
                line: action.render().map_err(|_| super::domain::invalid())?,
            },
            other => other,
        };
        match command {
            GameCommand::Moderate { .. } => unreachable!("rendered above"),
            GameCommand::Console {
                expected_generation,
                line,
            } => {
                let native = self.owner.native_effect_guard(&claim)?;
                let view = self.game.view.clone();
                match self.game.process.queue_command_guarded(
                    expected_generation,
                    &line,
                    move || native.begin_effect(&view.revision()?),
                ) {
                    Ok(receipt) => self.active = Some(Active::CommandWrite { claim, receipt }),
                    Err(error) => {
                        if error == RuntimeError::ObserveFailed {
                            self.note_observation_failure(error);
                        }
                        self.owner
                            .finish(claim, FinishOutcome::Failed { code: error.code() })?;
                    }
                }
            }
            GameCommand::Start => {
                let result = self
                    .game
                    .start(|revision| self.owner.begin_effect(&claim, revision));
                if matches!(
                    &result,
                    Err(GuardedError::Runtime(RuntimeError::ObserveFailed))
                ) {
                    self.note_observation_failure(RuntimeError::ObserveFailed);
                }
                // Publish only outside the DB writer. Even StartupUncertain
                // retains an actual generation and must never look stopped.
                let publication = self.game.publish();
                match result {
                    Ok(generation) => self.succeeded(claim, generation)?,
                    Err(GuardedError::Guard(error)) => self.refused(claim, error)?,
                    Err(GuardedError::Runtime(RuntimeError::StartupUncertain)) => {
                        if let Some(generation) = self.game.process.snapshot().generation {
                            self.active = Some(Active::Exit {
                                claim,
                                generation,
                                uncertain: Some(RuntimeError::StartupUncertain.code()),
                                stop_deadline: None,
                                after_exit: AfterExit::Complete,
                            });
                        } else {
                            self.owner.finish(
                                claim,
                                FinishOutcome::Uncertain {
                                    code: RuntimeError::StartupUncertain.code(),
                                },
                            )?;
                        }
                    }
                    Err(GuardedError::Runtime(error)) => {
                        self.owner
                            .finish(claim, FinishOutcome::Failed { code: error.code() })?;
                    }
                }
                publication?;
            }
            GameCommand::ManualSleep {
                expected_generation,
            }
            | GameCommand::Stop {
                expected_generation,
            }
            | GameCommand::Restart {
                expected_generation,
            }
            | GameCommand::Sleep {
                expected_generation,
                ..
            } => {
                let after_exit = match command {
                    GameCommand::Stop { .. } => AfterExit::ReleaseSupervisor,
                    GameCommand::Restart { .. } => AfterExit::Restart,
                    _ => AfterExit::Complete,
                };
                let sleep_cursor = match command {
                    GameCommand::Sleep {
                        expected_cursor, ..
                    } => Some(expected_cursor),
                    _ => None,
                };
                let native = match self.owner.native_effect_guard(&claim) {
                    Ok(native) => native,
                    Err(error) => return self.refused(claim, error),
                };
                let view = self.game.view.clone();
                // Callback owns exact kernel core/DB lease/OS lock. The reserved
                let console = self.game.console.clone();
                // native generation cannot change before this writer returns.
                let guard = move || {
                    if let Some(cursor) = sleep_cursor {
                        let readiness = view.readiness()?;
                        let current = console
                            .snapshot(0, 1)
                            .map_err(|_| StateError::new("state_sleep_evidence_unavailable"))?;
                        if readiness.generation != Some(expected_generation)
                            || !matches!(readiness.players, Some((0, _)))
                            || current.latest_cursor != cursor
                        {
                            return Err(OperationError::rejected(
                                OperationErrorCode::CancellationRequested,
                            ));
                        }
                    }
                    native.begin_effect(&view.revision()?)
                };
                let result = if sleep_cursor.is_some() {
                    self.game
                        .process
                        .queue_sleep_stop_guarded(expected_generation, guard)
                } else {
                    self.game
                        .process
                        .queue_stop_guarded(expected_generation, guard)
                };
                match result {
                    Ok(receipt) => {
                        self.active = Some(Active::StopWrite {
                            claim,
                            generation: expected_generation,
                            receipt,
                            after_exit,
                        })
                    }
                    Err(error) => {
                        if error == RuntimeError::ObserveFailed {
                            // Admission's native poll is subject to the same
                            // sticky proof-loss rule as run/start/kill polls.
                            self.note_observation_failure(error);
                        }
                        // No callback was admitted and no native effect ran.
                        self.owner
                            .finish(claim, FinishOutcome::Failed { code: error.code() })?;
                    }
                }
            }
            GameCommand::StopSleeping => {
                self.owner
                    .begin_effect(&claim, &self.game.view.revision()?)?;
                self.owner.finish(
                    claim,
                    FinishOutcome::Succeeded {
                        result_json: Some("{}".into()),
                    },
                )?;
            }
            GameCommand::ForceKill {
                expected_generation,
            } => {
                let mut effect_marked = false;
                let result = self.game.kill(expected_generation, |revision| {
                    self.owner.begin_effect(&claim, revision)?;
                    effect_marked = true;
                    Ok(())
                });
                if matches!(
                    &result,
                    Err(GuardedError::Runtime(RuntimeError::ObserveFailed))
                ) {
                    self.note_observation_failure(RuntimeError::ObserveFailed);
                }
                let publication = self.game.publish();
                match result {
                    Ok(WaitOutcome::Exited(_)) => self.succeeded(claim, expected_generation)?,
                    Ok(WaitOutcome::TimedOut(_)) => {
                        self.active = Some(Active::Exit {
                            claim,
                            generation: expected_generation,
                            uncertain: None,
                            stop_deadline: None,
                            after_exit: AfterExit::Complete,
                        })
                    }
                    Err(GuardedError::Guard(error)) => self.refused(claim, error)?,
                    Err(GuardedError::Runtime(error)) => {
                        if effect_marked
                            && self.game.process.snapshot().generation == Some(expected_generation)
                        {
                            self.active = Some(Active::Exit {
                                claim,
                                generation: expected_generation,
                                uncertain: Some(error.code()),
                                stop_deadline: None,
                                after_exit: AfterExit::Complete,
                            });
                        } else if effect_marked && error == RuntimeError::ThreadFailed {
                            // A supervised kill was sent but its reply was lost; the game
                            // being gone now does not prove this request had no effect.
                            self.owner
                                .finish(claim, FinishOutcome::Uncertain { code: error.code() })?;
                        } else {
                            self.owner
                                .finish(claim, FinishOutcome::Failed { code: error.code() })?;
                        }
                    }
                }
                publication?;
            }
        }
        Ok(())
    }

    fn advance(&mut self) -> OperationsResult<()> {
        let Some(active) = self.active.take() else {
            return Ok(());
        };
        match active {
            Active::CommandWrite { claim, mut receipt } => match receipt.try_result() {
                None => self.active = Some(Active::CommandWrite { claim, receipt }),
                Some(Ok(())) => {
                    self.owner.finish(
                        claim,
                        FinishOutcome::Succeeded {
                            result_json: Some("{\"delivery\":\"sent\"}".into()),
                        },
                    )?;
                }
                Some(Err(GuardedError::Guard(error))) => self.refused(claim, error)?,
                Some(Err(GuardedError::Runtime(error))) => {
                    self.owner
                        .finish(claim, FinishOutcome::Uncertain { code: error.code() })?;
                }
            },
            Active::StopWrite {
                claim,
                generation,
                mut receipt,
                after_exit,
            } => match receipt.try_result() {
                None => {
                    self.active = Some(Active::StopWrite {
                        claim,
                        generation,
                        receipt,
                        after_exit,
                    });
                }
                Some(Ok(())) => {
                    // Actual native write returned, unlike queue acceptance.
                    let acknowledgement = self.game.process.acknowledge_guarded_stop(generation);
                    // Only the fixed classification is recorded as uncertainty.
                    let uncertain = self
                        .observation_uncertain
                        .map(RuntimeError::code)
                        .or_else(|| acknowledgement.err().map(RuntimeError::code));
                    self.active = Some(Active::Exit {
                        claim,
                        generation,
                        uncertain,
                        after_exit,
                        stop_deadline: if uncertain.is_none() {
                            Instant::now().checked_add(self.stop_wait)
                        } else {
                            None
                        },
                    });
                }
                Some(Err(GuardedError::Guard(error))) => self.refused(claim, error)?,
                Some(Err(GuardedError::Runtime(RuntimeError::StdinBusy))) => {
                    // Supervisor's console horizon refused before any bytes were
                    // written. This fixed no-effect refusal is not uncertainty.
                    self.owner.finish(
                        claim,
                        FinishOutcome::Failed {
                            code: RuntimeError::StdinBusy.code(),
                        },
                    )?;
                }
                Some(Err(GuardedError::Runtime(error))) => {
                    // Partial native write or lost writer proof is uncertainty.
                    // Retain exact claim until actual child exit + every IO join.
                    self.active = Some(Active::Exit {
                        claim,
                        generation,
                        uncertain: Some(error.code()),
                        stop_deadline: None,
                        after_exit: AfterExit::Complete,
                    });
                }
            },
            Active::Exit {
                claim,
                generation,
                uncertain,
                stop_deadline,
                after_exit,
            } => {
                let uncertain = self
                    .observation_uncertain
                    .map(RuntimeError::code)
                    .or(uncertain);
                let stop_deadline = if uncertain.is_none() {
                    stop_deadline
                } else {
                    None
                };
                let snapshot = self.game.process.snapshot();
                if snapshot.generation.is_some() {
                    if stop_deadline_elapsed(
                        snapshot.phase,
                        uncertain,
                        stop_deadline,
                        Instant::now(),
                    ) {
                        // The actual writer request returned before this timer
                        // began. Release ONLY this completed operation's claim;
                        // runtime still owns the exact child, IO joins, DB lease
                        // and OS lock, so a fresh confirmed ForceKill can follow.
                        self.owner.finish(
                            claim,
                            FinishOutcome::Failed {
                                code: "game_stop_timeout",
                            },
                        )?;
                    } else {
                        self.active = Some(Active::Exit {
                            claim,
                            generation,
                            uncertain,
                            stop_deadline,
                            after_exit,
                        });
                    }
                } else if snapshot
                    .last_exit
                    .is_some_and(|exit| exit.generation == generation)
                {
                    if let Some(code) = uncertain {
                        self.owner
                            .finish(claim, FinishOutcome::Uncertain { code })?;
                    } else if matches!(after_exit, AfterExit::Restart) {
                        let result = self
                            .game
                            .start(|revision| self.owner.continue_restart(&claim, revision));
                        let publication = self.game.publish();
                        match result {
                            Ok(next_generation) => self.succeeded(claim, next_generation)?,
                            Err(GuardedError::Guard(error)) => self.refused(claim, error)?,
                            Err(GuardedError::Runtime(error)) => {
                                self.owner.finish(
                                    claim,
                                    FinishOutcome::Uncertain { code: error.code() },
                                )?;
                            }
                        }
                        publication?;
                    } else {
                        self.succeeded(claim, generation)?;
                        if matches!(after_exit, AfterExit::ReleaseSupervisor) {
                            self.game.release_idle_supervisor();
                        }
                    }
                } else {
                    self.owner.finish(
                        claim,
                        FinishOutcome::Uncertain {
                            code: "game_generation_lost",
                        },
                    )?;
                }
            }
        }
        Ok(())
    }
    fn succeeded(&mut self, claim: Claim, generation: GenerationId) -> OperationsResult<()> {
        // Only server-produced fixed result facts; no PID, argv, paths or stdin.
        let result_json = Some(format!("{{\"generation\":\"{}\"}}", generation.to_hex()));
        self.owner
            .finish(claim, FinishOutcome::Succeeded { result_json })?;
        Ok(())
    }
    fn refused(&mut self, claim: Claim, error: OperationError) -> OperationsResult<()> {
        match error {
            OperationError::Rejected {
                code: OperationErrorCode::OwnerStopping,
                ..
            } => {
                self.owner.release_unstarted(claim)?;
                Ok(())
            }
            OperationError::Rejected {
                code: OperationErrorCode::CancellationRequested,
                ..
            } => {
                self.owner.finish(claim, FinishOutcome::Cancelled)?;
                Ok(())
            }
            OperationError::Rejected { code, .. } => {
                self.owner
                    .finish(claim, FinishOutcome::Failed { code: code.code() })?;
                Ok(())
            }
            error => {
                // Infrastructure/commit failure is not an ordinary authorization
                // denial. Retain recovery uncertainty if marker proof is lost.
                let code = error.code();
                let _ = self.owner.finish(claim, FinishOutcome::Uncertain { code });
                Err(error)
            }
        }
    }
}
impl Drop for Driver {
    fn drop(&mut self) {
        self.shared.stop();
        self.owner.stop_claiming();
        // Keep owner+claim+pending receipt alive during this observation-only
        // drain, including panic cleanup. GameProcess's emergency Drop kill must
        // never execute while a real native generation remains in this adapter.
        while self.game.retains_native_child() {
            let _ = self.game.observe();
            let _ = self.game.publish();
            thread::sleep(DRIVER_INTERVAL);
        }
        // All native IO handles are joined before the process became stopped.
        // A pending receipt can only now be disposed without detaching work.
    }
}

#[cfg(test)]
#[path = "runner_tests.rs"]
mod tests;
