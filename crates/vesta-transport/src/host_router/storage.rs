use super::*;
use std::{path::PathBuf, sync::Weak, time::Instant};
use vesta_control::machine::storage::{self, HostStorage};

const PERIOD: Duration = Duration::from_secs(15 * 60);
const MIN_INTERVAL: Duration = Duration::from_secs(10);

#[derive(Default)]
pub(super) struct Measurements {
    java_cache: Option<PathBuf>,
    inner: Mutex<State>,
}
#[derive(Default)]
struct State {
    snapshot: Arc<HostStorage>,
    running: bool,
    requested: bool,
    last_started: Option<Instant>,
    last_revision: Option<u64>,
}

impl Measurements {
    pub(super) fn with_java_cache(java_cache: PathBuf) -> Self {
        Self {
            java_cache: Some(java_cache),
            ..Self::default()
        }
    }

    pub(super) fn removed_size(&self, id: Uuid) -> Option<u64> {
        self.inner
            .lock()
            .ok()?
            .snapshot
            .removed_sizes
            .get(&id)
            .copied()
    }

    pub(super) fn active_size(&self, id: Uuid) -> Option<u64> {
        self.inner.lock().ok()?.snapshot.active_size(id)
    }

    pub(super) fn refresh(&self) {
        if let Ok(mut state) = self.inner.lock() {
            state.requested = true;
        }
    }

    /// One server's storage: in the old envelope, or (`native`, for
    /// `GET /v1/servers/{id}/storage`) as the bare document.
    pub(super) fn server_details(&self, id: Uuid, native: bool) -> Reply {
        let snapshot = match self.inner.lock() {
            Ok(state) => state.snapshot.clone(),
            Err(_) => {
                return crate::manage::error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "temporarily_unavailable",
                );
            }
        };
        let details = snapshot.server_details(id);
        if native {
            routes::json(serde_json::to_value(details).expect("storage wire fields"))
        } else {
            crate::manage::ok(details)
        }
    }

    fn snapshot(&self, router: &HostRouter) -> Reply {
        let (snapshot, measuring) = match self.inner.lock() {
            Ok(state) => (state.snapshot.clone(), state.running || state.requested),
            Err(_) => return failure(StatusCode::SERVICE_UNAVAILABLE, "unavailable"),
        };
        let mut value = serde_json::to_value(&*snapshot).expect("storage wire fields");
        // Measurements are cached independently of presentation changes.
        let workers = router
            .workers
            .lock()
            .map(|workers| workers.clone())
            .unwrap_or_default();
        if let Some(servers) = value["servers"].as_array_mut() {
            for server in servers {
                let Some(id) = server["serverId"]
                    .as_str()
                    .and_then(|id| Uuid::parse_str(id).ok())
                else {
                    continue;
                };
                let worker = workers.iter().find(|worker| worker.server_id() == id);
                if let Some(name) = router.branding_name(id, worker.map(Arc::as_ref)) {
                    server["name"] = json!(name);
                }
            }
        }
        value["measuring"] = json!(measuring);
        routes::json(value)
    }

    fn request(&self) -> Reply {
        let Ok(mut state) = self.inner.lock() else {
            return failure(StatusCode::SERVICE_UNAVAILABLE, "unavailable");
        };
        if !state.running && !state.requested {
            if let Some(started) = state.last_started {
                let wait = MIN_INTERVAL.saturating_sub(started.elapsed());
                if !wait.is_zero() {
                    return with_retry_after(
                        failure(StatusCode::TOO_MANY_REQUESTS, "rate_limited"),
                        Duration::from_secs(wait.as_secs() + 1),
                    );
                }
            }
            state.requested = true;
        }
        let mut reply = routes::json(json!({"measuring":true}));
        *reply.status_mut() = StatusCode::ACCEPTED;
        reply
    }

    fn begin(&self, revision: Option<u64>) -> bool {
        let Ok(mut state) = self.inner.lock() else {
            return false;
        };
        let due = state.last_started.is_none_or(|last| {
            let elapsed = last.elapsed();
            elapsed >= PERIOD || (elapsed >= MIN_INTERVAL && revision != state.last_revision)
        });
        if state.running || (!due && !state.requested) {
            return false;
        }
        state.running = true;
        state.requested = false;
        state.last_started = Some(Instant::now());
        state.last_revision = revision;
        true
    }

    fn finish(&self, result: Option<HostStorage>) {
        if let Ok(mut state) = self.inner.lock() {
            if let Some(result) = result.filter(|_| !state.requested) {
                state.snapshot = Arc::new(result);
            }
            state.running = false;
        }
    }
}

