//! `GET /v1/events`: one Host events stream per Host session
//! (`host-events-v1`), as Server-Sent Events.
//!
//! Small change facts only: card status, registry additions and removals,
//! operation progress, resource invalidations and Host update notices. Detail
//! stays on the resource reads. Nothing carries a credential.
//!
//! - One shared, coalesced sampler per Host (started by the first subscriber,
//!   stopped after the last) observes the registry, card status, the newest
//!   operations and the newest change of each resource once a second, and
//!   publishes what changed. Subscribers never sample.
//! - Events get a Host-wide sequence and sit in a bounded replay ring (512
//!   events, 10 minutes). Superseded status and progress events are dropped
//!   from the ring (latest wins). The ring is in memory: a restart is a new
//!   epoch, and an old cursor gets `reset`.
//! - A cursor is opaque, names the epoch and is bound to the device. It
//!   proves ordering, never authority: every delivery is checked against
//!   the caller's current session and grants.
//! - Each stream has a bounded queue, a send deadline and a lifetime; a slow
//!   consumer is dropped, never buffered.
use super::*;
use hyper::body::Bytes;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, broadcast, mpsc, watch};
use vesta_control::{
    identity::Capability,
    machine::registry::{ServerEntry, ServerState},
    worker::EventSample,
};

/// Events kept for resume.
const REPLAY_EVENTS: usize = 512;
/// Age after which an event is no longer replayed.
const REPLAY_AGE: Duration = Duration::from_secs(600);
/// Live fan-out capacity. A stream that falls this far behind gets `reset`.
const LIVE_CAPACITY: usize = 256;
/// Open streams on this Host, and per device (windows share one stream).
const STREAMS: usize = 64;
const PER_DEVICE: usize = 4;
/// How often the shared sampler looks.
const SAMPLE_EVERY: Duration = Duration::from_secs(1);
/// Frames queued for one stream before sends start to wait.
const QUEUE: usize = 16;

#[derive(Clone, Copy, Debug)]
pub(super) struct Limits {
    /// A stream ends after this; the client resumes with `Last-Event-ID`.
    pub lifetime: Duration,
    /// A frame not taken within this ends the stream.
    pub send_timeout: Duration,
    /// Idle streams send a `keepalive` event (and recheck authority) this often.
    pub keepalive: Duration,
}
pub(super) const LIMITS: Limits = Limits {
    lifetime: Duration::from_secs(300),
    send_timeout: Duration::from_secs(5),
    keepalive: Duration::from_secs(15),
};

/// What the caller must hold for an event to reach them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Gate {
    /// Sees the server (players need `status.view`).
    Server,
    /// Saw the server before it left the registry.
    Removed,
    /// `status.view` on the server.
    Status,
    /// `pack.download` on the server, for changes to the offered pack.
    Pack,
    /// `tasks.view` on the server.
    Tasks,
    /// `host.view`.
    HostView,
}

#[derive(Debug)]
pub(super) struct Event {
    seq: u64,
    at: Instant,
    kind: &'static str,
    server: Option<Uuid>,
    /// Events with the same key supersede each other in the replay ring.
    key: Option<String>,
    gate: Gate,
    data: serde_json::Value,
}

struct Ring {
    seq: u64,
    /// The newest sequence evicted from the ring; cursors below it have a gap.
    floor: u64,
    events: VecDeque<Arc<Event>>,
}
impl Ring {
    fn prune(&mut self) {
        while self
            .events
            .front()
            .is_some_and(|e| self.events.len() > REPLAY_EVENTS || e.at.elapsed() > REPLAY_AGE)
        {
            if let Some(event) = self.events.pop_front() {
                self.floor = self.floor.max(event.seq);
            }
        }
    }
}

