//! `/v1/host/uploads`: uploads before a server exists (`server-create-v1`).
//!
//! The shared upload shape (`POST` reserves, `PUT` with `Content-Range`
//! stages a chunk, `GET` resumes, `DELETE` discards) over the one consumer
//! that exists today: a server pack archive for `POST /v1/servers` with
//! `source: "upload"` (`purpose: "serverCreate"`). Chunks stream straight into
//! the same Host-private file, 2 GiB cap and disk headroom checks as the old
//! single-request `POST /v1/host/creates/uploads`; a finished upload is the
//! same durable, owner-bound, 24-hour record.
use super::*;
use std::collections::HashMap;
use vesta_control::machine::imports::jobs::{CreateUpload, UPLOAD_MAX_BYTES};

/// Chunk size offered to clients. Chunks stream to disk, so this only sets
/// how much a client resends after a dropped connection.
pub(super) const CHUNK_BYTES: u64 = 16 * 1024 * 1024;
/// An unfinished upload is forgotten (and its partial file removed) this long
/// after it was reserved; chunks do not extend it.
const PENDING_TTL: Duration = Duration::from_secs(6 * 60 * 60);
/// Unfinished uploads one device may hold.
const PER_DEVICE: usize = 4;

/// One unfinished upload. Who holds it is fixed; the staging file is behind
/// its own lock, held while a chunk streams in.
pub(super) struct Pending {
    account: Uuid,
    device: Uuid,
    size: u64,
    sha256: Option<String>,
    reserved: std::time::Instant,
    expires_at_ms: i64,
    upload: Mutex<Option<CreateUpload>>,
}

/// Unfinished uploads by id. Finished ones live in the job store.
#[derive(Default)]
pub(super) struct Uploads(Mutex<HashMap<String, Arc<Pending>>>);
impl Uploads {
    fn prune(map: &mut HashMap<String, Arc<Pending>>) {
        // Dropping an expired upload removes its partial file; one still
        // streaming a chunk is kept until that chunk ends.
        map.retain(|_, p| p.reserved.elapsed() < PENDING_TTL || p.upload.try_lock().is_err());
    }
    fn get(&self, id: &str, device: &Device) -> Option<Arc<Pending>> {
        let mut map = self.0.lock().ok()?;
        Self::prune(&mut map);
        map.get(id)
            .filter(|p| p.account == device.account_id && p.device == device.device_id)
            .cloned()
    }
    fn remove(&self, id: &str) {
        if let Ok(mut map) = self.0.lock() {
            map.remove(id);
        }
    }
}

fn binding(router: &HostRouter, device: &Device) -> Result<OwnerBinding, Reply> {
    let snapshot = router
        .identity
        .state
        .snapshot()
        .map_err(|_| problem::reply(StatusCode::SERVICE_UNAVAILABLE, "host_unavailable"))?;
    Ok(OwnerBinding {
        host_id: snapshot.host_id.to_string(),
        account_id: device.account_id.to_string(),
        device_id: device.device_id.to_string(),
    })
}

fn view(
    id: &str,
    size: u64,
    received: u64,
    sha256: Option<&str>,
    expires_at_ms: i64,
) -> serde_json::Value {
    json!({
        "uploadId": id,
        "purpose": "serverCreate",
        "size": size,
        "received": received,
        "complete": received == size,
        "sha256": sha256,
        "chunkSize": CHUNK_BYTES,
        "expiresAt": expires_at_ms,
    })
}

fn native(status: StatusCode, value: serde_json::Value) -> Reply {
    let mut reply = routes::json(value);
    *reply.status_mut() = status;
    reply
}

fn job_problem(e: JobError) -> Reply {
    let status = match e.code() {
        "request_too_large" => StatusCode::PAYLOAD_TOO_LARGE,
        "invalid_request" => StatusCode::BAD_REQUEST,
        "forbidden" => StatusCode::FORBIDDEN,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    };
    problem::reply(status, e.code())
}

