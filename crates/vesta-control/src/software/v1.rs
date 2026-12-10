//! Reviewed software plans for API v1: plan, then apply exactly that plan.
//!
//! A plan is made once and reviewed by the caller; its digest names what
//! they saw. Applying it needs that digest (the review is the confirmation:
//! there is no separate token on the wire). The plan is bound to the
//! software revision it was made at, so a change in between refuses it as
//! stale. Plans live in memory: short-lived, bounded, lost on restart.
use super::*;
use serde_json::{Value, json};

/// How long an expired plan is remembered, so applying it says it expired.
const KEEP_EXPIRED_MS: i64 = 30 * 60 * 1000;
const PLANS_PER_ACTOR: usize = 4;
const PLANS: usize = 32;

/// What a plan changes.
#[derive(Clone, Debug)]
pub enum Change {
    /// Install a software and version (or another version of any software).
    Install(PlanRequest),
    /// Another version or build of the software the server runs now.
    Update(PlanRequest),
    /// Back to the previous launch.
    Rollback,
    /// Run an owner-chosen server jar.
    CustomJar(JarSource),
    /// Leave a custom jar for the managed software it replaced.
    RestoreManaged,
}
impl Change {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Install(_) => "install",
            Self::Update(_) => "update",
            Self::Rollback => "rollback",
            Self::CustomJar(_) => "customJar",
            Self::RestoreManaged => "restoreManaged",
        }
    }
}

/// Where a custom jar comes from.
#[derive(Clone, Debug)]
pub enum JarSource {
    /// A jar already in the server's folder.
    Path(String),
    /// A finished upload, written to its declared path when the plan applies.
    Upload(UploadedJar),
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UploadedJar {
    pub upload_id: String,
    pub path: String,
    pub size: u64,
    pub sha256: String,
}

/// A plan as the caller reviews it.
pub struct ReviewedPlan {
    pub plan_id: String,
    pub digest: String,
    pub expires_at_ms: i64,
    /// The camelCase review body: `planId`, `digest`, `expiresAt`,
    /// `change`, `revision`, `changes`, `warnings`, `risks`, `applicable`
    /// and `details`.
    pub value: Value,
}

/// Why an apply was refused.
#[derive(Debug)]
pub enum ApplyError<E> {
    Software(SoftwareError),
    /// No such plan for this caller.
    NotFound,
    /// The plan expired; make a new one.
    Expired,
    /// The digest is not this plan's.
    PreconditionFailed,
    /// The software changed since planning; make a new one.
    Stale,
    /// The plan can't run as made (no Java for it).
    NotApplicable,
    /// Writing the uploaded jar failed.
    Commit(E),
}
impl<E> From<SoftwareError> for ApplyError<E> {
    fn from(e: SoftwareError) -> Self {
        match e {
            SoftwareError::RevisionConflict => Self::Stale,
            SoftwareError::PlanExpired => Self::Expired,
            other => Self::Software(other),
        }
    }
}

/// What applying runs, kept with the token of the plan it reviewed.
enum Target {
    Install {
        id: String,
        token: String,
    },
    Rollback {
        id: String,
        token: String,
    },
    Custom {
        id: String,
        token: String,
    },
    Upload(UploadedJar),
    /// Shown for review, never applied (no Java runs it).
    Unavailable,
}
pub(super) struct Stored {
    id: String,
    actor: Subject,
    digest: String,
    created_ms: i64,
    expires_ms: i64,
    revision: u64,
    target: Target,
    applied: Option<String>,
}

fn installation(value: Option<&Installation>) -> Value {
    match value {
        None => Value::Null,
        Some(i) => json!({
            "software": i.software,
            "version": i.version,
            "build": i.build,
            "loaderVersion": i.loader_version,
            "customJar": i.custom_jar.as_ref().map(|jar| json!({"path": jar.path})),
            "managed": i.custom_jar.is_none() && i.software.is_some(),
        }),
    }
}
fn warning_codes(warnings: &[vesta_server_install::Warning]) -> Value {
    serde_json::to_value(warnings).unwrap_or(Value::Array(Vec::new()))
}
/// Kept by every change: a software change never touches these.
const KEEPS: [&str; 3] = ["world", "configuration", "content"];

/// What a plan shows, before it is digested and kept.
struct Parts {
    kind: &'static str,
    revision: u64,
    expires: i64,
    target: Target,
    current: Installation,
    to: Value,
    replace: Vec<&'static str>,
    download: Vec<Value>,
    write: Vec<Value>,
    details: Value,
    warnings: Value,
    risks: Vec<&'static str>,
}

impl SoftwareHandle {
    /// The current software as v1 shows it.
    pub fn view_v1(&self, subject: &Subject) -> Result<Value> {
        let status = self.status(subject)?;
        Ok(json!({
            "available": true,
            "revision": status.revision.to_string(),
            "current": installation(Some(&status.current)),
            "previous": installation(status.previous.as_ref()),
            "rollbackAvailable": status.previous.is_some()
                && (status.previous_restorable || status.recovery_required),
            "recoveryRequired": status.recovery_required,
            "catalog": status.catalog.iter().map(|d| json!({
                "software": d.software,
                "automatic": d.automatic_backend,
                "unavailableReason": d.unavailable_reason,
                "source": d.source,
                "licence": d.licence,
                "eula": d.eula,
                "caution": d.caution,
            })).collect::<Vec<_>>(),
        }))
    }