pub(super) fn start(app: Weak<Application>) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            let Some(router) = app.upgrade().map(|app| app.router.clone()) else {
                return;
            };
            if router.is_stopping() || router.imports().is_none() {
                return;
            }
            let _ = tokio::task::spawn_blocking(move || {
                let host = &router.identity.state;
                let revision = host.snapshot().ok().map(|snapshot| snapshot.revision);
                if !router.storage.begin(revision) {
                    return;
                }
                let result = router.imports().and_then(|jobs| {
                    storage::measure(
                        host,
                        jobs.servers_root(),
                        router.storage.java_cache.as_deref(),
                    )
                    .ok()
                });
                router.storage.finish(result);
            })
            .await;
        }
    });
}

pub(super) fn cleanup(
    router: &HostRouter,
    device: &Device,
    query: Option<&str>,
    headers: &http::HeaderMap,
    body: &[u8],
) -> Reply {
    use vesta_control::machine::cleanup;
    let Some(jobs) = router.imports() else {
        return failure(StatusCode::SERVICE_UNAVAILABLE, "unavailable");
    };
    if query.is_some() {
        return failure(StatusCode::BAD_REQUEST, "invalid_request");
    }
    let request: cleanup::Request = match parse(body) {
        Ok(request) => request,
        Err(reply) => return reply,
    };
    let key = if request.dry_run {
        None
    } else {
        let values = headers.get_all("idempotency-key");
        let mut values = values.iter();
        let key = values
            .next()
            .and_then(|value| value.to_str().ok())
            .and_then(|value| Uuid::parse_str(value).ok());
        let Some(key) = key.filter(|_| values.next().is_none()) else {
            return failure(StatusCode::BAD_REQUEST, "idempotency_key_required");
        };
        Some(key)
    };
    let Ok(_guard) = router.removal_lock.lock() else {
        return failure(StatusCode::SERVICE_UNAVAILABLE, "unavailable");
    };
    let state = &router.identity.state;
    let Ok(snapshot) = state.snapshot() else {
        return failure(StatusCode::SERVICE_UNAVAILABLE, "unavailable");
    };
    let workers = match worker_hosts(router, device) {
        Ok(workers) => workers,
        Err(reply) => return reply,
    };
    match cleanup::run(
        state,
        jobs.servers_root(),
        router.storage.java_cache.as_deref(),
        device.account_id,
        key,
        &request,
        snapshot.auth_generation,
        &workers,
    ) {
        Ok(result) => {
            if !request.dry_run {
                router.storage.refresh();
            }
            routes::json(result)
        }
        Err(error) => removed::error(error),
    }
}

/// Each running server's worker, authorized for this caller.
fn worker_hosts(
    router: &HostRouter,
    device: &Device,
) -> Result<std::collections::HashMap<Uuid, vesta_control::host::NetworkHost>, Reply> {
    let handles = match router.workers.lock() {
        Ok(workers) => workers.clone(),
        Err(_) => return Err(failure(StatusCode::SERVICE_UNAVAILABLE, "unavailable")),
    };
    let mut workers = std::collections::HashMap::new();
    for worker in handles {
        let id = worker.server_id();
        if let Ok(subject) = subject(router, worker.as_ref(), device)
            && let Ok(network) = worker.authorize(subject)
        {
            workers.insert(id, network);
        }
    }
    Ok(workers)
}

/// How long a cleanup plan can be applied.
const PLAN_TTL_MS: i64 = 10 * 60 * 1000;
/// An expired plan is remembered this much longer, so applying it says so.
const PLAN_KEEP_EXPIRED_MS: i64 = 30 * 60 * 1000;
const PLANS_PER_ACCOUNT: usize = 4;
const PLANS: usize = 32;

