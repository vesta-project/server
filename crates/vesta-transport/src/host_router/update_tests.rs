use super::*;
use crate::host_router::updates::{CandidateRelease, HostUpdateBackend};
use ring::signature::{Ed25519KeyPair, KeyPair};
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use rustls_pki_types::{ServerName, pem::PemObject};
use serde_json::Value;
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpStream,
    path::{Path, PathBuf},
    sync::Mutex,
};
use vesta_control::machine::{
    HostState, UpdateBarrier, WorkKind, recovery::LocalPrivilege, settings::HostUpdateChannel,
};
use vesta_host_client::{Client, Finished, Purpose, SetupCode, Started, encode};
use vesta_update::{CutoverRequest, UpdateOutcome};

struct MockUpdateBackend {
    data_root: PathBuf,
    staged_dir: PathBuf,
    candidate: Mutex<Option<CandidateRelease>>,
    cutovers: Mutex<Vec<CutoverRequest>>,
    outcome_state: &'static str,
    persisted_outcome: Mutex<Option<UpdateOutcome>>,
}

impl HostUpdateBackend for MockUpdateBackend {
    fn check_latest(&self, channel: HostUpdateChannel) -> Result<Option<CandidateRelease>, String> {
        Ok(self.candidate.lock().unwrap().clone().map(|mut c| {
            c.channel = channel;
            c
        }))
    }

    fn stage_release(
        &self,
        _candidate: &CandidateRelease,
        on_progress: &(dyn Fn(u64, Option<u64>) + Send + Sync),
    ) -> Result<PathBuf, String> {
        std::fs::create_dir_all(&self.staged_dir).unwrap();
        on_progress(50, Some(100));
        on_progress(100, Some(100));
        Ok(self.staged_dir.clone())
    }

    fn trigger_cutover(&self, req: CutoverRequest) -> Result<UpdateOutcome, String> {
        let target = req.target_version.clone();
        self.cutovers.lock().unwrap().push(req);
        Ok(UpdateOutcome {
            state: self.outcome_state.into(),
            active_version: if self.outcome_state == "completed" {
                target.clone()
            } else {
                vesta_supervisor::RELEASE_VERSION.into()
            },
            previous_version: Some(vesta_supervisor::RELEASE_VERSION.into()),
            failed_version: (self.outcome_state == "rolled_back").then_some(target),
            reason: (self.outcome_state == "rolled_back")
                .then(|| "candidate_exited_early:1".into()),
            updated_at_ms: 1_700_000_000_000,
        })
    }

    fn release_key(&self) -> String {
        "a".repeat(64)
    }

    fn last_outcome(&self) -> Option<UpdateOutcome> {
        self.persisted_outcome.lock().unwrap().clone()
    }

    fn data_root(&self) -> PathBuf {
        self.data_root.clone()
    }

    fn host_db_path(&self) -> PathBuf {
        self.data_root.join("host.db")
    }
}

struct Wire(BufReader<StreamOwned<ClientConnection, TcpStream>>);

impl Wire {
    fn connect(address: SocketAddr) -> Self {
        let mut roots = RootCertStore::empty();
        roots
            .add(
                rustls_pki_types::CertificateDer::from_pem_slice(include_bytes!(
                    "../../tests/fixtures/test-only-ca.pem"
                ))
                .unwrap(),
            )
            .unwrap();
        let mut config =
            ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_protocol_versions(&[&rustls::version::TLS13])
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth();
        config.resumption = rustls::client::Resumption::disabled();
        let socket = TcpStream::connect(address).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut stream = StreamOwned::new(
            ClientConnection::new(Arc::new(config), ServerName::try_from("localhost").unwrap())
                .unwrap(),
            socket,
        );
        while stream.conn.is_handshaking() {
            stream.conn.complete_io(&mut stream.sock).unwrap();
        }
        Self(BufReader::new(stream))
    }

