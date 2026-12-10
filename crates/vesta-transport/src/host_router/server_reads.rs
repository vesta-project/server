//! Native, authorized views of the server registry and current game observations.
use super::*;
use std::collections::HashMap;
use vesta_control::{
    identity::Capability,
    machine::registry::{ServerAccessView, ServerEntry, ServerState},
    worker::{ServerActivity, ServerRole as WorkerRole},
};

#[derive(Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct CardIcons {
    icon_etag: Option<String>,
    game_icon_etag: Option<String>,
    icon_source: vesta_control::identity::management::permissions::branding::IconSource,
}

pub(super) fn lifecycle(
    entry: &ServerEntry,
    activity: Option<ServerActivity>,
) -> Option<&'static str> {
    activity
        .and_then(|game| game.lifecycle.map(|state| state.name()))
        .or(match entry.state {
            ServerState::Disabled | ServerState::Stopped => Some("offline"),
            ServerState::Sleeping => Some("sleeping"),
            ServerState::Online => Some("online"),
            ServerState::Starting => Some("starting"),
            _ => None,
        })
}

fn players(activity: Option<ServerActivity>, allowed: bool) -> serde_json::Value {
    let activity = activity.filter(|_| allowed);
    json!({
        "online": activity.and_then(|game| game.players_online),
        "max": activity.and_then(|game| game.players_max),
    })
}

fn camel_fields(value: &serde_json::Value) -> serde_json::Value {
    let Some(fields) = value.as_object() else {
        return value.clone();
    };
    serde_json::Value::Object(
        fields
            .iter()
            .map(|(key, value)| {
                let mut words = key.split('_');
                let mut camel = words.next().unwrap_or_default().to_owned();
                for word in words {
                    let mut chars = word.chars();
                    if let Some(first) = chars.next() {
                        camel.extend(first.to_uppercase());
                        camel.push_str(chars.as_str());
                    }
                }
                (camel, camel_fields(value))
            })
            .collect(),
    )
}

impl HostRouter {
    pub(super) fn refresh_card_icons(&self) {
        let Ok(workers) = self.workers.lock().map(|workers| workers.clone()) else {
            return;
        };
        let icons = workers
            .iter()
            .map(|worker| {
                (
                    worker.server_id(),
                    CardIcons {
                        icon_etag: worker.icon_etag(),
                        game_icon_etag: worker.game_icon_etag(),
                        icon_source: worker.icon_source(),
                    },
                )
            })
            .collect();
        if let Ok(mut cache) = self.card_icons.lock() {
            *cache = icons;
        }
    }

    pub(super) fn cards(&self, device: &Device) -> Reply {
        let state = &self.identity.state;
        let Ok((revision, entries)) = state.visible_server_access(device.account_id) else {
            return problem::reply(StatusCode::SERVICE_UNAVAILABLE, "host_unavailable");
        };
        let facts = self
            .imports()
            .and_then(|jobs| jobs.server_facts().ok())
            .unwrap_or_default();
        let Ok(workers) = self.workers.lock().map(|workers| {
            workers
                .iter()
                .map(|worker| (worker.server_id(), worker.clone()))
                .collect::<HashMap<_, _>>()
        }) else {
            return problem::reply(StatusCode::SERVICE_UNAVAILABLE, "host_unavailable");
        };
        let icons = self
            .card_icons
            .lock()
            .map(|icons| icons.clone())
            .unwrap_or_default();
        let items = entries.into_iter().map(|ServerAccessView { entry, role, capabilities }| {
            let id = entry.server_id;
            let enabled = entry.state != ServerState::Disabled;
            let worker = workers.get(&id).filter(|_| enabled);
            let activity = worker.and_then(|worker| worker.card_activity());
            let status = capabilities.contains(&Capability::StatusView);
            let fact = facts.get(&id).cloned().unwrap_or_default();
            let icons = icons.get(&id).cloned().unwrap_or_default();
            json!({
                "serverId": id, "role": role_name(role), "enabled": enabled,
                "authRevision": revision.to_string(),
                "name": self
                    .branding_name(id, workers.get(&id).map(Arc::as_ref))
                    .unwrap_or(entry.name.clone()),
                "gamePort": entry.game_port, "state": format!("{:?}", entry.state).to_lowercase(),
                "lifecycle": lifecycle(&entry, activity), "players": players(activity, status),
                "minecraftVersion": worker.and_then(|w| w.minecraft_version()).or(fact.minecraft_version),
                "software": fact.software.map(|(kind,version)| json!({"kind":kind,"version":version})),
                "iconEtag": icons.icon_etag, "gameIconEtag": icons.game_icon_etag,
                "iconSource": icons.icon_source,
            })
        }).collect::<Vec<_>>();
        routes::json(json!({"items":items,"next":null}))
    }

