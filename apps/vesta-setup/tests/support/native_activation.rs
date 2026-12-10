//! Explicit native acceptance: actual locally built Vesta processes, inert game files.
//! Installer first-run is the machine Host (`vesta-agent host`): the owner claims it
//! and creates servers over `/v1/host/claim` and `POST /v1/servers`. No game starts and
//! the Minecraft EULA is never accepted; the only fixture is the claim itself, which
//! seeds the Host's own state with an owner device where a real claim would need a
//! signed-in Mojang profile (the PAKE claim exchange is exercised in `setup.rs`).
use super::host_wire::{HostWire, host_session};
use super::*;
use serde_json::{Value, json};
use std::sync::Arc;
use vesta_control::machine::HostState;
use vesta_state::SystemClock;

const ACCOUNT: &str = "11111111-2222-4333-8444-555555555555";

fn native_bundle(dir: &std::path::Path, version: &str) -> Bundle {
    let mut bundle = Bundle::new(false);
    bundle.manifest.version = version.into();
    bundle.manifest.files.clear();
    for stem in ["vesta-setup", "vesta-agent", "vesta-supervisor", "vesta"] {
        let name = if cfg!(windows) {
            format!("{stem}.exe")
        } else {
            stem.into()
        };
        let bytes = fs::read(dir.join(&name)).expect("explicit native component build required");
        fs::write(bundle.temp.path().join(&name), &bytes).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(
                bundle.temp.path().join(&name),
                fs::Permissions::from_mode(0o755),
            )
            .unwrap();
        }
        bundle.manifest.files.push(Artifact {
            name,
            sha256: hex::encode(Sha256::digest(&bytes)),
            size: bytes.len() as u64,
        });
    }
    bundle.sign();
    bundle
}
fn metadata(bundle: &Bundle, sequence: u64) {
    let now = now();
    let input = vesta_update::Metadata {
        schema: 1,
        purpose: "vesta-update-release-v1".into(),
        channel: "stable".into(),
        sequence,
        version: bundle.manifest.version.clone(),
        target: platform::target().unwrap().into(),
        manifest_sha256: bundle.source().manifest_sha256,
        issued_at_ms: now - 1000,
        expires_at_ms: now + 86400000,
        activation: Some(vesta_update::ActivationCompatibility {
            protocol: 1,
            state_schema_min: vesta_state::CURRENT_SCHEMA_VERSION,
            state_schema_max: vesta_state::CURRENT_SCHEMA_VERSION,
            supervisor_ipc: 1,
        }),
    };
    let bytes = serde_json::to_vec(&input).unwrap();
    fs::write(bundle.temp.path().join("update.json"), &bytes).unwrap();
    fs::write(
        bundle.temp.path().join("update.sig"),
        base64::engine::general_purpose::STANDARD.encode(bundle.key.sign(&bytes).as_ref()),
    )
    .unwrap();
}
fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}
fn executable(root: &std::path::Path, stem: &str) -> PathBuf {
    root.join("bin").join(if cfg!(windows) {
        format!("{stem}.exe")
    } else {
        stem.into()
    })
}

/// Conditions probe the live Host (`host::ready`) as well as files, and the Host
/// rate-limits one peer to a bounded request budget per minute; poll gently.
fn wait<F: FnMut() -> bool>(mut condition: F, label: &str) {
    let until = Instant::now() + Duration::from_secs(35);
    while !condition() {
        assert!(Instant::now() < until, "owned timeout: {label}");
        std::thread::sleep(Duration::from_millis(500));
    }
}
fn stopped(root: &std::path::Path) {
    use fs2::FileExt;
    wait(
        || {
            let file = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(root.join("private/host.lock"))
                .unwrap();
            file.try_lock_exclusive().is_ok()
        },
        "host lease release",
    );
}

