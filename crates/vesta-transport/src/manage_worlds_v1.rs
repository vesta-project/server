//! Native v1 worlds of one server, under `/v1/servers/{id}/worlds`.
//!
//! A world is a folder in the server folder; `level-name` picks the active
//! one. A new world never deletes the old one, so `PUT worlds/active` with the
//! old world's id is the undo. World changes need the game stopped, the Host
//! owner, an `Idempotency-Key` and `If-Match` with the active world's
//! `revision`. Datapacks act on the active world.
#![allow(
    clippy::result_large_err,
    reason = "early error replies are returned directly as HTTP responses"
)]
use super::backups_v1::camel;
use super::files::file_error;
use super::*;
use uuid::Uuid;
use vesta_control::{
    files::FileError,
    identity::Subject,
    world::{NewWorld, OfflineDatapackPatch, SelectWorld, WorldStatus},
};

/// The credential a Host-authorized worker accepts for its own subject.
const TRUSTED: &str = "trusted-worker";
const MAX_JSON_BYTES: usize = 16 * 1024;

pub(crate) struct Request<'a> {
    pub server: Uuid,
    pub method: &'a Method,
    /// The path after `/v1/servers/{id}/`.
    pub path: &'a str,
    pub query: Option<&'a str>,
    pub idempotency_key: Option<&'a str>,
    pub if_match: Option<&'a str>,
    pub body: &'a [u8],
}

