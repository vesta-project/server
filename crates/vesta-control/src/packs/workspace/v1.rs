//! Reviewed pack installs for API v1: plan, then apply exactly that plan.
//!
//! A plan is made once and reviewed by the caller; its digest names what they
//! saw. Applying it needs that digest: the review is the confirmation, so the
//! plan's confirmation token never leaves the Host. The plan is bound to the
//! server state it was made against (the server's modpack link, Minecraft
//! version and software), so a change in between refuses it as stale. These
//! records live in memory: short-lived, bounded, lost on restart.
use super::*;
use serde_json::{Value, json};
use std::sync::Mutex;

/// How long an expired plan is remembered, so applying it says it expired.
const KEEP_EXPIRED_MS: i64 = 30 * 60 * 1000;
const PLANS_PER_ACTOR: usize = 4;
const PLANS: usize = 32;

/// One reviewed plan. The underlying plan (and its token) is the workspace's.
#[derive(Clone)]
struct Kept {
    server: String,
    id: String,
    principal: String,
    device: String,
    digest: String,
    token: String,
    created_ms: i64,
    expires_ms: i64,
    fingerprint: String,
    valid: bool,
    /// Conflicting paths that need a `keep` or `replace` choice.
    conflicts: Option<BTreeSet<String>>,
    applied: Option<String>,
}

/// Plans of every server this process serves; each is bound to its server.
static KEPT: Mutex<Vec<Kept>> = Mutex::new(Vec::new());

/// A plan as the caller reviews it.
pub struct ReviewedInstall {
    pub plan_id: String,
    pub digest: String,
    /// The camelCase review body.
    pub value: Value,
}

/// Why an apply was refused before it ran.
#[derive(Debug)]
pub enum InstallApplyError {
    /// No such plan for this caller.
    NotFound,
    /// The plan expired; make a new one.
    Expired,
    /// The digest is not this plan's.
    PreconditionFailed,
    /// The server changed since planning; make a new one.
    Stale,
    /// The plan was not valid; it was shown for review only.
    NotApplicable,
    /// The choices do not answer the plan's conflicts exactly.
    InvalidChoices,
    Release(ReleaseError),
}
impl From<ReleaseError> for InstallApplyError {
    fn from(e: ReleaseError) -> Self {
        Self::Release(e)
    }
}

/// What to run for an apply: the reviewed plan's input, and its replay key.
pub struct InstallApplication {
    pub input: PackInstallApply,
    /// Bound to this server, caller and plan: applying again is the same job.
    pub key: String,
    /// The job this plan already started, if it was applied before.
    pub applied: Option<String>,
}

fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn camel(value: Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, value)| {
                    let mut upper = false;
                    let key = key
                        .chars()
                        .filter_map(|c| match c {
                            '_' => {
                                upper = true;
                                None
                            }
                            c if upper => {
                                upper = false;
                                Some(c.to_ascii_uppercase())
                            }
                            c => Some(c),
                        })
                        .collect::<String>();
                    (key, camel(value))
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.into_iter().map(camel).collect()),
        other => other,
    }
}
fn runtime(target: &SoftwareSwitchTarget) -> Value {
    json!({
        "software": target.software,
        "minecraftVersion": target.minecraft_version,
        "loaderVersion": target.loader_version,
    })
}

impl PackWorkspace {
    /// Replace the named manifest members (snake_case keys) of the draft at
    /// revision `expected`. The request itself is the replay input, so a retry
    /// with the same key returns the first result even after the draft moved on.
    pub fn patch_draft_v1(
        &self,
        s: &Subject,
        mc: &str,
        key: &str,
        expected: &str,
        members: &serde_json::Map<String, Value>,
    ) -> Result<PackDraft> {
        self.mutate(s, key, &("patch_v1", expected, members), |c| {
            let draft = self.read_in(c, mc)?;
            if draft.revision != expected {
                return Err(ReleaseError::Conflict);
            }
            let Value::Object(mut manifest) =
                serde_json::to_value(&draft.manifest).map_err(|_| invalid())?
            else {
                return Err(invalid());
            };
            for (name, value) in members {
                manifest.insert(name.clone(), value.clone());
            }
            let manifest =
                serde_json::from_value(Value::Object(manifest)).map_err(|_| invalid())?;
            self.write_in(c, s, mc, expected, manifest)
        })
    }

    /// The server state a plan is bound to.
    fn install_fingerprint(&self, s: &Subject, mc: &str, software: Option<&str>) -> Result<String> {
        let link = self.server_link(s)?;
        let link = serde_json::to_value(&link).map_err(|_| invalid())?;
        Ok(hash(
            json!([self.db.server_id(), link, mc, software])
                .to_string()
                .as_bytes(),
        ))
    }

