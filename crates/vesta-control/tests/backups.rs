//! Backup jobs with the built-in engine over owned temporary directories.
use std::{
    fs,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use vesta_control::{
    backups::store::{LocalStore, ObjectInfo, Store},
    backups::{
        BackupError, BackupEvent, Backups, Environment, JobKind, JobState, LimitsDocument,
        PolicyDocument, ProfileDocument,
    },
    config::{
        BackupLimits, BackupMode, BackupProfile, BackupRepository, BackupSettings, MutationPolicy,
    },
    identity::{DeviceId, PrincipalId, Subject},
    operations::StartGate,
};
use vesta_state::{StateDatabase, StateDirectory, SystemClock};

const OWNER: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
const OWNER_DEVICE: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
const VIEWER: &str = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";
const VIEWER_DEVICE: &str = "dddddddd-dddd-4ddd-8ddd-dddddddddddd";

fn subject(principal: &str, device: &str) -> Subject {
    Subject {
        principal: PrincipalId::parse(principal).unwrap(),
        device: DeviceId::parse(device).unwrap(),
    }
}

fn owner() -> Subject {
    subject(OWNER, OWNER_DEVICE)
}

struct Fixture {
    _temp: tempfile::TempDir,
    game: PathBuf,
    db: StateDatabase,
    settings: BackupSettings,
}

fn profile(name: &str, mode: BackupMode, keep_last: u32) -> BackupProfile {
    BackupProfile {
        name: name.into(),
        mode,
        keep_total: 0,
        keep_hourly: 0,
        keep_last,
        keep_daily: 0,
        keep_weekly: 0,
        keep_monthly: 0,
        on_mutation: MutationPolicy::FailWorld,
        warn_seconds: 0,
        max_snapshots: None,
        max_snapshot_bytes: None,
        max_collection_bytes: None,
        include: Vec::new(),
        exclude: Vec::new(),
    }
}

fn fixture() -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let game = temp.path().join("game");
    fs::create_dir_all(game.join("world/region")).unwrap();
    fs::write(game.join("world/level.dat"), b"level").unwrap();
    fs::write(game.join("world/region.mca"), b"region").unwrap();
    fs::create_dir_all(game.join("logs")).unwrap();
    fs::write(game.join("logs/latest.log"), b"log").unwrap();
    fs::write(game.join("server.properties"), b"motd=x").unwrap();
    let state = StateDirectory::new(temp.path().join("state"), Some(&game)).unwrap();
    let db = StateDatabase::open(state, Arc::new(SystemClock)).unwrap();
    for (index, (principal, device, role)) in [
        (OWNER, OWNER_DEVICE, Some("owner")),
        (VIEWER, VIEWER_DEVICE, None),
    ]
    .into_iter()
    .enumerate()
    {
        db.write(|c| {
            let t = db.clock().millis();
            c.execute("INSERT INTO principals (id,server_id,display_name,status,created_at,updated_at) VALUES (?,?,'User','active',?,?)", rusqlite::params![principal, db.server_id(), t, t])?;
            c.execute("INSERT INTO devices (id,server_id,principal_id,label,public_key_sha256,created_at) VALUES (?,?,?,'Device',?,?)", rusqlite::params![device, db.server_id(), principal, index.to_string().repeat(64), t])?;
            if let Some(role) = role {
                c.execute("INSERT INTO role_assignments (id,principal_id,role_id,granted_by,created_at) VALUES ('eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee',?,?,'fixture',?)", rusqlite::params![principal, role, t])?;
            }
            Ok(())
        })
        .unwrap();
    }
    let settings = BackupSettings {
        repository: BackupRepository::Local(temp.path().join("repo")),
        restore_root: Some(temp.path().join("restores")),
        profiles: vec![
            profile("stopped", BackupMode::Stopped, 2),
            profile("online", BackupMode::Online, 0),
        ],
        limits: BackupLimits {
            min_free_bytes: 0,
            ..Default::default()
        },
    };
    Fixture {
        _temp: temp,
        game,
        db,
        settings,
    }
}

type Events = Arc<Mutex<Vec<BackupEvent>>>;

/// A local store that, once, writes to world data while the backup is reading:
/// an independent writer the backup must detect.
struct MutatingStore {
    inner: LocalStore,
    game: PathBuf,
    done: std::sync::atomic::AtomicBool,
}
impl Store for MutatingStore {
    fn put(&self, key: &str, bytes: &[u8]) -> vesta_control::backups::store::Result<()> {
        if key.starts_with("chunks/") && !self.done.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            fs::write(self.game.join("world/region.mca"), b"changed during backup").unwrap();
        }
        self.inner.put(key, bytes)
    }
    fn get(&self, key: &str) -> vesta_control::backups::store::Result<Vec<u8>> {
        self.inner.get(key)
    }
    fn exists(&self, key: &str) -> vesta_control::backups::store::Result<bool> {
        self.inner.exists(key)
    }
    fn list(
        &self,
        prefix: &str,
        limit: usize,
    ) -> vesta_control::backups::store::Result<Vec<ObjectInfo>> {
        self.inner.list(prefix, limit)
    }
    fn delete(&self, key: &str) -> vesta_control::backups::store::Result<()> {
        self.inner.delete(key)
    }
}

fn open(f: &Fixture, running: bool) -> (Backups, Events, StartGate) {
    open_with(f, running, false)
}

fn open_with(f: &Fixture, running: bool, mutate: bool) -> (Backups, Events, StartGate) {
    let events: Events = Arc::default();
    let sink = events.clone();
    let gate = StartGate::default();
    let generation =
        vesta_game_runtime::process::GenerationId::parse_hex("0123456789abcdef0123456789abcdef")
            .unwrap();
    let BackupRepository::Local(repo) = &f.settings.repository else {
        unreachable!()
    };
    let store: Box<dyn Store> = if mutate {
        Box::new(MutatingStore {
            inner: LocalStore::new(repo.clone()),
            game: f.game.clone(),
            done: Default::default(),
        })
    } else {
        Box::new(LocalStore::new(repo.clone()))
    };
    let backups = Backups::open_with_store(
        f.db.clone(),
        f.settings.clone(),
        store,
        &f.game,
        Environment {
            observe: Box::new(move || Ok(running.then_some(generation))),
            supervisor: None,
            ensure_supervisor: None,
            start_gate: gate.clone(),
            events: Box::new(move |event| sink.lock().unwrap().push(event)),
            protected: vec![f.game.join("private")],
        },
    )
    .unwrap();
    (backups, events, gate)
}

