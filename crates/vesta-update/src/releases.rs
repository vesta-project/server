//! Versioned immutable payload directory layout (`releases/<version>/`).
//!
//! - Linux/Unix: atomic symlink `<install_root>/current -> releases/<version>`
//!   and `<install_root>/previous -> releases/<previous>`.
//! - Windows: atomic pointer files `<install_root>\current.json` and `previous.json`
//!   (avoids requiring Administrator or Developer Mode for NTFS symlinks).
//! - Never overwrites running binaries in place; obsolete release directories that
//!   hold a still-running Windows `vesta-supervisor.exe` are skipped gracefully by GC
//!   and cleaned up on a later startup/tick once unused.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReleasePointer {
    pub version: String,
    pub manifest_sha256: String,
    pub sequence: u64,
    pub activated_at_ms: i64,
}

#[derive(Clone, Debug)]
pub struct ReleaseLayout {
    install_root: PathBuf,
}

impl ReleaseLayout {
    pub fn new(install_root: impl Into<PathBuf>) -> Self {
        Self {
            install_root: install_root.into(),
        }
    }

    pub fn install_root(&self) -> &Path {
        &self.install_root
    }

    pub fn releases_dir(&self) -> PathBuf {
        self.install_root.join("releases")
    }

    pub fn release_dir(&self, version: &str) -> Result<PathBuf, String> {
        validate_version_segment(version)?;
        Ok(self.releases_dir().join(version))
    }

    pub fn current_pointer_file(&self) -> PathBuf {
        self.install_root.join("current.json")
    }

    pub fn previous_pointer_file(&self) -> PathBuf {
        self.install_root.join("previous.json")
    }

    #[cfg(unix)]
    pub fn current_symlink(&self) -> PathBuf {
        self.install_root.join("current")
    }

    #[cfg(unix)]
    pub fn previous_symlink(&self) -> PathBuf {
        self.install_root.join("previous")
    }

    pub fn current(&self) -> Result<Option<ReleasePointer>, String> {
        read_pointer(&self.current_pointer_file())
    }

    pub fn previous(&self) -> Result<Option<ReleasePointer>, String> {
        read_pointer(&self.previous_pointer_file())
    }

    /// Resolve the executable path inside a specific installed release version.
    pub fn executable_in(&self, version: &str, name: &str) -> Result<PathBuf, String> {
        let dir = self.release_dir(version)?;
        let candidate = dir.join(binary_filename(name));
        if candidate.is_file() {
            Ok(candidate)
        } else {
            Err(format!("release_binary_missing:{name}"))
        }
    }

    /// Resolve the active `vesta-agent` executable from `current`.
    pub fn active_agent_executable(&self) -> Result<PathBuf, String> {
        let pointer = self
            .current()?
            .ok_or_else(|| "release_current_missing".to_owned())?;
        self.executable_in(&pointer.version, "vesta-agent")
    }

