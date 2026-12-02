//! Durable Host-scoped cutover, readiness trial, and automatic rollback engine.
//!
//! Used by `vesta-updater` on both Linux (`vesta-updater.socket` / systemd) and Windows
//! (`vesta-updater.exe run`). Guarantees:
//! - Re-verifies Ed25519 signature, target, anti-rollback sequence floor, and artifact SHA-256
//!   from the root/pinned key before touching any active state or stopping `vesta-agent`.
//! - Installs into immutable `releases/<ver>/` without disturbing running supervisors/games.
//! - Takes integrity-checked SQLite snapshots of `host.db` + server DBs right before cutover.
//! - Verifies candidate readiness, including reattachment to every previously live supervisor
//!   `generation_id`.
//! - Automatically restores pre-cutover DB snapshots, flips `current` back to `previous`, and
//!   restarts the prior `vesta-agent` on any trial failure—without killing running games.
use crate::{
    metadata, release,
    releases::{ReleaseLayout, ReleasePointer, write_atomic},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveSupervisorEntry {
    pub server_id: String,
    pub supervisor_pid: u32,
    pub generation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supervisor_version: Option<String>,
    #[serde(default = "default_ipc_version")]
    pub supervisor_ipc: u8,
}

fn default_ipc_version() -> u8 {
    1
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingSupervisorUpdate {
    pub server_id: String,
    pub running_version: Option<String>,
    pub target_version: String,
    pub ipc_compatible: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostUpdateImpact {
    pub zero_downtime: bool,
    pub requires_game_restart: bool,
    pub pending_supervisors: Vec<PendingSupervisorUpdate>,
    pub live_server_count: usize,
}

/// Compute Host-level impact preview for updating to `target_version` (supporting
/// `candidate_supervisor_ipc`) given currently live supervised servers.
pub fn evaluate_host_impact(
    target_version: &str,
    candidate_supervisor_ipc: u8,
    live_supervisors: &[LiveSupervisorEntry],
) -> HostUpdateImpact {
    let mut pending_supervisors = Vec::new();
    let mut requires_game_restart = false;
    for sup in live_supervisors {
        let ipc_compatible = sup.supervisor_ipc == candidate_supervisor_ipc;
        if !ipc_compatible {
            requires_game_restart = true;
        }
        if sup.supervisor_version.as_deref() != Some(target_version) {
            pending_supervisors.push(PendingSupervisorUpdate {
                server_id: sup.server_id.clone(),
                running_version: sup.supervisor_version.clone(),
                target_version: target_version.to_owned(),
                ipc_compatible,
            });
        }
    }
    HostUpdateImpact {
        zero_downtime: !requires_game_restart,
        requires_game_restart,
        pending_supervisors,
        live_server_count: live_supervisors.len(),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CutoverRequest {
    pub target_version: String,
    pub manifest_sha256: String,
    pub staged_dir: PathBuf,
    pub data_root: PathBuf,
    /// SQLite database paths to snapshot before cutover and restore on rollback (`host.db`, server DBs).
    pub db_paths: Vec<PathBuf>,
    /// Live supervised servers that the candidate `vesta-agent` MUST reattach with identical generation IDs.
    pub live_supervisors: Vec<LiveSupervisorEntry>,
    pub channel: String,
    pub release_key: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReattachedSupervisor {
    pub server_id: String,
    pub generation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supervisor_version: Option<String>,
}

/// Written atomically by candidate `vesta-agent` during `--update-trial` once it opens
/// HostState, HostIdentity, runs DB migrations, and reattaches to every live supervisor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrialReceipt {
    pub token: String,
    pub version: String,
    pub host_id: String,
    pub host_identity_ok: bool,
    #[serde(default)]
    pub serving: bool,
    pub reattached_supervisors: Vec<ReattachedSupervisor>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateOutcome {
    pub state: String, // "idle" | "completed" | "rolled_back" | "recovery_required"
    pub active_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub updated_at_ms: i64,
}

/// Root/updater-owned persistent trust floor and last outcome (never writable by unprivileged agent on Linux).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdaterState {
    pub schema: u8,
    pub release_key: String,
    pub channel: String,
    pub sequence_floor: u64,
    pub last_seen_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_outcome: Option<UpdateOutcome>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransactionJournal {
    pub stage: String, // "prepared" | "snapshotted" | "candidate_started" | "recovery_required"
    pub target_version: String,
    pub previous_version: Option<String>,
    pub snapshot_dir: PathBuf,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub snapshots: Vec<DatabaseBackup>,
    pub started_at_ms: i64,
    #[serde(default)]
    pub activation_authorized: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DatabaseBackup {
    pub snapshot: PathBuf,
    pub original: PathBuf,
}

/// OS/service-specific lifecycle hooks for `vesta-updater`.
pub trait UpdaterRuntime {
    /// Gracefully stop the currently running `vesta-agent` WITHOUT touching supervisors/games.
    fn stop_agent(&mut self) -> Result<(), String>;

    /// Select a receipt path the candidate can write without access to updater trust.
    fn trial_receipt_path(&self, state_dir: &Path) -> Result<PathBuf, String> {
        Ok(state_dir.join(format!("trial-{}.json", std::process::id())))
    }

    /// Start the active `vesta-agent` for a readiness trial, passing `trial_file` and `trial_token`
    /// so the candidate writes a `TrialReceipt` once healthy and reattached.
    fn start_candidate_agent(
        &mut self,
        agent_exe: &Path,
        trial_file: &Path,
        trial_token: &str,
        state_dir: &Path,
    ) -> Result<(), String>;

    /// Start the restored previous `vesta-agent` after a rollback (normal mode, no trial).
    fn start_restored_agent(&mut self, agent_exe: &Path) -> Result<(), String>;

    fn verify_restored_agent(
        &mut self,
        agent_exe: &Path,
        host_state: &Path,
        timeout: Duration,
    ) -> Result<(), String>;

    fn finish_trial(&mut self) -> Result<(), String> {
        Ok(())
    }

    /// Observe whether the process exited. An observation failure cannot prove liveness.
    fn candidate_exited(&mut self) -> Result<Option<i32>, String>;
}

pub fn load_updater_state(state_dir: &Path) -> Result<Option<UpdaterState>, String> {
    let path = state_dir.join("updater-state.json");
    match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|_| "updater_state_invalid".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err("updater_state_unreadable".into()),
    }
}

pub fn save_updater_state(state_dir: &Path, state: &UpdaterState) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(state).map_err(|_| "updater_state_encode_failed")?;
    let path = state_dir.join("updater-state.json");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        crate::releases::write_atomic_with_permissions(
            &path,
            &bytes,
            Some(fs::Permissions::from_mode(0o640)),
        )
    }
    #[cfg(not(unix))]
    write_atomic(&path, &bytes)
}

fn write_journal(state_dir: &Path, journal: &TransactionJournal) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(journal).map_err(|_| "updater_journal_encode_failed")?;
    write_atomic(&state_dir.join("transaction.json"), &bytes)
}

fn clear_journal(state_dir: &Path) -> Result<(), String> {
    remove_if_present(&state_dir.join("transaction.json"))
        .map_err(|_| "updater_journal_remove_failed".to_owned())?;
    #[cfg(unix)]
    fs::File::open(state_dir)
        .and_then(|parent| parent.sync_all())
        .map_err(|_| "updater_journal_clear_sync_failed")?;
    Ok(())
}

pub fn ensure_no_pending_cutover(state_dir: &Path) -> Result<(), String> {
    match fs::symlink_metadata(state_dir.join("transaction.json")) {
        Ok(_) => Err("update_recovery_required:transaction_pending".into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err("updater_journal_unreadable".into()),
    }
}

/// A candidate may open its control plane only after durable authorization.
pub fn trial_authorized(state_dir: &Path, version: &str) -> bool {
    load_updater_state(state_dir)
        .ok()
        .flatten()
        .and_then(|state| state.last_outcome)
        .is_some_and(|outcome| outcome.state == "activating" && outcome.active_version == version)
}

fn lock_cutover(state_dir: &Path) -> Result<fs::File, String> {
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(state_dir.join("transaction.lock"))
        .map_err(|_| "updater_lock_unavailable".to_owned())?;
    lock.try_lock()
        .map_err(|_| "updater_cutover_busy".to_owned())?;
    Ok(lock)
}

/// Persist a local trust decision without racing a cutover or resetting an existing pin.
pub fn provision_updater_state(state_dir: &Path, mut trust: UpdaterState) -> Result<(), String> {
    if trust.schema != 1 || trust.last_outcome.is_some() {
        return Err("updater_trust_descriptor_invalid".into());
    }
    crate::Trust::new(&trust.release_key, &trust.channel, trust.last_seen_ms)?;
    fs::create_dir_all(state_dir).map_err(|_| "updater_trust_directory_unavailable")?;
    let _lock = lock_cutover(state_dir)?;
    ensure_no_pending_cutover(state_dir)?;
    if let Some(existing) = load_updater_state(state_dir)? {
        if existing.schema != 1
            || !existing
                .release_key
                .eq_ignore_ascii_case(&trust.release_key)
            || existing.channel != trust.channel
        {
            return Err("updater_trust_conflicts_with_provisioned_state".into());
        }
        if trust.sequence_floor < existing.sequence_floor {
            return Err("updater_trust_descriptor_below_sequence_floor".into());
        }
        trust.last_seen_ms = trust.last_seen_ms.max(existing.last_seen_ms);
        trust.last_outcome = existing.last_outcome;
    }
    save_updater_state(state_dir, &trust)
}

/// Provision portable coordination from the active, independently pinned signed release.
pub fn trust_installed_bundle(
    layout: &ReleaseLayout,
    bundle_dir: PathBuf,
    public_pin: String,
    now: i64,
) -> Result<UpdaterState, String> {
    let pointer = layout.current()?.ok_or("release_current_missing")?;
    let bundle = release::load(release::Source {
        local: Some(bundle_dir),
        base_url: None,
        manifest_sha256: pointer.manifest_sha256,
        release_key: public_pin,
        asset_prefix: None,
    })?;
    let metadata = bundle.verified_update_metadata(now)?;
    if metadata.version != pointer.version || metadata.sequence != pointer.sequence {
        return Err("updater_trust_installed_release_mismatch".into());
    }
    crate::releases::verify_installed_dir(
        &layout.release_dir(&pointer.version)?,
        &bundle.manifest,
    )?;
    Ok(UpdaterState {
        schema: 1,
        release_key: bundle.release_key().to_owned(),
        channel: metadata.channel,
        sequence_floor: metadata.sequence,
        last_seen_ms: now,
        last_outcome: None,
    })
}

fn load_journal(state_dir: &Path) -> Result<(Vec<u8>, TransactionJournal), String> {
    let bytes =
        fs::read(state_dir.join("transaction.json")).map_err(|_| "updater_journal_unreadable")?;
    let journal = serde_json::from_slice(&bytes).map_err(|_| "updater_journal_invalid")?;
    Ok((bytes, journal))
}

/// Reset only the release pointer. The journal continues to block new cutovers.
pub fn restore_recovery_pointer(layout: &ReleaseLayout, state_dir: &Path) -> Result<(), String> {
    let _lock = lock_cutover(state_dir)?;
    let (_, journal) = load_journal(state_dir)?;
    if journal.activation_authorized {
        return Err("updater_activation_recovery_required".into());
    }
    let version = journal
        .previous_version
        .ok_or("update_previous_release_missing")?;
    let pointer = match layout
        .current()
        .ok()
        .flatten()
        .filter(|p| p.version == version)
    {
        Some(pointer) => pointer,
        None => layout
            .previous()?
            .filter(|p| p.version == version)
            .ok_or("updater_recovery_version_mismatch")?,
    };
    layout.executable_in(&version, "vesta-agent")?;
    layout.restore_current(&pointer)
}

/// Record an operator-confirmed restoration while retaining the recovery evidence.
pub fn confirm_recovery(
    layout: &ReleaseLayout,
    state_dir: &Path,
    restored_version: &str,
) -> Result<(), String> {
    confirm_recovered_version(layout, state_dir, restored_version, false)
}

/// Keep the selected candidate and its data after a forward recovery.
pub fn confirm_activation(
    layout: &ReleaseLayout,
    state_dir: &Path,
    version: &str,
) -> Result<(), String> {
    confirm_recovered_version(layout, state_dir, version, true)
}

fn confirm_recovered_version(
    layout: &ReleaseLayout,
    state_dir: &Path,
    restored_version: &str,
    keep_activated: bool,
) -> Result<(), String> {
    let _lock = lock_cutover(state_dir)?;
    let path = state_dir.join("transaction.json");
    let (bytes, journal) = load_journal(state_dir)?;
    let expected = if keep_activated {
        Some(journal.target_version.as_str())
    } else {
        journal.previous_version.as_deref()
    };
    if journal.activation_authorized != keep_activated
        || expected != Some(restored_version)
        || layout.current()?.as_ref().map(|p| p.version.as_str()) != Some(restored_version)
    {
        return Err("updater_recovery_version_mismatch".into());
    }
    layout.executable_in(restored_version, "vesta-agent")?;
    #[cfg(unix)]
    if fs::read_link(layout.current_symlink()).ok().as_deref()
        != Some(Path::new("releases").join(restored_version).as_path())
    {
        return Err("updater_recovery_version_mismatch".into());
    }

    let mut state = load_updater_state(state_dir)?.ok_or("updater_trust_missing")?;
    let archive = state_dir.join(format!("recovery-{}.json", journal.started_at_ms));
    match fs::hard_link(&path, &archive) {
        Ok(()) => (),
        Err(error)
            if error.kind() == std::io::ErrorKind::AlreadyExists
                && fs::read(&archive).ok().as_deref() == Some(&bytes) =>
        {
            ()
        }
        Err(_) => return Err("updater_journal_archive_failed".into()),
    }
    if keep_activated {
        let pointer = layout.current()?.ok_or("release_current_missing")?;
        state.sequence_floor = state.sequence_floor.max(pointer.sequence);
    }
    state.last_outcome = Some(UpdateOutcome {
        state: if keep_activated {
            "activation_reconciled"
        } else {
            "rolled_back"
        }
        .into(),
        active_version: restored_version.to_owned(),
        previous_version: None,
        failed_version: (!keep_activated).then_some(journal.target_version),
        reason: Some("operator_confirmed_recovery".into()),
        updated_at_ms: now_ms(),
    });
    save_updater_state(state_dir, &state)?;
    clear_journal(state_dir)
}

fn remove_if_present(path: &Path) -> std::io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

fn generate_trial_token() -> Result<String, String> {
    use ring::rand::{SecureRandom, SystemRandom};
    let mut nonce = [0u8; 32];
    SystemRandom::new()
        .fill(&mut nonce)
        .map_err(|_| "updater_trial_nonce_failed")?;
    Ok(hex::encode(nonce))
}

/// Verify a staged directory containing `update.json`, `update.sig`, `manifest.json`, `manifest.sig`,
/// and binary files against the pinned `UpdaterState` (Ed25519 + SHA-256 + anti-rollback floor).
fn verify_staged_bundle(
    req: &CutoverRequest,
    state: &UpdaterState,
    now: i64,
) -> Result<(crate::Metadata, release::Manifest, Vec<u8>, Vec<u8>), String> {
    if !req.release_key.eq_ignore_ascii_case(&state.release_key) {
        return Err("update_release_key_mismatch".into());
    }
    if req.channel != state.channel {
        return Err("update_channel_mismatch".into());
    }
    let trust = crate::Trust {
        schema: 1,
        release_key: state.release_key.clone(),
        target: crate::target()?.into(),
        channel: state.channel.clone(),
        sequence: state.sequence_floor,
        metadata_sha256: None,
        last_seen_ms: state.last_seen_ms,
    };
    let update_json = fs::read(req.staged_dir.join("update.json"))
        .map_err(|_| "staged_update_metadata_missing")?;
    let update_sig = fs::read(req.staged_dir.join("update.sig"))
        .map_err(|_| "staged_update_signature_missing")?;
    let (meta, _) = metadata::verify(&trust, &update_json, &update_sig, now)?;
    if meta.version != req.target_version
        || !meta
            .manifest_sha256
            .eq_ignore_ascii_case(&req.manifest_sha256)
    {
        return Err("staged_metadata_mismatch".into());
    }
    let manifest_bytes =
        fs::read(req.staged_dir.join("manifest.json")).map_err(|_| "staged_manifest_missing")?;
    let manifest_sig = fs::read(req.staged_dir.join("manifest.sig"))
        .map_err(|_| "staged_manifest_signature_missing")?;
    let pin = hex::decode(&meta.manifest_sha256).map_err(|_| "update_manifest_hash_invalid")?;
    let key = hex::decode(&state.release_key).map_err(|_| "update_key_invalid")?;
    let manifest = release::verify_manifest_bytes(&manifest_bytes, &manifest_sig, &pin, &key)?;
    if manifest.version != meta.version || manifest.target != meta.target {
        return Err("staged_manifest_mismatch".into());
    }
    Ok((meta, manifest, manifest_bytes, manifest_sig))
}

/// Execute one complete, verified, self-healing Host update cutover.
pub fn execute_cutover(
    layout: &ReleaseLayout,
    state_dir: &Path,
    req: &CutoverRequest,
    runtime: &mut dyn UpdaterRuntime,
    trial_timeout: Duration,
    now: i64,
) -> Result<UpdateOutcome, String> {
    // Trust must be provisioned independently, never by a cutover request.
    load_updater_state(state_dir)?.ok_or("updater_trust_missing")?;
    let _lock = lock_cutover(state_dir)?;
    let mut updater_state = load_updater_state(state_dir)?.ok_or("updater_trust_missing")?;
    if updater_state.schema != 1 {
        return Err("update_trust_invalid".into());
    }
    crate::Trust::new(
        &updater_state.release_key,
        &updater_state.channel,
        updater_state.last_seen_ms,
    )?;
    ensure_no_pending_cutover(state_dir)?;

    // 2. Re-verify Ed25519 signatures, anti-rollback sequence, and manifest BEFORE stopping agent!
    let (meta, manifest, manifest_bytes, manifest_sig) =
        verify_staged_bundle(req, &updater_state, now)?;

    layout.cleanup_old_updater();

    // 3. Install verified binaries into immutable `releases/<target_version>/`.
    layout.install_verified_files(&manifest, &manifest_bytes, &manifest_sig, &req.staged_dir)?;

    let prior_pointer = layout.current()?.ok_or("update_previous_release_missing")?;
    let previous_agent = layout.executable_in(&prior_pointer.version, "vesta-agent")?;
    let candidate_exe = layout.executable_in(&req.target_version, "vesta-agent")?;
    let snapshot_dir = state_dir.join(format!("snapshots-{}-{now}", prior_pointer.version));
    let next_pointer = ReleasePointer {
        version: req.target_version.clone(),
        manifest_sha256: meta.manifest_sha256.clone(),
        sequence: meta.sequence,
        activated_at_ms: now,
    };
    let trial_token = generate_trial_token()?;
    let trial_file = runtime.trial_receipt_path(state_dir)?;

    let mut journal = TransactionJournal {
        stage: "prepared".into(),
        target_version: req.target_version.clone(),
        previous_version: Some(prior_pointer.version.clone()),
        snapshot_dir: snapshot_dir.clone(),
        snapshots: Vec::new(),
        started_at_ms: now,
        activation_authorized: false,
    };
    write_journal(state_dir, &journal)?;

    // 4. Gracefully stop old vesta-agent (never touches supervisors/games).
    if let Err(error) = runtime.stop_agent() {
        return Err(record_recovery_required(
            state_dir,
            &mut journal,
            &mut updater_state,
            &error,
        ));
    }

    // Prepare the trial with one recovery path for every failure after stopping.
    let mut pointer_attempted = false;
    let prepared = (|| {
        snapshot_databases(&req.db_paths, &snapshot_dir, &mut journal.snapshots)?;
        journal.stage = "snapshotted".into();
        write_journal(state_dir, &journal)?;
        remove_if_present(&trial_file).map_err(|_| "updater_trial_file_unavailable")?;
        pointer_attempted = true;
        layout.set_current(&next_pointer)?;
        journal.stage = "candidate_started".into();
        write_journal(state_dir, &journal)
    })();
    if let Err(error) = prepared {
        let restored = (|| {
            if pointer_attempted {
                layout.restore_current(&prior_pointer)?;
            }
            restart_previous_agent(runtime, &previous_agent, req, trial_timeout)?;
            clear_journal(state_dir)
        })();
        return Err(match restored {
            Ok(()) => error,
            Err(recovery) => record_recovery_required(
                state_dir,
                &mut journal,
                &mut updater_state,
                &format!("update_pretrial_recovery_failed:{error}:{recovery}"),
            ),
        });
    }

    // 7. Start candidate agent and wait for verified readiness receipt.
    let trial_result = runtime
        .start_candidate_agent(&candidate_exe, &trial_file, &trial_token, state_dir)
        .and_then(|()| {
            wait_for_trial_receipt(
                &trial_file,
                &trial_token,
                &req.target_version,
                &req.live_supervisors,
                runtime,
                trial_timeout,
                false,
            )
        })
        .and_then(|_| runtime.finish_trial())
        .and_then(|()| {
            let mut activated_journal = journal.clone();
            activated_journal.activation_authorized = true;
            activated_journal.stage = "activating".into();
            write_journal(state_dir, &activated_journal)?;
            journal = activated_journal;
            let mut outcome = UpdateOutcome {
                state: "activating".into(),
                active_version: req.target_version.clone(),
                previous_version: Some(prior_pointer.version.clone()),
                failed_version: None,
                reason: None,
                updated_at_ms: now_ms(),
            };
            updater_state.sequence_floor = updater_state.sequence_floor.max(meta.sequence);
            updater_state.last_seen_ms = updater_state.last_seen_ms.max(now);
            updater_state.last_outcome = Some(outcome.clone());
            save_updater_state(state_dir, &updater_state)?;
            wait_for_trial_receipt(
                &trial_file,
                &trial_token,
                &req.target_version,
                &req.live_supervisors,
                runtime,
                trial_timeout,
                true,
            )?;
            outcome.state = "completed".into();
            outcome.updated_at_ms = now_ms();
            updater_state.last_outcome = Some(outcome.clone());
            save_updater_state(state_dir, &updater_state)?;
            Ok(outcome)
        });
    let _ = fs::remove_file(&trial_file);

    match trial_result {
        Ok(outcome) => {
            // 8a. Trial passed! Advance anti-rollback floor, record outcome, self-update updater, GC.
            if let Err(error) = clear_journal(state_dir) {
                return Err(stop_unconfirmed_activation(
                    runtime,
                    state_dir,
                    &mut journal,
                    &mut updater_state,
                    &error,
                ));
            }

            let _ = layout.self_update_updater_from(&req.target_version);
            let _ = fs::remove_dir_all(&snapshot_dir);
            let live_versions: Vec<String> = req
                .live_supervisors
                .iter()
                .filter_map(|s| s.supervisor_version.clone())
                .collect();
            let _ = layout.gc_releases(&live_versions);
            Ok(outcome)
        }
        Err(reason) if journal.activation_authorized => Err(stop_unconfirmed_activation(
            runtime,
            state_dir,
            &mut journal,
            &mut updater_state,
            &reason,
        )),
        Err(reason) => {
            // 8b. Trial failed! Automatic self-healing rollback without touching live games!
            let rollback = (|| {
                runtime
                    .stop_agent()
                    .map_err(|error| format!("update_rollback_stop_failed:{error}"))?;
                for backup in &journal.snapshots {
                    vesta_state::restore_sqlite_snapshot(&backup.snapshot, &backup.original)
                        .map_err(|_| "update_rollback_db_restore_failed".to_owned())?;
                }
                layout.restore_current(&prior_pointer)?;
                restart_previous_agent(runtime, &previous_agent, req, trial_timeout)
            })();
            if let Err(error) = rollback {
                return Err(record_recovery_required(
                    state_dir,
                    &mut journal,
                    &mut updater_state,
                    &error,
                ));
            }
            let outcome = UpdateOutcome {
                state: "rolled_back".into(),
                active_version: prior_pointer.version,
                previous_version: None,
                failed_version: Some(req.target_version.clone()),
                reason: Some(reason),
                updated_at_ms: now_ms(),
            };
            updater_state.last_seen_ms = updater_state.last_seen_ms.max(now);
            updater_state.last_outcome = Some(outcome.clone());
            if let Err(error) = save_updater_state(state_dir, &updater_state)
                .and_then(|()| clear_journal(state_dir))
            {
                return Err(record_recovery_required(
                    state_dir,
                    &mut journal,
                    &mut updater_state,
                    &error,
                ));
            }
            Ok(outcome)
        }
    }
}

fn restart_previous_agent(
    runtime: &mut dyn UpdaterRuntime,
    agent: &Path,
    request: &CutoverRequest,
    timeout: Duration,
) -> Result<(), String> {
    let host_state = request
        .db_paths
        .first()
        .and_then(|db| db.parent())
        .map(Path::to_owned)
        .unwrap_or_else(|| request.data_root.join("host"));
    let restored = runtime
        .start_restored_agent(agent)
        .and_then(|()| runtime.verify_restored_agent(agent, &host_state, timeout));
    if let Err(error) = restored {
        let stop_error = runtime.stop_agent().err();
        return Err(match stop_error {
            Some(stop) => format!("update_restored_agent_unavailable:{error}:stop_failed:{stop}"),
            None => format!("update_restored_agent_unavailable:{error}"),
        });
    }
    Ok(())
}

fn stop_unconfirmed_activation(
    runtime: &mut dyn UpdaterRuntime,
    state_dir: &Path,
    journal: &mut TransactionJournal,
    updater_state: &mut UpdaterState,
    reason: &str,
) -> String {
    let mut detail = format!("update_activation_unconfirmed:{reason}");
    if let Err(error) = runtime.stop_agent() {
        detail.push_str(&format!(":candidate_stop_failed:{error}"));
    }
    record_recovery_required(state_dir, journal, updater_state, &detail)
}

fn record_recovery_required(
    state_dir: &Path,
    journal: &mut TransactionJournal,
    updater_state: &mut UpdaterState,
    error: &str,
) -> String {
    journal.stage = "recovery_required".into();
    let updated_at_ms = now_ms();
    updater_state.last_seen_ms = updater_state.last_seen_ms.max(journal.started_at_ms);
    updater_state.last_outcome = Some(UpdateOutcome {
        state: journal.stage.clone(),
        active_version: if journal.activation_authorized {
            journal.target_version.clone()
        } else {
            String::new()
        },
        previous_version: journal.previous_version.clone(),
        failed_version: Some(journal.target_version.clone()),
        reason: Some(error.to_owned()),
        updated_at_ms,
    });
    let journal_error = write_journal(state_dir, journal).err();
    let state_error = save_updater_state(state_dir, updater_state).err();
    let mut detail = format!("update_recovery_required:{error}");
    if let Some(cause) = journal_error {
        detail.push_str(&format!(" (journal {cause})"));
    }
    if let Some(cause) = state_error {
        detail.push_str(&format!(" (updater state {cause})"));
    }
    detail
}

fn snapshot_databases(
    db_paths: &[PathBuf],
    snapshot_dir: &Path,
    out: &mut Vec<DatabaseBackup>,
) -> Result<(), String> {
    if db_paths.is_empty() {
        return Ok(());
    }
    #[cfg(unix)]
    let directory = {
        use std::os::unix::fs::DirBuilderExt;
        let mut directory = fs::DirBuilder::new();
        directory.mode(0o700);
        directory
    };
    #[cfg(not(unix))]
    let directory = fs::DirBuilder::new();
    let name = snapshot_dir
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or("update_snapshot_dir_failed")?;
    let staging = snapshot_dir.with_file_name(format!(".{name}.preparing"));
    directory
        .create(&staging)
        .map_err(|_| "update_snapshot_dir_failed")?;
    let result = (|| {
        for (idx, db) in db_paths.iter().enumerate() {
            if !db.try_exists().map_err(|_| "update_db_snapshot_failed")? {
                continue;
            }
            let name = format!("db-{idx}.sqlite");
            vesta_state::snapshot_sqlite_file(db, &staging.join(&name))
                .map_err(|_| "update_db_snapshot_failed")?;
            out.push(DatabaseBackup {
                snapshot: snapshot_dir.join(name),
                original: db.clone(),
            });
        }
        vesta_state::persist_rename(&staging, snapshot_dir)
            .map_err(|_| "update_snapshot_dir_failed")
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(staging);
        out.clear();
    }
    result.map_err(str::to_owned)
}

fn wait_for_trial_receipt(
    trial_file: &Path,
    expected_token: &str,
    expected_version: &str,
    expected_supervisors: &[LiveSupervisorEntry],
    runtime: &mut dyn UpdaterRuntime,
    timeout: Duration,
    serving: bool,
) -> Result<TrialReceipt, String> {
    let deadline = Instant::now() + timeout;
    loop {
        let receipt = read_trial_receipt(trial_file)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<TrialReceipt>(&bytes).ok())
            .filter(|receipt| receipt.serving == serving);
        if let Some(code) = runtime.candidate_exited()? {
            return Err(format!("candidate_exited_early:{code}"));
        }
        if let Some(receipt) = receipt {
            return validate_receipt(
                receipt,
                expected_token,
                expected_version,
                expected_supervisors,
            );
        }
        if Instant::now() >= deadline {
            return Err(if serving {
                "candidate_activation_timeout"
            } else {
                "candidate_readiness_timeout"
            }
            .into());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn read_trial_receipt(path: &Path) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    const MAX_TRIAL_RECEIPT_BYTES: u64 = 256 * 1024;
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(MAX_TRIAL_RECEIPT_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_TRIAL_RECEIPT_BYTES {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    Ok(bytes)
}

fn validate_receipt(
    receipt: TrialReceipt,
    expected_token: &str,
    expected_version: &str,
    expected_supervisors: &[LiveSupervisorEntry],
) -> Result<TrialReceipt, String> {
    if receipt.token != expected_token {
        return Err("candidate_trial_token_mismatch".into());
    }
    if receipt.version != expected_version {
        return Err("candidate_version_mismatch".into());
    }
    if !receipt.host_identity_ok || receipt.host_id.is_empty() {
        return Err("candidate_host_identity_failed".into());
    }
    let observed: BTreeMap<&str, &str> = receipt
        .reattached_supervisors
        .iter()
        .map(|s| (s.server_id.as_str(), s.generation_id.as_str()))
        .collect();
    let mut missing = BTreeSet::new();
    for expected in expected_supervisors {
        match observed.get(expected.server_id.as_str()) {
            Some(gen_id) if *gen_id == expected.generation_id.as_str() => {}
            _ => {
                missing.insert(expected.server_id.as_str());
            }
        }
    }
    if !missing.is_empty() {
        return Err("candidate_supervisor_reattach_failed".into());
    }
    Ok(receipt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use ring::signature::{Ed25519KeyPair, KeyPair};
    use sha2::{Digest, Sha256};
    use tempfile::TempDir;

    fn sign_ed25519(pair: &Ed25519KeyPair, bytes: &[u8]) -> Vec<u8> {
        base64::engine::general_purpose::STANDARD
            .encode(pair.sign(bytes).as_ref())
            .into_bytes()
    }

    fn build_signed_bundle(
        dir: &Path,
        pair: &Ed25519KeyPair,
        version: &str,
        sequence: u64,
        now: i64,
    ) -> String {
        fs::create_dir_all(dir).unwrap();
        let target = crate::target().unwrap();
        let bin_names = [
            crate::releases::binary_filename("vesta-setup"),
            crate::releases::binary_filename("vesta-agent"),
            crate::releases::binary_filename("vesta-supervisor"),
            crate::releases::binary_filename("vesta"),
            crate::releases::binary_filename("vesta-updater"),
        ];
        let mut files = Vec::new();
        for name in &bin_names {
            let content = format!("binary-{name}-{version}").into_bytes();
            fs::write(dir.join(name), &content).unwrap();
            files.push(release::Artifact {
                name: name.clone(),
                sha256: hex::encode(Sha256::digest(&content)),
                size: content.len() as u64,
            });
        }
        let manifest = release::Manifest {
            schema: 1,
            version: version.into(),
            target: target.into(),
            files,
        };
        let manifest_bytes = serde_json::to_vec(&manifest).unwrap();
        let manifest_hash = hex::encode(Sha256::digest(&manifest_bytes));
        let manifest_sig = sign_ed25519(pair, &manifest_bytes);
        fs::write(dir.join("manifest.json"), &manifest_bytes).unwrap();
        fs::write(dir.join("manifest.sig"), &manifest_sig).unwrap();

        let meta = crate::Metadata {
            schema: 1,
            purpose: "vesta-update-release-v1".into(),
            channel: "stable".into(),
            sequence,
            version: version.into(),
            target: target.into(),
            manifest_sha256: manifest_hash.clone(),
            issued_at_ms: now - 1000,
            expires_at_ms: now + 60_000,
            activation: Some(crate::ActivationCompatibility {
                protocol: 1,
                state_schema_min: 38,
                state_schema_max: 38,
                supervisor_ipc: 1,
            }),
        };
        let meta_bytes = serde_json::to_vec(&meta).unwrap();
        let meta_sig = sign_ed25519(pair, &meta_bytes);
        fs::write(dir.join("update.json"), &meta_bytes).unwrap();
        fs::write(dir.join("update.sig"), &meta_sig).unwrap();
        manifest_hash
    }

    struct FakeRuntime {
        mode: FakeMode,
        db_to_mutate_on_candidate: Option<PathBuf>,
        supervisors: Vec<ReattachedSupervisor>,
        stopped_count: usize,
        activation_receipt: Option<(PathBuf, PathBuf)>,
        restored_exe: Option<PathBuf>,
    }

    enum FakeMode {
        Healthy,
        ActivationFailure,
        ExitAfterServingReceipt,
        ObservationFailsAfterServingReceipt,
        RestoreUnavailable,
        RestorePartiallyStarted,
        CrashEarly,
        CrashWithMissingSnapshot(PathBuf),
        CrashWithStopFailure,
        PretrialJournalError(PathBuf),
        MissSupervisor,
    }

    impl UpdaterRuntime for FakeRuntime {
        fn stop_agent(&mut self) -> Result<(), String> {
            self.stopped_count += 1;
            if self.stopped_count == 1
                && let FakeMode::PretrialJournalError(path) = &self.mode
            {
                fs::create_dir(path).unwrap();
            }
            if self.stopped_count == 2 && matches!(self.mode, FakeMode::CrashWithStopFailure) {
                return Err("fixture_stop_failure".into());
            }
            Ok(())
        }

        fn start_candidate_agent(
            &mut self,
            agent_exe: &Path,
            trial_file: &Path,
            trial_token: &str,
            state_dir: &Path,
        ) -> Result<(), String> {
            assert!(agent_exe.is_file(), "candidate exe must exist on disk");
            assert!(!trial_authorized(
                state_dir,
                agent_exe
                    .parent()
                    .unwrap()
                    .file_name()
                    .unwrap()
                    .to_str()
                    .unwrap()
            ));
            if let Some(db_path) = &self.db_to_mutate_on_candidate {
                // Simulate candidate running a schema/data mutation before crashing!
                let conn = rusqlite::Connection::open(db_path).unwrap();
                conn.execute("INSERT INTO kv VALUES('candidate_bad','1')", [])
                    .unwrap();
            }
            match &self.mode {
                FakeMode::Healthy
                | FakeMode::ActivationFailure
                | FakeMode::ExitAfterServingReceipt
                | FakeMode::ObservationFailsAfterServingReceipt => {
                    let version = agent_exe
                        .parent()
                        .unwrap()
                        .file_name()
                        .unwrap()
                        .to_str()
                        .unwrap()
                        .to_owned();
                    let receipt = TrialReceipt {
                        token: trial_token.into(),
                        version,
                        host_id: "host-1".into(),
                        host_identity_ok: true,
                        serving: false,
                        reattached_supervisors: self.supervisors.clone(),
                    };
                    fs::write(trial_file, serde_json::to_vec(&receipt).unwrap()).unwrap();
                    self.activation_receipt = Some((state_dir.to_owned(), trial_file.to_owned()));
                }
                FakeMode::MissSupervisor => {
                    let version = agent_exe
                        .parent()
                        .unwrap()
                        .file_name()
                        .unwrap()
                        .to_str()
                        .unwrap()
                        .to_owned();
                    let receipt = TrialReceipt {
                        token: trial_token.into(),
                        version,
                        host_id: "host-1".into(),
                        host_identity_ok: true,
                        serving: false,
                        reattached_supervisors: vec![],
                    };
                    fs::write(trial_file, serde_json::to_vec(&receipt).unwrap()).unwrap();
                }
                FakeMode::CrashWithMissingSnapshot(snapshot) => fs::remove_file(snapshot).unwrap(),
                FakeMode::CrashEarly
                | FakeMode::CrashWithStopFailure
                | FakeMode::RestoreUnavailable
                | FakeMode::RestorePartiallyStarted => {}
                FakeMode::PretrialJournalError(_) => {
                    panic!("trial must not start after a journal failure")
                }
            }
            Ok(())
        }

        fn start_restored_agent(&mut self, agent_exe: &Path) -> Result<(), String> {
            self.restored_exe = Some(agent_exe.to_owned());
            if matches!(self.mode, FakeMode::RestorePartiallyStarted) {
                return Err("systemd_trial_dropin_remove_failed".into());
            }
            Ok(())
        }

        fn verify_restored_agent(
            &mut self,
            agent: &Path,
            _state: &Path,
            _timeout: Duration,
        ) -> Result<(), String> {
            assert_eq!(self.restored_exe.as_deref(), Some(agent));
            if matches!(self.mode, FakeMode::RestoreUnavailable) {
                return Err("restored_agent_probe_timeout".into());
            }
            Ok(())
        }

        fn candidate_exited(&mut self) -> Result<Option<i32>, String> {
            if let Some((state_dir, path)) = &self.activation_receipt {
                let mut receipt: TrialReceipt =
                    serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
                if trial_authorized(state_dir, &receipt.version) {
                    match self.mode {
                        FakeMode::ExitAfterServingReceipt if receipt.serving => {
                            return Ok(Some(73));
                        }
                        FakeMode::ObservationFailsAfterServingReceipt if receipt.serving => {
                            return Err("agent_wait_failed".into());
                        }
                        FakeMode::Healthy
                        | FakeMode::ExitAfterServingReceipt
                        | FakeMode::ObservationFailsAfterServingReceipt => {
                            receipt.serving = true;
                            fs::write(path, serde_json::to_vec(&receipt).unwrap()).unwrap();
                        }
                        _ => (),
                    }
                }
            }
            Ok(matches!(
                self.mode,
                FakeMode::CrashEarly
                    | FakeMode::CrashWithMissingSnapshot(_)
                    | FakeMode::CrashWithStopFailure
                    | FakeMode::RestoreUnavailable
                    | FakeMode::RestorePartiallyStarted
            )
            .then_some(42))
        }
    }

    fn seed_db(path: &Path) {
        let conn = rusqlite::Connection::open(path).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode=WAL; CREATE TABLE kv(k TEXT PRIMARY KEY, v TEXT NOT NULL); INSERT INTO kv VALUES('v1','ok');",
        )
        .unwrap();
    }

    fn read_kv(path: &Path) -> Vec<(String, String)> {
        let conn = rusqlite::Connection::open(path).unwrap();
        let mut stmt = conn.prepare("SELECT k, v FROM kv ORDER BY k").unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    #[test]
    fn portable_trust_requires_matching_signed_and_installed_release() {
        let tmp = TempDir::new().unwrap();
        let pair = Ed25519KeyPair::from_seed_unchecked(&[19; 32]).unwrap();
        let pin = hex::encode(pair.public_key().as_ref());
        let now = 1_700_000_000_000;
        let bundle = tmp.path().join("bundle");
        let hash = build_signed_bundle(&bundle, &pair, "0.5.0", 17, now);
        let manifest = fs::read(bundle.join("manifest.json")).unwrap();
        let signature = fs::read(bundle.join("manifest.sig")).unwrap();
        let layout = ReleaseLayout::new(tmp.path().join("install"));
        layout
            .install_verified_files(
                &serde_json::from_slice(&manifest).unwrap(),
                &manifest,
                &signature,
                &bundle,
            )
            .unwrap();
        layout
            .set_current(&ReleasePointer {
                version: "0.5.0".into(),
                manifest_sha256: hash,
                sequence: 17,
                activated_at_ms: now,
            })
            .unwrap();

        let trust = trust_installed_bundle(&layout, bundle.clone(), pin.clone(), now).unwrap();
        assert_eq!(trust.sequence_floor, 17);
        assert_eq!(trust.release_key, pin);
        let state_dir = tmp.path().join("state");
        provision_updater_state(&state_dir, trust.clone()).unwrap();
        assert_eq!(
            provision_updater_state(
                &state_dir,
                UpdaterState {
                    sequence_floor: 16,
                    ..trust.clone()
                }
            )
            .unwrap_err(),
            "updater_trust_descriptor_below_sequence_floor",
        );
        assert_eq!(load_updater_state(&state_dir).unwrap(), Some(trust));
        assert!(trust_installed_bundle(&layout, bundle.clone(), "55".repeat(32), now).is_err());
        fs::write(
            layout.executable_in("0.5.0", "vesta-agent").unwrap(),
            b"unverified",
        )
        .unwrap();
        assert!(trust_installed_bundle(&layout, bundle, pin, now).is_err());
    }

    #[test]
    fn happy_path_hot_swap_and_locked_old_release_gc() {
        let tmp = TempDir::new().unwrap();
        let install_root = tmp.path().join("install");
        let state_dir = tmp.path().join("updater-state");
        let data_root = tmp.path().join("data");
        fs::create_dir_all(&data_root).unwrap();

        let seed = [7u8; 32];
        let pair = Ed25519KeyPair::from_seed_unchecked(&seed).unwrap();
        let key_hex = hex::encode(pair.public_key().as_ref());
        let now = 1_700_000_000_000i64;

        let layout = ReleaseLayout::new(&install_root);
        let stage_v1 = tmp.path().join("stage-v1");
        let h1 = build_signed_bundle(&stage_v1, &pair, "0.5.0", 1, now);
        let m1_bytes = fs::read(stage_v1.join("manifest.json")).unwrap();
        let m1_sig = fs::read(stage_v1.join("manifest.sig")).unwrap();
        let m1: release::Manifest = serde_json::from_slice(&m1_bytes).unwrap();
        layout
            .install_verified_files(&m1, &m1_bytes, &m1_sig, &stage_v1)
            .unwrap();
        layout
            .set_current(&ReleasePointer {
                version: "0.5.0".into(),
                manifest_sha256: h1,
                sequence: 1,
                activated_at_ms: now,
            })
            .unwrap();

        let db_path = data_root.join("host.db");
        seed_db(&db_path);

        // Hold an open handle on v1's supervisor binary to simulate Windows locked `.exe`!
        let _locked_handle =
            fs::File::open(layout.executable_in("0.5.0", "vesta-supervisor").unwrap()).unwrap();

        let stage_v2 = tmp.path().join("stage-v2");
        let h2 = build_signed_bundle(&stage_v2, &pair, "0.5.1", 2, now + 100);
        let req = CutoverRequest {
            target_version: "0.5.1".into(),
            manifest_sha256: h2,
            staged_dir: stage_v2,
            data_root: data_root.clone(),
            db_paths: vec![db_path.clone()],
            live_supervisors: vec![LiveSupervisorEntry {
                server_id: "srv-1".into(),
                supervisor_pid: 9999,
                generation_id: "gen-abc".into(),
                supervisor_version: Some("0.5.0".into()),
                supervisor_ipc: 1,
            }],
            channel: "stable".into(),
            release_key: key_hex,
        };

        fs::create_dir_all(&state_dir).unwrap();
        save_updater_state(
            &state_dir,
            &UpdaterState {
                schema: 1,
                release_key: req.release_key.clone(),
                channel: "stable".into(),
                sequence_floor: 1,
                last_seen_ms: now,
                last_outcome: None,
            },
        )
        .unwrap();

        let mut rt = FakeRuntime {
            mode: FakeMode::Healthy,
            db_to_mutate_on_candidate: None,
            supervisors: vec![ReattachedSupervisor {
                server_id: "srv-1".into(),
                generation_id: "gen-abc".into(),
                supervisor_version: Some("0.5.0".into()),
            }],
            stopped_count: 0,
            activation_receipt: None,
            restored_exe: None,
        };

        let outcome = execute_cutover(
            &layout,
            &state_dir,
            &req,
            &mut rt,
            Duration::from_secs(2),
            now + 100,
        )
        .unwrap();
        assert_eq!(outcome.state, "completed");
        assert_eq!(outcome.active_version, "0.5.1");
        assert_eq!(outcome.previous_version.as_deref(), Some("0.5.0"));
        assert_eq!(layout.current().unwrap().unwrap().version, "0.5.1");
        assert_eq!(layout.previous().unwrap().unwrap().version, "0.5.0");
        assert!(layout.release_dir("0.5.0").unwrap().is_dir());
    }

    #[test]
    fn failed_candidate_automatically_rolls_back_and_restores_sqlite_snapshot() {
        check_candidate_rollback(None);
    }

    #[test]
    fn failed_candidate_preserves_recovery_when_stop_or_database_restore_fails() {
        check_candidate_rollback(Some("update_rollback_stop_failed"));
        check_candidate_rollback(Some("update_rollback_db_restore_failed"));
    }

    #[test]
    fn candidate_that_fails_after_authorization_preserves_current_data_and_recovery() {
        check_candidate_rollback(Some("update_activation_unconfirmed"));
    }

    #[test]
    fn serving_receipt_does_not_hide_a_candidate_exit() {
        check_candidate_rollback(Some(
            "update_activation_unconfirmed:candidate_exited_early:73",
        ));
        check_candidate_rollback(Some("update_activation_unconfirmed:agent_wait_failed"));
    }

    #[test]
    fn rollback_preserves_recovery_when_the_restored_agent_cannot_serve() {
        check_candidate_rollback(Some("update_restored_agent_unavailable"));
        check_candidate_rollback(Some(
            "update_restored_agent_unavailable:systemd_trial_dropin_remove_failed",
        ));
    }

    #[test]
    fn pretrial_journal_write_failure_restarts_previous_agent_before_returning_error() {
        check_candidate_rollback(Some("release_write_failed"));
    }

    fn check_candidate_rollback(expected_failure: Option<&str>) {
        let tmp = TempDir::new().unwrap();
        let install_root = tmp.path().join("install");
        let state_dir = tmp.path().join("updater-state");
        let data_root = tmp.path().join("data");
        fs::create_dir_all(&data_root).unwrap();

        let seed = [9u8; 32];
        let pair = Ed25519KeyPair::from_seed_unchecked(&seed).unwrap();
        let key_hex = hex::encode(pair.public_key().as_ref());
        let now = 1_700_000_000_000i64;

        let layout = ReleaseLayout::new(&install_root);
        let stage_v1 = tmp.path().join("stage-v1");
        let h1 = build_signed_bundle(&stage_v1, &pair, "0.5.0", 1, now);
        let m1_bytes = fs::read(stage_v1.join("manifest.json")).unwrap();
        let m1_sig = fs::read(stage_v1.join("manifest.sig")).unwrap();
        let m1: release::Manifest = serde_json::from_slice(&m1_bytes).unwrap();
        layout
            .install_verified_files(&m1, &m1_bytes, &m1_sig, &stage_v1)
            .unwrap();
        layout
            .set_current(&ReleasePointer {
                version: "0.5.0".into(),
                manifest_sha256: h1,
                sequence: 1,
                activated_at_ms: now,
            })
            .unwrap();

        let db_path = data_root.join("host.db");
        seed_db(&db_path);

        let stage_v2 = tmp.path().join("stage-v2");
        let h2 = build_signed_bundle(&stage_v2, &pair, "0.5.2-bad", 2, now + 100);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&db_path, fs::Permissions::from_mode(0o640)).unwrap();
        }
        let req = CutoverRequest {
            target_version: "0.5.2-bad".into(),
            manifest_sha256: h2,
            staged_dir: stage_v2,
            data_root: data_root.clone(),
            db_paths: vec![db_path.clone()],
            live_supervisors: vec![LiveSupervisorEntry {
                server_id: "srv-1".into(),
                supervisor_pid: 9999,
                generation_id: "gen-live".into(),
                supervisor_version: Some("0.5.0".into()),
                supervisor_ipc: 1,
            }],
            channel: "stable".into(),
            release_key: key_hex,
        };

        fs::create_dir_all(&state_dir).unwrap();
        save_updater_state(
            &state_dir,
            &UpdaterState {
                schema: 1,
                release_key: req.release_key.clone(),
                channel: "stable".into(),
                sequence_floor: 1,
                last_seen_ms: now,
                last_outcome: None,
            },
        )
        .unwrap();

        let mut rt = FakeRuntime {
            mode: match expected_failure {
                Some("update_activation_unconfirmed") => FakeMode::ActivationFailure,
                Some("update_activation_unconfirmed:candidate_exited_early:73") => {
                    FakeMode::ExitAfterServingReceipt
                }
                Some("update_activation_unconfirmed:agent_wait_failed") => {
                    FakeMode::ObservationFailsAfterServingReceipt
                }
                Some("update_restored_agent_unavailable") => FakeMode::RestoreUnavailable,
                Some("update_restored_agent_unavailable:systemd_trial_dropin_remove_failed") => {
                    FakeMode::RestorePartiallyStarted
                }
                Some("update_rollback_stop_failed") => FakeMode::CrashWithStopFailure,
                Some("release_write_failed") => FakeMode::PretrialJournalError(
                    state_dir.join(format!("transaction.tmp.{}", std::process::id())),
                ),
                Some(_) => FakeMode::CrashWithMissingSnapshot(
                    state_dir
                        .join(format!("snapshots-0.5.0-{}", now + 100))
                        .join("db-0.sqlite"),
                ),
                None => FakeMode::CrashEarly,
            },
            db_to_mutate_on_candidate: Some(db_path.clone()),
            supervisors: vec![ReattachedSupervisor {
                server_id: "srv-1".into(),
                generation_id: "gen-live".into(),
                supervisor_version: Some("0.5.0".into()),
            }],
            stopped_count: 0,
            activation_receipt: None,
            restored_exe: None,
        };

        let result = execute_cutover(
            &layout,
            &state_dir,
            &req,
            &mut rt,
            if expected_failure == Some("update_activation_unconfirmed") {
                Duration::from_millis(100)
            } else {
                Duration::from_secs(2)
            },
            now + 100,
        );
        if expected_failure == Some("release_write_failed") {
            assert_eq!(result.unwrap_err(), "release_write_failed");
            assert_eq!(rt.stopped_count, 1);
            assert_eq!(
                rt.restored_exe.as_deref(),
                layout.executable_in("0.5.0", "vesta-agent").ok().as_deref(),
            );
            assert_eq!(layout.current().unwrap().unwrap().version, "0.5.0");
            assert!(!state_dir.join("transaction.json").exists());
            assert_eq!(read_kv(&db_path), vec![("v1".into(), "ok".into())]);
            return;
        }
        if let Some(expected) = expected_failure {
            let reason = result.unwrap_err();
            assert!(reason.starts_with(&format!("update_recovery_required:{expected}")));
            if expected.starts_with("update_restored_agent_unavailable") {
                assert_eq!(layout.current().unwrap().unwrap().version, "0.5.0");
                assert!(rt.restored_exe.is_some());
                assert_eq!(rt.stopped_count, 3);
                let (_, journal) = load_journal(&state_dir).unwrap();
                assert!(journal.snapshots[0].snapshot.is_file());
                assert!(!journal.activation_authorized);
                assert_eq!(
                    load_updater_state(&state_dir)
                        .unwrap()
                        .unwrap()
                        .last_outcome
                        .unwrap()
                        .state,
                    "recovery_required"
                );
                return;
            }
            assert!(rt.restored_exe.is_none());
            assert_eq!(
                layout.current().unwrap().unwrap().version,
                req.target_version
            );
            let path = state_dir.join("transaction.json");
            let journal: TransactionJournal =
                serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
            assert_eq!(journal.stage, "recovery_required");
            assert!(journal.snapshot_dir.is_dir());
            if expected.starts_with("update_activation_unconfirmed") {
                assert!(journal.activation_authorized);
                assert_eq!(rt.stopped_count, 2);
                assert!(
                    read_kv(&db_path)
                        .iter()
                        .any(|(key, _)| key == "candidate_bad")
                );
                assert_eq!(
                    restore_recovery_pointer(&layout, &state_dir).unwrap_err(),
                    "updater_activation_recovery_required"
                );
                assert!(confirm_recovery(&layout, &state_dir, "0.5.0").is_err());
                confirm_activation(&layout, &state_dir, &req.target_version).unwrap();
                ensure_no_pending_cutover(&state_dir).unwrap();
                assert!(journal.snapshots[0].snapshot.is_file());
                assert_eq!(
                    load_updater_state(&state_dir)
                        .unwrap()
                        .unwrap()
                        .last_outcome
                        .unwrap()
                        .state,
                    "activation_reconciled"
                );
                return;
            }
            assert_eq!(
                load_updater_state(&state_dir)
                    .unwrap()
                    .unwrap()
                    .last_outcome
                    .unwrap()
                    .state,
                "recovery_required",
            );
            assert_eq!(
                execute_cutover(
                    &layout,
                    &state_dir,
                    &req,
                    &mut rt,
                    Duration::from_secs(1),
                    now + 101
                )
                .unwrap_err(),
                "update_recovery_required:transaction_pending",
            );
            assert_eq!(rt.stopped_count, 2);
            assert_eq!(
                confirm_recovery(&layout, &state_dir, "0.5.0").unwrap_err(),
                "updater_recovery_version_mismatch",
            );
            restore_recovery_pointer(&layout, &state_dir).unwrap();
            assert_eq!(
                ensure_no_pending_cutover(&state_dir).unwrap_err(),
                "update_recovery_required:transaction_pending"
            );
            assert_eq!(journal.snapshots[0].original, db_path);
            assert_eq!(
                confirm_recovery(&layout, &state_dir, &req.target_version).unwrap_err(),
                "updater_recovery_version_mismatch",
            );
            confirm_recovery(&layout, &state_dir, "0.5.0").unwrap();
            ensure_no_pending_cutover(&state_dir).unwrap();
            let archive = state_dir.join(format!("recovery-{}.json", journal.started_at_ms));
            assert_eq!(
                serde_json::from_slice::<TransactionJournal>(&fs::read(archive).unwrap()).unwrap(),
                journal
            );
            assert!(journal.snapshot_dir.is_dir());
            let outcome = load_updater_state(&state_dir)
                .unwrap()
                .unwrap()
                .last_outcome
                .unwrap();
            assert_eq!(
                outcome.reason.as_deref(),
                Some("operator_confirmed_recovery")
            );
            assert_eq!(outcome.active_version, "0.5.0");
            return;
        }
        let outcome = result.unwrap();
        assert_eq!(outcome.state, "rolled_back");
        assert_eq!(outcome.active_version, "0.5.0");
        assert_eq!(outcome.failed_version.as_deref(), Some("0.5.2-bad"));
        assert_eq!(outcome.reason.as_deref(), Some("candidate_exited_early:42"));
        assert_eq!(layout.current().unwrap().unwrap().version, "0.5.0");
        assert!(rt.restored_exe.is_some());

        // Candidate mutations are discarded and the previous Agent retains DB access.
        assert_eq!(read_kv(&db_path), vec![("v1".into(), "ok".into())]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&db_path).unwrap().permissions().mode() & 0o777,
                0o640
            );
        }
    }

    #[test]
    fn missing_supervisor_reattach_triggers_rollback() {
        let tmp = TempDir::new().unwrap();
        let install_root = tmp.path().join("install");
        let state_dir = tmp.path().join("updater-state");
        let data_root = tmp.path().join("data");
        fs::create_dir_all(&data_root).unwrap();

        let seed = [11u8; 32];
        let pair = Ed25519KeyPair::from_seed_unchecked(&seed).unwrap();
        let key_hex = hex::encode(pair.public_key().as_ref());
        let now = 1_700_000_000_000i64;

        let layout = ReleaseLayout::new(&install_root);
        let stage_v1 = tmp.path().join("stage-v1");
        let h1 = build_signed_bundle(&stage_v1, &pair, "0.5.0", 1, now);
        let m1_bytes = fs::read(stage_v1.join("manifest.json")).unwrap();
        let m1_sig = fs::read(stage_v1.join("manifest.sig")).unwrap();
        let m1: release::Manifest = serde_json::from_slice(&m1_bytes).unwrap();
        layout
            .install_verified_files(&m1, &m1_bytes, &m1_sig, &stage_v1)
            .unwrap();
        layout
            .set_current(&ReleasePointer {
                version: "0.5.0".into(),
                manifest_sha256: h1,
                sequence: 1,
                activated_at_ms: now,
            })
            .unwrap();

        let stage_v2 = tmp.path().join("stage-v2");
        let h2 = build_signed_bundle(&stage_v2, &pair, "0.5.1", 2, now + 100);
        let req = CutoverRequest {
            target_version: "0.5.1".into(),
            manifest_sha256: h2,
            staged_dir: stage_v2,
            data_root,
            db_paths: vec![],
            live_supervisors: vec![LiveSupervisorEntry {
                server_id: "srv-live".into(),
                supervisor_pid: 4242,
                generation_id: "gen-must-keep".into(),
                supervisor_version: Some("0.5.0".into()),
                supervisor_ipc: 1,
            }],
            channel: "stable".into(),
            release_key: key_hex,
        };

        fs::create_dir_all(&state_dir).unwrap();
        save_updater_state(
            &state_dir,
            &UpdaterState {
                schema: 1,
                release_key: req.release_key.clone(),
                channel: "stable".into(),
                sequence_floor: 1,
                last_seen_ms: now,
                last_outcome: None,
            },
        )
        .unwrap();

        let mut rt = FakeRuntime {
            mode: FakeMode::MissSupervisor,
            db_to_mutate_on_candidate: None,
            supervisors: vec![],
            stopped_count: 0,
            activation_receipt: None,
            restored_exe: None,
        };

        let outcome = execute_cutover(
            &layout,
            &state_dir,
            &req,
            &mut rt,
            Duration::from_secs(2),
            now + 100,
        )
        .unwrap();
        assert_eq!(outcome.state, "rolled_back");
        assert_eq!(
            outcome.reason.as_deref(),
            Some("candidate_supervisor_reattach_failed")
        );
        assert_eq!(layout.current().unwrap().unwrap().version, "0.5.0");
    }

    #[test]
    fn tampered_staged_bundle_refused_before_stopping_agent() {
        let tmp = TempDir::new().unwrap();
        let install_root = tmp.path().join("install");
        let state_dir = tmp.path().join("updater-state");
        let data_root = tmp.path().join("data");
        fs::create_dir_all(&data_root).unwrap();

        let seed = [13u8; 32];
        let pair = Ed25519KeyPair::from_seed_unchecked(&seed).unwrap();
        let key_hex = hex::encode(pair.public_key().as_ref());
        let now = 1_700_000_000_000i64;

        let layout = ReleaseLayout::new(&install_root);
        let stage_v2 = tmp.path().join("stage-v2");
        let h2 = build_signed_bundle(&stage_v2, &pair, "0.5.1", 2, now + 100);
        // Tamper with one staged binary after signing!
        let agent_name = crate::releases::binary_filename("vesta-agent");
        fs::write(stage_v2.join(agent_name), b"tampered-bytes").unwrap();

        let req = CutoverRequest {
            target_version: "0.5.1".into(),
            manifest_sha256: h2,
            staged_dir: stage_v2,
            data_root,
            db_paths: vec![],
            live_supervisors: vec![],
            channel: "stable".into(),
            release_key: key_hex,
        };
        fs::create_dir_all(&state_dir).unwrap();
        save_updater_state(
            &state_dir,
            &UpdaterState {
                schema: 1,
                release_key: req.release_key.clone(),
                channel: "stable".into(),
                sequence_floor: 1,
                last_seen_ms: now,
                last_outcome: None,
            },
        )
        .unwrap();

        let mut rt = FakeRuntime {
            mode: FakeMode::Healthy,
            db_to_mutate_on_candidate: None,
            supervisors: vec![],
            stopped_count: 0,
            activation_receipt: None,
            restored_exe: None,
        };
        let err = execute_cutover(
            &layout,
            &state_dir,
            &req,
            &mut rt,
            Duration::from_secs(2),
            now + 100,
        )
        .unwrap_err();
        assert!(err.contains("mismatch"), "unexpected error: {err}");
        assert_eq!(
            rt.stopped_count, 0,
            "must never stop agent on tampered bundle"
        );
    }

    #[test]
    fn request_cannot_initialize_or_replace_independent_trust() {
        let tmp = TempDir::new().unwrap();
        let state_dir = tmp.path().join("missing-state");
        let install_root = tmp.path().join("install");
        let layout = ReleaseLayout::new(&install_root);
        let req = CutoverRequest {
            target_version: "1.0.0".into(),
            manifest_sha256: "00".repeat(32),
            staged_dir: tmp.path().join("stage"),
            data_root: tmp.path().join("data"),
            db_paths: vec![],
            live_supervisors: vec![],
            channel: "stable".into(),
            release_key: "11".repeat(32),
        };
        let mut rt = FakeRuntime {
            mode: FakeMode::Healthy,
            db_to_mutate_on_candidate: None,
            supervisors: vec![],
            stopped_count: 0,
            activation_receipt: None,
            restored_exe: None,
        };
        assert_eq!(
            execute_cutover(
                &layout,
                &state_dir,
                &req,
                &mut rt,
                Duration::from_secs(1),
                1
            )
            .unwrap_err(),
            "updater_trust_missing"
        );
        assert_eq!(rt.stopped_count, 0);
        assert!(!state_dir.exists());
        assert!(!install_root.exists());
        assert!(!req.data_root.exists());

        save_updater_state(
            &state_dir,
            &UpdaterState {
                schema: 1,
                release_key: "22".repeat(32),
                channel: "stable".into(),
                sequence_floor: 7,
                last_seen_ms: 1,
                last_outcome: None,
            },
        )
        .unwrap();
        assert_eq!(
            execute_cutover(
                &layout,
                &state_dir,
                &req,
                &mut rt,
                Duration::from_secs(1),
                2
            )
            .unwrap_err(),
            "update_release_key_mismatch"
        );
        assert_eq!(
            load_updater_state(&state_dir)
                .unwrap()
                .unwrap()
                .sequence_floor,
            7
        );
        assert_eq!(rt.stopped_count, 0);
        assert!(!install_root.exists());
    }
}
