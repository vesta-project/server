//! Every route the Host listener serves, in match order.
//!
//! The dispatcher, the update fence, the owner gate, the worker pools,
//! conditional reads, pack tickets and the destructive-call audit all read
//! their facts from this table, so a route's policy lives in one row.
//! Per-server management suffixes forwarded to a worker are listed by area;
//! the worker's own handlers own the exact sub-routes and their capabilities.
use crate::realtime::StreamKind;
use http::Method;
use vesta_control::identity::Capability;

/// Which request methods a row accepts.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Verb {
    Any,
    Get,
    /// GET or HEAD.
    Read,
    Post,
    Put,
    Patch,
    Delete,
}
impl Verb {
    fn accepts(self, method: &Method) -> bool {
        match self {
            Self::Any => true,
            Self::Get => method == Method::GET,
            Self::Read => method == Method::GET || method == Method::HEAD,
            Self::Post => method == Method::POST,
            Self::Put => method == Method::PUT,
            Self::Patch => method == Method::PATCH,
            Self::Delete => method == Method::DELETE,
        }
    }
}

/// What the caller must present before the handler runs.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Auth {
    /// No credentials.
    Public,
    /// Device, PAKE or account proof in the request; no bearer yet.
    Enrollment,
    /// A `Pake` link capability, otherwise a host session.
    PakeOrSession,
    /// A host session bearer (or, where `ticket` is set, a pack ticket).
    Session,
}

/// Who may call a session route, checked by the dispatcher before the handler.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Scope {
    /// The handler or worker checks the role or capability it needs.
    Handler,
    /// Host owners only.
    Owner,
    /// Host owners, or accounts holding any of these delegated host capabilities.
    OwnerOr(&'static [Capability]),
}

/// Whether a host update holds the route's mutations back. GET and HEAD are never held.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Fence {
    /// Never held: update control itself, and the streamed pack upload
    /// (its plan and apply steps are fenced).
    Exempt,
    /// Held only during cutover.
    Cutover,
    /// Refused while an update is preparing, and held during cutover.
    Preparing,
}

/// Which bounded job pool runs the request.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Pool {
    Default,
    Read,
    Enrollment,
    /// Enrollment, behind the per-peer session limiter.
    Session,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Handler {
    Here,
    Discovery,
    PublicResourcePacks,
    SessionChallenge,
    SessionKeyChallenge,
    SessionComplete,
    /// PAKE, account proof, claim, link submission, invite redemption, sign-in.
    Pairing,
    Stream(StreamKind),
    /// A removed path: `410 legacy_endpoint_removed`.
    Retired,
    /// `GET /v1/events`: the Host events stream (`host-events-v1`).
    Events,
    Logout,
    Cards,
    ServerSummary,
    /// 405 with this `Allow` value on a native v1 resource.
    NativeMethod(&'static str),
    ServerSettings,
    ServerPower,
    ServerOperations,
    /// Files, trash and uploads (`server-files-v1`).
    ServerFiles,
    /// Backups, their settings and export (`server-backups-v1`).
    ServerBackups,
    /// Worlds and the active world's datapacks (`server-worlds-v1`).
    ServerWorlds,
    /// Software, its releases, and plan-then-apply changes (`server-software-v1`).
    ServerSoftware,
    /// The client pack: draft, releases, server link, install plans (`server-pack-v1`).
    ServerPack,
    /// The hosted resource pack: draft, builds, activation plans
    /// (`server-resource-packs-v1`). Not the anonymous player download.
    ServerResourcePacks,
    /// Content: inventory, installs, toggles, removal and update plans
    /// (`server-content-v1`).
    ServerContent,
    /// Automations (`server-automation-v1`) and the notification inbox
    /// (`server-notifications-v1`).
    ServerAutomation,
    /// Settings documents answered by the server's worker: appearance, MOTD,
    /// sleep, EULA, properties, Java, SFTP and the audit record
    /// (`server-appearance-v1`, `server-motd-v1`, ... `server-audit-v1`).
    ServerDocuments,
    /// One server's storage use, from the Host's measurement (`server-storage-v1`).
    ServerStorageV1,
    /// Who is online, and the whitelist, operator and ban lists
    /// (`server-players-v1`).
    ServerPlayers,
    /// Console history and commands (`server-console-v1`).
    ServerConsole,
    /// Stored metrics history, its settings and a capture (`server-metrics-v1`).
    ServerMetrics,
    /// Members, roles, invitations and devices, answered by the Host
    /// (`server-members-v1`).
    ServerMembers,
    /// `DELETE /v1/servers/{id}`: always soft (`removed-servers-v1`).
    RemoveServerV1,
    /// `/v1/removed-servers`: list, restore, purge (`removed-servers-v1`).
    RemovedServersV1,
    /// `/v1/host/storage/plans`: plan, then apply (`storage-cleanup-v1`).
    StoragePlans,
    /// `POST /v1/servers`: plan a new, pack, restored or imported server as a
    /// Host operation (`server-create-v1`).
    CreateServerV1,
    /// `/v1/host/operations/{opId}`: create and import operations, their
    /// apply, cancel, resolve and start (`server-create-v1`).
    HostOperationsV1,
    /// `POST /v1/host/uploads`, `GET`/`DELETE /v1/host/uploads/{id}` (`server-create-v1`).
    HostUploadsV1,
    /// `PUT /v1/host/uploads/{id}`: a chunk streamed into the private file.
    HostUploadChunk,
    /// The import picker, candidates, inspection and resource plans (`server-create-v1`).
    HostFoldersV1,
    /// `/v1/catalogue/*`: what a server can be created from (`catalogue-v1`).
    CatalogueV1,
    /// `/v1/host/people` and `/v1/host/roles` (`host-people-v1`).
    HostPeopleV1,
    /// `GET /v1/host/audit` (`host-audit-v1`).
    HostAuditV1,
    ServerEnablement,
    ServerDefaultAccess,
    ServerAccess,
    ServerStartup,
    ServerStorage,
    PackTicket,
    PackSync,
    PackArtifact,
    Worker,
    HostInfo,
    Update,
    HostSettings,
    Storage,
    OwnersList,
    Ownership,
    Devices,
    RevokeDevice,
    LinkCodes,
    Links,
    NotFound,
}

pub(super) struct Route {
    pub verb: Verb,
    /// `/`-separated segments. `{id}` matches one segment; a final `*` matches
    /// one or more segments (an empty one included, as in a trailing slash).
    pub path: &'static str,
    pub auth: Auth,
    pub scope: Scope,
    pub fence: Fence,
    pub pool: Pool,
    pub handler: Handler,
    /// The request may carry a query string.
    pub query: bool,
    /// A GET reply carries an ETag and honours If-None-Match.
    pub etag: bool,
    /// A pack ticket stands in for its session here.
    pub ticket: bool,
    /// Irreversible or authority-removing. Every authenticated call is recorded
    /// with account, device, time and target under this action name.
    pub destructive: Option<&'static str>,
}
impl Route {
    fn matches(&self, method: &Method, path: &str) -> bool {
        if !self.verb.accepts(method) {
            return false;
        }
        let mut given = path.split('/');
        let mut pattern = self.path.split('/').peekable();
        while let Some(want) = pattern.next() {
            if want == "*" && pattern.peek().is_none() {
                return given.next().is_some();
            }
            match given.next() {
                Some(_) if want == "{id}" => {}
                Some(segment) if segment == want => {}
                _ => return false,
            }
        }
        given.next().is_none()
    }
    /// Native v1 routes: problem+json errors, and a strong ETag over the body
    /// where the row has `etag`.
    pub fn native(&self) -> bool {
        matches!(
            self.handler,
            Handler::Cards
                | Handler::Events
                | Handler::ServerSummary
                | Handler::NativeMethod(_)
                | Handler::ServerSettings
                | Handler::ServerPower
                | Handler::ServerOperations
                | Handler::ServerFiles
                | Handler::ServerBackups
                | Handler::ServerWorlds
                | Handler::ServerSoftware
                | Handler::ServerPack
                | Handler::PackTicket
                | Handler::PackSync
                | Handler::PackArtifact
                | Handler::ServerResourcePacks
                | Handler::ServerContent
                | Handler::ServerAutomation
                | Handler::ServerDocuments
                | Handler::ServerStorageV1
                | Handler::ServerPlayers
                | Handler::ServerConsole
                | Handler::ServerMetrics
                | Handler::ServerMembers
                | Handler::RemoveServerV1
                | Handler::RemovedServersV1
                | Handler::StoragePlans
                | Handler::CreateServerV1
                | Handler::HostOperationsV1
                | Handler::HostUploadsV1
                | Handler::HostUploadChunk
                | Handler::HostFoldersV1
                | Handler::CatalogueV1
                | Handler::HostPeopleV1
                | Handler::HostAuditV1
        )
    }
    /// Rows whose errors are problem details: the native routes, and the
    /// Host's unchanged owner, ownership, device, link-code and link-status
    /// paths (their success bodies are unchanged: an enrolling device reads
    /// link status over PAKE and its bytes stay as they are). Only errors
    /// change, and a PAKE caller, who has no session, gets just the `code` and
    /// a generic `title` (`problem::anonymous`, applied by the router).
    pub fn problem_errors(&self) -> bool {
        self.native()
            || matches!(self.handler, Handler::Stream(_))
                && !self.path.contains("/manage/")
                && !self.path.ends_with("/realtime")
            || matches!(
                self.handler,
                Handler::OwnersList
                    | Handler::Ownership
                    | Handler::Devices
                    | Handler::RevokeDevice
                    | Handler::LinkCodes
                    | Handler::Links
            )
    }
    /// The audit action for this call. Some rows decide from the body: power
    /// only when it force stops the game, a restore only when it overwrites
    /// the server's files (in place, or by resolving a recovery that way).
    /// Resolving an operation is audited by what the operation is (`path` is
    /// the request path): restoring a backup's safety snapshot, or dropping
    /// a suspended automation run. Keeping current files is not audited.
    pub fn destructive_for(&self, path: &str, body: &[u8]) -> Option<&'static str> {
        let member = |name: &str| {
            serde_json::from_slice::<serde_json::Value>(body)
                .ok()
                .and_then(|v| v.get(name)?.as_str().map(str::to_owned))
        };
        match self.handler {
            Handler::ServerPower => {
                (member("action").as_deref() == Some("forceStop")).then_some("lifecycle.kill")
            }
            Handler::ServerBackups if self.path.ends_with("/restore") => {
                // Anything but an explicit `asNew` is audited.
                (member("mode").as_deref() != Some("asNew")).then_some("backups.restore_in_place")
            }
            Handler::ServerOperations if self.path.ends_with("/resolve") => {
                let operation = path.rsplit('/').nth(1).unwrap_or_default();
                if operation.starts_with("backup-") {
                    (member("choice").as_deref() != Some("keepCurrent"))
                        .then_some("backups.restore_in_place")
                } else if operation.starts_with("automation-") {
                    (member("choice").as_deref() == Some("discard")).then_some("automation.discard")
                } else {
                    None
                }
            }
            _ => self.destructive,
        }
    }
    /// Per-server routes: 4 MiB bodies and their own body budget.
    pub fn server(&self) -> bool {
        self.path.starts_with("/v1/servers/")
    }
}

/// The row serving this request. Anything no row names, including a request
/// target that is not a path, gets the final catch-all row.
pub(super) fn lookup(method: &Method, path: &str) -> &'static Route {
    ROUTES
        .iter()
        .find(|route| route.matches(method, path))
        .unwrap_or(&ROUTES[ROUTES.len() - 1])
}

const fn row(verb: Verb, path: &'static str, handler: Handler) -> Route {
    Route {
        verb,
        path,
        auth: Auth::Session,
        scope: Scope::Handler,
        fence: Fence::Cutover,
        pool: Pool::Default,
        handler,
        query: false,
        etag: false,
        ticket: false,
        destructive: None,
    }
}
const fn public(verb: Verb, path: &'static str, handler: Handler) -> Route {
    Route {
        auth: Auth::Public,
        ..row(verb, path, handler)
    }
}
const fn enroll(path: &'static str, handler: Handler, pool: Pool) -> Route {
    Route {
        auth: Auth::Enrollment,
        pool,
        ..row(Verb::Post, path, handler)
    }
}
const fn owner(verb: Verb, path: &'static str, handler: Handler) -> Route {
    Route {
        scope: Scope::Owner,
        ..row(verb, path, handler)
    }
}
/// A removed Host path: an authenticated caller of any role gets
/// `410 legacy_endpoint_removed`. Never owner-gated, held by an update fence or
/// audited, and a query string is not an error: nothing here runs.
const fn retired(verb: Verb, path: &'static str) -> Route {
    Route {
        fence: Fence::Exempt,
        query: true,
        ..row(verb, path, Handler::Retired)
    }
}
/// Per-server route: queries pass through to the handler or worker.
const fn server(verb: Verb, path: &'static str, handler: Handler) -> Route {
    Route {
        query: true,
        ..row(verb, path, handler)
    }
}
/// Per-server area whose mutations the update fence refuses while preparing.
const fn fenced(path: &'static str) -> Route {
    Route {
        fence: Fence::Preparing,
        ..server(Verb::Any, path, Handler::Worker)
    }
}
/// Per-server conditional read answered by the host.
const fn access_read(path: &'static str, handler: Handler) -> Route {
    Route {
        pool: Pool::Read,
        etag: true,
        ..server(Verb::Get, path, handler)
    }
}

/// Native file read: read pool, a query, and a strong body ETag where `etag`.
const fn native_read(path: &'static str, etag: bool) -> Route {
    Route {
        pool: Pool::Read,
        query: true,
        etag,
        ..row(Verb::Get, path, Handler::ServerFiles)
    }
}
/// Native file change: refused while an update prepares.
const fn files_write(
    verb: Verb,
    path: &'static str,
    query: bool,
    destructive: Option<&'static str>,
) -> Route {
    Route {
        fence: Fence::Preparing,
        query,
        destructive,
        ..row(verb, path, Handler::ServerFiles)
    }
}

/// Native pack change: refused while an update prepares, as the old
/// `manage/pack` routes are.
const fn pack_write(
    verb: Verb,
    path: &'static str,
    query: bool,
    destructive: Option<&'static str>,
) -> Route {
    Route {
        fence: Fence::Preparing,
        query,
        destructive,
        ..row(verb, path, Handler::ServerPack)
    }
}

/// Native hosted resource pack change: refused while an update prepares, as
/// the old `manage/resource-packs` routes are.
const fn resource_packs_write(
    verb: Verb,
    path: &'static str,
    destructive: Option<&'static str>,
) -> Route {
    Route {
        fence: Fence::Preparing,
        destructive,
        ..row(verb, path, Handler::ServerResourcePacks)
    }
}

/// Native settings document read: read pool. The handler sets the
/// document's revision as its ETag.
const fn doc_read(path: &'static str) -> Route {
    Route {
        pool: Pool::Read,
        ..row(Verb::Get, path, Handler::ServerDocuments)
    }
}
/// Native settings document change, held at cutover like the old
/// `manage/*` route it replaces.
const fn doc_write(verb: Verb, path: &'static str) -> Route {
    row(verb, path, Handler::ServerDocuments)
}

/// Native backup or world read: read pool, never fenced.
const fn v1_read(path: &'static str, handler: Handler, query: bool, etag: bool) -> Route {
    Route {
        pool: Pool::Read,
        query,
        etag,
        ..row(Verb::Get, path, handler)
    }
}
/// Native backup change: refused while an update prepares, as the old
/// `manage/backups` and `manage/restore` routes are.
const fn backups_write(verb: Verb, path: &'static str, destructive: Option<&'static str>) -> Route {
    Route {
        fence: Fence::Preparing,
        destructive,
        ..row(verb, path, Handler::ServerBackups)
    }
}

/// A command for one online player: audited under `action`.
const fn player_action(path: &'static str, action: &'static str) -> Route {
    Route {
        destructive: Some(action),
        ..row(Verb::Post, path, Handler::ServerPlayers)
    }
}

use Handler as H;
use Verb as V;

const SERVERS_CREATE: &[Capability] = &[Capability::HostServersCreate];
const SERVERS_PURGE: &[Capability] = &[Capability::HostServersPurge];