    /// Make a plan for `change`. Nothing changes. Installs and updates ask
    /// the provider, so run this on a background executor; the other
    /// changes can use [`Self::plan_v1_local`].
    pub async fn plan_v1(&self, subject: &Subject, change: Change) -> Result<ReviewedPlan> {
        let (kind, request) = match change {
            Change::Install(request) => ("install", request),
            Change::Update(request) => ("update", request),
            other => return self.plan_v1_local(subject, other),
        };
        self.authorize(subject)?;
        let current = self.status(subject)?.current;
        if kind == "update"
            && (current.custom_jar.is_some() || current.software != Some(request.software))
        {
            return Err(SoftwareError::InvalidRequest);
        }
        let prepared = self.plan(subject, request).await?;
        let (download, legacy) = if prepared.java_compatible {
            let plans = self
                .inner
                .plans
                .lock()
                .map_err(|_| SoftwareError::StateUnavailable)?;
            let plan = &plans
                .get(&prepared.plan_id)
                .ok_or(SoftwareError::StateUnavailable)?
                .plan;
            let artifacts = plan.artifacts();
            (
                artifacts
                    .iter()
                    .map(|a| json!({"path": a.destination, "size": a.size}))
                    .collect::<Vec<_>>(),
                artifacts.iter().any(|a| a.digest.algorithm().legacy()),
            )
        } else {
            (Vec::new(), false)
        };
        let mut replace = vec!["launch"];
        if prepared.java_switch.is_some() {
            replace.push("java");
        }
        let target = if prepared.java_compatible {
            Target::Install {
                id: prepared.plan_id.clone(),
                token: prepared.confirmation_token.clone(),
            }
        } else {
            Target::Unavailable
        };
        let parts = Parts {
            kind,
            revision: prepared.expected_revision,
            expires: prepared.expires_at_ms,
            target,
            current,
            to: json!({
                "software": prepared.software,
                "version": prepared.version,
                "build": prepared.build,
                "loaderVersion": prepared.loader_version,
                "customJar": null,
                "managed": true,
            }),
            replace,
            download,
            write: Vec::new(),
            details: json!({
                "java": prepared.java,
                "javaCompatible": prepared.java_compatible,
                "selectedJavaMajor": prepared.selected_java_major,
                "managedDownloadMajor": prepared.managed_download_major,
                "javaSwitch": prepared.java_switch.as_ref().map(|s| json!({
                    "fromMajor": s.from_major,
                    "major": s.major,
                    "version": s.version,
                    "vendor": s.vendor,
                    "managed": s.managed,
                })),
                "legacyChecksum": legacy,
            }),
            warnings: warning_codes(&prepared.warnings),
            risks: prepared.risks,
        };
        self.keep_plan(subject, parts)
    }

