//! OS-local managed-agent startup policy. Never changes Minecraft startup or EULA.
//! Per-server boot registration (`agent serve` units) is retired; use `vesta-agent host`.
use crate::{
    cli::AgentStartupChoice,
    local_files::{self, Result},
};
use std::{
    fs,
    io::{self, IsTerminal, Write},
    path::Path,
};
use vesta_setup::server_startup::Registration;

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
}