    /// Install verified files from `staged_dir` (checking exact sizes and SHA-256 hashes
    /// against `manifest`) into immutable `releases/<version>/`. Never overwrites an existing
    /// release directory in place.
    pub fn install_verified_files(
        &self,
        manifest: &crate::release::Manifest,
        manifest_bytes: &[u8],
        manifest_sig: &[u8],
        staged_dir: &Path,
    ) -> Result<PathBuf, String> {
        validate_version_segment(&manifest.version)?;
        fs::create_dir_all(self.releases_dir()).map_err(|_| "release_dir_unavailable")?;
        let final_dir = self.release_dir(&manifest.version)?;
        if final_dir.exists() {
            // Re-verify existing immutable directory matches exact manifest hashes.
            verify_installed_dir(&final_dir, manifest)?;
            return Ok(final_dir);
        }

        let staging_name = format!(".{}.tmp-{}", manifest.version, std::process::id());
        let tmp_dir = self.releases_dir().join(staging_name);
        let _ = fs::remove_dir_all(&tmp_dir);
        fs::create_dir_all(&tmp_dir).map_err(|_| "release_stage_unavailable")?;

        let copy_result = (|| -> Result<(), String> {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&tmp_dir, fs::Permissions::from_mode(0o755))
                    .map_err(|_| "release_stage_permissions_failed")?;
            }
            for artifact in &manifest.files {
                validate_artifact_filename(&artifact.name)?;
                let src = locate_staged_artifact(staged_dir, &artifact.name)?;
                let dst = tmp_dir.join(&artifact.name);
                copy_and_verify(&src, &dst, artifact.size, &artifact.sha256)?;
                set_executable_permissions(&dst)?;
            }
            write_atomic(&tmp_dir.join("manifest.json"), manifest_bytes)?;
            write_atomic(&tmp_dir.join("manifest.sig"), manifest_sig)?;
            Ok(())
        })();

        if let Err(err) = copy_result {
            let _ = fs::remove_dir_all(&tmp_dir);
            return Err(err);
        }

        match vesta_state::persist_rename(&tmp_dir, &final_dir) {
            Ok(()) => Ok(final_dir),
            Err(_) if tmp_dir.exists() => {
                let _ = fs::remove_dir_all(&tmp_dir);
                if final_dir.exists() {
                    verify_installed_dir(&final_dir, manifest)?;
                    Ok(final_dir)
                } else {
                    Err("release_publish_failed".into())
                }
            }
            Err(_) => Err("release_publish_failed".into()),
        }
    }

    /// Atomically switch `current` to `next`, preserving the prior `current` in `previous`
    /// when it points to a different version.
    pub fn set_current(&self, next: &ReleasePointer) -> Result<Option<ReleasePointer>, String> {
        validate_version_segment(&next.version)?;
        let target_dir = self.release_dir(&next.version)?;
        if !target_dir.is_dir() {
            return Err("release_version_not_installed".into());
        }
        let prior = self.current()?;
        if let Some(prev) = &prior
            && prev.version != next.version
        {
            write_pointer(&self.previous_pointer_file(), prev)?;
            #[cfg(unix)]
            update_symlink(
                &self.previous_symlink(),
                Path::new("releases").join(&prev.version),
            )?;
        }
        write_pointer(&self.current_pointer_file(), next)?;
        #[cfg(unix)]
        update_symlink(
            &self.current_symlink(),
            Path::new("releases").join(&next.version),
        )?;
        Ok(prior)
    }

    /// Restore `current` back to `target` without clobbering `previous` with a broken candidate.
    pub fn restore_current(&self, target: &ReleasePointer) -> Result<(), String> {
        validate_version_segment(&target.version)?;
        if !self.release_dir(&target.version)?.is_dir() {
            return Err("release_previous_missing".into());
        }
        write_pointer(&self.current_pointer_file(), target)?;
        #[cfg(unix)]
        update_symlink(
            &self.current_symlink(),
            Path::new("releases").join(&target.version),
        )?;
        Ok(())
    }

    /// Self-replace `<install_root>/vesta-updater(.exe)` from a verified binary inside an
    /// installed release directory. Handles Windows locked running `.exe` via `.old.exe` rename.
    pub fn self_update_updater_from(&self, version: &str) -> Result<bool, String> {
        let dir = self.release_dir(version)?;
        let candidate = dir.join(binary_filename("vesta-updater"));
        if !candidate.is_file() {
            return Ok(false);
        }
        let dest = self.install_root.join(binary_filename("vesta-updater"));
        let staged = self
            .install_root
            .join(format!("{}.new", binary_filename("vesta-updater")));
        fs::copy(&candidate, &staged).map_err(|_| "updater_self_stage_failed")?;
        set_executable_permissions(&staged)?;
        if let Ok(f) = File::open(&staged) {
            let _ = f.sync_all();
        }
        #[cfg(unix)]
        {
            fs::rename(&staged, &dest).map_err(|_| {
                let _ = fs::remove_file(&staged);
                "updater_self_replace_failed".to_owned()
            })?;
        }
        #[cfg(windows)]
        {
            let backup = self.install_root.join("vesta-updater.old.exe");
            let _ = fs::remove_file(&backup);
            if dest.exists() {
                fs::rename(&dest, &backup).map_err(|_| {
                    let _ = fs::remove_file(&staged);
                    "updater_self_backup_failed".to_owned()
                })?;
            }
            if fs::rename(&staged, &dest).is_err() {
                let _ = fs::rename(&backup, &dest);
                let _ = fs::remove_file(&staged);
                return Err("updater_self_replace_failed".into());
            }
        }
        Ok(true)
    }

    /// Clean up leftover `.old.exe` from a previous Windows updater self-update.
    pub fn cleanup_old_updater(&self) {
        #[cfg(windows)]
        {
            let _ = fs::remove_file(self.install_root.join("vesta-updater.old.exe"));
        }
    }

    /// Opportunistically delete obsolete release directories (keeping `current`, `previous`,
    /// and any explicitly pinned versions such as still-running supervisors).
    /// Returns `(removed_versions, skipped_locked_versions)`.
    pub fn gc_releases(&self, keep_versions: &[String]) -> (Vec<String>, Vec<String>) {
        let mut keep: std::collections::BTreeSet<String> = keep_versions.iter().cloned().collect();
        if let Ok(Some(cur)) = self.current() {
            keep.insert(cur.version);
        }
        if let Ok(Some(prev)) = self.previous() {
            keep.insert(prev.version);
        }
        let mut removed = Vec::new();
        let mut skipped = Vec::new();
        let Ok(entries) = fs::read_dir(self.releases_dir()) else {
            return (removed, skipped);
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if name.starts_with('.') || keep.contains(&name) {
                continue;
            }
            match fs::remove_dir_all(&path) {
                Ok(()) => removed.push(name),
                Err(_) => skipped.push(name),
            }
        }
        (removed, skipped)
    }
}