    /// Plan an install and keep it for applying. Nothing changes on the
    /// server. The review lists a software switch and any world the pack
    /// replaces (the played world is moved aside, never deleted).
    #[allow(clippy::too_many_arguments)]
    pub fn install_plan_v1(
        &self,
        s: &Subject,
        mc: &str,
        software: Option<&str>,
        request: &PackInstallRequest,
        files: &crate::files::FileBrowser,
        releases: &super::super::PackReleases,
        providers: &crate::content::UreqProviderClient,
    ) -> Result<ReviewedInstall> {
        let fingerprint = self.install_fingerprint(s, mc, software)?;
        let plan = self.install_plan(s, mc, software, request, files, releases, providers)?;
        let (moves, choices) = self.install_plan_facts(s, &plan.plan_id)?;
        let switch = match (&plan.software_switch, plan.software_switch_required) {
            (Some(switch), _) => json!({"from": runtime(&switch.from), "to": runtime(&switch.to)}),
            (None, true) => json!({"from": null, "to": {
                "software": plan.software,
                "minecraftVersion": plan.minecraft_version,
                "loaderVersion": plan.loader_version,
            }}),
            (None, false) => Value::Null,
        };
        let world_files = plan
            .files
            .iter()
            .any(|f| modpack_engine::classifier::is_world_save(&f.path));
        let world = if plan.deferred {
            "unknown"
        } else if !moves.is_empty() {
            "replace"
        } else if world_files {
            "write"
        } else {
            "keep"
        };
        let conflicts = plan
            .files
            .iter()
            .filter(|f| f.conflict.is_some())
            .map(|f| f.path.clone())
            .collect::<BTreeSet<_>>();
        let changes = json!({
            "software": switch,
            "world": world,
            "worldsMovedAside": moves
                .iter()
                .map(|(folder, to)| json!({"folder": folder, "movedTo": to}))
                .collect::<Vec<_>>(),
            "files": camel(serde_json::to_value(&plan.files).map_err(|_| invalid())?),
            "removed": plan
                .removed
                .iter()
                .map(|(path, sha256)| json!({"path": path, "sha256": sha256}))
                .collect::<Vec<_>>(),
            "skipped": plan.skipped,
        });
        let source = camel(serde_json::to_value(&request.source).map_err(|_| invalid())?);
        let reviewed = json!({
            "source": source,
            "deferred": plan.deferred,
            "applicable": plan.valid,
            "runtime": {
                "software": plan.software,
                "minecraftVersion": plan.minecraft_version,
                "loaderVersion": plan.loader_version,
            },
            "changes": changes,
            "choicesRequired": if choices { conflicts.iter().cloned().collect::<Vec<_>>() } else { Vec::new() },
            "warnings": camel(serde_json::to_value(&plan.warnings).map_err(|_| invalid())?),
            "backupRecommended": plan.backup_recommended,
        });
        let digest = hash(json!([fingerprint, reviewed]).to_string().as_bytes());
        let now = self.db.clock().millis();
        let mut value = reviewed;
        value["planId"] = json!(plan.plan_id);
        value["digest"] = json!(digest);
        value["expiresAt"] = json!(plan.expires_at_ms);
        let mut kept = KEPT
            .lock()
            .map_err(|_| super::super::PackError::Unavailable)?;
        let server = self.db.server_id().to_owned();
        keep(
            &mut kept,
            now,
            Kept {
                server,
                id: plan.plan_id.clone(),
                principal: s.principal.as_str().to_owned(),
                device: s.device.as_str().to_owned(),
                digest: digest.clone(),
                token: plan.confirmation_token,
                created_ms: now,
                expires_ms: plan.expires_at_ms,
                fingerprint,
                valid: plan.valid,
                conflicts: choices.then_some(conflicts),
                applied: None,
            },
        );
        Ok(ReviewedInstall {
            plan_id: plan.plan_id,
            digest,
            value,
        })
    }

    /// The job an applied plan started, checked before anything else so a
    /// retry answers while the install still holds the server stopped.
    pub fn install_applied_job_v1(
        &self,
        s: &Subject,
        plan_id: &str,
        digest: &str,
    ) -> std::result::Result<Option<String>, InstallApplyError> {
        self.db
            .read_with(|t| self.install_authority(t.connection(), s))
            .map_err(ReleaseError::from)?;
        let now = self.db.clock().millis();
        let mut kept = KEPT
            .lock()
            .map_err(|_| ReleaseError::from(super::super::PackError::Unavailable))?;
        Ok(find(&mut kept, now, self.db.server_id(), s, plan_id, digest)?.applied)
    }