fn wait(backups: &Backups, id: &str) -> vesta_control::backups::Job {
    let until = Instant::now() + Duration::from_secs(30);
    loop {
        let job = backups.job(id).unwrap().unwrap();
        if job.state.finished() {
            return job;
        }
        assert!(Instant::now() < until, "job finishes");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn restore(snapshot: &str, paths: &[&str]) -> JobKind {
    JobKind::Restore {
        snapshot: snapshot.into(),
        paths: paths.iter().map(|p| (*p).to_owned()).collect(),
    }
}

#[test]
fn stopped_backup_snapshots_applies_retention_ignores_and_restores_for_inspection() {
    let f = fixture();
    fs::write(f.game.join(".vesta-backupignore"), "*.log\n").unwrap();
    let (backups, events, gate) = open(&f, false);
    backups.init_repository().unwrap();
    let mut snapshots = Vec::new();
    for round in 0..3 {
        let key = format!("k{round}");
        let id = backups
            .submit(&owner(), "stopped", JobKind::Backup, Some(&key))
            .unwrap();
        let job = wait(&backups, &id);
        assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error_code);
        assert_eq!(job.result.as_ref().unwrap()["consistency"], "stopped");
        snapshots.push(job.snapshot_id.unwrap());
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!gate.blocked(), "start is unblocked afterwards");
    // Retention keeps the last two validated restore points.
    let kept: Vec<String> = backups
        .snapshots("stopped")
        .unwrap()
        .into_iter()
        .map(|s| s.id)
        .collect();
    assert_eq!(kept, snapshots[1..]);
    // The same idempotency key and request returns the same job.
    let first_job = backups.jobs(None, 10).unwrap().last().unwrap().id.clone();
    assert_eq!(
        backups
            .submit(&owner(), "stopped", JobKind::Backup, Some("k0"))
            .unwrap(),
        first_job
    );
    // A different request under the same key is a conflict, not a silent dedupe.
    assert_eq!(
        backups.submit(&owner(), "stopped", JobKind::Verify, Some("k0")),
        Err(BackupError::IdempotencyConflict)
    );
    // A user without backups.create is refused.
    assert_eq!(
        backups.submit(
            &subject(VIEWER, VIEWER_DEVICE),
            "stopped",
            JobKind::Backup,
            Some("k0")
        ),
        Err(BackupError::Forbidden)
    );
    // Composite cursor pages through every job exactly once.
    let all = backups.jobs(None, 10).unwrap();
    let first = backups.jobs(None, 1).unwrap();
    let rest = backups
        .jobs(Some((first[0].created_at, first[0].id.as_str())), 10)
        .unwrap();
    assert_eq!(1 + rest.len(), all.len());
    // Restore paths are literal; pattern syntax is refused.
    assert_eq!(
        backups.submit(
            &owner(),
            "stopped",
            restore(&snapshots[2], &["world/[ab].dat"]),
            None
        ),
        Err(BackupError::Invalid)
    );
    // Inspection restore: a fresh directory, selected paths only.
    let id = backups
        .submit(
            &owner(),
            "stopped",
            restore(&snapshots[2], &["world"]),
            None,
        )
        .unwrap();
    let job = wait(&backups, &id);
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error_code);
    let restored = PathBuf::from(job.result.unwrap()["restored_to"].as_str().unwrap());
    assert_eq!(
        fs::read(restored.join("world/level.dat")).unwrap(),
        b"level"
    );
    assert!(!restored.join("server.properties").exists());
    let verify = backups
        .submit(&owner(), "stopped", JobKind::Verify, None)
        .unwrap();
    assert_eq!(wait(&backups, &verify).state, JobState::Succeeded);
    assert_eq!(
        events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| matches!(e, BackupEvent::Completed { .. }))
            .count(),
        3
    );
    // A full restore has everything except the ignored logs.
    let id = backups
        .submit(&owner(), "stopped", restore(&snapshots[2], &[]), None)
        .unwrap();
    let job = wait(&backups, &id);
    let restored = PathBuf::from(job.result.unwrap()["restored_to"].as_str().unwrap());
    assert!(restored.join("server.properties").is_file());
    assert!(!restored.join("logs/latest.log").exists());
}

#[test]
fn modes_and_world_mutations_decide_failure_without_touching_the_game() {
    let f = fixture();
    // A stopped backup refuses while the game runs; online needs a supervisor.
    let (backups, events, gate) = open(&f, true);
    backups.init_repository().unwrap();
    let stopped = backups
        .submit(&owner(), "stopped", JobKind::Backup, None)
        .unwrap();
    let job = wait(&backups, &stopped);
    assert_eq!(
        job.error_code.as_deref(),
        Some("backup_requires_stopped_server")
    );
    assert!(!gate.blocked());
    let online = backups
        .submit(&owner(), "online", JobKind::Backup, None)
        .unwrap();
    assert_eq!(
        wait(&backups, &online).error_code.as_deref(),
        Some("backup_online_requires_supervisor")
    );
    assert!(matches!(
        events.lock().unwrap().last(),
        Some(BackupEvent::Failed { .. })
    ));
    drop(backups);
    // An independent write to world data during the scan fails the safe preset, and
    // the rejected snapshot never becomes a restore point.
    let (backups, _, _) = open_with(&f, false, true);
    let id = backups
        .submit(&owner(), "stopped", JobKind::Backup, None)
        .unwrap();
    let job = wait(&backups, &id);
    assert_eq!(job.state, JobState::Failed);
    assert_eq!(job.error_code.as_deref(), Some("backup_source_changed"));
    let result = job.result.unwrap();
    assert_eq!(result["world_changed"], true);
    assert!(
        result["changed_paths"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p == "world/region.mca")
    );
    assert!(backups.snapshots("stopped").unwrap().is_empty());
    // Unknown profiles and malformed restores are refused up front.
    assert!(
        backups
            .submit(&owner(), "nope", JobKind::Backup, None)
            .is_err()
    );
    for request in [
        restore("../escape", &[]),
        restore("0123456789abcdef", &["../x"]),
    ] {
        assert!(backups.submit(&owner(), "stopped", request, None).is_err());
    }
}

#[test]
fn a_queued_job_is_refused_when_its_submitter_lost_authority() {
    let f = fixture();
    let (backups, _, _) = open(&f, false);
    backups.init_repository().unwrap();
    // Revoke the submitting device after admission but before the worker runs it.
    f.db.write(|c| {
        c.execute(
            "INSERT INTO backup_jobs (id,profile,kind,state,requested_by,requested_device,created_at) VALUES ('q1','stopped','backup','queued',?,?,1)",
            rusqlite::params![OWNER, VIEWER_DEVICE],
        )?;
        Ok(())
    })
    .unwrap();
    let job = wait(&backups, "q1");
    assert_eq!(job.state, JobState::Failed);
    assert_eq!(job.error_code.as_deref(), Some("backup_authority_revoked"));
}