pub fn binary_filename(base: &str) -> String {
    if cfg!(windows) {
        if base.ends_with(".exe") {
            base.to_owned()
        } else {
            format!("{base}.exe")
        }
    } else {
        base.strip_suffix(".exe").unwrap_or(base).to_owned()
    }
}

pub fn validate_version_segment(version: &str) -> Result<(), String> {
    if version.is_empty()
        || version.len() > 64
        || version.starts_with('.')
        || version.contains("..")
        || !version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'))
    {
        return Err("release_version_invalid".into());
    }
    Ok(())
}

fn validate_artifact_filename(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name.len() > 64
        || name.contains('/')
        || name.contains('\\')
        || name.contains("..")
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err("release_artifact_name_invalid".into());
    }
    Ok(())
}

fn locate_staged_artifact(staged_dir: &Path, name: &str) -> Result<PathBuf, String> {
    let direct = staged_dir.join(name);
    if direct.is_file() {
        return Ok(direct);
    }
    let nested = staged_dir.join("bin").join(name);
    if nested.is_file() {
        return Ok(nested);
    }
    Err(format!("staged_artifact_missing:{name}"))
}

fn copy_and_verify(
    src: &Path,
    dst: &Path,
    expected_size: u64,
    expected_sha256: &str,
) -> Result<(), String> {
    let mut reader = File::open(src).map_err(|_| "staged_artifact_unreadable")?;
    let mut writer = File::create(dst).map_err(|_| "release_artifact_create_failed")?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut written = 0u64;
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|_| "staged_artifact_unreadable")?;
        if n == 0 {
            break;
        }
        written = written
            .checked_add(n as u64)
            .ok_or("release_artifact_size_overflow")?;
        if written > expected_size {
            return Err("release_artifact_size_mismatch".into());
        }
        hasher.update(&buf[..n]);
        writer
            .write_all(&buf[..n])
            .map_err(|_| "release_artifact_write_failed")?;
    }
    if written != expected_size {
        return Err("release_artifact_size_mismatch".into());
    }
    let actual_hash = hex::encode(hasher.finalize());
    if !actual_hash.eq_ignore_ascii_case(expected_sha256) {
        return Err("release_artifact_hash_mismatch".into());
    }
    writer
        .sync_all()
        .map_err(|_| "release_artifact_sync_failed")?;
    Ok(())
}

pub(crate) fn verify_installed_dir(
    dir: &Path,
    manifest: &crate::release::Manifest,
) -> Result<(), String> {
    for artifact in &manifest.files {
        validate_artifact_filename(&artifact.name)?;
        let path = dir.join(&artifact.name);
        let mut f = File::open(&path).map_err(|_| "release_existing_corrupt")?;
        let mut hasher = Sha256::new();
        let mut buf = [0u8; 64 * 1024];
        let mut total = 0u64;
        loop {
            let n = f.read(&mut buf).map_err(|_| "release_existing_corrupt")?;
            if n == 0 {
                break;
            }
            total += n as u64;
            hasher.update(&buf[..n]);
        }
        if total != artifact.size
            || !hex::encode(hasher.finalize()).eq_ignore_ascii_case(&artifact.sha256)
        {
            return Err("release_existing_corrupt".into());
        }
    }
    Ok(())
}

fn set_executable_permissions(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))
            .map_err(|_| "release_chmod_failed")?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

fn read_pointer(path: &Path) -> Result<Option<ReleasePointer>, String> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|_| "release_pointer_invalid".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err("release_pointer_unreadable".into()),
    }
}

fn write_pointer(path: &Path, pointer: &ReleasePointer) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(pointer).map_err(|_| "release_pointer_encode_failed")?;
    write_atomic(path, &bytes)
}

pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    write_atomic_with_permissions(path, bytes, None)
}

pub(crate) fn write_atomic_with_permissions(
    path: &Path,
    bytes: &[u8],
    permissions: Option<fs::Permissions>,
) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|_| "release_write_failed")?;
    }
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    let mut file = File::create(&tmp).map_err(|_| "release_write_failed")?;
    if let Some(permissions) = permissions {
        file.set_permissions(permissions)
            .map_err(|_| "release_write_failed")?;
    }
    file.write_all(bytes).map_err(|_| "release_write_failed")?;
    file.sync_all().map_err(|_| "release_write_failed")?;
    drop(file);
    vesta_state::persist_rename(&tmp, path).map_err(|_| {
        let _ = fs::remove_file(&tmp);
        "release_write_failed".to_owned()
    })?;
    Ok(())
}

#[cfg(unix)]
fn update_symlink(link_path: &Path, target: PathBuf) -> Result<(), String> {
    let tmp = link_path.with_extension(format!("symlink.tmp.{}", std::process::id()));
    let _ = fs::remove_file(&tmp);
    std::os::unix::fs::symlink(&target, &tmp).map_err(|_| "release_symlink_failed")?;
    vesta_state::persist_rename(&tmp, link_path).map_err(|_| {
        let _ = fs::remove_file(&tmp);
        "release_symlink_failed".to_owned()
    })?;
    Ok(())
}
