//! Live Host update backend and background policy scheduler for `vesta-agent host`.
use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use vesta_control::machine::{
    HostState,
    settings::{HostUpdateChannel, HostUpdateMode},
};
use vesta_transport::host_router::{
    HostRouter,
    updates::{CandidateRelease, HostUpdateBackend},
};
use vesta_update::{CutoverRequest, UpdateOutcome, UpdateSource, load_updater_state, release};

/// Official Vesta Server release Ed25519 public key (matches `scripts/bootstrap/install.sh`).
const OFFICIAL_RELEASE_KEY: &str =
    "84e1fa3eae990d870d671c0fb585a62906f50d91e3382f3cc9f025d904c8dd8a";

#[cfg(target_os = "linux")]
const LINUX_UPDATER_SOCKET: &str = "/run/vesta-updater/updater.sock";
#[cfg(target_os = "linux")]
const LINUX_UPDATER_STATE_DIR: &str = "/var/lib/vesta-updater";

pub struct LiveHostUpdateBackend {
    data_root: PathBuf,
    host_db_path: PathBuf,
    release_key: String,
    updater_state_dir: PathBuf,
    local_source_dir: Option<PathBuf>,
}

impl LiveHostUpdateBackend {
    pub fn new(data_root: PathBuf, host_db_path: PathBuf) -> Self {
        let updater_state_dir = {
            #[cfg(target_os = "linux")]
            {
                let sys = PathBuf::from(LINUX_UPDATER_STATE_DIR);
                if sys.exists() {
                    sys
                } else {
                    data_root.join("updates").join("state")
                }
            }
            #[cfg(not(target_os = "linux"))]
            {
                data_root.join("updates").join("state")
            }
        };
        let local_source_dir = std::env::var_os("VESTA_UPDATE_LOCAL_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        Self {
            data_root,
            host_db_path,
            release_key: std::env::var("VESTA_RELEASE_KEY")
                .ok()
                .filter(|v| v.len() == 64)
                .unwrap_or_else(|| OFFICIAL_RELEASE_KEY.to_owned()),
            updater_state_dir,
            local_source_dir,
        }
    }

    fn staging_dir_for(&self, version: &str) -> PathBuf {
        self.data_root.join("updates").join("staging").join(version)
    }

