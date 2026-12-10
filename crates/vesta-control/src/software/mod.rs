//! Owner-only, provider-pinned software switching. Transport authentication is
//! external; canonical owner/capability checks are repeated here on every request.
//! Downloads never run on the urgent lifecycle worker. Activation never stops or
//! starts Minecraft, and an ambiguous activation blocks starts until rollback.
pub(crate) mod catalogue_store;
pub(crate) mod created;
mod custom;
mod model;
mod runtime;
mod store;
mod v1;
mod worker;
pub use custom::{CustomJarPlan, CustomJarRequest};
pub use model::{
    ApplyRequest, Installation, JavaSwitch, Job, PlanRequest, PreparedPlan, PreparedRollback,
    Result, RollbackRequest, SoftwareError, Status,
};
pub use runtime::{RuntimeHooks, StoppedGuard};
pub use v1::{ApplyError as PlanApplyError, Change, JarSource, ReviewedPlan, UploadedJar};

use crate::{identity::Subject, operations::ConfirmationToken};
use model::StoredLaunch;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, VecDeque},
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
};
use tokio::sync::Semaphore;
use vesta_server_install::{
    Acknowledgments, Approval, InstallPlan, ServerInstaller, SilentProgressReporter, Software,
};
use vesta_state::{StateDatabase, audit::AuditLog};

const PLAN_TTL_MS: i64 = 120_000;
const MAX_PLANS: usize = 16;

struct PendingPlan {
    actor: Subject,
    token_hash: String,
    expires: i64,
    revision: u64,
    plan: InstallPlan,
}
struct PendingRollback {
    actor: Subject,
    token_hash: String,
    expires: i64,
    revision: u64,
}
enum WorkKind {
    Pack(Box<PackWork>, Box<crate::packs::workspace::PackInstallPlan>),
    CustomLaunch(Box<StoredLaunch>, bool),
    Apply(Box<InstallPlan>, Option<Approval>, Option<Box<PackWork>>),
    Rollback,
    JavaSelect(PathBuf),
    /// Download a managed runtime; with `true`, then select it like `JavaSelect`.
    JavaDownload(Box<crate::config::HostConfiguration>, u32, bool),
}
/// What a v1 Java selection asks for.
pub enum JavaTarget {
    /// A runtime already on the Host (from the inventory, or an allowed path).
    Select(PathBuf),
    /// A managed runtime of this major version, downloaded first.
    DownloadAndSelect(Box<crate::config::HostConfiguration>, u32),
}
#[derive(Clone)]
pub struct PackWork {
    pub workspace: crate::packs::workspace::PackWorkspace,
    pub files: crate::files::FileBrowser,
    pub input: crate::packs::workspace::PackInstallApply,
    pub key: String,
}
struct Work {
    id: String,
    actor: Subject,
    kind: WorkKind,
}
#[derive(Default)]
struct Queue {
    stop: bool,
    work: VecDeque<Work>,
}
struct Inner {
    db: StateDatabase,
    audit: AuditLog,
    installer: Arc<ServerInstaller>,
    java: PathBuf,
    game: PathBuf,
    runtime: Arc<dyn RuntimeHooks>,
    plans: Mutex<BTreeMap<String, PendingPlan>>,
    rollbacks: Mutex<BTreeMap<String, PendingRollback>>,
    custom_plans: Mutex<BTreeMap<String, custom::PendingCustom>>,
    /// Reviewed v1 plans; each names one of the pending plans above.
    v1_plans: Mutex<Vec<v1::Stored>>,
    query_permit: Semaphore,
    query_waiters: Semaphore,
    queue: Mutex<Queue>,
    wake: Condvar,
    cancel: AtomicBool,
    update_barrier: std::sync::OnceLock<Arc<crate::machine::UpdateBarrier>>,
    /// Where installed Java runtimes are found, so a plan can switch to one that fits.
    java_config: std::sync::OnceLock<crate::config::HostConfiguration>,
    #[cfg(test)]
    completion_probe: Mutex<Option<std::sync::mpsc::Sender<()>>>,
}

/// The owning host keeps this value alive until shutdown. Handle clones do not
/// own the worker lifetime; drop joins admitted work before database shutdown.
pub struct SoftwareService {
    inner: Arc<Inner>,
    worker: Option<JoinHandle<()>>,
}
#[derive(Clone)]
pub struct SoftwareHandle {
    inner: Arc<Inner>,
}