#[test]
fn a_job_interrupted_by_an_agent_crash_is_marked_uncertain() {
    let f = fixture();
    f.db.write(|c| {
        c.execute(
            "INSERT INTO backup_jobs (id,profile,kind,state,requested_by,requested_device,created_at,started_at) VALUES ('j1','stopped','backup','running',?,?,1,1)",
            rusqlite::params![OWNER, OWNER_DEVICE],
        )?;
        Ok(())
    })
    .unwrap();
    let (backups, _, _) = open(&f, false);
    let job = backups.job("j1").unwrap().unwrap();
    assert_eq!(job.state, JobState::Uncertain);
    assert_eq!(job.error_code.as_deref(), Some("backup_interrupted"));
}

fn tree(root: &std::path::Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    let mut out = std::collections::BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else {
                let relative = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                out.insert(relative, fs::read(&path).unwrap());
            }
        }
    }
    out
}

fn backup_now(backups: &Backups, profile: &str) -> String {
    let id = backups
        .submit(&owner(), profile, JobKind::Backup, None)
        .unwrap();
    let job = wait(backups, &id);
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error_code);
    job.snapshot_id.unwrap()
}

fn restore_in_place(
    backups: &Backups,
    snapshot: &str,
    paths: &[&str],
) -> vesta_control::backups::Job {
    let prepared = backups
        .prepare_restore(
            &owner(),
            "stopped",
            snapshot,
            paths.iter().map(|p| (*p).to_owned()).collect(),
            false,
        )
        .unwrap();
    backups
        .confirm_restore(&owner(), &prepared.job_id, &prepared.token)
        .unwrap();
    wait(backups, &prepared.job_id)
}

#[test]
fn in_place_restore_needs_exact_confirmation_and_can_be_undone_from_its_safety_snapshot() {
    let f = fixture();
    fs::write(f.game.join(".vesta-backupignore"), "logs/\n").unwrap();
    fs::create_dir_all(f.game.join("private")).unwrap();
    fs::write(f.game.join("private/key"), b"key-1").unwrap();
    let (backups, _, gate) = open(&f, false);
    backups.init_repository().unwrap();
    let snapshot = backup_now(&backups, "stopped");
    let original = tree(&f.game);

    // Later changes: an edit, a new file, a newer log (ignored) and a rotated key
    // (protected).
    fs::write(f.game.join("world/level.dat"), b"griefed").unwrap();
    fs::write(f.game.join("world/extra.dat"), b"extra").unwrap();
    fs::write(f.game.join("logs/latest.log"), b"newer log").unwrap();
    fs::write(f.game.join("private/key"), b"key-2").unwrap();
    let changed = tree(&f.game);

    // Restoring needs backups.restore.
    let viewer = subject(VIEWER, VIEWER_DEVICE);
    assert_eq!(
        backups
            .prepare_restore(&viewer, "stopped", &snapshot, vec![], false)
            .unwrap_err(),
        BackupError::Forbidden
    );
    // A prepared restore does nothing until it is confirmed.
    let prepared = backups
        .prepare_restore(&owner(), "stopped", &snapshot, vec![], false)
        .unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let job = backups.job(&prepared.job_id).unwrap().unwrap();
    assert_eq!(job.state, JobState::AwaitingConfirmation);
    assert_eq!(tree(&f.game), changed);
    // Only the same principal and device can confirm; that refusal burns nothing.
    assert_eq!(
        backups.confirm_restore(&viewer, &prepared.job_id, &prepared.token),
        Err(BackupError::ConfirmationInvalid)
    );
    assert_eq!(
        backups.job(&prepared.job_id).unwrap().unwrap().state,
        JobState::AwaitingConfirmation
    );
    // A wrong token burns the request.
    let wrong = vesta_control::operations::ConfirmationToken::try_from("A".repeat(43)).unwrap();
    assert_eq!(
        backups.confirm_restore(&owner(), &prepared.job_id, &wrong),
        Err(BackupError::ConfirmationInvalid)
    );
    assert_eq!(
        backups.confirm_restore(&owner(), &prepared.job_id, &prepared.token),
        Err(BackupError::ConfirmationInvalid)
    );
    let burned = backups.job(&prepared.job_id).unwrap().unwrap();
    assert_eq!(burned.state, JobState::Failed);
    assert_eq!(
        burned.error_code.as_deref(),
        Some("backup_confirmation_invalid")
    );
    assert_eq!(tree(&f.game), changed);

    // Confirmed: the world returns, ignored and protected paths stay as they are.
    let job = restore_in_place(&backups, &snapshot, &[]);
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error_code);
    let result = job.result.unwrap();
    let mut expected = original.clone();
    expected.insert("logs/latest.log".into(), b"newer log".to_vec());
    expected.insert("private/key".into(), b"key-2".to_vec());
    assert_eq!(tree(&f.game), expected);
    assert!(!gate.blocked());

    // The safety snapshot holds the state just before the restore and undoes it.
    let safety = result["safety_snapshot_id"].as_str().unwrap().to_owned();
    let listed: Vec<String> = backups
        .safety_snapshots("stopped")
        .unwrap()
        .into_iter()
        .map(|s| s.id)
        .collect();
    assert_eq!(listed, vec![safety.clone()]);
    assert!(
        backups
            .snapshots("stopped")
            .unwrap()
            .iter()
            .all(|s| s.id != safety),
        "safety snapshots are not profile restore points"
    );
    let undo = restore_in_place(&backups, &safety, &[]);
    assert_eq!(undo.state, JobState::Succeeded, "{:?}", undo.error_code);
    assert_eq!(tree(&f.game), changed);

    // A selective restore changes only that path.
    let partial = restore_in_place(&backups, &snapshot, &["world/level.dat"]);
    assert_eq!(
        partial.state,
        JobState::Succeeded,
        "{:?}",
        partial.error_code
    );
    assert_eq!(fs::read(f.game.join("world/level.dat")).unwrap(), b"level");
    assert!(f.game.join("world/extra.dat").exists());
}