/// `POST /v1/host/uploads`, `GET` and `DELETE /v1/host/uploads/{id}`.
pub(super) fn dispatch(
    router: &HostRouter,
    device: &Device,
    method: &Method,
    path: &str,
    query: Option<&str>,
    bytes: &[u8],
) -> Reply {
    let invalid = || problem::reply(StatusCode::BAD_REQUEST, "invalid_request");
    if query.is_some() {
        return invalid();
    }
    let Some(jobs) = router.imports().filter(|_| router.creator.is_some()) else {
        return problem::reply(StatusCode::SERVICE_UNAVAILABLE, "creates_unavailable");
    };
    let binding = match binding(router, device) {
        Ok(b) => b,
        Err(reply) => return reply,
    };
    let id = path.strip_prefix("/v1/host/uploads/");
    match (method.as_str(), id) {
        ("POST", None) => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields, rename_all = "camelCase")]
            struct Begin {
                purpose: String,
                size: u64,
                #[serde(default)]
                sha256: Option<String>,
            }
            let Ok(begin) = serde_json::from_slice::<Begin>(bytes) else {
                return invalid();
            };
            if begin.purpose != "serverCreate" {
                return problem::reply(StatusCode::BAD_REQUEST, "upload_purpose_unsupported");
            }
            if begin.size == 0 {
                return invalid();
            }
            if begin.size > UPLOAD_MAX_BYTES {
                return problem::reply(StatusCode::PAYLOAD_TOO_LARGE, "request_too_large");
            }
            let sha256 = match begin.sha256 {
                Some(sha)
                    if sha.len() == 64
                        && sha
                            .bytes()
                            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) =>
                {
                    Some(sha)
                }
                Some(_) => return invalid(),
                None => None,
            };
            let Ok(mut map) = router.host_uploads.0.lock() else {
                return problem::reply(StatusCode::SERVICE_UNAVAILABLE, "unavailable");
            };
            Uploads::prune(&mut map);
            if map
                .values()
                .filter(|p| p.device == device.device_id)
                .count()
                >= PER_DEVICE
            {
                return problem::reply(StatusCode::SERVICE_UNAVAILABLE, "create_jobs_saturated");
            }
            let upload = match jobs.begin_create_upload(&binding, "modpack") {
                Ok(upload) => upload,
                Err(e) if e.code() == "create_jobs_saturated" => {
                    let reply = problem::reply(StatusCode::SERVICE_UNAVAILABLE, e.code());
                    return match jobs.create_upload_retry_after().ok().flatten() {
                        Some(wait) => with_retry_after(reply, wait),
                        None => reply,
                    };
                }
                Err(e) => return job_problem(e),
            };
            let id = upload.upload_id().to_owned();
            let expires_at_ms = router.identity.state.now_ms() + PENDING_TTL.as_millis() as i64;
            map.insert(
                id.clone(),
                Arc::new(Pending {
                    account: device.account_id,
                    device: device.device_id,
                    size: begin.size,
                    sha256,
                    reserved: std::time::Instant::now(),
                    expires_at_ms,
                    upload: Mutex::new(Some(upload)),
                }),
            );
            let mut reply = native(
                StatusCode::CREATED,
                view(&id, begin.size, 0, None, expires_at_ms),
            );
            if let Ok(location) = format!("/v1/host/uploads/{id}").parse() {
                reply.headers_mut().insert(http::header::LOCATION, location);
            }
            reply
        }
        ("GET", Some(id)) if bytes.is_empty() => {
            if let Some(p) = router.host_uploads.get(id, device) {
                return match p.upload.try_lock().as_deref() {
                    Ok(Some(upload)) => native(
                        StatusCode::OK,
                        view(id, p.size, upload.received(), None, p.expires_at_ms),
                    ),
                    Ok(None) => finished(jobs, &binding, id),
                    // A chunk is being staged; its reply carries the progress.
                    Err(_) => problem::reply(StatusCode::CONFLICT, "upload_offset_conflict"),
                };
            }
            finished(jobs, &binding, id)
        }
        ("DELETE", Some(id)) if bytes.is_empty() => {
            let pending = router.host_uploads.get(id, device);
            if let Some(p) = &pending {
                // A chunk still streaming keeps the file until that chunk ends.
                if let Ok(mut upload) = p.upload.try_lock() {
                    // Dropping the unfinished upload removes its partial file.
                    upload.take();
                }
                router.host_uploads.remove(id);
            }
            match jobs.discard_create_upload(&binding, id) {
                Ok(true) => no_content(),
                Ok(false) if pending.is_some() => no_content(),
                Ok(false) => problem::reply(StatusCode::NOT_FOUND, "upload_not_found"),
                Err(e) => job_problem(e),
            }
        }
        _ => invalid(),
    }
}