/// The caller's subject is already authorized for this server by the Host.
pub(crate) fn dispatch(host: &NetworkHost, request: Request<'_>) -> Reply {
    let subject = match host.management().authenticate(TRUSTED) {
        Ok(subject) => subject,
        Err(e) => return management_error(e),
    };
    if request.body.len() > MAX_JSON_BYTES {
        return error(StatusCode::PAYLOAD_TOO_LARGE, "request_too_large");
    }
    if request.query.is_some() {
        return invalid();
    }
    let call = Call {
        host,
        subject: &subject,
        request: &request,
    };
    let segments = request.path.split('/').collect::<Vec<_>>();
    let mut reply = match (request.method, segments.as_slice()) {
        (&Method::GET, ["worlds"]) => call.list(),
        (&Method::POST, ["worlds"]) => call.create(),
        (&Method::PUT, ["worlds", "active"]) => call.select(),
        (&Method::GET, ["worlds", "active", "datapacks"]) => call.datapacks(),
        (&Method::PATCH, ["worlds", "active", "datapacks", name]) => call.toggle(name),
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
fn problem(e: FileError) -> Reply {
    match e {
        // A stale revision names the current one; other conflicts (the game
        // started meanwhile, a changed file) do not.
        FileError::Conflict(Some(current)) => envelope(
            StatusCode::PRECONDITION_FAILED,
            json!({"error":{"code":"precondition_failed","currentRevision":current}}),
        ),
        FileError::Conflict(None) => error(StatusCode::CONFLICT, "world_state_conflict"),
        FileError::NotFound => error(StatusCode::NOT_FOUND, "world_not_found"),
        FileError::InvalidPath | FileError::NotDirectory | FileError::NotRegular => {
            error(StatusCode::BAD_REQUEST, "world_invalid")
        }
        FileError::Corrupt => error(StatusCode::UNPROCESSABLE_ENTITY, "world_metadata_invalid"),
        other => file_error(other),
    }
}
/// The active world, as the collection shows it (datapacks have their own read).
fn active(status: &WorldStatus) -> Value {
    let mut details = serde_json::to_value(&status.details).unwrap_or(Value::Null);
    if let Some(fields) = details.as_object_mut() {
        fields.remove("datapacks");
        fields.remove("datapack_state_source");
    }
    let mut value = camel(details);
    value["worldId"] = json!(status.name);
    value["seed"] = json!(status.seed);
    value["configuredSeed"] = json!(status.configured_seed);
    value["exists"] = json!(status.exists);
    value["revision"] = json!(status.revision);
    value
}
/// Percent-decoding of one path segment (no `+` for space).
fn segment(value: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(value.len());
    let mut input = value.bytes();
    while let Some(byte) = input.next() {
        if byte == b'%' {
            let a = (input.next()? as char).to_digit(16)?;
            let b = (input.next()? as char).to_digit(16)?;
            bytes.push((a * 16 + b) as u8);
        } else {
            bytes.push(byte);
        }
    }
    let text = String::from_utf8(bytes).ok()?;
    (!text.is_empty() && text.len() <= 256 && !text.chars().any(char::is_control)).then_some(text)
}

impl Call<'_> {
    fn authorize(&self, capability: Capability) -> Result<(), Reply> {
        self.host
            .management()
            .authorize(TRUSTED, capability, None)
            .map(|_| ())
            .map_err(management_error)
    }
    fn key(&self, intent: &str) -> Result<String, Reply> {
        super::key(
            self.request.idempotency_key,
            self.host.management().server_id(),
            self.subject.device.as_str(),
            &format!("/v1/servers/worlds/{intent}"),
        )
        .ok_or_else(|| error(StatusCode::BAD_REQUEST, "idempotency_key_required"))
    }
    /// `If-Match` with the active world's `revision` (quoted or bare).
    fn revision(&self) -> Result<String, Reply> {
        let Some(value) = self.request.if_match else {
            return Err(error(
                StatusCode::PRECONDITION_REQUIRED,
                "precondition_required",
            ));
        };
        let value = value.trim();
        let value = value
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .unwrap_or(value);
        if super::files::hash(value) {
            Ok(value.to_owned())
        } else {
            Err(error(
                StatusCode::PRECONDITION_FAILED,
                "precondition_failed",
            ))
        }
    }
    /// World changes need the game stopped; say so before anything else.
    fn stopped(&self) -> Result<(), Reply> {
        match self.host.runtime().game_snapshot() {
            Ok(snapshot) if snapshot.generation.is_none() => Ok(()),
            Ok(_) => Err(error(StatusCode::CONFLICT, "game_running")),
            Err(_) => Err(error(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
            )),
        }
    }

    /// `GET worlds`: the active world and every world kept beside it.
    fn list(&self) -> Reply {
        if self.request.if_match.is_some() || !self.request.body.is_empty() {
            return invalid();
        }
        match self.host.files().worlds(self.subject) {
            Ok((status, items)) => native(
                StatusCode::OK,
                json!({
                    "items": camel(json!(items)),
                    "next": null,
                    "active": active(&status),
                    "revision": status.revision,
                }),
            ),
            Err(e) => problem(e),
        }
    }

    /// `POST worlds` `{seed?}`: a fresh world. The old one stays where it is.
    fn create(&self) -> Reply {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Create {
            #[serde(default)]
            seed: String,
        }
        let input = match decode::<Create>(self.request.body) {
            Some(input) => input,
            None => return invalid(),
        };
        let revision = match self.revision() {
            Ok(revision) => revision,
            Err(reply) => return reply,
        };
        let key = match self.key("new") {
            Ok(key) => key,
            Err(reply) => return reply,
        };
        if let Err(reply) = self.stopped() {
            return reply;
        }
        let files = self.host.files();
        let current = match files.world(self.subject) {
            Ok(current) => current,
            Err(e) => return problem(e),
        };
        let patch = NewWorld {
            seed: input.seed,
            expected_revision: revision,
            confirm_world: current.name,
        };
        let outcome = match files.new_world(self.host.runtime(), self.subject, &key, patch) {
            Ok(outcome) => outcome,
            Err(e) => return problem(e),
        };
        let preserved = outcome["preserved_worlds"]
            .as_array()
            .and_then(|a| a.first())
            .cloned()
            .unwrap_or(Value::Null);
        let world_id = outcome["world"]["name"].clone();
        let revision = outcome["world"]["revision"].clone();
        native(
            StatusCode::CREATED,
            json!({"worldId": world_id, "previousWorldId": preserved, "revision": revision}),
        )
    }

    /// `PUT worlds/active` `{worldId}`: make a kept world active again.
    fn select(&self) -> Reply {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields, rename_all = "camelCase")]
        struct Select {
            world_id: String,
        }
        let input = match decode::<Select>(self.request.body) {
            Some(input) if !input.world_id.is_empty() && input.world_id.len() <= 128 => input,
            _ => return invalid(),
        };
        let revision = match self.revision() {
            Ok(revision) => revision,
            Err(reply) => return reply,
        };
        let key = match self.key("active") {
            Ok(key) => key,
            Err(reply) => return reply,
        };
        if let Err(reply) = self.stopped() {
            return reply;
        }
        let files = self.host.files();
        let outcome = match files.select_world(
            self.host.runtime(),
            self.subject,
            &key,
            SelectWorld {
                world_id: input.world_id,
                expected_revision: revision,
            },
        ) {
            Ok(outcome) => outcome,
            Err(e) => return problem(e),
        };
        let revision = files.world(self.subject).ok().map(|w| w.revision);
        native(
            StatusCode::OK,
            json!({
                "worldId": outcome["world_id"],
                "previousWorldId": outcome["previous_world"],
                "revision": revision,
            }),
        )
    }

    /// `GET worlds/active/datapacks`.
    fn datapacks(&self) -> Reply {
        if self.request.if_match.is_some() || !self.request.body.is_empty() {
            return invalid();
        }
        let world = match self.host.files().world(self.subject) {
            Ok(world) => world,
            Err(e) => return problem(e),
        };
        let live = self
            .host
            .runtime()
            .game_snapshot()
            .is_ok_and(|s| s.generation.is_some());
        native(
            StatusCode::OK,
            json!({
                "items": camel(json!(world.details.datapacks)),
                "next": null,
                "source": world.details.datapack_state_source,
                "worldId": world.name,
                "revision": world.revision,
                "live": live,
            }),
        )
    }

    /// `PATCH worlds/active/datapacks/{id}` `{enabled}` with `If-Match`. While
    /// the game runs it is a console command (`202` with the operation);
    /// while stopped, the world's saved selection changes (`200`).
    fn toggle(&self, name: &str) -> Reply {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Toggle {
            enabled: bool,
        }
        let Some(id) = segment(name) else {
            return invalid();
        };
        let input = match decode::<Toggle>(self.request.body) {
            Some(input) => input,
            None => return invalid(),
        };
        if let Err(reply) = self.authorize(Capability::ConfigEdit) {
            return reply;
        }
        let revision = match self.revision() {
            Ok(revision) => revision,
            Err(reply) => return reply,
        };
        let key = match self.key(&format!("datapack:{id}")) {
            Ok(key) => key,
            Err(reply) => return reply,
        };
        let files = self.host.files();
        let world = match files.world(self.subject) {
            Ok(world) => world,
            Err(e) => return problem(e),
        };
        let runtime = self.host.runtime();
        let generation = runtime.game_snapshot().ok().and_then(|s| s.generation);
        if let Some(generation) = generation {
            if world.revision != revision {
                return problem(FileError::Conflict(Some(world.revision)));
            }
            if !world
                .details
                .datapacks
                .iter()
                .any(|p| p.id == id && p.kind != "missing")
            {
                return error(StatusCode::NOT_FOUND, "datapack_not_found");
            }
            let line = format!(
                "datapack {} {}",
                if input.enabled { "enable" } else { "disable" },
                serde_json::to_string(&id).expect("string")
            );
            return match runtime.submit_game(
                self.subject,
                vesta_control::operations::GameCommand::Console {
                    expected_generation: generation,
                    line,
                },
                &key,
            ) {
                Ok(
                    vesta_control::operations::Admission::Created(op)
                    | vesta_control::operations::Admission::Existing(op),
                ) => {
                    let link = format!(
                        "/v1/servers/{}/operations/{}",
                        self.request.server,
                        op.id.as_str()
                    );
                    let mut reply = native(
                        StatusCode::ACCEPTED,
                        json!({
                            "operationId": op.id.as_str(),
                            "kind": "console.command",
                            "state": op.state.as_str(),
                            "links": {"self": link},
                        }),
                    );
                    if let Ok(value) = http::HeaderValue::from_str(&link) {
                        reply.headers_mut().insert(http::header::LOCATION, value);
                    }
                    reply
                }
                Err(e) => operation_error(e),
            };
        }
        match files.patch_offline_datapack(
            runtime,
            self.subject,
            &key,
            OfflineDatapackPatch {
                pack_id: id.clone(),
                enabled: input.enabled,
                expected_revision: revision,
            },
        ) {
            Ok(_) => {
                let revision = files.world(self.subject).ok().map(|w| w.revision);
                native(
                    StatusCode::OK,
                    json!({"id": id, "enabled": input.enabled, "revision": revision}),
                )
            }
            Err(FileError::InvalidPath) => error(StatusCode::NOT_FOUND, "datapack_not_found"),
            Err(e) => problem(e),
        }
    }
}