    /// Plan a rollback, a custom jar or the way back to managed software.
    /// These read only local state. Installs and updates are refused here.
    pub fn plan_v1_local(&self, subject: &Subject, change: Change) -> Result<ReviewedPlan> {
        self.authorize(subject)?;
        let status = self.status(subject)?;
        let current = status.current.clone();
        let parts = match change {
            Change::Install(_) | Change::Update(_) => return Err(SoftwareError::InvalidRequest),
            Change::Rollback => {
                let prepared = self.prepare_rollback(subject, status.revision)?;
                Parts {
                    kind: "rollback",
                    revision: prepared.expected_revision,
                    expires: prepared.expires_at_ms,
                    target: Target::Rollback {
                        id: prepared.plan_id,
                        token: prepared.confirmation_token,
                    },
                    current,
                    to: installation(Some(&prepared.target)),
                    replace: vec!["launch"],
                    download: Vec::new(),
                    write: Vec::new(),
                    details: json!({}),
                    warnings: json!([]),
                    risks: prepared.risks,
                }
            }
            Change::CustomJar(JarSource::Path(path)) => {
                let prepared = self.prepare_custom_jar(subject, Some(path), status.revision)?;
                let to = self.custom_candidate(&prepared.plan_id)?;
                Parts {
                    kind: "customJar",
                    revision: prepared.expected_revision,
                    expires: prepared.expires_at_ms,
                    target: Target::Custom {
                        id: prepared.plan_id,
                        token: prepared.confirmation_token,
                    },
                    current,
                    to: installation(Some(&to)),
                    replace: vec!["launch"],
                    download: Vec::new(),
                    write: Vec::new(),
                    details: json!({"mainClass": prepared.main_class}),
                    warnings: json!([]),
                    risks: prepared.risks,
                }
            }
            Change::CustomJar(JarSource::Upload(jar)) => {
                if status.recovery_required {
                    return Err(SoftwareError::RecoveryRequired);
                }
                if !jar.path.ends_with(".jar")
                    || crate::files::RelativePath::parse(&jar.path).is_err()
                    || jar.sha256.len() != 64
                    || !jar.sha256.bytes().all(|b| b.is_ascii_hexdigit())
                {
                    return Err(SoftwareError::InvalidRequest);
                }
                let to = Installation {
                    custom_jar: Some(model::CustomJar {
                        path: jar.path.clone(),
                    }),
                    loader_version: None,
                    software: None,
                    version: current.version.clone(),
                    build: None,
                    installation_id: "custom_jar".into(),
                };
                let write = vec![json!({
                    "path": jar.path,
                    "size": jar.size,
                    "sha256": jar.sha256.to_ascii_lowercase(),
                    "uploadId": jar.upload_id,
                })];
                Parts {
                    kind: "customJar",
                    revision: status.revision,
                    expires: self.inner.db.clock().millis().saturating_add(PLAN_TTL_MS),
                    target: Target::Upload(jar),
                    current,
                    to: installation(Some(&to)),
                    replace: vec!["launch"],
                    download: Vec::new(),
                    write,
                    // The jar is read when the plan applies, after it is written.
                    details: json!({"mainClass": null}),
                    warnings: json!([]),
                    risks: vec![
                        "executes_owner_selected_server_jar",
                        "review_backup_before_software_change",
                    ],
                }
            }
            Change::RestoreManaged => {
                let prepared = self.prepare_custom_jar(subject, None, status.revision)?;
                let to = self.custom_candidate(&prepared.plan_id)?;
                Parts {
                    kind: "restoreManaged",
                    revision: prepared.expected_revision,
                    expires: prepared.expires_at_ms,
                    target: Target::Custom {
                        id: prepared.plan_id,
                        token: prepared.confirmation_token,
                    },
                    current,
                    to: installation(Some(&to)),
                    replace: vec!["launch"],
                    download: Vec::new(),
                    write: Vec::new(),
                    details: json!({}),
                    warnings: json!([]),
                    risks: prepared.risks,
                }
            }
        };
        self.keep_plan(subject, parts)
    }