/// How a new stream starts.
#[derive(Debug)]
pub(super) enum Start {
    /// No cursor: `ready`, then live events.
    Fresh,
    /// A valid cursor: these events, then `ready`.
    Replay(Vec<Arc<Event>>),
    /// The cursor cannot be honoured: `reset` with this reason.
    Reset(&'static str),
}

pub(super) struct Events {
    epoch: String,
    ring: Mutex<Ring>,
    live: broadcast::Sender<Arc<Event>>,
    /// Bumped when grants or the registry may have changed: streams recheck.
    authority: watch::Sender<u64>,
    stop: watch::Sender<bool>,
    wake: Notify,
    sampling: Mutex<bool>,
    streams: Arc<Semaphore>,
    devices: Arc<Mutex<HashMap<Uuid, usize>>>,
    /// Sampler passes, for checks.
    passes: AtomicU64,
}
impl Default for Events {
    fn default() -> Self {
        let id = Uuid::new_v4().simple().to_string();
        Self {
            epoch: id[..16].to_owned(),
            ring: Mutex::new(Ring {
                seq: 0,
                floor: 0,
                events: VecDeque::new(),
            }),
            live: broadcast::channel(LIVE_CAPACITY).0,
            authority: watch::channel(0).0,
            stop: watch::channel(false).0,
            wake: Notify::new(),
            sampling: Mutex::new(false),
            streams: Arc::new(Semaphore::new(STREAMS)),
            devices: Default::default(),
            passes: AtomicU64::new(0),
        }
    }
}

/// A stream's admission permits.
pub(super) struct Permit {
    _global: OwnedSemaphorePermit,
    devices: Arc<Mutex<HashMap<Uuid, usize>>>,
    device: Uuid,
}
impl Drop for Permit {
    fn drop(&mut self) {
        if let Ok(mut devices) = self.devices.lock()
            && let Some(count) = devices.get_mut(&self.device)
        {
            *count -= 1;
            if *count == 0 {
                devices.remove(&self.device);
            }
        }
    }
}

impl Events {
    fn tag(&self, device: Uuid) -> String {
        let digest = Sha256::digest(format!("vesta.events.v1|{}|{device}", self.epoch));
        digest[..4].iter().map(|b| format!("{b:02x}")).collect()
    }
    /// The opaque cursor for `seq` as `device` sees it.
    pub(super) fn cursor(&self, device: Uuid, seq: u64) -> String {
        format!("{}.{seq}.{}", self.epoch, self.tag(device))
    }
    /// `Ok(seq)` for this device's cursor in this epoch; `Err(reason)` otherwise.
    fn parse(&self, device: Uuid, cursor: &str) -> Result<u64, &'static str> {
        let mut parts = cursor.split('.');
        let (Some(epoch), Some(seq), Some(tag), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err("cursor");
        };
        let seq = seq
            .parse::<u64>()
            .ok()
            .filter(|s| s.to_string() == seq)
            .ok_or("cursor")?;
        if epoch != self.epoch {
            return Err("restart");
        }
        if tag != self.tag(device) {
            return Err("cursor");
        }
        Ok(seq)
    }
    pub(super) fn publish(
        &self,
        kind: &'static str,
        server: Option<Uuid>,
        key: Option<String>,
        gate: Gate,
        data: serde_json::Value,
    ) {
        let Ok(mut ring) = self.ring.lock() else {
            return;
        };
        ring.seq += 1;
        let event = Arc::new(Event {
            seq: ring.seq,
            at: Instant::now(),
            kind,
            server,
            key,
            gate,
            data,
        });
        if let Some(key) = &event.key {
            ring.events.retain(|e| e.key.as_ref() != Some(key));
        }
        ring.events.push_back(event.clone());
        ring.prune();
        // Sent under the ring lock, so admission sees each event in exactly
        // one of the replay copy and the live channel.
        let _ = self.live.send(event);
    }
    /// Subscribe, then read the replay boundary, under one lock.
    pub(super) fn admit(
        &self,
        device: Uuid,
        last_event_id: Option<&str>,
    ) -> Option<(broadcast::Receiver<Arc<Event>>, u64, Start)> {
        let mut ring = self.ring.lock().ok()?;
        let live = self.live.subscribe();
        ring.prune();
        let high = ring.seq;
        let start = match last_event_id.map(|c| self.parse(device, c.trim())) {
            None => Start::Fresh,
            Some(Err(reason)) => Start::Reset(reason),
            Some(Ok(after)) if after > high => Start::Reset("cursor"),
            Some(Ok(after)) if after < ring.floor => Start::Reset("gap"),
            Some(Ok(after)) => Start::Replay(
                ring.events
                    .iter()
                    .filter(|e| e.seq > after)
                    .cloned()
                    .collect(),
            ),
        };
        Some((live, high, start))
    }
    fn high(&self) -> u64 {
        self.ring.lock().map(|r| r.seq).unwrap_or(0)
    }
    pub(super) fn reserve(&self, device: Uuid) -> Option<Permit> {
        let global = self.streams.clone().try_acquire_owned().ok()?;
        let mut devices = self.devices.lock().ok()?;
        let count = devices.entry(device).or_default();
        if *count >= PER_DEVICE {
            return None;
        }
        *count += 1;
        Some(Permit {
            _global: global,
            devices: self.devices.clone(),
            device,
        })
    }
    /// Ask streams to recheck authority now (a logout, revocation or grant change).
    pub(super) fn authority_changed(&self) {
        self.authority.send_modify(|v| *v += 1);
    }
    /// Sample now instead of at the next tick (after a change the Host made).
    pub(super) fn nudge(&self) {
        self.wake.notify_one();
    }
    pub(super) fn stop(&self) {
        let _ = self.stop.send(true);
        self.authority_changed();
    }
    #[cfg(test)]
    pub(super) fn passes(&self) -> u64 {
        self.passes.load(Ordering::Relaxed)
    }
}

// ---------------------------------------------------------------- sampler

