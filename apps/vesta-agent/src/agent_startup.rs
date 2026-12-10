//! OS-local managed-agent startup policy. Never changes Minecraft startup or EULA.
//! Per-server boot registration (`agent serve` units) is retired; use `vesta-agent host`.
//! `agent startup status|manual` remains for inspecting and unregistering an old unit.
use crate::{
    cli::AgentStartupChoice,
    local_files::{self, Result},
    servers,
};
use std::{
    fs,
    io::{self, IsTerminal, Write},
    path::Path,
};
use vesta_setup::server_startup::{self, Registration, Status};

const RECEIPT: &str = "agent-startup.json";

pub fn choose(selected: Option<AgentStartupChoice>) -> Result<AgentStartupChoice> {
    if let Some(choice) = selected {
        return Ok(choice);
    }
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(
            "Choose --agent-startup manual. Boot registration is retired; use vesta-agent host. This controls the agent, not Minecraft.",
        );
    }
    println!("Per-server agent boot registration is retired.");
    println!(
        "Use vesta-agent host for the long-running Host. Minecraft stays stopped until started explicitly."
    );
    println!("Agent startup for this create: manual.");
    let _ = io::stdout().flush();
    Ok(AgentStartupChoice::Manual)
}

pub fn preflight(choice: AgentStartupChoice) -> Result<()> {
    if choice == AgentStartupChoice::Boot {
        return Err("local_agent_boot_startup_retired_use_vesta_agent_host");
    }
    Ok(())
}

fn load(directory: &Path) -> Result<Option<Registration>> {
    let path = directory.join(RECEIPT);
    local_files::guard(&path)?;
    match fs::symlink_metadata(&path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("local_agent_startup_receipt_unavailable"),
        Ok(_) => (),
    }
    let registration: Registration = serde_json::from_slice(&local_files::read(&path, 16_384)?)
        .map_err(|_| "local_agent_startup_receipt_invalid")?;
    if fs::canonicalize(directory).map_err(|_| "local_path_refused")? != registration.server_dir
        || directory.file_name().and_then(|id| id.to_str()) != Some(registration.server_id.as_str())
    {
        return Err("local_agent_startup_receipt_identity_changed");
    }
    Ok(Some(registration))
}

/// Caller holds the server lease and has proved all game/runtime processes quiescent.
pub fn disable_quiescent(directory: &Path) -> Result<()> {
    if let Some(registration) = load(directory)? {
        vesta_setup::server_startup::disable(&registration).map_err(|error| {
            eprintln!("{error}");
            "local_agent_startup_removal_failed"
        })?;
    }
    Ok(())
}

/// `vesta manage <server> agent startup status|manual`. Boot stays refused.
pub fn command(root: &Path, name: &str, choice: Option<AgentStartupChoice>) -> Result<()> {
    let _registry = local_files::lock(&root.join("registry.lock"))?;
    let server = servers::resolve(root, name)?;
    match choice {
        Some(AgentStartupChoice::Boot) => {
            preflight(AgentStartupChoice::Boot)?;
            return Err("local_agent_boot_startup_retired_use_vesta_agent_host");
        }
        Some(AgentStartupChoice::Manual) => {
            let _lease = local_files::lock(
                &servers::managed_lease(&server.directory).ok_or("local_record_invalid")?,
            )?;
            crate::sessions::require_stopped(&server.directory)?;
            disable_quiescent(&server.directory)?;
            println!("Agent startup: manual. Minecraft startup is unchanged.");
        }
        None => {
            let enabled = match load(&server.directory)? {
                None => false,
                Some(registration) => {
                    server_startup::status(&registration).map_err(|error| {
                        eprintln!("{error}");
                        "local_agent_startup_status_failed"
                    })? == Status::Enabled
                }
            };
            println!(
                "Agent startup: {}. Minecraft startup is separate.",
                if enabled { "machine boot" } else { "manual" }
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn explicit_choices_do_not_prompt_and_manual_needs_no_os_registration() {
        assert_eq!(
            choose(Some(AgentStartupChoice::Manual)).unwrap(),
            AgentStartupChoice::Manual
        );
        assert_eq!(
            choose(Some(AgentStartupChoice::Boot)).unwrap(),
            AgentStartupChoice::Boot
        );
        assert!(preflight(AgentStartupChoice::Manual).is_ok());
    }
    #[test]
    fn boot_startup_is_refused_and_does_not_write_unit_or_receipt() {
        // Parsing keeps `boot` so refuse can be tested; create must never register a unit.
        assert_eq!(
            choose(Some(AgentStartupChoice::Boot)).unwrap(),
            AgentStartupChoice::Boot
        );
        assert_eq!(
            preflight(AgentStartupChoice::Boot).unwrap_err(),
            "local_agent_boot_startup_retired_use_vesta_agent_host"
        );
        let temp = tempfile::tempdir().unwrap();
        let id = "srv_0123456789abcdef0123456789abcdef";
        let directory = temp.path().join(id);
        fs::create_dir(&directory).unwrap();
        assert!(load(&directory).unwrap().is_none());
        assert!(!directory.join(RECEIPT).exists());
        assert!(!temp.path().join("units").exists());
        assert!(disable_quiescent(&directory).is_ok());
        assert!(!directory.join(RECEIPT).exists());
        assert!(!temp.path().join("units").exists());
    }
    #[test]
    fn receipts_cannot_redirect_startup_actions_to_another_server() {
        let temp = tempfile::tempdir().unwrap();
        let id = "srv_0123456789abcdef0123456789abcdef";
        let directory = temp.path().join(id);
        fs::create_dir(&directory).unwrap();
        assert!(load(&directory).unwrap().is_none());
        assert!(disable_quiescent(&directory).is_ok());
        let mut receipt = Registration {
            server_id: id.into(),
            server_dir: fs::canonicalize(&directory).unwrap(),
            executable: std::env::current_exe().unwrap(),
            unit_directory: temp.path().join("units"),
            principal: "test".into(),
        };
        let path = directory.join(RECEIPT);
        fs::write(&path, serde_json::to_vec(&receipt).unwrap()).unwrap();
        assert!(load(&directory).unwrap().is_some());
        receipt.server_dir = temp.path().join("foreign");
        fs::write(&path, serde_json::to_vec(&receipt).unwrap()).unwrap();
        assert_eq!(
            load(&directory).unwrap_err(),
            "local_agent_startup_receipt_identity_changed"
        );
        assert!(disable_quiescent(&directory).is_err());
        assert!(!temp.path().join("units").exists());
    }
    #[test]
    fn status_and_manual_work_without_registration_and_boot_stays_refused() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let id = "srv_0123456789abcdef0123456789abcdef";
        let directory = root.join("instances").join(id);
        fs::create_dir_all(root.join("names")).unwrap();
        fs::create_dir_all(&directory).unwrap();
        fs::write(
            root.join("names").join("owned.json"),
            serde_json::json!({"schema": 1, "instance": id}).to_string(),
        )
        .unwrap();
        // Proven stop so manual unregister can take the operator lease.
        crate::sessions::Sessions::begin([directory.clone()], false)
            .unwrap()
            .stopped()
            .unwrap();
        assert!(command(root, "owned", None).is_ok());
        assert!(command(root, "owned", Some(AgentStartupChoice::Manual)).is_ok());
        assert_eq!(
            command(root, "owned", Some(AgentStartupChoice::Boot)).unwrap_err(),
            "local_agent_boot_startup_retired_use_vesta_agent_host"
        );
        assert!(!directory.join(RECEIPT).exists());
    }
}