/// Reviewed cleanup plans, in memory: short-lived, bounded, and lost on restart.
#[derive(Default)]
pub(super) struct Plans {
    pub(super) items: Vec<StoredPlan>,
}
pub(super) struct StoredPlan {
    id: Uuid,
    account: Uuid,
    plan: vesta_control::machine::cleanup::Plan,
    digest: String,
    created_ms: i64,
    pub(super) expires_at_ms: i64,
    /// The reply of the apply that ran it; a repeat returns it.
    applied: Option<serde_json::Value>,
}

impl Plans {
    fn prune(&mut self, now: i64) {
        self.items
            .retain(|plan| plan.expires_at_ms.saturating_add(PLAN_KEEP_EXPIRED_MS) > now);
    }
    fn insert(&mut self, plan: StoredPlan, now: i64) {
        self.prune(now);
        let account = plan.account;
        while self.items.iter().filter(|p| p.account == account).count() >= PLANS_PER_ACCOUNT {
            let oldest = self
                .items
                .iter()
                .enumerate()
                .filter(|(_, p)| p.account == account)
                .min_by_key(|(_, p)| p.created_ms)
                .map(|(i, _)| i)
                .expect("an account plan");
            self.items.remove(oldest);
        }
        while self.items.len() >= PLANS {
            let oldest = self
                .items
                .iter()
                .enumerate()
                .min_by_key(|(_, p)| p.created_ms)
                .map(|(i, _)| i)
                .expect("a plan");
            self.items.remove(oldest);
        }
        self.items.push(plan);
    }
}

/// Server names for the review: the server's own branding, else its registry name.
fn named(router: &HostRouter, changes: &[serde_json::Value]) -> Vec<serde_json::Value> {
    let workers = router
        .workers
        .lock()
        .map(|workers| workers.clone())
        .unwrap_or_default();
    changes
        .iter()
        .map(|change| {
            let mut change = change.clone();
            let id = change["target"]["serverId"]
                .as_str()
                .and_then(|id| Uuid::parse_str(id).ok());
            if let Some(id) = id {
                let worker = workers.iter().find(|worker| worker.server_id() == id);
                let name = router
                    .branding_name(id, worker.map(Arc::as_ref))
                    .or_else(|| {
                        router
                            .identity
                            .state
                            .server(id)
                            .ok()
                            .flatten()
                            .map(|entry| entry.name)
                    });
                change["name"] = json!(name);
            }
            change
        })
        .collect()
}