    fn request(
        &mut self,
        method: &str,
        path: &str,
        body: Value,
        authorization: Option<&str>,
    ) -> (u16, Value, Option<u64>) {
        let bytes = if body.is_null() {
            Vec::new()
        } else {
            serde_json::to_vec(&body).unwrap()
        };
        let auth = authorization
            .map(|t| format!("Authorization: {t}\r\n"))
            .unwrap_or_default();
        write!(
            self.0.get_mut(),
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{auth}\r\n",
            bytes.len()
        )
        .unwrap();
        self.0.get_mut().write_all(&bytes).unwrap();
        self.0.get_mut().flush().unwrap();
        let mut line = String::new();
        self.0.read_line(&mut line).unwrap();
        let status = line.split_whitespace().nth(1).unwrap().parse().unwrap();
        let mut len = 0usize;
        let mut retry_after = None;
        loop {
            line.clear();
            self.0.read_line(&mut line).unwrap();
            if line == "\r\n" {
                break;
            }
            if let Some((k, v)) = line.split_once(':') {
                if k.eq_ignore_ascii_case("content-length") {
                    len = v.trim().parse().unwrap();
                }
                if k.eq_ignore_ascii_case("retry-after") {
                    retry_after = v.trim().parse().ok();
                }
            }
        }
        let mut body = vec![0; len];
        self.0.read_exact(&mut body).unwrap();
        (
            status,
            serde_json::from_slice(&body).unwrap_or(Value::Null),
            retry_after,
        )
    }

    fn open_sse(&mut self, path: &str, bearer: &str) -> u16 {
        write!(
            self.0.get_mut(),
            "GET {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: {bearer}\r\n\r\n"
        )
        .unwrap();
        self.0.get_mut().flush().unwrap();
        let mut line = String::new();
        self.0.read_line(&mut line).unwrap();
        let status = line.split_whitespace().nth(1).unwrap().parse().unwrap();
        loop {
            line.clear();
            self.0.read_line(&mut line).unwrap();
            if line == "\r\n" {
                break;
            }
        }
        status
    }

    fn read_sse_event(&mut self) -> (String, Value) {
        let mut event = String::new();
        let mut data = String::new();
        let mut line = String::new();
        loop {
            line.clear();
            self.0.read_line(&mut line).unwrap();
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                if !event.is_empty() && !data.is_empty() {
                    return (event, serde_json::from_str(&data).unwrap_or(Value::Null));
                }
                continue;
            }
            if let Some(ev) = trimmed.strip_prefix("event:") {
                event = ev.trim().to_owned();
            } else if let Some(d) = trimmed.strip_prefix("data:") {
                data = d.trim().to_owned();
            }
        }
    }
}

fn signed(key: &Ed25519KeyPair, domain: &str, value: Value) -> String {
    encode(
        key.sign(&vesta_host_client::requests::signing_bytes(domain, &value))
            .as_ref(),
    )
}

fn test_listener(base: &Path) -> TlsListener {
    let cert = base.join("cert.pem");
    let key = base.join("key.pem");
    std::fs::write(
        &cert,
        include_bytes!("../../tests/fixtures/test-only-server.pem"),
    )
    .unwrap();
    std::fs::write(
        &key,
        include_bytes!("../../tests/fixtures/test-only-server-key.pem"),
    )
    .unwrap();
    TlsListener::host("127.0.0.1".parse().unwrap(), 25500, cert, key)
        .unwrap()
        .on_ephemeral_port()
}