    fn load_local_release(
        &self,
        local_dir: &Path,
        channel: HostUpdateChannel,
    ) -> Result<(release::Release, vesta_update::Metadata, Vec<u8>, Vec<u8>), String> {
        let source = UpdateSource {
            local: Some(local_dir.to_path_buf()),
            base_url: None,
            asset_prefix: None,
        };
        let (update_json, update_sig) = release::update_bytes(&source)?;
        let meta: vesta_update::Metadata =
            serde_json::from_slice(&update_json).map_err(|_| "update_metadata_invalid")?;
        let loaded = release::load(release::Source {
            local: Some(local_dir.to_path_buf()),
            base_url: None,
            manifest_sha256: meta.manifest_sha256.clone(),
            release_key: self.release_key.clone(),
            asset_prefix: None,
        })?;
        // Full signature, expiry, channel, and target verification via `Release::verified_update_metadata`.
        let verified_meta = loaded.verified_update_metadata(now_ms())?;
        if verified_meta.channel != channel.as_str() {
            return Err("update_channel_mismatch".into());
        }
        Ok((loaded, verified_meta, update_json, update_sig))
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

impl HostUpdateBackend for LiveHostUpdateBackend {
    fn check_latest(&self, channel: HostUpdateChannel) -> Result<Option<CandidateRelease>, String> {
        let meta = if let Some(local_dir) = &self.local_source_dir {
            let (_, meta, _, _) = self.load_local_release(local_dir, channel)?;
            if meta.version == vesta_supervisor::RELEASE_VERSION {
                return Ok(None);
            }
            meta
        } else {
            let releases = release::official::catalog()?;
            let nightly = matches!(channel, HostUpdateChannel::Nightly);
            let tag = release::official::latest(&releases, nightly)?;
            if tag == vesta_supervisor::RELEASE_VERSION {
                return Ok(None);
            }
            let loaded = release::official::load(tag, &self.release_key)?;
            loaded.verified_update_metadata(now_ms())?
        };

        let supervisor_ipc = meta
            .activation
            .as_ref()
            .map(|a| a.supervisor_ipc)
            .unwrap_or(vesta_supervisor::wire::VERSION);
        let staged_dir = self.staging_dir_for(&meta.version);
        let already_staged = staged_dir.join("manifest.json").is_file()
            && staged_dir.join("manifest.sig").is_file()
            && staged_dir.join("update.json").is_file()
            && staged_dir.join("update.sig").is_file();
        Ok(Some(CandidateRelease {
            version: meta.version,
            channel,
            sequence: meta.sequence,
            manifest_sha256: meta.manifest_sha256,
            supervisor_ipc,
            release_notes: None,
            staged_dir: already_staged.then_some(staged_dir),
        }))
    }

    fn stage_release(
        &self,
        candidate: &CandidateRelease,
        on_progress: &(dyn Fn(u64, Option<u64>) + Send + Sync),
    ) -> Result<PathBuf, String> {
        let (loaded, update_json, update_sig) = if let Some(local_dir) = &self.local_source_dir {
            let (loaded, _, u_json, u_sig) =
                self.load_local_release(local_dir, candidate.channel)?;
            (loaded, u_json, u_sig)
        } else {
            let loaded = release::official::load(&candidate.version, &self.release_key)?;
            let (u_json, u_sig) = release::update_bytes(&loaded.update_source())?;
            (loaded, u_json, u_sig)
        };

        let stage_dir = self.staging_dir_for(&candidate.version);
        fs::create_dir_all(&stage_dir).map_err(|_| "update_stage_dir_unavailable")?;
        let total: u64 = loaded.manifest.files.iter().map(|f| f.size).sum();
        let mut cumulative = 0u64;
        loaded.install(&stage_dir, &mut |_name, done, _file_total| {
            on_progress(cumulative.saturating_add(done), Some(total));
        })?;
        // Write verified signed metadata + manifest proofs so `vesta-updater` can re-verify offline.
        let (manifest_bytes, manifest_sig) = loaded.signed_manifest()?;
        fs::write(stage_dir.join("manifest.json"), manifest_bytes)
            .map_err(|_| "update_stage_proof_write_failed")?;
        fs::write(stage_dir.join("manifest.sig"), manifest_sig)
            .map_err(|_| "update_stage_proof_write_failed")?;
        fs::write(stage_dir.join("update.json"), &update_json)
            .map_err(|_| "update_stage_proof_write_failed")?;
        fs::write(stage_dir.join("update.sig"), &update_sig)
            .map_err(|_| "update_stage_proof_write_failed")?;
        cumulative = total;
        on_progress(cumulative, Some(total));
        Ok(stage_dir)
    }

    fn trigger_cutover(&self, req: CutoverRequest) -> Result<UpdateOutcome, String> {
        #[cfg(target_os = "linux")]
        {
            if Path::new(LINUX_UPDATER_SOCKET).exists() {
                return trigger_linux_socket(Path::new(LINUX_UPDATER_SOCKET), &req);
            }
        }
        trigger_file_handoff(&self.data_root, &req)
    }

    fn last_outcome(&self) -> Option<UpdateOutcome> {
        load_updater_state(&self.updater_state_dir)
            .ok()
            .flatten()
            .and_then(|s| s.last_outcome)
    }

    fn release_key(&self) -> String {
        self.release_key.clone()
    }

    fn data_root(&self) -> PathBuf {
        self.data_root.clone()
    }

    fn host_db_path(&self) -> PathBuf {
        self.host_db_path.clone()
    }
}

#[cfg(target_os = "linux")]
fn trigger_linux_socket(socket_path: &Path, req: &CutoverRequest) -> Result<UpdateOutcome, String> {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;

    let mut stream = UnixStream::connect(socket_path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::PermissionDenied {
            "updater_socket_requires_root_operator".to_owned()
        } else {
            "updater_socket_unavailable".to_owned()
        }
    })?;
    let payload = serde_json::to_vec(req).map_err(|_| "cutover_request_encode_failed")?;
    stream
        .write_all(&payload)
        .map_err(|_| "updater_socket_write_failed")?;
    let _ = stream.shutdown(std::net::Shutdown::Write);
    let mut reply = Vec::new();
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.read_to_end(&mut reply);
    parse_file_handoff_result(&reply).unwrap_or_else(|| Err("updater_socket_invalid_reply".into()))
}

fn trigger_file_handoff(data_root: &Path, req: &CutoverRequest) -> Result<UpdateOutcome, String> {
    let updates_dir = data_root.join("updates");
    fs::create_dir_all(&updates_dir).map_err(|_| "update_handoff_dir_unavailable")?;
    let result_path = updates_dir.join("apply-result.json");
    let _ = fs::remove_file(&result_path);
    let request_path = updates_dir.join("apply-request.json");
    let tmp = updates_dir.join("apply-request.json.tmp");
    let payload = serde_json::to_vec_pretty(req).map_err(|_| "cutover_request_encode_failed")?;
    fs::write(&tmp, &payload).map_err(|_| "update_handoff_write_failed")?;
    fs::rename(&tmp, &request_path).map_err(|_| "update_handoff_write_failed")?;

    // Wait briefly for `vesta-updater run` to pick up the request (on Windows it will stop us).
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while std::time::Instant::now() < deadline {
        if let Ok(bytes) = fs::read(&result_path)
            && let Some(outcome) = parse_file_handoff_result(&bytes)
        {
            return outcome;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Err("updater_not_running".into())
}

fn parse_file_handoff_result(bytes: &[u8]) -> Option<Result<UpdateOutcome, String>> {
    #[derive(serde::Deserialize)]
    #[serde(tag = "state", rename_all = "snake_case")]
    enum Failure {
        Failed { reason: String },
    }

    if let Ok(outcome) = serde_json::from_slice::<UpdateOutcome>(bytes) {
        return Some(Ok(outcome));
    }
    match serde_json::from_slice::<Failure>(bytes).ok()? {
        Failure::Failed { reason } => Some(Err(reason)),
    }
}

/// Background policy scheduler: checks for updates every 30 minutes, pre-stages silently
/// when `auto_stage` is enabled, and triggers idle-only auto-apply for zero-downtime
/// releases when `mode == Automatic`.
pub fn spawn_policy_scheduler(
    router: HostRouter,
    state: HostState,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        // Initial settle delay before first background check.
        let mut interval = tokio::time::interval(Duration::from_secs(30 * 60));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        interval.tick().await;
        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                _ = interval.tick() => {
                    let Ok(policy) = state.update_policy() else { continue };
                    if matches!(policy.mode, HostUpdateMode::Manual) && !policy.auto_stage {
                        continue;
                    }
                    let controller = router.update_controller().clone();
                    let supervisions = router.live_supervisions();
                    let state_c = state.clone();
                    let check_res = tokio::task::spawn_blocking(move || {
                        let status = controller.check(&state_c, &supervisions)?;
                        if policy.auto_stage && status.available.as_ref().is_some_and(|a| !a.staged) {
                            let _ = controller.prestage_if_available(&state_c, &supervisions);
                        }
                        Ok::<_, &'static str>(controller.status(&state_c, &supervisions))
                    })
                    .await;
                    if let Ok(Ok(status)) = check_res
                        && matches!(policy.mode, HostUpdateMode::Automatic)
                        && let Some(avail) = status.available
                        && avail.staged
                        && avail.impact.zero_downtime
                    {
                        let _ = router.update_controller().apply(
                            state.clone(),
                            router.live_supervisions(),
                            true,
                        );
                    }
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::parse_file_handoff_result;

    #[test]
    fn file_handoff_reports_updater_refusal_without_waiting_for_a_success_receipt() {
        assert_eq!(
            parse_file_handoff_result(
                br#"{"state":"failed","reason":"update_rollback_refused","updatedAtMs":1}"#
            ),
            Some(Err("update_rollback_refused".into()))
        );
        assert_eq!(parse_file_handoff_result(br#"{"state":"fail"#), None);
    }
}