    /// Check an apply of the reviewed plan `plan_id` against `digest` and
    /// the server now, and give the input that runs it. `choices` answer the
    /// plan's `choicesRequired` exactly (none for an automatic plan).
    pub fn install_apply_v1(
        &self,
        s: &Subject,
        mc: &str,
        software: Option<&str>,
        plan_id: &str,
        digest: &str,
        choices: Vec<InstallChoice>,
    ) -> std::result::Result<InstallApplication, InstallApplyError> {
        self.db
            .read_with(|t| self.install_authority(t.connection(), s))
            .map_err(ReleaseError::from)?;
        let now = self.db.clock().millis();
        let kept = {
            let mut kept = KEPT
                .lock()
                .map_err(|_| ReleaseError::from(super::super::PackError::Unavailable))?;
            find(&mut kept, now, self.db.server_id(), s, plan_id, digest)?
        };
        let key = format!(
            "http:{}",
            hash(
                json!([
                    "v1-pack-plan",
                    self.db.server_id(),
                    s.principal.as_str(),
                    s.device.as_str(),
                    kept.id
                ])
                .to_string()
                .as_bytes()
            )
        );
        let input = PackInstallApply {
            // The digest covers the warnings and the software switch.
            acknowledge_warnings: true,
            acknowledge_software_switch: true,
            plan_id: kept.id.clone(),
            confirmation_token: kept.token.clone(),
            choices,
            set_as_modpack: false,
        };
        if kept.applied.is_some() {
            return Ok(InstallApplication {
                input,
                key,
                applied: kept.applied,
            });
        }
        if !kept.valid {
            return Err(InstallApplyError::NotApplicable);
        }
        if !choices_answer(kept.conflicts.as_ref(), &input.choices) {
            return Err(InstallApplyError::InvalidChoices);
        }
        if self.install_fingerprint(s, mc, software)? != kept.fingerprint {
            return Err(InstallApplyError::Stale);
        }
        Ok(InstallApplication {
            input,
            key,
            applied: None,
        })
    }

    /// Remember the job a plan started, so applying it again returns it.
    pub fn install_applied_v1(&self, s: &Subject, plan_id: &str, job: &str) {
        if let Ok(mut kept) = KEPT.lock()
            && let Some(plan) = kept.iter_mut().find(|p| {
                p.server == self.db.server_id()
                    && p.id == plan_id
                    && p.principal == s.principal.as_str()
                    && p.device == s.device.as_str()
            })
        {
            plan.applied = Some(job.to_owned());
        }
    }
}

/// Keep `plan`, bounded per caller and in all on its server, the oldest first out.
fn keep(kept: &mut Vec<Kept>, now: i64, plan: Kept) {
    kept.retain(|p| p.expires_ms.saturating_add(KEEP_EXPIRED_MS) > now);
    let same_server = |p: &Kept| p.server == plan.server;
    let same_actor =
        |p: &Kept| same_server(p) && p.principal == plan.principal && p.device == plan.device;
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
    while kept.iter().filter(|p| same_server(p)).count() >= PLANS {
        let Some(i) = oldest(kept, &same_server) else {
            break;
        };
        kept.remove(i);
    }
    kept.push(plan);
}

/// The caller's plan `id` on `server`, if `digest` names it and it has not expired.
fn find(
    kept: &mut Vec<Kept>,
    now: i64,
    server: &str,
    s: &Subject,
    id: &str,
    digest: &str,
) -> std::result::Result<Kept, InstallApplyError> {
    kept.retain(|p| p.expires_ms.saturating_add(KEEP_EXPIRED_MS) > now);
    let plan = kept
        .iter()
        .find(|p| {
            p.server == server
                && p.id == id
                && p.principal == s.principal.as_str()
                && p.device == s.device.as_str()
        })
        .ok_or(InstallApplyError::NotFound)?;
    // A plan already applied returns its job, even past its expiry.
    if plan.applied.is_none() && plan.expires_ms <= now {
        return Err(InstallApplyError::Expired);
    }
    if plan.digest != digest {
        return Err(InstallApplyError::PreconditionFailed);
    }
    Ok(plan.clone())
}