pub(super) static ROUTES: &[Route] = &[
    // The hosted resource pack, managed by the Host owner. These rows come
    // before the anonymous player download `resource-packs/*` below, which
    // would otherwise answer GET and HEAD on `resource-packs/draft`,
    // `builds` and `plans`. Players only ever fetch
    // `resource-packs/{sha256}.zip`, one segment that none of these names
    // can be, so that path is unchanged. Every change is refused while an
    // update prepares, as the old routes are; applying a plan changes what
    // players are sent and is audited.
    v1_read(
        "/v1/servers/{id}/resource-packs",
        H::ServerResourcePacks,
        false,
        true,
    ),
    row(
        V::Any,
        "/v1/servers/{id}/resource-packs",
        H::NativeMethod("GET"),
    ),
    v1_read(
        "/v1/servers/{id}/resource-packs/draft",
        H::ServerResourcePacks,
        false,
        false,
    ),
    resource_packs_write(V::Patch, "/v1/servers/{id}/resource-packs/draft", None),
    row(
        V::Any,
        "/v1/servers/{id}/resource-packs/draft",
        H::NativeMethod("GET, PATCH"),
    ),
    resource_packs_write(V::Post, "/v1/servers/{id}/resource-packs/builds", None),
    row(
        V::Any,
        "/v1/servers/{id}/resource-packs/builds",
        H::NativeMethod("POST"),
    ),
    resource_packs_write(V::Post, "/v1/servers/{id}/resource-packs/plans", None),
    row(
        V::Any,
        "/v1/servers/{id}/resource-packs/plans",
        H::NativeMethod("POST"),
    ),
    resource_packs_write(
        V::Post,
        "/v1/servers/{id}/resource-packs/plans/{id}/apply",
        Some("resource_pack.apply"),
    ),
    row(
        V::Any,
        "/v1/servers/{id}/resource-packs/plans/{id}/apply",
        H::NativeMethod("POST"),
    ),
    // Anonymous.
    Route {
        query: true,
        ..public(V::Get, "/v1/here", H::Here)
    },
    Route {
        pool: Pool::Read,
        ..public(V::Get, "/v1/host/discovery", H::Discovery)
    },
    Route {
        query: true,
        ..public(
            V::Read,
            "/v1/servers/{id}/resource-packs/*",
            H::PublicResourcePacks,
        )
    },
    // Enrollment and sessions.
    enroll(
        "/v1/host/sessions/challenge",
        H::SessionChallenge,
        Pool::Session,
    ),
    enroll(
        "/v1/host/sessions/key-challenge",
        H::SessionKeyChallenge,
        Pool::Session,
    ),
    enroll("/v1/host/sessions", H::SessionComplete, Pool::Session),
    enroll("/v1/host/pake/start", H::Pairing, Pool::Enrollment),
    enroll("/v1/host/pake/finish", H::Pairing, Pool::Enrollment),
    enroll("/v1/host/accounts/challenge", H::Pairing, Pool::Enrollment),
    enroll("/v1/host/accounts/complete", H::Pairing, Pool::Enrollment),
    enroll("/v1/host/claim", H::Pairing, Pool::Enrollment),
    enroll("/v1/host/links", H::Pairing, Pool::Enrollment),
    enroll("/v1/host/invites/redeem", H::Pairing, Pool::Enrollment),
    enroll("/v1/host/sign-in", H::Pairing, Pool::Enrollment),
    row(V::Delete, "/v1/host/sessions/current", H::Logout),
    // Streams: WebSocket upgrades authenticated by the host session.
    row(
        V::Get,
        "/v1/servers/{id}/console/stream",
        H::Stream(StreamKind::Console),
    ),
    server(
        V::Get,
        "/v1/servers/{id}/files/follow",
        H::Stream(StreamKind::FileFollow),
    ),
    row(
        V::Get,
        "/v1/servers/{id}/metrics/stream",
        H::Stream(StreamKind::Metrics),
    ),
    row(
        V::Any,
        "/v1/servers/{id}/console/stream",
        H::NativeMethod("GET"),
    ),
    row(
        V::Any,
        "/v1/servers/{id}/files/follow",
        H::NativeMethod("GET"),
    ),
    row(
        V::Any,
        "/v1/servers/{id}/metrics/stream",
        H::NativeMethod("GET"),
    ),
    // Existing Host names use the same producers until the alias prune.
    server(
        V::Get,
        "/v1/servers/{id}/manage/console/stream",
        H::Stream(StreamKind::Console),
    ),
    server(
        V::Get,
        "/v1/servers/{id}/manage/files/follow",
        H::Stream(StreamKind::FileFollow),
    ),
    server(
        V::Get,
        "/v1/servers/{id}/manage/metrics/stream",
        H::Stream(StreamKind::Metrics),
    ),
    server(
        V::Get,
        "/v1/servers/{id}/realtime",
        H::Stream(StreamKind::Pack),
    ),
    row(V::Get, "/v1/host/realtime", H::Retired),
    // The Host events stream (SSE, `host-events-v1`). The handler checks the
    // session and filters every delivery by the caller's current grants; an
    // update never holds a read.
    Route {
        pool: Pool::Read,
        fence: Fence::Exempt,
        ..row(V::Get, "/v1/events", H::Events)
    },
    row(V::Any, "/v1/events", H::NativeMethod("GET")),
    // Servers on this Host. The old `/v1/host/servers` family (list, remove,
    // removed servers) is retired: `/v1/servers`, `DELETE /v1/servers/{id}` and
    // `/v1/removed-servers` replace it.
    retired(V::Any, "/v1/host/servers"),
    retired(V::Any, "/v1/host/servers/*"),
    Route {
        pool: Pool::Read,
        fence: Fence::Exempt,
        etag: true,
        ..row(V::Get, "/v1/servers", H::Cards)
    },
    Route {
        pool: Pool::Read,
        fence: Fence::Exempt,
        etag: true,
        ..row(V::Get, "/v1/servers/{id}", H::ServerSummary)
    },
    // Host-held settings. `enabled` is also refused while an update prepares;
    // the handler applies that fence (`ENABLEMENT_FENCE`) when the body sets it.
    row(V::Patch, "/v1/servers/{id}", H::ServerSettings),
    // Removing a server is always soft: it moves to the removed servers, from
    // which it can be restored. The handler checks `host.servers.remove`.
    Route {
        fence: Fence::Preparing,
        destructive: Some("server.remove"),
        ..row(V::Delete, "/v1/servers/{id}", H::RemoveServerV1)
    },
    // Creating or importing a server: one Host operation that plans, waits
    // for review, then applies (`server-create-v1`). Refused while an update
    // prepares, as the old `creates/*` and `imports/*` were. Importing a
    // folder stays with Host owners; the handler checks that.
    Route {
        fence: Fence::Preparing,
        scope: Scope::OwnerOr(SERVERS_CREATE),
        ..row(V::Post, "/v1/servers", H::CreateServerV1)
    },
    row(V::Any, "/v1/servers", H::NativeMethod("GET, POST")),
    row(
        V::Any,
        "/v1/servers/{id}",
        H::NativeMethod("GET, PATCH, DELETE"),
    ),
    // Power: one closed action per request. `forceStop` is audited as
    // `lifecycle.kill` (see `Route::destructive_for`).
    Route {
        fence: Fence::Preparing,
        ..row(V::Post, "/v1/servers/{id}/power", H::ServerPower)
    },
    row(V::Any, "/v1/servers/{id}/power", H::NativeMethod("POST")),
    // One read model over the server's operations journal. Operation progress
    // changes on every read, so these carry no ETag. Cancelling is allowed
    // while an update prepares: it helps work drain.
    Route {
        pool: Pool::Read,
        query: true,
        ..row(V::Get, "/v1/servers/{id}/operations", H::ServerOperations)
    },
    row(
        V::Any,
        "/v1/servers/{id}/operations",
        H::NativeMethod("GET"),
    ),
    Route {
        pool: Pool::Read,
        ..row(
            V::Get,
            "/v1/servers/{id}/operations/{id}",
            H::ServerOperations,
        )
    },
    row(
        V::Any,
        "/v1/servers/{id}/operations/{id}",
        H::NativeMethod("GET"),
    ),
    row(
        V::Post,
        "/v1/servers/{id}/operations/{id}/cancel",
        H::ServerOperations,
    ),
    row(
        V::Any,
        "/v1/servers/{id}/operations/{id}/cancel",
        H::NativeMethod("POST"),
    ),
    // Resolve an operation that needs recovery (an interrupted in-place
    // restore). Restoring its safety snapshot overwrites files: fenced like a
    // restore and audited (see `Route::destructive_for`).
    Route {
        fence: Fence::Preparing,
        ..row(
            V::Post,
            "/v1/servers/{id}/operations/{id}/resolve",
            H::ServerOperations,
        )
    },
    row(
        V::Any,
        "/v1/servers/{id}/operations/{id}/resolve",
        H::NativeMethod("POST"),
    ),
    // An automation run's steps.
    Route {
        pool: Pool::Read,
        query: true,
        ..row(
            V::Get,
            "/v1/servers/{id}/operations/{id}/steps",
            H::ServerOperations,
        )
    },
    row(
        V::Any,
        "/v1/servers/{id}/operations/{id}/steps",
        H::NativeMethod("GET"),
    ),
    // Backups. Reads run in the read pool; every change is refused while an
    // update prepares. Restore in place is audited (`Route::destructive_for`);
    // deleting a backup is irreversible. Fixed names come before `{id}`.
    v1_read("/v1/servers/{id}/backups", H::ServerBackups, true, true),
    backups_write(V::Post, "/v1/servers/{id}/backups", None),
    row(
        V::Any,
        "/v1/servers/{id}/backups",
        H::NativeMethod("GET, POST"),
    ),
    // The settings reply carries its own revision as the ETag.
    v1_read(
        "/v1/servers/{id}/backups/settings",
        H::ServerBackups,
        false,
        false,
    ),
    backups_write(V::Patch, "/v1/servers/{id}/backups/settings", None),
    backups_write(V::Delete, "/v1/servers/{id}/backups/settings", None),
    row(
        V::Any,
        "/v1/servers/{id}/backups/settings",
        H::NativeMethod("GET, PATCH, DELETE"),
    ),
    v1_read(
        "/v1/servers/{id}/backups/storage",
        H::ServerBackups,
        false,
        false,
    ),
    row(
        V::Any,
        "/v1/servers/{id}/backups/storage",
        H::NativeMethod("GET"),
    ),
    // A one-time export: no validator, nothing to fence.
    row(V::Get, "/v1/servers/{id}/backups/export", H::ServerBackups),
    row(V::Post, "/v1/servers/{id}/backups/export", H::ServerBackups),
    row(
        V::Any,
        "/v1/servers/{id}/backups/export",
        H::NativeMethod("GET, POST"),
    ),
    v1_read(
        "/v1/servers/{id}/backups/{id}",
        H::ServerBackups,
        false,
        true,
    ),
    v1_read(
        "/v1/servers/{id}/backups/{id}/metadata",
        H::ServerBackups,
        false,
        false,
    ),
    backups_write(V::Patch, "/v1/servers/{id}/backups/{id}/metadata", None),
    row(
        V::Any,
        "/v1/servers/{id}/backups/{id}/metadata",
        H::NativeMethod("GET, PATCH"),
    ),
    backups_write(
        V::Delete,
        "/v1/servers/{id}/backups/{id}",
        Some("backups.delete"),
    ),
    row(
        V::Any,
        "/v1/servers/{id}/backups/{id}",
        H::NativeMethod("GET, DELETE"),
    ),
    backups_write(V::Post, "/v1/servers/{id}/backups/{id}/verify", None),
    row(
        V::Any,
        "/v1/servers/{id}/backups/{id}/verify",
        H::NativeMethod("POST"),
    ),
    backups_write(V::Post, "/v1/servers/{id}/backups/{id}/restore", None),
    row(
        V::Any,
        "/v1/servers/{id}/backups/{id}/restore",
        H::NativeMethod("POST"),
    ),
    // Worlds. Changes keep the old `manage/world*` fence (held at cutover);
    // a new world and a switch of the active world are audited.
    v1_read("/v1/servers/{id}/worlds", H::ServerWorlds, false, true),
    Route {
        destructive: Some("world.new"),
        ..row(V::Post, "/v1/servers/{id}/worlds", H::ServerWorlds)
    },
    row(
        V::Any,
        "/v1/servers/{id}/worlds",
        H::NativeMethod("GET, POST"),
    ),
    Route {
        destructive: Some("world.select"),
        ..row(V::Put, "/v1/servers/{id}/worlds/active", H::ServerWorlds)
    },
    row(
        V::Any,
        "/v1/servers/{id}/worlds/active",
        H::NativeMethod("PUT"),
    ),
    v1_read(
        "/v1/servers/{id}/worlds/active/datapacks",
        H::ServerWorlds,
        false,
        true,
    ),
    row(
        V::Any,
        "/v1/servers/{id}/worlds/active/datapacks",
        H::NativeMethod("GET"),
    ),
    row(
        V::Patch,
        "/v1/servers/{id}/worlds/active/datapacks/{id}",
        H::ServerWorlds,
    ),
    row(
        V::Any,
        "/v1/servers/{id}/worlds/active/datapacks/{id}",
        H::NativeMethod("PATCH"),
    ),
    // Software. Plans and applies are refused while an update prepares, as
    // the old `manage/software` routes are. Planning changes nothing;
    // applying replaces the server's launch (its jar, or a rollback), so it
    // is audited before it runs. Catalogue reads query providers: default pool.
    v1_read("/v1/servers/{id}/software", H::ServerSoftware, false, true),
    row(V::Any, "/v1/servers/{id}/software", H::NativeMethod("GET")),
    Route {
        query: true,
        etag: true,
        ..row(
            V::Get,
            "/v1/servers/{id}/software/releases",
            H::ServerSoftware,
        )
    },
    row(
        V::Any,
        "/v1/servers/{id}/software/releases",
        H::NativeMethod("GET"),
    ),
    Route {
        fence: Fence::Preparing,
        ..row(
            V::Post,
            "/v1/servers/{id}/software/plans",
            H::ServerSoftware,
        )
    },
    row(
        V::Any,
        "/v1/servers/{id}/software/plans",
        H::NativeMethod("POST"),
    ),
    Route {
        fence: Fence::Preparing,
        destructive: Some("software.apply"),
        ..row(
            V::Post,
            "/v1/servers/{id}/software/plans/{id}/apply",
            H::ServerSoftware,
        )
    },
    row(
        V::Any,
        "/v1/servers/{id}/software/plans/{id}/apply",
        H::NativeMethod("POST"),
    ),
    // Content (mods, plugins, packs, shaders, datapacks). Changes keep the
    // fence of the old `manage/content` routes (held at cutover). Removing
    // an item and applying an update plan replace files the server loads:
    // both are audited before they run. Fixed names come before `{id}`.
    v1_read("/v1/servers/{id}/content", H::ServerContent, true, true),
    row(V::Post, "/v1/servers/{id}/content", H::ServerContent),
    row(
        V::Any,
        "/v1/servers/{id}/content",
        H::NativeMethod("GET, POST"),
    ),
    row(V::Post, "/v1/servers/{id}/content/plans", H::ServerContent),
    row(
        V::Any,
        "/v1/servers/{id}/content/plans",
        H::NativeMethod("POST"),
    ),
    Route {
        destructive: Some("content.update"),
        ..row(
            V::Post,
            "/v1/servers/{id}/content/plans/{id}/apply",
            H::ServerContent,
        )
    },
    row(
        V::Any,
        "/v1/servers/{id}/content/plans/{id}/apply",
        H::NativeMethod("POST"),
    ),
    v1_read(
        "/v1/servers/{id}/content/{id}",
        H::ServerContent,
        false,
        false,
    ),
    row(V::Patch, "/v1/servers/{id}/content/{id}", H::ServerContent),
    Route {
        destructive: Some("content.remove"),
        ..row(V::Delete, "/v1/servers/{id}/content/{id}", H::ServerContent)
    },
    row(
        V::Any,
        "/v1/servers/{id}/content/{id}",
        H::NativeMethod("GET, PATCH, DELETE"),
    ),
    row(
        V::Post,
        "/v1/servers/{id}/content/{id}/identify",
        H::ServerContent,
    ),
    row(
        V::Any,
        "/v1/servers/{id}/content/{id}/identify",
        H::NativeMethod("POST"),
    ),
    // Automations and the notification inbox. Changes keep the fence of the
    // old `manage/automation` and `manage/notifications` routes (held at
    // cutover). Deleting an automation cannot be undone: audited. Runs are
    // operations (`kind=automation`).
    v1_read(
        "/v1/servers/{id}/automations",
        H::ServerAutomation,
        true,
        false,
    ),
    row(V::Post, "/v1/servers/{id}/automations", H::ServerAutomation),
    row(
        V::Any,
        "/v1/servers/{id}/automations",
        H::NativeMethod("GET, POST"),
    ),
    v1_read(
        "/v1/servers/{id}/automations/{id}",
        H::ServerAutomation,
        false,
        false,
    ),
    row(
        V::Patch,
        "/v1/servers/{id}/automations/{id}",
        H::ServerAutomation,
    ),
    Route {
        destructive: Some("automation.delete"),
        ..row(
            V::Delete,
            "/v1/servers/{id}/automations/{id}",
            H::ServerAutomation,
        )
    },
    row(
        V::Any,
        "/v1/servers/{id}/automations/{id}",
        H::NativeMethod("GET, PATCH, DELETE"),
    ),
    row(
        V::Post,
        "/v1/servers/{id}/automations/{id}/run",
        H::ServerAutomation,
    ),
    row(
        V::Any,
        "/v1/servers/{id}/automations/{id}/run",
        H::NativeMethod("POST"),
    ),
    v1_read(
        "/v1/servers/{id}/notifications",
        H::ServerAutomation,
        true,
        false,
    ),
    row(
        V::Any,
        "/v1/servers/{id}/notifications",
        H::NativeMethod("GET"),
    ),
    row(
        V::Post,
        "/v1/servers/{id}/notifications/read",
        H::ServerAutomation,
    ),
    row(
        V::Any,
        "/v1/servers/{id}/notifications/read",
        H::NativeMethod("POST"),
    ),
    // Alert sinks are configured on the Host itself: read-only here.
    v1_read(
        "/v1/servers/{id}/notifications/settings",
        H::ServerAutomation,
        false,
        false,
    ),
    row(
        V::Any,
        "/v1/servers/{id}/notifications/settings",
        H::NativeMethod("GET"),
    ),
    // Settings documents, each with its own revision and `If-Match` on every
    // write. Reads run in the read pool. Writes keep the fence of the old
    // `manage/*` route: held at cutover, and SFTP changes are also refused
    // while an update prepares. Revoking an SFTP key is audited.
    doc_read("/v1/servers/{id}/appearance"),
    doc_write(V::Patch, "/v1/servers/{id}/appearance"),
    row(
        V::Any,
        "/v1/servers/{id}/appearance",
        H::NativeMethod("GET, PATCH"),
    ),
    doc_read("/v1/servers/{id}/appearance/icon"),
    doc_write(V::Put, "/v1/servers/{id}/appearance/icon"),
    doc_write(V::Delete, "/v1/servers/{id}/appearance/icon"),
    row(
        V::Any,
        "/v1/servers/{id}/appearance/icon",
        H::NativeMethod("GET, PUT, DELETE"),
    ),
    doc_read("/v1/servers/{id}/appearance/game-icon"),
    row(
        V::Any,
        "/v1/servers/{id}/appearance/game-icon",
        H::NativeMethod("GET"),
    ),
    doc_read("/v1/servers/{id}/motd"),
    doc_write(V::Patch, "/v1/servers/{id}/motd"),
    row(
        V::Any,
        "/v1/servers/{id}/motd",
        H::NativeMethod("GET, PATCH"),
    ),
    // A preview renders without saving anything.
    doc_write(V::Post, "/v1/servers/{id}/motd/preview"),
    row(
        V::Any,
        "/v1/servers/{id}/motd/preview",
        H::NativeMethod("POST"),
    ),
    doc_read("/v1/servers/{id}/sleep"),
    doc_write(V::Patch, "/v1/servers/{id}/sleep"),
    row(
        V::Any,
        "/v1/servers/{id}/sleep",
        H::NativeMethod("GET, PATCH"),
    ),
    doc_read("/v1/servers/{id}/eula"),
    doc_write(V::Put, "/v1/servers/{id}/eula"),
    row(V::Any, "/v1/servers/{id}/eula", H::NativeMethod("GET, PUT")),
    doc_read("/v1/servers/{id}/properties"),
    doc_write(V::Patch, "/v1/servers/{id}/properties"),
    row(
        V::Any,
        "/v1/servers/{id}/properties",
        H::NativeMethod("GET, PATCH"),
    ),
    // The inventory probes Java executables: default pool, body ETag.
    Route {
        etag: true,
        ..row(V::Get, "/v1/servers/{id}/java", H::ServerDocuments)
    },
    doc_write(V::Put, "/v1/servers/{id}/java"),
    row(V::Any, "/v1/servers/{id}/java", H::NativeMethod("GET, PUT")),
    doc_write(V::Post, "/v1/servers/{id}/java/download"),
    row(
        V::Any,
        "/v1/servers/{id}/java/download",
        H::NativeMethod("POST"),
    ),
    doc_read("/v1/servers/{id}/access-sources"),
    doc_write(V::Patch, "/v1/servers/{id}/access-sources"),
    row(
        V::Any,
        "/v1/servers/{id}/access-sources",
        H::NativeMethod("GET, PATCH"),
    ),
    doc_read("/v1/servers/{id}/sftp"),
    Route {
        fence: Fence::Preparing,
        ..doc_write(V::Patch, "/v1/servers/{id}/sftp")
    },
    row(
        V::Any,
        "/v1/servers/{id}/sftp",
        H::NativeMethod("GET, PATCH"),
    ),
    Route {
        etag: true,
        ..doc_read("/v1/servers/{id}/sftp/keys")
    },
    Route {
        fence: Fence::Preparing,
        ..doc_write(V::Post, "/v1/servers/{id}/sftp/keys")
    },
    row(
        V::Any,
        "/v1/servers/{id}/sftp/keys",
        H::NativeMethod("GET, POST"),
    ),
    Route {
        fence: Fence::Preparing,
        destructive: Some("sftp.key.revoke"),
        ..doc_write(V::Delete, "/v1/servers/{id}/sftp/keys/{id}")
    },
    row(
        V::Any,
        "/v1/servers/{id}/sftp/keys/{id}",
        H::NativeMethod("DELETE"),
    ),
    Route {
        query: true,
        etag: true,
        ..doc_read("/v1/servers/{id}/audit")
    },
    row(V::Any, "/v1/servers/{id}/audit", H::NativeMethod("GET")),
    v1_read("/v1/servers/{id}/storage", H::ServerStorageV1, false, true),
    row(V::Any, "/v1/servers/{id}/storage", H::NativeMethod("GET")),
    // Players and the three moderation lists. Reads run in the read pool;
    // changes keep the old `manage/players` fence (held at cutover). Bans,
    // kicks, kills and lightning, and operator grants and removals are
    // audited. Whitelist changes and pardons are undone by the opposite
    // call and are not. `whitelist/changes` comes before `whitelist/{player}`
    // (a player may be called `changes`).
    v1_read("/v1/servers/{id}/players", H::ServerPlayers, true, false),
    row(V::Any, "/v1/servers/{id}/players", H::NativeMethod("GET")),
    v1_read(
        "/v1/servers/{id}/players/activity",
        H::ServerPlayers,
        true,
        false,
    ),
    row(
        V::Any,
        "/v1/servers/{id}/players/activity",
        H::NativeMethod("GET"),
    ),
    player_action("/v1/servers/{id}/players/{id}/kick", "players.kick"),
    row(
        V::Any,
        "/v1/servers/{id}/players/{id}/kick",
        H::NativeMethod("POST"),
    ),
    player_action("/v1/servers/{id}/players/{id}/kill", "players.kill"),
    row(
        V::Any,
        "/v1/servers/{id}/players/{id}/kill",
        H::NativeMethod("POST"),
    ),
    player_action(
        "/v1/servers/{id}/players/{id}/lightning",
        "players.lightning",
    ),
    row(
        V::Any,
        "/v1/servers/{id}/players/{id}/lightning",
        H::NativeMethod("POST"),
    ),
    // The whitelist carries its own revision and the game's setting.
    v1_read("/v1/servers/{id}/whitelist", H::ServerPlayers, false, true),
    row(V::Patch, "/v1/servers/{id}/whitelist", H::ServerPlayers),
    row(
        V::Any,
        "/v1/servers/{id}/whitelist",
        H::NativeMethod("GET, PATCH"),
    ),
    v1_read(
        "/v1/servers/{id}/whitelist/changes",
        H::ServerPlayers,
        true,
        false,
    ),
    row(V::Put, "/v1/servers/{id}/whitelist/{id}", H::ServerPlayers),
    row(
        V::Delete,
        "/v1/servers/{id}/whitelist/{id}",
        H::ServerPlayers,
    ),
    row(
        V::Any,
        "/v1/servers/{id}/whitelist/changes",
        H::NativeMethod("GET, PUT, DELETE"),
    ),
    row(
        V::Any,
        "/v1/servers/{id}/whitelist/{id}",
        H::NativeMethod("PUT, DELETE"),
    ),
    v1_read("/v1/servers/{id}/ops", H::ServerPlayers, false, true),
    row(V::Any, "/v1/servers/{id}/ops", H::NativeMethod("GET")),
    Route {
        destructive: Some("players.op"),
        ..row(V::Put, "/v1/servers/{id}/ops/{id}", H::ServerPlayers)
    },
    Route {
        destructive: Some("players.deop"),
        ..row(V::Delete, "/v1/servers/{id}/ops/{id}", H::ServerPlayers)
    },
    row(
        V::Any,
        "/v1/servers/{id}/ops/{id}",
        H::NativeMethod("PUT, DELETE"),
    ),
    v1_read("/v1/servers/{id}/bans", H::ServerPlayers, false, true),
    row(V::Any, "/v1/servers/{id}/bans", H::NativeMethod("GET")),
    Route {
        destructive: Some("players.ban"),
        ..row(V::Put, "/v1/servers/{id}/bans/{id}", H::ServerPlayers)
    },
    row(V::Delete, "/v1/servers/{id}/bans/{id}", H::ServerPlayers),
    row(
        V::Any,
        "/v1/servers/{id}/bans/{id}",
        H::NativeMethod("PUT, DELETE"),
    ),
    // Console history pages; a command is arbitrary game input, so it is
    // audited. The console stream has its own upgrade row.
    v1_read("/v1/servers/{id}/console", H::ServerConsole, true, false),
    Route {
        destructive: Some("console.command"),
        ..row(V::Post, "/v1/servers/{id}/console", H::ServerConsole)
    },
    row(
        V::Any,
        "/v1/servers/{id}/console",
        H::NativeMethod("GET, POST"),
    ),
    // Metrics history: the handler sets a strong ETag from the metrics
    // revision and answers `If-None-Match` from it. Current values are in
    // the server summary and the stream (`metrics/stream`).
    v1_read("/v1/servers/{id}/metrics", H::ServerMetrics, true, false),
    row(V::Any, "/v1/servers/{id}/metrics", H::NativeMethod("GET")),
    v1_read(
        "/v1/servers/{id}/metrics/settings",
        H::ServerMetrics,
        false,
        false,
    ),
    row(
        V::Patch,
        "/v1/servers/{id}/metrics/settings",
        H::ServerMetrics,
    ),
    row(
        V::Any,
        "/v1/servers/{id}/metrics/settings",
        H::NativeMethod("GET, PATCH"),
    ),
    Route {
        query: true,
        ..row(V::Get, "/v1/servers/{id}/metrics/capture", H::ServerMetrics)
    },
    row(
        V::Any,
        "/v1/servers/{id}/metrics/capture",
        H::NativeMethod("GET"),
    ),
    // Members, roles, invitations and devices: answered by the Host, path
    // move only. A role grant, override, role change or deletion and an
    // invitation revocation change who may do what, so they are audited.
    // `roles/capabilities` comes before `roles/{id}`.
    Route {
        query: true,
        ..v1_read("/v1/servers/{id}/members", H::ServerMembers, false, true)
    },
    row(V::Any, "/v1/servers/{id}/members", H::NativeMethod("GET")),
    Route {
        destructive: Some("member.roles"),
        ..row(
            V::Put,
            "/v1/servers/{id}/members/{id}/roles",
            H::ServerMembers,
        )
    },
    row(
        V::Any,
        "/v1/servers/{id}/members/{id}/roles",
        H::NativeMethod("PUT"),
    ),
    Route {
        destructive: Some("member.overrides"),
        ..row(
            V::Put,
            "/v1/servers/{id}/members/{id}/overrides",
            H::ServerMembers,
        )
    },
    row(
        V::Any,
        "/v1/servers/{id}/members/{id}/overrides",
        H::NativeMethod("PUT"),
    ),
    row(
        V::Get,
        "/v1/servers/{id}/members/{id}/devices",
        H::ServerMembers,
    ),
    row(
        V::Any,
        "/v1/servers/{id}/members/{id}/devices",
        H::NativeMethod("GET"),
    ),
    v1_read("/v1/servers/{id}/roles", H::ServerMembers, false, true),
    row(V::Post, "/v1/servers/{id}/roles", H::ServerMembers),
    row(
        V::Any,
        "/v1/servers/{id}/roles",
        H::NativeMethod("GET, POST"),
    ),
    v1_read(
        "/v1/servers/{id}/roles/capabilities",
        H::ServerMembers,
        false,
        true,
    ),
    row(
        V::Any,
        "/v1/servers/{id}/roles/capabilities",
        H::NativeMethod("GET"),
    ),
    Route {
        destructive: Some("role.update"),
        ..row(V::Patch, "/v1/servers/{id}/roles/{id}", H::ServerMembers)
    },
    Route {
        destructive: Some("role.delete"),
        ..row(V::Delete, "/v1/servers/{id}/roles/{id}", H::ServerMembers)
    },
    row(
        V::Any,
        "/v1/servers/{id}/roles/{id}",
        H::NativeMethod("PATCH, DELETE"),
    ),
    Route {
        destructive: Some("role.reset"),
        ..row(
            V::Post,
            "/v1/servers/{id}/roles/{id}/reset",
            H::ServerMembers,
        )
    },
    row(
        V::Any,
        "/v1/servers/{id}/roles/{id}/reset",
        H::NativeMethod("POST"),
    ),
    v1_read(
        "/v1/servers/{id}/invitations",
        H::ServerMembers,
        false,
        true,
    ),
    row(V::Post, "/v1/servers/{id}/invitations", H::ServerMembers),
    row(
        V::Any,
        "/v1/servers/{id}/invitations",
        H::NativeMethod("GET, POST"),
    ),
    Route {
        destructive: Some("invitation.revoke"),
        ..row(
            V::Delete,
            "/v1/servers/{id}/invitations/{id}",
            H::ServerMembers,
        )
    },
    row(
        V::Any,
        "/v1/servers/{id}/invitations/{id}",
        H::NativeMethod("DELETE"),
    ),
    row(V::Get, "/v1/servers/{id}/devices", H::ServerMembers),
    row(V::Any, "/v1/servers/{id}/devices", H::NativeMethod("GET")),
    // Files, trash and uploads. Reads run in the read pool; every change is
    // refused while an update prepares, as the old `manage/files` routes are.
    // Moving to the trash is undoable but audited as before; emptying a trash
    // entry is irreversible.
    native_read("/v1/servers/{id}/files", true),
    files_write(V::Post, "/v1/servers/{id}/files", false, None),
    files_write(V::Patch, "/v1/servers/{id}/files", true, None),
    files_write(
        V::Delete,
        "/v1/servers/{id}/files",
        true,
        Some("files.delete"),
    ),
    row(
        V::Any,
        "/v1/servers/{id}/files",
        H::NativeMethod("GET, POST, PATCH, DELETE"),
    ),
    native_read("/v1/servers/{id}/files/content", false),
    files_write(V::Put, "/v1/servers/{id}/files/content", true, None),
    row(
        V::Any,
        "/v1/servers/{id}/files/content",
        H::NativeMethod("GET, PUT"),
    ),
    native_read("/v1/servers/{id}/files/preview", false),
    row(
        V::Any,
        "/v1/servers/{id}/files/preview",
        H::NativeMethod("GET"),
    ),
    native_read("/v1/servers/{id}/trash", true),
    row(V::Any, "/v1/servers/{id}/trash", H::NativeMethod("GET")),
    files_write(V::Post, "/v1/servers/{id}/trash/{id}/restore", false, None),
    row(
        V::Any,
        "/v1/servers/{id}/trash/{id}/restore",
        H::NativeMethod("POST"),
    ),
    files_write(
        V::Delete,
        "/v1/servers/{id}/trash/{id}",
        false,
        Some("files.trash.purge"),
    ),
    row(
        V::Any,
        "/v1/servers/{id}/trash/{id}",
        H::NativeMethod("DELETE"),
    ),
    // One upload mechanism: reserve, stage chunks with Content-Range, then
    // name the upload in the write that consumes it.
    files_write(V::Post, "/v1/servers/{id}/uploads", false, None),
    row(V::Any, "/v1/servers/{id}/uploads", H::NativeMethod("POST")),
    Route {
        pool: Pool::Read,
        ..row(V::Get, "/v1/servers/{id}/uploads/{id}", H::ServerFiles)
    },
    files_write(V::Put, "/v1/servers/{id}/uploads/{id}", false, None),
    files_write(V::Delete, "/v1/servers/{id}/uploads/{id}", false, None),
    row(
        V::Any,
        "/v1/servers/{id}/uploads/{id}",
        H::NativeMethod("GET, PUT, DELETE"),
    ),
    // The client pack. Every change is refused while an update prepares, as
    // the old `manage/pack` routes are. Reads that only touch the Host's
    // state run in the read pool; reads that ask a provider (link updates,
    // suggestions) run in the default pool. Publishing a release, applying
    // an install (it overwrites the server's files) and leaving a modpack
    // (it can remove the files the modpack installed) are audited.
    v1_read("/v1/servers/{id}/pack", H::ServerPack, false, true),
    pack_write(V::Patch, "/v1/servers/{id}/pack", false, None),
    row(
        V::Any,
        "/v1/servers/{id}/pack",
        H::NativeMethod("GET, PATCH"),
    ),
    v1_read("/v1/servers/{id}/pack/draft", H::ServerPack, false, false),
    pack_write(V::Patch, "/v1/servers/{id}/pack/draft", false, None),
    row(
        V::Any,
        "/v1/servers/{id}/pack/draft",
        H::NativeMethod("GET, PATCH"),
    ),
    v1_read(
        "/v1/servers/{id}/pack/draft/files",
        H::ServerPack,
        true,
        false,
    ),
    pack_write(V::Put, "/v1/servers/{id}/pack/draft/files", true, None),
    pack_write(V::Delete, "/v1/servers/{id}/pack/draft/files", true, None),
    row(
        V::Any,
        "/v1/servers/{id}/pack/draft/files",
        H::NativeMethod("GET, PUT, DELETE"),
    ),
    v1_read(
        "/v1/servers/{id}/pack/draft/icon",
        H::ServerPack,
        false,
        false,
    ),
    pack_write(V::Put, "/v1/servers/{id}/pack/draft/icon", false, None),
    row(
        V::Any,
        "/v1/servers/{id}/pack/draft/icon",
        H::NativeMethod("GET, PUT"),
    ),
    pack_write(V::Post, "/v1/servers/{id}/pack/draft/imports", false, None),
    row(
        V::Any,
        "/v1/servers/{id}/pack/draft/imports",
        H::NativeMethod("POST"),
    ),
    pack_write(V::Post, "/v1/servers/{id}/pack/preview", false, None),
    row(
        V::Any,
        "/v1/servers/{id}/pack/preview",
        H::NativeMethod("POST"),
    ),
    v1_read(
        "/v1/servers/{id}/pack/releases",
        H::ServerPack,
        false,
        false,
    ),
    pack_write(
        V::Post,
        "/v1/servers/{id}/pack/releases",
        false,
        Some("pack.publish"),
    ),
    row(
        V::Any,
        "/v1/servers/{id}/pack/releases",
        H::NativeMethod("GET, POST"),
    ),
    pack_write(
        V::Post,
        "/v1/servers/{id}/pack/releases/provider",
        false,
        Some("pack.publish"),
    ),
    row(
        V::Any,
        "/v1/servers/{id}/pack/releases/provider",
        H::NativeMethod("POST"),
    ),
    v1_read("/v1/servers/{id}/pack/link", H::ServerPack, false, false),
    pack_write(
        V::Delete,
        "/v1/servers/{id}/pack/link",
        true,
        Some("pack.unlink"),
    ),
    row(
        V::Any,
        "/v1/servers/{id}/pack/link",
        H::NativeMethod("GET, DELETE"),
    ),
    row(V::Get, "/v1/servers/{id}/pack/link/updates", H::ServerPack),
    row(
        V::Any,
        "/v1/servers/{id}/pack/link/updates",
        H::NativeMethod("GET"),
    ),
    pack_write(V::Post, "/v1/servers/{id}/pack/plans", false, None),
    row(
        V::Any,
        "/v1/servers/{id}/pack/plans",
        H::NativeMethod("POST"),
    ),
    pack_write(
        V::Post,
        "/v1/servers/{id}/pack/plans/{id}/apply",
        false,
        Some("pack.install"),
    ),
    row(
        V::Any,
        "/v1/servers/{id}/pack/plans/{id}/apply",
        H::NativeMethod("POST"),
    ),
    row(V::Get, "/v1/servers/{id}/pack/suggestions", H::ServerPack),
    row(
        V::Any,
        "/v1/servers/{id}/pack/suggestions",
        H::NativeMethod("GET"),
    ),
    pack_write(
        V::Post,
        "/v1/servers/{id}/uploads/{id}/inspect",
        false,
        None,
    ),
    row(
        V::Any,
        "/v1/servers/{id}/uploads/{id}/inspect",
        H::NativeMethod("POST"),
    ),
    // Removed servers. Listing and purging need `host.servers.purge` (owners
    // hold it); restoring stays with owners, since removal drops the server's
    // memberships. A purge names one removal with `If-Match` and is audited.
    Route {
        query: true,
        scope: Scope::OwnerOr(SERVERS_PURGE),
        ..row(V::Get, "/v1/removed-servers", H::RemovedServersV1)
    },
    row(V::Any, "/v1/removed-servers", H::NativeMethod("GET")),
    Route {
        fence: Fence::Preparing,
        ..owner(
            V::Post,
            "/v1/removed-servers/{id}/restore",
            H::RemovedServersV1,
        )
    },
    row(
        V::Any,
        "/v1/removed-servers/{id}/restore",
        H::NativeMethod("POST"),
    ),
    Route {
        query: true,
        fence: Fence::Preparing,
        scope: Scope::OwnerOr(SERVERS_PURGE),
        destructive: Some("server.purge"),
        ..row(V::Delete, "/v1/removed-servers/{id}", H::RemovedServersV1)
    },
    row(
        V::Any,
        "/v1/removed-servers/{id}",
        H::NativeMethod("DELETE"),
    ),
    // One server, answered by the host.
    access_read("/v1/servers/{id}/manage/roles", H::ServerAccess),
    access_read(
        "/v1/servers/{id}/manage/roles/capabilities",
        H::ServerAccess,
    ),
    access_read(
        "/v1/servers/{id}/manage/default-access",
        H::ServerDefaultAccess,
    ),
    server(
        V::Any,
        "/v1/servers/{id}/manage/default-access",
        H::ServerDefaultAccess,
    ),
    Route {
        fence: Fence::Preparing,
        ..server(
            V::Any,
            "/v1/servers/{id}/manage/enabled",
            H::ServerEnablement,
        )
    },
    server(V::Any, "/v1/servers/{id}/manage/users", H::ServerAccess),
    server(V::Any, "/v1/servers/{id}/manage/users/*", H::ServerAccess),
    server(V::Any, "/v1/servers/{id}/manage/roles", H::ServerAccess),
    server(V::Any, "/v1/servers/{id}/manage/roles/*", H::ServerAccess),
    server(V::Any, "/v1/servers/{id}/manage/devices", H::ServerAccess),
    server(V::Any, "/v1/servers/{id}/manage/devices/*", H::ServerAccess),
    server(
        V::Any,
        "/v1/servers/{id}/manage/invitations",
        H::ServerAccess,
    ),
    server(
        V::Any,
        "/v1/servers/{id}/manage/invitations/*",
        H::ServerAccess,
    ),
    server(V::Any, "/v1/servers/{id}/manage/startup", H::ServerStartup),
    server(V::Any, "/v1/servers/{id}/manage/storage", H::ServerStorage),
    row(V::Post, "/v1/servers/{id}/pack/ticket", H::PackTicket),
    v1_read("/v1/servers/{id}/pack/sync", H::PackSync, true, false),
    Route {
        ticket: true,
        ..server(V::Get, "/v1/servers/{id}/pack/artifact", H::PackArtifact)
    },
    row(V::Any, "/v1/servers/{id}/pack/sync", H::NativeMethod("GET")),
    row(
        V::Any,
        "/v1/servers/{id}/pack/artifact",
        H::NativeMethod("GET"),
    ),
    row(
        V::Any,
        "/v1/servers/{id}/pack/ticket",
        H::NativeMethod("POST"),
    ),
    // One server, forwarded to its worker.
    Route {
        fence: Fence::Preparing,
        destructive: Some("files.delete"),
        ..server(V::Post, "/v1/servers/{id}/manage/files/delete", H::Worker)
    },
    Route {
        destructive: Some("world.new"),
        ..server(V::Post, "/v1/servers/{id}/manage/world/new", H::Worker)
    },
    Route {
        fence: Fence::Preparing,
        destructive: Some("lifecycle.kill"),
        ..server(V::Post, "/v1/servers/{id}/manage/lifecycle/kill", H::Worker)
    },
    Route {
        fence: Fence::Preparing,
        destructive: Some("backups.restore_in_place"),
        ..server(
            V::Post,
            "/v1/servers/{id}/manage/backups/jobs/{id}/confirm",
            H::Worker,
        )
    },
    Route {
        etag: true,
        fence: Fence::Preparing,
        ..server(V::Get, "/v1/servers/{id}/manage/files", H::Worker)
    },
    Route {
        etag: true,
        ..server(V::Get, "/v1/servers/{id}/manage/content", H::Worker)
    },
    // The old software changes replace the server's launch: audited like the
    // v1 apply. Their plan routes change nothing.
    Route {
        fence: Fence::Preparing,
        destructive: Some("software.apply"),
        ..server(V::Post, "/v1/servers/{id}/manage/software/apply", H::Worker)
    },
    Route {
        fence: Fence::Preparing,
        destructive: Some("software.rollback"),
        ..server(
            V::Post,
            "/v1/servers/{id}/manage/software/rollback",
            H::Worker,
        )
    },
    Route {
        fence: Fence::Preparing,
        destructive: Some("software.custom_jar"),
        ..server(
            V::Post,
            "/v1/servers/{id}/manage/software/custom-jar/apply",
            H::Worker,
        )
    },
    // The old pack changes that overwrite the server's files or publish a
    // release: audited like their v1 routes.
    Route {
        fence: Fence::Preparing,
        destructive: Some("pack.install"),
        ..server(
            V::Post,
            "/v1/servers/{id}/manage/pack/install/apply",
            H::Worker,
        )
    },
    Route {
        fence: Fence::Preparing,
        destructive: Some("pack.publish"),
        ..server(V::Post, "/v1/servers/{id}/manage/pack/publish", H::Worker)
    },
    Route {
        fence: Fence::Preparing,
        destructive: Some("pack.publish"),
        ..server(
            V::Post,
            "/v1/servers/{id}/manage/pack/provider/publish",
            H::Worker,
        )
    },
    Route {
        fence: Fence::Preparing,
        destructive: Some("pack.unlink"),
        ..server(
            V::Post,
            "/v1/servers/{id}/manage/pack/server-link/unlink",
            H::Worker,
        )
    },
    fenced("/v1/servers/{id}/manage/software"),
    fenced("/v1/servers/{id}/manage/software/*"),
    fenced("/v1/servers/{id}/manage/backups"),
    fenced("/v1/servers/{id}/manage/backups/*"),
    fenced("/v1/servers/{id}/manage/restore"),
    fenced("/v1/servers/{id}/manage/restore/*"),
    fenced("/v1/servers/{id}/manage/files"),
    fenced("/v1/servers/{id}/manage/files/*"),
    // The old key revocation: audited like its v1 route.
    Route {
        fence: Fence::Preparing,
        destructive: Some("sftp.key.revoke"),
        ..server(
            V::Delete,
            "/v1/servers/{id}/manage/sftp/keys/{id}",
            H::Worker,
        )
    },
    fenced("/v1/servers/{id}/manage/sftp"),
    fenced("/v1/servers/{id}/manage/sftp/*"),
    fenced("/v1/servers/{id}/manage/pack"),
    fenced("/v1/servers/{id}/manage/pack/*"),
    fenced("/v1/servers/{id}/manage/modpack"),
    fenced("/v1/servers/{id}/manage/modpack/*"),
    // The old apply changes what players are sent: audited like its v1 route.
    Route {
        fence: Fence::Preparing,
        destructive: Some("resource_pack.apply"),
        ..server(
            V::Post,
            "/v1/servers/{id}/manage/resource-packs/apply",
            H::Worker,
        )
    },
    fenced("/v1/servers/{id}/manage/resource-packs"),
    fenced("/v1/servers/{id}/manage/resource-packs/*"),
    fenced("/v1/servers/{id}/manage/operations"),
    fenced("/v1/servers/{id}/manage/operations/*"),
    fenced("/v1/servers/{id}/manage/lifecycle"),
    fenced("/v1/servers/{id}/manage/lifecycle/*"),
    row(
        V::Post,
        "/v1/servers/{id}/manage/notifications/acknowledge",
        H::Retired,
    ),
    // Everything else on a server: console, players, config, metrics, status,
    // discovery, pack status and the rest of the worker's management routes.
    server(V::Any, "/v1/servers/*", H::Worker),
    // Host people and Host roles (presets) on native paths
    // (`host-people-v1`): the handler checks Host access as the old routes
    // do. Changes take the Host revision in `If-Match`; the ones that take
    // authority away are audited.
    Route {
        pool: Pool::Read,
        etag: true,
        ..row(V::Get, "/v1/host/people", H::HostPeopleV1)
    },
    row(V::Any, "/v1/host/people", H::NativeMethod("GET")),
    Route {
        destructive: Some("host.person.capabilities"),
        ..row(V::Put, "/v1/host/people/{id}/capabilities", H::HostPeopleV1)
    },
    row(
        V::Any,
        "/v1/host/people/{id}/capabilities",
        H::NativeMethod("PUT"),
    ),
    Route {
        pool: Pool::Read,
        etag: true,
        ..row(V::Get, "/v1/host/people/{id}/memberships", H::HostPeopleV1)
    },
    row(
        V::Any,
        "/v1/host/people/{id}/memberships",
        H::NativeMethod("GET"),
    ),
    Route {
        destructive: Some("host.person.membership"),
        ..row(
            V::Put,
            "/v1/host/people/{id}/memberships/{id}",
            H::HostPeopleV1,
        )
    },
    row(
        V::Any,
        "/v1/host/people/{id}/memberships/{id}",
        H::NativeMethod("PUT"),
    ),
    Route {
        pool: Pool::Read,
        etag: true,
        ..row(V::Get, "/v1/host/roles", H::HostPeopleV1)
    },
    row(V::Post, "/v1/host/roles", H::HostPeopleV1),
    row(V::Any, "/v1/host/roles", H::NativeMethod("GET, POST")),
    Route {
        pool: Pool::Read,
        etag: true,
        ..row(V::Get, "/v1/host/roles/capabilities", H::HostPeopleV1)
    },
    row(
        V::Any,
        "/v1/host/roles/capabilities",
        H::NativeMethod("GET"),
    ),
    row(V::Patch, "/v1/host/roles/{id}", H::HostPeopleV1),
    Route {
        destructive: Some("host.role.delete"),
        ..row(V::Delete, "/v1/host/roles/{id}", H::HostPeopleV1)
    },
    row(
        V::Any,
        "/v1/host/roles/{id}",
        H::NativeMethod("PATCH, DELETE"),
    ),
    row(V::Post, "/v1/host/roles/{id}/apply", H::HostPeopleV1),
    row(V::Any, "/v1/host/roles/{id}/apply", H::NativeMethod("POST")),
    // The Host audit: destructive calls and Host changes, newest first.
    Route {
        pool: Pool::Read,
        query: true,
        ..owner(V::Get, "/v1/host/audit", H::HostAuditV1)
    },
    owner(V::Any, "/v1/host/audit", H::NativeMethod("GET")),
    // Create and import operations (`server-create-v1`). Applying, resuming
    // and starting are refused while an update prepares; reading and
    // cancelling are not (cancelling helps work drain). Import operations
    // stay with Host owners; the handler checks that.
    Route {
        scope: Scope::OwnerOr(SERVERS_CREATE),
        ..row(V::Get, "/v1/host/operations/{id}", H::HostOperationsV1)
    },
    row(V::Any, "/v1/host/operations/{id}", H::NativeMethod("GET")),
    Route {
        fence: Fence::Preparing,
        scope: Scope::OwnerOr(SERVERS_CREATE),
        ..row(
            V::Post,
            "/v1/host/operations/{id}/apply",
            H::HostOperationsV1,
        )
    },
    Route {
        fence: Fence::Preparing,
        scope: Scope::OwnerOr(SERVERS_CREATE),
        ..row(
            V::Post,
            "/v1/host/operations/{id}/resolve",
            H::HostOperationsV1,
        )
    },
    Route {
        fence: Fence::Preparing,
        scope: Scope::OwnerOr(SERVERS_CREATE),
        ..row(
            V::Post,
            "/v1/host/operations/{id}/start",
            H::HostOperationsV1,
        )
    },
    Route {
        scope: Scope::OwnerOr(SERVERS_CREATE),
        ..row(
            V::Post,
            "/v1/host/operations/{id}/cancel",
            H::HostOperationsV1,
        )
    },
    row(
        V::Any,
        "/v1/host/operations/{id}/apply",
        H::NativeMethod("POST"),
    ),
    row(
        V::Any,
        "/v1/host/operations/{id}/resolve",
        H::NativeMethod("POST"),
    ),
    row(
        V::Any,
        "/v1/host/operations/{id}/start",
        H::NativeMethod("POST"),
    ),
    row(
        V::Any,
        "/v1/host/operations/{id}/cancel",
        H::NativeMethod("POST"),
    ),
    // Uploads before a server exists: Host owners, as the old streamed
    // `creates/uploads`. Never held by an update fence (the create that
    // consumes the upload is).
    Route {
        fence: Fence::Exempt,
        ..owner(V::Post, "/v1/host/uploads", H::HostUploadsV1)
    },
    owner(V::Any, "/v1/host/uploads", H::NativeMethod("POST")),
    Route {
        fence: Fence::Exempt,
        ..owner(V::Put, "/v1/host/uploads/{id}", H::HostUploadChunk)
    },
    owner(V::Get, "/v1/host/uploads/{id}", H::HostUploadsV1),
    Route {
        fence: Fence::Exempt,
        ..owner(V::Delete, "/v1/host/uploads/{id}", H::HostUploadsV1)
    },
    owner(
        V::Any,
        "/v1/host/uploads/{id}",
        H::NativeMethod("GET, PUT, DELETE"),
    ),
    // The import picker, candidates, inspection and resource plans: Host
    // owners, as the old `folders/*` and `imports/*`.
    Route {
        query: true,
        ..owner(V::Get, "/v1/host/folders", H::HostFoldersV1)
    },
    owner(V::Any, "/v1/host/folders", H::NativeMethod("GET")),
    owner(V::Get, "/v1/host/folders/candidates", H::HostFoldersV1),
    owner(
        V::Any,
        "/v1/host/folders/candidates",
        H::NativeMethod("GET"),
    ),
    Route {
        query: true,
        ..owner(V::Get, "/v1/host/folders/inspection", H::HostFoldersV1)
    },
    owner(
        V::Any,
        "/v1/host/folders/inspection",
        H::NativeMethod("GET"),
    ),
    Route {
        query: true,
        ..owner(V::Get, "/v1/host/resources", H::HostFoldersV1)
    },
    owner(V::Any, "/v1/host/resources", H::NativeMethod("GET")),
    // What a server can be created from (`catalogue-v1`), for whoever may
    // create servers. Minecraft and software lists carry a strong ETag.
    Route {
        etag: true,
        scope: Scope::OwnerOr(SERVERS_CREATE),
        ..row(V::Get, "/v1/catalogue/minecraft", H::CatalogueV1)
    },
    Route {
        etag: true,
        query: true,
        scope: Scope::OwnerOr(SERVERS_CREATE),
        ..row(V::Get, "/v1/catalogue/software", H::CatalogueV1)
    },
    Route {
        scope: Scope::OwnerOr(SERVERS_CREATE),
        ..row(V::Get, "/v1/catalogue/defaults", H::CatalogueV1)
    },
    Route {
        scope: Scope::OwnerOr(SERVERS_CREATE),
        ..row(V::Get, "/v1/catalogue/restore-sources", H::CatalogueV1)
    },
    row(V::Any, "/v1/catalogue/minecraft", H::NativeMethod("GET")),
    row(V::Any, "/v1/catalogue/software", H::NativeMethod("GET")),
    row(V::Any, "/v1/catalogue/defaults", H::NativeMethod("GET")),
    row(
        V::Any,
        "/v1/catalogue/restore-sources",
        H::NativeMethod("GET"),
    ),
    // The old `/v1/host/manage/*` family (capabilities, people, role presets,
    // memberships) is retired: `/v1/host/people` and `/v1/host/roles` replace it.
    retired(V::Any, "/v1/host/manage"),
    retired(V::Any, "/v1/host/manage/*"),
    // The Host itself.
    Route {
        pool: Pool::Read,
        ..row(V::Get, "/v1/host", H::HostInfo)
    },
    Route {
        fence: Fence::Exempt,
        ..row(V::Any, "/v1/host/update", H::Update)
    },
    // The per-update SSE stream is retired: `host.update` arrives on
    // `GET /v1/events`. Ahead of the wildcard below.
    retired(V::Any, "/v1/host/update/events"),
    Route {
        fence: Fence::Exempt,
        ..row(V::Any, "/v1/host/update/*", H::Update)
    },
    Route {
        scope: Scope::OwnerOr(&[Capability::HostSettingsEdit]),
        ..row(V::Patch, "/v1/host", H::HostSettings)
    },
    // The old live `storage/cleanup` is retired; cleanup is plan then apply.
    retired(V::Any, "/v1/host/storage/cleanup"),
    // Cleanup, plan then apply: the apply runs exactly the reviewed plan and is
    // audited like the old live run.
    Route {
        fence: Fence::Preparing,
        ..owner(V::Post, "/v1/host/storage/plans", H::StoragePlans)
    },
    owner(V::Any, "/v1/host/storage/plans", H::NativeMethod("POST")),
    Route {
        fence: Fence::Preparing,
        destructive: Some("storage.cleanup"),
        ..owner(
            V::Post,
            "/v1/host/storage/plans/{id}/apply",
            H::StoragePlans,
        )
    },
    owner(
        V::Any,
        "/v1/host/storage/plans/{id}/apply",
        H::NativeMethod("POST"),
    ),
    owner(V::Any, "/v1/host/storage", H::Storage),
    owner(V::Any, "/v1/host/storage/*", H::Storage),
    // The old create, import, folder and catalogue wrappers are retired:
    // `POST /v1/servers`, `/v1/host/operations`, `/v1/host/uploads`,
    // `/v1/catalogue/*` and `/v1/host/folders` replace them. The canonical
    // folders rows are above, so these aliases never shadow them.
    retired(V::Any, "/v1/host/catalogue"),
    retired(V::Any, "/v1/host/catalogue/*"),
    retired(V::Any, "/v1/host/creates"),
    retired(V::Any, "/v1/host/creates/*"),
    retired(V::Any, "/v1/host/imports"),
    retired(V::Any, "/v1/host/imports/*"),
    retired(V::Any, "/v1/host/folders/*"),
    owner(V::Get, "/v1/host/owners", H::OwnersList),
    owner(V::Any, "/v1/host/ownership/challenge", H::Ownership),
    Route {
        destructive: Some("ownership.transfer"),
        ..owner(V::Post, "/v1/host/ownership/transfer", H::Ownership)
    },
    owner(V::Any, "/v1/host/ownership/transfer", H::Ownership),
    Route {
        destructive: Some("owner.demote"),
        ..owner(V::Delete, "/v1/host/owners/{id}", H::Ownership)
    },
    owner(V::Any, "/v1/host/owners/*", H::Ownership),
    Route {
        scope: Scope::OwnerOr(&[Capability::HostAccessManage, Capability::DevicesRevoke]),
        ..row(V::Get, "/v1/host/devices", H::Devices)
    },
    Route {
        scope: Scope::OwnerOr(&[Capability::DevicesRevoke]),
        destructive: Some("device.revoke"),
        ..row(V::Delete, "/v1/host/devices/{id}", H::RevokeDevice)
    },
    Route {
        scope: Scope::OwnerOr(&[Capability::DevicesRevoke]),
        ..row(V::Delete, "/v1/host/devices/*", H::RevokeDevice)
    },
    owner(V::Post, "/v1/host/link-codes", H::LinkCodes),
    Route {
        auth: Auth::PakeOrSession,
        ..owner(V::Get, "/v1/host/links/*", H::Links)
    },
    owner(V::Any, "/v1/host/links/*", H::Links),
    // Anything else: owners get 404, everyone else 403.
    owner(V::Any, "/*", H::NotFound),
];

