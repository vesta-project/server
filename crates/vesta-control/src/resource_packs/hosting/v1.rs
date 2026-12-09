//! Reviewed activations for API v1: plan, then apply exactly that plan; and
//! the activation an operations collection shows while it has not settled.
//!
//! A plan names what applying it writes to `server.properties` and whether it
//! takes over a pack named there that Vesta did not activate. Its digest
//! names what the caller reviewed, and applying needs that digest: the review
//! is the confirmation, so no token reaches the wire. A plan is bound to its
//! caller (principal and device), the draft revision, the Minecraft version
//! and the properties it was made against, and it lasts two minutes, as the
//! token plans do. Plans live in memory: bounded, lost on restart.
use super::*;
use serde_json::json;

/// How long an expired plan is remembered, so applying it says it expired.
const KEEP_EXPIRED_MS: i64 = 30 * 60 * 1000;
const PLAN_MS: i64 = 120_000;
const PLANS_PER_ACTOR: usize = 4;
const PLANS: usize = 16;

#[derive(Clone, Debug)]
pub(super) struct Kept {
    id: String,
    principal: String,
    device: String,
    digest: String,
    created_ms: i64,
    expires_ms: i64,
    revision: String,
    version: String,
    release: Release,
    before: String,
    after: String,
}

/// A plan as the caller reviews it.
pub struct ReviewedActivation {
    pub plan_id: String,
    pub digest: String,
    pub expires_at_ms: i64,
    pub release: Release,
    /// The `server.properties` values applying writes.
    pub properties: BTreeMap<String, String>,
    /// The pack `server.properties` names now, if any.
    pub previous_url: Option<String>,
    /// That pack was not activated by Vesta: applying takes it over.
    pub takes_over_external_pack: bool,
}

/// Why an apply was refused.
#[derive(Debug, PartialEq, Eq)]
pub enum ActivationApplyError {
    /// No such plan for this caller.
    NotFound,
    /// The plan expired; make a new one.
    Expired,
    /// The digest is not this plan's.
    PreconditionFailed,
    /// The draft, the Minecraft version or the properties changed since
    /// planning; make a new one.
    Stale,
    Hosting(Error),
}
impl From<Error> for ActivationApplyError {
    fn from(e: Error) -> Self {
        Self::Hosting(e)
    }
}

/// An activation that has not settled: still running, or interrupted and
/// waiting for the owner's decision.
#[derive(Clone, Debug)]
pub struct Activation {
    /// Stable for this activation: 32 lowercase hex.
    pub id: String,
    pub principal: String,
    pub started_at_ms: i64,
    pub release: Release,
    pub recovery_required: bool,
}

impl Handle {
    /// Plan activating the built release `release_id`. Nothing changes.
    pub fn plan_v1(&self, actor: &Subject, release_id: &str) -> Result<ReviewedActivation> {
        self.authorize(actor)?;
        let _lock = self.inner.admission.try_lock().map_err(|_| Error::Busy)?;
        let (draft, release, active) = self.inner.db.read_with(|tx| -> Result<_> {
            let c = tx.connection();
            let active: Option<String> = c.query_row(
                "SELECT active FROM hosted_pack_state WHERE singleton=1",
                [],
                |r| r.get(0),
            )?;
            Ok((
                store::draft(c)?,
                store::release(c, release_id)?,
                active.map(|s| store::decode::<Release>(&s)).transpose()?,
            ))
        })?;
        // A release built from an older draft is not what the draft says now.
        if release.draft_revision != draft.revision {
            return Err(Error::Conflict);
        }
        let version = self.inner.hooks.minecraft_version()?;
        if release.settings.minecraft_version != version {
            return Err(Error::TargetChanged);
        }
        let properties = changes(&release)?;
        let (before, after, previous) = self.inner.hooks.preview(actor, &properties)?;
        let external = !previous.is_empty() && active.as_ref().is_none_or(|a| a.url != previous);
        let previous_url = (!previous.is_empty()).then_some(previous);
        let digest = hash(
            json!([
                self.inner.db.server_id(),
                draft.revision,
                version,
                before,
                after,
                release,
                properties,
                previous_url,
                external,
            ])
            .to_string()
            .as_bytes(),
        );
        let now = self.inner.db.clock().millis();
        let expires = now.checked_add(PLAN_MS).ok_or(Error::Unavailable)?;
        let plan_id = id();
        let mut kept = self.inner.v1_plans.lock().map_err(|_| Error::Unavailable)?;
        keep(
            &mut kept,
            now,
            Kept {
                id: plan_id.clone(),
                principal: actor.principal.as_str().into(),
                device: actor.device.as_str().into(),
                digest: digest.clone(),
                created_ms: now,
                expires_ms: expires,
                revision: draft.revision,
                version,
                release: release.clone(),
                before,
                after,
            },
        );
        Ok(ReviewedActivation {
            plan_id,
            digest,
            expires_at_ms: expires,
            release,
            properties,
            previous_url,
            takes_over_external_pack: external,
        })
    }