fn claim_owner_bearer(transport: &Transport, identity: &HostIdentity, account: Uuid) -> String {
    let host = identity.state.snapshot().unwrap().host_id;
    let key = Ed25519KeyPair::from_seed_unchecked(&[73; 32]).unwrap();
    let public: [u8; 32] = key.public_key().as_ref().try_into().unwrap();
    identity.test_account(account, "UpdateOwner");
    let issued = identity
        .setup_code(LocalPrivilege::from_privileged_local_channel())
        .unwrap();
    let code = issued["code"].as_str().unwrap();

    let mut wire = Wire::connect(transport.local_addr());
    let (client, start) = Client::start(
        &SetupCode::parse(code).unwrap(),
        Purpose::Claim,
        None,
        host.to_string(),
        public,
    );
    let (status, started, _) = wire.request(
        "POST",
        "/v1/host/pake/start",
        serde_json::to_value(&start).unwrap(),
        None,
    );
    assert_eq!(status, 200, "{started}");
    let started: Started = serde_json::from_value(started).unwrap();
    let exporter = wire
        .0
        .get_mut()
        .conn
        .export_keying_material([0; 32], vesta_host_client::EXPORTER_LABEL, Some(b""))
        .unwrap();
    let (confirmation, finish) = client
        .finish(&started, &transport.tls_fingerprint().unwrap(), &exporter)
        .unwrap();
    let (status, finished, _) = wire.request(
        "POST",
        "/v1/host/pake/finish",
        serde_json::to_value(finish).unwrap(),
        None,
    );
    assert_eq!(status, 200, "{finished}");
    let token = confirmation
        .verify(serde_json::from_value::<Finished>(finished).unwrap())
        .unwrap();
    let pake = format!("Pake {token}");
    let device_key = encode(&public);
    let (status, challenge, _) = wire.request(
        "POST",
        "/v1/host/accounts/challenge",
        json!({"accountId":account,"name":"UpdateOwner","deviceKey":device_key,"purpose":"claim","binding":started.exchange_id}),
        Some(&pake),
    );
    assert_eq!(status, 200, "{challenge}");
    let signature = signed(
        &key,
        "vesta.host.account.v1",
        json!({"hostId":host,"deviceKey":device_key,"challengeId":challenge["challengeId"],"serverHash":challenge["serverHash"],"purpose":"claim","binding":started.exchange_id}),
    );
    let (status, proof, _) = wire.request(
        "POST",
        "/v1/host/accounts/complete",
        json!({"challengeId":challenge["challengeId"],"signature":signature}),
        Some(&pake),
    );
    assert_eq!(status, 200, "{proof}");
    let signature = signed(
        &key,
        "vesta.host.claim.v1",
        json!({"hostId":host,"exchangeId":started.exchange_id,"accountProofId":proof["accountProofId"],"deviceKey":device_key,"deviceName":"Laptop"}),
    );
    let (status, claimed, _) = wire.request(
        "POST",
        "/v1/host/claim",
        json!({"exchangeId":started.exchange_id,"accountProofId":proof["accountProofId"],"deviceName":"Laptop","signature":signature}),
        Some(&pake),
    );
    assert_eq!(status, 200, "{claimed}");
    let device: Uuid = serde_json::from_value(claimed["deviceId"].clone()).unwrap();

    // Open a normal device session.
    let (status, ch, _) = wire.request(
        "POST",
        "/v1/host/sessions/challenge",
        json!({"deviceId": device}),
        None,
    );
    assert_eq!(status, 200, "{ch}");
    let sig = signed(
        &key,
        "vesta.host.session.v1",
        json!({"hostId":host,"deviceId":device,"challengeId":ch["challengeId"],"nonce":ch["nonce"],"expiresAt":ch["expiresAt"]}),
    );
    let (status, sess, _) = wire.request(
        "POST",
        "/v1/host/sessions",
        json!({"deviceId":device,"challengeId":ch["challengeId"],"signature":sig}),
        None,
    );
    assert_eq!(status, 200, "{sess}");
    format!("Bearer {}", sess["session"].as_str().unwrap())
}

#[test]
fn host_update_status_reads_receipt_written_after_agent_start() {
    let base = tempfile::tempdir().unwrap();
    let state = HostState::open(
        base.path().join("host-state"),
        Arc::new(vesta_state::SystemClock),
    )
    .unwrap();
    let backend = Arc::new(MockUpdateBackend {
        data_root: base.path().to_owned(),
        staged_dir: base.path().join("staged"),
        candidate: Mutex::new(None),
        cutovers: Mutex::default(),
        outcome_state: "completed",
        persisted_outcome: Mutex::new(Some(UpdateOutcome {
            state: "rolled_back".into(),
            active_version: "0.1.0".into(),
            previous_version: None,
            failed_version: Some("0.2.0".into()),
            reason: Some("candidate_exited".into()),
            updated_at_ms: 1,
        })),
    });
    let controller =
        updates::HostUpdateController::new(UpdateBarrier::new(), Some(backend.clone()));

    let mut receipt = backend.last_outcome().unwrap();
    receipt.state = "completed".into();
    receipt.active_version = "0.2.0".into();
    receipt.failed_version = None;
    receipt.reason = None;
    receipt.updated_at_ms = 2;
    *backend.persisted_outcome.lock().unwrap() = Some(receipt.clone());

    assert_eq!(controller.status(&state, &[]).last_outcome, Some(receipt));
}