/// One request on its own pinned connection. `headers` are complete lines.
fn call(
    receipt: &Receipt,
    method: &str,
    path: &str,
    body: &Value,
    authorization: Option<&str>,
    headers: &str,
) -> (u16, Value) {
    // The Host admits one peer a bounded number of requests per minute; a client
    // honours 429 and retries (every request here is idempotent or keyed).
    let mut last = (0, Value::Null);
    for _ in 0..40 {
        last = HostWire::connect(receipt)
            .expect("owned pinned Host connection")
            .request_with(method, path, body, authorization, headers)
            .expect("owned pinned Host request");
        if last.0 != 429 {
            return last;
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    last
}
fn discovery(receipt: &Receipt) -> Value {
    let (status, body) = call(receipt, "GET", "/v1/host/discovery", &Value::Null, None, "");
    assert_eq!(status, 200, "{body}");
    body
}

/// The installed `vesta-setup host` process, supervising `vesta-agent host`.
struct Running {
    root: PathBuf,
    child: Option<std::process::Child>,
    active: bool,
}
impl Running {
    fn start(root: &std::path::Path) -> Self {
        let log = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(root.join(format!("native-host-{}.log", uuid::Uuid::new_v4())))
            .unwrap();
        let child = Command::new(executable(root, "vesta-setup"))
            .args(["host", "--root"])
            .arg(root)
            .stdin(std::process::Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap();
        Self {
            root: root.into(),
            child: Some(child),
            active: true,
        }
    }
    /// The explicit local stop request: setup forwards it to the Host child as an
    /// interrupt and the Host drains. Never a process kill.
    fn stop(&mut self) {
        host::stop(&self.root).unwrap();
        if let Some(child) = self.child.as_mut() {
            wait(
                || child.try_wait().unwrap().is_some(),
                "graceful owned host stop",
            );
            assert!(child.wait().unwrap().success());
        }
        self.child = None;
        stopped(&self.root);
        self.active = false;
    }
}
impl Drop for Running {
    fn drop(&mut self) {
        if self.active {
            let _ = host::stop(&self.root);
        }
    }
}

/// Stand-in for a completed claim on the stopped Host: the owner device is enrolled
/// in the Host's own state exactly as `claim_in` does after a verified account proof.
/// Returns `(hostId, deviceId, device key)`.
fn seed_owner(root: &std::path::Path) -> (String, String, Ed25519KeyPair) {
    let state = HostState::open(root.join("private/host-state"), Arc::new(SystemClock)).unwrap();
    let host_id = state.snapshot().unwrap().host_id;
    let key = Ed25519KeyPair::from_seed_unchecked(&[57; 32]).unwrap();
    let public: [u8; 32] = key.public_key().as_ref().try_into().unwrap();
    let device = state
        .claim(
            uuid::Uuid::parse_str(ACCOUNT).unwrap(),
            "Owned native owner",
            public,
        )
        .unwrap();
    state.database().close().unwrap();
    (host_id.to_string(), device.device_id.to_string(), key)
}
fn owner_session(receipt: &Receipt, host_id: &str, device: &str, key: &Ed25519KeyPair) -> String {
    let mut wire = HostWire::connect(receipt).unwrap();
    format!("Bearer {}", host_session(&mut wire, host_id, device, key))
}
fn key_header(name: &str) -> String {
    format!("Idempotency-Key: {name}-0123456789abcdef\r\n")
}

/// `POST /v1/servers` (the plan) and wait for the review. Planning only reads and
/// stages; it starts no game and accepts nothing.
fn plan(receipt: &Receipt, bearer: &str, body: &Value, timeout: Duration) -> Value {
    let (status, accepted) = call(
        receipt,
        "POST",
        "/v1/servers",
        body,
        Some(bearer),
        &key_header("owned-plan"),
    );
    assert_eq!(status, 202, "{accepted}");
    assert_eq!(accepted["state"], "planning", "{accepted}");
    let id = accepted["operationId"].as_str().unwrap().to_owned();
    let until = Instant::now() + timeout;
    loop {
        let (status, job) = call(
            receipt,
            "GET",
            &format!("/v1/host/operations/{id}"),
            &Value::Null,
            Some(bearer),
            "",
        );
        assert_eq!(status, 200, "{job}");
        assert_ne!(job["state"], "failed", "owned planning failed: {job}");
        // `blocked` is a finished review whose blockers must be resolved first.
        if matches!(job["state"].as_str(), Some("review" | "blocked")) {
            return job;
        }
        assert!(
            job["state"] == "planning" && Instant::now() < until,
            "owned planning did not reach review: {job}"
        );
        std::thread::sleep(Duration::from_millis(500));
    }
}
/// Apply requires the owner's own EULA acceptance. The owned harness never gives
/// it, so apply must refuse and leave the job exactly as reviewed. A job that is
/// still blocked is refused for its blockers instead.
fn apply_without_eula_is_refused(receipt: &Receipt, bearer: &str, job: &Value) {
    let state = job["state"].clone();
    let digest = job["review"]["digest"].as_str().unwrap_or("none");
    let (status, refused) = call(
        receipt,
        "POST",
        &format!(
            "/v1/host/operations/{}/apply",
            job["operationId"].as_str().unwrap()
        ),
        &json!({"acknowledgedWarnings":job["review"]["warnings"],"eulaAccepted":false}),
        Some(bearer),
        &format!("{}If-Match: \"{digest}\"\r\n", key_header("owned-apply")),
    );
    assert!((400..500).contains(&status), "{status} {refused}");
    if state == "review" {
        assert_eq!(refused["code"], "eula_required", "{refused}");
    }
    let (status, still) = call(
        receipt,
        "GET",
        &format!(
            "/v1/host/operations/{}",
            job["operationId"].as_str().unwrap()
        ),
        &Value::Null,
        Some(bearer),
        "",
    );
    assert_eq!(status, 200, "{still}");
    assert_eq!(still["state"], state, "{still}");
}
/// No file under `dir` says `eula=true`.
fn assert_no_accepted_eula(dir: &std::path::Path) {
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            assert_no_accepted_eula(&path);
        } else if path.file_name().is_some_and(|n| n == "eula.txt") {
            let text = fs::read_to_string(&path).unwrap();
            assert!(!text.contains("eula=true"), "{}", path.display());
        }
    }
}

/// Prepares a native installation and returns it with its first Host identity,
/// after a graceful stop so the Host state can be seeded.
fn native_install(
    temp: &std::path::Path,
    dir: &std::path::Path,
    existing: Option<PathBuf>,
) -> (PathBuf, Receipt, String) {
    let baseline = native_bundle(dir, "1.0.0-owned");
    metadata(&baseline, 10);
    let release = release::load(baseline.source()).unwrap();
    let root = temp.join("installation");
    let mut a = answers(root.clone());
    a.existing_server = existing;
    let receipt = engine::prepare(&a, &release, &mut |_, _, _, _| {}).unwrap();
    assert_eq!(receipt.phase, "ready");
    assert!(host::ready(&receipt), "native Host answers discovery");
    let first = discovery(&receipt);
    assert_eq!(first["claimState"], "unclaimed");
    assert_eq!(first["fingerprint"], receipt.tls_sha256);
    let host_id = first["hostId"].as_str().unwrap().to_owned();
    host::stop(&root).unwrap();
    wait(|| !host::ready(&receipt), "initial Host stop");
    stopped(&root);
    (root, receipt, host_id)
}
fn owned_parent() -> PathBuf {
    let parent = PathBuf::from(
        std::env::var_os("VESTA_NATIVE_FIXTURE_PARENT")
            .expect("set to explicitly owned audit root"),
    );
    assert_eq!(
        fs::read_to_string(parent.join("OWNED-BY-VESTA-AUDIT"))
            .unwrap()
            .trim(),
        "remaining-backend-20261110"
    );
    parent
}
fn native_components() -> PathBuf {
    PathBuf::from(
        std::env::var_os("VESTA_NATIVE_COMPONENTS_DIR")
            .expect("set to explicit final-source native build"),
    )
}

#[test]
#[ignore = "Explicit four-component native build and owned fixture root required; never starts Minecraft"]
fn native_host_claim_copy_import_plan_and_restart_preserve_identity() {
    let dir = native_components();
    let temp = tempfile::Builder::new()
        .prefix("native-host-")
        .tempdir_in(owned_parent())
        .unwrap()
        .keep();
    println!("owned native evidence root: {}", temp.display());
    fs::write(temp.join("ownership.json"),serde_json::to_vec_pretty(&json!({"owner":"remaining-backend-20261110","purpose":"native Host claim/import fixture; inert game; loopback only","root":temp,"components":dir})).unwrap()).unwrap();
    let source = temp.join("copied-export");
    fs::create_dir(&source).unwrap();
    let witnesses = [
        ("server.jar", b"inert never executed".as_slice()),
        ("eula.txt", b"eula=false\n"),
        ("world/level.dat", b"world witness"),
        ("config/owned.toml", b"config witness"),
        ("world/datapacks/renamed.zip.disabled", b"disabled witness"),
    ];
    for (name, bytes) in witnesses {
        let path = source.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    let (root, receipt, host_id) = native_install(&temp, &dir, Some(source.clone()));
    let configuration = fs::read_to_string(root.join("host.toml")).unwrap();
    assert!(
        configuration.contains("local-only = true"),
        "{configuration}"
    );
    assert!(
        configuration.contains("import-roots = ["),
        "the wizard's copied export is the Host import root: {configuration}"
    );

    let (seeded_host, device, key) = seed_owner(&root);
    assert_eq!(seeded_host, host_id, "claim seeds the identity setup saw");
    let mut running = Running::start(&root);
    wait(|| host::ready(&receipt), "Host ready after claim");
    let claimed = discovery(&receipt);
    assert_eq!(claimed["claimState"], "claimed");
    assert_eq!(claimed["hostId"], host_id);
    assert_eq!(claimed["fingerprint"], receipt.tls_sha256);
    let bearer = owner_session(&receipt, &host_id, &device, &key);
    let (status, listed) = call(
        &receipt,
        "GET",
        "/v1/servers",
        &Value::Null,
        Some(&bearer),
        "",
    );
    assert_eq!(status, 200, "{listed}");
    assert_eq!(listed["items"], json!([]));

    let job = plan(
        &receipt,
        &bearer,
        &json!({"source":"import","name":"Owned native copy","path":source.to_str().unwrap()}),
        Duration::from_secs(60),
    );
    // The inert fixture has no runnable server, so the Host reviews it as blocked
    // (no Java/software resolvable); a real export reaches `review`. Either way the
    // Host planned it from the import root the wizard recorded, and apply refuses.
    assert!(
        matches!(job["state"].as_str(), Some("review" | "blocked")),
        "{job}"
    );
    assert_eq!(job["kind"], "server.import", "{job}");
    apply_without_eula_is_refused(&receipt, &bearer, &job);
    let (status, listed) = call(
        &receipt,
        "GET",
        "/v1/servers",
        &Value::Null,
        Some(&bearer),
        "",
    );
    assert_eq!(status, 200, "{listed}");
    assert_eq!(
        listed["items"],
        json!([]),
        "nothing registered before apply"
    );

    // Identity survives a graceful restart; sessions do not and sign in again.
    running.stop();
    let mut running = Running::start(&root);
    wait(|| host::ready(&receipt), "Host ready after restart");
    let again = discovery(&receipt);
    assert_eq!(again["hostId"], host_id);
    assert_eq!(again["fingerprint"], receipt.tls_sha256);
    assert_eq!(again["claimState"], "claimed");
    let (status, _) = call(
        &receipt,
        "GET",
        "/v1/servers",
        &Value::Null,
        Some(&bearer),
        "",
    );
    assert!(
        matches!(status, 401 | 403),
        "sessions do not survive a Host restart: {status}"
    );
    let _ = owner_session(&receipt, &host_id, &device, &key);
    running.stop();

    for (name, bytes) in witnesses {
        assert_eq!(fs::read(source.join(name)).unwrap(), bytes);
    }
    assert_no_accepted_eula(&temp);
    println!(
        "native Host claim, copied-export plan, EULA refusal and restart identity passed; no Minecraft start"
    );
}

#[test]
#[ignore = "Explicit native build and bounded public Mojang manifest read; never starts Minecraft"]
fn native_host_new_server_plan_uses_actual_mojang_provider_and_refuses_unaccepted_eula() {
    let dir = native_components();
    let temp = tempfile::Builder::new()
        .prefix("native-new-server-")
        .tempdir_in(owned_parent())
        .unwrap()
        .keep();
    println!("owned new-server evidence root: {}", temp.display());
    fs::write(temp.join("ownership.json"),serde_json::to_vec_pretty(&json!({"owner":"remaining-backend-20261110","purpose":"native Host new-server plan against Mojang 1.21.1; no Minecraft execution","root":temp,"components":dir})).unwrap()).unwrap();
    let (root, receipt, host_id) = native_install(&temp, &dir, None);
    let (_, device, key) = seed_owner(&root);
    let mut running = Running::start(&root);
    wait(|| host::ready(&receipt), "Host ready after claim");
    let bearer = owner_session(&receipt, &host_id, &device, &key);
    let port = std::net::TcpListener::bind(("127.0.0.1", 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let started = Instant::now();
    let job = plan(
        &receipt,
        &bearer,
        &json!({"source":"new","name":"Owned vanilla install","minecraftVersion":"1.21.1",
            "software":{"kind":"vanilla","build":null,"loaderVersion":null},
            "gamePort":port,"memoryMiB":1024}),
        Duration::from_secs(180),
    );
    let summary = &job["review"]["summary"];
    assert_eq!(summary["minecraftVersion"], "1.21.1", "{job}");
    assert_eq!(summary["software"]["kind"], "vanilla", "{job}");
    let preparation_ms = started.elapsed().as_millis();
    apply_without_eula_is_refused(&receipt, &bearer, &job);
    running.stop();
    assert!(
        !root
            .join("servers")
            .read_dir()
            .is_ok_and(|mut d| d.next().is_some())
    );
    assert_no_accepted_eula(&temp);
    fs::write(temp.join("result.json"),serde_json::to_vec_pretty(&json!({"provider":"mojang","minecraft":"1.21.1","preparation_ms":preparation_ms,"review":job["review"],"game_started":false,"eula_accepted":false,"microsoft_verification":"fixture claim"})).unwrap()).unwrap();
    println!(
        "native Mojang plan={preparation_ms}ms; EULA refused, nothing registered; no game start"
    );
}
