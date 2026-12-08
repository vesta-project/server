//! Every route the Host listener serves, in match order.
//!
//! The dispatcher, the update fence, the owner gate, the worker pools,
//! conditional reads, pack tickets and the destructive-call audit all read
//! their facts from this table, so a route's policy lives in one row.
//! Per-server management suffixes forwarded to a worker are listed by area;
//! the worker's own handlers own the exact sub-routes and their capabilities.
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
    Stream,
    CreateUpload,
    Realtime,
    Logout,
    ServerList,
    Cards,
    ServerSummary,
    ServerReadMethod,
    RemovedServers,
    RemoveServer,
    ServerEnablement,
    ServerDefaultAccess,
    ServerAccess,
    ServerStartup,
    ServerStorage,
    PackTicket,
    Worker,
    HostAccess,
    HostInfo,
    Update,
    HostSettings,
    StorageCleanup,
    Storage,
    Creates,
    OwnersList,
    Ownership,
    Imports,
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
    /// Native v1 reads: problem+json errors and a strong ETag over the body.
    pub fn native_read(&self) -> bool {
        matches!(
            self.handler,
            Handler::Cards | Handler::ServerSummary | Handler::ServerReadMethod
        )
    }
    /// Per-server routes: 4 MiB bodies and their own body budget.
    pub fn server(&self) -> bool {
        self.path.starts_with("/v1/servers/")
    }
}

/// The row serving this request. The last row matches every path.
pub(super) fn lookup(method: &Method, path: &str) -> &'static Route {
    ROUTES
        .iter()
        .find(|route| route.matches(method, path))
        .expect("the table ends with a catch-all row")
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

use Handler as H;
use Verb as V;

const SERVERS_CREATE: &[Capability] = &[Capability::HostServersCreate];

