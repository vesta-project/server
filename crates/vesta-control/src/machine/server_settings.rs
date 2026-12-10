//! Host-held settings of one server, read and edited together.
//!
//! Startup and default access live in Host state, so one transaction can edit
//! both. Each field keeps its own authorization. Turning a server on or off
//! also starts or stops its worker, so it is not part of this transaction.
use super::{
    HostState,
    default_access::{access_in, current_in, set_in},
    owners::Actor,
    registry::{ServerState, Visibility, server_in},
    startup::{StartupAction, StartupEdit, StartupSettings, settings_in},
    state::{expect_revision, reject, snapshot_in},
};
use crate::{IdentityErrorCode as Code, Result, identity::Capability};
use rusqlite::Connection;
use uuid::Uuid;

/// The settings this caller may read, plus the Host revision they were read at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerSettingsView {
    pub revision: u64,
    pub enabled: bool,
    /// Present with `status.view`.
    pub startup: Option<StartupSettings>,
    /// Present for owners and access-source managers who are members.
    pub default_access: Option<DefaultAccessView>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DefaultAccessView {
    pub default_role_id: Option<String>,
    pub visibility: Visibility,
}

/// A partial edit. `None` leaves a field unchanged.
#[derive(Clone, Debug, Default)]
pub struct ServerSettingsPatch {
    pub on_agent_start: Option<StartupAction>,
    pub start_delay_seconds: Option<u32>,
    /// `Some(None)` clears the default role.
    pub default_role_id: Option<Option<String>>,
    pub visibility: Option<Visibility>,
}

impl ServerSettingsPatch {
    fn startup(&self) -> bool {
        self.on_agent_start.is_some() || self.start_delay_seconds.is_some()
    }
    fn default_access(&self) -> bool {
        self.default_role_id.is_some() || self.visibility.is_some()
    }
}

fn allowed(c: &Connection, actor: Actor, server: Uuid, capability: Capability) -> Result<bool> {
    match super::roles::require_capability(c, actor, server, capability) {
        Ok(_) => Ok(true),
        Err(crate::ControlError::Rejected {
            code: Code::Forbidden,
            ..
        }) => Ok(false),
        Err(error) => Err(error),
    }
}

fn view_in(
    c: &Connection,
    actor: Actor,
    server: Uuid,
    fallback: StartupSettings,
) -> Result<ServerSettingsView> {
    let entry = server_in(c, server)?.ok_or_else(|| reject(Code::NotFound))?;
    let startup = allowed(c, actor, server, Capability::StatusView)?
        .then(|| settings_in(c, server, fallback))
        .transpose()?;
    let default_access = match access_in(c, actor, server)? {
        Some(_) => {
            let (default_role_id, visibility) = current_in(c, server)?;
            Some(DefaultAccessView {
                default_role_id,
                visibility,
            })
        }
        None => None,
    };
    Ok(ServerSettingsView {
        revision: snapshot_in(c)?.revision,
        enabled: entry.state != ServerState::Disabled,
        startup,
        default_access,
    })
}

impl HostState {
    /// The caller's view of one server's settings, in one snapshot.
    pub fn server_settings(
        &self,
        actor: Actor,
        server: Uuid,
        fallback: StartupSettings,
    ) -> Result<ServerSettingsView> {
        self.read(|c| view_in(c, actor, server, fallback))
    }

    /// Apply startup and default access edits in one transaction. `revision`
    /// must still be the Host revision the caller's view was read at, so a
    /// precondition checked on that view holds here. Any refusal changes nothing.
    pub fn patch_server_settings(
        &self,
        actor: Actor,
        server: Uuid,
        revision: u64,
        fallback: StartupSettings,
        patch: &ServerSettingsPatch,
    ) -> Result<ServerSettingsView> {
        if !patch.startup() && !patch.default_access() {
            return Err(reject(Code::InvalidRequest));
        }
        self.write(|c| {
            let now = self.now_ms();
            expect_revision(c, revision)?;
            if patch.startup() {
                StartupEdit {
                    action: patch.on_agent_start,
                    delay: patch.start_delay_seconds,
                    fallback,
                }
                .apply_in(c, now, actor, server, None)?;
            }
            if patch.default_access() {
                let (role, visibility) = current_in(c, server)?;
                let role = match &patch.default_role_id {
                    Some(role) => role.clone(),
                    None => role,
                };
                set_in(
                    c,
                    now,
                    actor,
                    server,
                    None,
                    role.as_deref(),
                    patch.visibility.unwrap_or(visibility),
                )?;
            }
            view_in(c, actor, server, fallback)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine::registry::ServerEntry;
    use std::sync::Arc;

    fn host() -> (tempfile::TempDir, HostState, Actor, Uuid) {
        let tmp = tempfile::tempdir().unwrap();
        let state =
            HostState::open(tmp.path().join("host"), Arc::new(vesta_state::SystemClock)).unwrap();
        let owner = state.claim(Uuid::new_v4(), "Owner", [5; 32]).unwrap();
        let actor = Actor::Account(owner.account_id);
        let server = Uuid::new_v4();
        state
            .register_server(
                actor,
                &ServerEntry {
                    server_id: server,
                    name: "Settings".into(),
                    game_port: 31021,
                    state: ServerState::Stopped,
                    visibility: Visibility::Private,
                },
                state.snapshot().unwrap().revision,
            )
            .unwrap();
        (tmp, state, actor, server)
    }

    /// A refused default access edit must not leave the startup half applied.
    #[test]
    fn a_refused_field_leaves_the_other_unchanged() {
        let (_tmp, state, actor, server) = host();
        let before = state
            .server_settings(actor, server, StartupSettings::default())
            .unwrap();
        let refused = state.patch_server_settings(
            actor,
            server,
            before.revision,
            StartupSettings::default(),
            &ServerSettingsPatch {
                start_delay_seconds: Some(30),
                // Public needs a default role.
                default_role_id: Some(None),
                visibility: Some(Visibility::Public),
                ..Default::default()
            },
        );
        assert!(refused.is_err());
        let after = state
            .server_settings(actor, server, StartupSettings::default())
            .unwrap();
        assert_eq!(after, before);

        let edited = state
            .patch_server_settings(
                actor,
                server,
                before.revision,
                StartupSettings::default(),
                &ServerSettingsPatch {
                    start_delay_seconds: Some(30),
                    default_role_id: Some(Some("player".into())),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(edited.startup.unwrap().start_delay_seconds, 30);
        let access = edited.default_access.unwrap();
        assert_eq!(access.default_role_id.as_deref(), Some("pack-user"));
        assert_eq!(access.visibility, Visibility::Private);
        // A stale revision is refused before anything changes.
        let stale = state.patch_server_settings(
            actor,
            server,
            before.revision,
            StartupSettings::default(),
            &ServerSettingsPatch {
                start_delay_seconds: Some(5),
                ..Default::default()
            },
        );
        assert!(matches!(
            stale,
            Err(crate::ControlError::Rejected {
                code: Code::Conflict,
                ..
            })
        ));
    }
}