#[derive(Default)]
struct Sampler {
    started: bool,
    host: Option<(u64, u64)>,
    servers: BTreeMap<Uuid, String>,
    cards: HashMap<Uuid, (serde_json::Value, u64)>,
    resources: HashMap<Uuid, BTreeMap<String, String>>,
    /// Operation id to its last (state, progress), and whether it finished.
    operations: HashMap<Uuid, HashMap<String, (&'static str, u8, bool)>>,
    /// Operations at or below this sequence existed before we looked.
    operation_floor: HashMap<Uuid, i64>,
}

/// An event to publish: kind, server, coalescing key, gate and data.
type Pending = (
    &'static str,
    Option<Uuid>,
    Option<String>,
    Gate,
    serde_json::Value,
);
struct Pass {
    events: Vec<Pending>,
    authority: bool,
}

fn card(entry: &ServerEntry, worker: Option<&Arc<dyn ServerWorker>>) -> serde_json::Value {
    let enabled = entry.state != ServerState::Disabled;
    let worker = worker.filter(|_| enabled);
    let activity = worker.and_then(|w| w.card_activity());
    json!({
        "name": worker.and_then(|w| w.branding_name()).unwrap_or(entry.name.clone()),
        "state": format!("{:?}", entry.state).to_lowercase(),
        "enabled": enabled,
        "lifecycle": server_reads::lifecycle(entry, activity),
        "players": {
            "online": activity.and_then(|a| a.players_online),
            "max": activity.and_then(|a| a.players_max),
        },
    })
}

/// One sampler pass, on a blocking thread.
fn sample(router: &HostRouter, mut s: Sampler) -> (Sampler, Pass) {
    let mut pass = Pass {
        events: Vec::new(),
        authority: false,
    };
    let state = &router.identity.state;
    let Ok(snapshot) = state.snapshot() else {
        return (s, pass);
    };
    let Ok(entries) = state.servers() else {
        return (s, pass);
    };
    let first = !s.started;
    s.started = true;
    let host = (snapshot.revision, snapshot.auth_generation);
    if s.host.is_some_and(|(_, generation)| generation != host.1) {
        pass.authority = true;
    }
    s.host = Some(host);
    // Registry.
    let now: BTreeMap<Uuid, String> = entries
        .iter()
        .map(|e| (e.server_id, e.name.clone()))
        .collect();
    if !first {
        for (id, name) in &now {
            if !s.servers.contains_key(id) {
                pass.authority = true;
                pass.events.push((
                    "server.added",
                    Some(*id),
                    None,
                    Gate::Server,
                    json!({"serverId": id, "name": name}),
                ));
            }
        }
        for id in s.servers.keys() {
            if !now.contains_key(id) {
                pass.authority = true;
                pass.events.push((
                    "server.removed",
                    Some(*id),
                    Some(format!("server.state:{id}")),
                    Gate::Removed,
                    json!({"serverId": id}),
                ));
                s.cards.remove(id);
                s.resources.remove(id);
                s.operations.remove(id);
                s.operation_floor.remove(id);
            }
        }
    }
    s.servers = now;
    let workers: HashMap<Uuid, Arc<dyn ServerWorker>> = router
        .workers
        .lock()
        .map(|w| w.iter().map(|w| (w.server_id(), w.clone())).collect())
        .unwrap_or_default();
    for entry in &entries {
        let id = entry.server_id;
        let worker = workers.get(&id);
        // Card status: the fields `GET /v1/servers` shows that change on their own.
        let card = card(entry, worker);
        let previous = s.cards.get(&id);
        if previous.is_none_or(|(last, _)| *last != card) {
            let marker = previous.map_or(1, |(_, m)| m + 1);
            if previous.is_some() || !first {
                let mut data = card.clone();
                data["serverId"] = json!(id);
                data["revision"] = json!(marker.to_string());
                pass.events.push((
                    "server.state",
                    Some(id),
                    Some(format!("server.state:{id}")),
                    Gate::Server,
                    data,
                ));
            }
            s.cards.insert(id, (card, marker));
        }
        let Some(observed) = worker
            .filter(|_| entry.state != ServerState::Disabled)
            .and_then(|w| w.event_sample())
        else {
            continue;
        };
        sample_server(&mut s, &mut pass, id, observed);
    }
    (s, pass)
}

fn sample_server(s: &mut Sampler, pass: &mut Pass, id: Uuid, observed: EventSample) {
    // Resources: a name whose newest change moved. The first look is a baseline.
    if let Some(last) = s.resources.get(&id) {
        for (name, revision) in &observed.resources {
            if last.get(name) != Some(revision) {
                pass.events.push((
                    "resource.changed",
                    Some(id),
                    Some(format!("resource:{id}:{name}")),
                    if name == "packSync" {
                        Gate::Pack
                    } else {
                        Gate::Status
                    },
                    json!({"serverId": id, "resource": name, "revision": revision}),
                ));
            }
        }
    }
    s.resources.insert(id, observed.resources);
    // Operations, newest first. Progress coalesces to the latest; a finish
    // is told once, for operations seen running or started since we looked.
    let baseline = !s.operation_floor.contains_key(&id);
    let floor = *s
        .operation_floor
        .entry(id)
        .or_insert_with(|| observed.operations.iter().map(|o| o.seq).max().unwrap_or(0));
    let known = s.operations.remove(&id).unwrap_or_default();
    let mut next = HashMap::new();
    for op in &observed.operations {
        let seen = known.get(&op.id).copied();
        let key = Some(format!("operation:{id}:{}", op.id));
        if op.terminal {
            let told = seen.is_some_and(|(_, _, finished)| finished);
            let ours = seen.is_some() || op.seq > floor;
            if !baseline && !told && ours {
                pass.events.push((
                    "operation.finished",
                    Some(id),
                    key,
                    Gate::Tasks,
                    json!({"serverId": id, "operationId": op.id, "kind": op.kind,
                        "state": op.state, "outcome": op.outcome}),
                ));
            }
            next.insert(op.id.clone(), (op.state, op.progress_percent, true));
        } else {
            let now = (op.state, op.progress_percent, false);
            if !baseline && seen != Some(now) {
                pass.events.push((
                    "operation.progress",
                    Some(id),
                    key,
                    Gate::Tasks,
                    json!({"serverId": id, "operationId": op.id, "kind": op.kind,
                        "state": op.state, "progressPercent": op.progress_percent}),
                ));
            }
            next.insert(op.id.clone(), now);
        }
    }
    let newest = observed.operations.iter().map(|o| o.seq).max().unwrap_or(0);
    s.operation_floor.insert(id, floor.max(newest));
    s.operations.insert(id, next);
}

impl HostRouter {
    /// Start the shared sampler unless it runs. It stops by itself when the
    /// last stream has gone.
    fn ensure_sampler(&self) {
        let events = &self.events;
        let Ok(mut running) = events.sampling.lock() else {
            return;
        };
        if *running {
            return;
        }
        *running = true;
        let router = self.clone();
        tokio::spawn(async move {
            let events = router.events.clone();
            let mut updates = Some(router.updates.subscribe());
            let mut sampler = Sampler::default();
            let mut stop = events.stop.subscribe();
            loop {
                {
                    let Ok(mut running) = events.sampling.lock() else {
                        return;
                    };
                    if events.live.receiver_count() == 0 || *stop.borrow() {
                        *running = false;
                        return;
                    }
                }
                let (r, taken) = (router.clone(), std::mem::take(&mut sampler));
                let Ok((kept, pass)) = tokio::task::spawn_blocking(move || sample(&r, taken)).await
                else {
                    if let Ok(mut running) = events.sampling.lock() {
                        *running = false;
                    }
                    return;
                };
                sampler = kept;
                events.passes.fetch_add(1, Ordering::Relaxed);
                // Streams refresh grants before the events that need them.
                if pass.authority {
                    events.authority_changed();
                }
                for (kind, server, key, gate, data) in pass.events {
                    events.publish(kind, server, key, gate, data);
                }
                let tick = tokio::time::sleep(SAMPLE_EVERY);
                tokio::pin!(tick);
                loop {
                    tokio::select! {
                        () = &mut tick => break,
                        () = events.wake.notified() => break,
                        _ = stop.changed() => break,
                        message = async {
                            match updates.as_mut() {
                                Some(rx) => rx.recv().await,
                                None => std::future::pending().await,
                            }
                        } => match message {
                            Ok(event) => {
                                let (name, data) = event.wire();
                                let coalesce = matches!(name, "update.status" | "update.staging_progress");
                                events.publish(
                                    "host.update",
                                    None,
                                    coalesce.then(|| format!("host.update:{name}")),
                                    Gate::HostView,
                                    json!({"event": name,
                                        "data": serde_json::from_str::<serde_json::Value>(&data).unwrap_or_default()}),
                                );
                            }
                            Err(broadcast::error::RecvError::Lagged(_)) => {}
                            Err(broadcast::error::RecvError::Closed) => updates = None,
                        },
                    }
                }
            }
        });
    }
}

// ---------------------------------------------------------------- streams

/// What a caller may see now.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct View {
    generation: u64,
    servers: HashMap<Uuid, BTreeSet<Capability>>,
    /// Registry names of the visible servers, for `server.added`.
    names: HashMap<Uuid, String>,
    host_view: bool,
}