pub(super) static ROUTES: &[Route] = &[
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
    server(V::Get, "/v1/servers/{id}/manage/console/stream", H::Stream),
    server(V::Get, "/v1/servers/{id}/manage/files/follow", H::Stream),
    server(V::Get, "/v1/servers/{id}/manage/metrics/stream", H::Stream),
    server(V::Get, "/v1/servers/{id}/realtime", H::Stream),
    row(V::Get, "/v1/host/realtime", H::Realtime),
    // Servers on this Host.
    Route {
        pool: Pool::Read,
        ..row(V::Get, "/v1/host/servers", H::ServerList)
    },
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
    row(V::Any, "/v1/servers", H::ServerReadMethod),
    row(V::Any, "/v1/servers/{id}", H::ServerReadMethod),
    Route {
        query: true,
        fence: Fence::Preparing,
        ..row(V::Get, "/v1/host/servers/removed", H::RemovedServers)
    },
    Route {
        fence: Fence::Preparing,
        ..row(V::Any, "/v1/host/servers/removed", H::RemovedServers)
    },
    Route {
        fence: Fence::Preparing,
        destructive: Some("server.purge"),
        ..row(
            V::Delete,
            "/v1/host/servers/removed/{id}",
            H::RemovedServers,
        )
    },
    Route {
        fence: Fence::Preparing,
        ..row(V::Any, "/v1/host/servers/removed/*", H::RemovedServers)
    },
    Route {
        fence: Fence::Preparing,
        destructive: Some("server.remove"),
        ..row(V::Delete, "/v1/host/servers/{id}", H::RemoveServer)
    },
    Route {
        fence: Fence::Preparing,
        ..row(V::Delete, "/v1/host/servers/*", H::RemoveServer)
    },
    Route {
        fence: Fence::Preparing,
        ..owner(V::Any, "/v1/host/servers/*", H::NotFound)
    },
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
    server(V::Post, "/v1/servers/{id}/pack/ticket", H::PackTicket),
    Route {
        ticket: true,
        ..server(V::Get, "/v1/servers/{id}/pack/artifact", H::Worker)
    },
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
    fenced("/v1/servers/{id}/manage/software"),
    fenced("/v1/servers/{id}/manage/software/*"),
    fenced("/v1/servers/{id}/manage/backups"),
    fenced("/v1/servers/{id}/manage/backups/*"),
    fenced("/v1/servers/{id}/manage/restore"),
    fenced("/v1/servers/{id}/manage/restore/*"),
    fenced("/v1/servers/{id}/manage/files"),
    fenced("/v1/servers/{id}/manage/files/*"),
    fenced("/v1/servers/{id}/manage/sftp"),
    fenced("/v1/servers/{id}/manage/sftp/*"),
    fenced("/v1/servers/{id}/manage/pack"),
    fenced("/v1/servers/{id}/manage/pack/*"),
    fenced("/v1/servers/{id}/manage/modpack"),
    fenced("/v1/servers/{id}/manage/modpack/*"),
    fenced("/v1/servers/{id}/manage/resource-packs"),
    fenced("/v1/servers/{id}/manage/resource-packs/*"),
    fenced("/v1/servers/{id}/manage/operations"),
    fenced("/v1/servers/{id}/manage/operations/*"),
    fenced("/v1/servers/{id}/manage/lifecycle"),
    fenced("/v1/servers/{id}/manage/lifecycle/*"),
    // Everything else on a server: console, players, config, metrics, status,
    // discovery, pack status and the rest of the worker's management routes.
    server(V::Any, "/v1/servers/*", H::Worker),
    // Host people and role presets: each handler checks host access itself.
    Route {
        pool: Pool::Read,
        etag: true,
        ..row(V::Get, "/v1/host/manage/capabilities", H::HostAccess)
    },
    Route {
        pool: Pool::Read,
        etag: true,
        ..row(V::Get, "/v1/host/manage/people", H::HostAccess)
    },
    Route {
        pool: Pool::Read,
        etag: true,
        ..row(V::Get, "/v1/host/manage/role-presets", H::HostAccess)
    },
    Route {
        pool: Pool::Read,
        etag: true,
        ..row(
            V::Get,
            "/v1/host/manage/people/{id}/memberships",
            H::HostAccess,
        )
    },
    Route {
        pool: Pool::Read,
        ..row(V::Get, "/v1/host/manage/*", H::HostAccess)
    },
    row(V::Any, "/v1/host/manage/*", H::HostAccess),
    // The Host itself.
    Route {
        pool: Pool::Read,
        ..row(V::Get, "/v1/host", H::HostInfo)
    },
    Route {
        fence: Fence::Exempt,
        ..row(V::Any, "/v1/host/update", H::Update)
    },
    Route {
        fence: Fence::Exempt,
        ..row(V::Any, "/v1/host/update/*", H::Update)
    },
    Route {
        scope: Scope::OwnerOr(&[Capability::HostSettingsEdit]),
        ..row(V::Patch, "/v1/host", H::HostSettings)
    },
    Route {
        fence: Fence::Preparing,
        destructive: Some("storage.cleanup"),
        ..owner(V::Post, "/v1/host/storage/cleanup", H::StorageCleanup)
    },
    Route {
        fence: Fence::Preparing,
        ..owner(V::Any, "/v1/host/storage/cleanup", H::Storage)
    },
    owner(V::Any, "/v1/host/storage", H::Storage),
    owner(V::Any, "/v1/host/storage/*", H::Storage),
    Route {
        query: true,
        scope: Scope::OwnerOr(SERVERS_CREATE),
        ..row(V::Any, "/v1/host/catalogue/software", H::Creates)
    },
    Route {
        scope: Scope::OwnerOr(SERVERS_CREATE),
        ..row(V::Any, "/v1/host/catalogue/*", H::Creates)
    },
    Route {
        fence: Fence::Exempt,
        ..owner(V::Post, "/v1/host/creates/uploads", H::CreateUpload)
    },
    Route {
        fence: Fence::Preparing,
        scope: Scope::OwnerOr(SERVERS_CREATE),
        ..row(V::Any, "/v1/host/creates/*", H::Creates)
    },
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
    owner(V::Any, "/v1/host/folders/*", H::Imports),
    Route {
        fence: Fence::Preparing,
        ..owner(V::Any, "/v1/host/imports/*", H::Imports)
    },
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