/// `POST /v1/host/storage/plans` and `POST /v1/host/storage/plans/{planId}/apply`.
pub(super) fn plans(
    router: &HostRouter,
    device: &Device,
    path: &str,
    query: Option<&str>,
    headers: &http::HeaderMap,
    body: &[u8],
) -> Reply {
    use vesta_control::machine::cleanup;
    let Some(jobs) = router.imports() else {
        return failure(StatusCode::SERVICE_UNAVAILABLE, "unavailable");
    };
    if query.is_some() {
        return failure(StatusCode::BAD_REQUEST, "invalid_request");
    }
    let state = &router.identity.state;
    let java = router.storage.java_cache.as_deref();
    if path == "/v1/host/storage/plans" {
        let request: cleanup::PlanRequest = match parse(body) {
            Ok(request) => request,
            Err(reply) => return reply,
        };
        let Ok(_guard) = router.removal_lock.lock() else {
            return failure(StatusCode::SERVICE_UNAVAILABLE, "unavailable");
        };
        let workers = match worker_hosts(router, device) {
            Ok(workers) => workers,
            Err(reply) => return reply,
        };
        let plan = match cleanup::plan(
            state,
            jobs.servers_root(),
            java,
            device.account_id,
            &request,
            &workers,
        ) {
            Ok(plan) => plan,
            Err(e) => return removed::error(e),
        };
        let now = state.now_ms();
        let id = Uuid::new_v4();
        let digest = plan.digest();
        let value = json!({"planId":id,"digest":digest,"expiresAt":now + PLAN_TTL_MS,
            "changes":named(router, &plan.changes),"bytes":plan.bytes});
        let Ok(mut plans) = router.storage_plans.lock() else {
            return failure(StatusCode::SERVICE_UNAVAILABLE, "unavailable");
        };
        plans.insert(
            StoredPlan {
                id,
                account: device.account_id,
                plan,
                digest: digest.clone(),
                created_ms: now,
                expires_at_ms: now + PLAN_TTL_MS,
                applied: None,
            },
            now,
        );
        let mut reply = routes::json(value);
        *reply.status_mut() = StatusCode::CREATED;
        if let Ok(tag) = http::HeaderValue::from_str(&format!("\"{digest}\"")) {
            reply.headers_mut().insert(http::header::ETAG, tag);
        }
        return reply;
    }
    let Some(id) = path
        .strip_prefix("/v1/host/storage/plans/")
        .and_then(|rest| rest.strip_suffix("/apply"))
        .and_then(|id| Uuid::parse_str(id).ok())
    else {
        return failure(StatusCode::NOT_FOUND, "plan_not_found");
    };
    // The plan is the whole request: no body, or `{}`.
    if !body.is_empty()
        && !serde_json::from_slice::<serde_json::Value>(body)
            .is_ok_and(|value| value.as_object().is_some_and(|fields| fields.is_empty()))
    {
        return failure(StatusCode::BAD_REQUEST, "invalid_request");
    }
    let given = match removed::if_match(headers) {
        Ok(Some(given)) => given,
        Ok(None) => return failure(StatusCode::PRECONDITION_REQUIRED, "precondition_required"),
        Err(reply) => return reply,
    };
    let Ok(_guard) = router.removal_lock.lock() else {
        return failure(StatusCode::SERVICE_UNAVAILABLE, "unavailable");
    };
    let now = state.now_ms();
    let plan = {
        let Ok(mut plans) = router.storage_plans.lock() else {
            return failure(StatusCode::SERVICE_UNAVAILABLE, "unavailable");
        };
        plans.prune(now);
        let Some(stored) = plans
            .items
            .iter()
            .find(|p| p.id == id && p.account == device.account_id)
        else {
            return failure(StatusCode::NOT_FOUND, "plan_not_found");
        };
        if stored.expires_at_ms <= now {
            return failure(StatusCode::GONE, "plan_expired");
        }
        if stored.digest != given {
            return failure(StatusCode::PRECONDITION_FAILED, "precondition_failed");
        }
        if let Some(applied) = &stored.applied {
            return routes::json(applied.clone());
        }
        stored.plan.clone()
    };
    let Ok(snapshot) = state.snapshot() else {
        return failure(StatusCode::SERVICE_UNAVAILABLE, "unavailable");
    };
    let workers = match worker_hosts(router, device) {
        Ok(workers) => workers,
        Err(reply) => return reply,
    };
    match cleanup::apply(
        state,
        jobs.servers_root(),
        java,
        device.account_id,
        &plan,
        snapshot.auth_generation,
        &workers,
    ) {
        Ok(result) => {
            router.storage.refresh();
            let changes = result["changes"].as_array().cloned().unwrap_or_default();
            let value =
                json!({"planId":id,"changes":named(router, &changes),"bytes":result["bytes"]});
            if let Ok(mut plans) = router.storage_plans.lock()
                && let Some(stored) = plans.items.iter_mut().find(|p| p.id == id)
            {
                stored.applied = Some(value.clone());
            }
            routes::json(value)
        }
        Err(e) => removed::error(e),
    }
}

pub(super) fn dispatch(router: &HostRouter, method: &Method, path: &str, body: &[u8]) -> Reply {
    if router.imports().is_none() {
        return failure(StatusCode::SERVICE_UNAVAILABLE, "unavailable");
    }
    match (method, path) {
        (&Method::GET, "/v1/host/storage") => router.storage.snapshot(router),
        (&Method::POST, "/v1/host/storage/measure") => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Measure {}
            if !body.is_empty() && serde_json::from_slice::<Measure>(body).is_err() {
                return failure(StatusCode::BAD_REQUEST, "invalid_request");
            }
            router.storage.request()
        }
        _ => failure(StatusCode::NOT_FOUND, "not_found"),
    }
}