impl SoftwareService {
    /// Trusted local composition only. Roots/Java/current launch never come from
    /// HTTP. Installer base must be separate from game and protected state.
    pub fn open(
        db: StateDatabase,
        installer: Arc<ServerInstaller>,
        java: PathBuf,
        game: PathBuf,
        original_launch_document: String,
        runtime: Arc<dyn RuntimeHooks>,
    ) -> Result<Self> {
        if original_launch_document.is_empty()
            || original_launch_document.len() > 65_536
            || !java.is_absolute()
            || !game.is_absolute()
            || !game.is_dir()
        {
            return Err(SoftwareError::InvalidRequest);
        }
        let game = installer.validate_managed_game(&game)?;
        let original = StoredLaunch {
            warnings: Vec::new(),
            installation: Installation {
                custom_jar: None,
                loader_version: None,
                software: None,
                version: None,
                build: None,
                installation_id: "original".into(),
            },
            document: original_launch_document,
            artifacts: Vec::new(),
        };
        let audit = AuditLog::new(db.clone())?;
        let recovery = store::initialize(&db, &original)?;
        runtime.recovery_block(recovery)?;
        let lease = db.retain_runtime()?;
        let inner = Arc::new(Inner {
            db,
            audit,
            installer,
            java,
            game,
            runtime,
            plans: Mutex::new(BTreeMap::new()),
            rollbacks: Mutex::new(BTreeMap::new()),
            custom_plans: Mutex::new(BTreeMap::new()),
            v1_plans: Mutex::new(Vec::new()),
            query_permit: Semaphore::new(1),
            query_waiters: Semaphore::new(8),
            queue: Mutex::new(Queue::default()),
            wake: Condvar::new(),
            cancel: AtomicBool::new(false),
            update_barrier: std::sync::OnceLock::new(),
            java_config: std::sync::OnceLock::new(),
            #[cfg(test)]
            completion_probe: Mutex::new(None),
        });
        let owned = inner.clone();
        let worker = std::thread::Builder::new()
            .name("vesta-software".into())
            .spawn(move || {
                let _lease = lease;
                worker::run(owned);
            })
            .map_err(|_| SoftwareError::RuntimeUnavailable)?;
        Ok(Self {
            inner,
            worker: Some(worker),
        })
    }
    /// Lets plans look for an installed Java that fits when the selected one doesn't.
    pub fn set_java_config(&self, config: crate::config::HostConfiguration) {
        let _ = self.inner.java_config.set(config);
    }
    pub fn set_update_barrier(&self, barrier: Arc<crate::machine::UpdateBarrier>) {
        let _ = self.inner.update_barrier.set(barrier);
    }

    /// Close admission and request cancellation at installer safe boundaries.
    /// Activation already in progress retains its normal transaction/recovery path.
    pub fn request_shutdown(&self) {
        self.inner.cancel.store(true, Ordering::Release);
        self.inner.query_permit.close();
        self.inner.query_waiters.close();
        // Never wait behind a queue owner doing a database admission. The
        // atomic cancellation gate also closes admission and wakes the worker.
        if let Ok(mut queue) = self.inner.queue.try_lock() {
            queue.stop = true;
        }
        self.inner.wake.notify_all();
    }
    /// Observation only; callers retain this owner until its thread has returned.
    pub fn is_shutdown_complete(&self) -> bool {
        self.worker.as_ref().is_none_or(JoinHandle::is_finished)
    }