#[test]
fn host_update_policy_apply_drain_cancel_and_sse_restarting_flow() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path();
    let state =
        HostState::open(base.join("host-state"), Arc::new(vesta_state::SystemClock)).unwrap();
    let identity = Arc::new(HostIdentity::new(state.clone()).unwrap());
    let folders = Arc::new(FolderBrowser::new(Vec::new(), Vec::new()).unwrap());
    let backend = Arc::new(MockUpdateBackend {
        data_root: base.to_path_buf(),
        staged_dir: base.join("updates/staging/0.9.9"),
        candidate: Mutex::new(Some(CandidateRelease {
            version: "0.9.9".into(),
            channel: HostUpdateChannel::Stable,
            sequence: 42,
            manifest_sha256: "b".repeat(64),
            supervisor_ipc: vesta_supervisor::wire::VERSION,
            release_notes: Some("Fast live Agent hot-swap".into()),
            staged_dir: None,
        })),
        cutovers: Mutex::new(Vec::new()),
        outcome_state: "completed",
        persisted_outcome: Mutex::default(),
    });

    let router = HostRouter::new(identity.clone(), "Test Host".into(), folders)
        .with_update_backend(backend.clone());
    let barrier = router.update_barrier().clone();
    let transport = Transport::start_host(router, &test_listener(base)).unwrap();
    let addr = transport.local_addr();
    let owner_auth = claim_owner_bearer(&transport, &identity, Uuid::new_v4());

    let mut wire = Wire::connect(addr);

    // 1. GET /v1/host advertises "host-updates" and owner holds "host.updates.manage".
    let (s, host_info, _) = wire.request("GET", "/v1/host", Value::Null, Some(&owner_auth));
    assert_eq!(s, 200);
    assert!(
        host_info["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "host-updates")
    );
    assert!(
        host_info["hostCapabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "host.updates.manage")
    );

    // 2. PATCH /v1/host/update/policy persists policy & rejects invalid hours.
    let (s, _, _) = wire.request(
        "PATCH",
        "/v1/host/update/policy",
        json!({"window": {"startHour": 25, "endHour": 4, "timezone": "UTC"}}),
        Some(&owner_auth),
    );
    assert_eq!(s, 400);

    let (s, pol, _) = wire.request(
        "PATCH",
        "/v1/host/update/policy",
        json!({"channel": "nightly", "mode": "automatic", "autoStage": true}),
        Some(&owner_auth),
    );
    assert_eq!(s, 200);
    assert_eq!(pol["channel"], "nightly");
    assert_eq!(pol["mode"], "automatic");

    // 3. POST /v1/host/update/check discovers candidate with zero-downtime impact preview.
    let (s, checked, _) = wire.request(
        "POST",
        "/v1/host/update/check",
        Value::Null,
        Some(&owner_auth),
    );
    assert_eq!(s, 200);
    assert_eq!(checked["available"]["version"], "0.9.9");
    assert_eq!(checked["available"]["impact"]["zeroDowntime"], true);

    // 4. Hold an active WorkGuard (simulating an in-flight Paper software upgrade),
    //    then trigger apply -> Preparing fence raises -> fenced mutation returns 409 -> cancel drops fence!
    let inflight = barrier
        .try_enter_work(WorkKind::SoftwareInstall, None, "Paper 1.21.4 upgrade")
        .unwrap();
    let (s, _, _) = wire.request(
        "POST",
        "/v1/host/update/apply",
        Value::Null,
        Some(&owner_auth),
    );
    assert_eq!(s, 200);

    for _ in 0..40 {
        let (_, st, _) = wire.request("GET", "/v1/host/update", Value::Null, Some(&owner_auth));
        if st["phase"]["phase"] == "preparing" {
            assert_eq!(st["phase"]["blockers"][0]["label"], "Paper 1.21.4 upgrade");
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let (s, st, _) = wire.request("GET", "/v1/host/update", Value::Null, Some(&owner_auth));
    assert_eq!(s, 200);
    assert_eq!(st["phase"]["phase"], "preparing");

    // Fenced mutation returns 409 host_update_preparing, while GET stays 200!
    let (s, err, _) = wire.request(
        "POST",
        "/v1/servers",
        json!({"source":"new","name":"Fenced","minecraftVersion":"26.1","software":{"kind":"vanilla"}}),
        Some(&format!(
            "{owner_auth}\r\nIdempotency-Key: fenced-create-0000001"
        )),
    );
    assert_eq!(s, 409, "{err}");
    let code = err.pointer("/error/code").or_else(|| err.get("code"));
    assert_eq!(code, Some(&json!("host_update_preparing")), "{err}");

    // Cancel lowers the fence immediately!
    let (s, cancelled, _) = wire.request(
        "POST",
        "/v1/host/update/cancel",
        Value::Null,
        Some(&owner_auth),
    );
    assert_eq!(s, 200);
    assert_eq!(cancelled["phase"]["phase"], "idle");
    assert!(!barrier.is_fenced());

    // 5. The per-update stream is retired; updates arrive as `host.update` on
    // `/v1/events`. Release inflight work, apply again -> `host.restarting` + cutover!
    let (s, gone, _) = wire.request(
        "GET",
        "/v1/host/update/events",
        Value::Null,
        Some(&owner_auth),
    );
    assert_eq!(s, 410);
    assert_eq!(gone["code"], "legacy_endpoint_removed");
    let mut sse = Wire::connect(addr);
    assert_eq!(sse.open_sse("/v1/events", &owner_auth), 200);

    drop(inflight);
    let (s, _, _) = wire.request(
        "POST",
        "/v1/host/update/apply",
        Value::Null,
        Some(&owner_auth),
    );
    assert_eq!(s, 200);

    let mut saw_restarting = false;
    let mut saw_completed = false;
    for _ in 0..40 {
        let (ev, frame) = sse.read_sse_event();
        if ev != "host.update" {
            continue;
        }
        let payload = &frame["data"];
        if frame["event"] == "host.restarting" {
            assert_eq!(payload["toVersion"], "0.9.9");
            saw_restarting = true;
        } else if frame["event"] == "update.completed" {
            assert_eq!(payload["activeVersion"], "0.9.9");
            saw_completed = true;
            break;
        }
    }
    assert!(saw_restarting, "expected host.restarting host.update event");
    assert!(saw_completed, "expected update.completed host.update event");
    assert_eq!(backend.cutovers.lock().unwrap().len(), 1);
}

#[test]
fn host_update_cutover_returns_503_retry_after_and_enforces_host_updates_manage() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path();
    let state =
        HostState::open(base.join("host-state"), Arc::new(vesta_state::SystemClock)).unwrap();
    let identity = Arc::new(HostIdentity::new(state.clone()).unwrap());
    let folders = Arc::new(FolderBrowser::new(Vec::new(), Vec::new()).unwrap());
    let router = HostRouter::new(identity.clone(), "Test Host".into(), folders);
    let barrier = router.update_barrier().clone();
    let transport = Transport::start_host(router, &test_listener(base)).unwrap();
    let addr = transport.local_addr();
    let owner_auth = claim_owner_bearer(&transport, &identity, Uuid::new_v4());

    let mut wire = Wire::connect(addr);

    // During Cutover, non-update mutations return 503 host_updating with Retry-After: 2,
    // while GET /v1/host/update remains readable and POST /v1/host/update/cancel returns 409.
    barrier.enter_cutover("0.9.9").unwrap();
    let (s, err, retry) = wire.request(
        "PATCH",
        "/v1/host",
        json!({"name": "ShouldWait"}),
        Some(&owner_auth),
    );
    assert_eq!(s, 503);
    assert_eq!(err["error"]["code"], "host_updating");
    assert_eq!(retry, Some(2));

    let (s, st, _) = wire.request("GET", "/v1/host/update", Value::Null, Some(&owner_auth));
    assert_eq!(s, 200);
    assert_eq!(st["phase"]["phase"], "cutover");

    let (s, err, _) = wire.request(
        "POST",
        "/v1/host/update/cancel",
        Value::Null,
        Some(&owner_auth),
    );
    assert_eq!(s, 409);
    assert_eq!(err["error"]["code"], "update_cutover_in_progress");

    barrier.reset_idle();

    // Verify `host.updates.manage` appears in capability catalog as host-scoped and delegable.
    let (s, catalog, _) = wire.request(
        "GET",
        "/v1/host/roles/capabilities",
        Value::Null,
        Some(&owner_auth),
    );
    assert_eq!(s, 200);
    let entry = catalog["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "host.updates.manage")
        .expect("host.updates.manage must be in capability catalog");
    assert_eq!(entry["layer"], "host");
    assert_eq!(entry["delegable"], true);
}
