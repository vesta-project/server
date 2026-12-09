//! Host-level update control plane (`/v1/host/update*`) and SSE event stream.
//!
//! Authorization:
//! - `GET /v1/host/update` and `GET /v1/host/update/events` require `host.view`.
//! - `POST /v1/host/update/{check,apply,cancel}` and `PATCH /v1/host/update/policy`
//!   require `host.updates.manage` (granted automatically to Host Owners and delegable
//!   at Host scope; never grantable on per-server roles).
use super::*;
use std::{
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::sync::broadcast;

/// Like the per-server streams, the update event stream outlives neither the
/// session checks nor revocation for long: it ends and the client reconnects,
/// receiving the full status again as its first event.
const EVENTS_LIFETIME: Duration = Duration::from_secs(29);
use vesta_control::{
    identity::Capability,
    machine::{
        HostState, UpdateBarrier, UpdatePhase,
        settings::{HostUpdateChannel, HostUpdatePolicy, HostUpdatePolicyPatch},
    },
    worker::LiveSupervisionInfo,
};
use vesta_update::{
    CutoverRequest, HostUpdateImpact, LiveSupervisorEntry, PendingSupervisorUpdate, UpdateOutcome,
    evaluate_host_impact,
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CandidateRelease {
    pub version: String,
    pub channel: HostUpdateChannel,
    pub sequence: u64,
    pub manifest_sha256: String,
    #[serde(default = "default_supervisor_ipc")]
    pub supervisor_ipc: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_notes: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staged_dir: Option<PathBuf>,
}

fn default_supervisor_ipc() -> u8 {
    vesta_supervisor::wire::VERSION
}

/// Pluggable execution backend for `HostUpdateController` (implemented by `vesta-agent`
/// against `vesta-update` / `vesta-updater`, and faked cleanly in HTTP/SSE tests).
pub trait HostUpdateBackend: Send + Sync {
    fn check_latest(&self, channel: HostUpdateChannel) -> Result<Option<CandidateRelease>, String>;
    fn stage_release(
        &self,
        candidate: &CandidateRelease,
        on_progress: &(dyn Fn(u64, Option<u64>) + Send + Sync),
    ) -> Result<PathBuf, String>;
    fn trigger_cutover(&self, req: CutoverRequest) -> Result<UpdateOutcome, String>;
    fn last_outcome(&self) -> Option<UpdateOutcome> {
        None
    }
    fn release_key(&self) -> String;
    fn data_root(&self) -> PathBuf;
    fn host_db_path(&self) -> PathBuf;
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AvailableUpdateView {
    pub version: String,
    pub channel: HostUpdateChannel,
    pub sequence: u64,
    pub manifest_sha256: String,
    pub staged: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release_notes: Option<String>,
    pub impact: HostUpdateImpact,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostUpdateStatus {
    pub current_version: String,
    pub configured: bool,
    pub policy: HostUpdatePolicy,
    pub phase: UpdatePhase,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub available: Option<AvailableUpdateView>,
    pub pending_supervisors: Vec<PendingSupervisorUpdate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_checked_at_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_outcome: Option<UpdateOutcome>,
}

#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "event", content = "data")]
pub enum HostUpdateEvent {
    #[serde(rename = "update.status")]
    Status(HostUpdateStatus),
    #[serde(rename = "update.staging_progress")]
    StagingProgress {
        #[serde(rename = "targetVersion")]
        target_version: String,
        #[serde(rename = "progressBytes")]
        progress_bytes: u64,
        #[serde(rename = "totalBytes", skip_serializing_if = "Option::is_none")]
        total_bytes: Option<u64>,
    },
    #[serde(rename = "update.draining")]
    Draining {
        #[serde(rename = "targetVersion")]
        target_version: String,
        blockers: Vec<vesta_control::machine::ActiveWorkSummary>,
    },
    #[serde(rename = "host.restarting")]
    HostRestarting {
        #[serde(rename = "toVersion")]
        to_version: String,
        #[serde(rename = "etaSec")]
        eta_sec: u32,
        reason: &'static str,
    },
    #[serde(rename = "update.completed")]
    Completed(UpdateOutcome),
    #[serde(rename = "update.rolled_back")]
    RolledBack(UpdateOutcome),
}

impl HostUpdateEvent {
    fn sse_frame(&self) -> Bytes {
        let (event_name, data) = self.wire();
        Bytes::from(format!("event: {event_name}\ndata: {data}\n\n"))
    }
    /// The event's name and JSON data, as this stream and `host.update` on
    /// the Host events stream carry them.
    pub(super) fn wire(&self) -> (&'static str, String) {
        match self {
            Self::Status(s) => (
                "update.status",
                serde_json::to_string(s).unwrap_or_default(),
            ),
            Self::StagingProgress {
                target_version,
                progress_bytes,
                total_bytes,
            } => (
                "update.staging_progress",
                serde_json::to_string(&json!({
                    "targetVersion": target_version,
                    "progressBytes": progress_bytes,
                    "totalBytes": total_bytes,
                }))
                .unwrap_or_default(),
            ),
            Self::Draining {
                target_version,
                blockers,
            } => (
                "update.draining",
                serde_json::to_string(&json!({
                    "targetVersion": target_version,
                    "blockers": blockers,
                }))
                .unwrap_or_default(),
            ),
            Self::HostRestarting {
                to_version,
                eta_sec,
                reason,
            } => (
                "host.restarting",
                serde_json::to_string(&json!({
                    "toVersion": to_version,
                    "etaSec": eta_sec,
                    "reason": reason,
                }))
                .unwrap_or_default(),
            ),
            Self::Completed(o) => (
                "update.completed",
                serde_json::to_string(o).unwrap_or_default(),
            ),
            Self::RolledBack(o) => (
                "update.rolled_back",
                serde_json::to_string(o).unwrap_or_default(),
            ),
        }
    }
}

#[derive(Default)]
struct CachedState {
    available: Option<CandidateRelease>,
    last_checked_at_ms: Option<i64>,
    last_error: Option<String>,
    last_outcome: Option<UpdateOutcome>,
}

pub struct HostUpdateController {
    barrier: Arc<UpdateBarrier>,
    backend: Option<Arc<dyn HostUpdateBackend>>,
    cached: Mutex<CachedState>,
    events: broadcast::Sender<HostUpdateEvent>,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

fn live_entries(supervisions: &[LiveSupervisionInfo]) -> Vec<LiveSupervisorEntry> {
    supervisions
        .iter()
        .filter_map(|s| {
            s.generation_id.as_ref().map(|gen_id| LiveSupervisorEntry {
                server_id: s.server_id.to_string(),
                supervisor_pid: 0,
                generation_id: gen_id.clone(),
                supervisor_version: s.supervisor_version.clone(),
                supervisor_ipc: vesta_supervisor::wire::VERSION,
            })
        })
        .collect()
}

fn current_pending_supervisors(
    supervisions: &[LiveSupervisionInfo],
    target_version: &str,
) -> Vec<PendingSupervisorUpdate> {
    supervisions
        .iter()
        .filter(|s| s.supervisor_update_pending)
        .map(|s| PendingSupervisorUpdate {
            server_id: s.server_id.to_string(),
            running_version: s.supervisor_version.clone(),
            target_version: target_version.to_owned(),
            ipc_compatible: true,
        })
        .collect()
}

impl HostUpdateController {
    pub fn new(
        barrier: Arc<UpdateBarrier>,
        backend: Option<Arc<dyn HostUpdateBackend>>,
    ) -> Arc<Self> {
        let (events, _) = broadcast::channel(64);
        Arc::new(Self {
            barrier,
            backend,
            cached: Mutex::new(CachedState::default()),
            events,
        })
    }

    pub fn subscribe(&self) -> broadcast::Receiver<HostUpdateEvent> {
        self.events.subscribe()
    }

    pub fn status(
        &self,
        state: &HostState,
        live_supervisions: &[LiveSupervisionInfo],
    ) -> HostUpdateStatus {
        let current_version = vesta_supervisor::RELEASE_VERSION.to_owned();
        let policy = state.update_policy().unwrap_or_default();
        let phase = self.barrier.phase();
        let cached = self.cached.lock().unwrap_or_else(|e| e.into_inner());
        let live = live_entries(live_supervisions);
        let available = cached.available.as_ref().map(|c| {
            let impact = evaluate_host_impact(&c.version, c.supervisor_ipc, &live);
            AvailableUpdateView {
                version: c.version.clone(),
                channel: c.channel,
                sequence: c.sequence,
                manifest_sha256: c.manifest_sha256.clone(),
                staged: c.staged_dir.as_ref().is_some_and(|p| p.is_dir()),
                release_notes: c.release_notes.clone(),
                impact,
            }
        });
        let last_outcome = cached
            .last_outcome
            .clone()
            .or_else(|| self.backend.as_ref().and_then(|b| b.last_outcome()));
        HostUpdateStatus {
            pending_supervisors: current_pending_supervisors(live_supervisions, &current_version),
            current_version,
            configured: self.backend.is_some(),
            policy,
            phase,
            available,
            last_checked_at_ms: cached.last_checked_at_ms,
            last_error: cached.last_error.clone(),
            last_outcome,
        }
    }

    /// Synchronously check for a newer signed release on the configured channel.
    pub fn check(
        &self,
        state: &HostState,
        live_supervisions: &[LiveSupervisionInfo],
    ) -> Result<HostUpdateStatus, &'static str> {
        let backend = self.backend.as_ref().ok_or("host_updates_not_configured")?;
        let policy = state
            .update_policy()
            .map_err(|_| "host_state_unavailable")?;
        let result = backend.check_latest(policy.channel);
        {
            let mut cached = self.cached.lock().unwrap_or_else(|e| e.into_inner());
            cached.last_checked_at_ms = Some(now_ms());
            match result {
                Ok(candidate) => {
                    // Preserve already-staged directory if version & manifest hash match.
                    let existing_stage = cached.available.as_ref().and_then(|prev| {
                        candidate.as_ref().and_then(|next| {
                            (prev.version == next.version
                                && prev.manifest_sha256 == next.manifest_sha256)
                                .then(|| prev.staged_dir.clone())
                                .flatten()
                        })
                    });
                    cached.available = candidate.map(|mut c| {
                        if c.staged_dir.is_none() {
                            c.staged_dir = existing_stage;
                        }
                        c
                    });
                    cached.last_error = None;
                }
                Err(err) => {
                    cached.last_error = Some(err);
                }
            }
        }
        let status = self.status(state, live_supervisions);
        let _ = self.events.send(HostUpdateEvent::Status(status.clone()));
        Ok(status)
    }

    /// Background pre-stage (blocks NOTHING). Used by automatic background staging policy.
    pub fn prestage_if_available(
        self: &Arc<Self>,
        state: &HostState,
        live_supervisions: &[LiveSupervisionInfo],
    ) -> Result<bool, &'static str> {
        let Some(backend) = self.backend.clone() else {
            return Ok(false);
        };
        let candidate = {
            let cached = self.cached.lock().unwrap_or_else(|e| e.into_inner());
            cached.available.clone()
        };
        let Some(candidate) = candidate else {
            return Ok(false);
        };
        if candidate.staged_dir.as_ref().is_some_and(|p| p.is_dir()) {
            return Ok(true);
        }
        if self
            .barrier
            .begin_staging(&candidate.version, None)
            .is_err()
        {
            return Ok(false);
        }
        let barrier = self.barrier.clone();
        let events = self.events.clone();
        let version = candidate.version.clone();
        let stage_res = backend.stage_release(&candidate, &move |done, total| {
            barrier.update_staging_progress(done, total);
            let _ = events.send(HostUpdateEvent::StagingProgress {
                target_version: version.clone(),
                progress_bytes: done,
                total_bytes: total,
            });
        });
        self.barrier.reset_idle();
        match stage_res {
            Ok(dir) => {
                let mut cached = self.cached.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(avail) = cached.available.as_mut()
                    && avail.version == candidate.version
                {
                    avail.staged_dir = Some(dir);
                }
                cached.last_error = None;
                drop(cached);
                let _ = self.events.send(HostUpdateEvent::Status(
                    self.status(state, live_supervisions),
                ));
                Ok(true)
            }
            Err(err) => {
                self.cached
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .last_error = Some(err);
                Err("update_stage_failed")
            }
        }
    }

    /// Trigger an update apply (manual 1-click or automated policy).
    /// - Manual (`auto == false`): raises `Preparing` fence immediately (or after staging),
    ///   waits for active jobs without killing them, then enters `Cutover`.
    /// - Automated (`auto == true`): only enters `Cutover` if completely idle; if busy,
    ///   backs off cleanly without raising the fence.
    pub fn apply(
        self: &Arc<Self>,
        state: HostState,
        live_supervisions: Vec<LiveSupervisionInfo>,
        auto: bool,
    ) -> Result<HostUpdateStatus, &'static str> {
        let backend = self.backend.clone().ok_or("host_updates_not_configured")?;
        if self.barrier.is_cutover() {
            return Ok(self.status(&state, &live_supervisions));
        }

        // Ensure we have a candidate to apply.
        let mut candidate = {
            let cached = self.cached.lock().unwrap_or_else(|e| e.into_inner());
            cached.available.clone()
        };
        if candidate.is_none() {
            let _ = self.check(&state, &live_supervisions)?;
            candidate = self
                .cached
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .available
                .clone();
        }
        let candidate = candidate.ok_or("update_not_available")?;

        let already_staged = candidate.staged_dir.as_ref().is_some_and(|p| p.is_dir());
        if !auto && already_staged {
            let blockers = self.barrier.begin_preparing(&candidate.version)?;
            if !blockers.is_empty() {
                let _ = self.events.send(HostUpdateEvent::Draining {
                    target_version: candidate.version.clone(),
                    blockers,
                });
            }
        } else if !already_staged {
            self.barrier.begin_staging(&candidate.version, None)?;
        }

        let this = Arc::clone(self);
        let state_bg = state.clone();
        let supervisions_bg = live_supervisions.clone();
        tokio::spawn(async move {
            this.run_apply_pipeline(backend, state_bg, supervisions_bg, candidate, auto)
                .await;
        });

        let status = self.status(&state, &live_supervisions);
        let _ = self.events.send(HostUpdateEvent::Status(status.clone()));
        Ok(status)
    }

    async fn run_apply_pipeline(
        self: Arc<Self>,
        backend: Arc<dyn HostUpdateBackend>,
        state: HostState,
        live_supervisions: Vec<LiveSupervisionInfo>,
        mut candidate: CandidateRelease,
        auto: bool,
    ) {
        // 1. Stage if not already pre-staged on disk.
        let staged_dir = if let Some(dir) = candidate.staged_dir.clone().filter(|p| p.is_dir()) {
            dir
        } else {
            let barrier = self.barrier.clone();
            let events = self.events.clone();
            let version = candidate.version.clone();
            let cand_clone = candidate.clone();
            let backend_stage = backend.clone();
            let res = tokio::task::spawn_blocking(move || {
                backend_stage.stage_release(&cand_clone, &move |done, total| {
                    barrier.update_staging_progress(done, total);
                    let _ = events.send(HostUpdateEvent::StagingProgress {
                        target_version: version.clone(),
                        progress_bytes: done,
                        total_bytes: total,
                    });
                })
            })
            .await;

            // Check if cancelled while staging.
            if matches!(self.barrier.phase(), UpdatePhase::Idle) {
                return;
            }
            match res {
                Ok(Ok(dir)) => {
                    candidate.staged_dir = Some(dir.clone());
                    let mut cached = self.cached.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(avail) = cached.available.as_mut()
                        && avail.version == candidate.version
                    {
                        avail.staged_dir = Some(dir.clone());
                    }
                    dir
                }
                Ok(Err(err)) => {
                    self.cached
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .last_error = Some(err);
                    self.barrier.reset_idle();
                    let _ = self.events.send(HostUpdateEvent::Status(
                        self.status(&state, &live_supervisions),
                    ));
                    return;
                }
                Err(_) => {
                    self.barrier.reset_idle();
                    return;
                }
            }
        };

        // 2. Drain / Fence transition.
        if auto {
            match self.barrier.try_enter_cutover_if_idle(&candidate.version) {
                Ok(true) => {}
                Ok(false) => {
                    // Host is busy: back off silently without fencing admin work!
                    self.barrier.reset_idle();
                    return;
                }
                Err(_) => return,
            }
        } else {
            if !matches!(self.barrier.phase(), UpdatePhase::Preparing { .. }) {
                let Ok(blockers) = self.barrier.begin_preparing(&candidate.version) else {
                    return;
                };
                if !blockers.is_empty() {
                    let _ = self.events.send(HostUpdateEvent::Draining {
                        target_version: candidate.version.clone(),
                        blockers,
                    });
                }
            }
            match self
                .barrier
                .wait_for_drain_async(Duration::from_secs(3600))
                .await
            {
                Ok(true) => {
                    if self.barrier.enter_cutover(&candidate.version).is_err() {
                        self.barrier.reset_idle();
                        return;
                    }
                }
                Ok(false) => {
                    // Cancelled during Preparing.
                    let _ = self.events.send(HostUpdateEvent::Status(
                        self.status(&state, &live_supervisions),
                    ));
                    return;
                }
                Err(_) => {
                    self.cached
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .last_error = Some("update_drain_timeout".into());
                    self.barrier.reset_idle();
                    return;
                }
            }
        }

        // 3. Broadcast `host.restarting` over SSE and give connected Launchers a brief moment to receive it.
        let _ = self.events.send(HostUpdateEvent::HostRestarting {
            to_version: candidate.version.clone(),
            eta_sec: 3,
            reason: "update",
        });
        tokio::time::sleep(Duration::from_millis(120)).await;

        // 4. Hand off verified cutover request to `vesta-updater`.
        let mut db_paths = vec![backend.host_db_path()];
        for sup in &live_supervisions {
            if let Some(p) = &sup.state_db_path {
                db_paths.push(p.clone());
            }
        }
        let req = CutoverRequest {
            target_version: candidate.version.clone(),
            manifest_sha256: candidate.manifest_sha256.clone(),
            staged_dir,
            data_root: backend.data_root(),
            db_paths,
            live_supervisors: live_entries(&live_supervisions),
            channel: candidate.channel.as_str().to_owned(),
            release_key: backend.release_key(),
        };
        let outcome_res = tokio::task::spawn_blocking(move || backend.trigger_cutover(req)).await;
        match outcome_res {
            Ok(Ok(outcome)) => {
                {
                    let mut cached = self.cached.lock().unwrap_or_else(|e| e.into_inner());
                    cached.last_outcome = Some(outcome.clone());
                    cached.last_error = outcome.reason.clone();
                }
                let ev = if outcome.state == "rolled_back" {
                    HostUpdateEvent::RolledBack(outcome)
                } else {
                    HostUpdateEvent::Completed(outcome)
                };
                let _ = self.events.send(ev);
            }
            Ok(Err(err)) => {
                self.cached
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .last_error = Some(err);
            }
            Err(_) => {
                self.cached
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .last_error = Some("update_cutover_panicked".into());
            }
        }
        self.barrier.reset_idle();
        let _ = self.events.send(HostUpdateEvent::Status(
            self.status(&state, &live_supervisions),
        ));
    }

    pub fn cancel(
        &self,
        state: &HostState,
        live_supervisions: &[LiveSupervisionInfo],
    ) -> Result<HostUpdateStatus, &'static str> {
        self.barrier.cancel()?;
        let status = self.status(state, live_supervisions);
        let _ = self.events.send(HostUpdateEvent::Status(status.clone()));
        Ok(status)
    }

    pub(crate) fn sse_response(
        &self,
        state: &HostState,
        live_supervisions: &[LiveSupervisionInfo],
    ) -> Reply {
        // Subscribe before taking the snapshot so no event falls between them.
        let rx = self.events.subscribe();
        let initial = HostUpdateEvent::Status(self.status(state, live_supervisions)).sse_frame();
        let (tx, body_rx) = tokio::sync::mpsc::channel::<Bytes>(32);
        tokio::spawn(pump(initial, rx, tx, EVENTS_LIFETIME));
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/event-stream; charset=utf-8")
            .header("cache-control", "no-cache")
            .header("x-accel-buffering", "no")
            .body(ReplyBody::Stream(body_rx))
            .expect("valid SSE response")
    }
}

/// Feed one SSE response: the initial status, then events and keep-alives
/// until `lifetime` ends, the events close or the response is dropped.
async fn pump(
    initial: Bytes,
    mut rx: broadcast::Receiver<HostUpdateEvent>,
    tx: tokio::sync::mpsc::Sender<Bytes>,
    lifetime: Duration,
) {
    let deadline = tokio::time::sleep(lifetime);
    tokio::pin!(deadline);
    let mut keepalive = tokio::time::interval(Duration::from_secs(15));
    keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    keepalive.tick().await;
    let mut frame = Some(initial);
    loop {
        // A client that stops reading fills the channel; the deadline still ends the stream.
        if let Some(bytes) = frame.take() {
            tokio::select! {
                biased;
                () = &mut deadline => break,
                sent = tx.send(bytes) => if sent.is_err() { break },
            }
        }
        frame = tokio::select! {
            biased;
            () = &mut deadline => break,
            () = tx.closed() => break,
            msg = rx.recv() => match msg {
                Ok(event) => Some(event.sse_frame()),
                Err(broadcast::error::RecvError::Lagged(_)) => None,
                Err(broadcast::error::RecvError::Closed) => break,
            },
            _ = keepalive.tick() => Some(Bytes::from_static(b": keep-alive\n\n")),
        };
    }
}

#[cfg(test)]
#[tokio::test]
async fn the_event_stream_ends_on_time_when_the_client_stops_reading() {
    let (events, rx) = broadcast::channel(16);
    let (tx, _unread) = tokio::sync::mpsc::channel::<Bytes>(1);
    let feeding = tokio::spawn(pump(
        Bytes::from_static(b"initial"),
        rx,
        tx,
        Duration::from_millis(100),
    ));
    for _ in 0..4 {
        let _ = events.send(HostUpdateEvent::Draining {
            target_version: "2.0.0".into(),
            blockers: Vec::new(),
        });
    }
    tokio::time::timeout(Duration::from_secs(5), feeding)
        .await
        .expect("the stream outlived its lifetime")
        .unwrap();
}

pub(super) fn dispatch(
    router: &HostRouter,
    actor: Actor,
    host_caps: &std::collections::BTreeSet<Capability>,
    method: &Method,
    path: &str,
    bytes: &[u8],
) -> Reply {
    let state = &router.identity.state;
    let supervisions = router.live_supervisions();
    match (method, path) {
        (&Method::GET, "/v1/host/update") => {
            if !host_caps.contains(&Capability::HostView) {
                return failure(StatusCode::FORBIDDEN, "forbidden");
            }
            routes::json(
                serde_json::to_value(router.updates.status(state, &supervisions))
                    .expect("update status json"),
            )
        }
        (&Method::GET, "/v1/host/update/events") => {
            if !host_caps.contains(&Capability::HostView) {
                return failure(StatusCode::FORBIDDEN, "forbidden");
            }
            router.updates.sse_response(state, &supervisions)
        }
        (&Method::POST, "/v1/host/update/check") => {
            if !host_caps.contains(&Capability::HostUpdatesManage) {
                return failure(StatusCode::FORBIDDEN, "forbidden");
            }
            match router.updates.check(state, &supervisions) {
                Ok(status) => routes::json(serde_json::to_value(status).expect("status json")),
                Err(code) => failure(StatusCode::SERVICE_UNAVAILABLE, code),
            }
        }
        (&Method::POST, "/v1/host/update/apply") => {
            if !host_caps.contains(&Capability::HostUpdatesManage) {
                return failure(StatusCode::FORBIDDEN, "forbidden");
            }
            match router.updates.apply(state.clone(), supervisions, false) {
                Ok(status) => routes::json(serde_json::to_value(status).expect("status json")),
                Err("update_not_available") => {
                    failure(StatusCode::CONFLICT, "update_not_available")
                }
                Err(
                    "update_already_staging"
                    | "update_already_preparing"
                    | "update_cutover_in_progress",
                ) => failure(StatusCode::CONFLICT, "update_in_progress"),
                Err(code) => failure(StatusCode::SERVICE_UNAVAILABLE, code),
            }
        }
        (&Method::POST, "/v1/host/update/cancel") => {
            if !host_caps.contains(&Capability::HostUpdatesManage) {
                return failure(StatusCode::FORBIDDEN, "forbidden");
            }
            match router.updates.cancel(state, &supervisions) {
                Ok(status) => routes::json(serde_json::to_value(status).expect("status json")),
                Err("update_cutover_in_progress") => {
                    failure(StatusCode::CONFLICT, "update_cutover_in_progress")
                }
                Err(code) => failure(StatusCode::SERVICE_UNAVAILABLE, code),
            }
        }
        (&Method::PATCH, "/v1/host/update/policy") => {
            if !host_caps.contains(&Capability::HostUpdatesManage) {
                return failure(StatusCode::FORBIDDEN, "forbidden");
            }
            let patch: HostUpdatePolicyPatch = match serde_json::from_slice(bytes) {
                Ok(p) => p,
                Err(_) => return failure(StatusCode::BAD_REQUEST, "invalid_request"),
            };
            match state.patch_update_policy(actor, patch) {
                Ok(policy) => routes::json(serde_json::to_value(policy).expect("policy json")),
                Err(vesta_control::ControlError::Rejected {
                    code: vesta_control::IdentityErrorCode::Forbidden,
                    ..
                }) => failure(StatusCode::FORBIDDEN, "forbidden"),
                Err(vesta_control::ControlError::Rejected {
                    code: vesta_control::IdentityErrorCode::InvalidRequest,
                    ..
                }) => failure(StatusCode::BAD_REQUEST, "invalid_request"),
                Err(_) => failure(StatusCode::SERVICE_UNAVAILABLE, "host_unavailable"),
            }
        }
        _ => failure(StatusCode::NOT_FOUND, "not_found"),
    }
}
