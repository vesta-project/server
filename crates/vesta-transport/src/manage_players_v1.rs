//! Native v1 players, moderation lists, console and metrics of one server,
//! under `/v1/servers/{id}`.
//!
//! - `players` (who is online) and `players/activity` (joins and leaves).
//! - `whitelist`, `ops` and `bans` are three lists with the same verbs:
//!   `GET <list>`, `PUT <list>/{player}`, `DELETE <list>/{player}`. Changes
//!   to a running game are commands bound to its generation and answer `202`
//!   with an operation. Whitelist changes also work while the game is
//!   stopped (an edit of `whitelist.json` under `If-Match`) and while it runs
//!   (kept for the run and applied by the Host, `202` with a change id).
//! - `POST players/{player}/kick` (and `kill`, `lightning`).
//! - `GET console?before=`, `POST console {command, expectedGeneration}`.
//! - `GET metrics?series=&from=&step=`, `GET/PATCH metrics/settings`,
//!   `GET metrics/capture` (a download).
//!
//! There are no confirmation tokens. An operator grant is one request: the
//! Host issues and consumes the runtime's confirmation itself, and both steps
//! recheck the live generation, as a force stop does.
#![allow(
    clippy::result_large_err,
    reason = "early error replies are returned directly as HTTP responses"
)]
use super::backups_v1::camel;
use super::*;
use std::collections::BTreeMap;
use uuid::Uuid;
use vesta_control::{
    files::{EULA_ABSENT, FileError, OfflineWhitelistPatch, StartupWhitelistPatch},
    identity::Subject,
    metrics::{Fetch, Resolution},
    moderation::{self, ModerationAction},
};

/// The credential a Host-authorized worker accepts for its own subject.
const TRUSTED: &str = "trusted-worker";
const MAX_JSON_BYTES: usize = 16 * 1024;
const DAY_MS: i64 = 86_400_000;

pub(crate) struct Request<'a> {
    pub server: Uuid,
    pub method: &'a Method,
    /// The path after `/v1/servers/{id}/`.
    pub path: &'a str,
    pub query: Option<&'a str>,
    pub idempotency_key: Option<&'a str>,
    pub if_match: Option<&'a str>,
    pub if_none_match: Option<&'a str>,
    pub body: &'a [u8],
}

/// The caller's subject is already authorized for this server by the Host.
pub(crate) fn dispatch(host: &NetworkHost, request: Request<'_>) -> Reply {
    if request.body.len() > MAX_JSON_BYTES {
        return error(StatusCode::PAYLOAD_TOO_LARGE, "request_too_large");
    }
    let subject = match host.management().authenticate(TRUSTED) {
        Ok(subject) => subject,
        Err(e) => return management_error(e),
    };
    let call = Call {
        host,
        subject: &subject,
        request: &request,
    };
    let segments = request.path.split('/').collect::<Vec<_>>();
    let empty = request.body.is_empty();
    let bare = request.query.is_none();
    let mut reply = match (request.method, segments.as_slice()) {
        (&Method::GET, ["players"]) if empty => call.players(),
        (&Method::GET, ["players", "activity"]) if empty => call.activity(),
        (&Method::POST, ["players", player, action]) if bare => call.player_action(player, action),
        (&Method::GET, ["whitelist"]) if empty && bare => call.whitelist(),
        (&Method::PATCH, ["whitelist"]) if bare => call.whitelist_patch(),
        (&Method::GET, ["whitelist", "changes"]) if empty => call.whitelist_changes(),
        (&Method::PUT, ["whitelist", player]) if bare => call.whitelist_write(player, true),
        (&Method::DELETE, ["whitelist", player]) if bare => call.whitelist_write(player, false),
        (&Method::GET, ["ops"]) if empty && bare => call.list(List::Ops),
        (&Method::GET, ["bans"]) if empty && bare => call.list(List::Bans),
        (&Method::PUT, ["ops", player]) if bare => call.operator(player, true),
        (&Method::DELETE, ["ops", player]) if bare => call.operator(player, false),
        (&Method::PUT, ["bans", player]) if bare => call.ban(player),
        (&Method::DELETE, ["bans", player]) if bare => call.pardon(player),
        (&Method::GET, ["console"]) if empty => call.console(),
        (&Method::POST, ["console"]) if bare => call.console_command(),
        (&Method::GET, ["metrics"]) if empty => call.metrics(),
        (&Method::GET, ["metrics", "settings"]) if empty && bare => call.metrics_settings(),
        (&Method::PATCH, ["metrics", "settings"]) if bare => call.metrics_settings_patch(),
        (&Method::GET, ["metrics", "capture"]) if empty => call.capture(),
        _ => invalid(),
    };
    reply.headers_mut().remove("x-vesta-api-version");
    reply.headers_mut().remove("x-vesta-request-id");
    reply
}

struct Call<'a> {
    host: &'a NetworkHost,
    subject: &'a Subject,
    request: &'a Request<'a>,
}

