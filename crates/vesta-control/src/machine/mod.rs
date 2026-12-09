//! Host-owned persistence and authority. These are trusted in-process APIs:
//! account ids and local-recovery actors must come from authenticated adapters,
//! never directly from request bodies. Workers cannot mint these authorities.
pub mod access;
pub mod cleanup;
mod default_access;
pub mod owners;
pub mod presets;
pub mod registry;
pub mod removed;
pub mod roles;
pub mod state;
pub mod storage;

pub mod accounts;
pub mod claim;
pub mod creates;
pub mod destructive_calls;
pub mod host_audit;
pub mod imports;
pub mod invites;
pub mod link;
pub mod recovery;
pub mod resources;
pub mod server_settings;
pub mod sessions;
pub mod settings;
pub mod signin;
pub mod startup;
pub mod update_barrier;

pub use state::{HostSnapshot, HostState};
pub use update_barrier::{
    ActiveWorkSummary, BarrierRejected, UpdateBarrier, UpdatePhase, WorkGuard, WorkKind,
};

#[cfg(test)]
mod enrollment_tests;
#[cfg(test)]
mod requirement_tests;
#[cfg(test)]
mod signin_tests;
#[cfg(test)]
mod tests;
