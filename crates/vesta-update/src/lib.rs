//! Signed release trust and side-by-side staging. Never activates executables.
pub mod activation;
pub mod host_updater;
mod metadata;
pub mod release;
pub mod releases;
pub mod rollout;
mod startup;
mod store;
mod verification;
pub use host_updater::{
    CutoverRequest, HostUpdateImpact, LiveSupervisorEntry, PendingSupervisorUpdate,
    ReattachedSupervisor, TrialReceipt, UpdateOutcome, UpdaterRuntime, UpdaterState,
    confirm_activation, confirm_recovery, ensure_no_pending_cutover, evaluate_host_impact,
    execute_cutover, load_updater_state, provision_updater_state, restore_recovery_pointer,
    save_updater_state, trial_authorized, trust_installed_bundle,
};
pub use metadata::{ActivationCompatibility, Metadata, Trust};
pub use releases::{ReleaseLayout, ReleasePointer};
pub use startup::{CheckOutcome, StartupCheck, StartupPolicy};
pub use store::{StageStatus, UpdateSource, UpdateStore};
pub use verification::{CandidateObservation, VerifiedPayload};
#[cfg(test)]
mod tests;

pub fn target() -> Result<&'static str, String> {
    if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        Ok("windows-x86_64")
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Ok("linux-x86_64")
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        Ok("linux-aarch64")
    } else {
        Err("unsupported platform".into())
    }
}