/// A finished upload from the job store, or `404 upload_not_found`.
fn finished(jobs: &ImportJobs, binding: &OwnerBinding, id: &str) -> Reply {
    match jobs.create_upload_status(binding, id) {
        Ok(Some((size, sha, expires))) => native(
            StatusCode::OK,
            view(id, size, size, Some(&sha), expires as i64),
        ),
        Ok(None) => problem::reply(StatusCode::NOT_FOUND, "upload_not_found"),
        Err(e) => job_problem(e),
    }
}

impl Application {
    /// `PUT /v1/host/uploads/{id}`: one chunk, streamed into the private file.
    pub(super) async fn host_upload_chunk(
        self: &Arc<Self>,
        route: &'static Route,
        request: Request<Incoming>,
    ) -> Reply {
        let headers = request.headers();
        if headers.get_all("authorization").iter().count() > 1 {
            return problem::reply(StatusCode::UNAUTHORIZED, "invalid_session");
        }
        let Some(token) = routes::bearer(headers) else {
            return problem::reply(StatusCode::UNAUTHORIZED, "invalid_session");
        };
        let token = zeroize::Zeroizing::new(token.to_owned());
        let range = headers
            .get("content-range")
            .and_then(|v| v.to_str().ok())
            .and_then(crate::manage::files_v1::content_range);
        let declared = hyper::body::Body::size_hint(request.body()).lower();
        let id = request
            .uri()
            .path()
            .strip_prefix("/v1/host/uploads/")
            .unwrap_or_default()
            .to_owned();
        let query = request.uri().query().is_some();
        let (send, receive) = tokio::sync::mpsc::channel(2);
        let app = self.clone();
        let job = self.upload_jobs.run(move || {
            app.host_upload_chunk_sync(
                route,
                &token,
                Chunk {
                    id: &id,
                    query,
                    range,
                    declared,
                },
                receive,
            )
        });
        tokio::pin!(job);
        let feed = async move {
            let mut body = request.into_body();
            while let Some(frame) = body.frame().await {
                let Ok(frame) = frame else {
                    return;
                };
                if let Ok(data) = frame.into_data()
                    && send.send(Some(data)).await.is_err()
                {
                    return;
                }
            }
            let _ = send.send(None).await;
        };
        let result = tokio::select! {
            reply = &mut job => reply,
            () = feed => job.await,
        };
        result.unwrap_or_else(|_| problem::reply(StatusCode::SERVICE_UNAVAILABLE, "transport_busy"))
    }