/// The caller's live authority. Called on a blocking thread.
pub(super) trait Authority: Send + Sync + 'static {
    /// `Err` ends the stream (session gone). `Ok(None)` when nothing changed
    /// since `current` (unless `force`).
    fn check(&self, current: Option<&View>, force: bool) -> Result<Option<View>, ()>;
}

struct SessionAuthority {
    router: HostRouter,
    token: zeroize::Zeroizing<String>,
    device: Uuid,
    account: Uuid,
}
impl Authority for SessionAuthority {
    fn check(&self, current: Option<&View>, force: bool) -> Result<Option<View>, ()> {
        let identity = &self.router.identity;
        let device = identity.authenticate(self.token.as_str()).map_err(|_| ())?;
        if device.device_id != self.device || device.account_id != self.account {
            return Err(());
        }
        let generation = identity.state.snapshot().map_err(|_| ())?.auth_generation;
        if !force && current.is_some_and(|v| v.generation == generation) {
            return Ok(None);
        }
        let (generation, views) = identity
            .state
            .visible_server_access(self.account)
            .map_err(|_| ())?;
        let host_view = identity
            .state
            .host_capabilities(Actor::Account(self.account))
            .map_err(|_| ())?
            .contains(&Capability::HostView);
        Ok(Some(View {
            generation,
            names: views
                .iter()
                .map(|v| (v.entry.server_id, v.entry.name.clone()))
                .collect(),
            servers: views
                .into_iter()
                .map(|v| (v.entry.server_id, v.capabilities))
                .collect(),
            host_view,
        }))
    }
}

fn frame(id: Option<&str>, event: &str, data: &serde_json::Value) -> Bytes {
    let mut out = String::new();
    if let Some(id) = id {
        out.push_str("id: ");
        out.push_str(id);
        out.push('\n');
    }
    out.push_str("event: ");
    out.push_str(event);
    out.push_str("\ndata: ");
    out.push_str(&data.to_string());
    out.push_str("\n\n");
    Bytes::from(out)
}

/// The event's data as this caller may see it, or `None`.
fn visible(event: &Event, view: &View, before: &HashSet<Uuid>) -> Option<serde_json::Value> {
    let caps = event.server.and_then(|id| view.servers.get(&id));
    match event.gate {
        Gate::HostView => view.host_view.then(|| event.data.clone()),
        Gate::Removed => event
            .server
            .filter(|id| view.servers.contains_key(id) || before.contains(id))
            .map(|_| event.data.clone()),
        Gate::Server => {
            let caps = caps?;
            let mut data = event.data.clone();
            if !caps.contains(&Capability::StatusView) && data.get("players").is_some() {
                data["players"] = json!({"online": null, "max": null});
            }
            Some(data)
        }
        Gate::Status => caps
            .filter(|c| c.contains(&Capability::StatusView))
            .map(|_| event.data.clone()),
        Gate::Pack => caps
            .filter(|c| c.contains(&Capability::PackDownload))
            .map(|_| event.data.clone()),
        Gate::Tasks => caps
            .filter(|c| c.contains(&Capability::TasksView))
            .map(|_| event.data.clone()),
    }
}

/// Everything one stream needs.
pub(super) struct Stream {
    pub events: Arc<Events>,
    pub authority: Arc<dyn Authority>,
    pub device: Uuid,
    pub live: broadcast::Receiver<Arc<Event>>,
    pub high: u64,
    pub start: Start,
    pub view: View,
    pub limits: Limits,
}

/// Why a stream ended (for checks).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum End {
    Lifetime,
    Closed,
    SlowConsumer,
    Authority,
    Stopped,
}

