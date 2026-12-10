//! In-process boundary for one server. No listener, credentials or SFTP startup.
//! The host supplies authenticated subjects and complete effective policy snapshots.
use crate::{
    config::HostConfiguration,
    host::{Host, HostError, HostShutdown, NetworkHost},
    identity::{Capability, DeviceId, PrincipalId, Resource, Subject, management::ManagementError},
};
use serde::{Deserialize, Serialize};
use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use uuid::Uuid;
use vesta_state::{Clock, StateDatabase};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerSubject {
    pub host_id: Uuid,
    pub server_id: Uuid,
    pub account_id: Uuid,
    pub device_id: Uuid,
    pub generation: u64,
    pub issued_at_ms: i64,
    pub expires_at_ms: i64,
    pub capabilities: Vec<String>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServerRole {
    /// Host-owner expansion, confined to this worker's server services.
    Owner,
    Admin,
    EditedBuiltin {
        role: String,
        rank: i32,
    },
    Custom {
        id: Uuid,
        rank: i32,
    },
    Maintainer,
    Moderator,
    Viewer,
    /// Old policies spelled Pack User `player`.
    #[serde(rename = "pack-user", alias = "player")]
    PackUser,
}
impl ServerRole {
    pub fn for_effective(role: crate::machine::owners::EffectiveRole) -> Self {
        use crate::machine::owners::{EffectiveRole, ServerRole as HostRole};
        match role {
            EffectiveRole::PrimaryOwner | EffectiveRole::Owner => Self::Owner,
            EffectiveRole::Custom { id, rank } => Self::Custom { id, rank },
            EffectiveRole::EditedBuiltin { role, rank } => Self::EditedBuiltin {
                role: role.id().into(),
                rank,
            },
            EffectiveRole::Server(role) => match role {
                HostRole::Admin => Self::Admin,
                HostRole::Maintainer => Self::Maintainer,
                HostRole::Moderator => Self::Moderator,
                HostRole::Viewer => Self::Viewer,
                HostRole::PackUser => Self::PackUser,
            },
        }
    }

    pub(crate) fn server_role(&self) -> Option<crate::machine::owners::ServerRole> {
        use crate::machine::owners::ServerRole as HostRole;
        match self {
            Self::Owner | Self::Custom { .. } => None,
            Self::EditedBuiltin { role, .. } => HostRole::parse(role).ok(),
            Self::Admin => Some(HostRole::Admin),
            Self::Maintainer => Some(HostRole::Maintainer),
            Self::Moderator => Some(HostRole::Moderator),
            Self::Viewer => Some(HostRole::Viewer),
            Self::PackUser => Some(HostRole::PackUser),
        }
    }

    pub fn capabilities(&self) -> impl Iterator<Item = Capability> + '_ {
        let caps = self.server_role().map_or_else(
            || crate::identity::BuiltinRole::Owner.capabilities(),
            crate::machine::owners::ServerRole::capabilities,
        );
        caps.iter().copied().filter(|&capability| {
            !matches!(self, Self::Custom { .. } | Self::EditedBuiltin { .. })
                && self.permits_projection(capability)
                && (capability != Capability::AccessSourcesManage || matches!(self, Self::Owner))
        })
    }

    pub fn permits_projection(&self, capability: Capability) -> bool {
        !capability.local_only()
            && !matches!(
                capability,
                Capability::DevicesRevoke
                    | Capability::CredentialsManage
                    | Capability::SecurityManage
            )
            && (capability == Capability::AccessSourcesManage || !capability.host_scoped())
            && capability != Capability::LifecycleEnable
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerGrant {
    pub account_id: Uuid,
    pub device_id: Uuid,
    pub role: ServerRole,
    pub capabilities: Vec<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerActivityIdentity {
    pub display_name: String,
    pub device_name: String,
}

pub type WhitelistRoles =
    std::collections::BTreeMap<String, std::collections::BTreeMap<Uuid, String>>;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerPolicy {
    pub host_id: Uuid,
    pub server_id: Uuid,
    pub generation: u64,
    pub grants: Vec<WorkerGrant>,
    /// Verified profiles of machine owners, independent of the devices they use.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub whitelist_owners: std::collections::BTreeMap<Uuid, String>,
    /// Verified profiles by effective role. Empty roles are included for settings validation.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub whitelist_roles: WhitelistRoles,
    /// Display labels keyed by the grant's device, separate from authorization.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub activity_identities: std::collections::BTreeMap<Uuid, WorkerActivityIdentity>,
    /// Corroborates this Host-layer ability independently of server grants.
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub access_sources_accounts: std::collections::BTreeSet<Uuid>,
}
/// Cloneable admission handle; dropping it never stops the game. The owner must
/// retain Worker until shutdown completes (including a timeout return).
#[derive(Clone)]
pub struct WorkerHandle {
    network: NetworkHost,
    host_id: Uuid,
    server_id: Uuid,
    active_generation: Arc<AtomicU64>,
}
/// The service owner retains the existing runtime, readiness, save leases and
/// supervisor binding. Construction does not enroll identities or start listeners.
pub struct Worker {
    host: Host,
    handle: WorkerHandle,
}
pub enum WorkerShutdown {
    Complete,
    TimedOut(Box<Worker>),
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveSupervisionInfo {
    pub server_id: Uuid,
    pub generation_id: Option<String>,
    pub supervisor_version: Option<String>,
    pub supervisor_update_pending: bool,
    pub state_db_path: Option<std::path::PathBuf>,
}

/// The latest in-process game observations for a server card.
#[derive(Clone, Copy)]
pub struct ServerActivity {
    pub lifecycle: Option<crate::motd::State>,
    pub players_online: Option<u32>,
    pub players_max: Option<u32>,
}

impl ServerActivity {
    pub fn read(host: &NetworkHost) -> Option<Self> {
        let runtime = host.runtime();
        let game = runtime.game_snapshot().ok()?;
        let ping = runtime
            .readiness()
            .ok()
            .filter(|view| game.generation.is_some() && view.generation == game.generation)
            .and_then(|view| view.players);
        let players_online = runtime
            .last_player_count(game.generation)
            .map(|(online, _)| online)
            .or(ping.map(|(online, _)| online));
        Some(Self {
            lifecycle: host.sleep().public_state(runtime).ok(),
            players_online,
            players_max: ping
                .map(|(_, max)| max)
                .or_else(|| runtime.last_player_max(game.generation)),
        })
    }
}

/// One operation as the Host events stream reports it: no actor, summary or
/// other detail (that stays on `GET operations/{id}`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OperationSample {
    pub id: String,
    pub seq: i64,
    pub kind: &'static str,
    pub state: &'static str,
    pub progress_percent: u8,
    pub terminal: bool,
    pub outcome: Option<&'static str>,
}

/// Host-side observations for the Host events stream, read in one pass
/// without any caller authority: the newest change of each resource and the
/// server's most recent operations.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EventSample {
    /// v1 resource name to the audit revision of its newest change.
    pub resources: std::collections::BTreeMap<String, String>,
    /// Newest first, at most [`EVENT_OPERATIONS`].
    pub operations: Vec<OperationSample>,
}
/// How many recent operations one event sample reads.
pub const EVENT_OPERATIONS: usize = 16;

impl EventSample {
    pub fn read(host: &NetworkHost) -> Option<Self> {
        let mut resources = host.management().resource_heads().ok()?;
        if let Ok(marker) = host.releases().offering_marker() {
            resources.insert("packSync".into(), marker);
        }
        let operations = host
            .management()
            .authorize("trusted-worker", Capability::TasksView, None)
            .ok()
            .and_then(|subject| {
                host.runtime()
                    .operations_service()
                    .activity_page(&subject, 0, true, EVENT_OPERATIONS, None, None, false)
                    .ok()
            })
            .unwrap_or_default()
            .into_iter()
            .map(|(summary, activity)| OperationSample {
                id: summary.id.as_str().to_owned(),
                seq: summary.seq,
                kind: activity.kind,
                state: summary.state.as_str(),
                progress_percent: summary.progress_percent,
                terminal: summary.state.is_terminal(),
                outcome: activity.outcome,
            })
            .collect();
        Some(Self {
            resources,
            operations,
        })
    }
}

/// Stable seam for future authenticated IPC. Subjects and policy are data only;
/// the returned facade is the temporary in-process dispatch adapter.
pub trait ServerWorker: Send + Sync {
    fn card_activity(&self) -> Option<ServerActivity> {
        None
    }
    /// Host-side observation for the Host events stream (no caller authority).
    fn event_sample(&self) -> Option<EventSample> {
        None
    }
    fn server_id(&self) -> Uuid;
    /// Only the immutable published asset service; never management authority.
    fn public_resource_packs(&self) -> Option<crate::resource_packs::hosting::Handle> {
        None
    }
    fn sync_policy(&self, policy: WorkerPolicy) -> Result<(), ManagementError>;
    fn authorize(&self, subject: ServerSubject) -> Result<NetworkHost, ManagementError>;
    /// Host-side observation of the game for the registry (no caller
    /// authority involved). `None` when the worker cannot report it.
    fn observed_state(&self) -> Option<crate::machine::registry::ServerState> {
        None
    }
    fn live_supervision(&self) -> Option<LiveSupervisionInfo> {
        None
    }
    /// Host-side observation: the quoted SHA-256 ETag of the server's branding
    /// icon, `None` when there is none or the worker cannot report it.
    fn icon_etag(&self) -> Option<String> {
        None
    }
    fn game_icon_etag(&self) -> Option<String> {
        None
    }
    /// Host-side observation: the Minecraft version the server's software runs.
    fn minecraft_version(&self) -> Option<String> {
        None
    }
    fn branding_name(&self) -> Option<String> {
        None
    }
    fn icon_source(&self) -> crate::identity::management::permissions::branding::IconSource {
        Default::default()
    }
    fn startup_report(&self) -> Option<crate::machine::startup::StartupReport> {
        None
    }
    fn configured_startup(&self) -> crate::machine::startup::StartupAction {
        Default::default()
    }
}
/// Open a separate process owner from a trusted, managed configuration.
pub type SupervisorOpener =
    fn(&HostConfiguration) -> vesta_supervisor::Result<vesta_supervisor::RemoteProcess>;

impl Worker {
    pub fn open(
        config: HostConfiguration,
        clock: Arc<dyn Clock>,
        supervisor: Option<vesta_supervisor::RemoteProcess>,
        host_id: Uuid,
        server_id: Uuid,
    ) -> Result<Self, HostError> {
        Self::open_with_startup(
            config,
            clock,
            supervisor,
            host_id,
            server_id,
            Default::default(),
        )
    }

    pub fn open_with_startup(
        config: HostConfiguration,
        clock: Arc<dyn Clock>,
        supervisor: Option<vesta_supervisor::RemoteProcess>,
        host_id: Uuid,
        server_id: Uuid,
        startup: crate::machine::startup::StartupMode,
    ) -> Result<Self, HostError> {
        Self::open_bound(config, clock, supervisor, host_id, server_id, startup, None)
    }

    /// Install current Host authority before startup events or schedules can act.
    pub fn open_with_policy(
        config: HostConfiguration,
        clock: Arc<dyn Clock>,
        supervisor: Option<vesta_supervisor::RemoteProcess>,
        policy: WorkerPolicy,
        startup: crate::machine::startup::StartupMode,
    ) -> Result<Self, HostError> {
        Self::open_bound(
            config,
            clock,
            supervisor,
            policy.host_id,
            policy.server_id,
            startup,
            Some(policy),
        )
    }

    fn open_bound(
        config: HostConfiguration,
        clock: Arc<dyn Clock>,
        supervisor: Option<vesta_supervisor::RemoteProcess>,
        host_id: Uuid,
        server_id: Uuid,
        startup: crate::machine::startup::StartupMode,
        policy: Option<WorkerPolicy>,
    ) -> Result<Self, HostError> {
        if host_id.is_nil() || server_id.is_nil() || host_id == server_id {
            return Err(HostError::Supervisor("worker_binding_invalid"));
        }
        let generation = policy.as_ref().map_or(0, |policy| policy.generation);
        let host = Host::open_bound(
            config,
            clock,
            supervisor,
            Some((host_id, server_id, policy)),
            startup,
        )?;
        let handle = WorkerHandle {
            network: host.network_handle(),
            host_id,
            server_id,
            active_generation: Arc::new(AtomicU64::new(generation)),
        };
        Ok(Self { host, handle })
    }
    /// Registry is the authority for whether a worker exists. Configuration and
    /// supervisor are trusted host-local inputs, never request-supplied paths.
    pub fn from_registry(
        entry: Option<&crate::machine::registry::ServerEntry>,
        config: HostConfiguration,
        clock: Arc<dyn Clock>,
        supervisor: Option<vesta_supervisor::RemoteProcess>,
        host_id: Uuid,
    ) -> Result<Option<Self>, HostError> {
        match entry {
            None => Ok(None),
            Some(entry)
                if matches!(
                    entry.state,
                    crate::machine::registry::ServerState::Deleted
                        | crate::machine::registry::ServerState::Disabled
                ) =>
            {
                Ok(None)
            }
            Some(entry) => Self::open(
                config.with_registry_name(entry.name.clone()),
                clock,
                supervisor,
                host_id,
                entry.server_id,
            )
            .map(Some),
        }
    }
    pub fn handle(&self) -> WorkerHandle {
        self.handle.clone()
    }
    pub fn set_update_barrier(&self, barrier: Arc<crate::machine::UpdateBarrier>) {
        self.host.set_update_barrier(barrier);
    }
    pub(crate) fn recover_removal_fence(&self, generation: u64) -> vesta_state::Result<()> {
        crate::identity::worker_policy::recover_removal_fence(
            self.handle.network.database(),
            generation,
        )
    }
    /// Fence automation execution while the Host checks jobs and commits disablement.
    pub fn disable_guard(&self) -> Result<std::sync::MutexGuard<'_, ()>, &'static str> {
        self.host.automation().disable_guard()
    }

    pub fn disable_blocker(&self) -> Result<Option<&'static str>, vesta_state::StateError> {
        self.handle.network.database().read(|c| {
            for (sql, code) in [
                ("SELECT EXISTS(SELECT 1 FROM backup_jobs WHERE kind IN ('restore','restore_in_place') AND state IN ('awaiting_confirmation','queued','running','recovery_required'))", "restore_job_active"),
                ("SELECT EXISTS(SELECT 1 FROM backup_jobs WHERE kind IN ('backup','verify') AND state IN ('queued','running'))", "backup_job_active"),
            ] {
                if c.query_row(sql, [], |row| row.get::<_, bool>(0))? {
                    return Ok(Some(code));
                }
            }
            let exists: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='software_jobs')", [], |row| row.get(0))?;
            if exists && c.query_row("SELECT EXISTS(SELECT 1 FROM software_jobs WHERE state IN ('queued','staging','activating','recovery_required'))", [], |row| row.get::<_, bool>(0))? {
                return Ok(Some("server_busy"));
            }
            Ok(None)
        })
    }

    pub fn mark_disabled(&self) -> crate::Result<()> {
        self.host.automation().mark_disabled()
    }

    pub fn request_system_shutdown(&self) -> Result<(), HostError> {
        self.host.request_system_shutdown()
    }
    pub fn request_detach(&self) {
        self.host.request_detach();
    }
    pub fn advance_detach(&self) {
        self.host.advance_detach();
    }
    pub fn shutdown_detached(self, timeout: Duration) -> Result<WorkerShutdown, HostError> {
        let Self { host, handle } = self;
        match host.shutdown_detached(timeout)? {
            HostShutdown::Complete => Ok(WorkerShutdown::Complete),
            HostShutdown::TimedOut(host) => Ok(WorkerShutdown::TimedOut(Box::new(Self {
                host: *host,
                handle,
            }))),
        }
    }
    pub fn advance_system_shutdown(&self) -> bool {
        self.host.advance_system_shutdown()
    }
    pub fn shutdown_system(self, timeout: Duration) -> Result<WorkerShutdown, HostError> {
        let Self { host, handle } = self;
        match host.shutdown_system(timeout)? {
            HostShutdown::Complete => Ok(WorkerShutdown::Complete),
            HostShutdown::TimedOut(host) => Ok(WorkerShutdown::TimedOut(Box::new(Self {
                host: *host,
                handle,
            }))),
        }
    }
    pub fn shutdown(self, timeout: Duration) -> Result<WorkerShutdown, HostError> {
        let Self { host, handle } = self;
        match host.shutdown(timeout)? {
            HostShutdown::Complete => Ok(WorkerShutdown::Complete),
            HostShutdown::TimedOut(host) => Ok(WorkerShutdown::TimedOut(Box::new(Self {
                host: *host,
                handle,
            }))),
        }
    }
}
impl ServerWorker for WorkerHandle {
    fn card_activity(&self) -> Option<ServerActivity> {
        ServerActivity::read(&self.network)
    }
    fn event_sample(&self) -> Option<EventSample> {
        EventSample::read(&self.network)
    }
    fn minecraft_version(&self) -> Option<String> {
        Some(self.network.minecraft_version()).filter(|version| !version.is_empty())
    }
    fn branding_name(&self) -> Option<String> {
        crate::identity::management::permissions::branding::stored_name(self.network.database())
    }
    fn startup_report(&self) -> Option<crate::machine::startup::StartupReport> {
        self.network.sleep().startup_report().ok().flatten()
    }
    fn configured_startup(&self) -> crate::machine::startup::StartupAction {
        self.network
            .sleep()
            .on_agent_start_explicit(self.network.configuration().on_agent_start_explicit())
            .ok()
            .flatten()
            .into()
    }
    fn icon_etag(&self) -> Option<String> {
        let game = self.network.files().server_icon_root().ok().flatten();
        crate::identity::management::permissions::branding::stored_icon_etag(
            self.network.database(),
            game.as_deref(),
        )
    }
    fn public_resource_packs(&self) -> Option<crate::resource_packs::hosting::Handle> {
        Some(self.network.resource_packs().clone())
    }
    fn game_icon_etag(&self) -> Option<String> {
        self.network
            .files()
            .game_icon()
            .ok()?
            .map(|bytes| crate::identity::management::permissions::branding::icon_etag(&bytes))
    }
    fn icon_source(&self) -> crate::identity::management::permissions::branding::IconSource {
        crate::identity::management::permissions::branding::stored_icon_source(
            self.network.database(),
        )
    }
    fn server_id(&self) -> Uuid {
        self.server_id
    }
    fn observed_state(&self) -> Option<crate::machine::registry::ServerState> {
        use crate::machine::registry::ServerState;
        use vesta_game_runtime::readiness::Readiness;
        Some(match self.network.runtime().readiness().ok()?.readiness {
            Readiness::Stopped => match self.network.sleep().public_state(self.network.runtime()) {
                Ok(crate::motd::State::Sleeping) => ServerState::Sleeping,
                Ok(crate::motd::State::Waking) => ServerState::Starting,
                _ => ServerState::Stopped,
            },
            Readiness::Starting => ServerState::Starting,
            Readiness::Ready => ServerState::Online,
            Readiness::Degraded(_) => ServerState::Failed,
        })
    }
    fn live_supervision(&self) -> Option<LiveSupervisionInfo> {
        let rt = self.network.runtime();
        let generation_id = rt
            .game_snapshot()
            .ok()
            .and_then(|s| s.generation)
            .map(|g| g.to_hex());
        let supervisor_version = rt.supervisor_version().ok().flatten();
        let supervisor_update_pending = rt.supervisor_update_pending().unwrap_or(false);
        let state_db_path = Some(
            self.network
                .database()
                .directory()
                .database_file()
                .to_path_buf(),
        );
        Some(LiveSupervisionInfo {
            server_id: self.server_id,
            generation_id,
            supervisor_version,
            supervisor_update_pending,
            state_db_path,
        })
    }
    fn sync_policy(&self, policy: WorkerPolicy) -> Result<(), ManagementError> {
        if policy.host_id != self.host_id || policy.server_id != self.server_id {
            return Err(ManagementError::Forbidden);
        }
        crate::identity::worker_policy::sync(self.network.database(), &policy)?;
        self.active_generation
            .fetch_max(policy.generation, Ordering::AcqRel);
        Ok(())
    }
    fn authorize(&self, subject: ServerSubject) -> Result<NetworkHost, ManagementError> {
        let trusted = TrustedAuthorization {
            db: self.network.database().clone(),
            host_id: self.host_id,
            server_id: self.server_id,
            active_generation: self.active_generation.clone(),
            bans_path: self
                .network
                .configuration()
                .game()
                .join(crate::host::BANS_FILE),
            subject,
        };
        trusted.authenticate()?;
        Ok(self.network.clone().with_trusted(trusted))
    }
}
pub(crate) struct TrustedAuthorization {
    db: StateDatabase,
    host_id: Uuid,
    server_id: Uuid,
    active_generation: Arc<AtomicU64>,
    bans_path: std::path::PathBuf,
    subject: ServerSubject,
}
impl TrustedAuthorization {
    pub(crate) fn server_id(&self) -> Uuid {
        self.server_id
    }
    pub(crate) fn expires_at_ms(&self) -> i64 {
        self.subject.expires_at_ms
    }
    pub(crate) fn check_pack_ban(&self) -> Result<(), ManagementError> {
        let player =
            crate::identity::minecraft::MinecraftUuid::parse(&self.subject.account_id.to_string())
                .map_err(|_| ManagementError::SessionInvalid)?;
        let bans = crate::minecraft_admission::BanList::load(&self.bans_path)
            .map_err(|_| ManagementError::Unavailable)?;
        if bans.contains(player) {
            return Err(ManagementError::Forbidden);
        }
        Ok(())
    }
    pub(crate) fn authenticate(&self) -> Result<Subject, ManagementError> {
        let s = &self.subject;
        let now = self.db.clock().millis();
        if self.active_generation.load(Ordering::Acquire) == 0
            || s.generation != self.active_generation.load(Ordering::Acquire)
            || s.host_id != self.host_id
            || s.server_id != self.server_id
            || s.issued_at_ms > now
            || s.expires_at_ms <= now
            || s.expires_at_ms
                .checked_sub(s.issued_at_ms)
                .is_none_or(|ttl| ttl > 30_000 || ttl <= 0)
        {
            return Err(ManagementError::SessionInvalid);
        }
        let subject = Subject {
            principal: PrincipalId::parse(&s.account_id.to_string())?,
            device: DeviceId::parse(&s.device_id.to_string())?,
        };
        crate::identity::worker_policy::authenticate(&self.db, s, &subject)?;
        Ok(subject)
    }
    pub(crate) fn authorize(
        &self,
        capability: Capability,
        resource: Option<&Resource>,
    ) -> Result<Subject, ManagementError> {
        let subject = self.authenticate()?;
        if !self
            .subject
            .capabilities
            .iter()
            .any(|c| c == capability.id())
        {
            return Err(ManagementError::Forbidden);
        }
        let allowed = self
            .db
            .read_with(|tx| {
                crate::identity::policy_in(
                    tx.connection(),
                    self.db.server_id(),
                    self.db.clock().millis(),
                    Some(&subject),
                )
                .map(|p| p.check(capability, resource).allowed())
            })
            .map_err(|_| ManagementError::Unavailable)?;
        if !allowed {
            return Err(ManagementError::Forbidden);
        }
        Ok(subject)
    }
}