    pub fn handle(&self) -> SoftwareHandle {
        SoftwareHandle {
            inner: self.inner.clone(),
        }
    }
}
impl Drop for SoftwareService {
    fn drop(&mut self) {
        self.request_shutdown();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl SoftwareHandle {
    pub(crate) fn pack_install_target_in(
        c: &rusqlite::Connection,
    ) -> crate::packs::workspace::Result<Option<Installation>> {
        if Self::pack_target_in(c)?.is_none() {
            return Ok(None);
        }
        Ok(Some(
            store::state(c)
                .map_err(|_| crate::packs::PackError::Unavailable)?
                .current
                .installation,
        ))
    }

    pub(crate) fn pack_target_in(
        c: &rusqlite::Connection,
    ) -> crate::packs::workspace::Result<Option<(i64, Option<String>)>> {
        let exists:bool=c.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='software_state')",[],|r|r.get(0))?;
        if !exists {
            return Ok(None);
        }
        let state = store::state(c).map_err(|_| crate::packs::PackError::Unavailable)?;
        Ok(Some((
            state.revision as i64,
            state.current.installation.version,
        )))
    }
    /// Non-secret target facts for content capability projection; no launch document.
    pub fn content_target(&self) -> Result<(Option<String>, Option<String>)> {
        self.inner
            .db
            .read_with(|tx| -> Result<_> {
                let current = store::state(tx.connection())?.current.installation;
                let family = current
                    .software
                    .map(|v| serde_json::to_value(v).map_err(|_| SoftwareError::StateUnavailable))
                    .transpose()?
                    .and_then(|v| v.as_str().map(str::to_owned));
                Ok((family, current.version))
            })
            .map_err(Into::into)
    }
    pub fn selected_java_path(&self, subject: &Subject) -> Result<PathBuf> {
        self.authorize(subject)?;
        self.inner
            .db
            .read_with(|tx| -> Result<_> {
                let state = store::state(tx.connection())?;
                let tree: toml::Value = toml::from_str(&state.current.document)
                    .map_err(|_| SoftwareError::StateUnavailable)?;
                Ok(tree
                    .get("launch")
                    .and_then(|v| v.get("java-command").or_else(|| v.get("executable")))
                    .and_then(toml::Value::as_str)
                    .map(PathBuf::from)
                    .unwrap_or_else(|| self.inner.java.clone()))
            })
            .map_err(Into::into)
    }
    pub fn java_job(
        &self,
        subject: &Subject,
        path: Option<PathBuf>,
        download: Option<(crate::config::HostConfiguration, u32)>,
        key: &str,
    ) -> Result<Job> {
        self.java_job_inner(subject, path, download, key, None, false)
    }
    /// The v1 `PUT java`: select a runtime, or download a managed one and
    /// then select it, but only while the software is still at
    /// `expected_revision` (checked in the admission transaction;
    /// `RevisionConflict` otherwise). A selection runs at that revision too.
    pub fn java_select_v1(
        &self,
        subject: &Subject,
        target: JavaTarget,
        expected_revision: u64,
        key: &str,
    ) -> Result<Job> {
        match target {
            JavaTarget::Select(path) => self.java_job_inner(
                subject,
                Some(path),
                None,
                key,
                Some(expected_revision),
                false,
            ),
            JavaTarget::DownloadAndSelect(config, major) => self.java_job_inner(
                subject,
                None,
                Some((*config, major)),
                key,
                Some(expected_revision),
                true,
            ),
        }
    }
    fn java_job_inner(
        &self,
        subject: &Subject,
        path: Option<PathBuf>,
        download: Option<(crate::config::HostConfiguration, u32)>,
        key: &str,
        expected_revision: Option<u64>,
        select_after: bool,
    ) -> Result<Job> {
        self.authorize(subject)?;
        valid_key(key)?;
        let major = download.as_ref().map(|(_, m)| m);
        // The old routes keep their request hash, so a request retried
        // across an upgrade still finds its job.
        let request = if expected_revision.is_none() && !select_after {
            serde_json::json!(["java", path, major])
        } else {
            serde_json::json!(["java", path, major, expected_revision, select_after])
        };
        let request_hash = hash(request.to_string().as_bytes());
        let mut queue = self
            .inner
            .queue
            .lock()
            .map_err(|_| SoftwareError::StateUnavailable)?;
        if queue.stop || self.inner.cancel.load(Ordering::Acquire) {
            return Err(SoftwareError::RuntimeUnavailable);
        }
        let (job, created) = self.inner.db.write_with(|tx| -> Result<_> {
            let c = tx.connection();
            store::authorize(c, &self.inner.db, subject)?;
            if let Some(existing) = store::existing(c, subject, key, &request_hash)? {
                return Ok((existing, false));
            }
            let state = store::state(c)?;
            if state.recovery {
                return Err(SoftwareError::RecoveryRequired);
            }
            if expected_revision.is_some_and(|expected| expected != state.revision) {
                return Err(SoftwareError::RevisionConflict);
            }
            Ok((
                store::admit(
                    c,
                    &self.inner.db,
                    &self.inner.audit,
                    subject,
                    if path.is_some() {
                        "java_select"
                    } else {
                        "java_download"
                    },
                    key,
                    &request_hash,
                    state.revision,
                )?,
                true,
            ))
        })?;
        if created {
            let kind = match (path, download) {
                (Some(path), None) => WorkKind::JavaSelect(path),
                (None, Some((c, m))) => WorkKind::JavaDownload(Box::new(c), m, select_after),
                _ => return Err(SoftwareError::InvalidRequest),
            };
            queue.work.push_back(Work {
                id: job.id.clone(),
                actor: subject.clone(),
                kind,
            });
            self.inner.wake.notify_one();
        }
        Ok(job)
    }

    /// Record what a host server creation installed before this server's
    /// software service first opened: the trusted launch document is already the
    /// current one, so only the installation facts (software, versions and
    /// verified artifacts) are filled in. Accepted only on a fresh service
    /// (revision 0, no jobs, still the anonymous `original` installation) and
    /// only for that exact document; anything else is a conflict.
    pub(crate) fn record_created_installation(
        &self,
        subject: &Subject,
        installation: Installation,
        artifacts: Vec<vesta_server_install::ManagedArtifact>,
    ) -> Result<()> {
        if installation.software.is_none()
            || installation.version.is_none()
            || installation.custom_jar.is_some()
            || installation.installation_id == "original"
        {
            return Err(SoftwareError::InvalidRequest);
        }
        let queue = self
            .inner
            .queue
            .lock()
            .map_err(|_| SoftwareError::StateUnavailable)?;
        if queue.stop || self.inner.cancel.load(Ordering::Acquire) || !queue.work.is_empty() {
            return Err(SoftwareError::RevisionConflict);
        }
        self.inner.db.write_with(|tx| -> Result<()> {
            let c = tx.connection();
            store::authorize(c, &self.inner.db, subject)?;
            let state = store::state(c)?;
            let jobs: i64 = c.query_row("SELECT count(*) FROM software_jobs", [], |r| r.get(0))?;
            let current = &state.current.installation;
            if current == &installation {
                return Ok(());
            }
            if state.revision != 0
                || state.recovery
                || state.previous.is_some()
                || jobs != 0
                || current.installation_id != "original"
                || current.software.is_some()
            {
                return Err(SoftwareError::RevisionConflict);
            }
            let recorded = model::StoredLaunch {
                warnings: Vec::new(),
                installation,
                document: state.current.document.clone(),
                artifacts,
            };
            c.execute(
                "UPDATE software_state SET current_launch=? WHERE singleton=1 AND revision=0",
                [store::encode(&recorded)?],
            )?;
            store::audit(
                c,
                &self.inner.audit,
                subject,
                "software.record_created",
                &recorded.installation.installation_id,
                "success",
            )
        })?;
        drop(queue);
        Ok(())
    }

    fn authorize(&self, subject: &Subject) -> Result<()> {
        self.inner
            .db
            .read_with(|tx| store::authorize(tx.connection(), &self.inner.db, subject))
            .map_err(Into::into)
    }
    pub fn status(&self, subject: &Subject) -> Result<Status> {
        self.inner
            .db
            .read_with(|tx| -> Result<_> {
                store::authorize(tx.connection(), &self.inner.db, subject)?;
                let s = store::state(tx.connection())?;
                Ok(Status {
                    available: true,
                    unavailable_reason: None,
                    revision: s.revision,
                    current: s.current.installation,
                    previous_restorable: s
                        .previous
                        .as_ref()
                        .is_some_and(|p| !p.artifacts.is_empty()),
                    previous: s.previous.map(|p| p.installation),
                    recovery_required: s.recovery,
                    catalog: Software::ALL
                        .into_iter()
                        .map(Software::descriptor)
                        .collect(),
                })
            })
            .map_err(Into::into)
    }
    pub fn jobs(&self, subject: &Subject) -> Result<Vec<Job>> {
        self.inner
            .db
            .read_with(|tx| -> Result<_> {
                store::authorize(tx.connection(), &self.inner.db, subject)?;
                store::jobs(tx.connection())
            })
            .map_err(Into::into)
    }
    /// Demand-only metadata query; call on a non-urgent async/background executor.
    /// Exactly one query/plan may use provider/Java resources for this service.
    pub async fn versions(&self, subject: &Subject, software: Software) -> Result<Vec<String>> {
        self.catalogue(
            subject,
            self.inner
                .installer
                .versions(software, &SilentProgressReporter),
        )
        .await
    }
    pub async fn releases(
        &self,
        subject: &Subject,
        software: Software,
        version: &str,
    ) -> Result<Vec<vesta_server_install::SoftwareRelease>> {
        self.catalogue(
            subject,
            self.inner
                .installer
                .releases(software, version, &SilentProgressReporter),
        )
        .await
    }
    async fn catalogue<T>(
        &self,
        subject: &Subject,
        query: impl std::future::Future<Output = vesta_server_install::Result<T>>,
    ) -> Result<T> {
        self.authorize(subject)?;
        let waiting = self
            .inner
            .query_waiters
            .try_acquire()
            .map_err(|_| SoftwareError::Busy)?;
        let result = tokio::time::timeout(std::time::Duration::from_secs(12), async {
            let _permit = self
                .inner
                .query_permit
                .acquire()
                .await
                .map_err(|_| SoftwareError::Busy)?;
            drop(waiting);
            query.await.map_err(SoftwareError::Install)
        })
        .await
        .map_err(|_| SoftwareError::Install(vesta_server_install::InstallError::Deadline))??;
        self.authorize(subject)?;
        Ok(result)
    }
    pub async fn plan(&self, subject: &Subject, request: PlanRequest) -> Result<PreparedPlan> {
        self.authorize(subject)?;
        validate_request(&request)?;
        let _permit = self
            .inner
            .query_permit
            .try_acquire()
            .map_err(|_| SoftwareError::Busy)?;
        let before = self.status(subject)?;
        if before.recovery_required {
            return Err(SoftwareError::RecoveryRequired);
        }
        let selection = vesta_server_install::Selection {
            version: Some(request.version),
            build: request.build,
            loader_version: request.loader_version,
            experimental: request.experimental,
        };
        let selected = self.selected_java_path(subject)?;
        let mut plan = self
            .inner
            .installer
            .plan_preview(
                request.software,
                &selection,
                &selected,
                &SilentProgressReporter,
            )
            .await?;
        // A version change can need a different Java. When the selected one can't run
        // it but an installed runtime of the required major can, plan with that one:
        // applying the plan then switches the server's Java with the software.
        let mut java_switch = None;
        if !plan.runtime_compatible()
            && let Some(runtime) = self
                .installed_java(&selected, plan.java_requirement().major)
                .await
        {
            let retry = self
                .inner
                .installer
                .plan_preview(
                    request.software,
                    &selection,
                    std::path::Path::new(&runtime.path),
                    &SilentProgressReporter,
                )
                .await?;
            if retry.runtime_compatible() {
                java_switch = Some(JavaSwitch {
                    from_major: plan.selected_java_major(),
                    major: runtime.major,
                    version: runtime.version,
                    vendor: runtime.vendor,
                    managed: runtime.managed,
                });
                plan = retry;
            }
        }
        let after = self.status(subject)?;
        if after.revision != before.revision || after.recovery_required {
            return Err(SoftwareError::RevisionConflict);
        }
        let token = ConfirmationToken::random().map_err(|_| SoftwareError::RuntimeUnavailable)?;
        let now = self.inner.db.clock().millis();
        let expires = now
            .checked_add(PLAN_TTL_MS)
            .ok_or(SoftwareError::StateUnavailable)?;
        let id = uuid::Uuid::new_v4().to_string();
        let response = PreparedPlan {
            plan_id: id.clone(),
            confirmation_token: token.expose_secret().into(),
            expires_at_ms: expires,
            expected_revision: after.revision,
            software: plan.software(),
            version: plan.version().into(),
            build: plan.build(),
            loader_version: plan.loader_version().map(str::to_owned),
            java: plan.java_requirement().clone(),
            java_compatible: plan.runtime_compatible(),
            selected_java_major: plan.selected_java_major(),
            managed_download_major: (!plan.runtime_compatible())
                .then_some(plan.java_requirement().major),
            java_switch,
            warnings: plan.warnings().to_vec(),
            risks: vec![
                "review_backup_before_switch",
                "world_downgrade_not_supported",
                "mods_plugins_and_dimensions_may_be_incompatible",
            ],
        };
        if !response.java_compatible {
            return Ok(response);
        }
        let mut plans = self
            .inner
            .plans
            .lock()
            .map_err(|_| SoftwareError::StateUnavailable)?;
        plans.retain(|_, p| p.expires > now);
        if plans.len() >= MAX_PLANS
            || plans
                .values()
                .map(|p| p.plan.retained_metadata_bytes())
                .sum::<usize>()
                .saturating_add(plan.retained_metadata_bytes())
                > 32 * 1024 * 1024
        {
            return Err(SoftwareError::Busy);
        }
        plans.insert(
            id,
            PendingPlan {
                actor: subject.clone(),
                token_hash: token.hash().to_string(),
                expires,
                revision: after.revision,
                plan,
            },
        );
        Ok(response)
    }

    pub fn apply(&self, subject: &Subject, request: ApplyRequest) -> Result<Job> {
        self.apply_inner(subject, request, None, None)
    }
    fn apply_inner(
        &self,
        subject: &Subject,
        request: ApplyRequest,
        pack: Option<Box<PackWork>>,
        binding: Option<String>,
    ) -> Result<Job> {
        self.authorize(subject)?;
        valid_key(&request.idempotency_key)?;
        if request.plan_id.len() != 36 || request.confirmation_token.len() > 128 {
            return Err(SoftwareError::InvalidRequest);
        }
        let token_hash = hash(request.confirmation_token.as_bytes());
        let request_hash = hash(
            serde_json::json!([
                "apply",
                request.plan_id,
                token_hash,
                request.acknowledge_warnings,
                request.acknowledge_legacy_checksum
            ])
            .to_string()
            .as_bytes(),
        );
        let request_hash = binding.unwrap_or(request_hash);
        // Serialize admission with worker wake publication and service shutdown.
        let mut queue = self
            .inner
            .queue
            .lock()
            .map_err(|_| SoftwareError::StateUnavailable)?;
        if queue.stop || self.inner.cancel.load(Ordering::Acquire) {
            return Err(SoftwareError::RuntimeUnavailable);
        }
        if let Some(existing) = self.inner.db.read_with(|tx| -> Result<_> {
            store::authorize(tx.connection(), &self.inner.db, subject)?;
            store::existing(
                tx.connection(),
                subject,
                &request.idempotency_key,
                &request_hash,
            )
        })? {
            return Ok(existing);
        }
        let mut plans = self
            .inner
            .plans
            .lock()
            .map_err(|_| SoftwareError::StateUnavailable)?;
        let candidate = plans
            .get(&request.plan_id)
            .ok_or(SoftwareError::PlanExpired)?;
        if candidate.actor != *subject {
            return Err(SoftwareError::ConfirmationInvalid);
        }
        let candidate = plans
            .remove(&request.plan_id)
            .ok_or(SoftwareError::PlanExpired)?;
        if candidate.expires <= self.inner.db.clock().millis() {
            return Err(SoftwareError::PlanExpired);
        }
        use subtle::ConstantTimeEq;
        if !bool::from(candidate.token_hash.as_bytes().ct_eq(token_hash.as_bytes())) {
            return Err(SoftwareError::ConfirmationInvalid);
        }
        let approval = Approval::review(
            &candidate.plan,
            Acknowledgments {
                warnings: request.acknowledge_warnings,
                legacy_checksum: request.acknowledge_legacy_checksum,
            },
        )?;
        let job = self.inner.db.write_with(|tx| -> Result<_> {
            let c = tx.connection();
            store::authorize(c, &self.inner.db, subject)?;
            if let Some(existing) =
                store::existing(c, subject, &request.idempotency_key, &request_hash)?
            {
                return Ok(existing);
            }
            let s = store::state(c)?;
            if s.recovery {
                return Err(SoftwareError::RecoveryRequired);
            }
            if s.revision != candidate.revision {
                return Err(SoftwareError::RevisionConflict);
            }
            let job = store::admit(
                c,
                &self.inner.db,
                &self.inner.audit,
                subject,
                "apply",
                &request.idempotency_key,
                &request_hash,
                s.revision,
            )?;
            if pack.is_some() {
                c.execute(
                    "DELETE FROM pack_install_result WHERE server_id=?",
                    [self.inner.db.server_id()],
                )?;
                c.execute(
                    "INSERT OR REPLACE INTO pack_install_job VALUES(?,?)",
                    rusqlite::params![self.inner.db.server_id(), job.id],
                )?;
            }
            Ok(job)
        })?;
        queue.work.push_back(Work {
            id: job.id.clone(),
            actor: subject.clone(),
            kind: WorkKind::Apply(Box::new(candidate.plan), Some(approval), pack),
        });
        self.inner.wake.notify_one();
        Ok(job)
    }

    pub async fn apply_pack(&self, subject: &Subject, pack: PackWork) -> Result<Job> {
        self.authorize(subject)?;
        let binding = hash(
            serde_json::to_string(&pack.input)
                .map_err(|_| SoftwareError::InvalidRequest)?
                .as_bytes(),
        );
        // Serialize the read/review/admit sequence for pack-only jobs. Otherwise
        // simultaneous retries can both miss the durable key, and the second
        // request sees Busy (or an already consumed plan) rather than its job.
        // This guard is dropped before any asynchronous software planning below.
        let target = {
            let mut queue = self
                .inner
                .queue
                .lock()
                .map_err(|_| SoftwareError::StateUnavailable)?;
            if let Some(job) = self.inner.db.read_with(|t| {
                store::authorize(t.connection(), &self.inner.db, subject)?;
                store::existing(t.connection(), subject, &pack.key, &binding)
            })? {
                return Ok(job);
            }
            let target = pack
                .workspace
                .install_switch_review(subject, &pack.input)
                .map_err(|_| SoftwareError::ConfirmationInvalid)?;
            if !target.software_switch_required {
                if queue.stop || self.inner.cancel.load(Ordering::Acquire) {
                    return Err(SoftwareError::RuntimeUnavailable);
                }
                let job = self.inner.db.write_with(|tx| -> Result<Job> {
                    let c = tx.connection();
                    store::authorize(c, &self.inner.db, subject)?;
                    let state = store::state(c)?;
                    if state.recovery {
                        return Err(SoftwareError::RecoveryRequired);
                    }
                    let job = store::admit(
                        c,
                        &self.inner.db,
                        &self.inner.audit,
                        subject,
                        "apply",
                        &pack.key,
                        &binding,
                        state.revision,
                    )?;
                    c.execute(
                        "DELETE FROM pack_install_result WHERE server_id=?",
                        [self.inner.db.server_id()],
                    )?;
                    c.execute(
                        "INSERT OR REPLACE INTO pack_install_job VALUES(?,?)",
                        rusqlite::params![self.inner.db.server_id(), job.id],
                    )?;
                    Ok(job)
                })?;
                queue.work.push_back(Work {
                    id: job.id.clone(),
                    actor: subject.clone(),
                    kind: WorkKind::Pack(Box::new(pack), Box::new(target)),
                });
                self.inner.wake.notify_one();
                return Ok(job);
            }
            target
        };
        let before = self.status(subject)?;
        if let Some(switch) = &target.software_switch {
            let current = &before.current;
            let family = current.software.and_then(|v| {
                serde_json::to_value(v)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_owned))
            });
            if family.as_deref().is_some_and(|v| v != switch.from.software)
                || current
                    .version
                    .as_deref()
                    .is_some_and(|v| v != switch.from.minecraft_version)
                || current.loader_version != switch.from.loader_version
            {
                return Err(SoftwareError::RevisionConflict);
            }
        }
        let legacy_checksum = pack_checksum_acknowledged(&target.warnings, &pack.input);
        let request = PlanRequest {
            software: serde_json::from_value(serde_json::json!(target.software))
                .map_err(|_| SoftwareError::InvalidRequest)?,
            version: target.minecraft_version,
            loader_version: target.loader_version,
            build: None,
            experimental: false,
        };
        let mut prepared = self.plan(subject, request.clone()).await?;
        // The pack moves to a Minecraft version no installed Java runs: download the
        // managed runtime it needs (never selected on its own), then plan again, which
        // switches the server to it with the software.
        if !prepared.java_compatible
            && let (Some(major), Some(config)) = (
                prepared.managed_download_major,
                self.inner.java_config.get(),
            )
        {
            crate::java::download(config, major).await?;
            prepared = self.plan(subject, request).await?;
        }
        if prepared.expected_revision != before.revision {
            return Err(SoftwareError::RevisionConflict);
        }
        // Still no Java for it (no download for this platform, or it didn't probe):
        // say so, rather than failing on a plan that was never kept.
        if !prepared.java_compatible {
            return Err(SoftwareError::PackFailure("pack_java_unavailable"));
        }
        self.apply_inner(
            subject,
            ApplyRequest {
                plan_id: prepared.plan_id,
                confirmation_token: prepared.confirmation_token,
                idempotency_key: pack.key.clone(),
                acknowledge_warnings: true,
                acknowledge_legacy_checksum: legacy_checksum,
            },
            Some(Box::new(pack)),
            Some(binding),
        )
    }
    /// The installed runtime to switch to for a required major (managed first), if the
    /// host's Java locations are known and one probes successfully.
    async fn installed_java(
        &self,
        selected: &std::path::Path,
        major: u32,
    ) -> Option<crate::java::JavaRuntime> {
        let config = self.inner.java_config.get()?;
        let inventory = crate::java::inventory(config, selected).await.ok()?;
        crate::java::select_compatible(&inventory.runtimes, major).cloned()
    }
    pub fn prepare_rollback(
        &self,
        subject: &Subject,
        expected_revision: u64,
    ) -> Result<PreparedRollback> {
        let status = self.status(subject)?;
        if status.revision != expected_revision {
            return Err(SoftwareError::RevisionConflict);
        }
        let target = status.previous.ok_or(SoftwareError::PreviousUnavailable)?;
        self.inner.db.read_with(|tx| -> Result<()> {
            let state = store::state(tx.connection())?;
            if state.revision != expected_revision {
                return Err(SoftwareError::RevisionConflict);
            }
            let previous = state.previous.ok_or(SoftwareError::PreviousUnavailable)?;
            if previous.artifacts.is_empty() && !state.recovery {
                return Err(SoftwareError::PreviousUnavailable);
            }
            Ok(())
        })?;
        let token = ConfirmationToken::random().map_err(|_| SoftwareError::RuntimeUnavailable)?;
        let now = self.inner.db.clock().millis();
        let expires = now
            .checked_add(PLAN_TTL_MS)
            .ok_or(SoftwareError::StateUnavailable)?;
        let id = uuid::Uuid::new_v4().to_string();
        let mut plans = self
            .inner
            .rollbacks
            .lock()
            .map_err(|_| SoftwareError::StateUnavailable)?;
        plans.retain(|_, p| p.expires > now);
        if plans.len() >= MAX_PLANS {
            return Err(SoftwareError::Busy);
        }
        plans.insert(
            id.clone(),
            PendingRollback {
                actor: subject.clone(),
                token_hash: token.hash().to_string(),
                expires,
                revision: expected_revision,
            },
        );
        Ok(PreparedRollback {
            plan_id: id,
            confirmation_token: token.expose_secret().into(),
            expires_at_ms: expires,
            expected_revision,
            target,
            risks: vec![
                "rollback_does_not_restore_world_data",
                "review_backup_before_world_downgrade",
            ],
        })
    }

    pub fn rollback(&self, subject: &Subject, request: RollbackRequest) -> Result<Job> {
        self.authorize(subject)?;
        valid_key(&request.idempotency_key)?;
        if !request.confirm || request.plan_id.len() != 36 || request.confirmation_token.len() > 128
        {
            return Err(SoftwareError::ConfirmationInvalid);
        }
        let token_hash = hash(request.confirmation_token.as_bytes());
        let request_hash = hash(
            serde_json::json!([
                "rollback",
                request.expected_revision,
                request.plan_id,
                token_hash,
                true
            ])
            .to_string()
            .as_bytes(),
        );
        let mut queue = self
            .inner
            .queue
            .lock()
            .map_err(|_| SoftwareError::StateUnavailable)?;
        if queue.stop || self.inner.cancel.load(Ordering::Acquire) {
            return Err(SoftwareError::RuntimeUnavailable);
        }
        if let Some(existing) = self.inner.db.read_with(|tx| -> Result<_> {
            store::authorize(tx.connection(), &self.inner.db, subject)?;
            store::existing(
                tx.connection(),
                subject,
                &request.idempotency_key,
                &request_hash,
            )
        })? {
            return Ok(existing);
        }
        let mut plans = self
            .inner
            .rollbacks
            .lock()
            .map_err(|_| SoftwareError::StateUnavailable)?;
        let plan = plans
            .get(&request.plan_id)
            .ok_or(SoftwareError::PlanExpired)?;
        if plan.actor != *subject {
            return Err(SoftwareError::ConfirmationInvalid);
        }
        let plan = plans
            .remove(&request.plan_id)
            .ok_or(SoftwareError::PlanExpired)?;
        if plan.expires <= self.inner.db.clock().millis() {
            return Err(SoftwareError::PlanExpired);
        }
        use subtle::ConstantTimeEq;
        if plan.revision != request.expected_revision
            || !bool::from(plan.token_hash.as_bytes().ct_eq(token_hash.as_bytes()))
        {
            return Err(SoftwareError::ConfirmationInvalid);
        }
        let (job, fresh) = self.inner.db.write_with(|tx| -> Result<_> {
            let c = tx.connection();
            store::authorize(c, &self.inner.db, subject)?;
            if let Some(existing) =
                store::existing(c, subject, &request.idempotency_key, &request_hash)?
            {
                return Ok((existing, false));
            }
            let s = store::state(c)?;
            if s.revision != request.expected_revision {
                return Err(SoftwareError::RevisionConflict);
            }
            if s.previous.is_none() {
                return Err(SoftwareError::PreviousUnavailable);
            }
            Ok((
                store::admit(
                    c,
                    &self.inner.db,
                    &self.inner.audit,
                    subject,
                    "rollback",
                    &request.idempotency_key,
                    &request_hash,
                    s.revision,
                )?,
                true,
            ))
        })?;
        if fresh {
            queue.work.push_back(Work {
                id: job.id.clone(),
                actor: subject.clone(),
                kind: WorkKind::Rollback,
            });
            self.inner.wake.notify_one();
        }
        Ok(job)
    }
}

