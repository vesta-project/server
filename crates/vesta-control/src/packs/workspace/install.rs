//! Whole-pack review pins source identities and file preconditions; apply hydrates
//! and verifies deferred provider bytes before staging any game-directory writes.
use super::*;
use crate::packs::payload::{Payload, Store as PayloadStore};
use crate::{
    content::{self, ContentProvider, Provider, ProviderClient},
    files::{FileBrowser, FileError, RelativePath},
};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};
#[path = "archive_policy.rs"]
pub(super) mod archive_policy;
#[path = "install_downloads.rs"]
mod downloads;
#[path = "install_bytes.rs"]
mod stored_bytes;
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PackInstallProgress {
    #[serde(default)]
    pub bytes_completed: u64,
    pub stage: String,
    pub completed: usize,
    pub total: usize,
}
struct Preparation {
    db: StateDatabase,
    job: String,
}
impl Preparation {
    fn report(&self, stage: &str, completed: usize, total: usize) -> Result<()> {
        self.report_bytes(stage, completed, total, 0)
    }
    fn report_bytes(
        &self,
        stage: &str,
        completed: usize,
        total: usize,
        bytes_completed: u64,
    ) -> Result<()> {
        let body = serde_json::to_string(&PackInstallProgress {
            bytes_completed,
            stage: stage.into(),
            completed,
            total,
        })
        .map_err(|_| invalid())?;
        self.db.write(|c| {
            c.execute(
                "INSERT OR REPLACE INTO pack_install_progress VALUES(?,?,?,?)",
                params![
                    self.db.server_id(),
                    self.job,
                    body,
                    self.db.clock().millis() + 3_600_000
                ],
            )
            .map(|_| ())
            .map_err(Into::into)
        })?;
        Ok(())
    }
}
struct TransferProgress<'a, W> {
    writer: W,
    progress: &'a Preparation,
    file: usize,
    total: usize,
    bytes: u64,
    reported: u64,
}
impl<W: std::io::Write> std::io::Write for TransferProgress<'_, W> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let count = self.writer.write(data)?;
        self.bytes += count as u64;
        if self.bytes - self.reported >= 1024 * 1024 {
            self.progress
                .report_bytes("download_verify", self.file, self.total, self.bytes)
                .map_err(|_| std::io::Error::other("progress unavailable"))?;
            self.reported = self.bytes;
        }
        Ok(count)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.writer.flush()
    }
}
// Serialize progress publication, while transfers and hashing run concurrently.
struct BatchTransfer<'a, W> {
    writer: W,
    progress: &'a Preparation,
    counters: &'a std::sync::Mutex<(u64, usize)>,
    total: usize,
    unreported: u64,
}
impl<W: std::io::Write> BatchTransfer<'_, W> {
    fn report(&mut self, complete: bool) -> std::io::Result<()> {
        let mut counters = self
            .counters
            .lock()
            .map_err(|_| std::io::Error::other("progress unavailable"))?;
        counters.0 += self.unreported;
        self.unreported = 0;
        if complete {
            counters.1 += 1;
        }
        self.progress
            .report_bytes("download_verify", counters.1, self.total, counters.0)
            .map_err(|_| std::io::Error::other("progress unavailable"))
    }
}
impl<W: std::io::Write> std::io::Write for BatchTransfer<'_, W> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let count = self.writer.write(data)?;
        self.unreported += count as u64;
        if self.unreported >= 1024 * 1024 {
            self.report(false)?;
        }
        Ok(count)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.writer.flush()
    }
}
impl Drop for Preparation {
    fn drop(&mut self) {
        let _ = self.db.write(|c| {
            c.execute(
                "DELETE FROM pack_install_progress WHERE server_id=? AND job=?",
                params![self.db.server_id(), self.job],
            )
            .map(|_| ())
            .map_err(Into::into)
        });
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case", deny_unknown_fields)]
pub enum InstallSource {
    Provider {
        provider: String,
        project_id: String,
        version_id: String,
    },
    UploadedArchive {
        upload_id: String,
    },
    Draft {
        revision: String,
    },
    Published {
        revision: String,
    },
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PackInstallRequest {
    #[serde(default)]
    pub analyze: bool,
    pub source: InstallSource,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InstallFile {
    pub path: String,
    pub sha256: String,
    pub expected_sha256: Option<String>,
    pub conflict: Option<String>,
    #[serde(default)]
    pub operation: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SoftwareSwitchTarget {
    pub software: String,
    pub minecraft_version: String,
    pub loader_version: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SoftwareSwitch {
    pub from: SoftwareSwitchTarget,
    pub to: SoftwareSwitchTarget,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InstallWarning {
    pub code: String,
    pub rule: String,
    pub item: String,
    pub detail: String,
}
fn warnings_require_acknowledgement(warnings: &[InstallWarning]) -> bool {
    warnings.iter().any(|warning| {
        !(matches!(
            warning.code.as_str(),
            "pack_size_warning"
                | "version_from_pack_manifest"
                | "curseforge_server_pack"
                | "server_pack_managed_file_skipped"
                | "missing_required_dependency"
        ) || (warning.code == "archive_limit_warning" && warning.rule.starts_with("legacy_")))
    })
}
fn read_install_warnings<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Vec<InstallWarning>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Wire {
        Structured(InstallWarning),
        Legacy(String),
    }
    Ok(Vec::<Wire>::deserialize(deserializer)?
        .into_iter()
        .map(|warning| match warning {
            Wire::Structured(value) => value,
            Wire::Legacy(value) => value.into(),
        })
        .collect())
}
impl From<String> for InstallWarning {
    fn from(detail: String) -> Self {
        let (code, item) = detail.split_once(':').unwrap_or((&detail, "pack"));
        Self {
            code: code.into(),
            rule: code.into(),
            item: item.into(),
            detail,
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PackInstallPlan {
    #[serde(default)]
    pub deferred: bool,
    #[serde(default)]
    pub software_switch: Option<SoftwareSwitch>,
    pub plan_id: String,
    pub confirmation_token: String,
    pub expires_at_ms: i64,
    pub minecraft_version: String,
    pub software: String,
    pub loader_version: Option<String>,
    pub software_switch_required: bool,
    pub valid: bool,
    pub files: Vec<InstallFile>,
    pub skipped: Vec<String>,
    #[serde(deserialize_with = "read_install_warnings")]
    pub warnings: Vec<InstallWarning>,
    pub backup_recommended: bool,
    #[serde(default)]
    pub removed: Vec<(String, String)>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstallChoice {
    pub path: String,
    pub choice: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PackInstallApply {
    #[serde(default)]
    pub acknowledge_warnings: bool,
    #[serde(default)]
    pub acknowledge_software_switch: bool,
    pub plan_id: String,
    pub confirmation_token: String,
    /// Exactly one replace/keep choice per conflicting destination.
    pub choices: Vec<InstallChoice>,
    /// Deprecated compatibility input; apply always links the server and never publishes clients.
    #[serde(default)]
    pub set_as_modpack: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PackInstallOutcome {
    #[serde(default)]
    pub decisions: Vec<String>,
    #[serde(default)]
    pub software_job_id: Option<String>,
    pub state: String,
    pub pending_ids: Vec<String>,
}
#[derive(Clone, Serialize, Deserialize)]
struct ArtifactPin {
    reference: ContentProvider,
    sha512: Option<String>,
    filename: String,
    expected_hash: String,
}
impl ArtifactPin {
    fn check(&self, reference: &ContentProvider, source: &content::ResolvedSource) -> Result<()> {
        if source.provider != platform(&reference.provider)? {
            return Err(ReleaseError::Conflict);
        }
        if self.reference.provider != reference.provider
            || self.reference.project_id != reference.project_id
            || self.reference.version_id != reference.version_id
        {
            return Err(ReleaseError::Conflict);
        }
        if source.filename != self.filename
            || format!("{:?}", source.expected_hash) != self.expected_hash
        {
            return Err(ReleaseError::provider_file(
                content::ContentError::HashMismatch,
                &reference.provider,
                &reference.project_id,
                &reference.version_id,
                "artifact_binding",
                Some(&self.filename),
            ));
        }
        Ok(())
    }
}
fn provider_datapack_destination(entry: &PackEntry, source: &content::ResolvedSource) -> String {
    // Manifest validation and exact artifact selection precede this projection.
    // Keep the imported basename, especially .disabled, when relocating to the world.
    let filename = if entry.artifact_sha512.is_some() {
        entry.path.rsplit('/').next().unwrap_or(&source.filename)
    } else {
        &source.filename
    };
    format!("datapacks/{filename}")
}
#[derive(Serialize, Deserialize)]
struct Stored {
    #[serde(default)]
    artifact_pins: Vec<Option<ArtifactPin>>,
    #[serde(default)]
    deferred_archive: bool,
    #[serde(default)]
    automatic: bool,
    #[serde(default)]
    bases: BTreeMap<String, Payload>,
    #[serde(default)]
    rotations: Vec<(String, String, String)>,
    #[serde(default)]
    client_prepared: bool,
    #[serde(default)]
    applied_key: Option<String>,
    #[serde(default)]
    deferred_hashes: BTreeMap<String, String>,
    #[serde(default)]
    client_blobs: BTreeMap<String, Payload>,
    #[serde(default, with = "stored_bytes::optional")]
    client_archive: Option<Vec<u8>>,
    #[serde(default)]
    expected_publication: Option<String>,
    #[serde(default)]
    expected_link: Option<ServerModpackLink>,
    manifest: PackManifest,
    source: InstallSource,
    draft_revision: String,
    published_revision: String,
    plan: PackInstallPlan,
    #[serde(with = "stored_bytes")]
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    bytes: Vec<Vec<u8>>,
    #[serde(default)]
    payloads: Vec<Payload>,
    providers: Vec<Option<ContentProvider>>,
}
fn platform(p: &str) -> Result<Provider> {
    match p {
        "modrinth" => Ok(Provider::Modrinth),
        "curseforge" => Ok(Provider::Curseforge),
        _ => Err(invalid()),
    }
}
fn file_error(error: FileError) -> ReleaseError {
    match error {
        FileError::Conflict(_) | FileError::NotFound => ReleaseError::Conflict,
        other => super::super::PackError::from(other).into(),
    }
}
type Selected = BTreeMap<String, (Payload, Option<ContentProvider>)>;
fn insert_selected(
    selected: &mut Selected,
    used: &mut u64,
    path: String,
    bytes: Payload,
    provider: Option<ContentProvider>,
) -> Result<()> {
    let old = selected.get(&path).map_or(0, |(bytes, _)| bytes.size);
    let total = used
        .checked_sub(old)
        .and_then(|n| n.checked_add(bytes.size))
        .ok_or(super::super::PackError::TooLarge)?;
    selected.insert(path, (bytes, provider));
    *used = total;
    Ok(())
}
/// Executable destinations and protected server control files remain hard safety rules.
pub(crate) fn validate_game_path(path: &str) -> Result<()> {
    vesta_protocol::pack::catalogue::RelativePath::parse(path).map_err(|_| {
        ReleaseError::Refusal {
            code: "pack_path_invalid",
            rule: "safe_relative_path",
            item: path.into(),
        }
    })?;
    let lower = path.to_ascii_lowercase();
    if crate::files::protected_minecraft_file(&lower)
        || lower == "eula.txt"
        || lower
            .split('/')
            .any(|part| matches!(part, ".vesta" | "wrapper-config.toml" | "vesta-wrapper"))
    {
        return Err(ReleaseError::Refusal {
            code: "pack_path_protected",
            rule: "protected_server_control_file",
            item: path.into(),
        });
    }
    let executable = [".jar", ".exe", ".dll", ".bat", ".cmd", ".ps1", ".sh"]
        .iter()
        .any(|suffix| lower.ends_with(suffix));
    if executable
        && !["mods/", "plugins/", "scripts/", "kubejs/"]
            .iter()
            .any(|prefix| lower.starts_with(prefix))
    {
        return Err(ReleaseError::Refusal {
            code: "pack_path_invalid",
            rule: "executable_directory",
            item: path.into(),
        });
    }
    Ok(())
}
fn expected_install_directory(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    [
        "mods/",
        "config/",
        "defaultconfigs/",
        "kubejs/",
        "scripts/",
        "resources/",
    ]
    .iter()
    .any(|p| lower.starts_with(p))
        || lower.contains("/datapacks/")
}
pub(crate) fn validate_install_path(path: &str) -> Result<()> {
    validate_game_path(path)
}

impl PackWorkspace {
    pub fn install_finish(&self, s: &Subject, id: &str) -> Result<()> {
        Ok(self.db.write_with(|t| {
            let c = t.connection();
            self.install_authority(c, s)?;
            c.execute(
                "DELETE FROM pack_install_plans WHERE id=? AND principal=? AND device=?",
                params![id, s.principal.as_str(), s.device.as_str()],
            )?;
            Ok(())
        })?)
    }

    pub(super) fn install_authority(&self, c: &Connection, s: &Subject) -> Result<()> {
        let p = identity::policy_in(c, self.db.server_id(), self.db.clock().millis(), Some(s))?;
        if !p.holds_builtin(identity::BuiltinRole::Owner)
            && !p.holds_builtin(identity::BuiltinRole::Administrator)
        {
            return Err(crate::ControlError::forbidden(identity::DenyReason::AdminReserved).into());
        }
        self.authorize_in(c, s, Capability::ContentInstall)
    }
    /// Host/transport admission before consuming an uploaded archive for a plan.
    pub fn require_install_authority(&self, s: &Subject) -> Result<()> {
        self.db
            .read_with(|t| self.install_authority(t.connection(), s))
            .map_err(Into::into)
    }
    /// The default provider review reads only runtime identity, never server payloads.
    // Keep the established public/detailed review API aligned; each input is
    // an independently checked authority, runtime, filesystem or provider service.
    #[allow(clippy::too_many_arguments)]
    pub fn install_plan(
        &self,
        s: &Subject,
        mc: &str,
        software: Option<&str>,
        request: &PackInstallRequest,
        files: &FileBrowser,
        releases: &super::super::PackReleases,
        providers: &content::UreqProviderClient,
    ) -> Result<PackInstallPlan> {
        if request.analyze {
            return self
                .install_plan_detailed(s, mc, software, request, files, releases, providers);
        }
        let InstallSource::Provider {
            provider,
            project_id,
            version_id,
        } = &request.source
        else {
            return self
                .install_plan_detailed(s, mc, software, request, files, releases, providers);
        };
        let platform = platform(provider)?;
        let providers = providers.with_deadline(Instant::now() + Duration::from_secs(30))?;
        let providers = &providers;
        self.db
            .read_with(|t| self.install_authority(t.connection(), s))?;
        let link = self.server_link(s)?;
        if link.as_ref().is_some_and(|l| l.pending.is_some()) {
            return Err(ReleaseError::Conflict);
        }
        let document = providers
            .pack_document(platform, project_id, Some(version_id), false)
            .map_err(|e| {
                ReleaseError::provider_file(e, provider, project_id, version_id, "metadata", None)
            })?;
        let source = providers
            .resolve(platform, project_id, version_id)
            .map_err(|e| {
                ReleaseError::provider_file(e, provider, project_id, version_id, "metadata", None)
            })?;
        let remote = content::RemoteZip::open(&source).map_err(|e| {
            ReleaseError::provider_file(
                e,
                provider,
                project_id,
                version_id,
                "manifest_range",
                Some(&source.filename),
            )
        })?;
        let manifest = if provider == "curseforge" {
            super::import::parse_curseforge_runtime_reader(remote)?
        } else {
            super::import::parse_modrinth_runtime_reader(remote)?
        };
        let current = self.db.read_with(|t| {
            crate::software::SoftwareHandle::pack_install_target_in(t.connection())
        })?;
        let family = current
            .as_ref()
            .and_then(|c| c.software)
            .and_then(|f| serde_json::to_value(f).ok())
            .and_then(|v| v.as_str().map(str::to_owned));
        let from = SoftwareSwitchTarget {
            software: family.as_deref().or(software).unwrap_or("unknown").into(),
            minecraft_version: current
                .as_ref()
                .and_then(|c| c.version.as_deref())
                .unwrap_or(mc)
                .into(),
            loader_version: current.as_ref().and_then(|c| c.loader_version.clone()),
        };
        // A loader-less pack runs on Vanilla, exactly as the detailed plan says.
        let to = SoftwareSwitchTarget {
            software: if manifest.loader == ClientLoader::None {
                "vanilla"
            } else {
                manifest.loader.id()
            }
            .into(),
            minecraft_version: manifest.minecraft_version.clone(),
            loader_version: manifest.loader_version.clone(),
        };
        let changed = from.software != to.software
            || from.minecraft_version != to.minecraft_version
            || from.loader_version != to.loader_version;
        let mut size = document["fileLength"].as_u64().unwrap_or_else(|| {
            document["files"]
                .as_array()
                .map(|files| files.iter().filter_map(|file| file["size"].as_u64()).sum())
                .unwrap_or(0)
        });
        if let Some(id) = document["serverPackFileId"].as_u64().filter(|id| *id > 0) {
            let server = providers.pack_document(
                Provider::Curseforge,
                project_id,
                Some(&id.to_string()),
                false,
            )?;
            size = server["fileLength"].as_u64().unwrap_or(size);
        }
        let mut plan = PackInstallPlan {
            deferred: true,
            software_switch: changed.then_some(SoftwareSwitch {
                from,
                to: to.clone(),
            }),
            plan_id: uuid::Uuid::new_v4().to_string(),
            confirmation_token: uuid::Uuid::new_v4().to_string(),
            expires_at_ms: self.db.clock().millis() + 900_000,
            minecraft_version: to.minecraft_version,
            software: to.software,
            loader_version: to.loader_version,
            software_switch_required: changed,
            valid: true,
            files: Vec::new(),
            skipped: Vec::new(),
            warnings: vec![format!("pack_size_warning:{size}").into()],
            backup_recommended: true,
            removed: Vec::new(),
        };
        if changed {
            plan.warnings
                .push("software_legacy_checksum_review".to_string().into());
        }
        let view = self.view(s, mc, releases)?;
        let mut stored = Stored {
            artifact_pins: Vec::new(),
            deferred_archive: true,
            automatic: true,
            bases: BTreeMap::new(),
            rotations: Vec::new(),
            client_prepared: false,
            applied_key: None,
            deferred_hashes: BTreeMap::new(),
            client_blobs: BTreeMap::new(),
            client_archive: None,
            expected_publication: None,
            expected_link: link,
            manifest,
            source: request.source.clone(),
            draft_revision: view.draft.revision,
            published_revision: view.published_revision,
            plan: plan.clone(),
            bytes: Vec::new(),
            payloads: Vec::new(),
            providers: Vec::new(),
        };
        stored.plan.confirmation_token.clear();
        let body = serde_json::to_string(&stored).map_err(|_| invalid())?;
        self.db.write_with(|t| {
            self.install_authority(t.connection(), s)?;
            t.connection().execute(
                "DELETE FROM pack_install_plans WHERE expires<?",
                [self.db.clock().millis()],
            )?;
            if t.connection()
                .query_row("SELECT count(*) FROM pack_install_plans", [], |r| {
                    r.get::<_, i64>(0)
                })?
                >= 64
            {
                return Err(super::super::PackError::TooLarge.into());
            }
            t.connection().execute(
                "INSERT INTO pack_install_plans VALUES(?,?,?,?,?,?)",
                params![
                    plan.plan_id,
                    s.principal.as_str(),
                    s.device.as_str(),
                    plan.expires_at_ms,
                    digest(plan.confirmation_token.as_bytes()),
                    body
                ],
            )?;
            Ok(())
        })?;
        Ok(plan)
    }
    #[allow(clippy::too_many_arguments)]
    fn install_plan_detailed(
        &self,
        s: &Subject,
        mc: &str,
        software: Option<&str>,
        request: &PackInstallRequest,
        files: &FileBrowser,
        releases: &super::super::PackReleases,
        providers: &content::UreqProviderClient,
    ) -> Result<PackInstallPlan> {
        #[cfg(test)]
        let timing = {
            let started = Instant::now();
            move |stage: &str| {
                eprintln!("pack_plan {stage}: {:.3}s", started.elapsed().as_secs_f64())
            }
        };
        self.db
            .read_with(|t| self.install_authority(t.connection(), s))?;
        let progress = Preparation {
            db: self.db.clone(),
            job: uuid::Uuid::new_v4().to_string(),
        };
        progress.report("archive", 0, 0)?;
        let payload_store = PayloadStore::open(&self.db).map_err(super::super::PackError::from)?;
        let _ = payload_store.collect();
        let _cleanup = payload_store.cleanup();
        let _payload_lease = payload_store
            .lease()
            .map_err(super::super::PackError::from)?;
        if self
            .server_link(s)?
            .is_some_and(|link| link.pending.is_some())
        {
            return Err(ReleaseError::Conflict);
        }
        let deadline = Instant::now() + Duration::from_secs(3600);
        let bounded_providers = providers
            .with_deadline(deadline)
            .map_err(ReleaseError::from)?;
        let providers = &bounded_providers;
        let http = content::UreqDownloadHttp::for_job();
        let archive_warnings = std::cell::RefCell::new(Vec::new());
        let parse = |b: &Payload, item: &str| {
            progress.report("extract_hash", 0, 0)?;
            archive_warnings
                .borrow_mut()
                .extend(archive_policy::inspect(
                    payload_store
                        .verify(b)
                        .map_err(super::super::PackError::from)?,
                    b.size,
                    item,
                )?);
            super::import::parse_spooled(b, &payload_store, providers, |h| {
                Ok(providers.identify_sha512(h).ok().flatten())
            })
        };
        let transferred = std::cell::Cell::new(0u64);
        let download_archive = |p: &str, project: &str, version: &str| -> Result<_> {
            self.check_cancelled()?;
            let source = providers
                .resolve_with_deadline(platform(p)?, project, version, deadline)
                .map_err(|e| {
                    ReleaseError::provider_file(e, p, project, version, "metadata", None)
                })?;
            let mut stage = payload_store
                .stage()
                .map_err(super::super::PackError::from)?;
            {
                let mut transfer = TransferProgress {
                    writer: &mut stage,
                    progress: &progress,
                    file: 0,
                    total: 0,
                    bytes: transferred.get(),
                    reported: transferred.get(),
                };
                content::fetch_verified_source_into(&source, &http, deadline, &mut transfer)
                    .map_err(|e| {
                        ReleaseError::provider_file(
                            e,
                            p,
                            project,
                            version,
                            "download",
                            Some(&source.filename),
                        )
                        .with_download_url(&source.download_url)
                    })?;
                transferred.set(transfer.bytes);
                progress.report_bytes("download_verify", 0, 0, transfer.bytes)?;
            } // End the writer borrow before finalising the verified stage.
            let bytes = stage.finish().map_err(super::super::PackError::from)?;
            Ok((bytes, content::sanitized_download_url(&source.download_url)))
        };
        let provider_archive = |p: &str, project: &str, version: &str| -> Result<_> {
            let (bytes, item) = download_archive(p, project, version)?;
            if p != "curseforge" {
                return parse(&bytes, &item);
            }
            let document = providers
                .pack_document(Provider::Curseforge, project, Some(version), false)
                .map_err(|e| {
                    ReleaseError::provider_file(e, p, project, version, "metadata", None)
                })?;
            // Dedicated packs may repeat managed files in the client overrides.
            // Select server parsing policy before validating either archive.
            let (client, client_blobs) = if document["serverPackFileId"]
                .as_u64()
                .is_some_and(|id| id > 0)
            {
                (
                    super::import::parse_curseforge_runtime(&bytes, &payload_store)?,
                    Vec::new(),
                )
            } else {
                parse(&bytes, &item)?
            };
            #[cfg(test)]
            timing("client_archive");
            let tags = document["gameVersions"].as_array();
            let has_game = tags.is_some_and(|tags| {
                tags.iter()
                    .any(|tag| tag.as_str() == Some(&client.minecraft_version))
            });
            let has_loader = tags.is_some_and(|tags| {
                tags.iter().any(|tag| {
                    tag.as_str()
                        .is_some_and(|tag| tag.eq_ignore_ascii_case(client.loader.id()))
                })
            });
            if !has_game || !has_loader {
                archive_warnings.borrow_mut().push(InstallWarning {
                    code: "version_from_pack_manifest".into(),
                    rule: "pack_manifest_runtime".into(),
                    item: version.into(),
                    detail: "Version from pack manifest".into(),
                });
            }
            let Some(server_id) = document["serverPackFileId"].as_u64().filter(|id| *id > 0) else {
                return Ok((client, client_blobs));
            };
            let server_id = server_id.to_string();
            if server_id == version {
                return Err(invalid());
            }
            let server_document = providers
                .pack_document(Provider::Curseforge, project, Some(&server_id), false)
                .map_err(|e| {
                    ReleaseError::provider_file(e, p, project, &server_id, "metadata", None)
                })?;
            if server_document["isServerPack"] != true {
                return Err(invalid());
            }
            let (server_bytes, server_item) = download_archive(p, project, &server_id)?;
            #[cfg(test)]
            timing("server_archive_download");
            archive_warnings
                .borrow_mut()
                .extend(archive_policy::inspect(
                    payload_store
                        .verify(&server_bytes)
                        .map_err(super::super::PackError::from)?,
                    server_bytes.size,
                    &server_item,
                )?);
            let (mut server, blobs, skipped) = super::import::parse_server_spooled(
                &server_bytes,
                &payload_store,
                providers,
                &|index, total, bytes| progress.report_bytes("extract_hash", index, total, bytes),
            )?;
            for path in skipped {
                archive_warnings.borrow_mut().push(InstallWarning { code: "server_pack_managed_file_skipped".into(),
                    rule: "managed_server_configuration_or_runtime".into(), item: path,
                    detail: "Kept server-managed configuration and software; configure these through server settings".into() });
            }
            // Ready server folders have no manifest. The client archive remains the
            // authority for runtime and the catalogue keeps the original client ID.
            server.name = client.name;
            server.display_version = client.display_version;
            server.minecraft_version = client.minecraft_version;
            server.loader = client.loader;
            server.loader_version = client.loader_version;
            archive_warnings.borrow_mut().push(InstallWarning { code: "curseforge_server_pack".into(),
                rule: "provider_server_pack".into(), item: server_id, detail: "Using the provider's server pack; client installs retain the client pack reference".into() });
            Ok((server, blobs))
        };
        let mut linked_source = request.source.clone();
        let (mut manifest, blobs) = match &request.source {
            InstallSource::Provider {
                provider,
                project_id,
                version_id,
            } => provider_archive(provider, project_id, version_id)?,
            InstallSource::UploadedArchive { upload_id } => parse(
                &self.archive_payload(s, upload_id, &payload_store)?,
                "imported archive",
            )?,
            InstallSource::Draft { revision } => {
                let d = self.read(s, mc)?;
                if d.revision != *revision {
                    return Err(ReleaseError::Conflict);
                };
                let retained: Option<String> = self.db.read(|c| c.query_row(
                    "SELECT warnings_json FROM pack_import_warnings WHERE server_id=? AND revision=?",
                    params![self.db.server_id(), revision], |r| r.get(0)).optional().map_err(Into::into))?;
                if let Some(retained) = retained {
                    archive_warnings.borrow_mut().extend(
                        serde_json::from_str::<Vec<InstallWarning>>(&retained)
                            .map_err(|_| invalid())?,
                    );
                }
                (d.manifest, Vec::new())
            }
            InstallSource::Published { revision: r } => {
                let current = releases.current()?.ok_or(ReleaseError::Conflict)?;
                if current.revision() != revision(r)? {
                    return Err(ReleaseError::Conflict);
                }
                if let Some(p) = self.view(s, mc, releases)?.provider_pack {
                    linked_source = InstallSource::Provider {
                        provider: p.provider.clone(),
                        project_id: p.project_id.clone(),
                        version_id: p.version_id.clone(),
                    };
                    provider_archive(&p.provider, &p.project_id, &p.version_id)?
                } else if let Some((rev, m)) = self.published(s)? {
                    if rev != current.revision() {
                        return Err(ReleaseError::Conflict);
                    };
                    (m, Vec::new())
                } else {
                    let a = releases
                        .artifacts()
                        .load(current.artifact(), super::super::MAX_ARTIFACT_BYTES)?;
                    parse(
                        &payload_store
                            .put(&mut std::io::Cursor::new(a.bytes()))
                            .map_err(super::super::PackError::from)?,
                        "published archive",
                    )?
                }
            }
        };
        if manifest.minecraft_version.is_empty() {
            manifest.minecraft_version = mc.into();
        }
        validate_manifest(&manifest)?;
        #[cfg(test)]
        timing("parsed");
        let blob_map: BTreeMap<String, Payload> =
            blobs.into_iter().map(|b| (b.sha256.clone(), b)).collect();
        let mut selected: Selected = BTreeMap::new();
        let mut selected_bytes = 0;
        let mut skipped = Vec::new();
        let mut warnings = Vec::new();
        let curseforge: Vec<_> = manifest
            .entries
            .iter()
            .filter_map(|entry| match &entry.source {
                EntrySource::Provider {
                    provider,
                    project_id,
                    version_id,
                } if provider == "curseforge" => Some((project_id.clone(), version_id.clone())),
                _ => None,
            })
            .collect();
        providers
            .prefetch_curseforge(&curseforge)
            .map_err(ReleaseError::from)?;
        // Resolve every server candidate before downloading any mod. A restricted
        // or malformed file must not waste the rest of the review's download budget.
        let mut sources = BTreeMap::new();
        let mut selected_artifacts = BTreeMap::new();
        progress.report("metadata", 0, manifest.entries.len())?;
        for (metadata_index, e) in manifest.entries.iter().enumerate() {
            self.check_cancelled()?;
            if metadata_index % 8 == 0 {
                progress.report("metadata", metadata_index, manifest.entries.len())?;
            }
            if e.environment.server == Side::Unsupported
                || matches!(e.kind, EntryKind::ResourcePack | EntryKind::Shader)
            {
                continue;
            }
            if let EntrySource::Provider {
                provider,
                project_id,
                version_id,
            } = &e.source
            {
                let meta = providers.pack_metadata_for_artifact(
                    provider,
                    project_id,
                    version_id,
                    e.artifact_sha512.as_deref(),
                )?;
                if meta.server_requirement == Side::Unsupported
                    || matches!(meta.kind, EntryKind::ResourcePack | EntryKind::Shader)
                {
                    continue;
                }
                let source = providers
                    .resolve_artifact(
                        platform(provider)?,
                        project_id,
                        version_id,
                        e.artifact_sha512.as_deref(),
                        deadline,
                    )
                    .map_err(|error| {
                        ReleaseError::provider_file(
                            error,
                            provider,
                            project_id,
                            version_id,
                            "metadata",
                            Some(&meta.filename),
                        )
                    })?;
                let canonical_name =
                    content::provider_storage_name(&source.filename).map_err(ReleaseError::from)?;
                // Imported file digests select an exact provider artifact; their safe
                // local names (including .disabled) need not equal its CDN filename.
                if e.artifact_sha512.is_none()
                    && e.path.rsplit('/').next() != Some(canonical_name.as_str())
                {
                    return Err(ReleaseError::provider_file(
                        content::ContentError::InvalidMetadata,
                        provider,
                        project_id,
                        version_id,
                        "metadata",
                        Some(&source.filename),
                    ));
                }
                sources.insert(e.id.clone(), (meta, source));
            }
        }
        #[cfg(test)]
        timing("metadata");
        #[cfg(test)]
        eprintln!(
            "pack_plan metadata requests [GET, POST]: {:?}",
            providers.metadata_requests()
        );
        for (index, chunk) in manifest.entries.chunks(2).enumerate() {
            self.check_cancelled()?;
            if index % 32 == 0 {
                progress.report("review", index * 2, manifest.entries.len())?;
            }
            let candidates: Vec<_> = chunk
                .iter()
                .filter_map(|entry| sources.get(&entry.id).map(|(_, source)| (entry, source)))
                .collect();
            // Planning retains trusted provider identities and digest bindings only.
            // Empty hashes are an internal unresolved marker, never a verified payload.
            let bodies: Vec<Payload> = candidates
                .iter()
                .map(|_| Payload {
                    sha256: String::new(),
                    size: 0,
                })
                .collect();
            let mut downloaded: BTreeMap<_, _> = candidates
                .into_iter()
                .zip(bodies)
                .map(|((entry, _), bytes)| (entry.id.as_str(), bytes))
                .collect();
            for e in chunk {
                if e.environment.server == Side::Unsupported
                    || matches!(e.kind, EntryKind::ResourcePack | EntryKind::Shader)
                {
                    skipped.push(e.path.clone());
                    continue;
                }
                let mut destination = e.path.clone();
                let (bytes, provider) = match &e.source {
                    EntrySource::Upload { sha256 } => {
                        warnings.push(format!("unknown_server_side:{}", e.path));
                        (
                            match blob_map.get(sha256) {
                                Some(b) => b.clone(),
                                None => payload_store
                                    .put(&mut std::io::Cursor::new(
                                        self.db
                                            .read_with(|t| self.blob_in(t.connection(), sha256))?,
                                    ))
                                    .map_err(super::super::PackError::from)?,
                            },
                            None,
                        )
                    }
                    EntrySource::Manual { .. } => {
                        return Err(super::super::PackError::UnresolvedFile.into());
                    }
                    EntrySource::Provider {
                        provider,
                        project_id,
                        version_id,
                    } => {
                        let Some((meta, source)) = sources.get(&e.id) else {
                            skipped.push(e.path.clone());
                            continue;
                        };
                        if meta.kind == EntryKind::Datapack {
                            destination = provider_datapack_destination(e, source);
                        }
                        (
                            downloaded.remove(e.id.as_str()).ok_or_else(invalid)?,
                            Some(ContentProvider {
                                provider: provider.clone(),
                                project_id: project_id.clone(),
                                version_id: version_id.clone(),
                            }),
                        )
                    }
                };
                if !bytes.sha256.is_empty()
                    && e.kind == EntryKind::Mod
                    && FileBrowser::pack_jar_side_reader(
                        payload_store
                            .open_file(&bytes)
                            .map_err(super::super::PackError::from)?,
                    )
                    .as_deref()
                        == Some("client")
                {
                    skipped.push(e.path.clone());
                    continue;
                }
                if let Some((_, source)) = sources.get(&e.id)
                    && let Some(reference) = &provider
                {
                    selected_artifacts.insert(
                        destination.clone(),
                        ArtifactPin {
                            reference: reference.clone(),
                            sha512: e.artifact_sha512.clone(),
                            filename: source.filename.clone(),
                            expected_hash: format!("{:?}", source.expected_hash),
                        },
                    );
                }
                insert_selected(
                    &mut selected,
                    &mut selected_bytes,
                    destination,
                    bytes,
                    provider,
                )?;
            }
        }
        progress.report("review", sources.len(), sources.len())?;
        for root in modpack_engine::override_roots(true) {
            for f in manifest
                .override_files
                .iter()
                .filter(|f| !f.trashed && f.root == root)
            {
                if let Some(hash) = &f.sha256 {
                    let bytes = match blob_map.get(hash) {
                        Some(b) => b.clone(),
                        None => payload_store
                            .put(&mut std::io::Cursor::new(
                                self.db.read_with(|t| self.blob_in(t.connection(), hash))?,
                            ))
                            .map_err(super::super::PackError::from)?,
                    };
                    insert_selected(
                        &mut selected,
                        &mut selected_bytes,
                        f.path.clone(),
                        bytes,
                        None,
                    )?;
                }
            }
        }
        // Install the pack author's pinned set instead of re-resolving provider
        // dependency edges. Projects can move or split by loader: FancyMenu's
        // Konkrete edge names 410295 while this Fabric pack pins 416797, which
        // supplies the same `konkrete` mod. Project-ID comparisons are not a
        // reliable way to diagnose a prebuilt pack's runtime dependencies.
        #[cfg(test)]
        timing("downloads");
        progress.report("review", 0, selected.len())?;
        let world = files.world(s).map_err(file_error)?;
        let mut inventory = files
            .content_inventory(s, software.map(str::to_owned), mc.into(), &world)
            .map_err(file_error)?;
        if inventory.truncated {
            return Err(ReleaseError::Conflict);
        }
        // Interactive inventory limits hashing work. A reviewed install must also
        // recognize known projects beyond that preview budget, including large JARs.
        for item in &mut inventory.items {
            content::deadline_check(deadline)?;
            if item.sha256.is_none() {
                match files.open_stream(s, &RelativePath::parse(&item.path).map_err(file_error)?) {
                    Ok(mut stream) => {
                        let hash = hex::encode(
                            stream
                                .snapshot_digest(0, stream.size())
                                .map_err(file_error)?,
                        );
                        item.provider = files
                            .content_provider(&item.path, &hash)
                            .map_err(file_error)?;
                        item.sha256 = Some(hash);
                    }
                    Err(FileError::NotFound) => {}
                    Err(error) => return Err(file_error(error)),
                }
            }
        }
        let by_path: BTreeMap<_, _> = inventory
            .items
            .iter()
            .map(|item| (item.path.as_str(), item))
            .collect();
        let owned = self.server_link(s)?.map(|l| l.files).unwrap_or_default();
        let source_urls: BTreeMap<_, _> = manifest
            .entries
            .iter()
            .filter_map(|e| {
                let EntrySource::Provider {
                    provider,
                    project_id,
                    version_id,
                } = &e.source
                else {
                    return None;
                };
                sources.get(&e.id).map(|(_, source)| {
                    (
                        (provider.as_str(), project_id.as_str(), version_id.as_str()),
                        content::sanitized_download_url(&source.download_url),
                    )
                })
            })
            .collect();
        let mut rotations = Vec::new();
        for path in selected.keys().filter(|path| {
            modpack_engine::classifier::is_world_save(path)
                || path.eq_ignore_ascii_case(&format!("{}/level.dat", world.name))
        }) {
            let expected = owned.get(path).map(String::as_str);
            let relative = RelativePath::parse(path).map_err(file_error)?;
            let current = match files.open_stream(s, &relative) {
                Ok(mut stream) => Some(hex::encode(
                    stream
                        .snapshot_digest(0, stream.size())
                        .map_err(file_error)?,
                )),
                Err(FileError::NotFound) => None,
                Err(e) => return Err(file_error(e)),
            };
            if modpack_engine::world::needs_rotation(expected, current.as_deref()) {
                let folder = path.rsplit_once('/').ok_or_else(invalid)?.0.to_owned();
                let target = modpack_engine::world::quarantine_path(
                    &folder,
                    &uuid::Uuid::new_v4().simple().to_string(),
                );
                let (hash, _) = files.content_tree(s, &folder).map_err(file_error)?;
                rotations.push((folder, target, hash));
            }
        }
        let mut bases: BTreeMap<String, Payload> = BTreeMap::new();
        let mut review = Vec::new();
        let mut bytes = Vec::new();
        let mut refs = Vec::new();
        let mut artifact_pins = Vec::new();
        let mut destinations = BTreeSet::new();
        let review_total = selected.len();
        for (review_index, (mut path, (mut body, provider))) in selected.into_iter().enumerate() {
            let artifact_pin = selected_artifacts.get(&path).cloned();
            if review_index % 64 == 0 {
                progress.report("review", review_index, review_total)?;
            }
            let lower = path.to_ascii_lowercase();
            if lower.starts_with("resourcepacks/")
                || lower.starts_with("shaderpacks/")
                || matches!(
                    lower.as_str(),
                    "options.txt" | "optionsof.txt" | "optionsshaders.txt" | "servers.dat"
                )
            {
                skipped.push(path);
                continue;
            }

            if let Some(relative) = path.strip_prefix("datapacks/") {
                path = format!("{}/datapacks/{relative}", world.name);
            }
            let mut conflict = None;
            validate_install_path(&path)?;
            let item = provider
                .as_ref()
                .and_then(|p| {
                    source_urls.get(&(
                        p.provider.as_str(),
                        p.project_id.as_str(),
                        p.version_id.as_str(),
                    ))
                })
                .map(String::as_str)
                .unwrap_or(&path);
            if !body.sha256.is_empty() {
                archive_warnings
                    .borrow_mut()
                    .extend(archive_policy::payload_warnings(&body, item));
            }
            if !matches!(linked_source, InstallSource::Provider { .. })
                && !expected_install_directory(&path)
            {
                warnings.push(format!("unusual_content_directory:{path}"));
            }
            if !destinations.insert(path.to_lowercase()) {
                return Err(ReleaseError::Conflict);
            }
            let mut expected = if let Some(hash) = by_path
                .get(path.as_str())
                .and_then(|item| item.sha256.as_ref())
            {
                Some(hash.clone())
            } else {
                match files.open_stream(s, &RelativePath::parse(&path).map_err(file_error)?) {
                    Ok(mut stream) => Some(hex::encode(
                        stream
                            .snapshot_digest(0, stream.size())
                            .map_err(file_error)?,
                    )),
                    Err(FileError::NotFound) => None,
                    Err(e) => return Err(file_error(e)),
                }
            };
            if expected.is_some() && conflict.is_none() {
                conflict = Some(
                    if by_path
                        .get(path.as_str())
                        .is_some_and(|i| i.provider.is_none())
                    {
                        "unidentified_jar"
                    } else {
                        "same_filename"
                    }
                    .into(),
                );
            }
            if expected.as_ref().is_some_and(|hash| {
                modpack_engine::recorded_hash_matches(
                    owned.get(&path).map(String::as_str),
                    Some(hash),
                )
            }) {
                conflict = None;
            }
            if rotations
                .iter()
                .any(|(folder, _, _)| path.starts_with(&format!("{folder}/")))
            {
                expected = None;
                conflict = None;
            }
            let text = modpack_engine::classifier::classify(&path)
                == modpack_engine::classifier::FileClass::Text;
            if text {
                bases.insert(path.clone(), body.clone());
            }
            if text
                && !rotations
                    .iter()
                    .any(|(folder, _, _)| path.starts_with(&format!("{folder}/")))
                && modpack_engine::decide(
                    true,
                    owned.contains_key(&path),
                    true,
                    owned.get(&path).map(String::as_str),
                    expected.as_deref(),
                    Some(&body.sha256),
                ) == modpack_engine::Decision::Merge
            {
                use std::io::Read;
                let old: Option<String> = self.db.read(|c| {
                    Ok(c.query_row(
                        "SELECT payload FROM server_modpack_bases WHERE path=?",
                        [&path],
                        |r| r.get(0),
                    )
                    .optional()?)
                })?;
                let read = |payload: &Payload| -> Option<String> {
                    if payload.size > modpack_engine::merger::MAX_CONFIG_BYTES as u64 {
                        return None;
                    }
                    let mut content = String::new();
                    payload_store
                        .verify(payload)
                        .ok()?
                        .read_to_string(&mut content)
                        .ok()?;
                    Some(content)
                };
                let old = old
                    .and_then(|raw| serde_json::from_str::<Payload>(&raw).ok())
                    .and_then(|payload| read(&payload));
                let current = files
                    .open_stream(s, &RelativePath::parse(&path).map_err(file_error)?)
                    .ok()
                    .and_then(|mut stream| {
                        if stream.size() > modpack_engine::merger::MAX_CONFIG_BYTES as u64 {
                            return None;
                        }
                        let mut bytes = Vec::new();
                        while (bytes.len() as u64) < stream.size() {
                            let chunk = stream.read_chunk(bytes.len() as u64, 64 * 1024).ok()?;
                            if chunk.is_empty() {
                                return None;
                            }
                            bytes.extend(chunk);
                        }
                        String::from_utf8(bytes).ok()
                    });
                let incoming = read(&body);
                match modpack_engine::merger::merge_config(
                    &path,
                    old.as_deref(),
                    current.as_deref(),
                    incoming.as_deref(),
                ) {
                    modpack_engine::merger::MergeResult::Merged(content) => {
                        body = payload_store
                            .put(&mut std::io::Cursor::new(content))
                            .map_err(super::super::PackError::from)?;
                        conflict = None;
                    }
                    _ => {
                        skipped.push(path);
                        continue;
                    }
                }
            }
            let sha256 = body.sha256.clone();
            let decision = modpack_engine::decide(
                false,
                owned.contains_key(&path),
                true,
                owned.get(&path).map(String::as_str),
                expected.as_deref(),
                Some(&sha256),
            );
            let operation = match decision {
                modpack_engine::Decision::Add if expected.is_none() => "added",
                modpack_engine::Decision::Current => "unchanged",
                _ => "updated",
            }
            .into();
            review.push(InstallFile {
                operation,
                path,
                sha256,
                expected_sha256: expected,
                conflict,
            });
            bytes.push(body);
            refs.push(provider);
            artifact_pins.push(artifact_pin);
        }
        let current = self.db.read_with(|t| {
            crate::software::SoftwareHandle::pack_install_target_in(t.connection())
        })?;
        let unknown_loader = manifest.loader == ClientLoader::None
            && manifest.entries.iter().any(|e| e.kind == EntryKind::Mod);
        if unknown_loader {
            manifest.loader = match software {
                Some("fabric") => ClientLoader::Fabric,
                Some("quilt") => ClientLoader::Quilt,
                Some("forge") => ClientLoader::Forge,
                Some("neoforge") => ClientLoader::Neoforge,
                _ => ClientLoader::None,
            };
            manifest.loader_version = current.as_ref().and_then(|i| i.loader_version.clone());
            warnings.push("archive_loader_inferred_from_server_review_required".into());
        }
        let valid = !unknown_loader
            || (manifest.loader != ClientLoader::None && manifest.loader_version.is_some());
        if !valid {
            warnings.push("loader_unknown_choose_software_and_replan".into());
        }
        let software_required = if manifest.loader == ClientLoader::None {
            "vanilla"
        } else {
            manifest.loader.id()
        };
        let actual_family = current
            .as_ref()
            .and_then(|i| i.software)
            .and_then(|family| serde_json::to_value(family).ok())
            .and_then(|value| value.as_str().map(str::to_owned));
        let actual_version = current
            .as_ref()
            .and_then(|i| i.version.as_deref())
            .unwrap_or(mc);
        let loader_switch = current
            .as_ref()
            .is_some_and(|i| i.loader_version != manifest.loader_version);
        for i in &inventory.items {
            if i.provider.is_none() {
                warnings.push(format!("retained_unidentified_content:{}", i.path));
            }
        }
        if selected_bytes > 64 * 1024 * 1024 {
            warnings.push(format!("pack_size_warning:{selected_bytes}"));
        }
        let mut removed = Vec::new();
        for (path, recorded) in &owned {
            if destinations.contains(&path.to_lowercase())
                || rotations
                    .iter()
                    .any(|(folder, _, _)| path.starts_with(&format!("{folder}/")))
            {
                continue;
            }
            let current =
                match files.open_stream(s, &RelativePath::parse(path).map_err(file_error)?) {
                    Ok(mut stream) => Some(hex::encode(
                        stream
                            .snapshot_digest(0, stream.size())
                            .map_err(file_error)?,
                    )),
                    Err(FileError::NotFound) => None,
                    Err(error) => return Err(file_error(error)),
                };
            let text = modpack_engine::classifier::classify(path)
                == modpack_engine::classifier::FileClass::Text;
            match modpack_engine::decide(
                text,
                true,
                false,
                Some(recorded),
                current.as_deref(),
                None,
            ) {
                modpack_engine::Decision::Remove if current.is_some() => {
                    removed.push((path.clone(), recorded.clone()))
                }
                _ => skipped.push(path.clone()),
            }
        }
        let mut plan = PackInstallPlan {
            deferred: false,
            software_switch: None,
            plan_id: uuid::Uuid::new_v4().to_string(),
            confirmation_token: uuid::Uuid::new_v4().to_string(),
            expires_at_ms: self.db.clock().millis() + 900_000,
            minecraft_version: manifest.minecraft_version.clone(),
            software: software_required.into(),
            loader_version: manifest.loader_version.clone(),
            valid,
            software_switch_required: loader_switch
                || actual_version != manifest.minecraft_version
                || actual_family.as_deref().or(software) != Some(software_required),
            files: review,
            skipped,
            warnings: warnings
                .into_iter()
                .map(InstallWarning::from)
                .chain(archive_warnings.into_inner())
                .collect(),
            backup_recommended: true,
            removed,
        };
        plan.warnings.extend(archive_policy::manifest_warnings(
            &manifest,
            selected_bytes,
            &blob_map,
        ));
        if plan.software_switch_required {
            plan.warnings
                .push("software_legacy_checksum_review".to_string().into());
            plan.software_switch = Some(SoftwareSwitch {
                from: SoftwareSwitchTarget {
                    software: actual_family
                        .as_deref()
                        .or(software)
                        .unwrap_or("unknown")
                        .into(),
                    minecraft_version: actual_version.into(),
                    loader_version: current.as_ref().and_then(|i| i.loader_version.clone()),
                },
                to: SoftwareSwitchTarget {
                    software: plan.software.clone(),
                    minecraft_version: plan.minecraft_version.clone(),
                    loader_version: plan.loader_version.clone(),
                },
            });
        }
        let view = self.view(s, mc, releases)?;
        #[cfg(test)]
        timing("review");
        // Pin the client projection beyond upload/plan expiry. Provider links keep IDs only.
        let deferred_hashes: BTreeMap<String, String> = sources
            .values()
            .map(|(_, source)| {
                (
                    source.filename.clone(),
                    format!("{:?}", source.expected_hash),
                )
            })
            .collect();
        // Client-only provider payloads must also wait for the install worker.
        let client_archive = None;
        let mut stored_plan = plan.clone();
        stored_plan.confirmation_token.clear();
        let stored = Stored {
            artifact_pins,
            deferred_archive: false,
            automatic: matches!(request.source, InstallSource::Provider { .. }),
            bases,
            rotations,
            client_prepared: false,
            applied_key: None,
            deferred_hashes,
            client_blobs: blob_map,
            client_archive,
            expected_publication: if let InstallSource::Published { revision } = &request.source {
                Some(revision.clone())
            } else {
                None
            },
            expected_link: self.server_link(s)?,
            manifest,
            source: linked_source,
            draft_revision: view.draft.revision,
            published_revision: view.published_revision,
            plan: stored_plan,
            payloads: bytes,
            bytes: Vec::new(),
            providers: refs,
        };
        #[cfg(test)]
        timing("client_capture");
        // Encoding verified blobs is CPU work, not part of the write transaction.
        let stored_body = serde_json::to_string(&stored).map_err(|_| invalid())?;
        #[cfg(test)]
        timing("encoded");
        self.db.write_with(|t| {
            let c = t.connection();
            self.install_authority(c, s)?;
            c.execute(
                "DELETE FROM pack_install_plans WHERE expires<?",
                params![self.db.clock().millis()],
            )?;
            let count: i64 =
                c.query_row("SELECT count(*) FROM pack_install_plans", [], |r| r.get(0))?;
            if count >= 64 {
                return Err(super::super::PackError::TooLarge.into());
            }
            c.execute(
                "INSERT INTO pack_install_plans VALUES(?,?,?,?,?,?)",
                params![
                    plan.plan_id,
                    s.principal.as_str(),
                    s.device.as_str(),
                    plan.expires_at_ms,
                    digest(plan.confirmation_token.as_bytes()),
                    stored_body
                ],
            )?;
            self.audit.append(
                c,
                &AuditRecord::new(
                    AuditActor::new(
                        s.principal.as_str().into(),
                        s.device.as_str().into(),
                        "pack-install".into(),
                    )?,
                    "pack_install.plan".into(),
                    format!("pack-install:{}", plan.plan_id),
                    "success".into(),
                    None,
                    [],
                )?,
            )?;
            Ok(())
        })?;
        #[cfg(test)]
        timing("stored");
        Ok(plan)
    }
    fn capture_install_client(
        &self,
        manifest: &PackManifest,
        blob_map: &BTreeMap<String, Payload>,
        payload_store: &PayloadStore,
        providers: &content::UreqProviderClient,
    ) -> Result<Vec<u8>> {
        let http = content::UreqDownloadHttp::for_job();
        let client = self.client_manifest(manifest)?;
        let metadata = crate::config::PackMetadata::linked(&client, 1, 1, None);
        let mut memory_blobs = BTreeMap::new();
        let mut memory_size = 0u64;
        for (hash, payload) in blob_map {
            memory_size = memory_size.saturating_add(payload.size);
            if memory_size > MAX_BLOBS as u64 {
                return Err(super::super::PackError::TooLarge.into());
            }
            let mut file = payload_store
                .verify(payload)
                .map_err(super::super::PackError::from)?;
            let mut body = Vec::new();
            std::io::Read::read_to_end(&mut file, &mut body).map_err(|_| invalid())?;
            memory_blobs.insert(hash.clone(), body);
        }
        let snapshot = self.snapshot(&client, &metadata, providers, &http, &memory_blobs)?;
        let env = client
            .entries
            .iter()
            .map(|e| {
                (
                    e.path.clone(),
                    (
                        if e.required { "required" } else { "optional" }.into(),
                        "unsupported".into(),
                    ),
                )
            })
            .collect();
        Ok(super::super::build::build_vesta_with_environments(
            &snapshot,
            &metadata,
            super::super::VestaBuildLimits::default(),
            &env,
            None,
        )
        .map_err(|_| invalid())?
        .bytes()
        .to_vec())
    }
    pub fn install_switch_review(
        &self,
        s: &Subject,
        input: &PackInstallApply,
    ) -> Result<PackInstallPlan> {
        Ok(self.db.read_with(|t| {
            let c = t.connection(); self.install_authority(c, s)?;
            let row: Option<(i64, String, String)> = c.query_row("SELECT expires,token_hash,body FROM pack_install_plans WHERE id=? AND principal=? AND device=?", params![input.plan_id,s.principal.as_str(),s.device.as_str()], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?;
            let (expires, hash, body) = row.ok_or(ReleaseError::Conflict)?;
            if expires < self.db.clock().millis() || hash != digest(input.confirmation_token.as_bytes()) { return Err(ReleaseError::Conflict); }
            let stored: Stored = serde_json::from_str(&body).map_err(|_| invalid())?;
            if (warnings_require_acknowledgement(&stored.plan.warnings) && !input.acknowledge_warnings) || !stored.plan.valid || (stored.plan.software_switch_required && !input.acknowledge_software_switch) { return Err(ReleaseError::Conflict); }
            if stored.automatic {return Ok(stored.plan);}
            let conflicts: BTreeSet<_> = stored.plan.files.iter().filter(|f| f.conflict.is_some()).map(|f| f.path.as_str()).collect();
            let choices: BTreeSet<_> = input.choices.iter().map(|c| c.path.as_str()).collect();
            if choices.len() != input.choices.len() || choices != conflicts || input.choices.iter().any(|c| c.choice != "keep" && c.choice != "replace") { return Err(invalid()); }
            Ok(stored.plan)
        })?)
    }
    /// What a kept plan does that its public review does not list: the world
    /// folders it moves aside (`(folder, moved_to)`), and whether it takes
    /// per-conflict choices (`false` for an automatic plan).
    pub(super) fn install_plan_facts(
        &self,
        s: &Subject,
        plan_id: &str,
    ) -> Result<(Vec<(String, String)>, bool)> {
        let body: String = self.db.read_with(|t| {
            let c = t.connection();
            self.install_authority(c, s)?;
            c.query_row(
                "SELECT body FROM pack_install_plans WHERE id=? AND principal=? AND device=?",
                params![plan_id, s.principal.as_str(), s.device.as_str()],
                |r| r.get(0),
            )
            .optional()?
            .ok_or(ReleaseError::Conflict)
        })?;
        let stored: Stored = serde_json::from_str(&body).map_err(|_| invalid())?;
        let moves = stored
            .rotations
            .into_iter()
            .map(|(folder, target, _)| (folder, target))
            .collect();
        Ok((moves, !stored.automatic))
    }
    pub fn prepare_install_payloads(
        &self,
        s: &Subject,
        input: &PackInstallApply,
        files: &FileBrowser,
    ) -> Result<()> {
        let store = PayloadStore::open(&self.db).map_err(super::super::PackError::from)?;
        let _lease = store.lease().map_err(super::super::PackError::from)?;
        self.hydrate_install(s, input, &store, files)
    }
    pub fn track_install_job(&self, s: &Subject, id: &str) -> Result<()> {
        self.db.write_with(|t| {
            self.install_authority(t.connection(), s)?;
            t.connection().execute(
                "INSERT OR REPLACE INTO pack_install_job VALUES(?,?)",
                params![self.db.server_id(), id],
            )?;
            Ok(())
        })?;
        Ok(())
    }
    fn hydrate_install(
        &self,
        s: &Subject,
        input: &PackInstallApply,
        store: &PayloadStore,
        files: &FileBrowser,
    ) -> Result<()> {
        let original: String = self.db.read_with(|t| {
            let c=t.connection(); self.install_authority(c,s)?;
            let (expires,hash,body):(i64,String,String)=c.query_row("SELECT expires,token_hash,body FROM pack_install_plans WHERE id=? AND principal=? AND device=?",params![input.plan_id,s.principal.as_str(),s.device.as_str()],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
            if expires<self.db.clock().millis() || hash!=digest(input.confirmation_token.as_bytes()) { return Err(ReleaseError::Conflict); }
            Ok(body)
        })?;
        let mut stored: Stored = serde_json::from_str(&original).map_err(|_| invalid())?;
        if stored.deferred_archive {
            let releases = super::super::PackReleases::open(&self.db)?;
            let providers = content::UreqProviderClient::configured();
            let detailed = self.install_plan_detailed(
                s,
                &stored.plan.minecraft_version,
                Some(&stored.plan.software),
                &PackInstallRequest {
                    analyze: false,
                    source: stored.source.clone(),
                },
                files,
                &releases,
                &providers,
            )?;
            if detailed.minecraft_version != stored.plan.minecraft_version
                || detailed.software != stored.plan.software
                || detailed.loader_version != stored.plan.loader_version
            {
                return Err(ReleaseError::Conflict);
            }
            let raw: String = self.db.read(|c| {
                Ok(c.query_row(
                    "SELECT body FROM pack_install_plans WHERE id=?",
                    [&detailed.plan_id],
                    |r| r.get(0),
                )?)
            })?;
            let mut prepared: Stored = serde_json::from_str(&raw).map_err(|_| invalid())?;
            if serde_json::to_value(&prepared.expected_link).map_err(|_| invalid())?
                != serde_json::to_value(&stored.expected_link).map_err(|_| invalid())?
            {
                return Err(ReleaseError::Conflict);
            }
            prepared.plan.plan_id = input.plan_id.clone();
            prepared.automatic = true;
            let body = serde_json::to_string(&prepared).map_err(|_| invalid())?;
            self.db.write_with(|t| {self.install_authority(t.connection(),s)?; if t.connection().execute("UPDATE pack_install_plans SET body=?,expires=expires+3600000 WHERE id=? AND body=?",params![body,input.plan_id,original])?!=1 {return Err(ReleaseError::Conflict);} t.connection().execute("DELETE FROM pack_install_plans WHERE id=?",[detailed.plan_id])?;Ok(())})?;
            return self.hydrate_install(s, input, store, files);
        }
        if stored
            .payloads
            .iter()
            .all(|payload| !payload.sha256.is_empty())
            && (stored.client_prepared
                || stored.client_archive.is_some()
                || matches!(stored.source, InstallSource::Provider { .. }))
        {
            return Ok(());
        }
        let deadline = Instant::now() + Duration::from_secs(3600);
        let providers = content::UreqProviderClient::configured().with_deadline(deadline)?;
        let http = content::UreqDownloadHttp::for_job();
        let progress = Preparation {
            db: self.db.clone(),
            job: input.plan_id.clone(),
        };
        let counters = std::sync::Mutex::new((0u64, 0usize));
        let pending: Vec<_> = (0..stored.payloads.len())
            .filter(|&i| stored.payloads[i].sha256.is_empty())
            .collect();
        let mut policy = downloads::AdaptiveDownloads::new(self.download_settings);
        let mut offset = 0;
        let cancel = self.cancel.clone();
        let cancelled = || {
            if cancel
                .as_ref()
                .is_some_and(|f| f.load(std::sync::atomic::Ordering::Acquire))
            {
                Err(ReleaseError::from(super::super::PackError::Unavailable))
            } else {
                Ok(())
            }
        };
        while offset < pending.len() {
            cancelled()?;
            let pressure = if self.download_settings.max_concurrent.is_none() {
                self.db.read(|c| {
                    c.query_row("SELECT host_cpu_percent,host_memory_used_bytes,host_memory_total_bytes FROM metrics_raw WHERE sampled_at>=? ORDER BY sampled_at DESC LIMIT 1", [self.db.clock().millis() - 30_000], |row| {
                        Ok(downloads::AdaptiveDownloads::host_limit(row.get(0)?, row.get(1)?, row.get(2)?))
                    }).map_err(Into::into)
                }).unwrap_or(8)
            } else {
                16
            };
            let count = policy.width().min(pressure).min(pending.len() - offset);
            let started = Instant::now();
            let before = counters.lock().map_err(|_| invalid())?.0;
            let results = downloads::batch_map(&pending[offset..offset + count], &|&index| {
                // A queued download of this batch does not start after cancellation.
                cancelled()?;
                let reference = stored.providers[index].as_ref().ok_or_else(invalid)?;
                let pin = stored
                    .artifact_pins
                    .get(index)
                    .and_then(Option::as_ref)
                    .ok_or(ReleaseError::Conflict)?;
                if pin.reference.provider != reference.provider
                    || pin.reference.project_id != reference.project_id
                    || pin.reference.version_id != reference.version_id
                {
                    return Err(ReleaseError::Conflict);
                }
                let source = providers
                    .resolve_artifact(
                        platform(&reference.provider)?,
                        &reference.project_id,
                        &reference.version_id,
                        pin.sha512.as_deref(),
                        deadline,
                    )
                    .map_err(|error| {
                        ReleaseError::provider_file(
                            error,
                            &reference.provider,
                            &reference.project_id,
                            &reference.version_id,
                            "artifact_binding",
                            Some(&pin.filename),
                        )
                    })?;
                pin.check(reference, &source)?;
                let mut stage = store.stage().map_err(super::super::PackError::from)?;
                {
                    let mut transfer = BatchTransfer {
                        writer: &mut stage,
                        progress: &progress,
                        counters: &counters,
                        total: pending.len(),
                        unreported: 0,
                    };
                    content::fetch_verified_source_into(&source, &http, deadline, &mut transfer)
                        .map_err(|error| {
                            ReleaseError::provider_file(
                                error,
                                &reference.provider,
                                &reference.project_id,
                                &reference.version_id,
                                "download_verify",
                                Some(&pin.filename),
                            )
                        })?;
                    transfer
                        .report(true)
                        .map_err(|_| super::super::PackError::Unavailable)?;
                } // End the writer borrow; all verification/reporting above remains required.
                let payload = stage.finish().map_err(super::super::PackError::from)?;
                Ok((index, payload))
            })?;
            for (index, payload) in results {
                stored.plan.files[index].sha256 = payload.sha256.clone();
                stored.payloads[index] = payload;
            }
            policy.observe(
                counters.lock().map_err(|_| invalid())?.0 - before,
                started.elapsed(),
            );
            offset += count;
        }
        // Byte inspection can only happen after download, never in metadata planning.
        for index in (0..stored.payloads.len()).rev() {
            if stored.providers[index].is_some()
                && stored.plan.files[index].path.starts_with("mods/")
                && FileBrowser::pack_jar_side_reader(
                    store
                        .open_file(&stored.payloads[index])
                        .map_err(super::super::PackError::from)?,
                )
                .as_deref()
                    == Some("client")
            {
                stored
                    .plan
                    .skipped
                    .push(stored.plan.files.remove(index).path);
                stored.providers.remove(index);
                stored.payloads.remove(index);
                stored.artifact_pins.remove(index);
            }
        }
        if !matches!(stored.source, InstallSource::Provider { .. }) {
            match self.capture_install_client(
                &stored.manifest,
                &stored.client_blobs,
                store,
                &providers,
            ) {
                Ok(bytes) => stored.client_archive = Some(bytes),
                Err(error) => stored
                    .plan
                    .warnings
                    .push(format!("client_delivery_unavailable:{}", error.code()).into()),
            }
        }
        stored.deferred_hashes.clear();
        stored.client_prepared = true;
        let body = serde_json::to_string(&stored).map_err(|_| invalid())?;
        self.db.write_with(|t| {
            let c=t.connection(); self.install_authority(c,s)?;
            if c.execute("UPDATE pack_install_plans SET body=?,expires=expires+3600000 WHERE id=? AND body=?",params![body,input.plan_id,original])?!=1 { return Err(ReleaseError::Conflict); }
            Ok(())
        })?;
        Ok(())
    }
    pub fn install_apply(
        &self,
        s: &Subject,
        mc: &str,
        software: Option<&str>,
        key: &str,
        input: &PackInstallApply,
        files: &FileBrowser,
    ) -> Result<PackInstallOutcome> {
        if let Some(mut outcome) = self.replay::<_, PackInstallOutcome>(s, key, input)? {
            let _guard = files.pack_admission().map_err(file_error)?;
            files
                .apply_pack_ids(&outcome.pending_ids)
                .map_err(file_error)?;
            outcome.state = "installed".into();
            return Ok(outcome);
        }
        self.db
            .read_with(|t| self.install_authority(t.connection(), s))?;
        let payload_store = PayloadStore::open(&self.db).map_err(super::super::PackError::from)?;
        let _ = payload_store.collect();
        let _cleanup = payload_store.cleanup();
        let _payload_lease = payload_store
            .lease()
            .map_err(super::super::PackError::from)?;
        #[cfg(test)]
        let audit_hydrate = Instant::now();
        self.hydrate_install(s, input, &payload_store, files)?;
        self.check_cancelled()?;
        #[cfg(test)]
        let audit_stage = Instant::now();
        let _guard = files.pack_admission().map_err(file_error)?;
        let mut outcome = self.mutate(s,key,input,|c|{
            self.install_authority(c,s)?;
            let row:Option<(i64,String,String)>=c.query_row("SELECT expires,token_hash,body FROM pack_install_plans WHERE id=? AND principal=? AND device=?",params![input.plan_id,s.principal.as_str(),s.device.as_str()],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?;
            let (expires,hash,body)=row.ok_or(ReleaseError::Conflict)?;
            if expires<self.db.clock().millis()||hash!=digest(input.confirmation_token.as_bytes()){return Err(ReleaseError::Conflict)}
            let mut stored:Stored=serde_json::from_str(&body).map_err(|_|invalid())?;
            if stored.payloads.is_empty() {
                for bytes in std::mem::take(&mut stored.bytes) {
                    stored.payloads.push(payload_store.put(&mut std::io::Cursor::new(bytes)).map_err(super::super::PackError::from)?);
                }
            }
            if stored.payloads.len()!=stored.plan.files.len() || stored.providers.len()!=stored.plan.files.len() {return Err(invalid());}
            if stored.payloads.iter().zip(&stored.plan.files).any(|(p,f)|p.sha256!=f.sha256) {return Err(ReleaseError::Conflict);}
            if !stored.plan.valid{return Err(ReleaseError::Conflict)}
            if !stored.automatic && warnings_require_acknowledgement(&stored.plan.warnings) && !input.acknowledge_warnings {return Err(invalid());}
            if serde_json::to_value(self.server_link_in(c)?).map_err(|_|invalid())? != serde_json::to_value(&stored.expected_link).map_err(|_|invalid())? {return Err(ReleaseError::Conflict)}
            if stored.expected_publication.is_some() || matches!(stored.source,InstallSource::Published{..}) {
                let published:i64=c.query_row("SELECT coalesce(max(revision),0) FROM pack_releases WHERE server_id=?",[self.db.server_id()],|r|r.get(0))?;
                if published as u64!=revision(&stored.published_revision)?{return Err(ReleaseError::Conflict)}

            }

            if let Some(current)=crate::software::SoftwareHandle::pack_install_target_in(c)? {
                let family=current.software.and_then(|f|serde_json::to_value(f).ok()).and_then(|v|v.as_str().map(str::to_owned));
                if current.version.as_deref()!=Some(stored.plan.minecraft_version.as_str())||current.loader_version!=stored.plan.loader_version||family.as_deref()!=Some(stored.plan.software.as_str()){return Err(ReleaseError::Conflict)}
            }
            if mc!=stored.plan.minecraft_version||software!=Some(stored.plan.software.as_str()){return Err(ReleaseError::Conflict)}
            if stored.applied_key.as_deref().is_some_and(|k|k!=key){return Err(ReleaseError::Conflict)}
            let conflicts:BTreeSet<_>=stored.plan.files.iter().filter(|f|f.conflict.is_some()).map(|f|f.path.clone()).collect();
            let mut choices:BTreeMap<_,_>=input.choices.iter().map(|c|(c.path.clone(),c.choice.clone())).collect();
            if stored.automatic { choices=conflicts.iter().map(|path|(path.clone(),"keep".into())).collect(); }
            else if choices.len()!=input.choices.len()||conflicts!=choices.keys().cloned().collect()||choices.values().any(|v|v!="replace"&&v!="keep"){return Err(invalid())}
            let bases = stored.bases.clone();
            let mut link_files: BTreeMap<String,String> = stored.plan.files.iter().filter(|f| choices.get(&f.path).is_none_or(|v|v!="keep")).map(|f|(f.path.clone(), bases.get(&f.path).map(|p|p.sha256.clone()).unwrap_or_else(||f.sha256.clone()))).collect();
            for (path,payload) in &bases { if choices.get(path).is_none_or(|choice|choice!="keep") { link_files.entry(path.clone()).or_insert_with(||payload.sha256.clone()); } }
            let selected:Vec<_>=stored.plan.files.clone().into_iter().zip(stored.payloads).zip(stored.providers).filter_map(|((f,b),p)|{if choices.get(&f.path).is_some_and(|v|v=="keep"){None}else{Some((f.path,f.expected_sha256,b,p))}}).collect();
            let mut pending_ids=files.stage_pack_rotations_in(c,s,key,&stored.rotations).map_err(file_error)?;
            pending_ids.extend(files.stage_pack_payloads_in(c,s,key,&selected).map_err(file_error)?);
            pending_ids.extend(files.stage_pack_removals_in(c,s,&format!("{key}-remove"),&stored.plan.removed).map_err(file_error)?);
            if let Some(archive) = &stored.client_archive {
                c.execute("INSERT OR REPLACE INTO server_modpack_delivery VALUES(?,?,?)", params![self.db.server_id(), serde_json::to_string(&stored.source).map_err(|_|invalid())?, archive])?;
            }
            let installed = self.server_link_in(c)?.and_then(|link| link.installed);
            // Retain only the confirmed and incoming client projections, independently
            // of expiring uploads/plans and of the editable custom workspace.
            let prior_source=installed.as_ref().map(|v|serde_json::to_string(&v.source)).transpose().map_err(|_|invalid())?.unwrap_or_default();
            c.execute("DELETE FROM server_modpack_delivery WHERE server_id=? AND source NOT IN (?,?)",params![self.db.server_id(),prior_source,serde_json::to_string(&stored.source).map_err(|_|invalid())?])?;
            let pending = Some(ServerModpackVersion { source: stored.source.clone(), display_version: stored.manifest.display_version.clone() });
            let link=ServerModpackLink{source:stored.source,display_version:stored.manifest.display_version,files:link_files,state:"staged_until_restart".into(),pending_ids:pending_ids.clone(),installed,pending};
            c.execute("INSERT OR REPLACE INTO server_modpack_link VALUES(?,?)",params![self.db.server_id(),serde_json::to_string(&link).map_err(|_|invalid())?])?;
            c.execute("DELETE FROM server_modpack_files",[])?;
            c.execute("DELETE FROM server_modpack_bases",[])?;
            for (path,payload) in &bases { c.execute("INSERT INTO server_modpack_bases VALUES(?,?)",params![path,serde_json::to_string(payload).map_err(|_|invalid())?])?; }
            for (path,hash) in &link.files {c.execute("INSERT INTO server_modpack_files VALUES(?,?)",params![path,hash])?;}

            // The durable mutation receipt owns replay after this transaction.
            // Staged files and optional client delivery already own the bytes.
            // Do not re-encode and retain another whole pack for thirty days,
            // occupying both the writer and one of the eight review slots.
            c.execute("DELETE FROM pack_install_plans WHERE id=?",[&input.plan_id])?;

            let decisions:Vec<String>=choices.iter().map(|(path,choice)|format!("{choice}:{path}")).chain(stored.plan.skipped.iter().map(|path|format!("preserved_or_skipped:{path}"))).collect();
            c.execute("INSERT OR REPLACE INTO pack_install_result VALUES(?,?)",params![self.db.server_id(),serde_json::to_string(&decisions).map_err(|_|invalid())?])?;
            Ok(PackInstallOutcome{decisions,software_job_id:None,state:"staged_until_restart".into(),pending_ids})
        })?;
        #[cfg(test)]
        let audit_apply = Instant::now();
        let progress = Preparation {
            db: self.db.clone(),
            job: input.plan_id.clone(),
        };
        files
            .apply_pack_ids_with_progress(&outcome.pending_ids, |index, total| {
                // Only a host-owned install of a server being created (and then
                // removed) sets this: stop before the next file.
                if index < total && self.cancelled() {
                    return Err(FileError::Unavailable);
                }
                if index % 16 == 0 || index == total {
                    progress
                        .report("writing", index, total)
                        .map_err(|_| FileError::Unavailable)
                } else {
                    Ok(())
                }
            })
            .map_err(file_error)?;
        #[cfg(test)]
        if std::env::var_os("VESTA_AUDIT_TIMING").is_some() {
            eprintln!(
                "AUDIT_APPLY hydrate_ms={:.3} staging_transaction_ms={:.3} application_ms={:.3}",
                audit_stage.duration_since(audit_hydrate).as_secs_f64() * 1000.0,
                audit_apply.duration_since(audit_stage).as_secs_f64() * 1000.0,
                audit_apply.elapsed().as_secs_f64() * 1000.0
            );
        }
        outcome.state = "installed".into();
        Ok(outcome)
    }
}

#[cfg(test)]
mod triage_live {
    use super::*;
    #[test]
    #[ignore = "live provider archives and metadata; no external mod payloads"]
    fn provider_metadata_only_plans() {
        for (project, version) in [("285109", "4612979"), ("1210677", "8488030")] {
            let f = super::super::tests::Fixture::new();
            let game = f.temp.path().join("game");
            std::fs::create_dir_all(&game).unwrap();
            let files = FileBrowser::open(f.db.clone(), &game, &[]).unwrap();
            let releases = super::super::super::PackReleases::open(&f.db).unwrap();
            let plan = f
                .workspace
                .install_plan(
                    &f.subject,
                    "1.21.1",
                    Some("fabric"),
                    &PackInstallRequest {
                        analyze: false,
                        source: InstallSource::Provider {
                            provider: "curseforge".into(),
                            project_id: project.into(),
                            version_id: version.into(),
                        },
                    },
                    &files,
                    &releases,
                    &content::UreqProviderClient::configured(),
                )
                .unwrap();
            assert!(plan.valid);
            assert!(plan.deferred && plan.files.is_empty());
            let body: String =
                f.db.read(|c| {
                    Ok(c.query_row(
                        "SELECT body FROM pack_install_plans WHERE id=?",
                        [&plan.plan_id],
                        |r| r.get(0),
                    )?)
                })
                .unwrap();
            let stored: Stored = serde_json::from_str(&body).unwrap();
            for (payload, reference) in stored.payloads.iter().zip(&stored.providers) {
                if reference.is_some() {
                    assert!(
                        payload.sha256.is_empty(),
                        "planning fetched an external mod payload"
                    );
                }
            }
            eprintln!(
                "metadata-only plan {project}/{version}: {} files, runtime {}/{}",
                plan.files.len(),
                plan.minecraft_version,
                plan.software
            );
        }
    }
    #[test]
    #[ignore = "live CurseForge RLCraft review; requires configured application key"]
    fn rlcraft_4612979_review() {
        let f = super::super::tests::Fixture::new();
        let game = f.temp.path().join("game");
        std::fs::create_dir_all(&game).unwrap();
        let files = FileBrowser::open(f.db.clone(), &game, &[]).unwrap();
        let releases = super::super::super::PackReleases::open(&f.db).unwrap();
        let started = Instant::now();
        let plan = f
            .workspace
            .install_plan(
                &f.subject,
                "1.21.1",
                Some("fabric"),
                &PackInstallRequest {
                    analyze: false,
                    source: InstallSource::Provider {
                        provider: "curseforge".into(),
                        project_id: "285109".into(),
                        version_id: "4612979".into(),
                    },
                },
                &files,
                &releases,
                &content::UreqProviderClient::configured(),
            )
            .unwrap_or_else(|error| {
                if let ReleaseError::Refusal { code, rule, item } = &error {
                    panic!("{code}: {rule}: {item}");
                }
                if let ReleaseError::ProviderFile { details, .. } = &error {
                    panic!("{}: {}", error.code(), details.stage);
                }
                panic!("{error:?}")
            });
        assert!(plan.valid);
        assert_eq!(plan.minecraft_version, "1.12.2");
        assert_eq!(plan.software, "forge");
        assert_eq!(plan.loader_version.as_deref(), Some("14.23.5.2860"));
        eprintln!(
            "RLCRAFT pre-install {:.3}s",
            started.elapsed().as_secs_f64()
        );
        assert!(plan.deferred && plan.files.is_empty());
        let installing = Instant::now();
        let outcome = f
            .workspace
            .install_apply(
                &f.subject,
                &plan.minecraft_version,
                Some(&plan.software),
                "live-rlcraft",
                &PackInstallApply {
                    acknowledge_warnings: true,
                    acknowledge_software_switch: false,
                    plan_id: plan.plan_id.clone(),
                    confirmation_token: plan.confirmation_token.clone(),
                    choices: plan
                        .files
                        .iter()
                        .filter(|file| file.conflict.is_some())
                        .map(|file| InstallChoice {
                            path: file.path.clone(),
                            choice: "keep".into(),
                        })
                        .collect(),
                    set_as_modpack: false,
                },
                &files,
            )
            .unwrap();
        eprintln!(
            "RLCRAFT install {:.3}s; total {:.3}s",
            installing.elapsed().as_secs_f64(),
            started.elapsed().as_secs_f64()
        );
        assert_eq!(outcome.state, "installed");
        assert!(
            f.workspace
                .server_link(&f.subject)
                .unwrap()
                .unwrap()
                .pending
                .is_none()
        );
        eprintln!(
            "RLCRAFT plan: valid={}, runtime={}/{}/{:?}, files={}",
            plan.valid,
            plan.minecraft_version,
            plan.software,
            plan.loader_version,
            outcome.pending_ids.len()
        );
    }
    #[test]
    #[ignore = "real CurseForge metadata and pack download; configured application key required"]
    fn cobbleverse_1_7_42_review() {
        let f = super::super::tests::Fixture::new();
        let game = f.temp.path().join("game");
        std::fs::create_dir_all(&game).unwrap();
        let files = FileBrowser::open(f.db.clone(), &game, &[]).unwrap();
        let releases = super::super::super::PackReleases::open(&f.db).unwrap();
        let result = f.workspace.install_plan(
            &f.subject,
            "1.21.1",
            Some("fabric"),
            &PackInstallRequest {
                analyze: false,
                source: InstallSource::Provider {
                    provider: "curseforge".into(),
                    project_id: "1210677".into(),
                    version_id: "8488030".into(),
                },
            },
            &files,
            &releases,
            &content::UreqProviderClient::configured(),
        );
        match &result {
            Ok(plan) => eprintln!(
                "requested 1173260/6060565: valid={}, files={}",
                plan.valid,
                plan.files.len()
            ),
            Err(ReleaseError::Refusal { code, rule, item }) => {
                eprintln!("COBBLEVERSE refusal: {code}, {rule}, {item}")
            }
            Err(ReleaseError::ProviderFile { failure, details }) => eprintln!(
                "COBBLEVERSE provider refusal: {}, stage={}, reason={}, file={:?}",
                failure.code(),
                details.stage,
                details.reason,
                details.filename
            ),
            Err(error) => eprintln!("COBBLEVERSE refusal: {}", error.code()),
        }
        let plan = result.unwrap();
        assert!(plan.valid);
        assert!(plan.deferred && plan.files.is_empty());
        let outcome = f
            .workspace
            .install_apply(
                &f.subject,
                &plan.minecraft_version,
                Some(&plan.software),
                "live-cobbleverse",
                &PackInstallApply {
                    acknowledge_warnings: true,
                    acknowledge_software_switch: false,
                    plan_id: plan.plan_id,
                    confirmation_token: plan.confirmation_token,
                    choices: plan
                        .files
                        .iter()
                        .filter(|file| file.conflict.is_some())
                        .map(|file| InstallChoice {
                            path: file.path.clone(),
                            choice: "keep".into(),
                        })
                        .collect(),
                    set_as_modpack: false,
                },
                &files,
            )
            .unwrap();
        assert_eq!(outcome.state, "installed");
        assert!(!outcome.pending_ids.is_empty());
        assert!(
            f.workspace
                .server_link(&f.subject)
                .unwrap()
                .unwrap()
                .pending
                .is_none()
        );
    }
}

#[cfg(test)]
mod safety_review_tests {
    use super::*;
    #[test]
    fn parallel_transfer_progress_preserves_aggregate_bytes_and_completions() {
        use std::io::Write;
        let f = super::super::tests::Fixture::new();
        let progress = Preparation {
            db: f.db.clone(),
            job: "parallel-transfer".into(),
        };
        let counters = std::sync::Mutex::new((0, 0));
        downloads::batch_map(&[0, 1, 2, 3], &|_| {
            let mut writer = BatchTransfer {
                writer: std::io::sink(),
                progress: &progress,
                counters: &counters,
                total: 4,
                unreported: 0,
            };
            writer.write_all(&vec![0; 1024 * 1024 + 17]).unwrap();
            writer.report(true).unwrap();
            Ok(())
        })
        .unwrap();
        assert_eq!(*counters.lock().unwrap(), (4 * (1024 * 1024 + 17), 4));
        let raw: String =
            f.db.read(|c| {
                Ok(c.query_row(
                    "SELECT body FROM pack_install_progress WHERE server_id=?",
                    [f.db.server_id()],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        let saved: PackInstallProgress = serde_json::from_str(&raw).unwrap();
        assert_eq!(saved.bytes_completed, 4 * (1024 * 1024 + 17));
        assert_eq!((saved.completed, saved.total), (4, 4));
    }
    #[test]
    fn transfer_progress_is_cumulative_and_readable_after_workspace_reopen() {
        use std::io::Write;
        let f = super::super::tests::Fixture::new();
        let progress = Preparation {
            db: f.db.clone(),
            job: "transfer-plan".into(),
        };
        let block = vec![0; 1024 * 1024];
        let mut first = TransferProgress {
            writer: std::io::sink(),
            progress: &progress,
            file: 0,
            total: 2,
            bytes: 0,
            reported: 0,
        };
        first.write_all(&block).unwrap();
        let mut second = TransferProgress {
            writer: std::io::sink(),
            progress: &progress,
            file: 1,
            total: 2,
            bytes: first.bytes,
            reported: first.bytes,
        };
        second.write_all(&block).unwrap();
        let _reconnected = PackWorkspace::open(&f.db).unwrap();
        let raw: String =
            f.db.read(|c| {
                Ok(c.query_row(
                    "SELECT body FROM pack_install_progress WHERE server_id=?",
                    [f.db.server_id()],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        let saved: PackInstallProgress = serde_json::from_str(&raw).unwrap();
        assert_eq!(saved.bytes_completed, 2 * 1024 * 1024);
        assert_eq!(
            (saved.stage.as_str(), saved.completed, saved.total),
            ("download_verify", 1, 2)
        );
    }
    #[test]
    fn metadata_review_defers_even_client_only_provider_payloads() {
        let f = super::super::tests::Fixture::new();
        let game = f.temp.path().join("game");
        std::fs::create_dir_all(&game).unwrap();
        let files = FileBrowser::open(f.db.clone(), &game, &[]).unwrap();
        let releases = super::super::super::PackReleases::open(&f.db).unwrap();
        let mut manifest = f.manifest();
        manifest.loader = ClientLoader::Fabric;
        manifest.loader_version = Some("0.16.10".into());
        manifest.entries.push(PackEntry {
            artifact_sha512: None,
            id: "client-only".into(),
            kind: EntryKind::Mod,
            path: "mods/client.jar".into(),
            required: true,
            environment: Environment {
                client: Side::Required,
                server: Side::Unsupported,
            },
            source: EntrySource::Provider {
                provider: "modrinth".into(),
                project_id: "not-a-real-project".into(),
                version_id: "not-a-real-version".into(),
            },
        });
        let draft = f
            .workspace
            .write(
                &f.subject,
                "1.21.1",
                "client-only-draft",
                &DraftWrite {
                    expected_revision: "0".into(),
                    manifest,
                },
            )
            .unwrap();
        let plan = f
            .workspace
            .install_plan(
                &f.subject,
                "1.21.1",
                Some("fabric"),
                &PackInstallRequest {
                    analyze: false,
                    source: InstallSource::Draft {
                        revision: draft.revision,
                    },
                },
                &files,
                &releases,
                &content::UreqProviderClient::new(None),
            )
            .unwrap();
        assert!(plan.valid);
        assert!(plan.files.is_empty());
        assert!(
            !plan
                .warnings
                .iter()
                .any(|warning| warning.code == "client_delivery_unavailable")
        );
        let body: String =
            f.db.read(|c| {
                Ok(c.query_row(
                    "SELECT body FROM pack_install_plans WHERE id=?",
                    [&plan.plan_id],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        let stored: Stored = serde_json::from_str(&body).unwrap();
        assert!(
            stored.client_archive.is_none(),
            "review must never capture client payloads"
        );
    }
    #[test]
    fn automatic_install_keeps_conflicts_without_choices_and_persists_decisions() {
        let f = super::super::tests::Fixture::new();
        let game = f.temp.path().join("game");
        std::fs::create_dir_all(game.join("config")).unwrap();
        std::fs::write(game.join("config/user.json"), b"local").unwrap();
        let draft = f
            .workspace
            .write(
                &f.subject,
                "1.21.1",
                "draft",
                &DraftWrite {
                    expected_revision: "0".into(),
                    manifest: f.manifest(),
                },
            )
            .unwrap();
        let draft = f
            .workspace
            .file_mutate(
                &f.subject,
                "1.21.1",
                "override",
                &FileMutation {
                    expected_revision: draft.revision,
                    change: FileOperation::Write {
                        root: "overrides".into(),
                        path: "config/user.json".into(),
                        content_base64: STANDARD.encode(b"incoming"),
                    },
                },
            )
            .unwrap();
        let files = FileBrowser::open(f.db.clone(), &game, &[]).unwrap();
        let releases = super::super::super::PackReleases::open(&f.db).unwrap();
        let plan = f
            .workspace
            .install_plan(
                &f.subject,
                "1.21.1",
                Some("vanilla"),
                &PackInstallRequest {
                    analyze: false,
                    source: InstallSource::Draft {
                        revision: draft.revision,
                    },
                },
                &files,
                &releases,
                &content::UreqProviderClient::new(None),
            )
            .unwrap();
        assert!(plan.files[0].conflict.is_some());
        // This is the mode retained by a provider manifest plan and by its worker analysis.
        f.db.write(|c| {
            let raw: String = c.query_row(
                "SELECT body FROM pack_install_plans WHERE id=?",
                [&plan.plan_id],
                |r| r.get(0),
            )?;
            let mut stored: Stored = serde_json::from_str(&raw).unwrap();
            stored.automatic = true;
            c.execute(
                "UPDATE pack_install_plans SET body=? WHERE id=?",
                params![serde_json::to_string(&stored).unwrap(), plan.plan_id],
            )?;
            Ok(())
        })
        .unwrap();
        let input = PackInstallApply {
            acknowledge_warnings: false,
            acknowledge_software_switch: false,
            plan_id: plan.plan_id,
            confirmation_token: plan.confirmation_token,
            choices: Vec::new(),
            set_as_modpack: false,
        };
        let result = f
            .workspace
            .install_apply(
                &f.subject,
                "1.21.1",
                Some("vanilla"),
                "install",
                &input,
                &files,
            )
            .unwrap();
        assert_eq!(
            std::fs::read(game.join("config/user.json")).unwrap(),
            b"local"
        );
        assert!(
            result
                .decisions
                .iter()
                .any(|d| d == "keep:config/user.json")
        );
        let replay = PackWorkspace::open(&f.db)
            .unwrap()
            .install_apply(
                &f.subject,
                "1.21.1",
                Some("vanilla"),
                "install",
                &input,
                &files,
            )
            .unwrap();
        assert_eq!(replay.decisions, result.decisions);
    }
    #[test]
    fn unusual_data_is_reviewable_but_executable_and_escape_rules_are_hard() {
        assert!(validate_game_path("licenses/notice.pdf").is_ok());
        assert!(validate_game_path("mods/mod.jar").is_ok());
        for (path, expected) in [
            ("../outside.jar", "safe_relative_path"),
            ("config/run.exe", "executable_directory"),
            (".vesta/identity", "protected_server_control_file"),
        ] {
            match validate_game_path(path).unwrap_err() {
                ReleaseError::Refusal { rule, item, .. } => {
                    assert_eq!(rule, expected);
                    assert_eq!(item, path);
                }
                other => panic!("missing issue: {other:?}"),
            }
        }
        let warning: InstallWarning = "unusual_content_directory:licenses/notice.pdf"
            .to_string()
            .into();
        assert_eq!(warning.item, "licenses/notice.pdf");
        let json = serde_json::to_value(warning).unwrap();
        assert_eq!(json["code"], "unusual_content_directory");
        assert_eq!(json["rule"], "unusual_content_directory");
    }
}

#[cfg(test)]
mod artifact_pin_tests {
    use super::*;
    #[test]
    fn pinned_datapack_retains_safe_renamed_disabled_filename() {
        let mut entry:PackEntry=serde_json::from_value(serde_json::json!({"id":"disabled","kind":"datapack","path":"datapacks/local-name.zip.disabled","artifact_sha512":"a".repeat(128),"required":true,"environment":{"client":"required","server":"required"},"source":{"type":"provider","provider":"modrinth","project_id":"project","version_id":"version"}})).unwrap();
        let source = content::ResolvedSource {
            provider: Provider::Modrinth,
            filename: "original.zip".into(),
            download_url: "https://cdn.modrinth.com/data/project/versions/version/original.zip"
                .into(),
            expected_size: None,
            expected_hash: content::ExpectedHash::Sha512("a".repeat(128)),
        };
        assert_eq!(
            provider_datapack_destination(&entry, &source),
            "datapacks/local-name.zip.disabled"
        );
        entry.path = "datapacks/renamed.zip".into();
        assert_eq!(
            provider_datapack_destination(&entry, &source),
            "datapacks/renamed.zip"
        );
        entry.artifact_sha512 = None;
        assert_eq!(
            provider_datapack_destination(&entry, &source),
            "datapacks/original.zip"
        );
    }
    #[test]
    fn deferred_pin_rejects_changed_identity_filename_and_digest() {
        let reference = ContentProvider {
            provider: "modrinth".into(),
            project_id: "project".into(),
            version_id: "version".into(),
        };
        let mut source = content::ResolvedSource {
            provider: Provider::Modrinth,
            filename: "real.jar".into(),
            download_url: "https://cdn.modrinth.com/data/project/versions/version/real.jar".into(),
            expected_size: None,
            expected_hash: content::ExpectedHash::Sha512("a".repeat(128)),
        };
        let pin = ArtifactPin {
            reference: reference.clone(),
            sha512: Some("a".repeat(128)),
            filename: source.filename.clone(),
            expected_hash: format!("{:?}", source.expected_hash),
        };
        pin.check(&reference, &source).unwrap();
        source.provider = Provider::Curseforge;
        assert!(pin.check(&reference, &source).is_err());
        source.provider = Provider::Modrinth;
        let mut changed = reference.clone();
        changed.project_id = "other-project".into();
        assert!(pin.check(&changed, &source).is_err());
        changed = reference.clone();
        changed.version_id = "other-version".into();
        assert!(pin.check(&changed, &source).is_err());
        source.filename = "other.jar".into();
        assert!(pin.check(&reference, &source).is_err());
        source.filename = "real.jar".into();
        source.expected_hash = content::ExpectedHash::Sha512("b".repeat(128));
        assert!(pin.check(&reference, &source).is_err());
    }
}
