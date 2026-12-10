//! Create job helpers shared by `/v1/host/operations` (`server-create-v1`):
//! the service handle, the background runner and the job's wire form. Long
//! work (resolving, downloads, install) runs on a host background thread and
//! is polled through the durable job.
use super::*;
use vesta_control::machine::{
    creates::{self, CreateInstaller},
    imports::jobs::{self, ImportJobs},
};

/// Everything a running create job needs, cloned into its background thread.
#[derive(Clone)]
pub(super) struct Service {
    pub(super) jobs: ImportJobs,
    pub(super) installer: Arc<dyn CreateInstaller>,
    pub(super) catalogue: Arc<dyn creates::Catalogue>,
}

pub(super) fn service(router: &HostRouter) -> Option<Service> {
    Some(Service {
        jobs: router.imports()?.clone(),
        installer: router.creator.clone()?,
        catalogue: router.catalogue.clone()?,
    })
}
pub(super) fn spawn_apply(service: &Service, binding: &OwnerBinding, id: &str) {
    let (worker, owner, id) = (service.clone(), binding.clone(), id.to_owned());
    // A second runner for the same job is refused by `run_create_apply` itself.
    background(move || {
        let _ = worker
            .jobs
            .run_create_apply(&owner, &id, worker.installer.as_ref());
    });
}
pub(super) fn background(work: impl FnOnce() + Send + 'static) {
    // If no thread can be started the job stays pollable; a host restart
    // marks it `interrupted` and the owner resumes it.
    let _ = std::thread::Builder::new()
        .name("vesta-create-job".into())
        .spawn(work);
}
/// Wire form: RFC 3339 `review.expiresAt`, everything else as the job type.
pub(super) fn job_json(job: &jobs::CreateJob) -> serde_json::Value {
    let mut value = serde_json::to_value(job).expect("wire");
    if let Some(ms) = value
        .pointer("/review/expiresAt")
        .and_then(serde_json::Value::as_i64)
    {
        value["review"]["expiresAt"] = json!(
            chrono::DateTime::from_timestamp_millis(ms)
                .map(|d| d.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        );
    }
    value
}