    pub(super) fn server_summary(&self, device: &Device, path: &str) -> Reply {
        let state = &self.identity.state;
        let not_found = || problem::reply(StatusCode::NOT_FOUND, "server_not_found");
        let unavailable = || problem::reply(StatusCode::SERVICE_UNAVAILABLE, "host_unavailable");
        let Ok(id) = Uuid::parse_str(path.trim_start_matches("/v1/servers/")) else {
            return not_found();
        };
        let ServerAccessView {
            entry,
            role,
            mut capabilities,
        } = match state.server_access_view(device.account_id, id) {
            Ok(Some(view)) => view,
            Ok(None) => return not_found(),
            Err(_) => return unavailable(),
        };
        let projection = WorkerRole::for_effective(role);
        capabilities.retain(|&cap| projection.permits_projection(cap));
        let worker = self
            .workers
            .lock()
            .ok()
            .and_then(|workers| {
                workers
                    .iter()
                    .find(|worker| worker.server_id() == id)
                    .cloned()
            })
            .filter(|_| entry.state != ServerState::Disabled);
        let host = if let Some(worker) = worker.as_deref() {
            let subject = match subject(self, worker, device) {
                Ok(subject) => subject,
                Err(reply) if reply.status() == StatusCode::NOT_FOUND => return not_found(),
                Err(reply) => return reply,
            };
            capabilities = subject
                .capabilities
                .iter()
                .filter_map(|cap| Capability::from_id(cap))
                .collect();
            match worker.authorize(subject) {
                Ok(host) => Some(host),
                Err(error) => return crate::manage::management_error(error),
            }
        } else {
            None
        };
        let granted = capabilities
            .iter()
            .copied()
            .map(Capability::id)
            .collect::<Vec<_>>();
        let activity = host.as_ref().and_then(ServerActivity::read);
        let status_allowed = capabilities.contains(&Capability::StatusView);
        let mut summary = json!({
            "serverId":id, "name":worker.as_ref().and_then(|w| w.branding_name()).unwrap_or(entry.name.clone()),
            "role":role_name(role), "principalId":device.account_id,
            "capabilities":granted, "lifecycle":lifecycle(&entry, activity),
            "gamePort":capabilities.contains(&Capability::PublicInfo).then_some(entry.game_port),
            "joinAddress":host.as_ref().filter(|_| capabilities.contains(&Capability::PublicInfo)).and_then(|host| host.configuration().pack().join()).map(|join| {
                let address = join.address();
                if address.contains(':') { format!("[{address}]:{}", join.port()) }
                else { format!("{address}:{}", join.port()) }
            }),
            "players":players(activity, status_allowed),
        });
        if status_allowed {
            summary["status"] = host.as_ref().and_then(|host| {
                let status = crate::manage::status::projection(host).ok()?;
                Some(json!({
                    "state": status["state"], "readiness": status["readiness"],
                    "readinessReason": status["readiness_reason"],
                    "readinessEvidence": status["readiness_evidence"], "generation": status["generation"],
                    "uptimeSeconds": status["uptime_seconds"],
                    "sleepAvailable": status["sleep_available"],
                    "onAgentStart": status["on_agent_start"],
                    "sleepBlocker": camel_fields(&status["sleep_blocker"]),
                    "playerRosterRevision": status["player_roster_revision"],
                    "playerCountObservedAtMs": status["player_count_observed_at_ms"],
                    "supervision": status["supervision"],
                    "supervisor": camel_fields(&status["supervisor"]),
                }))
            }).unwrap_or(serde_json::Value::Null);
            summary["minecraftVersion"] =
                json!(worker.as_ref().and_then(|w| w.minecraft_version()));
            summary["agentVersion"] = json!(env!("CARGO_PKG_VERSION"));
            summary["packVersion"] = json!(
                host.as_ref()
                    .map(|host| host.configuration().pack().version())
            );
        }
        // The latest metrics sample (one indexed row), for launchers that
        // have no live stream open.
        if capabilities.contains(&Capability::MetricsView) {
            summary["metrics"] = host
                .as_ref()
                .and_then(|host| {
                    let subject = host
                        .management()
                        .authorize("trusted-worker", Capability::MetricsView, None)
                        .ok()?;
                    let current = host
                        .runtime()
                        .operations_service()
                        .metrics_current(&subject)
                        .ok()?;
                    Some(crate::manage::players_v1::current(&current))
                })
                .unwrap_or(serde_json::Value::Null);
        }
        if capabilities.contains(&Capability::BackupsView)
            || capabilities.contains(&Capability::BackupsConfigure)
        {
            summary["backupsConfigured"] = json!(host.as_ref().map(|host| {
                host.backups()
                    .is_some_and(|backups| !backups.policy().profiles.is_empty())
            }));
        }
        if [
            Capability::PackEdit,
            Capability::PackAccess,
            Capability::PackDownload,
        ]
        .iter()
        .any(|cap| capabilities.contains(cap))
        {
            summary["pack"] = host
                .as_ref()
                .and_then(|host| host.releases().offering_summary().ok())
                .map(|(available, mode)| {
                    let mut pack = json!({"available":available});
                    if capabilities.contains(&Capability::PackEdit) {
                        pack["mode"] = json!(mode);
                    }
                    pack
                })
                .unwrap_or(serde_json::Value::Null);
        }
        // Host-held settings and their `If-Match` validator for `PATCH /v1/servers/{id}`.
        summary["settings"] = json!(super::server_settings::view(self, device, id));
        routes::json(summary)
    }
}
