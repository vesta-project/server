//! Host-wide 3-phase update admission barrier (`Staging -> Preparing -> Cutover`).
//!
//! - `Idle` / `Staging`: all normal work is admitted (downloads never block anything).
//! - `Preparing`: admission fence is UP; already in-flight `WorkGuard`s finish cleanly while
//!   new heavy mutating jobs are rejected with `BarrierRejected::Preparing` (no starvation).
//!   Owners can cancel during `Staging` or `Preparing` to lower the fence immediately.
//! - `Cutover`: active work count is 0; all mutating endpoints return `503 host_updating` while
//!   `vesta-updater` snapshots DBs and hot-swaps `vesta-agent` (supervised games remain live).
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{Notify, watch};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkKind {
    SoftwareInstall,
    Backup,
    Restore,
    ServerImport,
    ServerCreate,
    ServerRemove,
    ServerLifecycle,
    PackHosting,
    FileMutation,
    Operation,
    Automation,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveWorkSummary {
    pub id: u64,
    pub kind: WorkKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_id: Option<Uuid>,
    pub label: String,
    pub started_at_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum UpdatePhase {
    Idle,
    Staging {
        #[serde(rename = "targetVersion")]
        target_version: String,
        #[serde(rename = "progressBytes")]
        progress_bytes: u64,
        #[serde(rename = "totalBytes", skip_serializing_if = "Option::is_none")]
        total_bytes: Option<u64>,
    },
    Preparing {
        #[serde(rename = "targetVersion")]
        target_version: String,
        #[serde(rename = "startedAtMs")]
        started_at_ms: i64,
        blockers: Vec<ActiveWorkSummary>,
    },
    Cutover {
        #[serde(rename = "targetVersion")]
        target_version: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BarrierRejected {
    /// Phase is `Preparing`: caller should return `409 host_update_preparing`.
    Preparing {
        target_version: String,
        blockers: Vec<ActiveWorkSummary>,
    },
    /// Phase is `Cutover`: caller should return `503 host_updating` (`Retry-After: 2`).
    Cutover { target_version: String },
}

impl BarrierRejected {
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Preparing { .. } => "host_update_preparing",
            Self::Cutover { .. } => "host_updating",
        }
    }
}

enum PhaseState {
    Idle,
    Staging {
        target_version: String,
        progress_bytes: u64,
        total_bytes: Option<u64>,
    },
    Preparing {
        target_version: String,
        started_at_ms: i64,
    },
    Cutover {
        target_version: String,
    },
}

struct Inner {
    phase: PhaseState,
    active: BTreeMap<u64, ActiveWorkSummary>,
}

impl Inner {
    fn blockers(&self) -> Vec<ActiveWorkSummary> {
        self.active.values().cloned().collect()
    }

    fn snapshot(&self) -> UpdatePhase {
        match &self.phase {
            PhaseState::Idle => UpdatePhase::Idle,
            PhaseState::Staging {
                target_version,
                progress_bytes,
                total_bytes,
            } => UpdatePhase::Staging {
                target_version: target_version.clone(),
                progress_bytes: *progress_bytes,
                total_bytes: *total_bytes,
            },
            PhaseState::Preparing {
                target_version,
                started_at_ms,
            } => UpdatePhase::Preparing {
                target_version: target_version.clone(),
                started_at_ms: *started_at_ms,
                blockers: self.blockers(),
            },
            PhaseState::Cutover { target_version } => UpdatePhase::Cutover {
                target_version: target_version.clone(),
            },
        }
    }
}

pub struct UpdateBarrier {
    inner: Mutex<Inner>,
    drained_cv: Condvar,
    drained_notify: Notify,
    next_id: AtomicU64,
    events: watch::Sender<UpdatePhase>,
}

/// RAII token for an in-flight heavy/mutating Host or Server operation.
/// Dropping the guard automatically clears the blocker and wakes drain waiters.
pub struct WorkGuard {
    barrier: Arc<UpdateBarrier>,
    id: u64,
}

impl Drop for WorkGuard {
    fn drop(&mut self) {
        self.barrier.release_work(self.id);
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

impl Default for UpdateBarrier {
    fn default() -> Self {
        let (events, _) = watch::channel(UpdatePhase::Idle);
        Self {
            inner: Mutex::new(Inner {
                phase: PhaseState::Idle,
                active: BTreeMap::new(),
            }),
            drained_cv: Condvar::new(),
            drained_notify: Notify::new(),
            next_id: AtomicU64::new(1),
            events,
        }
    }
}

impl UpdateBarrier {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn subscribe(&self) -> watch::Receiver<UpdatePhase> {
        self.events.subscribe()
    }

    pub fn phase(&self) -> UpdatePhase {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshot()
    }

    pub fn is_fenced(&self) -> bool {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        matches!(
            guard.phase,
            PhaseState::Preparing { .. } | PhaseState::Cutover { .. }
        )
    }

    pub fn is_cutover(&self) -> bool {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        matches!(guard.phase, PhaseState::Cutover { .. })
    }

    pub fn active_work(&self) -> Vec<ActiveWorkSummary> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .blockers()
    }

    /// Check whether a new heavy/mutating job may start without retaining a guard.
    pub fn check_admit(&self) -> Result<(), BarrierRejected> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match &guard.phase {
            PhaseState::Idle | PhaseState::Staging { .. } => Ok(()),
            PhaseState::Preparing { target_version, .. } => Err(BarrierRejected::Preparing {
                target_version: target_version.clone(),
                blockers: guard.blockers(),
            }),
            PhaseState::Cutover { target_version } => Err(BarrierRejected::Cutover {
                target_version: target_version.clone(),
            }),
        }
    }

    /// Admit a heavy/mutating job and hold an RAII `WorkGuard` until it completes.
    /// Always succeeds during `Idle` and `Staging`; rejects during `Preparing` and `Cutover`.
    pub fn try_enter_work(
        self: &Arc<Self>,
        kind: WorkKind,
        server_id: Option<Uuid>,
        label: impl Into<String>,
    ) -> Result<WorkGuard, BarrierRejected> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match &guard.phase {
            PhaseState::Idle | PhaseState::Staging { .. } => {
                let id = self.next_id.fetch_add(1, Ordering::Relaxed);
                guard.active.insert(
                    id,
                    ActiveWorkSummary {
                        id,
                        kind,
                        server_id,
                        label: label.into(),
                        started_at_ms: now_ms(),
                    },
                );
                Ok(WorkGuard {
                    barrier: Arc::clone(self),
                    id,
                })
            }
            PhaseState::Preparing { target_version, .. } => Err(BarrierRejected::Preparing {
                target_version: target_version.clone(),
                blockers: guard.blockers(),
            }),
            PhaseState::Cutover { target_version } => Err(BarrierRejected::Cutover {
                target_version: target_version.clone(),
            }),
        }
    }

    fn release_work(&self, id: u64) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.active.remove(&id).is_none() {
            return;
        }
        let is_preparing = matches!(guard.phase, PhaseState::Preparing { .. });
        let snapshot = is_preparing.then(|| guard.snapshot());
        let empty = guard.active.is_empty();
        drop(guard);
        if let Some(snap) = snapshot {
            let _ = self.events.send(snap);
        }
        if empty {
            self.drained_cv.notify_all();
            self.drained_notify.notify_waiters();
        }
    }

    /// Enter background `Staging` (does NOT block any work).
    pub fn begin_staging(
        &self,
        target_version: impl Into<String>,
        total_bytes: Option<u64>,
    ) -> Result<(), &'static str> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match &guard.phase {
            PhaseState::Idle => {
                guard.phase = PhaseState::Staging {
                    target_version: target_version.into(),
                    progress_bytes: 0,
                    total_bytes,
                };
                let snap = guard.snapshot();
                drop(guard);
                let _ = self.events.send(snap);
                Ok(())
            }
            PhaseState::Staging { .. } => Err("update_already_staging"),
            PhaseState::Preparing { .. } => Err("update_already_preparing"),
            PhaseState::Cutover { .. } => Err("update_cutover_in_progress"),
        }
    }

    pub fn update_staging_progress(&self, progress_bytes: u64, total_bytes: Option<u64>) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let PhaseState::Staging {
            progress_bytes: pb,
            total_bytes: tb,
            ..
        } = &mut guard.phase
        {
            *pb = progress_bytes;
            if total_bytes.is_some() {
                *tb = total_bytes;
            }
            let snap = guard.snapshot();
            drop(guard);
            let _ = self.events.send(snap);
        }
    }

    /// Manual apply: raise the `Preparing` admission fence immediately.
    /// Returns the list of currently active in-flight blockers (empty => 0ms drain!).
    pub fn begin_preparing(
        &self,
        target_version: impl Into<String>,
    ) -> Result<Vec<ActiveWorkSummary>, &'static str> {
        let target_version = target_version.into();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match &guard.phase {
            PhaseState::Idle | PhaseState::Staging { .. } => {
                guard.phase = PhaseState::Preparing {
                    target_version,
                    started_at_ms: now_ms(),
                };
                let blockers = guard.blockers();
                let snap = guard.snapshot();
                drop(guard);
                let _ = self.events.send(snap);
                Ok(blockers)
            }
            PhaseState::Preparing {
                target_version: existing,
                ..
            } if existing == &target_version => Ok(guard.blockers()),
            PhaseState::Preparing { .. } => Err("update_already_preparing"),
            PhaseState::Cutover { .. } => Err("update_cutover_in_progress"),
        }
    }

    /// Automated policy apply: enter `Cutover` ONLY if zero heavy jobs are currently running.
    /// If any work is active, returns `Ok(false)` WITHOUT raising the fence.
    pub fn try_enter_cutover_if_idle(
        &self,
        target_version: impl Into<String>,
    ) -> Result<bool, &'static str> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match &guard.phase {
            PhaseState::Idle | PhaseState::Staging { .. } => {
                if !guard.active.is_empty() {
                    return Ok(false);
                }
                guard.phase = PhaseState::Cutover {
                    target_version: target_version.into(),
                };
                let snap = guard.snapshot();
                drop(guard);
                let _ = self.events.send(snap);
                Ok(true)
            }
            PhaseState::Preparing { .. } => Err("update_already_preparing"),
            PhaseState::Cutover { .. } => Err("update_cutover_in_progress"),
        }
    }

    /// Transition from `Preparing` (or `Idle`/`Staging`) to `Cutover` once active work == 0.
    pub fn enter_cutover(&self, target_version: impl Into<String>) -> Result<(), &'static str> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.active.is_empty() {
            return Err("update_drain_incomplete");
        }
        guard.phase = PhaseState::Cutover {
            target_version: target_version.into(),
        };
        let snap = guard.snapshot();
        drop(guard);
        let _ = self.events.send(snap);
        Ok(())
    }

    /// Block synchronously until either `active_work == 0` (returns `Ok(true)`),
    /// the update was cancelled back to `Idle` (returns `Ok(false)`),
    /// or `timeout` elapses (returns `Err(remaining_blockers)`).
    pub fn wait_for_drain(&self, timeout: Duration) -> Result<bool, Vec<ActiveWorkSummary>> {
        let deadline = Instant::now() + timeout;
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if !matches!(guard.phase, PhaseState::Preparing { .. }) {
                return Ok(false);
            }
            if guard.active.is_empty() {
                return Ok(true);
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return Err(guard.blockers());
            };
            let (next, _) = self
                .drained_cv
                .wait_timeout(guard, remaining)
                .unwrap_or_else(|e| e.into_inner());
            guard = next;
        }
    }

    /// Async counterpart to `wait_for_drain`.
    pub async fn wait_for_drain_async(
        &self,
        timeout: Duration,
    ) -> Result<bool, Vec<ActiveWorkSummary>> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.drained_notify.notified();
            {
                let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if !matches!(guard.phase, PhaseState::Preparing { .. }) {
                    return Ok(false);
                }
                if guard.active.is_empty() {
                    return Ok(true);
                }
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if !matches!(guard.phase, PhaseState::Preparing { .. }) {
                    return Ok(false);
                }
                if guard.active.is_empty() {
                    return Ok(true);
                }
                return Err(guard.blockers());
            }
        }
    }

    /// Cancel an update while in `Staging` or `Preparing` and lower the fence immediately.
    pub fn cancel(&self) -> Result<(), &'static str> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match &guard.phase {
            PhaseState::Idle => Ok(()),
            PhaseState::Staging { .. } | PhaseState::Preparing { .. } => {
                guard.phase = PhaseState::Idle;
                let snap = guard.snapshot();
                drop(guard);
                let _ = self.events.send(snap);
                self.drained_cv.notify_all();
                self.drained_notify.notify_waiters();
                Ok(())
            }
            PhaseState::Cutover { .. } => Err("update_cutover_in_progress"),
        }
    }

    /// Unconditionally reset to `Idle` (used after a failed or rolled-back cutover).
    pub fn reset_idle(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.phase = PhaseState::Idle;
        let snap = guard.snapshot();
        drop(guard);
        let _ = self.events.send(snap);
        self.drained_cv.notify_all();
        self.drained_notify.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staging_does_not_block_work() {
        let barrier = UpdateBarrier::new();
        barrier.begin_staging("0.5.1", Some(1024)).unwrap();
        barrier.update_staging_progress(512, Some(1024));
        assert!(!barrier.is_fenced());

        let _work = barrier
            .try_enter_work(WorkKind::SoftwareInstall, None, "Paper 1.21.4")
            .expect("staging must not block work");
        assert_eq!(barrier.active_work().len(), 1);
    }

    #[test]
    fn preparing_blocks_new_work_without_killing_inflight_and_drains_cleanly() {
        let barrier = UpdateBarrier::new();
        let server_id = Uuid::new_v4();
        let inflight = barrier
            .try_enter_work(WorkKind::SoftwareInstall, Some(server_id), "Paper upgrade")
            .unwrap();

        let blockers = barrier.begin_preparing("0.5.1").unwrap();
        assert_eq!(blockers.len(), 1);
        assert_eq!(blockers[0].label, "Paper upgrade");
        assert!(barrier.is_fenced());

        // New work is rejected while preparing (prevents starvation).
        let err = barrier
            .try_enter_work(WorkKind::Backup, Some(server_id), "Scheduled backup")
            .err()
            .expect("new work must be fenced during preparing");
        assert_eq!(err.code(), "host_update_preparing");

        // Cannot enter cutover while inflight job is still running.
        assert_eq!(
            barrier.enter_cutover("0.5.1"),
            Err("update_drain_incomplete")
        );

        // Once inflight finishes, wait_for_drain wakes immediately and cutover succeeds.
        let b2 = Arc::clone(&barrier);
        let handle = std::thread::spawn(move || b2.wait_for_drain(Duration::from_secs(2)));
        std::thread::sleep(Duration::from_millis(25));
        drop(inflight);
        assert_eq!(handle.join().unwrap(), Ok(true));

        barrier.enter_cutover("0.5.1").unwrap();
        assert!(barrier.is_cutover());
        let cutover_err = barrier
            .try_enter_work(WorkKind::FileMutation, None, "upload")
            .err()
            .unwrap();
        assert_eq!(cutover_err.code(), "host_updating");
        assert_eq!(barrier.cancel(), Err("update_cutover_in_progress"));
    }

    #[test]
    fn cancel_during_preparing_immediately_lowers_fence_and_wakes_waiter() {
        let barrier = UpdateBarrier::new();
        let _inflight = barrier
            .try_enter_work(WorkKind::Backup, None, "Long backup")
            .unwrap();
        barrier.begin_preparing("0.5.1").unwrap();

        let b2 = Arc::clone(&barrier);
        let waiter = std::thread::spawn(move || b2.wait_for_drain(Duration::from_secs(2)));
        std::thread::sleep(Duration::from_millis(20));
        barrier.cancel().unwrap();
        assert_eq!(waiter.join().unwrap(), Ok(false));
        assert!(!barrier.is_fenced());

        let _next = barrier
            .try_enter_work(WorkKind::ServerCreate, None, "New server")
            .expect("fence should be lowered after cancel");
    }

    #[test]
    fn auto_apply_backs_off_without_fencing_when_busy() {
        let barrier = UpdateBarrier::new();
        let inflight = barrier
            .try_enter_work(WorkKind::ServerImport, None, "Importing Survival")
            .unwrap();

        assert_eq!(barrier.try_enter_cutover_if_idle("0.5.1"), Ok(false));
        assert!(
            !barrier.is_fenced(),
            "auto-apply must not raise fence when busy"
        );

        // Another admin job can still start freely.
        let backup = barrier
            .try_enter_work(WorkKind::Backup, None, "Manual backup")
            .unwrap();
        drop(inflight);
        drop(backup);

        // Once truly idle, auto-apply enters cutover atomically in 0ms.
        assert_eq!(barrier.try_enter_cutover_if_idle("0.5.1"), Ok(true));
        assert!(barrier.is_cutover());
    }
}