#[derive(Clone, Copy)]
enum List {
    Ops,
    Bans,
}

fn invalid() -> Reply {
    error(StatusCode::BAD_REQUEST, "invalid_request")
}
fn native(status: StatusCode, value: Value) -> Reply {
    response(
        status,
        serde_json::to_vec(&value).expect("JSON"),
        "application/json",
    )
}
/// `412` naming the revision the caller should read again (when known).
fn stale(current: Option<String>) -> Reply {
    envelope(
        StatusCode::PRECONDITION_FAILED,
        json!({"error":{"code":"precondition_failed","currentRevision":current}}),
    )
}
/// The validator in a header, unquoted.
fn unquoted(value: &str) -> Option<&str> {
    let value = value.trim();
    let value = value
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .unwrap_or(value);
    (!value.is_empty() && value.len() <= 128 && value.bytes().all(|b| b.is_ascii_graphic()))
        .then_some(value)
}
/// `name=value` pairs, each name at most once and only from `allowed`.
fn fields(query: Option<&str>, allowed: &[&str]) -> Option<BTreeMap<String, String>> {
    let mut result = BTreeMap::new();
    if let Some(query) = query {
        if query.is_empty() || query.len() > 1024 {
            return None;
        }
        for field in query.split('&') {
            let (name, value) = field.split_once('=')?;
            if !allowed.contains(&name)
                || value.is_empty()
                || result.insert(name.to_owned(), value.to_owned()).is_some()
            {
                return None;
            }
        }
    }
    Some(result)
}
fn number(value: &str) -> Option<i64> {
    if value.is_empty()
        || value.len() > 18
        || !value.bytes().all(|b| b.is_ascii_digit())
        || (value.len() > 1 && value.starts_with('0'))
    {
        return None;
    }
    value.parse().ok()
}
fn cursor_value(server: &str, scope: &str, value: &str) -> Option<i64> {
    number(value.strip_prefix(&format!("{server}.{scope}."))?)
}