    /// Digest and keep a plan, bounded per caller and in all.
    fn keep_plan(&self, subject: &Subject, parts: Parts) -> Result<ReviewedPlan> {
        let Parts {
            kind,
            revision,
            expires,
            target,
            current,
            to,
            mut replace,
            download,
            write,
            details,
            warnings,
            risks,
        } = parts;
        let now = self.inner.db.clock().millis();
        replace.dedup();
        let mut keep = KEEPS.to_vec();
        if current.custom_jar.is_some() {
            // The jar file stays in the server folder.
            keep.push("customJarFile");
        }
        let applicable = !matches!(target, Target::Unavailable);
        let changes = json!({
            "from": installation(Some(&current)),
            "to": to,
            "replace": replace,
            "download": download,
            "write": write,
            "keep": keep,
        });
        let revision_text = revision.to_string();
        let digest = hash(
            json!([
                kind,
                revision_text,
                changes,
                warnings,
                risks,
                details,
                applicable
            ])
            .to_string()
            .as_bytes(),
        );
        let id = uuid::Uuid::new_v4().to_string();
        let value = json!({
            "planId": id,
            "digest": digest,
            "expiresAt": expires,
            "change": kind,
            "revision": revision_text,
            "changes": changes,
            "warnings": warnings,
            "risks": risks,
            "applicable": applicable,
            "details": details,
        });
        let mut plans = self
            .inner
            .v1_plans
            .lock()
            .map_err(|_| SoftwareError::StateUnavailable)?;
        plans.retain(|p| p.expires_ms.saturating_add(KEEP_EXPIRED_MS) > now);
        let oldest = |plans: &Vec<Stored>, actor: Option<&Subject>| {
            plans
                .iter()
                .enumerate()
                .filter(|(_, p)| actor.is_none_or(|a| p.actor == *a))
                .min_by_key(|(_, p)| p.created_ms)
                .map(|(i, _)| i)
        };
        while plans.iter().filter(|p| p.actor == *subject).count() >= PLANS_PER_ACTOR {
            let Some(i) = oldest(&plans, Some(subject)) else {
                break;
            };
            self.forget(plans.remove(i));
        }
        while plans.len() >= PLANS {
            let Some(i) = oldest(&plans, None) else {
                break;
            };
            self.forget(plans.remove(i));
        }
        plans.push(Stored {
            id: id.clone(),
            actor: subject.clone(),
            digest: digest.clone(),
            created_ms: now,
            expires_ms: expires,
            revision,
            target,
            applied: None,
        });
        Ok(ReviewedPlan {
            plan_id: id,
            digest,
            expires_at_ms: expires,
            value,
        })
    }

    /// Run the reviewed plan `plan_id` if `digest` is still its digest.
    /// Applying it again returns the first job. `commit` writes an uploaded
    /// jar to its path (the caller's file layer owns uploads); it runs only
    /// after every check on the plan passed.
    pub fn apply_v1<E>(
        &self,
        subject: &Subject,
        plan_id: &str,
        digest: &str,
        commit: impl FnOnce(&UploadedJar) -> std::result::Result<(), E>,
    ) -> std::result::Result<Job, ApplyError<E>> {
        self.authorize(subject)?;
        let now = self.inner.db.clock().millis();
        // Held for the whole apply: one plan runs at most once.
        let mut plans = self
            .inner
            .v1_plans
            .lock()
            .map_err(|_| SoftwareError::StateUnavailable)?;
        plans.retain(|p| p.expires_ms.saturating_add(KEEP_EXPIRED_MS) > now);
        let Some(stored) = plans
            .iter_mut()
            .find(|p| p.id == plan_id && p.actor == *subject)
        else {
            return Err(ApplyError::NotFound);
        };
        if stored.expires_ms <= now {
            return Err(ApplyError::Expired);
        }
        if stored.digest != digest {
            return Err(ApplyError::PreconditionFailed);
        }
        if let Some(job) = &stored.applied {
            return Ok(self
                .inner
                .db
                .read_with(|tx| store::job(tx.connection(), job))
                .map_err(SoftwareError::from)?);
        }
        let state = self
            .inner
            .db
            .read_with(|tx| store::state(tx.connection()))
            .map_err(SoftwareError::from)?;
        // A change since planning, or one that stopped part-way (only a
        // rollback runs then), makes the plan stale.
        if state.revision != stored.revision
            || (state.recovery && !matches!(stored.target, Target::Rollback { .. }))
        {
            return Err(ApplyError::Stale);
        }
        let key = format!(
            "http:{}",
            hash(
                json!([
                    "v1-software-plan",
                    self.inner.db.server_id(),
                    subject.principal.as_str(),
                    subject.device.as_str(),
                    stored.id
                ])
                .to_string()
                .as_bytes()
            )
        );
        let job = match &stored.target {
            Target::Unavailable => return Err(ApplyError::NotApplicable),
            Target::Install { id, token } => self.apply(
                subject,
                ApplyRequest {
                    plan_id: id.clone(),
                    confirmation_token: token.clone(),
                    idempotency_key: key,
                    // The digest covers the warnings and the checksum note.
                    acknowledge_warnings: true,
                    acknowledge_legacy_checksum: true,
                },
            )?,
            Target::Rollback { id, token } => self.rollback(
                subject,
                RollbackRequest {
                    expected_revision: stored.revision,
                    idempotency_key: key,
                    confirm: true,
                    plan_id: id.clone(),
                    confirmation_token: token.clone(),
                },
            )?,
            Target::Custom { id, token } => self.apply_custom_jar(
                subject,
                CustomJarRequest {
                    plan_id: id.clone(),
                    confirmation_token: token.clone(),
                    idempotency_key: key,
                },
            )?,
            Target::Upload(jar) => {
                if state.recovery {
                    return Err(ApplyError::Software(SoftwareError::RecoveryRequired));
                }
                commit(jar).map_err(ApplyError::Commit)?;
                let prepared =
                    self.prepare_custom_jar(subject, Some(jar.path.clone()), stored.revision)?;
                let written = self
                    .inner
                    .custom_plans
                    .lock()
                    .map_err(|_| SoftwareError::StateUnavailable)?
                    .get(&prepared.plan_id)
                    .and_then(|p| p.candidate.artifacts.first().map(|a| a.sha256.clone()));
                if !written.is_some_and(|sha| sha.eq_ignore_ascii_case(&jar.sha256)) {
                    if let Ok(mut custom) = self.inner.custom_plans.lock() {
                        custom.remove(&prepared.plan_id);
                    }
                    return Err(ApplyError::Stale);
                }
                self.apply_custom_jar(
                    subject,
                    CustomJarRequest {
                        plan_id: prepared.plan_id,
                        confirmation_token: prepared.confirmation_token,
                        idempotency_key: key,
                    },
                )?
            }
        };
        stored.applied = Some(job.id.clone());
        Ok(job)
    }