    /// Apply the reviewed plan `plan_id` whose digest is `digest`. Applying
    /// it again returns the first result, even after the plan expired.
    pub fn apply_v1(
        &self,
        actor: &Subject,
        plan_id: &str,
        digest: &str,
    ) -> std::result::Result<Applied, ActivationApplyError> {
        if !valid_plan_id(plan_id) {
            return Err(ActivationApplyError::NotFound);
        }
        self.authorize(actor)?;
        let _lock = self.inner.admission.try_lock().map_err(|_| Error::Busy)?;
        self.reconcile()?;
        let key = format!("v1-plan-{plan_id}");
        let input = ("apply-v1", plan_id, digest);
        match self.replay::<_, Applied>(actor, &key, &input) {
            Ok(Some(result)) => return Ok(result),
            Ok(None) => {}
            // Applied before, with another digest.
            Err(Error::IdempotencyConflict) => {
                return Err(ActivationApplyError::PreconditionFailed);
            }
            Err(e) => return Err(e.into()),
        }
        let plan = {
            let mut kept = self.inner.v1_plans.lock().map_err(|_| Error::Unavailable)?;
            find(
                &mut kept,
                self.inner.db.clock().millis(),
                actor,
                plan_id,
                digest,
            )?
        };
        // Refuse before anything is recorded when the server moved on, so a
        // stale plan never leaves an activation to recover.
        if self.inner.hooks.minecraft_version()? != plan.version
            || self.inner.hooks.properties_hash()? != plan.before
        {
            return Err(ActivationApplyError::Stale);
        }
        let receipt = hash(store::encode(&input)?.as_bytes());
        let effect = Effect {
            release: plan.release,
            before: plan.before,
            after: plan.after,
            revision: plan.revision,
        };
        self.activate(actor, &key, receipt, &format!("hosted-{plan_id}"), effect)
            .map_err(|e| match e {
                Error::Conflict | Error::TargetChanged => ActivationApplyError::Stale,
                e => ActivationApplyError::Hosting(e),
            })
    }