#[test]
fn in_place_restore_refuses_a_running_game_and_snapshots_that_are_not_restore_points() {
    let f = fixture();
    let (backups, _, _) = open(&f, false);
    backups.init_repository().unwrap();
    let snapshot = backup_now(&backups, "stopped");
    fs::write(f.game.join("world/level.dat"), b"changed").unwrap();
    let before = tree(&f.game);
    drop(backups);

    // A running game refuses before anything changes.
    let (running, _, gate) = open(&f, true);
    let job = restore_in_place(&running, &snapshot, &[]);
    assert_eq!(
        job.error_code.as_deref(),
        Some("backup_requires_stopped_server")
    );
    assert_eq!(tree(&f.game), before);
    assert!(!gate.blocked());
    drop(running);

    // A snapshot rejected for inconsistency, or unknown, is never restored.
    let (mutating, _, _) = open_with(&f, false, true);
    let id = mutating
        .submit(&owner(), "stopped", JobKind::Backup, None)
        .unwrap();
    let rejected = wait(&mutating, &id);
    assert_eq!(
        rejected.error_code.as_deref(),
        Some("backup_source_changed")
    );
    let rejected = rejected.snapshot_id.unwrap();
    drop(mutating);
    let (backups, _, _) = open(&f, false);
    let before = tree(&f.game);
    let job = restore_in_place(&backups, &rejected, &[]);
    assert_eq!(
        job.error_code.as_deref(),
        Some("backup_snapshot_not_restorable")
    );
    let job = restore_in_place(&backups, "0123456789abcdef0123456789abcdef", &[]);
    assert_eq!(job.error_code.as_deref(), Some("backup_snapshot_unknown"));
    let job = restore_in_place(&backups, &snapshot, &["world/missing.dat"]);
    assert_eq!(
        job.error_code.as_deref(),
        Some("backup_restore_path_not_in_snapshot")
    );
    assert_eq!(job.state, JobState::Failed);
    assert_eq!(tree(&f.game), before);

    // An expired confirmation can no longer be redeemed.
    let prepared = backups
        .prepare_restore(&owner(), "stopped", &snapshot, vec![], true)
        .unwrap();
    f.db.write(|c| {
        c.execute(
            "UPDATE backup_jobs SET confirm_by=1 WHERE id=?",
            rusqlite::params![prepared.job_id],
        )?;
        Ok(())
    })
    .unwrap();
    assert_eq!(
        backups.confirm_restore(&owner(), &prepared.job_id, &prepared.token),
        Err(BackupError::ConfirmationInvalid)
    );
    let expired = backups.job(&prepared.job_id).unwrap().unwrap();
    assert_eq!(
        expired.error_code.as_deref(),
        Some("backup_confirmation_expired")
    );
}

/// What a crashed agent leaves behind: a running in-place restore that was applying.
fn interrupt(f: &Fixture, id: &str) {
    f.db.write(|c| {
        c.execute(
            "INSERT INTO backup_jobs (id,profile,kind,state,requested_by,requested_device,target,created_at,started_at,applying) VALUES (?,'stopped','restore_in_place','running',?,?,'{}',1,1,1)",
            rusqlite::params![id, OWNER, OWNER_DEVICE],
        )?;
        Ok(())
    })
    .unwrap();
}

#[test]
fn an_interrupted_restore_blocks_starts_until_resolved_or_superseded() {
    let f = fixture();
    let (backups, _, _) = open(&f, false);
    backups.init_repository().unwrap();
    let snapshot = backup_now(&backups, "stopped");
    drop(backups);

    interrupt(&f, "interrupted-1");
    let (backups, _, gate) = open(&f, false);
    let job = backups.job("interrupted-1").unwrap().unwrap();
    assert_eq!(job.state, JobState::RecoveryRequired);
    assert_eq!(
        job.error_code.as_deref(),
        Some("backup_restore_interrupted")
    );
    assert!(gate.blocked(), "starts are blocked on open");
    assert!(backups.recovery_required());
    // Resolving needs backups.restore; then starts are allowed again.
    assert_eq!(
        backups.resolve_recovery(&subject(VIEWER, VIEWER_DEVICE), "interrupted-1"),
        Err(BackupError::Forbidden)
    );
    assert!(gate.blocked());
    backups.resolve_recovery(&owner(), "interrupted-1").unwrap();
    assert!(!gate.blocked());
    assert!(!backups.recovery_required());
    assert_eq!(
        backups.resolve_recovery(&owner(), "interrupted-1"),
        Err(BackupError::UnknownJob)
    );
    drop(backups);

    // A later complete restore also clears it.
    interrupt(&f, "interrupted-2");
    let (backups, _, gate) = open(&f, false);
    assert!(gate.blocked());
    let job = restore_in_place(&backups, &snapshot, &[]);
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error_code);
    assert!(!gate.blocked());
    let cleared = backups.job("interrupted-2").unwrap().unwrap();
    assert_eq!(cleared.state, JobState::Failed);
    assert_eq!(cleared.result.unwrap()["recovery"], "superseded_by_restore");
}

fn backup_error(backups: &Backups, profile: &str) -> Option<String> {
    let id = backups
        .submit(&owner(), profile, JobKind::Backup, None)
        .unwrap();
    wait(backups, &id).error_code
}