/// What a moderation body carries: the game run it targets, and for kicks
/// and bans an optional reason (and ban length).
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Target {
    expected_generation: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Kick {
    expected_generation: String,
    #[serde(default)]
    reason: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Ban {
    expected_generation: String,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    duration_seconds: Option<u64>,
}

impl Call<'_> {
    fn authorize(&self, capability: Capability) -> Result<Subject, Reply> {
        self.host
            .management()
            .authorize(TRUSTED, capability, None)
            .map_err(management_error)
    }
    fn server_key(&self) -> &str {
        self.host.management().server_id()
    }
    /// The caller's `Idempotency-Key`, scoped to this device and `scope`.
    fn scoped_key(&self, scope: &str) -> Result<String, Reply> {
        if self.request.idempotency_key.is_none() {
            return Err(error(StatusCode::BAD_REQUEST, "idempotency_key_required"));
        }
        super::key(
            self.request.idempotency_key,
            self.server_key(),
            self.subject.device.as_str(),
            scope,
        )
        .ok_or_else(invalid)
    }

    // ---- players ------------------------------------------------------------

    /// `GET players?limit=&cursor=`: who is online in the running game.
    /// Pages bind to the exact roster: a join or leave invalidates the cursor.
    fn players(&self) -> Reply {
        let subject = match self.authorize(Capability::PlayersView) {
            Ok(subject) => subject,
            Err(reply) => return reply,
        };
        let runtime = self.host.runtime();
        let unknown = || {
            native(
                StatusCode::OK,
                json!({"known":false,"generation":null,"revision":null,"playerCount":null,"items":[],"next":null}),
            )
        };
        let snapshot = match runtime.game_snapshot() {
            Ok(snapshot) => snapshot,
            Err(e) => return operation_error(e),
        };
        let Some(generation) = snapshot.generation else {
            if self.request.query.is_some()
                && super::page(self.request.query, "v1-players", self.server_key(), 200).is_none()
            {
                return invalid();
            }
            return unknown();
        };
        let roster = match runtime.management_roster(&subject, generation, Duration::from_secs(1)) {
            Ok(roster) => roster,
            Err(_) => return unknown(),
        };
        let scope = format!(
            "v1-players-{}-{}",
            roster.generation.to_hex(),
            roster.response_cursor()
        );
        // Without a query, one page of up to 200 names.
        let page = match self.request.query {
            None => Some((0, 200)),
            Some(_) => super::page(self.request.query, &scope, self.server_key(), 200),
        };
        let Some((offset, limit)) = page else {
            // A cursor from an earlier roster no longer names a position.
            return invalid();
        };
        let Ok(offset) = usize::try_from(offset) else {
            return invalid();
        };
        let visible: Vec<_> = roster
            .players
            .iter()
            .filter(|p| moderation::valid_player(p))
            .collect();
        if offset > visible.len() {
            return invalid();
        }
        let items: Vec<_> = visible
            .iter()
            .skip(offset)
            .take(limit)
            .map(|p| json!({"name": p}))
            .collect();
        let end = offset.saturating_add(items.len());
        let next = (end < visible.len()).then(|| super::cursor(self.server_key(), &scope, end));
        native(
            StatusCode::OK,
            json!({
                "known": true,
                "generation": roster.generation.to_hex(),
                "revision": roster.activity_revision().to_string(),
                "playerCount": roster.players.len(),
                "items": items,
                "next": next,
            }),
        )
    }
    /// `GET players/activity?limit=&cursor=`: joins and leaves the console
    /// showed, oldest first. Best effort: the game's log is the source.
    fn activity(&self) -> Reply {
        let subject = match self.authorize(Capability::PlayersView) {
            Ok(subject) => subject,
            Err(reply) => return reply,
        };
        let Some(values) = fields(self.request.query, &["cursor", "limit"]) else {
            return invalid();
        };
        let after = match values.get("cursor") {
            None => 0,
            Some(value) => match cursor_value(self.server_key(), "v1-activity", value) {
                Some(after) => after,
                None => return invalid(),
            },
        };
        let Some(limit) = values
            .get("limit")
            .map_or(Some(50), |v| number(v))
            .filter(|v| (1..=100).contains(v))
        else {
            return invalid();
        };
        let limit = limit as usize;
        match self
            .host
            .runtime()
            .operations_service()
            .player_activity(&subject, after, limit + 1)
        {
            Ok(mut items) => {
                let more = items.len() > limit;
                items.truncate(limit);
                let next = more
                    .then(|| items.last())
                    .flatten()
                    .map(|v| super::cursor(self.server_key(), "v1-activity", v.id));
                let items = items
                    .iter()
                    .map(|v| {
                        json!({"id": v.id.to_string(), "atMs": v.at, "generation": v.generation,
                            "name": v.name, "kind": v.kind})
                    })
                    .collect::<Vec<_>>();
                native(StatusCode::OK, json!({"items": items, "next": next}))
            }
            Err(e) => operation_error(e),
        }
    }

    // ---- moderation commands -----------------------------------------------

    /// One moderation command for the running game, `202` with its operation.
    /// Every moderation route shares one key scope, so a key reused for
    /// another change conflicts.
    fn moderate(&self, action: ModerationAction, generation: &str) -> Reply {
        let Ok(action) = action.validated() else {
            return invalid();
        };
        let subject = match self.authorize(action.capability()) {
            Ok(subject) => subject,
            Err(reply) => return reply,
        };
        let key = match self.scoped_key("/v1/servers/players/moderate") {
            Ok(key) => key,
            Err(reply) => return reply,
        };
        let Ok(expected_generation) = GenerationId::parse_hex(generation) else {
            return invalid();
        };
        if matches!(action, ModerationAction::Lightning { .. }) {
            let minecraft = self.host.minecraft_version();
            let mut version = minecraft.split('.');
            if version.next() == Some("1")
                && version
                    .next()
                    .and_then(|v| v.parse::<u32>().ok())
                    .is_some_and(|v| v < 13)
            {
                return error(StatusCode::CONFLICT, "lightning_unsupported_version");
            }
        }
        let runtime = self.host.runtime();
        let mut value = match runtime.submit_game(
            &subject,
            GameCommand::Moderate {
                expected_generation,
                action,
            },
            &key,
        ) {
            Ok(Admission::Created(value) | Admission::Existing(value)) => value,
            Err(e) => return operation_error(e),
        };
        // An operator grant is admitted awaiting confirmation. This request is
        // the caller's authorized, generation-bound intent, so the Host issues
        // and consumes the confirmation itself; both steps recheck the live
        // generation in the runtime's transaction.
        if value.state == OperationState::AwaitingConfirmation {
            let receipt =
                match runtime.issue_confirmation(&subject, &value.id, Duration::from_secs(30)) {
                    Ok(receipt) => receipt,
                    Err(e) => return operation_error(e),
                };
            value = match runtime.confirm(&subject, &value.id, receipt.token) {
                Ok(value) => value,
                Err(e) => return operation_error(e),
            };
        }
        super::v1::accepted(self.request.server, "players.moderate", &value)
    }
    /// `POST players/{player}/kick|kill|lightning`.
    fn player_action(&self, player: &str, action: &str) -> Reply {
        let player = player.to_owned();
        match action {
            "kick" => {
                let Some(input) = decode::<Kick>(self.request.body) else {
                    return invalid();
                };
                self.moderate(
                    ModerationAction::Kick {
                        player,
                        reason: input.reason,
                    },
                    &input.expected_generation,
                )
            }
            "kill" | "lightning" => {
                let Some(input) = decode::<Target>(self.request.body) else {
                    return invalid();
                };
                let action = if action == "kill" {
                    ModerationAction::Kill { player }
                } else {
                    ModerationAction::Lightning { player }
                };
                self.moderate(action, &input.expected_generation)
            }
            _ => invalid(),
        }
    }
    /// `PUT ops/{player}` (op) or `DELETE ops/{player}` (deop).
    fn operator(&self, player: &str, grant: bool) -> Reply {
        let Some(input) = decode::<Target>(self.request.body) else {
            return invalid();
        };
        let player = player.to_owned();
        let action = if grant {
            ModerationAction::Op { player }
        } else {
            ModerationAction::Deop { player }
        };
        self.moderate(action, &input.expected_generation)
    }
    /// `PUT bans/{player}` `{expectedGeneration, reason?, durationSeconds?}`.
    fn ban(&self, player: &str) -> Reply {
        let Some(input) = decode::<Ban>(self.request.body) else {
            return invalid();
        };
        self.moderate(
            ModerationAction::Ban {
                player: player.to_owned(),
                reason: input.reason,
                duration_seconds: input.duration_seconds,
            },
            &input.expected_generation,
        )
    }
    /// `DELETE bans/{player}`: pardon.
    fn pardon(&self, player: &str) -> Reply {
        let Some(input) = decode::<Target>(self.request.body) else {
            return invalid();
        };
        self.moderate(
            ModerationAction::Pardon {
                player: player.to_owned(),
            },
            &input.expected_generation,
        )
    }

    // ---- lists ----------------------------------------------------------------

    /// `GET ops` or `GET bans`: the game's files as last written.
    fn list(&self, list: List) -> Reply {
        if let Err(reply) = self.authorize(Capability::PlayersView) {
            return reply;
        }
        let directory = self.host.configuration().game();
        let items = match list {
            List::Bans => moderation::bans(directory)
                .and_then(|v| serde_json::to_value(v).map_err(|_| "players_file_malformed")),
            List::Ops => moderation::ops(directory)
                .and_then(|v| serde_json::to_value(v).map_err(|_| "players_file_malformed")),
        };
        match items {
            Ok(items) => native(StatusCode::OK, json!({"items": camel(items), "next": null})),
            Err(code) => error(StatusCode::SERVICE_UNAVAILABLE, code),
        }
    }
    /// `whitelist.json`'s SHA-256, or `absent` before there is one.
    fn whitelist_revision(&self) -> Result<String, Reply> {
        match self.host.files().offline_whitelist(self.subject) {
            Ok(value) => Ok(value["sha256"]
                .as_str()
                .map_or_else(|| EULA_ABSENT.to_owned(), str::to_owned)),
            Err(FileError::Corrupt) => Err(error(
                StatusCode::SERVICE_UNAVAILABLE,
                "players_file_malformed",
            )),
            Err(e) => Err(super::files::file_error(e)),
        }
    }
    /// Whether the game enforces its whitelist (`white-list` in
    /// server.properties) and that file's revision, for callers who can read
    /// the game settings; `None` for everyone else.
    fn whitelist_settings(&self) -> Option<(bool, String)> {
        let read = vesta_control::config::ServerPropertiesEditor::new(self.host.files())
            .read(self.subject)
            .ok()?;
        let enforced = match &read["values"]["white-list"] {
            Value::Bool(value) => *value,
            Value::String(value) => value == "true",
            _ => false,
        };
        Some((enforced, read["sha256"].as_str()?.to_owned()))
    }
    /// `GET whitelist`: the members (including changes kept for the running
    /// game), `revision` for edits while stopped, and the game's whitelist
    /// setting where the caller can read it.
    fn whitelist(&self) -> Reply {
        if let Err(reply) = self.authorize(Capability::PlayersView) {
            return reply;
        }
        let items = match self.host.files().projected_whitelist(self.host.runtime()) {
            Ok(items) => items,
            Err(_) => return error(StatusCode::SERVICE_UNAVAILABLE, "players_file_malformed"),
        };
        // Only callers who may edit `whitelist.json` read its revision.
        let revision = match self.whitelist_revision() {
            Ok(revision) => Some(revision),
            Err(reply) if reply.status() == StatusCode::FORBIDDEN => None,
            Err(reply) => return reply,
        };
        let settings = self.whitelist_settings();
        native(
            StatusCode::OK,
            json!({
                "items": camel(serde_json::to_value(items).expect("whitelist JSON")),
                "next": null,
                "revision": revision,
                "enforced": settings.as_ref().map(|s| s.0),
                "settingsRevision": settings.map(|s| s.1),
            }),
        )
    }
    /// `PATCH whitelist {enforced}` with `If-Match: "<settingsRevision>"`:
    /// turns the game's whitelist on or off (`white-list` in
    /// server.properties, read at the next start). Audited as a properties
    /// change.
    fn whitelist_patch(&self) -> Reply {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Patch {
            enforced: bool,
        }
        let Some(patch) = decode::<Patch>(self.request.body) else {
            return invalid();
        };
        let Some(raw) = self.request.if_match else {
            return error(StatusCode::PRECONDITION_REQUIRED, "precondition_required");
        };
        let current = || self.whitelist_settings().map(|s| s.1);
        let Some(revision) = unquoted(raw).filter(|r| super::files::hash(r)) else {
            return stale(current());
        };
        let key = match super::key(
            Some(&format!("v1-whitelist-{revision}-{}", patch.enforced)),
            self.server_key(),
            self.subject.device.as_str(),
            "/v1/servers/whitelist/settings",
        ) {
            Some(key) => key,
            None => return invalid(),
        };
        let changes = BTreeMap::from([("white-list".to_owned(), json!(patch.enforced))]);
        match vesta_control::config::ServerPropertiesEditor::new(self.host.files()).patch_now(
            self.subject,
            &key,
            changes,
            revision.to_owned(),
        ) {
            Ok(_) => self.whitelist(),
            Err(FileError::Conflict(_)) => stale(current()),
            Err(FileError::InvalidPath) => {
                error(StatusCode::UNPROCESSABLE_ENTITY, "settings_invalid")
            }
            Err(e) => super::files::file_error(e),
        }
    }
    /// `PUT` (add) or `DELETE` (remove) `whitelist/{player}`. The request's
    /// precondition says which game state it is for:
    ///
    /// - `{expectedGeneration}` for the running game: the Host keeps the
    ///   change for that run and applies it (`202` with a change id, followed
    ///   with `GET whitelist/changes?ids=`). Needs an `Idempotency-Key`.
    /// - `If-Match: "<revision>"` (or `"absent"`) while the game is stopped:
    ///   `whitelist.json` is edited at once (`200` with the list).
    fn whitelist_write(&self, player: &str, add: bool) -> Reply {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields, rename_all = "camelCase")]
        struct Body {
            #[serde(default)]
            expected_generation: Option<String>,
        }
        let body = if self.request.body.is_empty() {
            Body {
                expected_generation: None,
            }
        } else {
            match decode::<Body>(self.request.body) {
                Some(body) => body,
                None => return invalid(),
            }
        };
        if !moderation::valid_player(player) {
            return invalid();
        }
        let files = self.host.files();
        match (body.expected_generation, self.request.if_match) {
            (Some(_), Some(_)) => invalid(),
            (None, None) => error(StatusCode::PRECONDITION_REQUIRED, "precondition_required"),
            (Some(generation), None) => {
                if let Err(reply) = self.authorize(Capability::PlayersModerate) {
                    return reply;
                }
                let key = match self.scoped_key("/v1/servers/whitelist") {
                    Ok(key) => key,
                    Err(reply) => return reply,
                };
                if GenerationId::parse_hex(&generation).is_err() {
                    return invalid();
                }
                let patch = StartupWhitelistPatch {
                    player: player.to_owned(),
                    add,
                    expected_generation: generation,
                };
                match files.startup_whitelist_update(self.host.runtime(), self.subject, &key, patch)
                {
                    Ok(value) => {
                        let id = value["intent_id"].as_str().unwrap_or_default();
                        let location = format!(
                            "/v1/servers/{}/whitelist/changes?ids={id}",
                            self.request.server
                        );
                        let mut reply = native(
                            StatusCode::ACCEPTED,
                            json!({"changeId": id, "status": value["status"],
                                "player": value["player"], "links": {"self": location}}),
                        );
                        if let Ok(location) = http::HeaderValue::from_str(&location) {
                            reply.headers_mut().insert(http::header::LOCATION, location);
                        }
                        reply
                    }
                    // The named run is not the running one (or the game is
                    // starting, stopping or degraded).
                    Err(FileError::Conflict(_)) => stale(None),
                    Err(FileError::Corrupt) => {
                        error(StatusCode::SERVICE_UNAVAILABLE, "players_file_malformed")
                    }
                    Err(e) => super::files::file_error(e),
                }
            }
            (None, Some(raw)) => {
                let Some(revision) = unquoted(raw) else {
                    return stale(self.whitelist_revision().ok());
                };
                let expected = if revision == EULA_ABSENT {
                    None
                } else if super::files::hash(revision) {
                    Some(revision.to_owned())
                } else {
                    return stale(self.whitelist_revision().ok());
                };
                // The file's revision changes with every edit, so the same
                // revision and change name exactly one write.
                let key = match super::key(
                    Some(&format!("v1-whitelist-{revision}-{add}-{player}")),
                    self.server_key(),
                    self.subject.device.as_str(),
                    "/v1/servers/whitelist/offline",
                ) {
                    Some(key) => key,
                    None => return invalid(),
                };
                let patch = OfflineWhitelistPatch {
                    player: player.to_owned(),
                    add,
                    expected_sha256: expected,
                };
                match files.patch_offline_whitelist(self.host.runtime(), self.subject, &key, patch)
                {
                    Ok(_) => self.whitelist(),
                    Err(FileError::Conflict(_)) => {
                        let running = self
                            .host
                            .runtime()
                            .game_snapshot()
                            .map(|s| {
                                s.generation.is_some()
                                    || s.phase != vesta_control::operations::ProcessPhase::Stopped
                            })
                            .unwrap_or(true);
                        if running {
                            error(StatusCode::CONFLICT, "game_not_stopped")
                        } else {
                            stale(self.whitelist_revision().ok())
                        }
                    }
                    Err(FileError::Corrupt) => {
                        error(StatusCode::SERVICE_UNAVAILABLE, "players_file_malformed")
                    }
                    Err(e) => super::files::file_error(e),
                }
            }
        }
    }
    /// `GET whitelist/changes?ids=a,b`: what became of changes kept for a
    /// running game (`queued`, `applied`, `cancelled`, `superseded`,
    /// `failed`, or `unknown`). Without `ids`, this caller's latest 128.
    fn whitelist_changes(&self) -> Reply {
        let files = self.host.files();
        let result = match self.request.query {
            None => files.startup_whitelist_receipts(self.subject),
            Some(query) => {
                let Some(ids) = query.strip_prefix("ids=").filter(|s| s.len() <= 1200) else {
                    return invalid();
                };
                files.startup_whitelist_receipts_selected(
                    self.subject,
                    &ids.split(',')
                        .take(33)
                        .map(str::to_owned)
                        .collect::<Vec<_>>(),
                )
            }
        };
        match result {
            Ok(value) => native(
                StatusCode::OK,
                json!({"items": value["items"], "next": null}),
            ),
            Err(e) => super::files::file_error(e),
        }
    }

    // ---- console ----------------------------------------------------------------

    /// `GET console?before=&limit=` (older lines) or `?cursor=` (newer).
    /// `next` reads the page before this one; `forwardCursor` reads what
    /// arrives after it.
    fn console(&self) -> Reply {
        if let Err(reply) = self.authorize(Capability::ConsoleRead) {
            return reply;
        }
        let reply = super::console_history::dispatch(self.host, self.request.query);
        if reply.status() != StatusCode::OK {
            return reply;
        }
        let crate::ReplyBody::Bytes(bytes) = reply.body() else {
            return reply;
        };
        let Ok(value) = serde_json::from_slice::<Value>(bytes) else {
            return error(StatusCode::SERVICE_UNAVAILABLE, "temporarily_unavailable");
        };
        let data = &value["data"];
        native(
            StatusCode::OK,
            json!({
                "items": data["items"],
                "next": data["previous_cursor"],
                "forwardCursor": data["next_cursor"],
                "latestCursor": data["latest_cursor"],
            }),
        )
    }
    /// `POST console {command, expectedGeneration}`: one line for the running
    /// game, `202` with its operation. Needs an `Idempotency-Key`.
    fn console_command(&self) -> Reply {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields, rename_all = "camelCase")]
        struct Command {
            command: String,
            expected_generation: String,
        }
        let Some(input) = decode::<Command>(self.request.body) else {
            return invalid();
        };
        let subject = match self.authorize(Capability::ConsoleWrite) {
            Ok(subject) => subject,
            Err(reply) => return reply,
        };
        let key = match self.scoped_key("/v1/servers/console") {
            Ok(key) => key,
            Err(reply) => return reply,
        };
        let Ok(expected_generation) = GenerationId::parse_hex(&input.expected_generation) else {
            return invalid();
        };
        match self.host.runtime().submit_game(
            &subject,
            GameCommand::Console {
                expected_generation,
                line: input.command,
            },
            &key,
        ) {
            Ok(Admission::Created(value) | Admission::Existing(value)) => {
                super::v1::accepted(self.request.server, "console.command", &value)
            }
            Err(e) => operation_error(e),
        }
    }

    // ---- metrics ----------------------------------------------------------------

    /// The history request a `series=&from=&to=&step=` query describes. The
    /// stored resolution follows the step (raw below five minutes, five-minute
    /// buckets below a day, daily above), and the step bounds the points.
    fn fetch(&self, allow_after: bool) -> Option<Fetch> {
        let allowed: &[&str] = if allow_after {
            &["series", "from", "to", "step", "after"]
        } else {
            &["series", "from", "to", "step"]
        };
        let values = fields(self.request.query, allowed)?;
        let from = number(values.get("from")?)?;
        let to = match values.get("to") {
            Some(value) => number(value)?,
            None => std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()
                .and_then(|d| i64::try_from(d.as_millis()).ok())?,
        };
        let step = number(values.get("step")?)?;
        if !(1_000..=30 * DAY_MS).contains(&step) || to < from {
            return None;
        }
        let span = to - from;
        let resolution = if step < 300_000 && span <= 7 * DAY_MS {
            Resolution::Raw
        } else if step < DAY_MS {
            Resolution::FiveMinute
        } else {
            Resolution::Daily
        };
        let max_points = usize::try_from((span / step + 1).min(2_000)).ok()?;
        let request = Fetch {
            series: values
                .get("series")?
                .split(',')
                .map(str::to_owned)
                .collect(),
            from,
            to,
            resolution,
            max_points,
            after: match values.get("after") {
                Some(value) => Some(number(value)?),
                None => None,
            },
        };
        request.valid().then_some(request)
    }
    /// `GET metrics?series=&from=&to=&step=&after=`: stored history for the
    /// graphs. Unknown values stay null; missing buckets are gaps. `cursor`
    /// is passed back as `after` to read only what changed. The strong
    /// `ETag` follows the metrics revision; `If-None-Match` reads only the
    /// current revision before answering `304`.
    fn metrics(&self) -> Reply {
        let subject = match self.authorize(Capability::MetricsView) {
            Ok(subject) => subject,
            Err(reply) => return reply,
        };
        let Some(fetch) = self.fetch(true) else {
            return invalid();
        };
        let operations = self.host.runtime().operations_service();
        let tag = |revision: i64| {
            use sha2::{Digest, Sha256};
            let mut hash = Sha256::new();
            hash.update(self.request.query.unwrap_or_default());
            format!("\"metrics-{revision}-{:x}\"", hash.finalize())
        };
        if let Some(given) = self.request.if_none_match {
            let current = match operations.metrics_current(&subject) {
                Ok(current) => current,
                Err(e) => return operation_error(e),
            };
            if given
                .split(',')
                .map(str::trim)
                .any(|g| g == tag(current.status.revision))
            {
                let mut reply = response(StatusCode::NOT_MODIFIED, Vec::new(), "application/json");
                if let Ok(value) = http::HeaderValue::from_str(&tag(current.status.revision)) {
                    reply.headers_mut().insert(http::header::ETAG, value);
                }
                return reply;
            }
        }
        match operations.metrics_fetch(&subject, &fetch, self.host.configuration().metrics()) {
            Ok(fetched) => {
                let revision = fetched.cursor;
                let mut reply = native(StatusCode::OK, history(fetched));
                if let Ok(value) = http::HeaderValue::from_str(&tag(revision)) {
                    reply.headers_mut().insert(http::header::ETAG, value);
                }
                reply
            }
            Err(e) => operation_error(e),
        }
    }
    fn metrics_settings_value(&self) -> Result<Value, Reply> {
        let policy = self
            .host
            .runtime()
            .operations_service()
            .metrics_policy(self.subject, self.host.configuration().metrics())
            .map_err(operation_error)?;
        Ok(json!({
            "revision": policy.revision.unwrap_or(0).to_string(),
            "source": policy.source,
            "settings": camel(serde_json::to_value(policy.document.settings).expect("settings JSON")),
            "commandPolling": camel(serde_json::to_value(policy.document.command_polling).expect("polling JSON")),
            "storageBytes": policy.storage_bytes,
            "commandPollingWritesConsole": policy.command_polling_writes_console,
        }))
    }
    /// `GET metrics/settings`: sampling and retention, and whether the Host
    /// may poll the game with console commands. `revision` is `"0"` until
    /// the first save.
    fn metrics_settings(&self) -> Reply {
        if let Err(reply) = self.authorize(Capability::MetricsView) {
            return reply;
        }
        match self.metrics_settings_value() {
            Ok(value) => {
                let tag = format!("\"{}\"", value["revision"].as_str().unwrap_or("0"));
                let mut reply = native(StatusCode::OK, value);
                if let Ok(tag) = http::HeaderValue::from_str(&tag) {
                    reply.headers_mut().insert(http::header::ETAG, tag);
                }
                reply
            }
            Err(reply) => reply,
        }
    }
    /// `PATCH metrics/settings {settings?, commandPolling?}` with `If-Match`.
    /// Each member given replaces its group's named fields.
    fn metrics_settings_patch(&self) -> Reply {
        if let Err(reply) = self.authorize(Capability::MetricsView) {
            return reply;
        }
        let Some(Value::Object(patch)) = decode::<Value>(self.request.body) else {
            return invalid();
        };
        if patch.is_empty()
            || patch
                .keys()
                .any(|k| !matches!(k.as_str(), "settings" | "commandPolling"))
        {
            return invalid();
        }
        let Some(raw) = self.request.if_match else {
            return error(StatusCode::PRECONDITION_REQUIRED, "precondition_required");
        };
        let current = match self.metrics_settings_value() {
            Ok(value) => value,
            Err(reply) => return reply,
        };
        let revision = current["revision"].as_str().unwrap_or("0").to_owned();
        if unquoted(raw) != Some(revision.as_str()) {
            return stale(Some(revision));
        }
        let mut document = json!({
            "settings": current["settings"],
            "commandPolling": current["commandPolling"],
        });
        for (group, value) in patch {
            let Value::Object(members) = value else {
                return invalid();
            };
            for (name, value) in members {
                if document[&group].get(&name).is_none() {
                    return invalid();
                }
                document[&group][name] = value;
            }
        }
        let Some(document) = super::backups_v1::snake(document)
            .and_then(|d| serde_json::from_value::<vesta_control::metrics::PolicyDocument>(d).ok())
        else {
            return invalid();
        };
        if !document.valid() {
            return error(StatusCode::UNPROCESSABLE_ENTITY, "settings_invalid");
        }
        let expected = revision.parse::<i64>().ok().filter(|r| *r > 0);
        match self.host.runtime().operations_service().set_metrics_policy(
            self.subject,
            expected,
            document,
        ) {
            Ok(_) => self.metrics_settings(),
            Err(OperationError::Rejected {
                code: OperationErrorCode::SourceRevisionUnavailable,
                ..
            }) => stale(
                self.metrics_settings_value()
                    .ok()
                    .and_then(|v| v["revision"].as_str().map(str::to_owned)),
            ),
            Err(e) => operation_error(e),
        }
    }
    /// `GET metrics/capture?series=&from=&to=&step=`: a one-off diagnostic
    /// snapshot to save. It starts no profiler and holds no player names.
    fn capture(&self) -> Reply {
        let subject = match self.authorize(Capability::MetricsView) {
            Ok(subject) => subject,
            Err(reply) => return reply,
        };
        if self.request.if_none_match.is_some() {
            return invalid();
        }
        let Some(fetch) = self.fetch(false) else {
            return invalid();
        };
        match self.host.runtime().operations_service().metrics_capture(
            &subject,
            &fetch,
            self.host.configuration().metrics(),
        ) {
            Ok(capture) => {
                let mut value = camel(json!({
                    "schema": capture.schema,
                    "server_id": capture.server_id,
                    "captured_at_ms": capture.captured_at_ms,
                    "source": capture.source,
                    "profiler_started": capture.profiler_started,
                    "history_point_limit_reached": capture.history_point_limit_reached,
                }));
                value["request"] = json!({
                    "series": capture.request.series,
                    "from": capture.request.from,
                    "to": capture.request.to,
                    "resolution": capture.request.resolution,
                    "maxPoints": capture.request.max_points,
                });
                value["current"] = current(&capture.current);
                value["history"] = history(capture.history);
                let mut reply = native(StatusCode::OK, value);
                reply.headers_mut().insert(
                    "content-disposition",
                    http::HeaderValue::from_static(
                        "attachment; filename=\"vesta-performance-capture.json\"",
                    ),
                );
                reply
            }
            Err(e) => operation_error(e),
        }
    }
}