/// The update fence for a settings PATCH that turns a server on or off: as the
/// old `enabled` route, refused while an update prepares.
pub(super) static ENABLEMENT_FENCE: Route = Route {
    fence: Fence::Preparing,
    ..row(V::Patch, "/v1/servers/{id}", H::ServerSettings)
};

#[cfg(test)]
mod tests {
    use super::*;

    /// File reads run in the read pool and are never fenced; every change is
    /// refused while an update prepares; only emptying the trash is irreversible
    /// (moving to the trash stays audited, as the old bulk delete was).
    #[test]
    fn native_file_rows_carry_pool_fence_and_audit() {
        let server = "/v1/servers/0b7c4c1e-6f0e-4a55-9a3c-2f7f0d6d7b10";
        let upload = "0123456789abcdef0123456789abcdef";
        for (method, path, pool, fence, etag, destructive) in [
            (Method::GET, "files", Pool::Read, Fence::Cutover, true, None),
            (
                Method::GET,
                "files/content",
                Pool::Read,
                Fence::Cutover,
                false,
                None,
            ),
            (
                Method::GET,
                "files/preview",
                Pool::Read,
                Fence::Cutover,
                false,
                None,
            ),
            (Method::GET, "trash", Pool::Read, Fence::Cutover, true, None),
            (
                Method::POST,
                "files",
                Pool::Default,
                Fence::Preparing,
                false,
                None,
            ),
            (
                Method::PATCH,
                "files",
                Pool::Default,
                Fence::Preparing,
                false,
                None,
            ),
            (
                Method::DELETE,
                "files",
                Pool::Default,
                Fence::Preparing,
                false,
                Some("files.delete"),
            ),
            (
                Method::PUT,
                "files/content",
                Pool::Default,
                Fence::Preparing,
                false,
                None,
            ),
            (
                Method::POST,
                "trash/abc/restore",
                Pool::Default,
                Fence::Preparing,
                false,
                None,
            ),
            (
                Method::DELETE,
                "trash/abc",
                Pool::Default,
                Fence::Preparing,
                false,
                Some("files.trash.purge"),
            ),
            (
                Method::POST,
                "uploads",
                Pool::Default,
                Fence::Preparing,
                false,
                None,
            ),
            (
                Method::PUT,
                &format!("uploads/{upload}"),
                Pool::Default,
                Fence::Preparing,
                false,
                None,
            ),
            (
                Method::DELETE,
                &format!("uploads/{upload}"),
                Pool::Default,
                Fence::Preparing,
                false,
                None,
            ),
            (
                Method::GET,
                &format!("uploads/{upload}"),
                Pool::Read,
                Fence::Cutover,
                false,
                None,
            ),
        ] {
            let route = lookup(&method, &format!("{server}/{path}"));
            assert_eq!(route.handler, Handler::ServerFiles, "{method} {path}");
            assert!(route.native() && route.server() && route.auth == Auth::Session);
            assert_eq!(
                (route.pool, route.fence, route.etag, route.destructive),
                (pool, fence, etag, destructive),
                "{method} {path}"
            );
        }
        for (method, path, allow) in [
            (Method::PUT, "files", "GET, POST, PATCH, DELETE"),
            (Method::POST, "files/content", "GET, PUT"),
            (Method::POST, "trash", "GET"),
            (Method::GET, "uploads", "POST"),
        ] {
            let route = lookup(&method, &format!("{server}/{path}"));
            assert_eq!(
                route.handler,
                Handler::NativeMethod(allow),
                "{method} {path}"
            );
        }
        let follow = lookup(&Method::GET, &format!("{server}/files/follow"));
        assert_eq!(follow.handler, Handler::Stream(StreamKind::FileFollow));
        let old = lookup(&Method::POST, &format!("{server}/manage/files/delete"));
        assert_eq!(
            (old.handler, old.destructive),
            (Handler::Worker, Some("files.delete"))
        );
    }