/// Every conflicting path answered once with `keep` or `replace`, and nothing else.
fn choices_answer(conflicts: Option<&BTreeSet<String>>, choices: &[InstallChoice]) -> bool {
    let Some(conflicts) = conflicts else {
        return choices.is_empty();
    };
    let given = choices
        .iter()
        .map(|c| c.path.clone())
        .collect::<BTreeSet<_>>();
    given.len() == choices.len()
        && given == *conflicts
        && choices
            .iter()
            .all(|c| matches!(c.choice.as_str(), "keep" | "replace"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::{DeviceId, PrincipalId};

    fn subject(name: &str) -> Subject {
        Subject {
            principal: PrincipalId::parse(name).unwrap(),
            device: DeviceId::parse(&format!("{name}-device")).unwrap(),
        }
    }
    fn plan(server: &str, id: &str, who: &Subject, created: i64) -> Kept {
        Kept {
            server: server.into(),
            id: id.into(),
            principal: who.principal.as_str().into(),
            device: who.device.as_str().into(),
            digest: format!("digest-{id}"),
            token: "token".into(),
            created_ms: created,
            expires_ms: created + 900_000,
            fingerprint: "state".into(),
            valid: true,
            conflicts: None,
            applied: None,
        }
    }

    #[test]
    fn a_plan_is_found_only_by_its_caller_digest_and_server_until_it_expires() {
        let (owner, other) = (subject("owner"), subject("other"));
        let mut kept = Vec::new();
        keep(&mut kept, 0, plan("a", "p1", &owner, 0));
        let found = find(&mut kept, 1, "a", &owner, "p1", "digest-p1").unwrap();
        assert_eq!(found.token, "token");
        for (server, who, id, digest) in [
            ("b", &owner, "p1", "digest-p1"),
            ("a", &other, "p1", "digest-p1"),
            ("a", &owner, "p2", "digest-p1"),
        ] {
            assert!(matches!(
                find(&mut kept, 1, server, who, id, digest),
                Err(InstallApplyError::NotFound)
            ));
        }
        assert!(matches!(
            find(&mut kept, 1, "a", &owner, "p1", "digest-other"),
            Err(InstallApplyError::PreconditionFailed)
        ));
        // Expired: said so for 30 minutes, then forgotten.
        assert!(matches!(
            find(&mut kept, 900_000, "a", &owner, "p1", "digest-p1"),
            Err(InstallApplyError::Expired)
        ));
        assert!(matches!(
            find(
                &mut kept,
                900_000 + KEEP_EXPIRED_MS,
                "a",
                &owner,
                "p1",
                "digest-p1"
            ),
            Err(InstallApplyError::NotFound)
        ));
        // An applied plan keeps answering with its job until it is forgotten.
        let mut applied = plan("a", "p3", &owner, 0);
        applied.applied = Some("job".into());
        keep(&mut kept, 0, applied);
        assert_eq!(
            find(&mut kept, 900_001, "a", &owner, "p3", "digest-p3")
                .unwrap()
                .applied
                .as_deref(),
            Some("job")
        );
    }

    #[test]
    fn plans_are_bounded_per_caller_and_per_server() {
        let owner = subject("owner");
        let mut kept = Vec::new();
        for i in 0..6 {
            keep(&mut kept, i, plan("a", &format!("p{i}"), &owner, i));
        }
        let ids = kept.iter().map(|p| p.id.as_str()).collect::<Vec<_>>();
        assert_eq!(ids, ["p2", "p3", "p4", "p5"]);
        // Another server's plans are not pushed out by this one's.
        keep(&mut kept, 6, plan("b", "q", &owner, 6));
        for i in 0..PLANS {
            let who = subject(&format!("member{i}"));
            keep(
                &mut kept,
                7,
                plan("a", &format!("m{i}"), &who, 7 + i as i64),
            );
        }
        assert_eq!(kept.iter().filter(|p| p.server == "a").count(), PLANS);
        assert!(kept.iter().any(|p| p.server == "b"));
    }

    #[test]
    fn choices_answer_every_conflict_once() {
        let choice = |path: &str, choice: &str| InstallChoice {
            path: path.into(),
            choice: choice.into(),
        };
        let conflicts = ["a".to_owned(), "b".to_owned()]
            .into_iter()
            .collect::<BTreeSet<_>>();
        assert!(choices_answer(None, &[]));
        assert!(!choices_answer(None, &[choice("a", "keep")]));
        assert!(choices_answer(
            Some(&conflicts),
            &[choice("a", "keep"), choice("b", "replace")]
        ));
        for bad in [
            vec![choice("a", "keep")],
            vec![choice("a", "keep"), choice("a", "replace")],
            vec![choice("a", "keep"), choice("b", "merge")],
            vec![
                choice("a", "keep"),
                choice("b", "keep"),
                choice("c", "keep"),
            ],
        ] {
            assert!(!choices_answer(Some(&conflicts), &bad));
        }
    }
}