    fn host_upload_chunk_sync(
        &self,
        route: &Route,
        token: &str,
        chunk: Chunk<'_>,
        mut chunks: tokio::sync::mpsc::Receiver<Option<Bytes>>,
    ) -> Reply {
        let Chunk {
            id,
            query,
            range,
            declared,
        } = chunk;
        let router = &self.router;
        let identity = &router.identity;
        let Ok(device) = identity.authenticate(token) else {
            return problem::reply(StatusCode::UNAUTHORIZED, "invalid_session");
        };
        if let Err(reply) = self.check_device_rate(device.device_id) {
            return reply;
        }
        let owner = identity.state.host_role(device.account_id).ok().flatten();
        if !scope_allows(route.scope, owner, &Default::default()) {
            return problem::reply(StatusCode::FORBIDDEN, "forbidden");
        }
        if query {
            return problem::reply(StatusCode::BAD_REQUEST, "invalid_request");
        }
        let Some((start, end, total)) = range else {
            return problem::reply(StatusCode::BAD_REQUEST, "content_range_invalid");
        };
        if end - start + 1 > CHUNK_BYTES || declared > CHUNK_BYTES {
            return problem::reply(StatusCode::PAYLOAD_TOO_LARGE, "request_too_large");
        }
        let Some(jobs) = router.imports() else {
            return problem::reply(StatusCode::SERVICE_UNAVAILABLE, "creates_unavailable");
        };
        let binding = match binding(router, &device) {
            Ok(b) => b,
            Err(reply) => return reply,
        };
        let Some(p) = router.host_uploads.get(id, &device) else {
            // A chunk resent after the upload finished changes nothing.
            return match jobs.create_upload_status(&binding, id) {
                Ok(Some((size, _, _))) if size != total => {
                    problem::reply(StatusCode::BAD_REQUEST, "content_range_invalid")
                }
                _ => finished(jobs, &binding, id),
            };
        };
        if p.size != total {
            return problem::reply(StatusCode::BAD_REQUEST, "content_range_invalid");
        }
        // One chunk at a time per upload.
        let Ok(mut slot) = p.upload.try_lock() else {
            return problem::reply(StatusCode::CONFLICT, "upload_offset_conflict");
        };
        let Some(upload) = slot.as_mut() else {
            drop(slot);
            return finished(jobs, &binding, id);
        };
        if start > upload.received() {
            return problem::reply(StatusCode::CONFLICT, "upload_offset_conflict");
        }
        // Stream: bytes already staged must match; the rest is appended.
        let mut offset = start;
        loop {
            let data = match chunks.blocking_recv() {
                Some(Some(data)) => data,
                Some(None) => break,
                None => return problem::reply(StatusCode::BAD_REQUEST, "invalid_request"),
            };
            if offset + data.len() as u64 > end + 1 {
                return problem::reply(StatusCode::BAD_REQUEST, "content_range_invalid");
            }
            let staged = upload
                .received()
                .saturating_sub(offset)
                .min(data.len() as u64) as usize;
            match upload.staged_matches(offset, &data[..staged]) {
                Ok(true) => {}
                Ok(false) => {
                    return problem::reply(StatusCode::CONFLICT, "upload_offset_conflict");
                }
                Err(e) => return job_problem(e),
            }
            if let Err(e) = upload.write(&data[staged..]) {
                return match e.code() {
                    "request_too_large" => {
                        problem::reply(StatusCode::PAYLOAD_TOO_LARGE, "request_too_large")
                    }
                    "insufficient_space" => {
                        problem::reply(StatusCode::SERVICE_UNAVAILABLE, "insufficient_space")
                    }
                    _ => problem::reply(StatusCode::SERVICE_UNAVAILABLE, "unavailable"),
                };
            }
            offset += data.len() as u64;
        }
        // What arrived stays staged; the client resumes from `received`.
        if offset != end + 1 {
            return problem::reply(StatusCode::BAD_REQUEST, "content_range_invalid");
        }
        if upload.received() < p.size {
            return native(
                StatusCode::OK,
                view(id, p.size, upload.received(), None, p.expires_at_ms),
            );
        }
        // Complete: check the declared digest, then publish the upload.
        let digest = upload.sha256();
        let upload = slot.take().expect("checked above");
        drop(slot);
        router.host_uploads.remove(id);
        if p.sha256.as_ref().is_some_and(|sha| *sha != digest) {
            // Dropped unpublished: the partial file goes.
            drop(upload);
            return problem::reply(StatusCode::CONFLICT, "upload_incomplete");
        }
        match upload.finish() {
            Ok(accepted) => native(
                StatusCode::OK,
                view(
                    &accepted.upload_id,
                    total,
                    total,
                    Some(&digest),
                    accepted.expires_at as i64,
                ),
            ),
            Err(e) => job_problem(e),
        }
    }
}

/// What a chunk request said, read before its body streams.
struct Chunk<'a> {
    id: &'a str,
    query: bool,
    range: Option<(u64, u64, u64)>,
    declared: u64,
}