    /// The activation that has not settled, if any.
    pub fn activation(&self, actor: &Subject) -> Result<Option<Activation>> {
        self.authorize(actor)?;
        let (pending, recovery): (Option<String>, bool) = self.inner.db.read(|c| {
            Ok(c.query_row(
                "SELECT pending,recovery FROM hosted_pack_state WHERE singleton=1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?)
        })?;
        let Some(pending) = pending else {
            return Ok(None);
        };
        let pending: Pending = store::decode(&pending)?;
        let id = hash(
            json!([
                pending.principal,
                pending.device,
                pending.key,
                pending.digest
            ])
            .to_string()
            .as_bytes(),
        )[..32]
            .to_owned();
        Ok(Some(Activation {
            id,
            principal: pending.principal,
            started_at_ms: pending.started_at_ms,
            release: pending.release,
            recovery_required: recovery,
        }))
    }

    /// The SHA-256 of `server.properties` now, as a recovery decision names it.
    pub fn properties_sha256(&self, actor: &Subject) -> Result<String> {
        self.authorize(actor)?;
        Ok(self.inner.hooks.preview(actor, &BTreeMap::new())?.0)
    }

    /// Settle the interrupted activation `id` by keeping `server.properties`
    /// as it is (`expected_properties_sha256`): management stops tracking the
    /// activation. Nothing is written, deleted or started.
    pub fn keep_current_v1(
        &self,
        actor: &Subject,
        id: &str,
        expected_properties_sha256: &str,
    ) -> Result<bool> {
        let current = self.activation(actor)?;
        if current.as_ref().is_none_or(|a| a.id != id) {
            return Err(Error::NotFound);
        }
        self.abandon_recovery(
            actor,
            &format!("v1-resolve-{id}"),
            &AbandonRecovery {
                expected_properties_sha256: expected_properties_sha256.into(),
                confirm_abandon: true,
            },
        )
    }

    /// One build job.
    pub fn job(&self, actor: &Subject, id: &str) -> Result<Option<Job>> {
        if !valid_plan_id(id) {
            return Ok(None);
        }
        self.inner
            .db
            .read_with(|tx| -> Result<_> {
                let c = tx.connection();
                store::authorize(c, &self.inner.db, actor)?;
                let body: Option<String> = c
                    .query_row("SELECT body FROM hosted_pack_jobs WHERE id=?", [id], |r| {
                        r.get(0)
                    })
                    .optional()?;
                body.map(|b| store::decode(&b)).transpose()
            })
            .map_err(Into::into)
    }

    /// Every kept build job, newest first.
    pub fn jobs_v1(&self, actor: &Subject) -> Result<Vec<Job>> {
        self.inner
            .db
            .read_with(|tx| -> Result<_> {
                let c = tx.connection();
                store::authorize(c, &self.inner.db, actor)?;
                store::jobs(c, 64)
            })
            .map_err(Into::into)
    }
}

/// Plan and job ids: 32 lowercase hex.
fn valid_plan_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Keep `plan`, bounded per caller and in all, the oldest first out.
fn keep(kept: &mut Vec<Kept>, now: i64, plan: Kept) {
    kept.retain(|p| p.expires_ms.saturating_add(KEEP_EXPIRED_MS) > now);
    let same_actor = |p: &Kept| p.principal == plan.principal && p.device == plan.device;
    let oldest = |kept: &Vec<Kept>, filter: &dyn Fn(&Kept) -> bool| {
        kept.iter()
            .enumerate()
            .filter(|(_, p)| filter(p))
            .min_by_key(|(_, p)| p.created_ms)
            .map(|(i, _)| i)
    };
    while kept.iter().filter(|p| same_actor(p)).count() >= PLANS_PER_ACTOR {
        let Some(i) = oldest(kept, &same_actor) else {
            break;
        };
        kept.remove(i);
    }
    while kept.len() >= PLANS {
        let Some(i) = oldest(kept, &|_| true) else {
            break;
        };
        kept.remove(i);
    }
    kept.push(plan);
}

/// The caller's plan `id`, if `digest` names it and it has not expired.
fn find(
    kept: &mut Vec<Kept>,
    now: i64,
    actor: &Subject,
    id: &str,
    digest: &str,
) -> std::result::Result<Kept, ActivationApplyError> {
    kept.retain(|p| p.expires_ms.saturating_add(KEEP_EXPIRED_MS) > now);
    let plan = kept
        .iter()
        .find(|p| {
            p.id == id
                && p.principal == actor.principal.as_str()
                && p.device == actor.device.as_str()
        })
        .ok_or(ActivationApplyError::NotFound)?;
    if plan.expires_ms <= now {
        return Err(ActivationApplyError::Expired);
    }
    if plan.digest != digest {
        return Err(ActivationApplyError::PreconditionFailed);
    }
    Ok(plan.clone())
}

#[cfg(test)]
mod tests {
    use super::super::tests::Fixture;
    use super::*;

    #[test]
    fn a_reviewed_plan_applies_once_with_its_digest_and_only_for_its_caller() {
        let f = Fixture::new();
        let release = f.release();
        let h = f.handle();
        // External pack named in the properties: the plan says it takes it over.
        f.hooks.values.lock().unwrap().insert(
            "resource-pack".into(),
            "https://elsewhere.invalid/p.zip".into(),
        );
        let plan = h.plan_v1(&f.actor, &release.id).unwrap();
        assert!(plan.takes_over_external_pack);
        assert_eq!(
            plan.previous_url.as_deref(),
            Some("https://elsewhere.invalid/p.zip")
        );
        assert_eq!(plan.properties["resource-pack"], release.url);
        // Another device of the same account does not see the plan.
        let other = f.other_device();
        assert_eq!(
            h.apply_v1(&other, &plan.plan_id, &plan.digest).unwrap_err(),
            ActivationApplyError::NotFound
        );
        assert_eq!(
            h.apply_v1(&f.actor, &plan.plan_id, &"0".repeat(64))
                .unwrap_err(),
            ActivationApplyError::PreconditionFailed
        );
        assert_eq!(f.hooks.calls.load(Ordering::Relaxed), 0);
        let applied = h.apply_v1(&f.actor, &plan.plan_id, &plan.digest).unwrap();
        assert_eq!(applied.release.id, release.id);
        assert_eq!(f.hooks.values.lock().unwrap()["resource-pack"], release.url);
        // Applying again answers the first result without writing again.
        let again = h.apply_v1(&f.actor, &plan.plan_id, &plan.digest).unwrap();
        assert_eq!(again.release.id, release.id);
        assert_eq!(
            h.apply_v1(&f.actor, &plan.plan_id, &"1".repeat(64))
                .unwrap_err(),
            ActivationApplyError::PreconditionFailed
        );
        assert_eq!(f.hooks.calls.load(Ordering::Relaxed), 1);
        assert!(h.activation(&f.actor).unwrap().is_none());
    }

    #[test]
    fn stale_and_expired_plans_refuse_before_any_effect() {
        let f = Fixture::new();
        let release = f.release();
        let h = f.handle();
        // The properties changed since planning.
        let plan = h.plan_v1(&f.actor, &release.id).unwrap();
        f.hooks
            .values
            .lock()
            .unwrap()
            .insert("motd".into(), "Changed".into());
        assert_eq!(
            h.apply_v1(&f.actor, &plan.plan_id, &plan.digest)
                .unwrap_err(),
            ActivationApplyError::Stale
        );
        // The Minecraft version changed.
        let plan = h.plan_v1(&f.actor, &release.id).unwrap();
        *f.hooks.version.lock().unwrap() = "1.21.5".into();
        assert_eq!(
            h.apply_v1(&f.actor, &plan.plan_id, &plan.digest)
                .unwrap_err(),
            ActivationApplyError::Stale
        );
        *f.hooks.version.lock().unwrap() = "1.21.4".into();
        // The draft moved on.
        let plan = h.plan_v1(&f.actor, &release.id).unwrap();
        h.save(
            &f.actor,
            "newer",
            &Save {
                expected_revision: "1".into(),
                settings: release.settings.clone(),
            },
        )
        .unwrap();
        assert_eq!(
            h.apply_v1(&f.actor, &plan.plan_id, &plan.digest)
                .unwrap_err(),
            ActivationApplyError::Stale
        );
        // A release from an older draft cannot be planned.
        assert_eq!(
            h.plan_v1(&f.actor, &release.id).err(),
            Some(Error::Conflict)
        );
        // Expired: said so, then forgotten.
        let mut kept = Vec::new();
        let plan = Kept {
            id: "a".repeat(32),
            principal: f.actor.principal.as_str().into(),
            device: f.actor.device.as_str().into(),
            digest: "d".into(),
            created_ms: 0,
            expires_ms: 10,
            revision: "1".into(),
            version: "1.21.4".into(),
            release,
            before: String::new(),
            after: String::new(),
        };
        keep(&mut kept, 0, plan);
        let id = "a".repeat(32);
        assert_eq!(
            find(&mut kept, 10, &f.actor, &id, "d").unwrap_err(),
            ActivationApplyError::Expired
        );
        assert_eq!(
            find(&mut kept, 10 + KEEP_EXPIRED_MS, &f.actor, &id, "d").unwrap_err(),
            ActivationApplyError::NotFound
        );
        assert_eq!(f.hooks.calls.load(Ordering::Relaxed), 0);
        assert!(h.status(&f.actor).unwrap().active.is_none());
    }

    #[test]
    fn an_interrupted_activation_is_named_and_kept_as_is_on_request() {
        let f = Fixture::new();
        let release = f.release();
        f.interrupt(&release);
        let h = f.handle();
        let activation = h.activation(&f.actor).unwrap().unwrap();
        assert!(activation.recovery_required);
        assert_eq!(activation.release.id, release.id);
        assert_eq!(activation.id.len(), 32);
        // The same incident keeps its id.
        assert_eq!(h.activation(&f.actor).unwrap().unwrap().id, activation.id);
        let current = h.properties_sha256(&f.actor).unwrap();
        assert_eq!(
            h.keep_current_v1(&f.actor, &"0".repeat(32), &current)
                .unwrap_err(),
            Error::NotFound
        );
        assert_eq!(
            h.keep_current_v1(&f.actor, &activation.id, &"0".repeat(64))
                .unwrap_err(),
            Error::Conflict
        );
        let before = f.hooks.bytes();
        assert_eq!(
            h.keep_current_v1(&f.actor, &activation.id, &current),
            Ok(true)
        );
        assert_eq!(f.hooks.bytes(), before);
        assert!(h.activation(&f.actor).unwrap().is_none());
        assert!(!f.hooks.recovery.load(Ordering::Acquire));
    }

    #[test]
    fn builds_record_who_started_them() {
        let f = Fixture::new();
        let release = f.release();
        let h = f.handle();
        let jobs = h.jobs_v1(&f.actor).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(
            jobs[0].principal.as_deref(),
            Some(f.actor.principal.as_str())
        );
        let job = h.job(&f.actor, &jobs[0].id).unwrap().unwrap();
        assert_eq!(job.release.unwrap().id, release.id);
        assert!(h.job(&f.actor, &"0".repeat(32)).unwrap().is_none());
        assert!(h.job(&f.actor, "not-an-id").unwrap().is_none());
    }
}
