//! Import job helpers shared by `/v1/host/operations` (`server-create-v1`):
//! the background runner and the job's wire form.
use super::*;
use vesta_control::machine::imports::jobs;
pub(super) fn spawn_apply(jobs: &ImportJobs, binding: &OwnerBinding, id: &str) {
    let (worker, owner, id) = (jobs.clone(), binding.clone(), id.to_owned());
    // A second runner for the same job is refused by `run_apply` itself.
    background(move || {
        let _ = worker.run_apply(&owner, &id);
    });
}
pub(super) fn background(work: impl FnOnce() + Send + 'static) {
    // If no thread can be started the job stays pollable; a host restart
    // marks it `interrupted` and the owner resumes it.
    let _ = std::thread::Builder::new()
        .name("vesta-import-job".into())
        .spawn(work);
}
/// Wire form: RFC 3339 `review.expiresAt`, everything else as the job type.
pub(super) fn job_json(job: &jobs::ImportJob) -> serde_json::Value {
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