    /// The installation a pending custom-jar or restore plan switches to.
    fn custom_candidate(&self, id: &str) -> Result<Installation> {
        self.inner
            .custom_plans
            .lock()
            .map_err(|_| SoftwareError::StateUnavailable)?
            .get(id)
            .map(|p| p.candidate.installation.clone())
            .ok_or(SoftwareError::StateUnavailable)
    }

    /// Drop the underlying pending plan of a plan that was pushed out.
    fn forget(&self, stored: Stored) {
        match stored.target {
            Target::Install { id, .. } => {
                if let Ok(mut plans) = self.inner.plans.lock() {
                    plans.remove(&id);
                }
            }
            Target::Rollback { id, .. } => {
                if let Ok(mut plans) = self.inner.rollbacks.lock() {
                    plans.remove(&id);
                }
            }
            Target::Custom { id, .. } => {
                if let Ok(mut plans) = self.inner.custom_plans.lock() {
                    plans.remove(&id);
                }
            }
            Target::Upload(_) | Target::Unavailable => {}
        }
    }

    /// One software job with the principal that started it.
    pub fn job_v1(&self, subject: &Subject, id: &str) -> Result<Option<(Job, String)>> {
        self.inner
            .db
            .read_with(|tx| -> Result<_> {
                let c = tx.connection();
                store::authorize(c, &self.inner.db, subject)?;
                store::job_with_actor(c, id)
            })
            .map_err(Into::into)
    }

    /// A page of software jobs, oldest first unless `newest`, after the
    /// `(created_at_ms, id)` of the previous page's last job.
    #[allow(clippy::too_many_arguments)]
    pub fn jobs_page_v1(
        &self,
        subject: &Subject,
        after: Option<(i64, &str)>,
        newest: bool,
        limit: usize,
        kinds: &[&str],
        states: &[&str],
        actor: Option<&str>,
    ) -> Result<Vec<(Job, String)>> {
        self.inner
            .db
            .read_with(|tx| -> Result<_> {
                let c = tx.connection();
                store::authorize(c, &self.inner.db, subject)?;
                store::jobs_page(c, after, newest, limit, kinds, states, actor)
            })
            .map_err(Into::into)
    }

    #[cfg(test)]
    pub(super) fn age_v1_plans(&self, by_ms: i64) {
        for plan in self.inner.v1_plans.lock().unwrap().iter_mut() {
            plan.expires_ms -= by_ms;
        }
    }
}