fn validate_request(r: &PlanRequest) -> Result<()> {
    fn identifier(s: &str) -> bool {
        !s.is_empty()
            && s.len() <= 64
            && !s.starts_with('.')
            && !s.contains("..")
            && s.bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_' | b'+'))
    }
    if !identifier(&r.version)
        || r.loader_version.as_deref().is_some_and(|s| !identifier(s))
        || r.build == Some(0)
        || !r.software.descriptor().automatic_backend
    {
        Err(SoftwareError::InvalidRequest)
    } else {
        Ok(())
    }
}
fn pack_checksum_acknowledged(
    warnings: &[crate::packs::workspace::InstallWarning],
    input: &crate::packs::workspace::PackInstallApply,
) -> bool {
    input.acknowledge_software_switch
        && input.acknowledge_warnings
        && warnings
            .iter()
            .any(|warning| warning.code == "software_legacy_checksum_review")
}
fn valid_key(key: &str) -> Result<()> {
    // HTTP management binds actor/server/route into this namespaced digest.
    // It is a database key, not a filesystem name.
    if key.strip_prefix("http:").is_some_and(|digest| {
        digest.len() == 64
            && digest
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    }) {
        return Ok(());
    }
    if !(8..=128).contains(&key.len())
        || !key
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
    {
        Err(SoftwareError::InvalidRequest)
    } else {
        Ok(())
    }
}
fn hash(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

#[cfg(test)]
mod tests;