/// Columns with their series names kept as sent (`game_cpu_percent`).
fn columns(columns: vesta_control::metrics::Columnar) -> Value {
    let series = columns
        .series
        .into_iter()
        .map(|(name, column)| {
            (
                name,
                camel(serde_json::to_value(column).expect("column JSON")),
            )
        })
        .collect::<serde_json::Map<_, _>>();
    json!({
        "timestamps": columns.timestamps,
        "series": series,
        "gaps": columns.gaps,
        "tickSource": columns.tick_source,
    })
}
fn history(fetched: vesta_control::metrics::Fetched) -> Value {
    let mut value = columns(fetched.columns);
    value["resolution"] = json!(fetched.resolution);
    value["bucketMillis"] = json!(fetched.bucket_millis);
    value["cursor"] = json!(fetched.cursor.to_string());
    value["retentionGap"] = json!(fetched.retention_gap);
    value
}
/// The latest sample: what the summary and a capture show as "now".
pub(crate) fn current(current: &vesta_control::metrics::Current) -> Value {
    let sample = current.sample.as_ref().map(|sample| {
        json!({
            "sampledAtMs": sample.sampled_at,
            "generation": sample.generation,
            "phase": sample.phase,
            "readiness": sample.readiness,
            "values": sample.values,
            "unknown": sample.unknown,
            "tickSource": sample.tick_source,
        })
    });
    json!({
        "sample": sample,
        "revision": current.status.revision.to_string(),
        "lastAtMs": current.status.last_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn moderation_bodies_are_closed() {
        for raw in [
            r#"{"expectedGeneration":"x","reason":"no"}"#,
            r#"{"expected_generation":"x"}"#,
            r#"{}"#,
            "[]",
        ] {
            assert!(decode::<Target>(raw.as_bytes()).is_none(), "{raw}");
        }
        assert!(decode::<Kick>(br#"{"expectedGeneration":"x","durationSeconds":60}"#).is_none());
        let ban =
            decode::<Ban>(br#"{"expectedGeneration":"x","reason":"why","durationSeconds":60}"#)
                .unwrap();
        assert_eq!(ban.duration_seconds, Some(60));
    }
    #[test]
    fn query_fields_are_closed_and_single() {
        assert!(
            fields(
                Some("series=tps&from=0&step=1000"),
                &["series", "from", "step"]
            )
            .is_some()
        );
        for query in ["series=tps&series=tps", "series=", "other=1", "series", ""] {
            assert!(fields(Some(query), &["series"]).is_none(), "{query}");
        }
        assert_eq!(number("010"), None);
        assert_eq!(number("10"), Some(10));
    }
}