    /// Removal is soft and audited; purge has its own capability, not an owner
    /// row; a cleanup plan is free to make and its apply is audited.
    #[test]
    fn removal_purge_and_cleanup_rows_carry_scope_fence_and_audit() {
        let id = "0b7c4c1e-6f0e-4a55-9a3c-2f7f0d6d7b10";
        let purge = Scope::OwnerOr(&[Capability::HostServersPurge]);
        for (method, path, handler, scope, fence, query, destructive) in [
            (
                Method::DELETE,
                format!("/v1/servers/{id}"),
                Handler::RemoveServerV1,
                Scope::Handler,
                Fence::Preparing,
                false,
                Some("server.remove"),
            ),
            (
                Method::GET,
                "/v1/removed-servers".to_owned(),
                Handler::RemovedServersV1,
                purge,
                Fence::Cutover,
                true,
                None,
            ),
            (
                Method::POST,
                format!("/v1/removed-servers/{id}/restore"),
                Handler::RemovedServersV1,
                Scope::Owner,
                Fence::Preparing,
                false,
                None,
            ),
            (
                Method::DELETE,
                format!("/v1/removed-servers/{id}"),
                Handler::RemovedServersV1,
                purge,
                Fence::Preparing,
                true,
                Some("server.purge"),
            ),
            (
                Method::POST,
                "/v1/host/storage/plans".to_owned(),
                Handler::StoragePlans,
                Scope::Owner,
                Fence::Preparing,
                false,
                None,
            ),
            (
                Method::POST,
                format!("/v1/host/storage/plans/{id}/apply"),
                Handler::StoragePlans,
                Scope::Owner,
                Fence::Preparing,
                false,
                Some("storage.cleanup"),
            ),
        ] {
            let route = lookup(&method, &path);
            assert_eq!(route.handler, handler, "{method} {path}");
            assert!(
                route.native() && route.auth == Auth::Session,
                "{method} {path}"
            );
            assert_eq!(
                (route.scope, route.fence, route.query, route.destructive),
                (scope, fence, query, destructive),
                "{method} {path}"
            );
        }
        for (method, path, allow) in [
            (
                Method::PUT,
                format!("/v1/servers/{id}"),
                "GET, PATCH, DELETE",
            ),
            (Method::POST, "/v1/removed-servers".to_owned(), "GET"),
            (Method::GET, format!("/v1/removed-servers/{id}"), "DELETE"),
            (
                Method::GET,
                format!("/v1/removed-servers/{id}/restore"),
                "POST",
            ),
            (Method::GET, "/v1/host/storage/plans".to_owned(), "POST"),
            (
                Method::GET,
                format!("/v1/host/storage/plans/{id}/apply"),
                "POST",
            ),
        ] {
            assert_eq!(
                lookup(&method, &path).handler,
                Handler::NativeMethod(allow),
                "{method} {path}"
            );
        }
        // A trailing slash is no purge row.
        let slash = lookup(&Method::DELETE, &format!("/v1/removed-servers/{id}/"));
        assert_eq!(
            (slash.handler, slash.destructive),
            (Handler::NotFound, None)
        );
        // The old routes are retired: not audited, not fenced, not gated.
        for (method, path) in [
            (Method::DELETE, format!("/v1/host/servers/removed/{id}")),
            (Method::DELETE, format!("/v1/host/servers/{id}")),
            (Method::POST, "/v1/host/storage/cleanup".to_owned()),
        ] {
            let old = lookup(&method, &path);
            assert_eq!(
                (old.handler, old.destructive, old.fence, old.scope),
                (Handler::Retired, None, Fence::Exempt, Scope::Handler),
                "{method} {path}"
            );
        }
    }