/// Tests in dependent crates have no Agent binary. Run the same supervisor IPC
/// against their disposable state, with an independently driven listener.
#[cfg(any(test, feature = "test-support"))]
pub fn open_test_supervisor(
    config: &HostConfiguration,
) -> vesta_supervisor::Result<vesta_supervisor::RemoteProcess> {
    let launch = crate::host::supervised_launch(config).map_err(|error| error.code())?;
    launch
        .state
        .prepare()
        .map_err(|_| "supervisor_state_unavailable")?;
    let client = Arc::new(vesta_supervisor::SupervisorClient::new(&launch.state)?);
    let hello = match vesta_supervisor::probe(&client)? {
        Some(hello) => hello,
        None => spawn_test_supervisor(config, &client)?,
    };
    let mut remote =
        vesta_supervisor::RemoteProcess::attach_status(client, launch.identity, hello)?;
    let config = config.clone();
    remote.manage_lifetime(move |client| spawn_test_supervisor(&config, client));
    Ok(remote)
}

#[cfg(any(test, feature = "test-support"))]
fn spawn_test_supervisor(
    config: &HostConfiguration,
    client: &vesta_supervisor::SupervisorClient,
) -> vesta_supervisor::Result<vesta_supervisor::wire::Hello> {
    let launch = crate::host::supervised_launch(config).map_err(|error| error.code())?;
    let config = vesta_supervisor::SupervisorConfig {
        state: launch.state,
        launch: launch.spec,
        launch_identity: launch.identity,
        restart: launch.restart,
    };
    let thread = std::thread::spawn(move || {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap()
            .block_on(vesta_supervisor::run_with_shutdown(
                config,
                std::future::pending(),
            ))
    });
    let until = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(hello) = vesta_supervisor::probe(client)? {
            return Ok(hello);
        }
        if thread.is_finished() {
            return Err(thread
                .join()
                .unwrap()
                .err()
                .unwrap_or("supervisor_exited_during_start"));
        }
        if std::time::Instant::now() >= until {
            return Err("supervisor_start_timed_out");
        }
    }
}