#[test]
fn snapshot_limits_stop_backups_after_retention_without_deleting_anything() {
    let mut f = fixture();
    // "stopped" keeps the last 2 and may hold 2: retention keeps it within its cap.
    f.settings.profiles[0].max_snapshots = Some(2);
    // "archive" keeps everything, so only the global cap bounds it.
    f.settings.profiles.push(BackupProfile {
        max_snapshots: None,
        ..profile("archive", BackupMode::Stopped, 0)
    });
    f.settings.limits.max_snapshots = Some(4);
    let (backups, _, _) = open(&f, false);
    backups.init_repository().unwrap();
    for _ in 0..3 {
        assert_eq!(backup_error(&backups, "stopped"), None);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(backups.snapshots("stopped").unwrap().len(), 2);
    // 2 restore points in "stopped" leave room for 2 archive snapshots, not 3.
    assert_eq!(backup_error(&backups, "archive"), None);
    assert_eq!(backup_error(&backups, "archive"), None);
    let status = backups.storage().unwrap();
    assert_eq!(status.backups_stopped, None);
    assert_eq!(
        backup_error(&backups, "archive").as_deref(),
        Some(vesta_control::backups::SNAPSHOT_LIMIT)
    );
    let status = backups.storage().unwrap();
    assert_eq!(status.restore_points, 4, "nothing was deleted");
    assert_eq!(
        status.backups_stopped.as_deref(),
        Some(vesta_control::backups::SNAPSHOT_LIMIT)
    );
    // A retention-bounded profile still works at the global cap.
    assert_eq!(backup_error(&backups, "stopped"), None);
    assert_eq!(backups.storage().unwrap().backups_stopped, None);
}

#[test]
fn size_and_free_space_budgets_refuse_backups_and_restores() {
    let mut f = fixture();
    f.settings.limits.max_repository_bytes = Some(1);
    let (backups, _, _) = open(&f, false);
    backups.init_repository().unwrap();
    assert_eq!(
        backup_error(&backups, "stopped").as_deref(),
        Some(vesta_control::backups::STORAGE_LIMIT)
    );
    assert!(backups.snapshots("stopped").unwrap().is_empty());
    let status = backups.storage().unwrap();
    assert_eq!(status.limits.max_repository_bytes, Some(1));
    assert!(status.free_bytes.is_some());
    drop(backups);

    // A generous size limit, then a free-space reserve no disk can meet.
    f.settings.limits.max_repository_bytes = Some(1 << 30);
    let (backups, _, _) = open(&f, false);
    assert_eq!(backup_error(&backups, "stopped"), None);
    let snapshot = backups.snapshots("stopped").unwrap()[0].id.clone();
    drop(backups);
    f.settings.limits.min_free_bytes = u64::MAX / 2;
    let (backups, _, gate) = open(&f, false);
    assert_eq!(
        backup_error(&backups, "stopped").as_deref(),
        Some(vesta_control::backups::DISK_SPACE_LOW)
    );
    fs::write(f.game.join("world/level.dat"), b"changed").unwrap();
    let before = tree(&f.game);
    let job = restore_in_place(&backups, &snapshot, &[]);
    assert_eq!(
        job.error_code.as_deref(),
        Some(vesta_control::backups::DISK_SPACE_LOW)
    );
    assert_eq!(job.state, JobState::Failed);
    assert_eq!(tree(&f.game), before);
    assert!(!gate.blocked());
}

fn policy_document(profiles: &[(&str, &str, u32)], max_snapshots: Option<u32>) -> PolicyDocument {
    PolicyDocument {
        profiles: profiles
            .iter()
            .map(|(name, mode, keep_last)| ProfileDocument {
                name: (*name).into(),
                mode: (*mode).into(),
                keep_total: 0,

                keep_hourly: 0,

                keep_last: *keep_last,
                keep_daily: 0,
                keep_weekly: 0,
                keep_monthly: 0,
                on_mutation: None,
                warn_seconds: Some(0),
                max_snapshots: None,
                max_snapshot_bytes: None,
                max_collection_bytes: None,
                include: Vec::new(),
                exclude: Vec::new(),
            })
            .collect(),
        limits: LimitsDocument {
            max_snapshots,
            max_repository_bytes: None,
            min_free_bytes: Some(0),
        },
    }
}

#[test]
fn an_owner_edits_the_backup_policy_at_runtime_with_revision_checks() {
    let f = fixture();
    let (backups, _, _) = open(&f, false);
    backups.init_repository().unwrap();
    let initial = backups.policy();
    assert_eq!(initial.revision, None, "host.toml applies at first");
    assert_eq!(initial.profiles.len(), 2);

    // Only the owner may edit; a viewer is refused before anything is stored.
    let document = policy_document(&[("hourly", "stopped", 3)], Some(10));
    assert_eq!(
        backups.set_policy(&subject(VIEWER, VIEWER_DEVICE), None, &document),
        Err(BackupError::Forbidden)
    );
    // Invalid documents never reach storage.
    for bad in [
        policy_document(&[("hourly", "paused", 3)], None),
        policy_document(&[("Bad Name", "stopped", 3)], None),
        policy_document(&[("a", "stopped", 1), ("a", "stopped", 1)], None),
        policy_document(&[("hourly", "stopped", 3)], Some(0)),
    ] {
        assert_eq!(
            backups.set_policy(&owner(), None, &bad),
            Err(BackupError::Invalid)
        );
    }
    assert_eq!(backups.set_policy(&owner(), None, &document), Ok(1));
    let current = backups.policy();
    assert_eq!(current.revision, Some(1));
    assert_eq!(current.limits.max_snapshots, Some(10));
    assert_eq!(current.limits.min_free_bytes, 0);

    // It applies immediately: the new profile works, the removed one is unknown.
    assert_eq!(backup_error(&backups, "hourly"), None);
    assert_eq!(
        backups.submit(&owner(), "stopped", JobKind::Backup, None),
        Err(BackupError::UnknownProfile)
    );
    // A stale editor is refused instead of overwriting.
    assert_eq!(
        backups.set_policy(&owner(), None, &document),
        Err(BackupError::PolicyConflict)
    );
    let two = policy_document(&[("hourly", "stopped", 5), ("weekly", "stopped", 4)], None);
    assert_eq!(backups.set_policy(&owner(), Some(1), &two), Ok(2));
    drop(backups);

    // Stored policies survive a restart.
    let (backups, _, _) = open(&f, false);
    assert_eq!(backups.policy().revision, Some(2));
    assert_eq!(backups.policy().profile("weekly").unwrap().keep_last, 4);
    // Reset needs the current revision, then host.toml applies again.
    assert_eq!(
        backups.reset_policy(&owner(), 1),
        Err(BackupError::PolicyConflict)
    );
    assert_eq!(
        backups.reset_policy(&subject(VIEWER, VIEWER_DEVICE), 2),
        Err(BackupError::Forbidden)
    );
    backups.reset_policy(&owner(), 2).unwrap();
    assert_eq!(*backups.policy(), *initial);
    let audited: i64 = f
        .db
        .read(|c| {
            Ok(c.query_row(
                "SELECT count(*) FROM audit_events WHERE action IN ('backups.policy.update','backups.policy.reset')",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(audited, 3);
    backups.set_policy(&owner(), None, &document).unwrap();
    drop(backups);

    // A stored policy that no longer validates refuses to open rather than guessing.
    f.db.write(|c| {
        c.execute(
            "UPDATE backup_policy SET policy_json='{\"profiles\":[{\"name\":\"bad\",\"mode\":\"invalid\"}]}'",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    let BackupRepository::Local(repo) = &f.settings.repository else {
        unreachable!()
    };
    let refused = Backups::open_with_store(
        f.db.clone(),
        f.settings.clone(),
        Box::new(LocalStore::new(repo.clone())),
        &f.game,
        Environment {
            observe: Box::new(|| Ok(None)),
            supervisor: None,
            ensure_supervisor: None,
            start_gate: StartGate::default(),
            events: Box::new(|_| {}),
            protected: Vec::new(),
        },
    );
    assert_eq!(refused.err(), Some(BackupError::State));
}

#[test]
fn remote_configuration_initializes_filters_persists_and_replays_without_overwriting() {
    let mut f = fixture();
    f.settings.profiles.clear();
    let (backups, _, _) = open(&f, false);
    assert!(!backups.repository_initialized());
    let mut doc = policy_document(&[("daily", "stopped", 7)], None);
    doc.profiles[0].include = vec!["world".into(), "server.properties".into()];
    doc.profiles[0].exclude = vec!["world/region.mca".into()];
    assert_eq!(
        backups.configure(&subject(VIEWER, VIEWER_DEVICE), None, &doc, true, "setup"),
        Err(BackupError::Forbidden)
    );
    assert!(!backups.repository_initialized());
    assert_eq!(
        backups.configure(&owner(), None, &doc, true, "setup"),
        Ok(1)
    );
    assert!(backups.repository_initialized());
    assert_eq!(
        backups.configure(&owner(), None, &doc, true, "setup"),
        Ok(1)
    );
    assert_eq!(
        backups.configure(&owner(), None, &doc, true, "stale"),
        Err(BackupError::PolicyConflict)
    );
    let id = backups
        .submit(&owner(), "daily", JobKind::Backup, None)
        .unwrap();
    let job = wait(&backups, &id);
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error_code);
    let restored = backups
        .submit(
            &owner(),
            "daily",
            restore(&job.snapshot_id.unwrap(), &[]),
            None,
        )
        .unwrap();
    assert_eq!(wait(&backups, &restored).state, JobState::Succeeded);
    let files = tree(&f.settings.restore_root.as_ref().unwrap().join(restored));
    assert!(files.contains_key("world/level.dat"));
    assert!(files.contains_key("server.properties"));
    assert!(!files.contains_key("world/region.mca"));
    assert!(!files.contains_key("logs/latest.log"));
    let empty = policy_document(&[], None);
    assert_eq!(
        backups.configure(&owner(), Some(1), &empty, false, "disable"),
        Ok(2)
    );
    assert!(backups.policy().profiles.is_empty());
    assert_eq!(
        backups.configure(&owner(), Some(1), &empty, false, "setup"),
        Err(BackupError::IdempotencyConflict)
    );
    drop(backups);
    let (backups, _, _) = open(&f, false);
    assert_eq!(backups.policy().revision, Some(2));
    assert_eq!(
        backups.configure(&owner(), None, &doc, true, "setup"),
        Ok(1)
    );
    assert!(
        backups.policy().profiles.is_empty(),
        "a replay cannot resurrect a deleted profile"
    );
    let count: i64 = f.db.read(|c| Ok(c.query_row("SELECT count(*) FROM audit_events WHERE action IN ('backups.repository.configure','backups.config.update')", [], |r| r.get(0))?)).unwrap();
    assert_eq!(count, 2);
    let mut invalid = doc;
    invalid.profiles[0].include = vec!["../state".into()];
    assert_eq!(
        backups.configure(&owner(), Some(2), &invalid, true, "escape"),
        Err(BackupError::Invalid)
    );
}

#[cfg(windows)]
#[test]
fn remote_repository_initialization_refuses_a_junction_before_writing() {
    let mut f = fixture();
    let target = f._temp.path().join("external");
    fs::create_dir(&target).unwrap();
    let junction = f._temp.path().join("linked-repository");
    let status = std::process::Command::new("cmd")
        .args(["/d", "/c", "mklink", "/J"])
        .arg(&junction)
        .arg(&target)
        .output()
        .unwrap()
        .status;
    assert!(status.success());
    f.settings.repository = BackupRepository::Local(junction);
    let (backups, _, _) = open(&f, false);
    let doc = policy_document(&[("daily", "stopped", 7)], None);
    assert_eq!(
        backups.configure(&owner(), None, &doc, true, "linked-setup"),
        Err(BackupError::Invalid)
    );
    assert!(!target.join("config.json").exists());
    assert_eq!(backups.policy().revision, None);
}

#[test]
fn per_profile_byte_limits_keep_the_last_success_and_surface_usage() {
    let mut f = fixture();
    f.settings.profiles[0].keep_last = 0;
    let (backups, _, _) = open(&f, false);
    backups.init_repository().unwrap();
    assert_eq!(backup_error(&backups, "stopped"), None);
    let first = backups.snapshots("stopped").unwrap().pop().unwrap().id;
    let status = backups.storage().unwrap();
    let usage = status
        .profiles
        .iter()
        .find(|p| p.name == "stopped")
        .unwrap()
        .collection_bytes;
    assert!(usage > 1);
    let mut policy =
        PolicyDocument::from_policy(&backups.policy().profiles, &backups.policy().limits);
    policy.profiles[0].max_snapshot_bytes = Some(1);
    let saved = backups.set_policy(&owner(), None, &policy).unwrap();
    assert_eq!(
        backup_error(&backups, "stopped").as_deref(),
        Some(vesta_control::backups::SNAPSHOT_SIZE_LIMIT)
    );
    assert_eq!(backups.snapshots("stopped").unwrap()[0].id, first);
    policy.profiles[0].max_snapshot_bytes = None;
    policy.profiles[0].max_collection_bytes = Some(1);
    backups.set_policy(&owner(), Some(saved), &policy).unwrap();
    assert_eq!(
        backup_error(&backups, "stopped").as_deref(),
        Some(vesta_control::backups::COLLECTION_SIZE_LIMIT)
    );
    assert_eq!(backups.snapshots("stopped").unwrap()[0].id, first);
    let status = backups.storage().unwrap();
    assert_eq!(status.profiles[0].max_collection_bytes, Some(1));
    assert_eq!(status.profiles[0].collection_bytes, usage);
}

#[test]
fn per_profile_collection_cap_prunes_oldest_unkept_snapshot() {
    let mut f = fixture();
    f.settings.profiles[0].keep_last = 0;
    let write_world = |seed: u32| {
        let mut state = seed;
        let bytes = (0..32768)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state as u8
            })
            .collect::<Vec<_>>();
        fs::write(f.game.join("world/region.mca"), bytes).unwrap();
    };
    write_world(1);
    let (backups, _, _) = open(&f, false);
    backups.init_repository().unwrap();
    assert_eq!(backup_error(&backups, "stopped"), None);
    let oldest = backups.snapshots("stopped").unwrap()[0].id.clone();
    let max = backups.storage().unwrap().profiles[0].collection_bytes + 4096;
    let mut policy =
        PolicyDocument::from_policy(&backups.policy().profiles, &backups.policy().limits);
    policy.profiles[0].max_collection_bytes = Some(max);
    backups.set_policy(&owner(), None, &policy).unwrap();
    write_world(2);
    assert_eq!(backup_error(&backups, "stopped"), None);
    let snapshots = backups.snapshots("stopped").unwrap();
    assert_eq!(snapshots.len(), 1);
    assert_ne!(snapshots[0].id, oldest);
    assert!(backups.storage().unwrap().profiles[0].collection_bytes <= max);
}

// ---- Requirement tests: backup byte limits and failure automation ----

fn failure_events(f: &Fixture) -> Vec<(String, String)> {
    f.db.read(|c| {
        let exists: bool = c.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='backup_failure_events')",
            [],
            |row| row.get(0),
        )?;
        if !exists {
            return Ok(Vec::new());
        }
        let mut q = c.prepare("SELECT profile,error_code FROM backup_failure_events ORDER BY rowid")?;
        let rows = q
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    })
    .unwrap()
}

// REQ backups: a single backup larger than max_snapshot_bytes fails with a clear
// code, keeps earlier backups, and emits one durable failure event for automation.
#[test]
fn req_oversized_backup_fails_and_emits_a_failure_event() {
    let mut f = fixture();
    f.settings.profiles[0].keep_last = 0;
    f.settings.profiles[0].max_snapshot_bytes = Some(1);
    let (backups, _, _) = open(&f, false);
    backups.init_repository().unwrap();
    assert_eq!(
        backup_error(&backups, "stopped").as_deref(),
        Some(vesta_control::backups::SNAPSHOT_SIZE_LIMIT)
    );
    assert!(backups.snapshots("stopped").unwrap().is_empty());
    assert_eq!(
        failure_events(&f),
        vec![(
            "stopped".to_owned(),
            vesta_control::backups::SNAPSHOT_SIZE_LIMIT.to_owned()
        )]
    );
}

// REQ backups: successful backups emit no failure events.
#[test]
fn req_successful_backup_emits_no_failure_event() {
    let f = fixture();
    let (backups, _, _) = open(&f, false);
    backups.init_repository().unwrap();
    assert_eq!(backup_error(&backups, "stopped"), None);
    assert!(failure_events(&f).is_empty());
}

// REQ backups: a backup started by a failure-triggered workflow does not trigger
// failure workflows again when it fails (no failure loops).
#[test]
fn req_failure_workflow_backups_do_not_retrigger_failure_events() {
    let mut f = fixture();
    f.settings.profiles[0].max_snapshot_bytes = Some(1);
    let (backups, _, _) = open(&f, false);
    backups.init_repository().unwrap();
    let id = backups
        .submit(
            &owner(),
            "stopped",
            JobKind::Backup,
            Some("automation-failure.run.0.0"),
        )
        .unwrap();
    assert!(wait(&backups, &id).error_code.is_some());
    assert!(failure_events(&f).is_empty());
    // An ordinary automation backup still reports its failure.
    let id = backups
        .submit(
            &owner(),
            "stopped",
            JobKind::Backup,
            Some("automation.run.0.0"),
        )
        .unwrap();
    assert!(wait(&backups, &id).error_code.is_some());
    assert_eq!(failure_events(&f).len(), 1);
}

// REQ backups: a collection cap the newest backup alone cannot fit under fails the
// backup and never deletes older backups to make room.
#[test]
fn req_collection_cap_never_empties_the_collection() {
    let mut f = fixture();
    f.settings.profiles[0].keep_last = 0;
    let (backups, _, _) = open(&f, false);
    backups.init_repository().unwrap();
    assert_eq!(backup_error(&backups, "stopped"), None);
    let before = backups.snapshots("stopped").unwrap();
    drop(backups);
    f.settings.profiles[0].max_collection_bytes = Some(1);
    let (backups, _, _) = open(&f, false);
    assert_eq!(
        backup_error(&backups, "stopped").as_deref(),
        Some(vesta_control::backups::COLLECTION_SIZE_LIMIT)
    );
    let after = backups.snapshots("stopped").unwrap();
    assert_eq!(
        before.iter().map(|s| &s.id).collect::<Vec<_>>(),
        after.iter().map(|s| &s.id).collect::<Vec<_>>()
    );
    let usage = backups.storage().unwrap();
    let profile = usage.profiles.iter().find(|p| p.name == "stopped").unwrap();
    assert_eq!(profile.max_collection_bytes, Some(1));
}

// REQ backups: profile limits are validated when the policy is saved.
#[test]
fn req_profile_byte_limits_must_be_positive() {
    let f = fixture();
    let (backups, _, _) = open(&f, false);
    backups.init_repository().unwrap();
    let mut policy =
        PolicyDocument::from_policy(&backups.policy().profiles, &backups.policy().limits);
    policy.profiles[0].max_snapshot_bytes = Some(0);
    assert!(backups.set_policy(&owner(), None, &policy).is_err());
    policy.profiles[0].max_snapshot_bytes = None;
    policy.profiles[0].max_collection_bytes = Some(0);
    assert!(backups.set_policy(&owner(), None, &policy).is_err());
}

fn restore_now(backups: &Backups, snapshot: &str, key: &str) -> vesta_control::backups::Job {
    let id = backups
        .submit(
            &owner(),
            "stopped",
            JobKind::RestoreInPlace {
                snapshot: snapshot.into(),
                paths: Vec::new(),
            },
            Some(key),
        )
        .unwrap();
    wait(backups, &id)
}

#[test]
fn one_request_in_place_restore_is_refused_while_running_replays_and_undoes() {
    let f = fixture();
    let (backups, _, _) = open(&f, false);
    backups.init_repository().unwrap();
    let snapshot = backup_now(&backups, "stopped");
    let original = tree(&f.game);
    fs::write(f.game.join("world/level.dat"), b"griefed").unwrap();
    let changed = tree(&f.game);
    drop(backups);

    // A running game refuses at admission: no job, nothing changes.
    let (running, _, _) = open(&f, true);
    let request = JobKind::RestoreInPlace {
        snapshot: snapshot.clone(),
        paths: Vec::new(),
    };
    assert_eq!(
        running.submit(
            &owner(),
            "stopped",
            request.clone(),
            Some("restore-key-0001")
        ),
        Err(BackupError::GameRunning)
    );
    assert!(
        running
            .jobs(None, 10)
            .unwrap()
            .iter()
            .all(|j| j.kind != "restore_in_place")
    );
    drop(running);

    let (backups, _, gate) = open(&f, false);
    // Restoring needs backups.restore.
    assert_eq!(
        backups.submit(
            &subject(VIEWER, VIEWER_DEVICE),
            "stopped",
            request.clone(),
            Some("restore-key-0002"),
        ),
        Err(BackupError::Forbidden)
    );
    let id = backups
        .submit(
            &owner(),
            "stopped",
            request.clone(),
            Some("restore-key-0003"),
        )
        .unwrap();
    // The same key and request is the same job; another request is a conflict.
    assert_eq!(
        backups
            .submit(&owner(), "stopped", request, Some("restore-key-0003"))
            .unwrap(),
        id
    );
    assert_eq!(
        backups.submit(
            &owner(),
            "stopped",
            JobKind::RestoreInPlace {
                snapshot: snapshot.clone(),
                paths: vec!["world/level.dat".into()],
            },
            Some("restore-key-0003"),
        ),
        Err(BackupError::IdempotencyConflict)
    );
    let job = wait(&backups, &id);
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error_code);
    assert_eq!(job.target_snapshot.as_deref(), Some(snapshot.as_str()));
    assert_eq!(tree(&f.game), original);
    assert!(!gate.blocked());

    // Undo: restore the safety snapshot the result names.
    let safety = job.result.unwrap()["safety_snapshot_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let undo = restore_now(&backups, &safety, "restore-key-0004");
    assert_eq!(undo.state, JobState::Succeeded, "{:?}", undo.error_code);
    assert_eq!(tree(&f.game), changed);
}

#[test]
fn safety_snapshots_backing_a_recovery_survive_retention_and_delete() {
    let f = fixture();
    let (backups, _, _) = open(&f, false);
    backups.init_repository().unwrap();
    let snapshot = backup_now(&backups, "stopped");
    let first = restore_now(&backups, &snapshot, "pin-restore-0000");
    let pinned = first.result.unwrap()["safety_snapshot_id"]
        .as_str()
        .unwrap()
        .to_owned();
    drop(backups);
    // An interrupted restore whose undo is that safety snapshot.
    f.db.write(|c| {
        c.execute(
            "INSERT INTO backup_jobs (id,profile,kind,state,requested_by,requested_device,target,created_at,started_at,applying,safety_snapshot_id) VALUES ('interrupted-pin','stopped','restore_in_place','running',?,?,'{}',1,1,1,?)",
            rusqlite::params![OWNER, OWNER_DEVICE, pinned],
        )?;
        Ok(())
    })
    .unwrap();
    let (backups, _, gate) = open(&f, false);
    assert!(gate.blocked());
    assert_eq!(
        backups.pinned_safety_snapshots().unwrap(),
        vec![pinned.clone()]
    );
    // Six partial restores (partial ones do not supersede the recovery) would
    // prune the oldest safety snapshot; the pinned one stays.
    for n in 0..6 {
        let id = backups
            .submit(
                &owner(),
                "stopped",
                JobKind::RestoreInPlace {
                    snapshot: snapshot.clone(),
                    paths: vec!["world/level.dat".into()],
                },
                Some(&format!("pin-restore-{n:04}x")),
            )
            .unwrap();
        // Starts stay blocked, but a restore is not a start.
        let job = wait(&backups, &id);
        assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error_code);
    }
    let safety: Vec<String> = backups
        .safety_snapshots("stopped")
        .unwrap()
        .into_iter()
        .map(|s| s.id)
        .collect();
    assert_eq!(safety.len(), 6, "five newest plus the pinned one");
    assert!(safety.contains(&pinned));

    // Deleting it is refused while the recovery is unresolved; so is a kept
    // point. Deleting needs backups.configure.
    assert_eq!(
        backups.delete_point(&owner(), &pinned),
        Err(BackupError::RecoveryPinned)
    );
    let other = safety.iter().find(|id| **id != pinned).unwrap().clone();
    assert_eq!(
        backups.delete_point(&subject(VIEWER, VIEWER_DEVICE), &other),
        Err(BackupError::Forbidden)
    );
    backups
        .point_update(
            &owner(),
            &snapshot,
            &vesta_control::backups::engine::PointUpdate {
                label: None,
                kept: Some(true),
            },
            "keep-restore-point",
        )
        .unwrap();
    assert_eq!(
        backups.delete_point(&owner(), &snapshot),
        Err(BackupError::Kept)
    );
    backups.delete_point(&owner(), &other).unwrap();
    assert!(
        backups
            .history()
            .unwrap()
            .points
            .iter()
            .all(|p| p.id != other)
    );
    assert_eq!(
        backups.delete_point(&owner(), &other),
        Err(BackupError::UnknownSnapshot)
    );
    // Once resolved, the pin is gone.
    backups
        .resolve_recovery(&owner(), "interrupted-pin")
        .unwrap();
    assert!(backups.pinned_safety_snapshots().unwrap().is_empty());
    backups.delete_point(&owner(), &pinned).unwrap();
}

#[test]
fn one_snapshot_verify_and_filtered_job_pages() {
    let f = fixture();
    let (backups, _, _) = open(&f, false);
    backups.init_repository().unwrap();
    let snapshot = backup_now(&backups, "stopped");
    let id = backups
        .submit(
            &owner(),
            "stopped",
            JobKind::VerifySnapshot {
                snapshot: snapshot.clone(),
            },
            Some("verify-one-snapshot"),
        )
        .unwrap();
    let job = wait(&backups, &id);
    assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error_code);
    assert_eq!(job.kind, "verify");
    assert_eq!(job.snapshot_id.as_deref(), Some(snapshot.as_str()));

    let all = backups.jobs_page(None, false, 10, &[], &[], None).unwrap();
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].kind, "backup");
    let newest = backups.jobs_page(None, true, 1, &[], &[], None).unwrap();
    assert_eq!(newest[0].id, id);
    let next = backups
        .jobs_page(
            Some((newest[0].created_at, &newest[0].id)),
            true,
            1,
            &[],
            &[],
            None,
        )
        .unwrap();
    assert_eq!(next[0].kind, "backup");
    assert!(
        backups
            .jobs_page(None, false, 10, &["restore_in_place"], &[], None)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        backups
            .jobs_page(None, false, 10, &["verify"], &["succeeded"], Some(OWNER))
            .unwrap()
            .len(),
        1
    );
    assert!(
        backups
            .jobs_page(None, false, 10, &[], &[], Some(VIEWER))
            .unwrap()
            .is_empty()
    );
}