async fn check(
    authority: &Arc<dyn Authority>,
    view: &View,
    force: bool,
) -> Result<Option<View>, ()> {
    let authority = authority.clone();
    let view = view.clone();
    tokio::task::spawn_blocking(move || authority.check(Some(&view), force))
        .await
        .map_err(|_| ())?
}

/// Feed one stream until its lifetime ends, the client goes, its authority
/// ends, the Host stops or a frame is not taken in time.
pub(super) async fn pump(mut s: Stream, tx: mpsc::Sender<Bytes>) -> End {
    let deadline = tokio::time::sleep(s.limits.lifetime);
    tokio::pin!(deadline);
    let mut keepalive = tokio::time::interval_at(
        tokio::time::Instant::now() + s.limits.keepalive,
        s.limits.keepalive,
    );
    keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut authority = s.events.authority.subscribe();
    authority.borrow_and_update();
    let mut stop = s.events.stop.subscribe();
    let cursor = |seq: u64| s.events.cursor(s.device, seq);
    let mut before: HashSet<Uuid> = s.view.servers.keys().copied().collect();
    let mut told: HashSet<(Uuid, &'static str)> = HashSet::new();
    let mut last = s.high;

    macro_rules! send {
        ($bytes:expr) => {{
            let bytes = $bytes;
            tokio::select! {
                biased;
                () = &mut deadline => return End::Lifetime,
                sent = tx.send(bytes) => if sent.is_err() { return End::Closed },
                () = tokio::time::sleep(s.limits.send_timeout) => return End::SlowConsumer,
            }
        }};
    }

    match std::mem::replace(&mut s.start, Start::Fresh) {
        Start::Fresh => send!(frame(
            Some(&cursor(last)),
            "ready",
            &json!({"resumed": false})
        )),
        Start::Reset(reason) => send!(frame(
            Some(&cursor(last)),
            "reset",
            &json!({"reason": reason})
        )),
        Start::Replay(events) => {
            for event in events {
                if let Some(data) = visible(&event, &s.view, &before) {
                    send!(frame(Some(&cursor(event.seq)), event.kind, &data));
                }
            }
            send!(frame(
                Some(&cursor(last)),
                "ready",
                &json!({"resumed": true})
            ));
        }
    }

    loop {
        // Authority is looked at before events, so a grant change that comes
        // with an event (a new server) is applied first.
        let batch = tokio::select! {
            biased;
            () = &mut deadline => return End::Lifetime,
            () = tx.closed() => return End::Closed,
            _ = stop.changed() => return End::Stopped,
            changed = authority.changed() => {
                if changed.is_err() || *stop.borrow() {
                    return End::Stopped;
                }
                match check(&s.authority, &s.view, true).await {
                    Err(()) => return End::Authority,
                    Ok(Some(view)) => {
                        for bytes in regrant(&mut s.view, &mut before, &mut told, view, &cursor(last)) {
                            send!(bytes);
                        }
                    }
                    Ok(None) => {}
                }
                continue;
            }
            received = s.live.recv() => match received {
                Ok(event) => {
                    let mut batch = vec![event];
                    while batch.len() < 64 {
                        match s.live.try_recv() {
                            Ok(event) => batch.push(event),
                            Err(_) => break,
                        }
                    }
                    batch
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    last = s.events.high();
                    send!(frame(Some(&cursor(last)), "reset", &json!({"reason": "gap"})));
                    continue;
                }
                Err(broadcast::error::RecvError::Closed) => return End::Stopped,
            },
            _ = keepalive.tick() => {
                match check(&s.authority, &s.view, false).await {
                    Err(()) => return End::Authority,
                    Ok(Some(view)) => {
                        for bytes in regrant(&mut s.view, &mut before, &mut told, view, &cursor(last)) {
                            send!(bytes);
                        }
                    }
                    Ok(None) => {}
                }
                send!(frame(Some(&cursor(last)), "keepalive", &json!({})));
                continue;
            }
        };
        let batch: Vec<_> = batch.into_iter().filter(|e| e.seq > last).collect();
        if batch.is_empty() {
            continue;
        }
        // Every delivery is checked against the caller's current authority.
        let mut refreshed = false;
        match check(&s.authority, &s.view, false).await {
            Err(()) => return End::Authority,
            Ok(Some(view)) => {
                refreshed = true;
                for bytes in regrant(&mut s.view, &mut before, &mut told, view, &cursor(last)) {
                    send!(bytes);
                }
            }
            Ok(None) => {}
        }
        for event in batch {
            // A server added this moment may not be in the view yet.
            if event.kind == "server.added"
                && !refreshed
                && event
                    .server
                    .is_some_and(|id| !s.view.servers.contains_key(&id))
            {
                refreshed = true;
                match check(&s.authority, &s.view, true).await {
                    Err(()) => return End::Authority,
                    Ok(Some(view)) => {
                        for bytes in
                            regrant(&mut s.view, &mut before, &mut told, view, &cursor(last))
                        {
                            send!(bytes);
                        }
                    }
                    Ok(None) => {}
                }
            }
            last = event.seq;
            if matches!(event.kind, "server.added" | "server.removed")
                && event
                    .server
                    .is_some_and(|id| told.remove(&(id, event.kind)))
            {
                continue;
            }
            if let Some(data) = visible(&event, &s.view, &before) {
                send!(frame(Some(&cursor(event.seq)), event.kind, &data));
            }
        }
    }
}

/// Apply a new view. A server that became visible or invisible is told as
/// `server.added` / `server.removed` for this caller; a change of what the
/// caller may do on a server they still see, or of `host.view`, is `reset`
/// (refetch). Frames carry the current cursor.
fn regrant(
    view: &mut View,
    before: &mut HashSet<Uuid>,
    told: &mut HashSet<(Uuid, &'static str)>,
    next: View,
    id: &str,
) -> Vec<Bytes> {
    if told.len() > 256 {
        told.clear();
    }
    // The registry's own `server.added`/`server.removed` for the same server,
    // if it follows, is not sent again.
    let mut frames = Vec::new();
    for server in next
        .servers
        .keys()
        .filter(|s| !view.servers.contains_key(s))
    {
        told.insert((*server, "server.added"));
        frames.push(frame(
            Some(id),
            "server.added",
            &json!({"serverId": server, "name": next.names.get(server)}),
        ));
    }
    for server in view
        .servers
        .keys()
        .filter(|s| !next.servers.contains_key(s))
    {
        told.insert((*server, "server.removed"));
        frames.push(frame(
            Some(id),
            "server.removed",
            &json!({"serverId": server}),
        ));
    }
    let changed = next.host_view != view.host_view
        || next
            .servers
            .iter()
            .any(|(server, caps)| view.servers.get(server).is_some_and(|c| c != caps));
    if changed {
        frames.push(frame(Some(id), "reset", &json!({"reason": "permissions"})));
    }
    *before = view.servers.keys().copied().collect();
    *view = next;
    frames
}

/// `GET /v1/events` for an authenticated session.
pub(super) fn open(
    router: &HostRouter,
    device: &vesta_control::machine::owners::Device,
    token: &str,
    headers: &http::HeaderMap,
) -> Reply {
    let events = router.events.clone();
    let last_event_id = match headers.get_all("last-event-id").iter().count() {
        0 => None,
        1 => match headers.get("last-event-id").and_then(|v| v.to_str().ok()) {
            Some(v) if v.len() <= 128 => Some(v.to_owned()),
            _ => return problem::reply(StatusCode::BAD_REQUEST, "invalid_request"),
        },
        _ => return problem::reply(StatusCode::BAD_REQUEST, "invalid_request"),
    };
    let authority: Arc<dyn Authority> = Arc::new(SessionAuthority {
        router: router.clone(),
        token: zeroize::Zeroizing::new(token.to_owned()),
        device: device.device_id,
        account: device.account_id,
    });
    // Authorized before admission; the same check runs before every delivery.
    let view = match authority.check(None, true) {
        Ok(Some(view)) => view,
        _ => return problem::reply(StatusCode::UNAUTHORIZED, "invalid_session"),
    };
    let Some(permit) = events.reserve(device.device_id) else {
        let mut reply = problem::reply(StatusCode::SERVICE_UNAVAILABLE, "events_busy");
        reply.headers_mut().insert(
            http::header::RETRY_AFTER,
            http::HeaderValue::from_static("5"),
        );
        return reply;
    };
    let Some((live, high, start)) = events.admit(device.device_id, last_event_id.as_deref()) else {
        return problem::reply(StatusCode::SERVICE_UNAVAILABLE, "host_unavailable");
    };
    router.ensure_sampler();
    let (tx, body) = mpsc::channel::<Bytes>(QUEUE);
    let stream = Stream {
        events,
        authority,
        device: device.device_id,
        live,
        high,
        start,
        view,
        limits: LIMITS,
    };
    tokio::spawn(async move {
        let _permit = permit;
        pump(stream, tx).await;
    });
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream; charset=utf-8")
        .header("cache-control", "no-cache")
        .header("x-accel-buffering", "no")
        .body(ReplyBody::Stream(body))
        .expect("valid SSE response")
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixed(Mutex<Result<View, ()>>);
    impl Authority for Fixed {
        fn check(&self, current: Option<&View>, force: bool) -> Result<Option<View>, ()> {
            let now = self.0.lock().unwrap().clone()?;
            Ok((force || current != Some(&now)).then_some(now))
        }
    }
    fn view(servers: &[(Uuid, &[Capability])]) -> View {
        View {
            generation: 1,
            servers: servers
                .iter()
                .map(|(id, caps)| (*id, caps.iter().copied().collect()))
                .collect(),
            names: HashMap::new(),
            host_view: true,
        }
    }
    fn stream(events: &Arc<Events>, authority: Arc<Fixed>, limits: Limits) -> Stream {
        let view = authority.0.lock().unwrap().clone().unwrap();
        let (live, high, start) = events.admit(Uuid::nil(), None).unwrap();
        Stream {
            events: events.clone(),
            authority,
            device: Uuid::nil(),
            live,
            high,
            start,
            view,
            limits,
        }
    }
    fn parse(bytes: &Bytes) -> (String, String, serde_json::Value) {
        let text = std::str::from_utf8(bytes).unwrap();
        let mut id = String::new();
        let mut event = String::new();
        let mut data = serde_json::Value::Null;
        for line in text.lines() {
            if let Some(v) = line.strip_prefix("id: ") {
                id = v.to_owned();
            } else if let Some(v) = line.strip_prefix("event: ") {
                event = v.to_owned();
            } else if let Some(v) = line.strip_prefix("data: ") {
                data = serde_json::from_str(v).unwrap();
            }
        }
        (id, event, data)
    }
    const QUICK: Limits = Limits {
        lifetime: Duration::from_secs(30),
        send_timeout: Duration::from_millis(200),
        keepalive: Duration::from_secs(30),
    };

    #[test]
    fn cursors_resume_within_replay_and_reset_beyond_it() {
        let events = Events::default();
        let device = Uuid::new_v4();
        for n in 0..3 {
            events.publish("server.state", None, None, Gate::HostView, json!({"n": n}));
        }
        let cursor = events.cursor(device, 1);
        let (_, high, start) = events.admit(device, Some(&cursor)).unwrap();
        assert_eq!(high, 3);
        let Start::Replay(replayed) = start else {
            panic!("{start:?}")
        };
        assert_eq!(replayed.iter().map(|e| e.seq).collect::<Vec<_>>(), [2, 3]);
        // Another device's cursor, a future one, garbage, another epoch.
        let other = events.cursor(Uuid::new_v4(), 1);
        for (cursor, reason) in [
            (other.as_str(), "cursor"),
            (&events.cursor(device, 99), "cursor"),
            ("x", "cursor"),
            ("0123456789abcdef.1.00000000", "restart"),
        ] {
            let (_, _, start) = events.admit(device, Some(cursor)).unwrap();
            assert!(matches!(start, Start::Reset(r) if r == reason), "{cursor}");
        }
        // Past the ring: a gap.
        for _ in 0..REPLAY_EVENTS + 5 {
            events.publish("resource.changed", None, None, Gate::HostView, json!({}));
        }
        let (_, _, start) = events.admit(device, Some(&cursor)).unwrap();
        assert!(matches!(start, Start::Reset("gap")), "{start:?}");
    }

    #[test]
    fn superseded_status_is_dropped_from_replay_without_a_gap() {
        let events = Events::default();
        let device = Uuid::new_v4();
        for n in 0..5 {
            events.publish(
                "server.state",
                None,
                Some("s".into()),
                Gate::HostView,
                json!({"n": n}),
            );
        }
        let (_, _, start) = events
            .admit(device, Some(&events.cursor(device, 1)))
            .unwrap();
        let Start::Replay(replayed) = start else {
            panic!()
        };
        assert_eq!(replayed.len(), 1);
        assert_eq!(replayed[0].data["n"], 4);
    }

    #[tokio::test]
    async fn a_slow_consumer_is_dropped_on_time() {
        let events = Arc::new(Events::default());
        let authority = Arc::new(Fixed(Mutex::new(Ok(view(&[])))));
        let (tx, _unread) = mpsc::channel::<Bytes>(1);
        let pumping = tokio::spawn(pump(stream(&events, authority, QUICK), tx));
        for _ in 0..8 {
            events.publish("host.update", None, None, Gate::HostView, json!({}));
        }
        let end = tokio::time::timeout(Duration::from_secs(10), pumping)
            .await
            .expect("the stream outlived its send deadline")
            .unwrap();
        assert_eq!(end, End::SlowConsumer);
    }

    #[tokio::test]
    async fn the_stream_ends_at_its_lifetime_even_when_unread() {
        let events = Arc::new(Events::default());
        let authority = Arc::new(Fixed(Mutex::new(Ok(view(&[])))));
        let (tx, _unread) = mpsc::channel::<Bytes>(1);
        let limits = Limits {
            lifetime: Duration::from_millis(150),
            send_timeout: Duration::from_secs(60),
            keepalive: Duration::from_secs(60),
        };
        let pumping = tokio::spawn(pump(stream(&events, authority, limits), tx));
        for _ in 0..4 {
            events.publish("host.update", None, None, Gate::HostView, json!({}));
        }
        let end = tokio::time::timeout(Duration::from_secs(10), pumping)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(end, End::Lifetime);
    }

    #[tokio::test]
    async fn delegated_callers_see_only_their_servers_and_revocation_closes() {
        let (mine, theirs) = (Uuid::new_v4(), Uuid::new_v4());
        let events = Arc::new(Events::default());
        // A member without status.view or tasks.view on `mine`.
        let authority = Arc::new(Fixed(Mutex::new(Ok(View {
            host_view: false,
            ..view(&[(mine, &[])])
        }))));
        let (tx, mut rx) = mpsc::channel::<Bytes>(64);
        let pumping = tokio::spawn(pump(stream(&events, authority.clone(), QUICK), tx));
        let (_, kind, _) = parse(&rx.recv().await.unwrap());
        assert_eq!(kind, "ready");
        let players = json!({"serverId": mine, "players": {"online": 3, "max": 20}});
        events.publish(
            "server.state",
            Some(theirs),
            None,
            Gate::Server,
            json!({"serverId": theirs}),
        );
        events.publish(
            "operation.progress",
            Some(mine),
            None,
            Gate::Tasks,
            json!({}),
        );
        events.publish(
            "resource.changed",
            Some(mine),
            None,
            Gate::Status,
            json!({}),
        );
        events.publish("host.update", None, None, Gate::HostView, json!({}));
        events.publish("server.state", Some(mine), None, Gate::Server, players);
        let (_, kind, data) = parse(&rx.recv().await.unwrap());
        assert_eq!(kind, "server.state");
        assert_eq!(data["serverId"], json!(mine));
        assert!(data["players"]["online"].is_null(), "{data}");
        // Revoked: the stream closes without delivering what follows.
        *authority.0.lock().unwrap() = Err(());
        events.authority_changed();
        events.publish("server.state", Some(mine), None, Gate::Server, json!({}));
        let end = tokio::time::timeout(Duration::from_secs(5), pumping)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(end, End::Authority);
        if let Ok(frame) = rx.try_recv() {
            panic!("delivered after revocation: {frame:?}");
        }
    }

    #[tokio::test]
    async fn a_demotion_resets_and_filters_what_follows() {
        let server = Uuid::new_v4();
        let events = Arc::new(Events::default());
        let authority = Arc::new(Fixed(Mutex::new(Ok(view(&[(
            server,
            &[Capability::StatusView, Capability::TasksView],
        )])))));
        let (tx, mut rx) = mpsc::channel::<Bytes>(64);
        let _pumping = tokio::spawn(pump(stream(&events, authority.clone(), QUICK), tx));
        assert_eq!(parse(&rx.recv().await.unwrap()).1, "ready");
        events.publish(
            "operation.progress",
            Some(server),
            None,
            Gate::Tasks,
            json!({"p": 1}),
        );
        assert_eq!(parse(&rx.recv().await.unwrap()).1, "operation.progress");
        // Demoted: no tasks.view any more.
        *authority.0.lock().unwrap() = Ok(View {
            generation: 2,
            ..view(&[(server, &[Capability::StatusView])])
        });
        events.publish(
            "operation.progress",
            Some(server),
            None,
            Gate::Tasks,
            json!({"p": 2}),
        );
        events.publish(
            "resource.changed",
            Some(server),
            None,
            Gate::Status,
            json!({"r": 1}),
        );
        let (_, kind, data) = parse(&rx.recv().await.unwrap());
        assert_eq!(
            (kind.as_str(), &data),
            ("reset", &json!({"reason": "permissions"}))
        );
        let (_, kind, _) = parse(&rx.recv().await.unwrap());
        assert_eq!(kind, "resource.changed");
    }

    fn op(
        id: &str,
        seq: i64,
        state: &'static str,
        progress: u8,
    ) -> vesta_control::worker::OperationSample {
        let terminal = matches!(state, "succeeded" | "failed" | "cancelled");
        vesta_control::worker::OperationSample {
            id: id.into(),
            seq,
            kind: "lifecycle.start",
            state,
            progress_percent: progress,
            terminal,
            outcome: terminal.then_some("ok"),
        }
    }
    fn observe(
        s: &mut Sampler,
        server: Uuid,
        resources: &[(&str, &str)],
        operations: Vec<vesta_control::worker::OperationSample>,
    ) -> Vec<(&'static str, serde_json::Value)> {
        let mut pass = Pass {
            events: Vec::new(),
            authority: false,
        };
        let sample = EventSample {
            resources: resources
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
            operations,
        };
        sample_server(s, &mut pass, server, sample);
        pass.events.into_iter().map(|e| (e.0, e.4)).collect()
    }

    #[test]
    fn the_sampler_tells_progress_once_per_change_and_each_finish_once() {
        let server = Uuid::new_v4();
        let mut s = Sampler::default();
        // The first look is a baseline: nothing that already happened is told.
        let old = op("old", 1, "succeeded", 100);
        assert!(observe(&mut s, server, &[("files", "3")], vec![old.clone()]).is_empty());
        // A new operation and a changed resource.
        let told = observe(
            &mut s,
            server,
            &[("files", "4"), ("motd", "5")],
            vec![op("a", 2, "running", 10), old.clone()],
        );
        let kinds: Vec<_> = told
            .iter()
            .map(|(k, d)| (*k, d["resource"].clone(), d["operationId"].clone()))
            .collect();
        assert!(kinds.contains(&("resource.changed", json!("files"), serde_json::Value::Null)));
        assert!(kinds.contains(&("resource.changed", json!("motd"), serde_json::Value::Null)));
        assert!(kinds.contains(&("operation.progress", serde_json::Value::Null, json!("a"))));
        assert_eq!(told.len(), 3);
        // Unchanged: nothing.
        let same = vec![op("a", 2, "running", 10), old.clone()];
        assert!(observe(&mut s, server, &[("files", "4"), ("motd", "5")], same).is_empty());
        // Progress, then the finish once; an operation that started and ended
        // between two looks is still told as finished.
        let told = observe(
            &mut s,
            server,
            &[("files", "4"), ("motd", "5")],
            vec![op("a", 2, "running", 60), old.clone()],
        );
        assert_eq!(told.len(), 1);
        assert_eq!(told[0].1["progressPercent"], 60);
        let told = observe(
            &mut s,
            server,
            &[("files", "4"), ("motd", "5")],
            vec![
                op("b", 3, "failed", 0),
                op("a", 2, "succeeded", 100),
                old.clone(),
            ],
        );
        let finished: Vec<_> = told
            .iter()
            .filter(|(k, _)| *k == "operation.finished")
            .map(|(_, d)| d["operationId"].clone())
            .collect();
        assert_eq!(finished, [json!("b"), json!("a")]);
        assert!(
            told.iter()
                .all(|(_, d)| d.get("actor").is_none() && d.get("summary").is_none())
        );
        let again = vec![op("b", 3, "failed", 0), op("a", 2, "succeeded", 100), old];
        assert!(observe(&mut s, server, &[("files", "4"), ("motd", "5")], again).is_empty());
    }

    #[tokio::test]
    async fn resume_replays_then_reports_ready() {
        let events = Arc::new(Events::default());
        let device = Uuid::nil();
        events.publish("host.update", None, None, Gate::HostView, json!({"n": 1}));
        let cursor = events.cursor(device, 1);
        events.publish("host.update", None, None, Gate::HostView, json!({"n": 2}));
        let authority = Arc::new(Fixed(Mutex::new(Ok(view(&[])))));
        let (live, high, start) = events.admit(device, Some(&cursor)).unwrap();
        let s = Stream {
            events: events.clone(),
            authority,
            device,
            live,
            high,
            start,
            view: view(&[]),
            limits: QUICK,
        };
        let (tx, mut rx) = mpsc::channel::<Bytes>(64);
        let _pumping = tokio::spawn(pump(s, tx));
        let (id, kind, data) = parse(&rx.recv().await.unwrap());
        assert_eq!(
            (kind.as_str(), data["n"].as_i64()),
            ("host.update", Some(2))
        );
        assert_eq!(id, events.cursor(device, 2));
        let (id, kind, data) = parse(&rx.recv().await.unwrap());
        assert_eq!((kind.as_str(), &data), ("ready", &json!({"resumed": true})));
        assert_eq!(id, events.cursor(device, 2));
    }
}