    #[test]
    fn native_backup_and_world_rows_carry_pool_fence_and_audit() {
        let server = "/v1/servers/0b7c4c1e-6f0e-4a55-9a3c-2f7f0d6d7b10";
        let backup = "0123456789abcdef0123456789abcdef";
        use Handler::{ServerBackups as B, ServerWorlds as W};
        let read = (Pool::Read, Fence::Cutover);
        let write = (Pool::Default, Fence::Preparing);
        let world = (Pool::Default, Fence::Cutover);
        for (method, path, handler, (pool, fence), etag, query, destructive) in [
            (Method::GET, "backups".to_owned(), B, read, true, true, None),
            (
                Method::POST,
                "backups".to_owned(),
                B,
                write,
                false,
                false,
                None,
            ),
            (
                Method::GET,
                "backups/settings".to_owned(),
                B,
                read,
                false,
                false,
                None,
            ),
            (
                Method::PATCH,
                "backups/settings".to_owned(),
                B,
                write,
                false,
                false,
                None,
            ),
            (
                Method::DELETE,
                "backups/settings".to_owned(),
                B,
                write,
                false,
                false,
                None,
            ),
            (
                Method::GET,
                "backups/storage".to_owned(),
                B,
                read,
                false,
                false,
                None,
            ),
            (
                Method::GET,
                "backups/export".to_owned(),
                B,
                world,
                false,
                false,
                None,
            ),
            (
                Method::POST,
                "backups/export".to_owned(),
                B,
                world,
                false,
                false,
                None,
            ),
            (
                Method::GET,
                format!("backups/{backup}"),
                B,
                read,
                true,
                false,
                None,
            ),
            (
                Method::DELETE,
                format!("backups/{backup}"),
                B,
                write,
                false,
                false,
                Some("backups.delete"),
            ),
            (
                Method::POST,
                format!("backups/{backup}/verify"),
                B,
                write,
                false,
                false,
                None,
            ),
            (
                Method::POST,
                format!("backups/{backup}/restore"),
                B,
                write,
                false,
                false,
                None,
            ),
            (Method::GET, "worlds".to_owned(), W, read, true, false, None),
            (
                Method::POST,
                "worlds".to_owned(),
                W,
                world,
                false,
                false,
                Some("world.new"),
            ),
            (
                Method::PUT,
                "worlds/active".to_owned(),
                W,
                world,
                false,
                false,
                Some("world.select"),
            ),
            (
                Method::GET,
                "worlds/active/datapacks".to_owned(),
                W,
                read,
                true,
                false,
                None,
            ),
            (
                Method::PATCH,
                "worlds/active/datapacks/file%2Fextra.zip".to_owned(),
                W,
                world,
                false,
                false,
                None,
            ),
        ] {
            let route = lookup(&method, &format!("{server}/{path}"));
            assert_eq!(route.handler, handler, "{method} {path}");
            assert!(route.native() && route.server() && route.auth == Auth::Session);
            assert_eq!(
                (
                    route.pool,
                    route.fence,
                    route.etag,
                    route.query,
                    route.destructive
                ),
                (pool, fence, etag, query, destructive),
                "{method} {path}"
            );
        }
        for (method, path, allow) in [
            (Method::PUT, "backups".to_owned(), "GET, POST"),
            (
                Method::POST,
                "backups/settings".to_owned(),
                "GET, PATCH, DELETE",
            ),
            (Method::PUT, format!("backups/{backup}"), "GET, DELETE"),
            (Method::GET, format!("backups/{backup}/restore"), "POST"),
            (Method::GET, "worlds/active".to_owned(), "PUT"),
            (
                Method::GET,
                "operations/backup-x/resolve".to_owned(),
                "POST",
            ),
        ] {
            let route = lookup(&method, &format!("{server}/{path}"));
            assert_eq!(
                route.handler,
                Handler::NativeMethod(allow),
                "{method} {path}"
            );
        }

        // Restore in place and restoring a safety snapshot are audited from
        // the body; restore as new and keeping the current files are not.
        let restore = lookup(&Method::POST, &format!("{server}/backups/{backup}/restore"));
        for (body, audited) in [
            (&br#"{"mode":"inPlace"}"#[..], true),
            (br#"{"mode":"asNew"}"#, false),
            (br#"{}"#, true),
            (b"not json", true),
        ] {
            assert_eq!(
                restore.destructive_for("", body),
                audited.then_some("backups.restore_in_place"),
                "{}",
                String::from_utf8_lossy(body)
            );
        }
        let backup_op = format!("{server}/operations/backup-x/resolve");
        let resolve = lookup(&Method::POST, &backup_op);
        assert_eq!(
            (resolve.handler, resolve.fence),
            (Handler::ServerOperations, Fence::Preparing)
        );
        assert_eq!(
            resolve.destructive_for(&backup_op, br#"{"choice":"keepCurrent"}"#),
            None
        );
        assert_eq!(
            resolve.destructive_for(&backup_op, br#"{"choice":"restoreSafetySnapshot"}"#),
            Some("backups.restore_in_place")
        );
        // Only a backup's recovery restores files: resolving any other kind
        // of operation is audited by what it does, or not at all.
        for (operation, body, audited) in [
            ("activation-x", &br#"{"choice":"keepCurrent"}"#[..], None),
            ("activation-x", br#"{"choice":"other"}"#, None),
            ("software-x", br#"{"choice":"anything"}"#, None),
            ("content-x", br#"{"choice":"anything"}"#, None),
            (
                "automation-x",
                br#"{"choice":"discard"}"#,
                Some("automation.discard"),
            ),
            ("automation-x", br#"{"choice":"other"}"#, None),
            ("op_x", br#"{"choice":"anything"}"#, None),
        ] {
            let path = format!("{server}/operations/{operation}/resolve");
            assert_eq!(
                lookup(&Method::POST, &path).destructive_for(&path, body),
                audited,
                "{operation}"
            );
        }

        // The old routes are unchanged.
        let old = lookup(
            &Method::POST,
            &format!("{server}/manage/backups/jobs/x/confirm"),
        );
        assert_eq!(old.destructive, Some("backups.restore_in_place"));
        let old = lookup(&Method::POST, &format!("{server}/manage/world/new"));
        assert_eq!(old.handler, Handler::Worker);
    }

    #[test]
    fn native_software_rows_carry_pool_fence_and_audit() {
        let server = "/v1/servers/0b7c4c1e-6f0e-4a55-9a3c-2f7f0d6d7b10";
        let plan = "5d0f7a3e-2c1b-4f8a-9e6d-1a2b3c4d5e6f";
        for (method, path, pool, fence, etag, query, destructive) in [
            (
                Method::GET,
                "software".to_owned(),
                Pool::Read,
                Fence::Cutover,
                true,
                false,
                None,
            ),
            (
                Method::GET,
                "software/releases".to_owned(),
                Pool::Default,
                Fence::Cutover,
                true,
                true,
                None,
            ),
            (
                Method::POST,
                "software/plans".to_owned(),
                Pool::Default,
                Fence::Preparing,
                false,
                false,
                None,
            ),
            (
                Method::POST,
                format!("software/plans/{plan}/apply"),
                Pool::Default,
                Fence::Preparing,
                false,
                false,
                Some("software.apply"),
            ),
        ] {
            let route = lookup(&method, &format!("{server}/{path}"));
            assert_eq!(route.handler, Handler::ServerSoftware, "{method} {path}");
            assert!(route.native() && route.server() && route.auth == Auth::Session);
            assert_eq!(route.scope, Scope::Handler, "the service checks the owner");
            assert_eq!(
                (
                    route.pool,
                    route.fence,
                    route.etag,
                    route.query,
                    route.destructive
                ),
                (pool, fence, etag, query, destructive),
                "{method} {path}"
            );
            // The apply takes no body; its audit never depends on one.
            assert_eq!(route.destructive_for("", b"{}"), destructive);
        }
        for (method, path, allow) in [
            (Method::POST, "software".to_owned(), "GET"),
            (Method::DELETE, "software/releases".to_owned(), "GET"),
            (Method::GET, "software/plans".to_owned(), "POST"),
            (Method::GET, format!("software/plans/{plan}/apply"), "POST"),
        ] {
            let route = lookup(&method, &format!("{server}/{path}"));
            assert_eq!(
                route.handler,
                Handler::NativeMethod(allow),
                "{method} {path}"
            );
        }
        // Old routes keep working, fenced as before; the ones that replace
        // the server's launch are now audited too.
        for (path, destructive) in [
            ("manage/software/apply", Some("software.apply")),
            ("manage/software/rollback", Some("software.rollback")),
            (
                "manage/software/custom-jar/apply",
                Some("software.custom_jar"),
            ),
            ("manage/software/plan", None),
            ("manage/software/rollback/plan", None),
            ("manage/software/custom-jar/plan", None),
            ("manage/software/restore-managed/plan", None),
        ] {
            let route = lookup(&Method::POST, &format!("{server}/{path}"));
            assert_eq!(
                (route.handler, route.fence, route.destructive),
                (Handler::Worker, Fence::Preparing, destructive),
                "{path}"
            );
        }
        let old = lookup(&Method::GET, &format!("{server}/manage/software"));
        assert_eq!((old.handler, old.destructive), (Handler::Worker, None));
    }

    #[test]
    fn native_content_automation_and_notification_rows() {
        let server = "/v1/servers/0b7c4c1e-6f0e-4a55-9a3c-2f7f0d6d7b10";
        let plan = "5d0f7a3e-2c1b-4f8a-9e6d-1a2b3c4d5e6f";
        let item = "mods%2Fsodium.jar";
        let content = Handler::ServerContent;
        let automation = Handler::ServerAutomation;
        for (method, path, handler, pool, etag, query, destructive) in [
            (
                Method::GET,
                "content".to_owned(),
                content,
                Pool::Read,
                true,
                true,
                None,
            ),
            (
                Method::POST,
                "content".to_owned(),
                content,
                Pool::Default,
                false,
                false,
                None,
            ),
            (
                Method::POST,
                "content/plans".to_owned(),
                content,
                Pool::Default,
                false,
                false,
                None,
            ),
            (
                Method::POST,
                format!("content/plans/{plan}/apply"),
                content,
                Pool::Default,
                false,
                false,
                Some("content.update"),
            ),
            (
                Method::GET,
                format!("content/{item}"),
                content,
                Pool::Read,
                false,
                false,
                None,
            ),
            (
                Method::PATCH,
                format!("content/{item}"),
                content,
                Pool::Default,
                false,
                false,
                None,
            ),
            (
                Method::DELETE,
                format!("content/{item}"),
                content,
                Pool::Default,
                false,
                false,
                Some("content.remove"),
            ),
            (
                Method::POST,
                format!("content/{item}/identify"),
                content,
                Pool::Default,
                false,
                false,
                None,
            ),
            (
                Method::GET,
                "automations".to_owned(),
                automation,
                Pool::Read,
                false,
                true,
                None,
            ),
            (
                Method::POST,
                "automations".to_owned(),
                automation,
                Pool::Default,
                false,
                false,
                None,
            ),
            (
                Method::GET,
                "automations/a1".to_owned(),
                automation,
                Pool::Read,
                false,
                false,
                None,
            ),
            (
                Method::PATCH,
                "automations/a1".to_owned(),
                automation,
                Pool::Default,
                false,
                false,
                None,
            ),
            (
                Method::DELETE,
                "automations/a1".to_owned(),
                automation,
                Pool::Default,
                false,
                false,
                Some("automation.delete"),
            ),
            (
                Method::POST,
                "automations/a1/run".to_owned(),
                automation,
                Pool::Default,
                false,
                false,
                None,
            ),
            (
                Method::GET,
                "notifications".to_owned(),
                automation,
                Pool::Read,
                false,
                true,
                None,
            ),
            (
                Method::POST,
                "notifications/read".to_owned(),
                automation,
                Pool::Default,
                false,
                false,
                None,
            ),
            (
                Method::GET,
                "notifications/settings".to_owned(),
                automation,
                Pool::Read,
                false,
                false,
                None,
            ),
            (
                Method::GET,
                "operations/automation-r1/steps".to_owned(),
                Handler::ServerOperations,
                Pool::Read,
                false,
                true,
                None,
            ),
        ] {
            let route = lookup(&method, &format!("{server}/{path}"));
            assert_eq!(route.handler, handler, "{method} {path}");
            assert!(route.native() && route.server() && route.auth == Auth::Session);
            assert_eq!(
                route.scope,
                Scope::Handler,
                "the worker checks capabilities"
            );
            // Changes keep the old routes' fence: held at cutover.
            assert_eq!(
                (
                    route.pool,
                    route.fence,
                    route.etag,
                    route.query,
                    route.destructive_for("", b"{}")
                ),
                (pool, Fence::Cutover, etag, query, destructive),
                "{method} {path}"
            );
        }
        for (method, path, allow) in [
            (Method::PUT, "content".to_owned(), "GET, POST"),
            (Method::GET, "content/plans".to_owned(), "POST"),
            (Method::GET, format!("content/plans/{plan}/apply"), "POST"),
            (
                Method::POST,
                format!("content/{item}"),
                "GET, PATCH, DELETE",
            ),
            (Method::GET, format!("content/{item}/identify"), "POST"),
            (Method::DELETE, "automations".to_owned(), "GET, POST"),
            (
                Method::PUT,
                "automations/a1".to_owned(),
                "GET, PATCH, DELETE",
            ),
            (Method::GET, "automations/a1/run".to_owned(), "POST"),
            (Method::POST, "notifications".to_owned(), "GET"),
            (Method::GET, "notifications/read".to_owned(), "POST"),
            // Alert sinks are Host configuration: no PATCH on v1.
            (Method::PATCH, "notifications/settings".to_owned(), "GET"),
            (
                Method::POST,
                "operations/automation-r1/steps".to_owned(),
                "GET",
            ),
        ] {
            let route = lookup(&method, &format!("{server}/{path}"));
            assert_eq!(
                route.handler,
                Handler::NativeMethod(allow),
                "{method} {path}"
            );
        }
        // Old routes keep working through the worker, as before.
        for (method, path) in [
            (Method::GET, "manage/content"),
            (Method::POST, "manage/content/install"),
            (Method::POST, "manage/content/cancel"),
            (Method::GET, "manage/automation/workflows"),
            (Method::POST, "manage/automation/runs/r1/discard"),
            (Method::GET, "manage/notifications"),
            (Method::POST, "manage/notifications/read"),
        ] {
            let route = lookup(&method, &format!("{server}/{path}"));
            assert_eq!(
                (route.handler, route.fence, route.destructive),
                (Handler::Worker, Fence::Cutover, None),
                "{path}"
            );
        }
    }

    #[test]
    fn native_pack_rows_carry_pool_fence_and_audit() {
        let server = "/v1/servers/0b7c4c1e-6f0e-4a55-9a3c-2f7f0d6d7b10";
        let plan = "5d0f7a3e-2c1b-4f8a-9e6d-1a2b3c4d5e6f";
        let upload = "pack-0123456789abcdef0123456789abcdef";
        let read = |path: &str, etag: bool, query: bool| {
            (
                Method::GET,
                path.to_owned(),
                Pool::Read,
                Fence::Cutover,
                etag,
                query,
                None,
            )
        };
        let write = |method: Method, path: &str, query: bool, audit: Option<&'static str>| {
            (
                method,
                path.to_owned(),
                Pool::Default,
                Fence::Preparing,
                false,
                query,
                audit,
            )
        };
        for (method, path, pool, fence, etag, query, destructive) in [
            read("pack", true, false),
            write(Method::PATCH, "pack", false, None),
            read("pack/draft", false, false),
            write(Method::PATCH, "pack/draft", false, None),
            read("pack/draft/files", false, true),
            write(Method::PUT, "pack/draft/files", true, None),
            write(Method::DELETE, "pack/draft/files", true, None),
            read("pack/draft/icon", false, false),
            write(Method::PUT, "pack/draft/icon", false, None),
            write(Method::POST, "pack/draft/imports", false, None),
            write(Method::POST, "pack/preview", false, None),
            read("pack/releases", false, false),
            write(Method::POST, "pack/releases", false, Some("pack.publish")),
            write(
                Method::POST,
                "pack/releases/provider",
                false,
                Some("pack.publish"),
            ),
            read("pack/link", false, false),
            write(Method::DELETE, "pack/link", true, Some("pack.unlink")),
            (
                Method::GET,
                "pack/link/updates".to_owned(),
                Pool::Default,
                Fence::Cutover,
                false,
                false,
                None,
            ),
            write(Method::POST, "pack/plans", false, None),
            write(
                Method::POST,
                &format!("pack/plans/{plan}/apply"),
                false,
                Some("pack.install"),
            ),
            (
                Method::GET,
                "pack/suggestions".to_owned(),
                Pool::Default,
                Fence::Cutover,
                false,
                false,
                None,
            ),
            write(
                Method::POST,
                &format!("uploads/{upload}/inspect"),
                false,
                None,
            ),
        ] {
            let route = lookup(&method, &format!("{server}/{path}"));
            assert_eq!(route.handler, Handler::ServerPack, "{method} {path}");
            assert!(route.native() && route.server() && route.auth == Auth::Session);
            assert_eq!(
                route.scope,
                Scope::Handler,
                "the worker checks capabilities"
            );
            assert_eq!(
                (
                    route.pool,
                    route.fence,
                    route.etag,
                    route.query,
                    route.destructive
                ),
                (pool, fence, etag, query, destructive),
                "{method} {path}"
            );
            assert_eq!(route.destructive_for("", b"{}"), destructive);
        }
        for (method, path, allow) in [
            (Method::POST, "pack".to_owned(), "GET, PATCH"),
            (Method::PUT, "pack/draft".to_owned(), "GET, PATCH"),
            (
                Method::POST,
                "pack/draft/files".to_owned(),
                "GET, PUT, DELETE",
            ),
            (Method::DELETE, "pack/draft/icon".to_owned(), "GET, PUT"),
            (Method::GET, "pack/draft/imports".to_owned(), "POST"),
            (Method::GET, "pack/preview".to_owned(), "POST"),
            (Method::DELETE, "pack/releases".to_owned(), "GET, POST"),
            (Method::GET, "pack/releases/provider".to_owned(), "POST"),
            (Method::PUT, "pack/link".to_owned(), "GET, DELETE"),
            (Method::POST, "pack/link/updates".to_owned(), "GET"),
            (Method::GET, "pack/plans".to_owned(), "POST"),
            (Method::GET, format!("pack/plans/{plan}/apply"), "POST"),
            (Method::POST, "pack/suggestions".to_owned(), "GET"),
            (Method::GET, format!("uploads/{upload}/inspect"), "POST"),
        ] {
            let route = lookup(&method, &format!("{server}/{path}"));
            assert_eq!(
                route.handler,
                Handler::NativeMethod(allow),
                "{method} {path}"
            );
        }
        // The pack ticket and artifact paths are unchanged.
        assert_eq!(
            lookup(&Method::POST, &format!("{server}/pack/ticket")).handler,
            Handler::PackTicket
        );
        let artifact = lookup(&Method::GET, &format!("{server}/pack/artifact"));
        assert!(artifact.handler == Handler::PackArtifact && artifact.ticket);
        let sync = lookup(&Method::GET, &format!("{server}/pack/sync"));
        assert!(sync.handler == Handler::PackSync && !sync.ticket && sync.query);
        // Old routes keep working, fenced as before; the ones that overwrite
        // the server's files or publish are now audited too.
        for (path, destructive) in [
            ("manage/pack/install/apply", Some("pack.install")),
            ("manage/pack/publish", Some("pack.publish")),
            ("manage/pack/provider/publish", Some("pack.publish")),
            ("manage/pack/server-link/unlink", Some("pack.unlink")),
            ("manage/pack/install/plan", None),
            ("manage/pack/draft", None),
            ("manage/pack/minimum", None),
        ] {
            let route = lookup(&Method::POST, &format!("{server}/{path}"));
            assert_eq!(
                (route.handler, route.fence, route.destructive),
                (Handler::Worker, Fence::Preparing, destructive),
                "{path}"
            );
        }
    }

    #[test]
    fn resource_pack_rows_leave_the_player_download_alone() {
        let server = "/v1/servers/0b7c4c1e-6f0e-4a55-9a3c-2f7f0d6d7b10";
        let plan = "0123456789abcdef0123456789abcdef";
        for (method, path, pool, fence, etag, destructive) in [
            (
                Method::GET,
                "resource-packs".to_owned(),
                Pool::Read,
                Fence::Cutover,
                true,
                None,
            ),
            (
                Method::GET,
                "resource-packs/draft".to_owned(),
                Pool::Read,
                Fence::Cutover,
                false,
                None,
            ),
            (
                Method::PATCH,
                "resource-packs/draft".to_owned(),
                Pool::Default,
                Fence::Preparing,
                false,
                None,
            ),
            (
                Method::POST,
                "resource-packs/builds".to_owned(),
                Pool::Default,
                Fence::Preparing,
                false,
                None,
            ),
            (
                Method::POST,
                "resource-packs/plans".to_owned(),
                Pool::Default,
                Fence::Preparing,
                false,
                None,
            ),
            (
                Method::POST,
                format!("resource-packs/plans/{plan}/apply"),
                Pool::Default,
                Fence::Preparing,
                false,
                Some("resource_pack.apply"),
            ),
        ] {
            let route = lookup(&method, &format!("{server}/{path}"));
            assert_eq!(
                route.handler,
                Handler::ServerResourcePacks,
                "{method} {path}"
            );
            assert!(route.native() && route.server() && route.auth == Auth::Session);
            assert_eq!(route.scope, Scope::Handler, "the hosting service checks");
            assert!(!route.query && !route.ticket);
            assert_eq!(
                (route.pool, route.fence, route.etag, route.destructive),
                (pool, fence, etag, destructive),
                "{method} {path}"
            );
            assert_eq!(route.destructive_for("", b"{}"), destructive);
        }
        for (method, path, allow) in [
            (Method::POST, "resource-packs".to_owned(), "GET"),
            (Method::PUT, "resource-packs/draft".to_owned(), "GET, PATCH"),
            (
                Method::HEAD,
                "resource-packs/draft".to_owned(),
                "GET, PATCH",
            ),
            (Method::GET, "resource-packs/builds".to_owned(), "POST"),
            (Method::HEAD, "resource-packs/builds".to_owned(), "POST"),
            (Method::GET, "resource-packs/plans".to_owned(), "POST"),
            (
                Method::GET,
                format!("resource-packs/plans/{plan}/apply"),
                "POST",
            ),
        ] {
            let route = lookup(&method, &format!("{server}/{path}"));
            assert_eq!(
                route.handler,
                Handler::NativeMethod(allow),
                "{method} {path}"
            );
            assert_eq!(route.auth, Auth::Session);
        }
        // The player download stays anonymous for every pack file name.
        let sha = "ab".repeat(32);
        for method in [Method::GET, Method::HEAD] {
            for path in [
                format!("resource-packs/{sha}.zip"),
                "resource-packs/anything.zip".to_owned(),
                format!("resource-packs/plans/{plan}"),
            ] {
                let route = lookup(&method, &format!("{server}/{path}"));
                assert_eq!(
                    (route.handler, route.auth),
                    (Handler::PublicResourcePacks, Auth::Public),
                    "{method} {path}"
                );
            }
        }
        // Old routes keep working, fenced as before; the old apply is now
        // audited like the v1 one.
        for (path, destructive) in [
            ("manage/resource-packs/apply", Some("resource_pack.apply")),
            ("manage/resource-packs/plan", None),
            ("manage/resource-packs/draft", None),
            ("manage/resource-packs/recovery/abandon", None),
        ] {
            let route = lookup(&Method::POST, &format!("{server}/{path}"));
            assert_eq!(
                (route.handler, route.fence, route.destructive),
                (Handler::Worker, Fence::Preparing, destructive),
                "{path}"
            );
        }
        let status = lookup(&Method::GET, &format!("{server}/manage/resource-packs"));
        assert_eq!(status.handler, Handler::Worker);
    }

    #[test]
    fn native_settings_document_rows_carry_pool_fence_and_audit() {
        let server = "/v1/servers/0b7c4c1e-6f0e-4a55-9a3c-2f7f0d6d7b10";
        let key = "5d0f7a3e-2c1b-4f8a-9e6d-1a2b3c4d5e6f";
        for (method, path, pool, fence, etag, query, destructive) in [
            (
                Method::GET,
                "appearance".to_owned(),
                Pool::Read,
                Fence::Cutover,
                false,
                false,
                None,
            ),
            (
                Method::PATCH,
                "appearance".to_owned(),
                Pool::Default,
                Fence::Cutover,
                false,
                false,
                None,
            ),
            (
                Method::GET,
                "appearance/icon".to_owned(),
                Pool::Read,
                Fence::Cutover,
                false,
                false,
                None,
            ),
            (
                Method::PUT,
                "appearance/icon".to_owned(),
                Pool::Default,
                Fence::Cutover,
                false,
                false,
                None,
            ),
            (
                Method::DELETE,
                "appearance/icon".to_owned(),
                Pool::Default,
                Fence::Cutover,
                false,
                false,
                None,
            ),
            (
                Method::GET,
                "appearance/game-icon".to_owned(),
                Pool::Read,
                Fence::Cutover,
                false,
                false,
                None,
            ),
            (
                Method::GET,
                "motd".to_owned(),
                Pool::Read,
                Fence::Cutover,
                false,
                false,
                None,
            ),
            (
                Method::PATCH,
                "motd".to_owned(),
                Pool::Default,
                Fence::Cutover,
                false,
                false,
                None,
            ),
            (
                Method::POST,
                "motd/preview".to_owned(),
                Pool::Default,
                Fence::Cutover,
                false,
                false,
                None,
            ),
            (
                Method::GET,
                "sleep".to_owned(),
                Pool::Read,
                Fence::Cutover,
                false,
                false,
                None,
            ),
            (
                Method::PATCH,
                "sleep".to_owned(),
                Pool::Default,
                Fence::Cutover,
                false,
                false,
                None,
            ),
            (
                Method::GET,
                "eula".to_owned(),
                Pool::Read,
                Fence::Cutover,
                false,
                false,
                None,
            ),
            (
                Method::PUT,
                "eula".to_owned(),
                Pool::Default,
                Fence::Cutover,
                false,
                false,
                None,
            ),
            (
                Method::GET,
                "properties".to_owned(),
                Pool::Read,
                Fence::Cutover,
                false,
                false,
                None,
            ),
            (
                Method::PATCH,
                "properties".to_owned(),
                Pool::Default,
                Fence::Cutover,
                false,
                false,
                None,
            ),
            (
                Method::GET,
                "java".to_owned(),
                Pool::Default,
                Fence::Cutover,
                true,
                false,
                None,
            ),
            (
                Method::PUT,
                "java".to_owned(),
                Pool::Default,
                Fence::Cutover,
                false,
                false,
                None,
            ),
            (
                Method::GET,
                "sftp".to_owned(),
                Pool::Read,
                Fence::Cutover,
                false,
                false,
                None,
            ),
            (
                Method::PATCH,
                "sftp".to_owned(),
                Pool::Default,
                Fence::Preparing,
                false,
                false,
                None,
            ),
            (
                Method::GET,
                "sftp/keys".to_owned(),
                Pool::Read,
                Fence::Cutover,
                true,
                false,
                None,
            ),
            (
                Method::POST,
                "sftp/keys".to_owned(),
                Pool::Default,
                Fence::Preparing,
                false,
                false,
                None,
            ),
            (
                Method::DELETE,
                format!("sftp/keys/{key}"),
                Pool::Default,
                Fence::Preparing,
                false,
                false,
                Some("sftp.key.revoke"),
            ),
            (
                Method::GET,
                "audit".to_owned(),
                Pool::Read,
                Fence::Cutover,
                true,
                true,
                None,
            ),
        ] {
            let route = lookup(&method, &format!("{server}/{path}"));
            assert_eq!(route.handler, Handler::ServerDocuments, "{method} {path}");
            assert!(route.native() && route.server() && route.auth == Auth::Session);
            assert_eq!(
                route.scope,
                Scope::Handler,
                "the worker checks capabilities"
            );
            assert_eq!(
                (
                    route.pool,
                    route.fence,
                    route.etag,
                    route.query,
                    route.destructive
                ),
                (pool, fence, etag, query, destructive),
                "{method} {path}"
            );
            assert_eq!(route.destructive_for("", b"{}"), destructive);
        }
        let storage = lookup(&Method::GET, &format!("{server}/storage"));
        assert_eq!(storage.handler, Handler::ServerStorageV1);
        assert!(storage.native() && storage.etag && storage.pool == Pool::Read);
        for (method, path, allow) in [
            (Method::PUT, "appearance".to_owned(), "GET, PATCH"),
            (
                Method::POST,
                "appearance/icon".to_owned(),
                "GET, PUT, DELETE",
            ),
            (Method::PUT, "appearance/game-icon".to_owned(), "GET"),
            (Method::PUT, "motd".to_owned(), "GET, PATCH"),
            (Method::GET, "motd/preview".to_owned(), "POST"),
            (Method::PUT, "sleep".to_owned(), "GET, PATCH"),
            (Method::POST, "eula".to_owned(), "GET, PUT"),
            (Method::PUT, "properties".to_owned(), "GET, PATCH"),
            (Method::POST, "java".to_owned(), "GET, PUT"),
            (Method::PUT, "sftp".to_owned(), "GET, PATCH"),
            (Method::DELETE, "sftp/keys".to_owned(), "GET, POST"),
            (Method::GET, format!("sftp/keys/{key}"), "DELETE"),
            (Method::POST, "audit".to_owned(), "GET"),
            (Method::DELETE, "storage".to_owned(), "GET"),
        ] {
            let route = lookup(&method, &format!("{server}/{path}"));
            assert_eq!(
                route.handler,
                Handler::NativeMethod(allow),
                "{method} {path}"
            );
        }
        // Old routes keep working; the old key revocation is now audited too.
        let old = lookup(&Method::DELETE, &format!("{server}/manage/sftp/keys/{key}"));
        assert_eq!(
            (old.handler, old.fence, old.destructive),
            (Handler::Worker, Fence::Preparing, Some("sftp.key.revoke"))
        );
        for path in [
            "manage/eula",
            "manage/motd/policy",
            "manage/sleep/policy",
            "manage/server/icon",
            "manage/config/server-properties",
            "manage/java/select",
            "manage/audit",
        ] {
            let route = lookup(&Method::POST, &format!("{server}/{path}"));
            assert_eq!(
                (route.handler, route.destructive),
                (Handler::Worker, None),
                "{path}"
            );
        }
    }

    #[test]
    fn player_console_metrics_and_member_rows_carry_pool_fence_and_audit() {
        let server = "/v1/servers/0b7c4c1e-6f0e-4a55-9a3c-2f7f0d6d7b10";
        let member = "5d0f7a3e-2c1b-4f8a-9e6d-1a2b3c4d5e6f";
        use Handler::{
            ServerConsole as C, ServerMembers as M, ServerMetrics as X, ServerPlayers as P,
        };
        let rows = [
            (
                Method::GET,
                "players".into(),
                P,
                Pool::Read,
                false,
                true,
                None,
            ),
            (
                Method::GET,
                "players/activity".into(),
                P,
                Pool::Read,
                false,
                true,
                None,
            ),
            (
                Method::POST,
                "players/Steve/kick".into(),
                P,
                Pool::Default,
                false,
                false,
                Some("players.kick"),
            ),
            (
                Method::POST,
                "players/Steve/kill".into(),
                P,
                Pool::Default,
                false,
                false,
                Some("players.kill"),
            ),
            (
                Method::POST,
                "players/Steve/lightning".into(),
                P,
                Pool::Default,
                false,
                false,
                Some("players.lightning"),
            ),
            (
                Method::GET,
                "whitelist".into(),
                P,
                Pool::Read,
                true,
                false,
                None,
            ),
            (
                Method::PATCH,
                "whitelist".into(),
                P,
                Pool::Default,
                false,
                false,
                None,
            ),
            (
                Method::GET,
                "whitelist/changes".into(),
                P,
                Pool::Read,
                false,
                true,
                None,
            ),
            (
                Method::PUT,
                "whitelist/Steve".into(),
                P,
                Pool::Default,
                false,
                false,
                None,
            ),
            // A player may be called `changes`.
            (
                Method::PUT,
                "whitelist/changes".into(),
                P,
                Pool::Default,
                false,
                false,
                None,
            ),
            (
                Method::DELETE,
                "whitelist/Steve".into(),
                P,
                Pool::Default,
                false,
                false,
                None,
            ),
            (Method::GET, "ops".into(), P, Pool::Read, true, false, None),
            (
                Method::PUT,
                "ops/Steve".into(),
                P,
                Pool::Default,
                false,
                false,
                Some("players.op"),
            ),
            (
                Method::DELETE,
                "ops/Steve".into(),
                P,
                Pool::Default,
                false,
                false,
                Some("players.deop"),
            ),
            (Method::GET, "bans".into(), P, Pool::Read, true, false, None),
            (
                Method::PUT,
                "bans/Steve".into(),
                P,
                Pool::Default,
                false,
                false,
                Some("players.ban"),
            ),
            (
                Method::DELETE,
                "bans/Steve".into(),
                P,
                Pool::Default,
                false,
                false,
                None,
            ),
            (
                Method::GET,
                "console".into(),
                C,
                Pool::Read,
                false,
                true,
                None,
            ),
            (
                Method::POST,
                "console".into(),
                C,
                Pool::Default,
                false,
                false,
                Some("console.command"),
            ),
            (
                Method::GET,
                "metrics".into(),
                X,
                Pool::Read,
                false,
                true,
                None,
            ),
            (
                Method::GET,
                "metrics/settings".into(),
                X,
                Pool::Read,
                false,
                false,
                None,
            ),
            (
                Method::PATCH,
                "metrics/settings".into(),
                X,
                Pool::Default,
                false,
                false,
                None,
            ),
            (
                Method::GET,
                "metrics/capture".into(),
                X,
                Pool::Default,
                false,
                true,
                None,
            ),
            (
                Method::GET,
                "members".into(),
                M,
                Pool::Read,
                true,
                true,
                None,
            ),
            (
                Method::PUT,
                format!("members/{member}/roles"),
                M,
                Pool::Default,
                false,
                false,
                Some("member.roles"),
            ),
            (
                Method::PUT,
                format!("members/{member}/overrides"),
                M,
                Pool::Default,
                false,
                false,
                Some("member.overrides"),
            ),
            (
                Method::GET,
                format!("members/{member}/devices"),
                M,
                Pool::Default,
                false,
                false,
                None,
            ),
            (
                Method::GET,
                "roles".into(),
                M,
                Pool::Read,
                true,
                false,
                None,
            ),
            (
                Method::POST,
                "roles".into(),
                M,
                Pool::Default,
                false,
                false,
                None,
            ),
            (
                Method::GET,
                "roles/capabilities".into(),
                M,
                Pool::Read,
                true,
                false,
                None,
            ),
            (
                Method::PATCH,
                "roles/moderator".into(),
                M,
                Pool::Default,
                false,
                false,
                Some("role.update"),
            ),
            (
                Method::DELETE,
                format!("roles/{member}"),
                M,
                Pool::Default,
                false,
                false,
                Some("role.delete"),
            ),
            (
                Method::POST,
                "roles/moderator/reset".into(),
                M,
                Pool::Default,
                false,
                false,
                Some("role.reset"),
            ),
            (
                Method::GET,
                "invitations".into(),
                M,
                Pool::Read,
                true,
                false,
                None,
            ),
            (
                Method::POST,
                "invitations".into(),
                M,
                Pool::Default,
                false,
                false,
                None,
            ),
            (
                Method::DELETE,
                format!("invitations/{member}"),
                M,
                Pool::Default,
                false,
                false,
                Some("invitation.revoke"),
            ),
        ];
        for (method, path, handler, pool, etag, query, destructive) in rows {
            let route = lookup(&method, &format!("{server}/{path}"));
            assert_eq!(route.handler, handler, "{method} {path}");
            assert!(route.native() && route.server() && route.auth == Auth::Session);
            assert_eq!(
                route.scope,
                Scope::Handler,
                "the handler checks capabilities"
            );
            assert_eq!(
                (
                    route.pool,
                    route.fence,
                    route.etag,
                    route.query,
                    route.destructive_for("", b"{}")
                ),
                (pool, Fence::Cutover, etag, query, destructive),
                "{method} {path}"
            );
        }
        let devices = lookup(&Method::GET, &format!("{server}/devices"));
        assert_eq!(devices.handler, Handler::ServerMembers);
        for (method, path, allow) in [
            (Method::POST, "players".to_owned(), "GET"),
            (Method::DELETE, "players/activity".to_owned(), "GET"),
            (Method::GET, "players/Steve/kick".to_owned(), "POST"),
            (Method::GET, "players/Steve/kill".to_owned(), "POST"),
            (Method::GET, "players/Steve/lightning".to_owned(), "POST"),
            (Method::PUT, "whitelist".to_owned(), "GET, PATCH"),
            (
                Method::POST,
                "whitelist/changes".to_owned(),
                "GET, PUT, DELETE",
            ),
            (Method::GET, "whitelist/Steve".to_owned(), "PUT, DELETE"),
            (Method::POST, "ops".to_owned(), "GET"),
            (Method::GET, "ops/Steve".to_owned(), "PUT, DELETE"),
            (Method::POST, "bans".to_owned(), "GET"),
            (Method::GET, "bans/Steve".to_owned(), "PUT, DELETE"),
            (Method::DELETE, "console".to_owned(), "GET, POST"),
            (Method::POST, "metrics".to_owned(), "GET"),
            (Method::PUT, "metrics/settings".to_owned(), "GET, PATCH"),
            (Method::POST, "metrics/capture".to_owned(), "GET"),
            (Method::POST, "members".to_owned(), "GET"),
            (Method::GET, format!("members/{member}/roles"), "PUT"),
            (Method::GET, format!("members/{member}/overrides"), "PUT"),
            (Method::POST, format!("members/{member}/devices"), "GET"),
            (Method::PUT, "roles".to_owned(), "GET, POST"),
            (Method::POST, "roles/capabilities".to_owned(), "GET"),
            (Method::GET, "roles/moderator".to_owned(), "PATCH, DELETE"),
            (Method::GET, "roles/moderator/reset".to_owned(), "POST"),
            (Method::PUT, "invitations".to_owned(), "GET, POST"),
            (Method::GET, format!("invitations/{member}"), "DELETE"),
            (Method::POST, "devices".to_owned(), "GET"),
        ] {
            let route = lookup(&method, &format!("{server}/{path}"));
            assert_eq!(
                route.handler,
                Handler::NativeMethod(allow),
                "{method} {path}"
            );
        }
        // Old routes keep working.
        for (method, path, handler) in [
            (Method::GET, "manage/players", Handler::Worker),
            (Method::POST, "manage/players/moderate", Handler::Worker),
            (Method::GET, "manage/console", Handler::Worker),
            (Method::POST, "manage/console", Handler::Worker),
            (Method::GET, "manage/metrics/history", Handler::Worker),
            (Method::GET, "manage/users", Handler::ServerAccess),
            (Method::PUT, "manage/roles/moderator", Handler::ServerAccess),
        ] {
            let route = lookup(&method, &format!("{server}/{path}"));
            assert_eq!(route.handler, handler, "{method} {path}");
        }
    }

    /// Slice 4e-4: create and import are one Host operation, refused while an
    /// update prepares (cancelling and reading are not); Host uploads, the
    /// picker and the audit stay with Host owners; the catalogue follows
    /// `host.servers.create`; Host people and roles check access in the
    /// handler and audit what takes authority away.
    #[test]
    fn host_create_upload_catalogue_people_and_audit_rows() {
        let op = "/v1/host/operations/create-0b7c4c1e-6f0e-4a55-9a3c-2f7f0d6d7b10";
        let upload = "/v1/host/uploads/0123456789abcdef0123456789abcdef";
        let person = "/v1/host/people/0b7c4c1e-6f0e-4a55-9a3c-2f7f0d6d7b10";
        let role = "/v1/host/roles/5d0f7a3e-2c1b-4f8a-9e6d-1a2b3c4d5e6f";
        let create = Scope::OwnerOr(SERVERS_CREATE);
        let owner = Scope::Owner;
        let any = Scope::Handler;
        let membership = format!("{person}/memberships/0b7c4c1e-6f0e-4a55-9a3c-2f7f0d6d7b10");
        for (method, path, handler, scope, fence, pool, etag, query, destructive) in [
            (
                Method::POST,
                "/v1/servers".to_owned(),
                Handler::CreateServerV1,
                create,
                Fence::Preparing,
                Pool::Default,
                false,
                false,
                None,
            ),
            (
                Method::GET,
                op.to_owned(),
                Handler::HostOperationsV1,
                create,
                Fence::Cutover,
                Pool::Default,
                false,
                false,
                None,
            ),
            (
                Method::POST,
                format!("{op}/apply"),
                Handler::HostOperationsV1,
                create,
                Fence::Preparing,
                Pool::Default,
                false,
                false,
                None,
            ),
            (
                Method::POST,
                format!("{op}/resolve"),
                Handler::HostOperationsV1,
                create,
                Fence::Preparing,
                Pool::Default,
                false,
                false,
                None,
            ),
            (
                Method::POST,
                format!("{op}/start"),
                Handler::HostOperationsV1,
                create,
                Fence::Preparing,
                Pool::Default,
                false,
                false,
                None,
            ),
            (
                Method::POST,
                format!("{op}/cancel"),
                Handler::HostOperationsV1,
                create,
                Fence::Cutover,
                Pool::Default,
                false,
                false,
                None,
            ),
            (
                Method::POST,
                "/v1/host/uploads".to_owned(),
                Handler::HostUploadsV1,
                owner,
                Fence::Exempt,
                Pool::Default,
                false,
                false,
                None,
            ),
            (
                Method::PUT,
                upload.to_owned(),
                Handler::HostUploadChunk,
                owner,
                Fence::Exempt,
                Pool::Default,
                false,
                false,
                None,
            ),
            (
                Method::GET,
                upload.to_owned(),
                Handler::HostUploadsV1,
                owner,
                Fence::Cutover,
                Pool::Default,
                false,
                false,
                None,
            ),
            (
                Method::DELETE,
                upload.to_owned(),
                Handler::HostUploadsV1,
                owner,
                Fence::Exempt,
                Pool::Default,
                false,
                false,
                None,
            ),
            (
                Method::GET,
                "/v1/host/folders".to_owned(),
                Handler::HostFoldersV1,
                owner,
                Fence::Cutover,
                Pool::Default,
                false,
                true,
                None,
            ),
            (
                Method::GET,
                "/v1/host/folders/candidates".to_owned(),
                Handler::HostFoldersV1,
                owner,
                Fence::Cutover,
                Pool::Default,
                false,
                false,
                None,
            ),
            (
                Method::GET,
                "/v1/host/folders/inspection".to_owned(),
                Handler::HostFoldersV1,
                owner,
                Fence::Cutover,
                Pool::Default,
                false,
                true,
                None,
            ),
            (
                Method::GET,
                "/v1/host/resources".to_owned(),
                Handler::HostFoldersV1,
                owner,
                Fence::Cutover,
                Pool::Default,
                false,
                true,
                None,
            ),
            (
                Method::GET,
                "/v1/catalogue/minecraft".to_owned(),
                Handler::CatalogueV1,
                create,
                Fence::Cutover,
                Pool::Default,
                true,
                false,
                None,
            ),
            (
                Method::GET,
                "/v1/catalogue/software".to_owned(),
                Handler::CatalogueV1,
                create,
                Fence::Cutover,
                Pool::Default,
                true,
                true,
                None,
            ),
            (
                Method::GET,
                "/v1/catalogue/defaults".to_owned(),
                Handler::CatalogueV1,
                create,
                Fence::Cutover,
                Pool::Default,
                false,
                false,
                None,
            ),
            (
                Method::GET,
                "/v1/catalogue/restore-sources".to_owned(),
                Handler::CatalogueV1,
                create,
                Fence::Cutover,
                Pool::Default,
                false,
                false,
                None,
            ),
            (
                Method::GET,
                "/v1/host/people".to_owned(),
                Handler::HostPeopleV1,
                any,
                Fence::Cutover,
                Pool::Read,
                true,
                false,
                None,
            ),
            (
                Method::PUT,
                format!("{person}/capabilities"),
                Handler::HostPeopleV1,
                any,
                Fence::Cutover,
                Pool::Default,
                false,
                false,
                Some("host.person.capabilities"),
            ),
            (
                Method::GET,
                format!("{person}/memberships"),
                Handler::HostPeopleV1,
                any,
                Fence::Cutover,
                Pool::Read,
                true,
                false,
                None,
            ),
            (
                Method::PUT,
                membership.clone(),
                Handler::HostPeopleV1,
                any,
                Fence::Cutover,
                Pool::Default,
                false,
                false,
                Some("host.person.membership"),
            ),
            (
                Method::GET,
                "/v1/host/roles".to_owned(),
                Handler::HostPeopleV1,
                any,
                Fence::Cutover,
                Pool::Read,
                true,
                false,
                None,
            ),
            (
                Method::POST,
                "/v1/host/roles".to_owned(),
                Handler::HostPeopleV1,
                any,
                Fence::Cutover,
                Pool::Default,
                false,
                false,
                None,
            ),
            (
                Method::GET,
                "/v1/host/roles/capabilities".to_owned(),
                Handler::HostPeopleV1,
                any,
                Fence::Cutover,
                Pool::Read,
                true,
                false,
                None,
            ),
            (
                Method::PATCH,
                role.to_owned(),
                Handler::HostPeopleV1,
                any,
                Fence::Cutover,
                Pool::Default,
                false,
                false,
                None,
            ),
            (
                Method::DELETE,
                role.to_owned(),
                Handler::HostPeopleV1,
                any,
                Fence::Cutover,
                Pool::Default,
                false,
                false,
                Some("host.role.delete"),
            ),
            (
                Method::POST,
                format!("{role}/apply"),
                Handler::HostPeopleV1,
                any,
                Fence::Cutover,
                Pool::Default,
                false,
                false,
                None,
            ),
            (
                Method::GET,
                "/v1/host/audit".to_owned(),
                Handler::HostAuditV1,
                owner,
                Fence::Cutover,
                Pool::Read,
                false,
                true,
                None,
            ),
        ] {
            let route = lookup(&method, &path);
            assert_eq!(route.handler, handler, "{method} {path}");
            assert!(
                route.native() && !route.server() && route.auth == Auth::Session,
                "{method} {path}"
            );
            assert_eq!(
                (
                    route.scope,
                    route.fence,
                    route.pool,
                    route.etag,
                    route.query,
                    route.destructive
                ),
                (scope, fence, pool, etag, query, destructive),
                "{method} {path}"
            );
        }
        for (method, path, allow) in [
            (Method::DELETE, "/v1/servers".to_owned(), "GET, POST"),
            (Method::PUT, op.to_owned(), "GET"),
            (Method::GET, format!("{op}/apply"), "POST"),
            (Method::GET, format!("{op}/resolve"), "POST"),
            (Method::GET, format!("{op}/start"), "POST"),
            (Method::GET, format!("{op}/cancel"), "POST"),
            (Method::GET, "/v1/host/uploads".to_owned(), "POST"),
            (Method::POST, upload.to_owned(), "GET, PUT, DELETE"),
            (Method::POST, "/v1/host/folders".to_owned(), "GET"),
            (
                Method::POST,
                "/v1/host/folders/candidates".to_owned(),
                "GET",
            ),
            (
                Method::POST,
                "/v1/host/folders/inspection".to_owned(),
                "GET",
            ),
            (Method::POST, "/v1/host/resources".to_owned(), "GET"),
            (Method::POST, "/v1/catalogue/minecraft".to_owned(), "GET"),
            (Method::POST, "/v1/catalogue/software".to_owned(), "GET"),
            (Method::POST, "/v1/catalogue/defaults".to_owned(), "GET"),
            (
                Method::POST,
                "/v1/catalogue/restore-sources".to_owned(),
                "GET",
            ),
            (Method::POST, "/v1/host/people".to_owned(), "GET"),
            (Method::GET, format!("{person}/capabilities"), "PUT"),
            (Method::POST, format!("{person}/memberships"), "GET"),
            (Method::GET, membership, "PUT"),
            (Method::PUT, "/v1/host/roles".to_owned(), "GET, POST"),
            (
                Method::POST,
                "/v1/host/roles/capabilities".to_owned(),
                "GET",
            ),
            (Method::GET, role.to_owned(), "PATCH, DELETE"),
            (Method::GET, format!("{role}/apply"), "POST"),
            (Method::POST, "/v1/host/audit".to_owned(), "GET"),
        ] {
            let route = lookup(&method, &path);
            assert_eq!(
                route.handler,
                Handler::NativeMethod(allow),
                "{method} {path}"
            );
        }
        // The old wrappers answer `410 legacy_endpoint_removed`, never 404 or
        // a handler, whatever the method.
        for (method, path) in [
            (Method::GET, "/v1/host/update/events"),
            (Method::POST, "/v1/host/creates/uploads"),
            (Method::POST, "/v1/host/creates/plan"),
            (Method::GET, "/v1/host/creates/defaults"),
            (Method::GET, "/v1/host/catalogue/minecraft"),
            (Method::GET, "/v1/host/catalogue/software"),
            (Method::GET, "/v1/host/manage/capabilities"),
            (Method::GET, "/v1/host/manage/people"),
            (Method::GET, "/v1/host/manage/role-presets"),
            (Method::GET, "/v1/host/manage/people/x/memberships"),
            (Method::PUT, "/v1/host/manage/roles/x"),
            (Method::GET, "/v1/host/folders/roots"),
            (Method::POST, "/v1/host/folders/resolve"),
            (Method::POST, "/v1/host/imports/plan"),
            (Method::GET, "/v1/host/servers"),
            (Method::GET, "/v1/host/servers/removed"),
            (Method::POST, "/v1/host/servers/removed/x/restore"),
            (Method::DELETE, "/v1/host/servers/x"),
            (Method::POST, "/v1/host/storage/cleanup"),
            (Method::GET, "/v1/host/storage/cleanup"),
        ] {
            assert_eq!(
                lookup(&method, path).handler,
                Handler::Retired,
                "{method} {path}"
            );
        }
        // The retired aliases do not shadow what stays.
        for (method, path, handler) in [
            (Method::GET, "/v1/host/update", Handler::Update),
            (Method::POST, "/v1/host/update/check", Handler::Update),
            (Method::GET, "/v1/host/folders", Handler::HostFoldersV1),
            (
                Method::GET,
                "/v1/host/folders/candidates",
                Handler::HostFoldersV1,
            ),
            (
                Method::GET,
                "/v1/host/folders/inspection",
                Handler::HostFoldersV1,
            ),
            (Method::GET, "/v1/catalogue/minecraft", Handler::CatalogueV1),
            (Method::GET, "/v1/host/people", Handler::HostPeopleV1),
            (Method::GET, "/v1/host/roles", Handler::HostPeopleV1),
            (Method::GET, "/v1/servers", Handler::Cards),
            (Method::POST, "/v1/servers", Handler::CreateServerV1),
            (Method::DELETE, "/v1/servers/x", Handler::RemoveServerV1),
            (
                Method::GET,
                "/v1/removed-servers",
                Handler::RemovedServersV1,
            ),
            (
                Method::POST,
                "/v1/host/storage/plans",
                Handler::StoragePlans,
            ),
            (Method::GET, "/v1/host/storage", Handler::Storage),
            (Method::GET, "/v1/events", Handler::Events),
        ] {
            assert_eq!(lookup(&method, path).handler, handler, "{method} {path}");
        }
    }
}
