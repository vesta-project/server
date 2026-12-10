//! `new` server creation through the host router with a fake installer seam
//! (no downloads; the "game" is this test binary acting as an inert fixture),
//! and one ignored real end-to-end creation of Vanilla plus Fabric.
use super::*;
use std::sync::atomic::AtomicBool;
use vesta_control::machine::creates::{
    CreateInstaller, CreatePackIssue, CreatePackReview, CreateProgress, InstallRequest,
    PackSourceRequest,
};
use vesta_server_install::{
    JavaRequirement, ManagedLaunch, MojangObject, ResolvedPreview, Selection, Software, Warning,
};

const FIXTURE_MARKER: &str = "vesta-create-fixture";
const FIXTURE_ENABLE: &[u8] = b"vesta-owned-inert-create-fixture-v1";
const FIXTURE_TEST: &str = "host_router::tests::imports::creates::inert_game_fixture";
const FIXTURE_EXIT: &str = "fixture-exit";

/// Inert stand-in for a Minecraft server, run by the worker as the launch
/// executable inside a created game directory. Outside such a directory (a
/// normal test run) it returns at once.
#[test]
fn inert_game_fixture() {
    use std::io::{BufRead, Write};
    if std::fs::read(FIXTURE_MARKER).ok().as_deref() != Some(FIXTURE_ENABLE) {
        return;
    }
    let properties = std::fs::read_to_string("server.properties").unwrap();
    let port: u16 = properties
        .lines()
        .find_map(|l| l.strip_prefix("server-port="))
        .unwrap()
        .parse()
        .unwrap();
    let _status = vesta_game_runtime::offline::Responder::bind(
        vesta_game_runtime::offline::Configuration {
            address: ([127, 0, 0, 1], port).into(),
            status_json: r#"{"version":{"name":"Inert fixture","protocol":767},"players":{"online":0,"max":20},"description":{"text":"Inert fixture"}}"#.into(),
            disconnect: "Inert fixture".into(),
            wake: false,
        },
    )
    .unwrap();
    // A service stop ends the game with the service (systemd stops the whole
    // unit): tests model that by creating `fixture-exit` in the game directory.
    std::thread::spawn(|| {
        loop {
            if std::path::Path::new(FIXTURE_EXIT).exists() {
                std::process::exit(0);
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    });
    // libtest has printed "test <name> ... " without a newline: start a line.
    println!();
    println!("[12:00:00] [Server thread/INFO]: Done (1.234s)! For help, type \"help\"");
    std::io::stdout().flush().unwrap();
    let mut commands = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open("fixture-commands")
        .unwrap();
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        writeln!(commands, "{line}").unwrap();
        if let Some(text) = line.strip_prefix("say ") {
            println!("[12:00:01] [Server thread/INFO]: [Server] {text}");
            std::io::stdout().flush().unwrap();
        }
        if line == "stop" {
            std::process::exit(0);
        }
    }
}

/// Deterministic installer: fixed resolutions, "Java" is this test binary and
/// installation copies it as the server software.
#[derive(Default)]
struct FakeInstaller {
    /// While set, an install waits (checking cancellation) after it starts
    /// downloading, so tests can observe phases and cancel mid-install.
    hold: AtomicBool,
    /// Never return from an install (simulates a crash for restart tests).
    hang: AtomicBool,
    installs: AtomicU64,
    /// What Mojang's own manifest says about the reviewed objects (None: they match).
    mojang: std::sync::Mutex<Option<&'static str>>,
    /// Mojang verifications requested.
    mojang_checks: AtomicU64,
    /// The machine has no git (CraftBukkit/Spigot cannot be built).
    no_git: AtomicBool,
    /// `jdk` of every Java plan requested.
    jdk_plans: std::sync::Mutex<Vec<bool>>,
    /// Pack content installs performed (the reviewed pack of each).
    pack_installs: std::sync::Mutex<Vec<CreatePackReview>>,
    /// Review uploads and install packs with the live pack engine (in the
    /// new server's own worker), on top of this fake's base software.
    live_packs: AtomicBool,
    /// With `live_packs`: the pack install waits until the job is cancelled.
    pack_hold: AtomicBool,
    /// Set once a live pack install began (base software published).
    pack_started: AtomicBool,
}
/// Fixture packs by project id: a Fabric pack whose Minecraft version and
/// loader come from the pack; `client-only`, `notices`, `blocking` and
/// `offline` vary the review.
fn fixture_pack(project: &str) -> Result<CreatePackReview, &'static str> {
    let mut review = CreatePackReview {
        name: "Fixture Pack".into(),
        minecraft_version: "26.1".into(),
        loader: "fabric".into(),
        loader_version: Some("0.16.9".into()),
        client_only: false,
        issues: Vec::new(),
        content_bytes: Some(2048),
        source_digest: format!("provider:{project}"),
        mods_without_loader: false,
    };
    match project {
        "offline" => return Err("provider_unavailable"),
        "client-only" => review.client_only = true,
        "notices" => review.issues.push(CreatePackIssue {
            code: "pack_size_warning".into(),
            message: "pack_size_warning:2048".into(),
            blocking: false,
        }),
        "blocking" => review.issues.push(CreatePackIssue {
            code: "pack_path_invalid".into(),
            message: "executable_directory: start.sh".into(),
            blocking: true,
        }),
        _ => {}
    }
    Ok(review)
}
impl CreateInstaller for FakeInstaller {
    fn review_pack(
        &self,
        source: &PackSourceRequest,
        upload: Option<&Path>,
    ) -> Result<CreatePackReview, &'static str> {
        match (source, upload) {
            (PackSourceRequest::Provider { project_id, .. }, None) => fixture_pack(project_id),
            (PackSourceRequest::Upload { .. }, Some(path))
                if self.live_packs.load(Ordering::SeqCst) =>
            {
                vesta_control::packs::workspace::review_create_uploaded_pack(path)
            }
            (PackSourceRequest::Upload { .. }, Some(path)) => {
                // The real upload review parses the archive; the fixture only
                // binds its digest like the live review does.
                use sha2::Digest;
                let bytes = std::fs::read(path).unwrap();
                Ok(CreatePackReview {
                    name: "Uploaded Pack".into(),
                    source_digest: hex::encode(sha2::Sha256::digest(&bytes)),
                    content_bytes: None,
                    ..fixture_pack("uploaded").unwrap()
                })
            }
            _ => panic!("source and upload disagree"),
        }
    }
    fn install_pack(
        &self,
        request: &vesta_control::machine::creates::PackInstallRequest<'_>,
        progress: &dyn CreateProgress,
    ) -> Result<(), &'static str> {
        if self.live_packs.load(Ordering::SeqCst) {
            progress.phase("installing");
            self.pack_started.store(true, Ordering::SeqCst);
            let until = std::time::Instant::now() + Duration::from_secs(60);
            while self.pack_hold.load(Ordering::SeqCst) && !progress.cancelled() {
                assert!(std::time::Instant::now() < until, "never cancelled");
                std::thread::sleep(Duration::from_millis(20));
            }
            let servers = request.server_dir.parent().unwrap().to_path_buf();
            let java = servers.join(".unused-java-cache");
            let result = vesta_control::machine::creates::LiveCreateInstaller::new(java, servers)
                .with_supervisor(vesta_control::worker::open_test_supervisor)
                .install_pack(request, progress);
            if result.is_ok() {
                self.pack_installs
                    .lock()
                    .unwrap()
                    .push(request.review.clone());
            }
            return result;
        }
        // Unregistered, with the base software already published.
        assert!(request.server_dir.join("game/server.properties").is_file());
        assert!(request.server_dir.join("private/launch.toml").is_file());
        assert_eq!(request.policy.server_id, request.server_id);
        progress.phase("installing");
        let mods = request.server_dir.join("game/config");
        std::fs::create_dir_all(&mods).unwrap();
        std::fs::write(mods.join("fixture-pack.txt"), b"pack content").unwrap();
        self.pack_installs
            .lock()
            .unwrap()
            .push(request.review.clone());
        Ok(())
    }
    fn verify_mojang(&self, preview: &ResolvedPreview) -> Result<(), &'static str> {
        assert!(preview.legacy_checksum && preview.legacy_checksum_mojang_only);
        assert!(!preview.mojang_objects.is_empty());
        self.mojang_checks.fetch_add(1, Ordering::SeqCst);
        match *self.mojang.lock().unwrap() {
            Some(code) => Err(code),
            None => Ok(()),
        }
    }
    fn resolve(
        &self,
        software: Software,
        selection: &Selection,
    ) -> Result<ResolvedPreview, &'static str> {
        let version = selection.version.clone().ok_or("software_unresolved")?;
        if software == Software::Spigot {
            return Err("provider_unavailable");
        }
        let loader = matches!(software, Software::Fabric | Software::Quilt)
            .then(|| selection.loader_version.clone().unwrap_or("0.16.10".into()));
        let build = matches!(software, Software::Paper | Software::Purpur)
            .then(|| selection.build.unwrap_or(42));
        Ok(ResolvedPreview {
            software,
            artifacts_sha256: format!("{software:?}-{version}-{build:?}-{loader:?}"),
            version,
            build,
            loader_version: loader,
            required_java: JavaRequirement {
                major: 21,
                evidence: "fake".into(),
            },
            warnings: vec![Warning::FirstRunEffects],
            // Vanilla: Mojang's SHA-1-only objects. Purpur: a third-party MD5.
            legacy_checksum: matches!(software, Software::Vanilla | Software::Purpur),
            legacy_checksum_mojang_only: software != Software::Purpur,
            download_bytes: Some(1024),
            mojang_objects: if software == Software::Vanilla {
                vec![MojangObject {
                    url: "https://piston-data.mojang.com/v1/objects/0123456789abcdef0123456789abcdef01234567/server.jar".into(),
                    sha1: "0123456789abcdef0123456789abcdef01234567".into(),
                }]
            } else {
                Vec::new()
            },
        })
    }
    fn source_build_tools(&self) -> bool {
        !self.no_git.load(Ordering::SeqCst)
    }
    fn plan_java(&self, required_major: u32, jdk: bool) -> vesta_control::java::HostJavaPlan {
        self.jdk_plans.lock().unwrap().push(jdk);
        vesta_control::java::plan_for_major_image(&[], Some(required_major), jdk)
    }
    fn ensure_java(&self, runtime: &ReviewRuntime) -> Result<PathBuf, &'static str> {
        assert_eq!(runtime.required_major, Some(21));
        Ok(std::env::current_exe().unwrap())
    }
    fn install(
        &self,
        request: &InstallRequest<'_>,
        progress: &dyn CreateProgress,
        publish: &mut dyn FnMut() -> Result<PathBuf, &'static str>,
    ) -> Result<ManagedLaunch, &'static str> {
        self.installs.fetch_add(1, Ordering::SeqCst);
        progress.phase("downloading_software");
        progress.bytes(512, Some(1024));
        while self.hold.load(Ordering::SeqCst) || self.hang.load(Ordering::SeqCst) {
            if progress.cancelled() && !self.hang.load(Ordering::SeqCst) {
                return Err("cancelled");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        progress.bytes(1024, Some(1024));
        progress.phase("installing");
        // The "server software" is an owned copy of this test executable.
        let software = request.install_root.join("software");
        std::fs::create_dir_all(&software).unwrap();
        // Live pack installs need the server's software service, which only
        // manages launches whose executable is named `java`.
        let live = self.live_packs.load(Ordering::SeqCst);
        let exe = software.join(match (live, cfg!(windows)) {
            (true, true) => "java.exe",
            (true, false) => "java",
            (false, true) => "fixture.exe",
            (false, false) => "fixture",
        });
        std::fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();
        let game = publish()?;
        let game = std::fs::canonicalize(game).unwrap();
        let game = plain(&game);
        std::fs::write(game.join(FIXTURE_MARKER), FIXTURE_ENABLE).unwrap();
        let exe = plain(&std::fs::canonicalize(exe).unwrap());
        Ok(ManagedLaunch {
            java: exe.clone(),
            working_directory: game,
            args: vec![
                "--exact".into(),
                FIXTURE_TEST.into(),
                "--nocapture".into(),
                "--test-threads=1".into(),
            ],
            required_files: vec![exe],
            artifacts: Vec::new(),
        })
    }
    /// The fixture is not a JVM; it would reject `-Xmx`.
    fn heap_args(&self, _: u64) -> Vec<String> {
        Vec::new()
    }
}

thread_local! { static PORTS: std::cell::RefCell<std::collections::HashMap<u16,u16>> = std::cell::RefCell::new(std::collections::HashMap::new()); }
fn test_port(port: u16) -> u16 {
    PORTS.with(|ports| *ports.borrow_mut().entry(port).or_insert_with(free_port))
}

/// The `POST /v1/servers` body for a create described with the older
/// `kind`-first shape these tests were written in: the same facts, the v1
/// field names. Unknown fields pass through (they must be refused), and an
/// `eulaAccepted` is dropped: the EULA is part of apply, never of the request.
fn server_body(old: &Value) -> Value {
    let mut body = serde_json::Map::new();
    let Some(fields) = old.as_object() else {
        return old.clone();
    };
    for (name, value) in fields {
        match name.as_str() {
            "kind" | "source" | "eulaAccepted" => {}
            _ => {
                body.insert(name.clone(), value.clone());
            }
        }
    }
    let kind = old["kind"].as_str().unwrap_or_default();
    let source = &old["source"];
    match (kind, source["kind"].as_str()) {
        ("modpack", Some("upload")) => {
            body.insert("source".into(), json!("upload"));
            body.insert("uploadId".into(), source["uploadId"].clone());
        }
        ("modpack", Some("provider")) => {
            body.insert("source".into(), json!("modpack"));
            for (to, from) in [
                ("provider", "provider"),
                ("projectId", "projectId"),
                ("versionId", "versionId"),
            ] {
                body.insert(to.into(), source[from].clone());
            }
        }
        ("restore", Some("snapshot")) => {
            body.insert("source".into(), json!("restore"));
            body.insert("sourceId".into(), source["sourceId"].clone());
        }
        ("restore", Some(other)) => {
            body.insert("source".into(), json!(format!("restore-{other}")));
        }
        _ => {
            body.insert("source".into(), json!(kind));
        }
    }
    Value::Object(body)
}

impl Host {
    /// Poll one create operation (`create-<id>`) until `done` holds.
    fn create_wait(&self, op: &str, timeout: Duration, done: impl Fn(&Value) -> bool) -> Value {
        let until = std::time::Instant::now() + timeout;
        loop {
            let (status, value) = self.call_until(
                "GET",
                &format!("/v1/host/operations/{op}"),
                Value::Null,
                &self.owner,
                until,
            );
            assert_eq!(status, 200, "{value}");
            if done(&value) {
                return value;
            }
            assert!(
                std::time::Instant::now() < until,
                "operation did not settle: {value}"
            );
            std::thread::sleep(
                Duration::from_secs(1)
                    .min(until.saturating_duration_since(std::time::Instant::now())),
            );
        }
    }

    /// `POST /v1/servers` as `auth`, once, under a key of its own.
    fn create_start(&self, auth: &str, body: &Value) -> (u16, Value) {
        static STARTS: AtomicU64 = AtomicU64::new(0);
        let key = idem(&format!("start-{}", STARTS.fetch_add(1, Ordering::SeqCst)));
        self.call(
            "POST",
            "/v1/servers",
            server_body(body),
            &format!("{auth}\r\nIdempotency-Key: {key}"),
        )
    }

    fn create_plan(&self, mut body: Value) -> Value {
        if let Some(port) = body["gamePort"].as_u64().filter(|p| *p > 0 && *p <= 65535) {
            body["gamePort"] = json!(if (25570..=25999).contains(&port) {
                test_port(port as u16)
            } else {
                port as u16
            });
        } else if body["gamePort"].is_null() {
            body["gamePort"] = json!(free_port());
        }
        // Each plan is its own request: a key shared by two would replay one.
        static PLANS: AtomicU64 = AtomicU64::new(0);
        let key = idem(&format!("plan-{}", PLANS.fetch_add(1, Ordering::SeqCst)));
        let (status, accepted) = self.call(
            "POST",
            "/v1/servers",
            server_body(&body),
            &format!("{}\r\nIdempotency-Key: {key}", self.owner),
        );
        assert_eq!(status, 202, "{accepted}");
        assert_eq!(accepted["state"], "planning");
        let id = accepted["operationId"].as_str().unwrap().to_owned();
        self.create_wait(&id, Duration::from_secs(120), |j| j["state"] != "planning")
    }
    /// Apply what `job` reviewed. `extra` overrides body members; a
    /// `confirmation` is sent as the `If-Match` digest.
    fn create_apply(&self, job: &Value, key: &str, extra: Value) -> (u16, Value) {
        // `eulaAccepted` only records consent for this fake inert server. It
        // never launches Minecraft, so nothing is actually agreed to.
        let review = &job["review"];
        let mut body = json!({"acknowledgedWarnings":review["warnings"],"eulaAccepted":true});
        let mut digest = review["digest"].as_str().unwrap_or("none").to_owned();
        for (k, v) in extra.as_object().unwrap() {
            if k == "confirmation" {
                digest = v.as_str().unwrap().to_owned();
            } else {
                body[k] = v.clone();
            }
        }
        self.call(
            "POST",
            &format!(
                "/v1/host/operations/{}/apply",
                job["operationId"].as_str().unwrap()
            ),
            body,
            &format!(
                "{}\r\nIdempotency-Key: {}\r\nIf-Match: \"{digest}\"",
                self.owner,
                idem(key)
            ),
        )
    }
    /// `cancel`, `resume` (the `resume` recovery choice) or `start`.
    fn job_action(&self, id: &str, action: &str) -> (u16, Value) {
        let (action, body) = match action {
            "resume" => ("resolve", json!({"choice":"resume"})),
            other => (other, Value::Null),
        };
        self.call(
            "POST",
            &format!("/v1/host/operations/{id}/{action}"),
            body,
            &self.owner,
        )
    }
    /// A server pack archive staged through `/v1/host/uploads` in one chunk:
    /// the reply to the chunk, or to the reservation when that is refused.
    /// `kind` is the upload purpose; `modpack`, as the old upload header named
    /// a server pack archive, is `serverCreate`.
    fn upload(&self, auth: &str, kind: &str, body: &[u8]) -> (u16, Value) {
        let purpose = if kind == "modpack" {
            "serverCreate"
        } else {
            kind
        };
        let (status, begun) = self.call(
            "POST",
            "/v1/host/uploads",
            json!({"purpose":purpose,"size":body.len()}),
            auth,
        );
        if status != 201 {
            return (status, begun);
        }
        let (status, bytes, _) = self.wire().raw(
            "PUT",
            &format!("/v1/host/uploads/{}", begun["uploadId"].as_str().unwrap()),
            &format!(
                "Authorization: {auth}\r\nContent-Type: application/octet-stream\r\nContent-Range: bytes 0-{}/{}\r\n",
                body.len() - 1,
                body.len()
            ),
            body,
        );
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }
    fn servers(&self) -> Vec<Value> {
        let (status, list) = self.call("GET", "/v1/servers", Value::Null, &self.owner);
        assert_eq!(status, 200, "{list}");
        list["items"].as_array().unwrap().clone()
    }
}

fn new_body(name: &str, port: Option<u16>, memory: Option<u64>) -> Value {
    json!({"kind":"new","name":name,"minecraftVersion":"26.1",
        "software":{"kind":"vanilla","build":null,"loaderVersion":null},
        "gamePort":port,"memoryMiB":memory,"eulaAccepted":false})
}
fn create_host(installer: Arc<FakeInstaller>) -> Host {
    Host::start(
        tempfile::tempdir().unwrap(),
        fake_env(),
        Some(installer),
        None,
        None,
    )
}

#[test]
fn owner_creates_vanilla_reviews_applies_starts_and_reaches_online() {
    let installer = Arc::new(FakeInstaller::default());
    installer.hold.store(true, Ordering::SeqCst);
    let host = create_host(installer.clone());
    let (_, info) = host.call("GET", "/v1/host", Value::Null, &host.owner);
    assert!(
        info["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("create-jobs"))
    );
    let port = free_port();
    let job = host.create_plan(new_body("  Survival ", Some(port), Some(1024)));
    assert_eq!(job["state"], "review", "{job}");
    assert_eq!(job["phase"], "resolving");
    assert!(job["serverId"].is_null());
    let id = job["operationId"].as_str().unwrap().to_owned();
    let review = &job["review"];
    assert!(review["digest"].is_string() && review.get("confirmation").is_none());
    assert!(review["expiresAt"].as_str().unwrap().ends_with('Z'));
    assert_eq!(review["blockers"], json!([]));
    // Mojang's SHA-1-only objects are accepted by the host, not the owner.
    assert_eq!(review["warnings"], json!([]));
    let summary = &review["summary"];
    assert_eq!(summary["kind"], "new");
    assert_eq!(summary["name"], "Survival");
    assert_eq!(summary["minecraftVersion"], "26.1");
    assert_eq!(
        summary["software"],
        json!({"kind":"vanilla","version":"26.1","build":null,"loaderVersion":null})
    );
    assert_eq!(
        summary["resources"],
        json!({"gamePort":port,"memoryMiB":1024})
    );
    assert_eq!(
        summary["runtime"],
        json!({"requiredMajor":21,"downloadRequired":true,"automatic":true})
    );
    assert!(summary["pack"].is_null() && summary["restore"].is_null());
    let server = summary["destination"]["serverId"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        summary["destination"]["displayPath"]
            .as_str()
            .unwrap()
            .contains(&server)
    );

    // Apply needs a key, the EULA and every warning acknowledged.
    let apply = format!("/v1/host/operations/{id}/apply");
    let digest = review["digest"].as_str().unwrap();
    let (status, error) = host.call(
        "POST",
        &apply,
        json!({"acknowledgedWarnings":review["warnings"],"eulaAccepted":true}),
        &format!("{}\r\nIf-Match: \"{digest}\"", host.owner),
    );
    assert_eq!(
        (status, error["code"].clone()),
        (400, json!("idempotency_key_required"))
    );
    let (status, error) = host.create_apply(&job, "eula-key", json!({"eulaAccepted":false}));
    assert_eq!(
        (status, error["code"].clone()),
        (400, json!("eula_required"))
    );
    let (status, error) = host.create_apply(
        &job,
        "warn-key",
        json!({"acknowledgedWarnings":["legacy_checksum"]}),
    );
    assert_eq!(
        (status, error["code"].clone()),
        (400, json!("warnings_unacknowledged"))
    );
    let (status, error) =
        host.create_apply(&job, "confirm-key", json!({"confirmation":"not-the-token"}));
    assert_eq!(
        (status, error["code"].clone()),
        (412, json!("precondition_failed"))
    );
    let (status, accepted) = host.create_apply(&job, "create-key-1", json!({}));
    assert_eq!(status, 202, "{accepted}");
    assert_eq!(
        (
            accepted["operationId"].as_str(),
            accepted["serverId"].as_str()
        ),
        (Some(id.as_str()), Some(server.as_str()))
    );
    // Exact replay is the same apply; another body with the key conflicts.
    let (status, replay) = host.create_apply(&job, "create-key-1", json!({}));
    assert_eq!(
        (
            status,
            replay["operationId"].clone(),
            replay["serverId"].clone()
        ),
        (
            202,
            accepted["operationId"].clone(),
            accepted["serverId"].clone()
        )
    );
    let (status, error) = host.create_apply(
        &job,
        "create-key-1",
        json!({"acknowledgedWarnings":["other"]}),
    );
    assert_eq!(
        (status, error["code"].clone()),
        (409, json!("idempotency_conflict"))
    );
    // A second key cannot apply the same plan again.
    assert_eq!(host.create_apply(&job, "create-key-2", json!({})).0, 409);

    // Phases and byte progress while downloading.
    let downloading = host.create_wait(&id, Duration::from_secs(30), |j| {
        j["phase"] == "downloading_software" && j["progress"]["bytesDone"] == 512
    });
    assert_eq!(downloading["state"], "applying");
    assert_eq!(downloading["progress"]["bytesTotal"], 1024);
    assert!(downloading["review"]["digest"].is_null());
    installer.hold.store(false, Ordering::SeqCst);
    let ready = host.create_wait(&id, Duration::from_secs(60), |j| {
        !matches!(j["state"].as_str(), Some("applying" | "starting"))
    });
    assert_eq!(ready["state"], "ready", "{ready}");
    assert_eq!(ready["phase"], "registering");
    assert!(ready["error"].is_null());
    assert_eq!(ready["serverId"], server);
    assert_eq!(installer.installs.load(Ordering::SeqCst), 1);

    // Files: owner EULA record, reserved port, frozen launch, host document.
    let dir = host.temp.path().join("servers").join(&server);
    let eula = std::fs::read_to_string(dir.join("game/eula.txt")).unwrap();
    assert!(eula.contains("eula=true") && eula.contains("Accepted by Vesta Server owner"));
    let properties = std::fs::read_to_string(dir.join("game/server.properties")).unwrap();
    assert!(properties.contains(&format!("server-port={port}")));
    assert!(properties.contains("enable-rcon=false"));
    assert!(!dir.join("staging").exists());
    let launch = std::fs::read_to_string(dir.join("private/launch.toml")).unwrap();
    assert!(launch.contains(FIXTURE_TEST), "{launch}");
    assert!(
        std::fs::read_to_string(dir.join("host.toml"))
            .unwrap()
            .contains("Survival")
    );

    // Listed once, with software and Minecraft version, and no icon yet.
    let servers = host.servers();
    assert_eq!(servers.len(), 1);
    assert_eq!(servers[0]["serverId"], server);
    assert_eq!(servers[0]["name"], "Survival");
    assert_eq!(servers[0]["state"], "registered");
    assert_eq!(
        servers[0]["software"],
        json!({"kind":"vanilla","version":"26.1"})
    );
    assert_eq!(servers[0]["minecraftVersion"], "26.1");
    assert!(servers[0]["iconEtag"].is_null());
    // Committed: cancel is refused, resume is only for interrupted jobs.
    assert_eq!(host.job_action(&id, "cancel").0, 409);
    assert_eq!(host.job_action(&id, "resume").0, 409);

    // No game has run yet: the summary is offline and names no generation.
    let (status, before_start) = host.call(
        "GET",
        &format!("/v1/servers/{server}"),
        Value::Null,
        &host.owner,
    );
    assert_eq!(status, 200, "{before_start}");
    assert!(before_start["status"]["generation"].is_null());
    assert_eq!(host.servers()[0]["state"], "registered");

    // Start returns at once; readiness is polled until the game is online.
    let (status, started) = host.job_action(&id, "start");
    assert_eq!(status, 202, "{started}");
    assert_eq!(started["state"], "starting", "{started}");
    assert_eq!(started["phase"], "starting");
    let online = host.create_wait(&id, Duration::from_secs(120), |j| j["state"] != "starting");
    assert_eq!(online["state"], "online", "{online}");
    assert_eq!(host.servers()[0]["state"], "online");
    let software = software_status(&host, &server);
    assert_eq!(software["current"]["software"], "vanilla", "{software}");
    assert_eq!(software["current"]["version"], "26.1", "{software}");

    // The server's management routes work at once, including its icon.
    let icon = format!("/v1/servers/{server}/appearance/icon");
    let (status, _, _) = host.wire().raw(
        "GET",
        &icon,
        &format!("Authorization: {}\r\n", host.owner),
        b"",
    );
    assert_eq!(status, 404);
    let png = vesta_control::motd::fallback_icon();
    let (status, body, _) = host.wire().raw(
        "PUT",
        &icon,
        &format!(
            "Authorization: {}\r\nIf-None-Match: *\r\nContent-Type: image/png\r\n",
            host.owner
        ),
        &png,
    );
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    let (status, served, etag) = host.wire().raw(
        "GET",
        &icon,
        &format!("Authorization: {}\r\n", host.owner),
        b"",
    );
    assert_eq!(status, 200);
    assert_eq!(served, png);
    assert!(etag.is_some());
    host.router.refresh_card_icons();
    assert!(host.servers()[0]["iconEtag"].is_string());

    // Console command, then a stop through the power route.
    let data = server_status(&host, &server);
    assert_eq!(data["onAgentStart"], "restore_previous");
    let generation = data["generation"].as_str().expect("generation").to_owned();
    let (status, sent) = console_command(
        &host,
        &server,
        &generation,
        "say created by Vesta Server",
        "create-console-say-0001",
    );
    assert!((200..300).contains(&status), "{status} {sent}");
    let (status, stopped) = power(
        &host,
        &server,
        "stop",
        &generation,
        "create-lifecycle-stop-0001",
    );
    assert!((200..300).contains(&status), "{status} {stopped}");
    let until = std::time::Instant::now() + Duration::from_secs(60);
    while host.servers()[0]["state"] != "stopped" {
        assert!(std::time::Instant::now() < until, "not stopped");
        std::thread::sleep(Duration::from_millis(200));
    }
    let commands = std::fs::read_to_string(dir.join("game/fixture-commands")).unwrap();
    assert!(
        commands.contains("say created by Vesta Server"),
        "{commands}"
    );
}

#[test]
fn create_routes_are_owner_only_and_unbuilt_modes_answer_not_supported() {
    let host = create_host(Arc::new(FakeInstaller::default()));
    let job = host.create_plan(new_body("Owned", None, None));
    let id = job["operationId"].as_str().unwrap();
    // Someone who may not create servers cannot start, read or act on one.
    let keyed = format!("{}\r\nIdempotency-Key: {}", host.stranger, idem("stranger"));
    for (method, path, body) in [
        (
            "POST",
            "/v1/servers".to_owned(),
            server_body(&new_body("x", None, None)),
        ),
        (
            "POST",
            format!("/v1/host/operations/{id}/apply"),
            json!({"eulaAccepted":true}),
        ),
        ("GET", format!("/v1/host/operations/{id}"), Value::Null),
        (
            "POST",
            format!("/v1/host/operations/{id}/cancel"),
            Value::Null,
        ),
        (
            "POST",
            format!("/v1/host/operations/{id}/resolve"),
            json!({"choice":"resume"}),
        ),
        (
            "POST",
            format!("/v1/host/operations/{id}/start"),
            Value::Null,
        ),
        (
            "GET",
            "/v1/catalogue/restore-sources".to_owned(),
            Value::Null,
        ),
    ] {
        let (status, value) = host.call(method, &path, body, &keyed);
        assert_eq!(
            (status, value["code"].clone()),
            (403, json!("forbidden")),
            "{method} {path}"
        );
    }
    // Uploads before a server exists stay with Host owners.
    assert_eq!(host.upload(&host.stranger, "serverCreate", b"PK").0, 403);
    // Restore is built: a malformed source id is refused, the listing works.
    let (status, value) = host.create_start(
        &host.owner,
        &json!({"kind":"restore","name":"Back","source":{"kind":"snapshot","sourceId":"s"},"gamePort":25566,"memoryMiB":4096,"eulaAccepted":false}),
    );
    assert_eq!(
        (status, value["code"].clone()),
        (400, json!("invalid_request"))
    );
    let (status, value) = host.call(
        "GET",
        "/v1/catalogue/restore-sources",
        Value::Null,
        &host.owner,
    );
    assert_eq!((status, value), (200, json!({"items":[],"next":null})));
    // Uploaded recovery exports are not an upload purpose.
    let (status, value) = host.upload(&host.owner, "restore", b"PK");
    assert_eq!(
        (status, value["code"].clone()),
        (400, json!("upload_purpose_unsupported"))
    );
    // Invalid shapes are 400; unknown operations 404.
    for body in [
        json!({"kind":"other"}),
        json!({"kind":"new"}),
        json!({"kind":"new","name":"x","minecraftVersion":"26.1","software":{"kind":"vanilla","build":7,"loaderVersion":null},"gamePort":null,"memoryMiB":null}),
        json!({"kind":"new","name":"x","minecraftVersion":"26.1","software":{"kind":"bedrock","build":null,"loaderVersion":null},"gamePort":null,"memoryMiB":null}),
        json!({"kind":"new","name":" ","minecraftVersion":"26.1","software":{"kind":"vanilla","build":null,"loaderVersion":null},"gamePort":null,"memoryMiB":null}),
        json!({"kind":"new","name":"x","minecraftVersion":"../x","software":{"kind":"vanilla","build":null,"loaderVersion":null},"gamePort":null,"memoryMiB":null}),
        json!({"kind":"new","name":"x","minecraftVersion":"26.1","software":{"kind":"vanilla","build":null,"loaderVersion":null},"gamePort":null,"memoryMiB":null,"javaPath":"/bin/sh"}),
    ] {
        let (status, value) = host.create_start(&host.owner, &body);
        assert_eq!(status, 400, "{body}: {value}");
    }
    let (status, value) = host.call(
        "GET",
        &format!("/v1/host/operations/create-{}", Uuid::new_v4()),
        Value::Null,
        &host.owner,
    );
    assert_eq!(
        (status, value["code"].clone()),
        (404, json!("operation_not_found"))
    );
    // A create's id is not an import operation.
    let as_import = format!(
        "/v1/host/operations/import-{}",
        id.trim_start_matches("create-")
    );
    assert_eq!(
        host.call("GET", &as_import, Value::Null, &host.owner).0,
        404
    );
    // A Minecraft version the catalogue does not offer, or a provider outage,
    // blocks the review without a usable confirmation.
    let unknown = host.create_plan(json!({"kind":"new","name":"Old","minecraftVersion":"1.0.0",
        "software":{"kind":"vanilla","build":null,"loaderVersion":null},"gamePort":null,"memoryMiB":null}));
    assert_eq!(unknown["state"], "blocked");
    assert_eq!(
        unknown["review"]["blockers"],
        json!(["software_unresolved"])
    );
    assert!(unknown["review"]["digest"].is_null());
    let outage = host.create_plan(json!({"kind":"new","name":"Plugins","minecraftVersion":"26.1",
        "software":{"kind":"spigot","build":null,"loaderVersion":null},"gamePort":null,"memoryMiB":null}));
    assert_eq!(
        outage["review"]["blockers"],
        json!(["provider_unavailable"])
    );
    let (status, error) = host.create_apply(&outage, "blocked-key", json!({"confirmation":"none"}));
    assert_eq!(
        (status, error["code"].clone()),
        (409, json!("plan_blocked"))
    );
    // Legacy digests from a source other than Mojang still need acknowledging.
    let purpur = host.create_plan(json!({"kind":"new","name":"Purple","minecraftVersion":"26.1",
        "software":{"kind":"purpur","build":null,"loaderVersion":null},"gamePort":null,"memoryMiB":null}));
    assert_eq!(purpur["review"]["warnings"], json!(["legacy_checksum"]));
    // Snapshots are experimental and need acknowledgement.
    let snapshot = host.create_plan(json!({"kind":"new","name":"Preview","minecraftVersion":"26.2-snapshot-1",
        "software":{"kind":"paper","build":null,"loaderVersion":null},"gamePort":null,"memoryMiB":null}));
    assert_eq!(snapshot["state"], "review", "{snapshot}");
    assert_eq!(
        snapshot["review"]["warnings"],
        json!(["experimental_software"])
    );
    assert_eq!(snapshot["review"]["summary"]["software"]["version"], "42");
    // Cancelling a review keeps nothing.
    let (status, cancelled) = host.job_action(id, "cancel");
    assert_eq!((status, &cancelled["state"]), (200, &json!("cancelled")));
    assert_eq!(host.create_apply(&job, "cancelled-key", json!({})).0, 409);
    assert!(host.servers().is_empty());
}

#[test]
fn cancel_mid_install_releases_the_reservation_and_destination() {
    let installer = Arc::new(FakeInstaller::default());
    installer.hold.store(true, Ordering::SeqCst);
    let host = create_host(installer.clone());
    let job = host.create_plan(new_body("Survival", Some(25570), Some(2048)));
    let id = job["operationId"].as_str().unwrap().to_owned();
    let (status, accepted) = host.create_apply(&job, "cancel-key", json!({}));
    assert_eq!(status, 202, "{accepted}");
    let server = accepted["serverId"].as_str().unwrap().to_owned();
    host.create_wait(&id, Duration::from_secs(30), |j| {
        j["phase"] == "downloading_software"
    });
    assert!(host.temp.path().join("servers").join(&server).exists());
    // While reserved, the same port and name are refused by a new plan.
    let rival = host.create_plan(new_body("survival", Some(25570), Some(1024)));
    assert_eq!(
        rival["review"]["blockers"],
        json!(["game_port_in_use", "name_in_use"])
    );
    let (status, requested) = host.job_action(&id, "cancel");
    assert_eq!((status, &requested["state"]), (200, &json!("applying")));
    let done = host.create_wait(&id, Duration::from_secs(30), |j| {
        !matches!(j["state"].as_str(), Some("applying" | "starting"))
    });
    assert_eq!(done["state"], "cancelled", "{done}");
    assert!(!host.temp.path().join("servers").join(&server).exists());
    assert!(host.servers().is_empty());
    // Released: the same name, port and memory plan cleanly again.
    installer.hold.store(false, Ordering::SeqCst);
    let again = host.create_plan(new_body("Survival", Some(25570), Some(2048)));
    assert_eq!(again["state"], "review", "{again}");
    assert_eq!(host.job_action(&id, "cancel").1["state"], "cancelled");
}

#[test]
fn back_to_back_creates_get_distinct_resources_and_survive_a_restart() {
    let host = create_host(Arc::new(FakeInstaller::default()));
    let mut created = Vec::new();
    for key in ["first-key", "second-key"] {
        let (status, defaults) =
            host.call("GET", "/v1/catalogue/defaults", Value::Null, &host.owner);
        assert_eq!(status, 200, "{defaults}");
        let job = host.create_plan(new_body(
            defaults["name"].as_str().unwrap(),
            defaults["gamePort"].as_u64().map(|p| p as u16),
            defaults["memoryMiB"].as_u64(),
        ));
        assert_eq!(job["state"], "review", "{job}");
        let (status, accepted) = host.create_apply(&job, key, json!({}));
        assert_eq!(status, 202, "{accepted}");
        let id = accepted["operationId"].as_str().unwrap().to_owned();
        let ready = host.create_wait(&id, Duration::from_secs(60), |j| {
            !matches!(j["state"].as_str(), Some("applying" | "starting"))
        });
        assert_eq!(ready["state"], "ready", "{ready}");
        created.push((id, defaults));
    }
    let (first, second) = (&created[0].1, &created[1].1);
    assert_eq!(first["name"], "Minecraft Server");
    assert_eq!(second["name"], "Minecraft Server 2");
    assert_ne!(first["gamePort"], second["gamePort"]);
    // 16 GiB host: 12 GiB budget, both suggestions fit inside it together.
    let total = first["memoryMiB"].as_u64().unwrap() + second["memoryMiB"].as_u64().unwrap();
    assert!(total <= 12 * 1024, "{total}");
    let servers = host.servers();
    assert_eq!(servers.len(), 2);
    assert_ne!(servers[0]["gamePort"], servers[1]["gamePort"]);
    // The full per-server budget remains usable, with an advisory warning.
    let third = host.create_plan(new_body("Third", None, Some(12 * 1024)));
    assert_eq!(third["review"]["blockers"], json!([]));
    assert_eq!(third["review"]["warnings"], json!(["memory_overcommitted"]));
    assert_eq!(
        host.call("GET", "/v1/catalogue/defaults", Value::Null, &host.owner)
            .0,
        200
    );

    // Two plans racing for one free port: only the first apply wins.
    let host = host.restart(
        Arc::new(FakeEnv::default()),
        Some(Arc::new(FakeInstaller::default())),
    );
    // After the restart nothing is routed until the host restores workers.
    assert!(host.router.workers.lock().unwrap().is_empty());
    assert!(host.router.restore_registered_workers().is_empty());
    let routed: Vec<Uuid> = host
        .router
        .workers
        .lock()
        .unwrap()
        .iter()
        .map(|w| w.server_id())
        .collect();
    for server in host.servers() {
        let id: Uuid = server["serverId"].as_str().unwrap().parse().unwrap();
        assert!(routed.contains(&id), "{server}");
        let (status, view) = host.call(
            "GET",
            &format!("/v1/servers/{id}"),
            Value::Null,
            &host.owner,
        );
        assert_eq!(status, 200, "{view}");
    }
    assert_eq!(routed.len(), 2);
    // Restoring twice adopts nothing new.
    assert!(host.router.restore_registered_workers().is_empty());
    assert_eq!(host.router.workers.lock().unwrap().len(), 2);
}

/// Card state of one server.
fn card_state(host: &Host, server: &str) -> Value {
    host.servers()
        .into_iter()
        .find(|s| s["serverId"] == server)
        .map(|s| s["state"].clone())
        .unwrap_or(Value::Null)
}

/// With the default startup policy a dedicated machine brings servers back
/// after the Vesta Server restarts (a reboot or an in-place update): one left
/// running is started again; one the owner stopped and one never started stay
/// stopped, and once the owner stops it the next restart leaves it stopped.
#[test]
fn running_servers_come_back_after_a_restart_and_stopped_ones_stay_stopped() {
    let host = create_host(Arc::new(FakeInstaller::default()));
    let mut servers = Vec::new();
    for (name, port) in [("Running", 25720), ("Stopped", 25721)] {
        let job = host.create_plan(new_body(name, Some(port), Some(1024)));
        let (status, accepted) = host.create_apply(&job, &format!("{name}-key"), json!({}));
        assert_eq!(status, 202, "{accepted}");
        let id = accepted["operationId"].as_str().unwrap().to_owned();
        let ready = host.create_wait(&id, Duration::from_secs(60), |j| {
            !matches!(j["state"].as_str(), Some("applying" | "starting"))
        });
        assert_eq!(ready["state"], "ready", "{ready}");
        if name != "Never" {
            assert_eq!(host.job_action(&id, "start").0, 202);
            let online =
                host.create_wait(&id, Duration::from_secs(60), |j| j["state"] != "starting");
            assert_eq!(online["state"], "online", "{online}");
        }
        servers.push(accepted["serverId"].as_str().unwrap().to_owned());
    }
    stop_server(&host, &servers[1], "stopped-stop-0001");
    assert_eq!(card_state(&host, &servers[0]), "online");
    let startup = format!("/v1/servers/{}/manage/startup", servers[0]);
    let (status, policy) = host.call("GET", &startup, Value::Null, &host.owner);
    assert_eq!(status, 200, "{policy}");
    assert_eq!(policy["data"]["on_agent_start"], "restore_previous");
    let (status, edited) = host.call(
        "PATCH",
        &startup,
        json!({
            "expected_version": policy["data"]["version"],
            "start_delay_seconds": 2,
        }),
        &host.owner,
    );
    assert_eq!(status, 200, "{edited}");
    assert_eq!(edited["data"]["start_delay_seconds"], 2);

    // The Vesta Server stops: the OS ends its game with it (no lifecycle
    // operation is involved), then the service comes back.
    let game = host
        .temp
        .path()
        .join("servers")
        .join(&servers[0])
        .join("game");
    std::fs::write(game.join(FIXTURE_EXIT), b"").unwrap();
    let until = std::time::Instant::now() + Duration::from_secs(60);
    while card_state(&host, &servers[0]) == "online" {
        assert!(std::time::Instant::now() < until, "game did not end");
        std::thread::sleep(Duration::from_millis(200));
    }
    std::fs::remove_file(game.join(FIXTURE_EXIT)).unwrap();
    let host = host.restart(
        Arc::new(FakeEnv::default()),
        Some(Arc::new(FakeInstaller::default())),
    );
    let boot = std::time::Instant::now();
    assert!(host.router.restore_registered_workers().is_empty());
    let until = std::time::Instant::now() + Duration::from_secs(60);
    while card_state(&host, &servers[0]) != "online" {
        assert!(
            std::time::Instant::now() < until,
            "not started again: {:?}",
            host.servers()
        );
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(boot.elapsed() >= Duration::from_secs(2));
    let (status, report) = host.call("GET", &startup, Value::Null, &host.owner);
    assert_eq!(status, 200, "{report}");
    assert_eq!(report["data"]["last_startup"]["applied_action"], "start");
    assert_eq!(report["data"]["last_startup"]["outcome"], "applied");
    assert!(host.router.restore_registered_workers().is_empty());
    // Give a wrongly started server time to show up.
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(card_state(&host, &servers[1]), "stopped");
    // Never started: still only registered.
    stop_server(&host, &servers[0], "running-stop-0001");

    // Stopped by the owner before this restart: stays stopped too.
    let host = host.restart(
        Arc::new(FakeEnv::default()),
        Some(Arc::new(FakeInstaller::default())),
    );
    assert!(host.router.restore_registered_workers().is_empty());
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(card_state(&host, &servers[0]), "stopped");
    assert_eq!(card_state(&host, &servers[1]), "stopped");
}

#[test]
fn racing_plans_for_one_port_cannot_both_apply() {
    let host = create_host(Arc::new(FakeInstaller::default()));
    let a = host.create_plan(new_body("Alpha", Some(25580), Some(1024)));
    let b = host.create_plan(new_body("Beta", Some(25580), Some(1024)));
    assert_eq!(
        (a["state"].clone(), b["state"].clone()),
        (json!("review"), json!("review"))
    );
    assert_eq!(host.create_apply(&a, "race-a", json!({})).0, 202);
    let (status, error) = host.create_apply(&b, "race-b", json!({}));
    assert_eq!(
        (status, error["code"].clone()),
        (409, json!("game_port_in_use"))
    );
    let c = host.create_plan(new_body("alpha", Some(25581), Some(1024)));
    let d = host.create_plan(new_body("Gamma", Some(25582), Some(1024)));
    assert_eq!(c["review"]["blockers"], json!(["name_in_use"]));
    assert_eq!(d["state"], "review");
}

#[test]
fn interrupted_create_resumes_after_a_restart_without_duplicates() {
    let hanging = Arc::new(FakeInstaller::default());
    hanging.hang.store(true, Ordering::SeqCst);
    let host = create_host(hanging);
    let job = host.create_plan(new_body("Phoenix", Some(25590), Some(1024)));
    let id = job["operationId"].as_str().unwrap().to_owned();
    let (status, accepted) = host.create_apply(&job, "phoenix-key", json!({}));
    assert_eq!(status, 202, "{accepted}");
    host.create_wait(&id, Duration::from_secs(30), |j| {
        j["phase"] == "downloading_software"
    });
    // The process "dies" mid-download (its install never returns).
    let installer = Arc::new(FakeInstaller::default());
    let host = host.restart(Arc::new(FakeEnv::default()), Some(installer.clone()));
    let (status, job) = host.call(
        "GET",
        &format!("/v1/host/operations/{id}"),
        Value::Null,
        &host.owner,
    );
    assert_eq!(status, 200, "{job}");
    assert_eq!(job["state"], "interrupted", "{job}");
    assert!(host.servers().is_empty());
    // Start is refused until the install finished.
    assert_eq!(host.job_action(&id, "start").0, 409);
    let (status, resumed) = host.job_action(&id, "resume");
    assert_eq!(status, 202, "{resumed}");
    assert_eq!(resumed["state"], "applying");
    assert_eq!(resumed["phase"], "resolving");
    let ready = host.create_wait(&id, Duration::from_secs(60), |j| {
        !matches!(j["state"].as_str(), Some("applying" | "starting"))
    });
    assert_eq!(ready["state"], "ready", "{ready}");
    assert_eq!(installer.installs.load(Ordering::SeqCst), 1);
    let servers = host.servers();
    assert_eq!(servers.len(), 1);
    assert_eq!(servers[0]["serverId"], accepted["serverId"]);
    assert_eq!(servers[0]["gamePort"], test_port(25590));
    // Resume is for interrupted jobs only.
    assert_eq!(host.job_action(&id, "resume").0, 409);
}

/// Real creation: latest stable Vanilla through the router with the live
/// installer (verified managed Java and server download), online, console,
/// stop; then a Fabric server on another port, both online together.
#[test]
#[ignore = "downloads Java and server software, then runs two servers"]
fn real_vanilla_and_fabric_creates_run_together() {
    let scratch = tempfile::tempdir().unwrap();
    let java_cache = scratch.path().join("java");
    std::fs::create_dir_all(&java_cache).unwrap();
    let env = Arc::new(WindowsSafeEnv(HostEnvironment {
        java_cache: java_cache.clone(),
    }));
    let temp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(temp.path().join("servers")).unwrap();
    let servers = std::fs::canonicalize(temp.path().join("servers")).unwrap();
    let installer = Arc::new(vesta_control::machine::creates::LiveCreateInstaller::new(
        java_cache, servers,
    ));
    let live =
        Arc::new(vesta_control::machine::creates::LiveCatalogue::open(scratch.path()).unwrap());
    let host = Host::start(temp, env, Some(installer), None, Some(live));
    let (status, catalogue) = host.call("GET", "/v1/catalogue/minecraft", Value::Null, &host.owner);
    assert_eq!(status, 200, "{catalogue}");
    let latest = catalogue["latestStable"].as_str().unwrap().to_owned();

    let mut running = Vec::new();
    for (name, kind) in [("Vanilla Real", "vanilla"), ("Fabric Real", "fabric")] {
        let port = free_port();
        let job = host.create_plan(json!({"kind":"new","name":name,"minecraftVersion":latest,
            "software":{"kind":kind,"build":null,"loaderVersion":null},
            "gamePort":port,"memoryMiB":1024,"eulaAccepted":false}));
        assert_eq!(job["state"], "review", "{job}");
        let id = job["operationId"].as_str().unwrap().to_owned();
        let (status, accepted) = host.create_apply(&job, &format!("real-{kind}"), json!({}));
        assert_eq!(status, 202, "{accepted}");
        let server = accepted["serverId"].as_str().unwrap().to_owned();
        let ready = host.create_wait(&id, Duration::from_secs(900), |j| {
            !matches!(j["state"].as_str(), Some("applying" | "starting"))
        });
        assert_eq!(ready["state"], "ready", "{ready}");
        let (status, started) = host.job_action(&id, "start");
        assert_eq!(status, 202, "{started}");
        let online = host.create_wait(&id, Duration::from_secs(600), |j| j["state"] != "starting");
        if online["state"] != "online" {
            let dir = host.temp.path().join("servers").join(&server);
            eprintln!(
                "launch.toml:\n{}\nlatest.log:\n{}",
                std::fs::read_to_string(dir.join("private/launch.toml")).unwrap_or_default(),
                std::fs::read_to_string(dir.join("game/logs/latest.log")).unwrap_or_default()
            );
        }
        assert_eq!(online["state"], "online", "{online}");
        let software = software_status(&host, &server);
        assert_eq!(software["current"]["software"], kind, "{software}");
        assert_eq!(software["current"]["version"], latest, "{software}");
        let target = if kind == "vanilla" {
            "fabric"
        } else {
            "vanilla"
        };
        let (status, plan) = host.call(
            "POST",
            &format!("/v1/servers/{server}/software/plans"),
            json!({"change":"install","software":target,"version":latest}),
            &host.owner,
        );
        if status != 201 {
            stop_server(
                &host,
                &server,
                &format!("failed-plan-stop-{i}", i = running.len()),
            );
        }
        assert_eq!(status, 201, "{plan}");
        assert_eq!(plan["changes"]["to"]["software"], target, "{plan}");
        assert!(plan["planId"].is_string(), "{plan}");
        running.push(server);
    }
    // Both online together, on distinct ports.
    let servers = host.servers();
    assert_eq!(servers.len(), 2);
    assert!(
        servers.iter().all(|s| s["state"] == "online"),
        "{servers:?}"
    );
    assert_ne!(servers[0]["gamePort"], servers[1]["gamePort"]);
    assert!(servers.iter().any(|s| s["software"]["kind"] == "fabric"));
    for (i, server) in running.iter().enumerate() {
        let data = server_status(&host, server);
        let generation = data["generation"].as_str().unwrap().to_owned();
        let (status, sent) = console_command(
            &host,
            server,
            &generation,
            "say created by Vesta Server",
            &format!("real-create-say-000{i}"),
        );
        assert!((200..300).contains(&status), "{status} {sent}");
        let (status, stopped) = power(
            &host,
            server,
            "stop",
            &generation,
            &format!("real-create-stop-000{i}"),
        );
        assert!((200..300).contains(&status), "{status} {stopped}");
    }
    let until = std::time::Instant::now() + Duration::from_secs(180);
    while !host.servers().iter().all(|s| s["state"] == "stopped") {
        assert!(std::time::Instant::now() < until, "not stopped");
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// Java-style plain drive path: drop a Windows verbatim `\?\C:\` prefix.
fn plain(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    match text.strip_prefix(r"\?\") {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => PathBuf::from(rest),
        _ => path.to_path_buf(),
    }
}

#[test]
fn vanilla_plan_has_no_warnings_and_the_host_accepts_mojang_sha1() {
    let host = create_host(Arc::new(FakeInstaller::default()));
    let job = host.create_plan(new_body("Plain", Some(25600), Some(1024)));
    assert_eq!(job["state"], "review", "{job}");
    assert_eq!(job["review"]["warnings"], json!([]));
    assert_eq!(job["review"]["blockers"], json!([]));
    let (status, accepted) = host.create_apply(&job, "plain-key", json!({}));
    assert_eq!(status, 202, "{accepted}");
    // The automatic acceptance is recorded in the host audit log.
    let id = accepted["operationId"]
        .as_str()
        .unwrap()
        .trim_start_matches("create-");
    let recorded: i64 = host
        .state
        .read(|c| {
            Ok(c.query_row(
                "SELECT count(*) FROM machine_audit WHERE action='create.mojang_sha1_accepted' AND target=?1",
                [format!("import:{id}")],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(recorded, 1);
}

#[test]
fn mojang_sha1_is_accepted_only_when_mojang_publishes_exactly_those_objects() {
    // Match: verified once, accepted by the host, no owner warning.
    let installer = Arc::new(FakeInstaller::default());
    let host = create_host(installer.clone());
    let job = host.create_plan(new_body("Verified", Some(25601), Some(1024)));
    assert_eq!(job["state"], "review", "{job}");
    assert_eq!(job["review"]["warnings"], json!([]));
    assert_eq!(installer.mojang_checks.load(Ordering::SeqCst), 1);

    // Mismatch: the mirror differs from Mojang's own data.
    *installer.mojang.lock().unwrap() = Some("integrity_conflict");
    let job = host.create_plan(new_body("Mismatch", Some(25602), Some(1024)));
    assert_eq!(job["state"], "blocked", "{job}");
    assert_eq!(job["review"]["blockers"], json!(["integrity_conflict"]));
    assert!(job["review"]["digest"].is_null());

    // Unreachable: never silent acceptance, the owner tries again.
    *installer.mojang.lock().unwrap() = Some("provider_unavailable");
    let job = host.create_plan(new_body("Offline", Some(25603), Some(1024)));
    assert_eq!(job["state"], "blocked", "{job}");
    assert_eq!(job["review"]["blockers"], json!(["provider_unavailable"]));
    let (status, error) =
        host.create_apply(&job, "offline-key", json!({"confirmation":"anything"}));
    assert_eq!(
        (status, error["code"].clone()),
        (409, json!("plan_blocked"))
    );
    assert_eq!(installer.mojang_checks.load(Ordering::SeqCst), 3);

    // Purpur's third-party MD5 is never verified against Mojang: the owner
    // acknowledges it instead.
    *installer.mojang.lock().unwrap() = None;
    let mut body = new_body("Purpur", Some(25604), Some(1024));
    body["software"] = json!({"kind":"purpur","build":null,"loaderVersion":null});
    let job = host.create_plan(body);
    assert!(
        job["review"]["warnings"]
            .as_array()
            .unwrap()
            .contains(&json!("legacy_checksum")),
        "{job}"
    );
    assert_eq!(installer.mojang_checks.load(Ordering::SeqCst), 3);
}

#[test]
fn bukkit_without_git_blocks_at_planning_and_with_git_plans_a_managed_jdk() {
    let installer = Arc::new(FakeInstaller::default());
    installer.no_git.store(true, Ordering::SeqCst);
    let host = create_host(installer.clone());
    let mut body = new_body("Bukkit", Some(25610), Some(1024));
    body["software"] = json!({"kind":"bukkit","build":null,"loaderVersion":null});
    let job = host.create_plan(body.clone());
    assert_eq!(job["state"], "blocked", "{job}");
    assert_eq!(job["review"]["blockers"], json!(["requires_git"]));
    assert!(job["review"]["digest"].is_null());
    // Nothing was resolved or installed: it never fails late.
    assert!(job["review"]["summary"]["software"]["version"].is_null());
    assert_eq!(installer.installs.load(Ordering::SeqCst), 0);

    // With git, a source build plans a JDK (Vesta's managed one here).
    installer.no_git.store(false, Ordering::SeqCst);
    let job = host.create_plan(body);
    assert_eq!(job["state"], "review", "{job}");
    assert_eq!(*installer.jdk_plans.lock().unwrap(), vec![true]);
    let runtime = &job["review"]["summary"]["runtime"];
    assert_eq!(runtime["downloadRequired"], true);
    // Plain servers keep the JRE.
    let job = host.create_plan(new_body("Plain", Some(25611), Some(1024)));
    assert_eq!(job["state"], "review", "{job}");
    assert_eq!(*installer.jdk_plans.lock().unwrap(), vec![true, false]);
}

fn modpack_body(name: &str, project: &str, port: u16) -> Value {
    json!({"kind":"modpack","name":name,
        "source":{"kind":"provider","provider":"modrinth","projectId":project,"versionId":"v1"},
        "gamePort":port,"memoryMiB":1024,"eulaAccepted":false})
}
/// A small zip with the given entry names.
fn zip_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
    use std::io::Write;
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, body) in entries {
        zip.start_file(*name, zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(body).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

#[test]
fn provider_modpack_reviews_installs_its_content_and_reaches_online() {
    let installer = Arc::new(FakeInstaller::default());
    let host = create_host(installer.clone());
    let port = free_port();
    // Minecraft version and loader come from the pack, never the client.
    let mut guessed = modpack_body("Adventure", "pack", port);
    guessed["minecraftVersion"] = json!("1.20.1");
    let (status, error) = host.create_start(&host.owner, &guessed);
    assert_eq!(
        (status, error["code"].clone()),
        (400, json!("invalid_request"))
    );

    let job = host.create_plan(modpack_body(" Adventure ", "pack", port));
    assert_eq!(job["state"], "review", "{job}");
    let review = &job["review"];
    assert_eq!(review["blockers"], json!([]));
    assert_eq!(review["warnings"], json!([]));
    let summary = &review["summary"];
    assert_eq!(summary["kind"], "modpack");
    assert_eq!(summary["name"], "Adventure");
    assert_eq!(summary["minecraftVersion"], "26.1");
    assert_eq!(
        summary["software"],
        json!({"kind":"fabric","version":"0.16.9","build":null,"loaderVersion":"0.16.9"})
    );
    assert_eq!(
        summary["pack"],
        json!({"name":"Fixture Pack","provider":"modrinth","projectId":"pack","versionId":"v1",
            "minecraftVersion":"26.1","loader":"fabric","issues":[]})
    );
    assert!(summary["restore"].is_null());
    assert_eq!(summary["runtime"]["automatic"], true);

    let (status, accepted) = host.create_apply(&job, "modpack-key-1", json!({}));
    assert_eq!(status, 202, "{accepted}");
    let id = accepted["operationId"].as_str().unwrap().to_owned();
    let server = accepted["serverId"].as_str().unwrap().to_owned();
    let ready = host.create_wait(&id, Duration::from_secs(60), |j| {
        !matches!(j["state"].as_str(), Some("applying" | "starting"))
    });
    assert_eq!(ready["state"], "ready", "{ready}");
    // Base software once, then the reviewed pack's content, then registration.
    assert_eq!(installer.installs.load(Ordering::SeqCst), 1);
    let installed = installer.pack_installs.lock().unwrap().clone();
    assert_eq!(installed.len(), 1);
    assert_eq!(installed[0].name, "Fixture Pack");
    let game = host.temp.path().join("servers").join(&server).join("game");
    assert_eq!(
        std::fs::read(game.join("config/fixture-pack.txt")).unwrap(),
        b"pack content"
    );
    assert!(
        std::fs::read_to_string(game.join("eula.txt"))
            .unwrap()
            .contains("eula=true")
    );
    let card = host
        .servers()
        .into_iter()
        .find(|s| s["serverId"] == server)
        .unwrap();
    assert_eq!(
        card["software"],
        json!({"kind":"fabric","version":"0.16.9"})
    );
    assert_eq!(card["minecraftVersion"], "26.1");

    let (status, started) = host.job_action(&id, "start");
    assert_eq!(status, 202, "{started}");
    let online = host.create_wait(&id, Duration::from_secs(90), |j| {
        matches!(j["state"].as_str(), Some("online" | "ready" | "failed"))
    });
    assert_eq!(online["state"], "online", "{online}");
    // Stop the fixture game before the host shuts down.
    let data = server_status(&host, &server);
    let generation = data["generation"].as_str().expect("generation").to_owned();
    let (status, stopped) = power(
        &host,
        &server,
        "stop",
        &generation,
        "modpack-lifecycle-stop-0001",
    );
    assert!((200..300).contains(&status), "{status} {stopped}");
    let until = std::time::Instant::now() + Duration::from_secs(60);
    while host
        .servers()
        .iter()
        .any(|s| s["serverId"] == server && s["state"] != "stopped")
    {
        assert!(std::time::Instant::now() < until, "not stopped");
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[test]
fn client_only_and_unreadable_packs_are_blocked() {
    let installer = Arc::new(FakeInstaller::default());
    let host = create_host(installer.clone());
    let job = host.create_plan(modpack_body("Client", "client-only", 25620));
    assert_eq!(job["state"], "blocked", "{job}");
    assert_eq!(job["review"]["blockers"], json!(["pack_client_only"]));
    assert!(job["review"]["digest"].is_null());
    assert_eq!(job["review"]["summary"]["pack"]["name"], "Fixture Pack");

    let job = host.create_plan(modpack_body("Offline", "offline", 25621));
    assert_eq!(job["state"], "blocked", "{job}");
    assert_eq!(job["review"]["blockers"], json!(["provider_unavailable"]));
    assert!(job["review"]["summary"]["pack"]["name"].is_null());
    assert!(installer.pack_installs.lock().unwrap().is_empty());
}

#[test]
fn pack_review_issues_are_surfaced_verbatim() {
    let installer = Arc::new(FakeInstaller::default());
    let host = create_host(installer.clone());
    let job = host.create_plan(modpack_body("Notices", "notices", 25622));
    assert_eq!(job["state"], "review", "{job}");
    assert_eq!(job["review"]["warnings"], json!(["pack_review_warning"]));
    assert_eq!(
        job["review"]["summary"]["pack"]["issues"],
        json!([{"code":"pack_size_warning","message":"pack_size_warning:2048","blocking":false}])
    );
    // The owner must acknowledge the pack notices.
    let (status, error) = host.create_apply(&job, "notice-key", json!({"acknowledgedWarnings":[]}));
    assert_eq!(
        (status, error["code"].clone()),
        (400, json!("warnings_unacknowledged"))
    );

    let job = host.create_plan(modpack_body("Blocking", "blocking", 25623));
    assert_eq!(job["state"], "blocked", "{job}");
    assert_eq!(job["review"]["blockers"], json!(["pack_review_blocked"]));
    assert_eq!(
        job["review"]["summary"]["pack"]["issues"][0],
        json!({"code":"pack_path_invalid","message":"executable_directory: start.sh","blocking":true})
    );
}

#[test]
fn uploaded_packs_are_owner_bound_checked_and_expire() {
    let installer = Arc::new(FakeInstaller::default());
    let host = create_host(installer.clone());
    let pack = zip_bytes(&[
        ("modrinth.index.json", b"{}"),
        ("overrides/config/a.txt", b"a"),
    ]);
    // Owner only, raw octet-stream with a known kind.
    assert_eq!(host.upload(&host.stranger, "modpack", &pack).0, 403);
    assert_eq!(host.upload(&host.owner, "other", &pack).0, 400);
    assert_eq!(host.upload(&host.owner, "modpack", b"").0, 400);
    // A chunk names the range it carries.
    let (_, begun) = host.call(
        "POST",
        "/v1/host/uploads",
        json!({"purpose":"serverCreate","size":pack.len()}),
        &host.owner,
    );
    let (status, _, _) = host.wire().raw(
        "PUT",
        &format!("/v1/host/uploads/{}", begun["uploadId"].as_str().unwrap()),
        &format!(
            "Content-Type: application/octet-stream\r\nAuthorization: {}\r\n",
            host.owner
        ),
        &pack,
    );
    assert_eq!(status, 400);

    let (status, accepted) = host.upload(&host.owner, "modpack", &pack);
    assert_eq!(status, 200, "{accepted}");
    assert_eq!(accepted["complete"], true);
    let upload = accepted["uploadId"].as_str().unwrap().to_owned();
    assert!(accepted["expiresAt"].as_i64().unwrap() > 0);
    let body = |name: &str, port: u16, id: &str| {
        json!({"kind":"modpack","name":name,"source":{"kind":"upload","uploadId":id},
            "gamePort":port,"memoryMiB":1024,"eulaAccepted":false})
    };
    let job = host.create_plan(body("Uploaded", 25630, &upload));
    assert_eq!(job["state"], "review", "{job}");
    let pack_summary = &job["review"]["summary"]["pack"];
    assert_eq!(pack_summary["name"], "Uploaded Pack");
    assert!(pack_summary["provider"].is_null() && pack_summary["projectId"].is_null());
    // Unknown upload ids are refused.
    let (status, _) = host.create_start(
        &host.owner,
        &body("Unknown", 25631, &Uuid::new_v4().to_string()),
    );
    assert_eq!(status, 400);

    // Unsafe archives (traversal) are refused at review.
    let (_, unsafe_upload) = host.upload(
        &host.owner,
        "modpack",
        &zip_bytes(&[("modrinth.index.json", b"{}"), ("../escape.txt", b"x")]),
    );
    let job = host.create_plan(body(
        "Unsafe",
        25632,
        unsafe_upload["uploadId"].as_str().unwrap(),
    ));
    assert_eq!(job["state"], "blocked", "{job}");
    assert_eq!(job["review"]["blockers"], json!(["unsafe_archive"]));
    // Not a zip at all.
    let (_, junk) = host.upload(&host.owner, "modpack", b"not a zip");
    let job = host.create_plan(body("Junk", 25633, junk["uploadId"].as_str().unwrap()));
    assert_eq!(job["review"]["blockers"], json!(["unsafe_archive"]));

    // An upload that expires after review fails apply without registering.
    let reviewed = host.create_plan(body("Expiring", 25634, &upload));
    assert_eq!(reviewed["state"], "review", "{reviewed}");
    host.state
        .write(|c| {
            c.execute("UPDATE machine_create_uploads SET expires_ms=0", [])?;
            Ok(())
        })
        .unwrap();
    let (status, accepted) = host.create_apply(&reviewed, "expiring-key", json!({}));
    assert_eq!(status, 202, "{accepted}");
    let failed = host.create_wait(
        accepted["operationId"].as_str().unwrap(),
        Duration::from_secs(60),
        |j| !matches!(j["state"].as_str(), Some("applying" | "starting")),
    );
    assert_eq!(failed["state"], "failed", "{failed}");
    assert_eq!(failed["error"], "upload_unavailable");
    let server = accepted["serverId"].as_str().unwrap();
    assert!(!host.temp.path().join("servers").join(server).exists());
    assert!(host.servers().iter().all(|s| s["serverId"] != server));
    // Expired uploads cannot be planned again.
    let (status, _) = host.create_start(&host.owner, &body("Again", 25635, &upload));
    assert_eq!(status, 400);
    assert!(installer.pack_installs.lock().unwrap().is_empty());
}

#[test]
fn oversized_uploads_are_refused_before_reading_the_body() {
    use std::io::{BufRead, Write};
    let host = create_host(Arc::new(FakeInstaller::default()));
    // An archive over the cap is refused when it is reserved.
    let (status, error) = host.call(
        "POST",
        "/v1/host/uploads",
        json!({"purpose":"serverCreate","size":vesta_control::machine::imports::jobs::UPLOAD_MAX_BYTES + 1}),
        &host.owner,
    );
    assert_eq!(
        (status, error["code"].clone()),
        (413, json!("request_too_large"))
    );
    // So is a chunk that declares more than a chunk, before its body is read.
    let (_, begun) = host.call(
        "POST",
        "/v1/host/uploads",
        json!({"purpose":"serverCreate","size":uploads_v1::CHUNK_BYTES + 2}),
        &host.owner,
    );
    let mut wire = host.wire();
    write!(
        wire.0.get_mut(),
        "PUT /v1/host/uploads/{} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/octet-stream\r\nContent-Range: bytes 0-{}/{}\r\nAuthorization: {}\r\nContent-Length: {}\r\n\r\n",
        begun["uploadId"].as_str().unwrap(),
        uploads_v1::CHUNK_BYTES,
        uploads_v1::CHUNK_BYTES + 2,
        host.owner,
        uploads_v1::CHUNK_BYTES + 1
    )
    .unwrap();
    wire.0.get_mut().flush().unwrap();
    let mut line = String::new();
    wire.0.read_line(&mut line).unwrap();
    assert!(line.contains(" 413 "), "{line}");
}

#[test]
fn interrupted_create_upload_releases_staging_and_leaves_host_reads_available() {
    use std::io::Write;

    let host = create_host(Arc::new(FakeInstaller::default()));
    let (status, begun) = host.call(
        "POST",
        "/v1/host/uploads",
        json!({"purpose":"serverCreate","size":1024}),
        &host.owner,
    );
    assert_eq!(status, 201, "{begun}");
    let id = begun["uploadId"].as_str().unwrap().to_owned();
    let mut upload = host.wire();
    let mut reads = host.wire();
    write!(
        upload.0.get_mut(),
        "PUT /v1/host/uploads/{id} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/octet-stream\r\nContent-Range: bytes 0-1023/1024\r\nAuthorization: {}\r\nContent-Length: 1024\r\n\r\npartial",
        host.owner,
    ).unwrap();
    upload.0.get_mut().flush().unwrap();

    let staged = host.temp.path().join("servers/.create-uploads");
    let until = std::time::Instant::now() + Duration::from_secs(5);
    while std::fs::read_dir(&staged).map_or(true, |entries| entries.count() == 0) {
        assert!(std::time::Instant::now() < until, "upload never staged");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        reads
            .request("GET", "/v1/host/discovery", Value::Null, None)
            .0,
        200
    );
    drop(upload);

    // What arrived stays staged for a resume, once the dropped chunk ended.
    let path = format!("/v1/host/uploads/{id}");
    let until = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let (status, view) = host.call("GET", &path, Value::Null, &host.owner);
        if (status, view["received"].as_u64()) == (200, Some(7)) {
            break;
        }
        assert!(
            std::time::Instant::now() < until,
            "interrupted chunk never settled: {status} {view}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    // Discarding releases the staging file.
    assert_eq!(host.call("DELETE", &path, Value::Null, &host.owner).0, 204);
    let until = std::time::Instant::now() + Duration::from_secs(5);
    while std::fs::read_dir(&staged).unwrap().count() != 0 {
        assert!(
            std::time::Instant::now() < until,
            "discarded upload left an artifact"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(host.upload(&host.owner, "modpack", b"pack").0, 200);
}

#[test]
fn create_upload_respects_disk_headroom_and_reports_durable_slot_expiry() {
    let low_disk = Host::start(
        tempfile::tempdir().unwrap(),
        Arc::new(FakeEnv {
            space_limit: Some(vesta_control::machine::imports::inspection::SPACE_MARGIN_BYTES),
            ..FakeEnv::default()
        }),
        Some(Arc::new(FakeInstaller::default())),
        None,
        None,
    );
    let (status, error) = low_disk.upload(&low_disk.owner, "modpack", b"pack");
    assert_eq!(status, 503);
    assert_eq!(error["code"], "insufficient_space");
    // The reservation (resumable, discardable) holds no bytes.
    assert!(
        std::fs::read_dir(low_disk.temp.path().join("servers/.create-uploads"))
            .unwrap()
            .all(|entry| entry.unwrap().metadata().unwrap().len() == 0)
    );

    let host = create_host(Arc::new(FakeInstaller::default()));
    for _ in 0..16 {
        assert_eq!(host.upload(&host.owner, "modpack", b"pack").0, 200);
    }
    let mut wire = host.wire();
    let (status, _, _) = wire.raw(
        "POST",
        "/v1/host/uploads",
        &format!(
            "Authorization: {}\r\nContent-Type: application/json\r\n",
            host.owner
        ),
        br#"{"purpose":"serverCreate","size":4}"#,
    );
    assert_eq!(status, 503);
    assert!((86_300..=86_400).contains(&wire.2.unwrap()));
}

#[test]
fn modpack_routes_are_owner_only() {
    let host = create_host(Arc::new(FakeInstaller::default()));
    let (status, value) =
        host.create_start(&host.stranger, &modpack_body("Stranger", "pack", 25640));
    assert_eq!((status, value["code"].clone()), (403, json!("forbidden")));
    // A planned modpack operation is not visible to other devices.
    let job = host.create_plan(modpack_body("Mine", "pack", 25641));
    let id = job["operationId"].as_str().unwrap();
    let (status, _) = host.call(
        "GET",
        &format!("/v1/host/operations/{id}"),
        Value::Null,
        &host.stranger,
    );
    assert_eq!(status, 403);
}

/// An uploaded `.mrpack` with only overrides (nothing to download).
fn mrpack(dependencies: Value, files: Value) -> Vec<u8> {
    let index = serde_json::to_vec(&json!({
        "formatVersion": 1, "game": "minecraft", "versionId": "1.0", "name": "Local Pack",
        "dependencies": dependencies, "files": files,
    }))
    .unwrap();
    zip_bytes(&[
        ("modrinth.index.json", &index),
        ("overrides/config/local-pack.txt", b"from the pack"),
    ])
}
fn upload_body(name: &str, port: u16, upload: &Value) -> Value {
    json!({"kind":"modpack","name":name,"source":{"kind":"upload","uploadId":upload["uploadId"]},
        "gamePort":port,"memoryMiB":1024,"eulaAccepted":false})
}
/// The server's live status from its native summary (`GET /v1/servers/{id}`):
/// `state`, `generation` and `onAgentStart` among others.
fn server_status(host: &Host, server: &str) -> Value {
    let (status, summary) = host.call(
        "GET",
        &format!("/v1/servers/{server}"),
        Value::Null,
        &host.owner,
    );
    assert_eq!(status, 200, "{summary}");
    summary["status"].clone()
}

/// One lifecycle action for the running game (`POST /v1/servers/{id}/power`).
fn power(host: &Host, server: &str, action: &str, generation: &str, key: &str) -> (u16, Value) {
    host.call(
        "POST",
        &format!("/v1/servers/{server}/power"),
        json!({"action":action,"expectedGeneration":generation}),
        &format!("{}\r\nIdempotency-Key: {key}", host.owner),
    )
}

/// One console line for the running game (`POST /v1/servers/{id}/console`).
fn console_command(
    host: &Host,
    server: &str,
    generation: &str,
    line: &str,
    key: &str,
) -> (u16, Value) {
    host.call(
        "POST",
        &format!("/v1/servers/{server}/console"),
        json!({"command":line,"expectedGeneration":generation}),
        &format!("{}\r\nIdempotency-Key: {key}", host.owner),
    )
}

/// The created server's own software status (`GET /v1/servers/{id}/software`).
fn software_status(host: &Host, server: &str) -> Value {
    // Registered servers get their worker on first use (start).
    host.router
        .import_worker(server.parse().unwrap())
        .expect("worker");
    let (status, software) = host.call(
        "GET",
        &format!("/v1/servers/{server}/software"),
        Value::Null,
        &host.owner,
    );
    assert_eq!(status, 200, "{software}");
    let (status, inventory) = host.call(
        "GET",
        &format!("/v1/servers/{server}/content"),
        Value::Null,
        &host.owner,
    );
    assert_eq!(status, 200, "{inventory}");
    assert_eq!(
        inventory["software"], software["current"]["software"],
        "{inventory}"
    );
    software
}

/// Loader-less (Vanilla) and loader packs through the live pack engine: the
/// base software is installed exactly once (by the create), recorded as the
/// server's software, and the pack install adds only the pack's files.
#[test]
fn modpack_creates_install_software_once_for_vanilla_and_loader_packs() {
    let installer = Arc::new(FakeInstaller::default());
    installer.live_packs.store(true, Ordering::SeqCst);
    let host = create_host(installer.clone());
    for (name, dependencies, kind, loader) in [
        ("Plain Pack", json!({"minecraft":"26.1"}), "vanilla", None),
        (
            "Fabric Pack",
            json!({"minecraft":"26.1","fabric-loader":"0.16.9"}),
            "fabric",
            Some("0.16.9"),
        ),
    ] {
        let before = installer.installs.load(Ordering::SeqCst);
        let (status, upload) =
            host.upload(&host.owner, "modpack", &mrpack(dependencies, json!([])));
        assert_eq!(status, 200, "{upload}");
        let job = host.create_plan(upload_body(name, free_port(), &upload));
        assert_eq!(job["state"], "review", "{job}");
        let summary = &job["review"]["summary"];
        assert_eq!(summary["minecraftVersion"], "26.1");
        assert_eq!(summary["software"]["kind"], kind);
        assert_eq!(summary["software"]["loaderVersion"], json!(loader));
        assert_eq!(summary["pack"]["loader"], kind);
        let (status, accepted) = host.create_apply(&job, &format!("once-{kind}"), json!({}));
        assert_eq!(status, 202, "{accepted}");
        let id = accepted["operationId"].as_str().unwrap();
        let ready = host.create_wait(id, Duration::from_secs(120), |j| {
            !matches!(j["state"].as_str(), Some("applying" | "starting"))
        });
        assert_eq!(ready["state"], "ready", "{ready}");
        // One software install per create: the base install, nothing else.
        assert_eq!(installer.installs.load(Ordering::SeqCst), before + 1);
        let server = accepted["serverId"].as_str().unwrap();
        let game = host.temp.path().join("servers").join(server).join("game");
        assert_eq!(
            std::fs::read(game.join("config/local-pack.txt")).unwrap(),
            b"from the pack"
        );
        // The software service recorded the create's install and never
        // activated another one (revision 0, no previous installation).
        let software = software_status(&host, server);
        assert_eq!(software["revision"], "0", "{software}");
        assert!(software["previous"].is_null(), "{software}");
        assert_eq!(software["current"]["software"], kind, "{software}");
        assert_eq!(software["current"]["version"], "26.1", "{software}");
        assert_eq!(
            software["current"]["loaderVersion"],
            json!(loader),
            "{software}"
        );
        let card = host
            .servers()
            .into_iter()
            .find(|s| s["serverId"] == server)
            .unwrap();
        assert_eq!(card["software"]["kind"], kind);
    }
    assert_eq!(installer.pack_installs.lock().unwrap().len(), 2);
}

/// A loader-less pack that lists mods could only run on Vanilla, which cannot
/// load them: refused at planning, never at apply.
#[test]
fn loader_less_packs_with_mods_are_blocked_at_planning() {
    let installer = Arc::new(FakeInstaller::default());
    installer.live_packs.store(true, Ordering::SeqCst);
    let host = create_host(installer.clone());
    let files = json!([{"path":"mods/a.jar","hashes":{"sha1":"a","sha512":"b"},
        "env":{"client":"required","server":"required"},
        "downloads":["https://cdn.modrinth.com/data/x/a.jar"],"fileSize":1}]);
    let (_, upload) = host.upload(
        &host.owner,
        "modpack",
        &mrpack(json!({"minecraft":"26.1"}), files),
    );
    let job = host.create_plan(upload_body("Mods", 25650, &upload));
    assert_eq!(job["state"], "blocked", "{job}");
    assert_eq!(job["review"]["blockers"], json!(["pack_loader_missing"]));
    assert!(job["review"]["digest"].is_null());
    assert_eq!(installer.installs.load(Ordering::SeqCst), 0);
}

/// Cancel while the pack content installs: the live pack install stops at
/// its next safe boundary, the job settles cancelled, nothing is registered
/// and the reservation and destination are released.
#[test]
fn cancel_during_pack_install_releases_everything() {
    let installer = Arc::new(FakeInstaller::default());
    installer.live_packs.store(true, Ordering::SeqCst);
    installer.pack_hold.store(true, Ordering::SeqCst);
    let host = create_host(installer.clone());
    let (_, upload) = host.upload(
        &host.owner,
        "modpack",
        &mrpack(json!({"minecraft":"26.1"}), json!([])),
    );
    let job = host.create_plan(upload_body("Halted", 25651, &upload));
    assert_eq!(job["state"], "review", "{job}");
    let (status, accepted) = host.create_apply(&job, "halted-key", json!({}));
    assert_eq!(status, 202, "{accepted}");
    let id = accepted["operationId"].as_str().unwrap().to_owned();
    let server = accepted["serverId"].as_str().unwrap().to_owned();
    // The base software is installed; the pack install is under way.
    host.create_wait(&id, Duration::from_secs(60), |j| {
        j["phase"] == "installing" && installer.pack_started.load(Ordering::SeqCst)
    });
    assert!(
        host.temp
            .path()
            .join("servers")
            .join(&server)
            .join("game")
            .exists()
    );
    let (status, requested) = host.job_action(&id, "cancel");
    assert_eq!((status, &requested["state"]), (200, &json!("applying")));
    let done = host.create_wait(&id, Duration::from_secs(60), |j| {
        !matches!(j["state"].as_str(), Some("applying" | "starting"))
    });
    assert_eq!(done["state"], "cancelled", "{done}");
    assert!(!host.temp.path().join("servers").join(&server).exists());
    assert!(host.servers().is_empty());
    assert!(installer.pack_installs.lock().unwrap().is_empty());
    // Released: the same name and port plan cleanly again.
    installer.pack_hold.store(false, Ordering::SeqCst);
    let again = host.create_plan(upload_body("Halted", 25651, &upload));
    assert_eq!(again["state"], "review", "{again}");
}

/// A small real Modrinth Fabric server pack ("Smooth Server", Minecraft
/// 1.21.11) created through the router with the live installer and the
/// server's own pack engine, then started until online and stopped.
#[test]
#[ignore = "downloads Java, Fabric and a real Modrinth pack, then runs the server"]
fn real_modrinth_fabric_modpack_create_reaches_online() {
    let scratch = tempfile::tempdir().unwrap();
    let java_cache = scratch.path().join("java");
    std::fs::create_dir_all(&java_cache).unwrap();
    let env = Arc::new(WindowsSafeEnv(HostEnvironment {
        java_cache: java_cache.clone(),
    }));
    let temp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(temp.path().join("servers")).unwrap();
    let servers = std::fs::canonicalize(temp.path().join("servers")).unwrap();
    let installer = Arc::new(vesta_control::machine::creates::LiveCreateInstaller::new(
        java_cache, servers,
    ));
    let live =
        Arc::new(vesta_control::machine::creates::LiveCatalogue::open(scratch.path()).unwrap());
    let host = Host::start(temp, env, Some(installer), None, Some(live));
    let port = free_port();
    let job = host.create_plan(json!({"kind":"modpack","name":"Smooth Real",
        "source":{"kind":"provider","provider":"modrinth","projectId":"NnAGuoCJ","versionId":"sYyD6ODr"},
        "gamePort":port,"memoryMiB":2048,"eulaAccepted":false}));
    assert_eq!(job["state"], "review", "{job}");
    let summary = &job["review"]["summary"];
    assert_eq!(summary["kind"], "modpack");
    assert_eq!(summary["minecraftVersion"], "1.21.11");
    assert_eq!(summary["software"]["kind"], "fabric");
    assert_eq!(summary["pack"]["minecraftVersion"], "1.21.11");
    assert_eq!(summary["pack"]["loader"], "fabric");
    let id = job["operationId"].as_str().unwrap().to_owned();
    let (status, accepted) = host.create_apply(&job, "real-modpack", json!({}));
    assert_eq!(status, 202, "{accepted}");
    let server = accepted["serverId"].as_str().unwrap().to_owned();
    let dir = host.temp.path().join("servers").join(&server);
    let ready = host.create_wait(&id, Duration::from_secs(1800), |j| {
        !matches!(j["state"].as_str(), Some("applying" | "starting"))
    });
    assert_eq!(ready["state"], "ready", "{ready}");
    let mods: Vec<_> = std::fs::read_dir(dir.join("game/mods"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(!mods.is_empty(), "pack mods installed");
    let (status, started) = host.job_action(&id, "start");
    assert_eq!(status, 202, "{started}");
    let online = host.create_wait(&id, Duration::from_secs(600), |j| j["state"] != "starting");
    if online["state"] != "online" {
        eprintln!(
            "launch.toml:\n{}\nlatest.log:\n{}",
            std::fs::read_to_string(dir.join("private/launch.toml")).unwrap_or_default(),
            std::fs::read_to_string(dir.join("game/logs/latest.log")).unwrap_or_default()
        );
    }
    assert_eq!(online["state"], "online", "{online}");
    let card = host
        .servers()
        .into_iter()
        .find(|s| s["serverId"] == server)
        .unwrap();
    assert_eq!(card["software"]["kind"], "fabric");
    let data = server_status(&host, &server);
    let generation = data["generation"].as_str().unwrap().to_owned();
    let (status, stopped) = power(
        &host,
        &server,
        "stop",
        &generation,
        "real-modpack-stop-0001",
    );
    assert!((200..300).contains(&status), "{status} {stopped}");
    let until = std::time::Instant::now() + Duration::from_secs(180);
    while host.servers().iter().any(|s| s["state"] != "stopped") {
        assert!(std::time::Instant::now() < until, "not stopped");
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// The caller's own projection on one server under the host model
/// (the server summary), from the trusted server subject: owners get every
/// grantable capability, server roles exactly their role's grants, and a
/// caller without a role on the server gets 404.
#[test]
fn server_session_projects_the_callers_roles_and_capabilities() {
    use vesta_control::identity::BuiltinRole;
    use vesta_control::machine::owners::{Actor, ServerRole as HostServerRole};
    let host = create_host(Arc::new(FakeInstaller::default()));
    let job = host.create_plan(new_body("Projected", Some(25660), Some(1024)));
    let (status, accepted) = host.create_apply(&job, "projected-key", json!({}));
    assert_eq!(status, 202, "{accepted}");
    let id = accepted["operationId"].as_str().unwrap();
    let ready = host.create_wait(id, Duration::from_secs(60), |j| {
        !matches!(j["state"].as_str(), Some("applying" | "starting"))
    });
    assert_eq!(ready["state"], "ready", "{ready}");
    let server: Uuid = accepted["serverId"].as_str().unwrap().parse().unwrap();
    host.router.import_worker(server).expect("worker");
    let path = format!("/v1/servers/{server}/manage/session");
    let expected = |role: BuiltinRole| -> Vec<String> {
        let mut caps: Vec<String> = role
            .capabilities()
            .iter()
            .filter(|c| !c.local_only())
            .map(|c| c.id().to_owned())
            // Server role management remains available through the Host router.
            .filter(|c| {
                !["devices.", "credentials.", "security."]
                    .iter()
                    .any(|p| c.starts_with(p))
            })
            .filter(|c| c != "access-sources.manage" || role == BuiltinRole::Owner)
            .collect();
        caps.sort();
        caps
    };
    // The old `manage/session` projection is retired; the server summary
    // carries the caller's role and capabilities.
    let (status, gone) = host.call("GET", &path, Value::Null, &host.owner);
    assert_eq!(status, 410, "{gone}");
    let summary_path = format!("/v1/servers/{server}");
    let check_summary = |auth: &str, role: BuiltinRole| {
        let (status, summary) = host.call("GET", &summary_path, Value::Null, auth);
        assert_eq!(status, 200, "{summary}");
        assert_eq!(summary["serverId"], json!(server));
        let mut caps =
            serde_json::from_value::<Vec<String>>(summary["capabilities"].clone()).unwrap();
        caps.sort();
        assert_eq!(caps, expected(role));
        assert!(summary["status"]["readiness"].is_string());
        assert_eq!(
            summary["gamePort"],
            host.state.server(server).unwrap().unwrap().game_port
        );
        assert_eq!(summary["players"], json!({"online":null,"max":null}));
        assert_eq!(summary["pack"]["available"], false);
        if role == BuiltinRole::PackUser {
            assert!(summary.get("backupsConfigured").is_none());
            assert!(summary["pack"].get("mode").is_none());
        } else {
            assert!(summary["backupsConfigured"].is_boolean());
            assert_eq!(summary["pack"]["mode"], "none");
        }
    };
    check_summary(&host.owner, BuiltinRole::Owner);
    let storage_path = format!("/v1/servers/{server}/manage/storage");
    let root = host
        .router
        .imports()
        .unwrap()
        .servers_root()
        .join(server.to_string());
    let folder = root.join("game/world/probe");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("marker"), vec![0; 32]).unwrap();
    host.router.storage.refresh();
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        let (status, reply) = host.call("GET", &storage_path, Value::Null, &host.owner);
        assert_eq!(status, 200, "{reply}");
        if reply["data"]["largest"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry == &json!({"path":"world/probe","bytes":32}))
        {
            assert!(reply["data"]["volume"]["totalBytes"].is_number());
            assert!(reply["data"]["largest"].as_array().unwrap().len() <= 10);
            break;
        }
        assert!(std::time::Instant::now() < deadline, "{reply}");
        std::thread::sleep(Duration::from_millis(150));
    }
    assert_eq!(
        host.call("GET", &storage_path, Value::Null, &host.stranger)
            .0,
        404
    );
    // No role on this server: the server does not exist for this caller.
    let (status, _) = host.call("GET", &summary_path, Value::Null, &host.stranger);
    assert_eq!(status, 404);
    let stranger = host
        .state
        .device(host.devices.1)
        .unwrap()
        .unwrap()
        .account_id;
    for (role, builtin) in [
        (HostServerRole::Admin, BuiltinRole::Administrator),
        (HostServerRole::PackUser, BuiltinRole::PackUser),
    ] {
        let revision = host.state.snapshot().unwrap().revision;
        host.state
            .set_server_role(Actor::LocalRecovery, server, stranger, Some(role), revision)
            .unwrap();
        check_summary(&host.stranger, builtin);
        let (status, reply) = host.call("GET", &storage_path, Value::Null, &host.stranger);
        assert_eq!(
            status,
            if role == HostServerRole::Admin {
                200
            } else {
                403
            },
            "{reply}"
        );
    }
    use vesta_control::machine::roles::{Effect, Override};
    let revision = host.state.snapshot().unwrap().revision;
    host.state
        .set_capability_overrides(
            Actor::LocalRecovery,
            server,
            stranger,
            revision,
            &[
                Override {
                    capability: "status.view".into(),
                    effect: Effect::Deny,
                },
                Override {
                    capability: "public.info".into(),
                    effect: Effect::Deny,
                },
            ],
        )
        .unwrap();
    let (status, restricted) = host.call("GET", &summary_path, Value::Null, &host.stranger);
    assert_eq!(status, 200, "{restricted}");
    assert!(restricted.get("status").is_none());
    assert!(restricted.get("minecraftVersion").is_none());
    assert_eq!(restricted["players"], json!({"online":null,"max":null}));
    assert!(restricted["gamePort"].is_null());
    assert!(restricted["joinAddress"].is_null());
    assert!(restricted["pack"]["available"].is_boolean());

    let previous = host.state.snapshot().unwrap();
    let device = host.state.device(host.devices.1).unwrap().unwrap();
    let stale = vesta_control::worker::ServerSubject {
        host_id: previous.host_id,
        server_id: server,
        account_id: stranger,
        device_id: device.device_id,
        generation: previous.auth_generation,
        issued_at_ms: host.state.now_ms(),
        expires_at_ms: host.state.now_ms() + 30000,
        capabilities: vec!["status.view".into()],
    };
    let (status, users) = host.call(
        "GET",
        &format!("/v1/servers/{server}/manage/users"),
        Value::Null,
        &host.owner,
    );
    assert_eq!(status, 200, "{users}");
    let user = users["data"]["users"]
        .as_array()
        .unwrap()
        .iter()
        .find(|u| u["id"] == stranger.to_string())
        .unwrap();
    let (status, revoked) = host.call(
        "PUT",
        &format!("/v1/servers/{server}/manage/users/{stranger}/roles"),
        json!({"add":[],"remove":["player"],"expected_version":user["version"]}),
        &host.owner,
    );
    assert_eq!(status, 200, "{revoked}");
    assert!(host.state.snapshot().unwrap().auth_generation > previous.auth_generation);
    assert_eq!(
        host.call("GET", &summary_path, Value::Null, &host.stranger)
            .0,
        404
    );
    let (_, cards) = host.call("GET", "/v1/servers", Value::Null, &host.stranger);
    assert_eq!(cards["items"], json!([]));
    assert!(
        host.router
            .owned_handle(server)
            .unwrap()
            .authorize(stale)
            .is_err(),
        "old worker subject survived revocation"
    );
    // The summary takes no POST.
    assert_eq!(
        host.call("POST", &summary_path, json!({}), &host.owner).0,
        405
    );
}

/// A Mojang-style `server.jar` declaring its own version.
fn version_jar(version: &str) -> Vec<u8> {
    zip_bytes(&[(
        "version.json",
        format!("{{\"id\":\"{version}\"}}").as_bytes(),
    )])
}
/// Back up `<dir>/game` into the folder's default repository as a promoted
/// restore point, as the server's backup service does.
fn backup_folder(dir: &Path) -> String {
    use vesta_control::backups::{engine::Engine, ignore::Ignore, store::LocalStore};
    let engine = Engine::new(Box::new(LocalStore::new(dir.join("backups/repository"))));
    engine.init().unwrap();
    engine
        .backup(
            &dir.join("game"),
            &Ignore::parse("").unwrap(),
            &["vesta".into(), "profile=manual".into()],
            None,
        )
        .unwrap()
        .snapshot_id
}
/// A server folder the registry does not know, holding one backup of a
/// Vanilla game (world, properties, its own jar).
fn detached_folder(host: &Host) -> (Uuid, String) {
    let origin = Uuid::new_v4();
    let dir = host.temp.path().join("servers").join(origin.to_string());
    let game = dir.join("game");
    std::fs::create_dir_all(game.join("world/region")).unwrap();
    std::fs::write(game.join("world/level.dat"), b"level").unwrap();
    std::fs::write(
        game.join("world/region/r.0.0.mca"),
        vec![7u8; 3 * 1024 * 1024],
    )
    .unwrap();
    std::fs::write(
        game.join("server.properties"),
        "server-port=25599\nmotd=Old\n",
    )
    .unwrap();
    std::fs::write(game.join("server.jar"), version_jar("26.1")).unwrap();
    let snapshot = backup_folder(&dir);
    (origin, snapshot)
}
fn restore_body(name: &str, source: &str, port: u16) -> Value {
    json!({"kind":"restore","name":name,"source":{"kind":"snapshot","sourceId":source},
        "gamePort":port,"memoryMiB":1024,"eulaAccepted":false})
}
fn restore_sources(host: &Host) -> Vec<Value> {
    let (status, list) = host.call(
        "GET",
        "/v1/catalogue/restore-sources",
        Value::Null,
        &host.owner,
    );
    assert_eq!(status, 200, "{list}");
    list["items"].as_array().unwrap().clone()
}

/// Restore sources are backups of deleted servers and of folders no server
/// owns, never a live server's; a restore plans with the known facts (or
/// warns when unknown), restores the verified snapshot as a new server and
/// keeps the source.
#[test]
fn restore_lists_detached_backups_and_restores_one_as_a_new_server() {
    let host = create_host(Arc::new(FakeInstaller::default()));
    // A live server with its own backup: never a restore source.
    let job = host.create_plan(new_body("Live", Some(25670), Some(1024)));
    let (status, accepted) = host.create_apply(&job, "live-key", json!({}));
    assert_eq!(status, 202, "{accepted}");
    let ready = host.create_wait(
        accepted["operationId"].as_str().unwrap(),
        Duration::from_secs(60),
        |j| !matches!(j["state"].as_str(), Some("applying" | "starting")),
    );
    assert_eq!(ready["state"], "ready", "{ready}");
    let live: Uuid = accepted["serverId"].as_str().unwrap().parse().unwrap();
    let live_dir = host.temp.path().join("servers").join(live.to_string());
    std::fs::write(live_dir.join("game/server.jar"), version_jar("26.1")).unwrap();
    let live_snapshot = backup_folder(&live_dir);
    assert!(restore_sources(&host).is_empty());

    // An unknown folder: listed without facts.
    let (origin, snapshot) = detached_folder(&host);
    let sources = restore_sources(&host);
    assert_eq!(sources.len(), 1, "{sources:?}");
    let detached = sources[0].clone();
    assert_eq!(
        detached["sourceId"],
        format!("{}{snapshot}", origin.simple())
    );
    assert_eq!(detached["label"], "Recovered server");
    assert!(detached["minecraftVersion"].is_null() && detached["software"].is_null());
    assert!(detached["bytes"].as_u64().unwrap() > 3 * 1024 * 1024);
    assert!(detached["createdAt"].as_str().unwrap().ends_with('Z'));

    // Deleting the live server makes its backup a source, with its facts.
    let owner = host
        .state
        .device(host.devices.0)
        .unwrap()
        .unwrap()
        .account_id;
    let mut entry = host.state.server(live).unwrap().unwrap();
    entry.state = vesta_control::machine::registry::ServerState::Deleted;
    let revision = host.state.snapshot().unwrap().revision;
    host.state
        .update_server(
            vesta_control::machine::owners::Actor::Account(owner),
            &entry,
            revision,
        )
        .unwrap();
    let sources = restore_sources(&host);
    let deleted = sources
        .iter()
        .find(|s| s["sourceId"] == format!("{}{live_snapshot}", live.simple()))
        .expect("deleted server's backup")
        .clone();
    assert_eq!(deleted["label"], "Live");
    assert_eq!(deleted["minecraftVersion"], "26.1");
    assert_eq!(
        deleted["software"],
        json!({"kind":"vanilla","version":"26.1"})
    );
    let known = host.create_plan(restore_body(
        "Back",
        deleted["sourceId"].as_str().unwrap(),
        25671,
    ));
    assert_eq!(known["state"], "review", "{known}");
    assert_eq!(known["review"]["warnings"], json!([]));
    assert_eq!(known["review"]["summary"]["software"]["kind"], "vanilla");
    assert_eq!(known["review"]["summary"]["minecraftVersion"], "26.1");
    assert_eq!(
        host.job_action(known["operationId"].as_str().unwrap(), "cancel")
            .0,
        200
    );

    // Restore the unknown folder's backup.
    let job = host.create_plan(restore_body(
        "Restored",
        detached["sourceId"].as_str().unwrap(),
        25672,
    ));
    assert_eq!(job["state"], "review", "{job}");
    let review = &job["review"];
    assert_eq!(review["warnings"], json!(["restore_version_unknown"]));
    assert_eq!(review["summary"]["kind"], "restore");
    assert_eq!(review["summary"]["minecraftVersion"], "");
    assert_eq!(review["summary"]["software"]["kind"], "unknown");
    assert_eq!(
        review["summary"]["restore"],
        json!({"sourceId":detached["sourceId"],"label":"Recovered server","createdAt":detached["createdAt"],"installSoftware":false})
    );
    assert!(review["summary"]["pack"].is_null());
    let (status, error) =
        host.create_apply(&job, "restore-key", json!({"acknowledgedWarnings":[]}));
    assert_eq!(
        (status, error["code"].clone()),
        (400, json!("warnings_unacknowledged"))
    );
    let (status, accepted) = host.create_apply(&job, "restore-key", json!({}));
    assert_eq!(status, 202, "{accepted}");
    let id = accepted["operationId"].as_str().unwrap();
    let ready = host.create_wait(id, Duration::from_secs(60), |j| {
        !matches!(j["state"].as_str(), Some("applying" | "starting"))
    });
    assert_eq!(ready["state"], "ready", "{ready}");
    assert!(ready["error"].is_null(), "{ready}");
    let server = accepted["serverId"].as_str().unwrap();
    let dir = host.temp.path().join("servers").join(server);
    assert_eq!(
        std::fs::read(dir.join("game/world/level.dat")).unwrap(),
        b"level"
    );
    assert_eq!(
        std::fs::read(dir.join("game/world/region/r.0.0.mca"))
            .unwrap()
            .len(),
        3 * 1024 * 1024
    );
    let properties = std::fs::read_to_string(dir.join("game/server.properties")).unwrap();
    assert!(
        properties.contains(&format!("server-port={}", test_port(25672)))
            && properties.contains("motd=Old"),
        "{properties}"
    );
    assert!(
        std::fs::read_to_string(dir.join("game/eula.txt"))
            .unwrap()
            .contains("eula=true")
    );
    let launch = std::fs::read_to_string(dir.join("private/launch.toml")).unwrap();
    assert!(
        launch.contains("server.jar") && launch.contains("nogui"),
        "{launch}"
    );
    assert!(!dir.join("staging").exists());
    let card = host
        .servers()
        .into_iter()
        .find(|s| s["serverId"] == server)
        .unwrap();
    assert_eq!(card["name"], "Restored");
    assert_eq!(card["gamePort"], test_port(25672));
    // The source stays, and is still offered (a backup can be restored again).
    let source_dir = host.temp.path().join("servers").join(origin.to_string());
    assert!(source_dir.join("game/world/level.dat").exists());
    assert!(
        restore_sources(&host)
            .iter()
            .any(|s| s["sourceId"] == detached["sourceId"])
    );
    // The restored server is live: its own backups are never listed.
    let restored: Uuid = server.parse().unwrap();
    backup_folder(&dir);
    let prefix = restored.simple().to_string();
    assert!(
        restore_sources(&host)
            .iter()
            .all(|s| !s["sourceId"].as_str().unwrap().starts_with(&prefix))
    );
}

/// Mark a registered server deleted (its folder and backups remain).
fn delete_server(host: &Host, server: Uuid) {
    let owner = host
        .state
        .device(host.devices.0)
        .unwrap()
        .unwrap()
        .account_id;
    let mut entry = host.state.server(server).unwrap().unwrap();
    entry.state = vesta_control::machine::registry::ServerState::Deleted;
    let revision = host.state.snapshot().unwrap().revision;
    host.state
        .update_server(
            vesta_control::machine::owners::Actor::Account(owner),
            &entry,
            revision,
        )
        .unwrap();
}

/// A server Vesta created keeps its software under `<server>/install`, which
/// its backups do not cover (exactly like the live installer's layout): the
/// game directory alone has no server to run. Restoring such a backup
/// installs the recorded software through the same installer as `new`,
/// publishes the verified snapshot as the game directory and reaches online.
#[test]
fn restore_of_a_created_server_reinstalls_its_software_and_reaches_online() {
    let installer = Arc::new(FakeInstaller::default());
    let host = create_host(installer.clone());
    let job = host.create_plan(new_body("Original", Some(25710), Some(1024)));
    let (status, accepted) = host.create_apply(&job, "original-key", json!({}));
    assert_eq!(status, 202, "{accepted}");
    let ready = host.create_wait(
        accepted["operationId"].as_str().unwrap(),
        Duration::from_secs(60),
        |j| !matches!(j["state"].as_str(), Some("applying" | "starting")),
    );
    assert_eq!(ready["state"], "ready", "{ready}");
    let origin: Uuid = accepted["serverId"].as_str().unwrap().parse().unwrap();
    let dir = host.temp.path().join("servers").join(origin.to_string());
    // The real layout: the software lives in install/, game/ has no jar.
    assert!(dir.join("install/software").is_dir());
    assert!(
        std::fs::read_dir(dir.join("game"))
            .unwrap()
            .flatten()
            .all(|e| !e.file_name().to_string_lossy().ends_with(".jar"))
    );
    std::fs::create_dir_all(dir.join("game/world")).unwrap();
    std::fs::write(dir.join("game/world/level.dat"), b"original world").unwrap();
    std::fs::write(
        dir.join("game/server.properties"),
        "server-port=25710\nmotd=Kept\n",
    )
    .unwrap();
    let snapshot = backup_folder(&dir);
    delete_server(&host, origin);
    let source = restore_sources(&host)
        .into_iter()
        .find(|s| s["sourceId"] == format!("{}{snapshot}", origin.simple()))
        .expect("the deleted server's backup");

    let job = host.create_plan(restore_body(
        "Reborn",
        source["sourceId"].as_str().unwrap(),
        25711,
    ));
    assert_eq!(job["state"], "review", "{job}");
    let summary = &job["review"]["summary"];
    assert_eq!(summary["kind"], "restore");
    assert_eq!(summary["minecraftVersion"], "26.1");
    // The review says exactly what will be installed.
    assert_eq!(
        summary["software"],
        json!({"kind":"vanilla","version":"26.1","build":null,"loaderVersion":null})
    );
    assert_eq!(summary["runtime"]["requiredMajor"], 21);
    assert_eq!(
        summary["restore"],
        json!({"sourceId":source["sourceId"],"label":"Original","createdAt":source["createdAt"],"installSoftware":true})
    );
    let id = job["operationId"].as_str().unwrap().to_owned();
    let (status, accepted) = host.create_apply(&job, "reborn-key", json!({}));
    assert_eq!(status, 202, "{accepted}");
    let ready = host.create_wait(&id, Duration::from_secs(60), |j| {
        !matches!(j["state"].as_str(), Some("applying" | "starting"))
    });
    assert_eq!(ready["state"], "ready", "{ready}");
    assert_eq!(installer.installs.load(Ordering::SeqCst), 2);
    let server = accepted["serverId"].as_str().unwrap().to_owned();
    let dir = host.temp.path().join("servers").join(&server);
    assert!(dir.join("install/software").is_dir());
    assert!(!dir.join("staging").exists());
    assert_eq!(
        std::fs::read(dir.join("game/world/level.dat")).unwrap(),
        b"original world"
    );
    let properties = std::fs::read_to_string(dir.join("game/server.properties")).unwrap();
    assert!(
        properties.contains(&format!("server-port={}", test_port(25711)))
            && properties.contains("motd=Kept"),
        "{properties}"
    );
    assert!(
        std::fs::read_to_string(dir.join("game/eula.txt"))
            .unwrap()
            .contains("eula=true")
    );
    assert_eq!(host.job_action(&id, "start").0, 202);
    let online = host.create_wait(&id, Duration::from_secs(60), |j| j["state"] != "starting");
    assert_eq!(online["state"], "online", "{online}");
    let card = host
        .servers()
        .into_iter()
        .find(|s| s["serverId"] == server.as_str())
        .unwrap();
    assert_eq!(card["software"]["kind"], "vanilla");
    assert_eq!(card["minecraftVersion"], "26.1");
    stop_server(&host, &server, "reborn-stop-0001");
}

/// A snapshot whose stored data no longer verifies is refused: the job fails
/// with `integrity_conflict`, nothing is published or registered.
#[test]
fn corrupted_snapshots_are_refused_before_anything_is_published() {
    let host = create_host(Arc::new(FakeInstaller::default()));
    let (origin, _) = detached_folder(&host);
    let source = restore_sources(&host)[0]["sourceId"]
        .as_str()
        .unwrap()
        .to_owned();
    let job = host.create_plan(restore_body("Damaged", &source, 25680));
    assert_eq!(job["state"], "review", "{job}");
    // Flip the last byte of every stored chunk after the review.
    let chunks = host
        .temp
        .path()
        .join("servers")
        .join(origin.to_string())
        .join("backups/repository/chunks");
    for prefix in std::fs::read_dir(&chunks).unwrap().flatten() {
        for chunk in std::fs::read_dir(prefix.path()).unwrap().flatten() {
            let mut bytes = std::fs::read(chunk.path()).unwrap();
            let last = bytes.len() - 1;
            bytes[last] ^= 0xff;
            std::fs::write(chunk.path(), bytes).unwrap();
        }
    }
    let (status, accepted) = host.create_apply(&job, "damaged-key", json!({}));
    assert_eq!(status, 202, "{accepted}");
    let done = host.create_wait(
        accepted["operationId"].as_str().unwrap(),
        Duration::from_secs(60),
        |j| !matches!(j["state"].as_str(), Some("applying" | "starting")),
    );
    assert_eq!(
        (done["state"].clone(), done["error"].clone()),
        (json!("failed"), json!("integrity_conflict")),
        "{done}"
    );
    let server = accepted["serverId"].as_str().unwrap();
    assert!(!host.temp.path().join("servers").join(server).exists());
    assert!(host.servers().is_empty());
}

/// Restore routes are owner-only; uploaded recovery exports are not a source
/// yet; unknown or malformed sources are refused.
#[test]
fn restore_routes_are_owner_only_and_uploads_are_not_supported_yet() {
    let host = create_host(Arc::new(FakeInstaller::default()));
    detached_folder(&host);
    let source = restore_sources(&host)[0]["sourceId"]
        .as_str()
        .unwrap()
        .to_owned();
    let (status, value) = host.call(
        "GET",
        "/v1/catalogue/restore-sources",
        Value::Null,
        &host.stranger,
    );
    assert_eq!((status, value["code"].clone()), (403, json!("forbidden")));
    let (status, value) = host.create_start(&host.stranger, &restore_body("Mine", &source, 25690));
    assert_eq!((status, value["code"].clone()), (403, json!("forbidden")));
    let job = host.create_plan(restore_body("Mine", &source, 25690));
    let (status, _) = host.call(
        "GET",
        &format!(
            "/v1/host/operations/{}",
            job["operationId"].as_str().unwrap()
        ),
        Value::Null,
        &host.stranger,
    );
    assert_eq!(status, 403);
    // A restore source is a snapshot; an uploaded recovery export is neither a
    // source of `POST /v1/servers` nor an upload purpose.
    let (status, value) = host.create_start(
        &host.owner,
        &json!({"kind":"restore","name":"Up","source":{"kind":"upload","uploadId":Uuid::new_v4()},"gamePort":25691,"memoryMiB":1024}),
    );
    assert_eq!(
        (status, value["code"].clone()),
        (400, json!("invalid_request"))
    );
    assert_eq!(host.upload(&host.owner, "restore", b"PK").0, 400);
    let (status, _) = host.create_start(&host.owner, &restore_body("Bad", "nothex", 25692));
    assert_eq!(status, 400);
    // Well-formed but unknown: planned and blocked.
    let unknown = host.create_plan(restore_body("Gone", &"0".repeat(64), 25693));
    assert_eq!(unknown["state"], "blocked", "{unknown}");
    assert_eq!(
        unknown["review"]["blockers"],
        json!(["restore_source_unavailable"])
    );
}

/// Cancel while the restored server's Java is made available (after the
/// snapshot is staged) releases everything; a restore interrupted by a host
/// restart resumes from a clean destination to exactly one server.
#[test]
fn restore_cancel_and_resume_leave_no_duplicates() {
    let env = fake_env();
    env.java_gate.store(true, Ordering::SeqCst);
    let host = Host::start(
        tempfile::tempdir().unwrap(),
        env.clone(),
        Some(Arc::new(FakeInstaller::default())),
        None,
        None,
    );
    detached_folder(&host);
    let source = restore_sources(&host)[0]["sourceId"]
        .as_str()
        .unwrap()
        .to_owned();
    let job = host.create_plan(restore_body("Paused", &source, 25700));
    let (status, accepted) = host.create_apply(&job, "paused-key", json!({}));
    assert_eq!(status, 202, "{accepted}");
    let id = accepted["operationId"].as_str().unwrap().to_owned();
    let server = accepted["serverId"].as_str().unwrap().to_owned();
    host.create_wait(&id, Duration::from_secs(30), |j| {
        j["phase"] == "downloading_java"
    });
    let (status, requested) = host.job_action(&id, "cancel");
    assert_eq!((status, &requested["state"]), (200, &json!("applying")));
    env.java_gate.store(false, Ordering::SeqCst);
    let done = host.create_wait(&id, Duration::from_secs(30), |j| {
        !matches!(j["state"].as_str(), Some("applying" | "starting"))
    });
    assert_eq!(done["state"], "cancelled", "{done}");
    assert!(!host.temp.path().join("servers").join(&server).exists());
    assert!(host.servers().is_empty());

    // Interrupted by a restart while waiting for Java, then resumed.
    env.java_gate.store(true, Ordering::SeqCst);
    let job = host.create_plan(restore_body("Paused", &source, 25700));
    assert_eq!(job["state"], "review", "{job}");
    let (status, accepted) = host.create_apply(&job, "resume-key", json!({}));
    assert_eq!(status, 202, "{accepted}");
    let id = accepted["operationId"].as_str().unwrap().to_owned();
    host.create_wait(&id, Duration::from_secs(30), |j| {
        j["phase"] == "downloading_java"
    });
    let host = host.restart(fake_env(), Some(Arc::new(FakeInstaller::default())));
    let (_, interrupted) = host.call(
        "GET",
        &format!("/v1/host/operations/{id}"),
        Value::Null,
        &host.owner,
    );
    assert_eq!(interrupted["state"], "interrupted", "{interrupted}");
    let (status, resumed) = host.job_action(&id, "resume");
    assert_eq!(status, 202, "{resumed}");
    let ready = host.create_wait(&id, Duration::from_secs(60), |j| {
        !matches!(j["state"].as_str(), Some("applying" | "starting"))
    });
    assert_eq!(ready["state"], "ready", "{ready}");
    assert!(ready["error"].is_null(), "{ready}");
    let servers = host.servers();
    assert_eq!(servers.len(), 1);
    assert_eq!(servers[0]["serverId"], accepted["serverId"]);
    let dir = host
        .temp
        .path()
        .join("servers")
        .join(accepted["serverId"].as_str().unwrap());
    assert!(dir.join("game/world/level.dat").exists() && !dir.join("staging").exists());
}

/// Stop a running server through its lifecycle route and wait until stopped.
fn stop_server(host: &Host, server: &str, key: &str) {
    let data = server_status(host, server);
    let generation = data["generation"].as_str().unwrap().to_owned();
    let (status, stopped) = power(host, server, "stop", &generation, key);
    assert!((200..300).contains(&status), "{status} {stopped}");
    let until = std::time::Instant::now() + Duration::from_secs(180);
    while host
        .servers()
        .iter()
        .any(|s| s["serverId"] == server && s["state"] != "stopped")
    {
        assert!(std::time::Instant::now() < until, "not stopped");
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// Real restore: create latest stable Vanilla, reach online, stop, back it up
/// into its own repository (the backup engine, as the server's backup service
/// writes it), delete the server through the registry, then restore that
/// backup as a new server through the router and reach online again.
#[test]
#[ignore = "downloads Java and Vanilla, runs the server twice"]
fn real_vanilla_backup_restores_as_a_new_server_and_reaches_online() {
    let scratch = tempfile::tempdir().unwrap();
    let java_cache = scratch.path().join("java");
    std::fs::create_dir_all(&java_cache).unwrap();
    let env = Arc::new(WindowsSafeEnv(HostEnvironment {
        java_cache: java_cache.clone(),
    }));
    let temp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(temp.path().join("servers")).unwrap();
    let servers = std::fs::canonicalize(temp.path().join("servers")).unwrap();
    let installer = Arc::new(vesta_control::machine::creates::LiveCreateInstaller::new(
        java_cache, servers,
    ));
    let live =
        Arc::new(vesta_control::machine::creates::LiveCatalogue::open(scratch.path()).unwrap());
    let host = Host::start(temp, env, Some(installer), None, Some(live));
    let (_, catalogue) = host.call("GET", "/v1/catalogue/minecraft", Value::Null, &host.owner);
    let latest = catalogue["latestStable"].as_str().unwrap().to_owned();
    let job = host.create_plan(
        json!({"kind":"new","name":"Original","minecraftVersion":latest,
        "software":{"kind":"vanilla","build":null,"loaderVersion":null},
        "gamePort":free_port(),"memoryMiB":1024,"eulaAccepted":false}),
    );
    assert_eq!(job["state"], "review", "{job}");
    let id = job["operationId"].as_str().unwrap().to_owned();
    let (status, accepted) = host.create_apply(&job, "real-original", json!({}));
    assert_eq!(status, 202, "{accepted}");
    let original = accepted["serverId"].as_str().unwrap().to_owned();
    let ready = host.create_wait(&id, Duration::from_secs(900), |j| {
        !matches!(j["state"].as_str(), Some("applying" | "starting"))
    });
    assert_eq!(ready["state"], "ready", "{ready}");
    assert_eq!(host.job_action(&id, "start").0, 202);
    let online = host.create_wait(&id, Duration::from_secs(600), |j| j["state"] != "starting");
    assert_eq!(online["state"], "online", "{online}");
    stop_server(&host, &original, "real-original-stop-0001");

    let dir = host.temp.path().join("servers").join(&original);
    assert!(
        dir.join("game/world/level.dat").is_file(),
        "world generated"
    );
    std::fs::write(
        dir.join("game/world/vesta-restore-proof.txt"),
        b"backed-up world",
    )
    .unwrap();
    let snapshot = backup_folder(&dir);
    let origin: Uuid = original.parse().unwrap();
    let owner = host
        .state
        .device(host.devices.0)
        .unwrap()
        .unwrap()
        .account_id;
    let mut entry = host.state.server(origin).unwrap().unwrap();
    entry.state = vesta_control::machine::registry::ServerState::Deleted;
    let revision = host.state.snapshot().unwrap().revision;
    host.state
        .update_server(
            vesta_control::machine::owners::Actor::Account(owner),
            &entry,
            revision,
        )
        .unwrap();

    let sources = restore_sources(&host);
    let source = sources
        .iter()
        .find(|s| s["sourceId"] == format!("{}{snapshot}", origin.simple()))
        .expect("the deleted server's backup")
        .clone();
    assert_eq!(source["label"], "Original");
    assert_eq!(source["minecraftVersion"], latest.as_str());
    let job = host.create_plan(restore_body(
        "Restored Real",
        source["sourceId"].as_str().unwrap(),
        free_port(),
    ));
    assert_eq!(job["state"], "review", "{job}");
    // A created server's software lives outside its backup: the restore
    // installs exactly that software and reviews it exactly like `new`.
    let summary = &job["review"]["summary"];
    assert_eq!(summary["restore"]["installSoftware"], true, "{job}");
    assert_eq!(
        summary["software"],
        json!({"kind":"vanilla","version":latest,"build":null,"loaderVersion":null})
    );
    let new = host.create_plan(
        json!({"kind":"new","name":"Compare","minecraftVersion":latest,
        "software":{"kind":"vanilla","build":null,"loaderVersion":null},
        "gamePort":free_port(),"memoryMiB":1024,"eulaAccepted":false}),
    );
    assert_eq!(job["review"]["warnings"], new["review"]["warnings"]);
    assert_eq!(
        host.job_action(new["operationId"].as_str().unwrap(), "cancel")
            .0,
        200
    );
    let id = job["operationId"].as_str().unwrap().to_owned();
    let (status, accepted) = host.create_apply(&job, "real-restore", json!({}));
    assert_eq!(status, 202, "{accepted}");
    let restored = accepted["serverId"].as_str().unwrap().to_owned();
    let ready = host.create_wait(&id, Duration::from_secs(900), |j| {
        !matches!(j["state"].as_str(), Some("applying" | "starting"))
    });
    assert_eq!(ready["state"], "ready", "{ready}");
    let restored_dir = host.temp.path().join("servers").join(&restored);
    assert_eq!(
        std::fs::read(restored_dir.join("game/world/vesta-restore-proof.txt")).unwrap(),
        b"backed-up world",
        "the backed-up world"
    );
    assert!(restored_dir.join("install").is_dir());
    assert_eq!(host.job_action(&id, "start").0, 202);
    let online = host.create_wait(&id, Duration::from_secs(600), |j| j["state"] != "starting");
    if online["state"] != "online" {
        let dir = host.temp.path().join("servers").join(&restored);
        eprintln!(
            "launch.toml:\n{}\nlatest.log:\n{}",
            std::fs::read_to_string(dir.join("private/launch.toml")).unwrap_or_default(),
            std::fs::read_to_string(dir.join("game/logs/latest.log")).unwrap_or_default()
        );
    }
    assert_eq!(online["state"], "online", "{online}");
    let card = host
        .servers()
        .into_iter()
        .find(|s| s["serverId"] == restored.as_str())
        .unwrap();
    assert_eq!(card["software"]["kind"], "vanilla");
    stop_server(&host, &restored, "real-restore-stop-0001");
}

/// A real loader-less Modrinth pack ("Miami Beach", a server-only map pack
/// for Vanilla 1.21.11, about 94 MB): created on Vanilla with its files, one
/// software install, then online.
#[test]
#[ignore = "downloads Java, Vanilla and a real Modrinth map pack, then runs the server"]
fn real_loader_less_modrinth_pack_creates_on_vanilla_and_reaches_online() {
    let scratch = tempfile::tempdir().unwrap();
    let java_cache = scratch.path().join("java");
    std::fs::create_dir_all(&java_cache).unwrap();
    let env = Arc::new(WindowsSafeEnv(HostEnvironment {
        java_cache: java_cache.clone(),
    }));
    let temp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(temp.path().join("servers")).unwrap();
    let servers = std::fs::canonicalize(temp.path().join("servers")).unwrap();
    let installer = Arc::new(vesta_control::machine::creates::LiveCreateInstaller::new(
        java_cache, servers,
    ));
    let live =
        Arc::new(vesta_control::machine::creates::LiveCatalogue::open(scratch.path()).unwrap());
    let host = Host::start(temp, env, Some(installer), None, Some(live));
    let job = host.create_plan(json!({"kind":"modpack","name":"Beach Real",
        "source":{"kind":"provider","provider":"modrinth","projectId":"IswAxbxA","versionId":"cI7lkHeh"},
        "gamePort":free_port(),"memoryMiB":2048,"eulaAccepted":false}));
    assert_eq!(job["state"], "review", "{job}");
    let summary = &job["review"]["summary"];
    assert_eq!(summary["software"]["kind"], "vanilla");
    assert_eq!(summary["pack"]["loader"], "vanilla");
    assert_eq!(summary["minecraftVersion"], "1.21.11");
    let id = job["operationId"].as_str().unwrap().to_owned();
    let (status, accepted) = host.create_apply(&job, "real-vanilla-pack", json!({}));
    assert_eq!(status, 202, "{accepted}");
    let server = accepted["serverId"].as_str().unwrap().to_owned();
    let ready = host.create_wait(&id, Duration::from_secs(1800), |j| {
        !matches!(j["state"].as_str(), Some("applying" | "starting"))
    });
    assert_eq!(ready["state"], "ready", "{ready}");
    host.router
        .import_worker(server.parse().unwrap())
        .expect("worker");
    let software = software_status(&host, &server);
    assert_eq!(software["revision"], 0, "{software}");
    assert_eq!(software["current"]["software"], "vanilla", "{software}");
    assert_eq!(host.job_action(&id, "start").0, 202);
    let online = host.create_wait(&id, Duration::from_secs(600), |j| j["state"] != "starting");
    if online["state"] != "online" {
        let dir = host.temp.path().join("servers").join(&server);
        eprintln!(
            "latest.log:\n{}",
            std::fs::read_to_string(dir.join("game/logs/latest.log")).unwrap_or_default()
        );
    }
    assert_eq!(online["state"], "online", "{online}");
    stop_server(&host, &server, "real-vanilla-pack-stop-0001");
}

#[test]
fn owners_remove_running_and_stopped_servers_and_replay() {
    for stop_first in [false, true] {
        let host = create_host(Arc::new(FakeInstaller::default()));
        let job = host.create_plan(new_body("Remove me", Some(free_port()), Some(1024)));
        let id = job["operationId"].as_str().unwrap();
        let (status, accepted) = host.create_apply(&job, "remove-create", json!({}));
        assert_eq!(status, 202, "{accepted}");
        let server = accepted["serverId"].as_str().unwrap();
        let ready = host.create_wait(id, Duration::from_secs(120), |j| j["state"] != "applying");
        assert_eq!(ready["state"], "ready", "{ready}");
        assert_eq!(host.job_action(id, "start").0, 202);
        let online = host.create_wait(id, Duration::from_secs(120), |j| j["state"] != "starting");
        assert_eq!(online["state"], "online", "{online}");
        if stop_first {
            let worker = host.router.owned_handle(server.parse().unwrap()).unwrap();
            let device = host
                .state
                .devices(Actor::LocalRecovery)
                .unwrap()
                .into_iter()
                .find(|d| d.device_id == host.devices.0)
                .unwrap();
            let subject = subject(&host.router, &worker, &device)
                .ok()
                .expect("owner subject");
            let network = worker.authorize(subject).unwrap();
            let generation = network
                .runtime()
                .game_snapshot()
                .unwrap()
                .generation
                .unwrap();
            let actor = vesta_control::identity::Subject {
                principal: vesta_control::identity::PrincipalId::parse(
                    &device.account_id.to_string(),
                )
                .unwrap(),
                device: vesta_control::identity::DeviceId::parse(&device.device_id.to_string())
                    .unwrap(),
            };
            network
                .runtime()
                .submit_game(
                    &actor,
                    vesta_control::operations::GameCommand::Stop {
                        expected_generation: generation,
                    },
                    "remove-pre-stop",
                )
                .unwrap();
            let until = std::time::Instant::now() + Duration::from_secs(30);
            while network.runtime().game_snapshot().unwrap().phase
                != vesta_control::operations::ProcessPhase::Stopped
            {
                assert!(std::time::Instant::now() < until);
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        // No body and no typed name: the removal is soft and keyed by a header.
        let path = format!("/v1/servers/{server}");
        let key = Uuid::new_v4();
        let keyed = |auth: &str| format!("{auth}\r\nIdempotency-Key: {key}");
        let (status, missing) = host.call(
            "DELETE",
            &format!("/v1/servers/{}", Uuid::new_v4()),
            Value::Null,
            &host.owner,
        );
        assert_eq!(status, 404, "{missing}");
        assert_eq!(missing["code"], "server_not_found");
        host.state
            .write(|c| {
                c.execute(
                    "UPDATE machine_import_jobs SET state='applying' WHERE server_id=?",
                    [server],
                )?;
                Ok(())
            })
            .unwrap();
        let (status, busy) = host.call("DELETE", &path, Value::Null, &keyed(&host.owner));
        assert_eq!(status, 409, "{busy}");
        assert_eq!(busy["code"], "server_busy");
        host.state
            .write(|c| {
                c.execute(
                    "UPDATE machine_import_jobs SET state='online' WHERE server_id=?",
                    [server],
                )?;
                Ok(())
            })
            .unwrap();
        let stranger = host
            .state
            .devices(Actor::LocalRecovery)
            .unwrap()
            .into_iter()
            .find(|d| d.device_id == host.devices.1)
            .unwrap();
        let owner = host.state.snapshot().unwrap().primary_account_id.unwrap();
        host.router.refresh_server_states();
        for role in [
            None,
            Some(ServerRole::Admin),
            Some(ServerRole::Moderator),
            Some(ServerRole::PackUser),
        ] {
            host.state
                .set_server_role(
                    Actor::Account(owner),
                    server.parse().unwrap(),
                    stranger.account_id,
                    role,
                    host.state.snapshot().unwrap().revision,
                )
                .unwrap();
            let (status, reply) = host.call("DELETE", &path, Value::Null, &keyed(&host.stranger));
            assert_eq!(status, 403, "{reply}");
        }
        let (status, removed) = host.call("DELETE", &path, Value::Null, &keyed(&host.owner));
        assert_eq!(status, 200, "{removed}");
        assert!(host.servers().is_empty());
        let (status, replay) = host.call("DELETE", &path, Value::Null, &keyed(&host.owner));
        assert_eq!(status, 200, "{replay}");
        assert_eq!(removed, replay);
        assert_eq!(
            host.call(
                "GET",
                &format!("/v1/servers/{server}/manage/users"),
                Value::Null,
                &host.owner
            )
            .0,
            404
        );
        vesta_control::machine::removed::restore(
            &host.state,
            &host.temp.path().join("servers"),
            server.parse().unwrap(),
        )
        .unwrap();
        assert_eq!(host.servers().len(), 1);
        assert_eq!(
            host.call(
                "GET",
                &format!("/v1/servers/{server}"),
                Value::Null,
                &host.owner
            )
            .0,
            200
        );
    }
}

#[path = "removal_tests.rs"]
mod removal_tests;

#[path = "storage_tests.rs"]
mod storage_tests;

/// The running game's generation from the v1 summary, once it is running.
fn running_generation(host: &Host, server: &str) -> Option<String> {
    let (status, summary) = host.call(
        "GET",
        &format!("/v1/servers/{server}"),
        Value::Null,
        &host.owner,
    );
    assert_eq!(status, 200, "{summary}");
    (summary["status"]["state"] == "running")
        .then(|| summary["status"]["generation"].as_str().map(str::to_owned))
        .flatten()
}

fn wait_generation(host: &Host, server: &str, not: Option<&str>) -> String {
    let until = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(generation) = running_generation(host, server)
            && Some(generation.as_str()) != not
        {
            return generation;
        }
        assert!(std::time::Instant::now() < until, "game did not start");
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// v1 power: one request per action. A force stop names the game generation
/// the caller saw; after a restart that generation is refused with 412 and the
/// game keeps running. The current one stops it in one request, without any
/// confirmation token, and is audited and tracked as an operation.
#[test]
fn v1_force_stop_is_one_request_bound_to_the_running_generation() {
    let host = create_host(Arc::new(FakeInstaller::default()));
    let job = host.create_plan(new_body("Power", None, Some(1024)));
    let (status, accepted) = host.create_apply(&job, "power-create-key", json!({}));
    assert_eq!(status, 202, "{accepted}");
    let id = accepted["operationId"].as_str().unwrap().to_owned();
    let ready = host.create_wait(&id, Duration::from_secs(60), |j| {
        !matches!(j["state"].as_str(), Some("applying" | "starting"))
    });
    assert_eq!(ready["state"], "ready", "{ready}");
    let server = accepted["serverId"].as_str().unwrap().to_owned();
    let power = format!("/v1/servers/{server}/power");
    let send = |key: &str, body: Value| {
        host.call(
            "POST",
            &power,
            body,
            &format!("{}\r\nIdempotency-Key: {key}", host.owner),
        )
    };

    let (status, started) = send("v1-power-start-0001", json!({"action":"start"}));
    assert_eq!(status, 202, "{started}");
    assert_eq!(started["kind"], "lifecycle.start");
    assert_eq!(
        started["links"]["self"],
        format!(
            "/v1/servers/{server}/operations/{}",
            started["operationId"].as_str().unwrap()
        )
    );
    let first = wait_generation(&host, &server, None);
    // Starting a running game names no generation, so the live one refuses it.
    let (status, problem) = send("v1-power-start-0002", json!({"action":"start"}));
    assert_eq!(
        (status, &problem["code"]),
        (412, &json!("precondition_failed"))
    );

    let (status, restarted) = send(
        "v1-power-restart-01",
        json!({"action":"restart","expectedGeneration":first}),
    );
    assert_eq!(status, 202, "{restarted}");
    let second = wait_generation(&host, &server, Some(&first));

    // The generation from before the restart no longer names the running game.
    let (status, problem) = send(
        "v1-power-kill-stale1",
        json!({"action":"forceStop","expectedGeneration":first}),
    );
    assert_eq!(
        (status, &problem["code"]),
        (412, &json!("precondition_failed")),
        "{problem}"
    );
    assert_eq!(
        running_generation(&host, &server).as_deref(),
        Some(second.as_str())
    );

    let body = json!({"action":"forceStop","expectedGeneration":second});
    let (status, killed) = send("v1-power-kill-00001", body.clone());
    assert_eq!(status, 202, "{killed}");
    assert_eq!(killed["kind"], "lifecycle.kill");
    assert_ne!(killed["state"], "awaiting_confirmation");
    let operation = killed["operationId"].as_str().unwrap().to_owned();
    let until = std::time::Instant::now() + Duration::from_secs(60);
    while card_state(&host, &server) != "stopped" {
        assert!(
            std::time::Instant::now() < until,
            "not stopped: {}",
            card_state(&host, &server)
        );
        std::thread::sleep(Duration::from_millis(250));
    }
    // A lost reply is retried with the same key and body: same operation.
    let (status, replay) = send("v1-power-kill-00001", body);
    assert_eq!((status, &replay["operationId"]), (202, &json!(operation)));
    let (status, problem) = send(
        "v1-power-kill-00001",
        json!({"action":"forceStop","expectedGeneration":first}),
    );
    assert_eq!(
        (status, &problem["code"]),
        (409, &json!("idempotency_conflict"))
    );

    let calls = host.state.destructive_calls(10).unwrap();
    let kills = calls
        .iter()
        .filter(|call| call.action == "lifecycle.kill")
        .map(|call| call.status)
        .collect::<Vec<_>>();
    assert_eq!(kills.len(), 4, "{kills:?}");
    assert!(kills.contains(&Some(412)) && kills.contains(&Some(202)));

    // The operations collection tracks it.
    let operations = format!("/v1/servers/{server}/operations");
    let until = std::time::Instant::now() + Duration::from_secs(30);
    let tracked = loop {
        let (status, tracked) = host.call(
            "GET",
            &format!("{operations}/{operation}"),
            Value::Null,
            &host.owner,
        );
        assert_eq!(status, 200, "{tracked}");
        if tracked["state"] == "succeeded" {
            break tracked;
        }
        assert!(std::time::Instant::now() < until, "{tracked}");
        std::thread::sleep(Duration::from_millis(250));
    };
    assert_eq!(tracked["kind"], "lifecycle.kill");
    assert_eq!(tracked["cancellable"], false);
    assert_eq!(tracked["summary"]["targetGeneration"], second);
    let (status, list) = host.call(
        "GET",
        &format!("{operations}?kind=lifecycle.restart&state=finished"),
        Value::Null,
        &host.owner,
    );
    assert_eq!(status, 200, "{list}");
    assert_eq!(list["items"].as_array().unwrap().len(), 1, "{list}");
    assert_eq!(list["items"][0]["operationId"], restarted["operationId"]);
    let (status, list) = host.call(
        "GET",
        &format!("{operations}?state=active"),
        Value::Null,
        &host.owner,
    );
    assert_eq!((status, &list["items"]), (200, &json!([])), "{list}");
    let (status, page) = host.call(
        "GET",
        &format!("{operations}?limit=1"),
        Value::Null,
        &host.owner,
    );
    assert_eq!(status, 200, "{page}");
    assert_eq!(page["items"][0]["operationId"], started["operationId"]);
    let (status, next) = host.call(
        "GET",
        &format!(
            "{operations}?limit=1&cursor={}",
            page["next"].as_str().unwrap()
        ),
        Value::Null,
        &host.owner,
    );
    assert_eq!(status, 200, "{next}");
    assert_eq!(next["items"][0]["operationId"], restarted["operationId"]);
    // Cancelling finished work changes nothing.
    let (status, cancelled) = host.call(
        "POST",
        &format!("{operations}/{operation}/cancel"),
        Value::Null,
        &host.owner,
    );
    assert_eq!((status, &cancelled["state"]), (200, &json!("succeeded")));
}

/// Software on `/v1`: plan, review, apply exactly the reviewed plan once. The
/// created fixture server is never started; activation only swaps its launch.
#[test]
fn v1_software_plans_apply_once_with_their_digest() {
    use vesta_control::machine::owners::{Actor, ServerRole as HostServerRole};
    let host = create_host(Arc::new(FakeInstaller::default()));
    let job = host.create_plan(new_body("Software", None, Some(1024)));
    let (status, accepted) = host.create_apply(&job, "software-create-key", json!({}));
    assert_eq!(status, 202, "{accepted}");
    let id = accepted["operationId"].as_str().unwrap().to_owned();
    let ready = host.create_wait(&id, Duration::from_secs(60), |j| {
        !matches!(j["state"].as_str(), Some("applying" | "starting"))
    });
    assert_eq!(ready["state"], "ready", "{ready}");
    let server = accepted["serverId"].as_str().unwrap().to_owned();
    let server_id: Uuid = server.parse().unwrap();
    host.router.import_worker(server_id).expect("worker");
    let (_, info) = host.call("GET", "/v1/host", Value::Null, &host.owner);
    assert!(
        info["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("server-software-v1"))
    );
    let base = format!("/v1/servers/{server}/software");
    // Many requests from one peer: back off when the listener limits us.
    let send = |auth: &str, method: &str, path: &str, headers: &str, body: &[u8]| {
        let until = std::time::Instant::now() + Duration::from_secs(65);
        loop {
            let mut wire = host.wire();
            let (status, bytes, _) = wire.raw(
                method,
                path,
                &format!("Authorization: {auth}\r\n{headers}"),
                body,
            );
            if status == 429 && std::time::Instant::now() < until {
                std::thread::sleep(Duration::from_secs(2));
                continue;
            }
            let value = serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null);
            return (status, value, wire.3.clone());
        }
    };
    let audited = |action: &str| {
        host.state
            .destructive_calls(200)
            .unwrap()
            .into_iter()
            .filter(|call| call.action == action)
            .count()
    };

    let (status, view, _) = send(&host.owner, "GET", &base, "", b"");
    assert_eq!(status, 200, "{view}");
    assert_eq!(view["available"], true);
    assert_eq!(view["current"]["software"], "vanilla", "{view}");
    assert_eq!(view["current"]["managed"], true);
    assert!(view["current"]["customJar"].is_null());
    assert_eq!(view["rollbackAvailable"], false);
    let (status, _, headers) = send(&host.owner, "PUT", &base, "", b"");
    assert_eq!(
        (status, &headers["allow"]),
        (405, &http::HeaderValue::from_static("GET"))
    );

    // A jar already in the server folder.
    let game = host
        .router
        .imports()
        .unwrap()
        .servers_root()
        .join(&server)
        .join("game");
    std::fs::write(
        game.join("custom.jar"),
        zip_bytes(&[(
            "META-INF/MANIFEST.MF",
            b"Manifest-Version: 1.0\r\nMain-Class: example.Server\r\n\r\n",
        )]),
    )
    .unwrap();
    let plans = format!("{base}/plans");
    let body = br#"{"change":"customJar","path":"custom.jar"}"#;
    for bad in [
        &br#"{"change":"customJar"}"#[..],
        br#"{"change":"customJar","path":"custom.jar","uploadId":"x"}"#,
        br#"{"change":"rollback","confirm":true}"#,
        br#"{"change":"replace"}"#,
        br#"{"path":"custom.jar"}"#,
    ] {
        let (status, problem, _) = send(&host.owner, "POST", &plans, "", bad);
        assert_eq!(status, 400, "{problem} {}", String::from_utf8_lossy(bad));
    }
    let (status, problem, _) = send(&host.owner, "POST", &plans, "", br#"{"change":"rollback"}"#);
    assert_eq!(
        (status, &problem["code"]),
        (409, &json!("software_previous_unavailable"))
    );
    let (status, plan, headers) = send(&host.owner, "POST", &plans, "", body);
    assert_eq!(status, 201, "{plan}");
    let digest = plan["digest"].as_str().unwrap().to_owned();
    assert_eq!(headers["etag"], format!("\"{digest}\""));
    assert_eq!(plan["change"], "customJar");
    assert_eq!(plan["applicable"], true);
    assert_eq!(plan["details"]["mainClass"], "example.Server");
    assert_eq!(plan["changes"]["from"]["software"], "vanilla");
    assert_eq!(plan["changes"]["to"]["customJar"]["path"], "custom.jar");
    assert!(plan["expiresAt"].as_i64().is_some());
    assert!(!plan.to_string().contains("confirmation"));
    let apply = format!("{plans}/{}/apply", plan["planId"].as_str().unwrap());
    let matching = format!("If-Match: \"{digest}\"\r\n");

    // Missing and stale digests run nothing; both are audited.
    let before = audited("software.apply");
    let (status, problem, headers) = send(&host.owner, "POST", &apply, "", b"");
    assert_eq!(
        (status, &problem["code"]),
        (428, &json!("precondition_required"))
    );
    assert_eq!(headers["content-type"], "application/problem+json");
    let stale = format!("If-Match: \"{}\"\r\n", "0".repeat(64));
    let (status, problem, _) = send(&host.owner, "POST", &apply, &stale, b"");
    assert_eq!(
        (status, &problem["code"]),
        (412, &json!("precondition_failed"))
    );
    assert_eq!(audited("software.apply"), before + 2);
    let (status, _, headers) = send(&host.owner, "GET", &apply, "", b"");
    assert_eq!(
        (status, &headers["allow"]),
        (405, &http::HeaderValue::from_static("POST"))
    );
    let unknown = format!("{plans}/{}/apply", Uuid::new_v4());
    let (status, problem, _) = send(&host.owner, "POST", &unknown, &matching, b"");
    assert_eq!((status, &problem["code"]), (404, &json!("plan_not_found")));
    let (status, _, _) = send(
        &host.owner,
        "POST",
        &apply,
        &matching,
        br#"{"confirm":true}"#,
    );
    assert_eq!(status, 400);

    // A stranger has no such server; a server admin is not the Host owner.
    let (status, problem, _) = send(&host.stranger, "POST", &apply, &matching, b"");
    assert_eq!(
        (status, &problem["code"]),
        (404, &json!("server_not_found"))
    );
    let stranger = host
        .state
        .device(host.devices.1)
        .unwrap()
        .unwrap()
        .account_id;
    let revision = host.state.snapshot().unwrap().revision;
    host.state
        .set_server_role(
            Actor::LocalRecovery,
            server_id,
            stranger,
            Some(HostServerRole::Admin),
            revision,
        )
        .unwrap();
    for (method, path, headers, body) in [
        ("GET", base.as_str(), "", &b""[..]),
        ("POST", plans.as_str(), "", &body[..]),
        ("POST", apply.as_str(), matching.as_str(), b""),
    ] {
        let (status, problem, _) = send(&host.stranger, method, path, headers, body);
        assert_eq!(
            (status, &problem["code"]),
            (403, &json!("management_forbidden")),
            "{method} {path}"
        );
    }

    // A second plan made now goes stale once the first one runs.
    let (status, second, _) = send(&host.owner, "POST", &plans, "", body);
    assert_eq!(status, 201, "{second}");
    let (status, op, headers) = send(&host.owner, "POST", &apply, &matching, b"");
    assert_eq!(status, 202, "{op}");
    let op_id = op["operationId"].as_str().unwrap().to_owned();
    assert!(op_id.starts_with("software-"), "{op}");
    assert_eq!(op["kind"], "software.customJar");
    assert_eq!(
        headers["location"],
        format!("/v1/servers/{server}/operations/{op_id}")
    );
    // Applying again returns the same operation.
    let (status, again, _) = send(&host.owner, "POST", &apply, &matching, b"");
    assert_eq!((status, &again["operationId"]), (202, &json!(op_id)));
    let operation = format!("/v1/servers/{server}/operations/{op_id}");
    let until = std::time::Instant::now() + Duration::from_secs(30);
    let done = loop {
        let (status, value, _) = send(&host.owner, "GET", &operation, "", b"");
        assert_eq!(status, 200, "{value}");
        if !matches!(value["state"].as_str(), Some("queued" | "running")) {
            break value;
        }
        assert!(std::time::Instant::now() < until, "{value}");
        std::thread::sleep(Duration::from_millis(250));
    };
    // This harness's test supervisor refuses to replace a launch, so the
    // switch stops part-way: the server needs a rollback, and the operation
    // says so. (`vesta-control` software tests cover a switch that succeeds.)
    assert_eq!(done["state"], "recovery_required", "{done}");
    assert_eq!(done["recovery"]["choices"], json!(["rollback"]));
    assert_eq!(done["kind"], "software.customJar");
    assert_eq!(
        done["actor"]["principalId"].as_str().map(str::len),
        Some(36)
    );
    let (status, problem, _) = send(&host.owner, "POST", &format!("{operation}/cancel"), "", b"");
    assert_eq!(
        (status, &problem["code"]),
        (409, &json!("operation_not_cancellable"))
    );
    let (status, problem, _) = send(
        &host.owner,
        "POST",
        &format!("{operation}/resolve"),
        "",
        b"{}",
    );
    assert_eq!(
        (status, &problem["code"]),
        (409, &json!("operation_not_recoverable"))
    );
    // A plan made before that is stale; only a rollback can be planned now.
    let second_apply = format!("{plans}/{}/apply", second["planId"].as_str().unwrap());
    let (status, problem, _) = send(
        &host.owner,
        "POST",
        &second_apply,
        &format!("If-Match: \"{}\"\r\n", second["digest"].as_str().unwrap()),
        b"",
    );
    assert_eq!((status, &problem["code"]), (412, &json!("plan_stale")));
    let (status, problem, _) = send(&host.owner, "POST", &plans, "", body);
    assert_eq!(
        (status, &problem["code"]),
        (409, &json!("software_recovery_required"))
    );
    let (status, view, _) = send(&host.owner, "GET", &base, "", b"");
    assert_eq!(status, 200);
    assert_eq!(
        (&view["recoveryRequired"], &view["rollbackAvailable"]),
        (&json!(true), &json!(true)),
        "{view}"
    );
    let (status, rollback, _) = send(&host.owner, "POST", &plans, "", br#"{"change":"rollback"}"#);
    assert_eq!(status, 201, "{rollback}");
    assert_eq!(
        rollback["changes"]["to"]["software"], "vanilla",
        "{rollback}"
    );

    // The operation is in the server's operations collection.
    for query in [
        "kind=software",
        "kind=software.customJar&state=active&actor=me",
    ] {
        let (status, list, _) = send(
            &host.owner,
            "GET",
            &format!("/v1/servers/{server}/operations?{query}"),
            "",
            b"",
        );
        assert_eq!(status, 200, "{list}");
        assert!(
            list["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["operationId"] == op_id),
            "{query}: {list}"
        );
    }
    for query in ["kind=software.rollback", "kind=software&state=finished"] {
        let (status, list, _) = send(
            &host.owner,
            "GET",
            &format!("/v1/servers/{server}/operations?{query}"),
            "",
            b"",
        );
        assert_eq!((status, &list["items"]), (200, &json!([])), "{query}");
    }
    let (status, _, _) = send(
        &host.owner,
        "GET",
        &format!("/v1/servers/{server}/operations?kind=software&state=bogus"),
        "",
        b"",
    );
    assert_eq!(status, 400);
    // Another member cannot read the server's software operations.
    let (status, problem, _) = send(&host.stranger, "GET", &operation, "", b"");
    assert_eq!(
        (status, &problem["code"]),
        (403, &json!("management_forbidden"))
    );
}

/// The client pack on `/v1`: the draft edited with its revision as the
/// validator, a draft file staged through the shared uploads, an install
/// planned, reviewed and applied exactly once, and a release published. The
/// created fixture server is never started.
#[test]
fn v1_pack_draft_uploads_plans_and_releases() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use sha2::{Digest, Sha256};
    use vesta_control::machine::owners::{Actor, ServerRole as HostServerRole};
    let host = create_host(Arc::new(FakeInstaller::default()));
    let job = host.create_plan(new_body("Pack", None, Some(1024)));
    let (status, accepted) = host.create_apply(&job, "pack-create-key-0001", json!({}));
    assert_eq!(status, 202, "{accepted}");
    let id = accepted["operationId"].as_str().unwrap().to_owned();
    let ready = host.create_wait(&id, Duration::from_secs(60), |j| {
        !matches!(j["state"].as_str(), Some("applying" | "starting"))
    });
    assert_eq!(ready["state"], "ready", "{ready}");
    let server = accepted["serverId"].as_str().unwrap().to_owned();
    let server_id: Uuid = server.parse().unwrap();
    host.router.import_worker(server_id).expect("worker");
    let (_, info) = host.call("GET", "/v1/host", Value::Null, &host.owner);
    assert!(
        info["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("server-pack-v1"))
    );
    let root = format!("/v1/servers/{server}");
    let base = format!("{root}/pack");
    // Many requests from one peer: back off when the listener limits us.
    let send = |auth: &str, method: &str, path: &str, headers: &str, body: &[u8]| {
        let until = std::time::Instant::now() + Duration::from_secs(65);
        loop {
            let mut wire = host.wire();
            let (status, bytes, _) = wire.raw(
                method,
                path,
                &format!("Authorization: {auth}\r\n{headers}"),
                body,
            );
            if status == 429 && std::time::Instant::now() < until {
                std::thread::sleep(Duration::from_secs(2));
                continue;
            }
            let value = serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null);
            return (status, value, wire.3.clone());
        }
    };
    let audited = |action: &str| {
        host.state
            .destructive_calls(200)
            .unwrap()
            .into_iter()
            .filter(|call| call.action == action)
            .count()
    };
    let if_match = |tag: &str| format!("If-Match: \"{tag}\"\r\n");

    // The summary, with a strong ETag over its body.
    let (status, summary, headers) = send(&host.owner, "GET", &base, "", b"");
    assert_eq!(status, 200, "{summary}");
    assert_eq!(
        (&summary["status"], &summary["release"]),
        (&json!("unpublished"), &json!("0")),
        "{summary}"
    );
    assert!(summary["clientMode"].is_object(), "{summary}");
    let summary_tag = headers["etag"]
        .to_str()
        .unwrap()
        .trim_matches('"')
        .to_owned();
    let (status, _, headers) = send(&host.owner, "PUT", &base, "", b"");
    assert_eq!(
        (status, &headers["allow"]),
        (405, &http::HeaderValue::from_static("GET, PATCH"))
    );

    // Draft edits name the revision they change.
    let draft_path = format!("{base}/draft");
    let (status, view, _) = send(&host.owner, "GET", &draft_path, "", b"");
    assert_eq!(status, 200, "{view}");
    let r0 = view["draft"]["revision"].as_str().unwrap().to_owned();
    assert!(
        view["draft"]["manifest"]["minecraftVersion"].is_string(),
        "{view}"
    );
    let rename = br#"{"name":"Wire pack"}"#;
    let (status, problem, headers) = send(&host.owner, "PATCH", &draft_path, "", rename);
    assert_eq!(
        (status, &problem["code"]),
        (428, &json!("precondition_required"))
    );
    assert_eq!(headers["content-type"], "application/problem+json");
    let (status, problem, _) = send(&host.owner, "PATCH", &draft_path, &if_match("99"), rename);
    assert_eq!(
        (status, &problem["code"]),
        (412, &json!("precondition_failed"))
    );
    let (status, _, _) = send(
        &host.owner,
        "PATCH",
        &draft_path,
        &if_match(&r0),
        br#"{"bogus":1}"#,
    );
    assert_eq!(status, 400);
    let (status, draft, headers) = send(&host.owner, "PATCH", &draft_path, &if_match(&r0), rename);
    assert_eq!(status, 200, "{draft}");
    assert_eq!(draft["manifest"]["name"], "Wire pack");
    let r1 = draft["revision"].as_str().unwrap().to_owned();
    assert_ne!(r1, r0);
    assert_eq!(headers["etag"], format!("\"{r1}\""));
    // The same change retried returns the first result; another change
    // against the old revision is refused.
    let (status, again, _) = send(&host.owner, "PATCH", &draft_path, &if_match(&r0), rename);
    assert_eq!((status, &again["revision"]), (200, &json!(r1)), "{again}");
    let (status, problem, _) = send(
        &host.owner,
        "PATCH",
        &draft_path,
        &if_match(&r0),
        br#"{"name":"Other"}"#,
    );
    assert_eq!(
        (status, &problem["code"]),
        (412, &json!("precondition_failed"))
    );

    // A draft file through the shared uploads.
    let bytes = br#"{"wire":true}"#;
    let sha = format!("{:x}", Sha256::digest(bytes));
    let begin = json!({"purpose":"packDraftFile","size":bytes.len(),"sha256":sha}).to_string();
    let uploads = format!("{root}/uploads");
    let (status, problem, _) = send(&host.owner, "POST", &uploads, "", begin.as_bytes());
    assert_eq!(
        (status, &problem["code"]),
        (400, &json!("idempotency_key_required"))
    );
    let keyed = "Idempotency-Key: pack-upload-key-0001\r\n";
    let (status, upload, headers) = send(&host.owner, "POST", &uploads, keyed, begin.as_bytes());
    assert_eq!(status, 201, "{upload}");
    let upload_id = upload["uploadId"].as_str().unwrap().to_owned();
    assert!(upload_id.starts_with("pack-"), "{upload}");
    assert_eq!(upload["purpose"], "packDraftFile");
    assert_eq!(upload["received"], 0);
    assert_eq!(headers["location"], format!("{uploads}/{upload_id}"));
    let (status, same, _) = send(&host.owner, "POST", &uploads, keyed, begin.as_bytes());
    assert_eq!((status, &same["uploadId"]), (201, &json!(upload_id)));
    let staged = format!("{uploads}/{upload_id}");
    let range = format!(
        "Content-Range: bytes 0-{}/{}\r\n",
        bytes.len() - 1,
        bytes.len()
    );
    let (status, progress, _) = send(&host.owner, "PUT", &staged, &range, bytes);
    assert_eq!(status, 200, "{progress}");
    assert_eq!(progress["received"], bytes.len());
    let (status, progress, _) = send(&host.owner, "GET", &staged, "", b"");
    assert_eq!((status, &progress["received"]), (200, &json!(bytes.len())));
    let file = format!("{draft_path}/files?root=overrides&path=config%2Fwire.json");
    let attach = json!({"uploadId": upload_id}).to_string();
    let (status, problem, _) = send(&host.owner, "PUT", &file, "", attach.as_bytes());
    assert_eq!(
        (status, &problem["code"]),
        (428, &json!("precondition_required"))
    );
    let (status, draft, _) = send(&host.owner, "PUT", &file, &if_match(&r1), attach.as_bytes());
    assert_eq!(status, 200, "{draft}");
    let r2 = draft["revision"].as_str().unwrap().to_owned();
    // The upload is used up by the write that consumed it.
    let (status, problem, _) = send(&host.owner, "GET", &staged, "", b"");
    assert_eq!(
        (status, &problem["code"]),
        (404, &json!("upload_not_found"))
    );
    let (status, read, _) = send(&host.owner, "GET", &file, "", b"");
    assert_eq!(status, 200, "{read}");
    assert_eq!(read["sha256"], sha);
    assert_eq!(read["contentBase64"], STANDARD.encode(bytes));

    // Plan an install of the draft; nothing changes yet.
    let plans = format!("{base}/plans");
    let body = json!({"source":"draft","revision":r2}).to_string();
    for bad in [
        &br#"{"source":"draft"}"#[..],
        br#"{"source":"bogus"}"#,
        br#"{"revision":"1"}"#,
    ] {
        let (status, problem, _) = send(&host.owner, "POST", &plans, "", bad);
        assert_eq!(status, 400, "{problem} {}", String::from_utf8_lossy(bad));
    }
    let (status, plan, headers) = send(&host.owner, "POST", &plans, "", body.as_bytes());
    assert_eq!(status, 201, "{plan}");
    assert_eq!(plan["applicable"], true, "{plan}");
    assert_eq!(plan["source"]["source"], "draft", "{plan}");
    assert_eq!(plan["runtime"]["software"], "vanilla", "{plan}");
    // The review says what it touches: no software switch, no fresh world.
    assert!(plan["changes"]["software"].is_null(), "{plan}");
    assert_eq!(plan["changes"]["world"], "keep", "{plan}");
    assert_eq!(plan["changes"]["worldsMovedAside"], json!([]), "{plan}");
    assert_eq!(
        plan["changes"]["files"][0]["path"], "config/wire.json",
        "{plan}"
    );
    assert_eq!(plan["changes"]["files"][0]["operation"], "added", "{plan}");
    assert_eq!(plan["choicesRequired"], json!([]), "{plan}");
    let digest = plan["digest"].as_str().unwrap().to_owned();
    assert_eq!(headers["etag"], format!("\"{digest}\""));
    assert!(
        !plan.to_string().to_lowercase().contains("confirmation"),
        "{plan}"
    );
    assert!(plan["expiresAt"].as_i64().is_some(), "{plan}");
    let apply = format!("{plans}/{}/apply", plan["planId"].as_str().unwrap());
    let matching = if_match(&digest);

    let before = audited("pack.install");
    let (status, problem, _) = send(&host.owner, "POST", &apply, "", b"");
    assert_eq!(
        (status, &problem["code"]),
        (428, &json!("precondition_required"))
    );
    let (status, problem, _) = send(&host.owner, "POST", &apply, &if_match(&"0".repeat(64)), b"");
    assert_eq!(
        (status, &problem["code"]),
        (412, &json!("precondition_failed"))
    );
    assert_eq!(audited("pack.install"), before + 2);
    let (status, _, headers) = send(&host.owner, "GET", &apply, "", b"");
    assert_eq!(
        (status, &headers["allow"]),
        (405, &http::HeaderValue::from_static("POST"))
    );
    let unknown = format!("{plans}/{}/apply", Uuid::new_v4());
    let (status, problem, _) = send(&host.owner, "POST", &unknown, &matching, b"");
    assert_eq!((status, &problem["code"]), (404, &json!("plan_not_found")));
    let (status, _, _) = send(
        &host.owner,
        "POST",
        &apply,
        &matching,
        br#"{"confirm":true}"#,
    );
    assert_eq!(status, 400);

    // A stranger has no such server; a viewer may not change the pack.
    let (status, problem, _) = send(&host.stranger, "POST", &apply, &matching, b"");
    assert_eq!(
        (status, &problem["code"]),
        (404, &json!("server_not_found"))
    );
    let stranger = host
        .state
        .device(host.devices.1)
        .unwrap()
        .unwrap()
        .account_id;
    let revision = host.state.snapshot().unwrap().revision;
    host.state
        .set_server_role(
            Actor::LocalRecovery,
            server_id,
            stranger,
            Some(HostServerRole::Viewer),
            revision,
        )
        .unwrap();
    for (method, path, headers, body) in [
        ("GET", draft_path.as_str(), "", &b""[..]),
        (
            "PATCH",
            draft_path.as_str(),
            if_match(&r2).as_str(),
            &rename[..],
        ),
        ("POST", plans.as_str(), "", body.as_bytes()),
        ("POST", apply.as_str(), matching.as_str(), b""),
    ] {
        let (status, problem, _) = send(&host.stranger, method, path, headers, body);
        assert_eq!(
            (status, &problem["code"]),
            (403, &json!("management_forbidden")),
            "{method} {path}"
        );
    }

    // A second plan made now, then the reviewed plan runs once.
    let (status, second, _) = send(&host.owner, "POST", &plans, "", body.as_bytes());
    assert_eq!(status, 201, "{second}");
    let (status, op, headers) = send(&host.owner, "POST", &apply, &matching, b"");
    assert_eq!(status, 202, "{op}");
    let op_id = op["operationId"].as_str().unwrap().to_owned();
    assert!(op_id.starts_with("software-"), "{op}");
    assert_eq!(op["kind"], "software.apply");
    assert_eq!(
        headers["location"],
        format!("/v1/servers/{server}/operations/{op_id}")
    );
    let (status, again, _) = send(&host.owner, "POST", &apply, &matching, b"");
    assert_eq!((status, &again["operationId"]), (202, &json!(op_id)));
    let operation = format!("/v1/servers/{server}/operations/{op_id}");
    let until = std::time::Instant::now() + Duration::from_secs(30);
    let done = loop {
        let (status, value, _) = send(&host.owner, "GET", &operation, "", b"");
        assert_eq!(status, 200, "{value}");
        if !matches!(value["state"].as_str(), Some("queued" | "running")) {
            break value;
        }
        assert!(std::time::Instant::now() < until, "{value}");
        std::thread::sleep(Duration::from_millis(250));
    };
    assert_eq!(done["state"], "succeeded", "{done}");
    assert_eq!(done["kind"], "software.apply");
    let game = host
        .router
        .imports()
        .unwrap()
        .servers_root()
        .join(&server)
        .join("game");
    assert_eq!(
        std::fs::read(game.join("config").join("wire.json")).unwrap(),
        bytes
    );
    // The plan made before the install no longer matches the server.
    let second_apply = format!("{plans}/{}/apply", second["planId"].as_str().unwrap());
    let (status, outcome, _) = send(
        &host.owner,
        "POST",
        &second_apply,
        &if_match(second["digest"].as_str().unwrap()),
        b"",
    );
    assert_eq!((status, &outcome["code"]), (412, &json!("plan_stale")));

    // Publish the reviewed draft.
    let (status, preview, _) = send(
        &host.owner,
        "POST",
        &format!("{base}/preview"),
        "",
        json!({"draftRevision": r2}).to_string().as_bytes(),
    );
    assert_eq!(status, 200, "{preview}");
    let publish = json!({
        "draftRevision": r2,
        "reviewSha256": preview["reviewSha256"],
        "requiredUpdate": false,
    })
    .to_string();
    let releases = format!("{base}/releases");
    let (status, problem, _) = send(&host.owner, "POST", &releases, "", publish.as_bytes());
    assert_eq!(
        (status, &problem["code"]),
        (428, &json!("precondition_required"))
    );
    let published_before = audited("pack.publish");
    let (status, release, _) = send(
        &host.owner,
        "POST",
        &releases,
        &if_match("0"),
        publish.as_bytes(),
    );
    assert_eq!(status, 201, "{release}");
    assert_eq!(release["release"], "1", "{release}");
    assert_eq!(audited("pack.publish"), published_before + 1);
    let (status, history, _) = send(&host.owner, "GET", &releases, "", b"");
    assert_eq!(status, 200, "{history}");
    assert!(
        history["items"].as_array().is_some_and(|i| !i.is_empty()),
        "{history}"
    );
    let (status, summary, headers) = send(&host.owner, "GET", &base, "", b"");
    assert_eq!(status, 200);
    assert_eq!(
        (&summary["status"], &summary["release"]),
        (&json!("published"), &json!("1")),
        "{summary}"
    );
    // The client pack is off, so players are offered nothing yet.
    assert!(summary["offeredRelease"].is_null(), "{summary}");
    // The summary changed, so its old ETag no longer matches.
    let minimum = br#"{"minimumRelease":"1"}"#;
    let (status, problem, _) = send(
        &host.owner,
        "PATCH",
        &base,
        &if_match(&summary_tag),
        minimum,
    );
    assert_eq!(
        (status, &problem["code"]),
        (412, &json!("precondition_failed"))
    );
    let tag = headers["etag"]
        .to_str()
        .unwrap()
        .trim_matches('"')
        .to_owned();
    let (status, summary, headers) = send(&host.owner, "PATCH", &base, &if_match(&tag), minimum);
    assert_eq!(status, 200, "{summary}");
    assert_eq!(summary["minimumRelease"], "1", "{summary}");

    let worker = host.router.import_worker(server_id).unwrap();
    let marker = || worker.event_sample().unwrap().resources["packSync"].clone();
    let before = marker();
    let (status, _, _) = send(
        &host.owner,
        "PATCH",
        &base,
        &if_match(headers["etag"].to_str().unwrap().trim_matches('"')),
        br#"{"clientMode":{"mode":"custom","allowCustomContent":false,"requireUpdate":false}}"#,
    );
    assert_eq!(status, 200);
    assert_ne!(marker(), before);
    let before_sync = marker();
    let nonce = "0".repeat(32);
    let sync = format!("{base}/sync?installed=0&nonce={nonce}");
    let (status, statement, headers) = send(&host.owner, "GET", &sync, "", b"");
    assert_eq!(status, 200, "{statement}");
    assert_eq!(headers["cache-control"], "no-store");
    let payload: Value = serde_json::from_slice(
        &STANDARD
            .decode(statement["payloadBase64"].as_str().unwrap())
            .unwrap(),
    )
    .unwrap();
    assert_eq!(payload["server_id"], server);
    assert_eq!(payload["nonce"], nonce);
    assert_eq!(payload["minimum_revision"], "1");
    assert_eq!(
        marker(),
        before_sync,
        "serving the offer is not a new offer"
    );
    let artifact = format!("{base}/artifact");
    let issue = || {
        let (status, issued, _) = send(&host.owner, "POST", &format!("{base}/ticket"), "", b"");
        assert_eq!(status, 200);
        assert_eq!(issued["artifactUrl"], artifact);
        format!("Bearer {}", issued["ticket"].as_str().unwrap())
    };
    let sha = payload["sha256"].as_str().unwrap();
    let path = |revision: &str| format!("{artifact}?revision={revision}&sha256={sha}");
    let stale = issue();
    let (status, problem, _) = send(&stale, "GET", &path("99"), "", b"");
    assert_eq!(
        (status, &problem["code"]),
        (412, &json!("pack_release_conflict"))
    );
    let ticket = issue();
    let path = path(payload["revision"].as_str().unwrap());
    let mut wire = host.wire();
    let (status, bytes, tag) = wire.raw("GET", &path, &format!("Authorization: {ticket}\r\n"), b"");
    assert_eq!(status, 200);
    assert_eq!(tag.as_deref(), Some(format!("\"{sha}\"").as_str()));
    assert_eq!(format!("{:x}", Sha256::digest(&bytes)), sha);
    assert_eq!(bytes.len().to_string(), payload["size"].as_str().unwrap());
    assert_eq!(send(&ticket, "GET", &path, "", b"").0, 401);
    let wrong_server = path.replace(&server, &Uuid::new_v4().to_string());
    assert_eq!(send(&issue(), "GET", &wrong_server, "", b"").0, 401);
}

/// A small resource pack archive: metadata and one language file.
fn resource_pack_zip() -> Vec<u8> {
    use std::io::Write;
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, bytes) in [
        (
            "pack.mcmeta",
            br#"{"pack":{"pack_format":46,"description":"Wire"}}"#.as_slice(),
        ),
        (
            "assets/wire/lang/en_us.json",
            br#"{"wire":"hello"}"#.as_slice(),
        ),
    ] {
        zip.start_file(name, zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(bytes).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

/// The hosted resource pack on `/v1`, beside the anonymous player download
/// it must not disturb: the draft edited with its revision as validator, an
/// archive staged through the shared uploads, a build operation, an
/// activation planned, reviewed and applied once, and an interrupted
/// activation settled through the operations collection. The created
/// fixture server is never started.
#[test]
fn v1_resource_packs_beside_the_public_download() {
    use sha2::{Digest, Sha256};
    use vesta_control::machine::owners::{Actor, ServerRole as HostServerRole};
    let host = create_host(Arc::new(FakeInstaller::default()));
    let job = host.create_plan(new_body("Packs", None, Some(1024)));
    let (status, accepted) = host.create_apply(&job, "rp-create-key-00001", json!({}));
    assert_eq!(status, 202, "{accepted}");
    let id = accepted["operationId"].as_str().unwrap().to_owned();
    let ready = host.create_wait(&id, Duration::from_secs(60), |j| {
        !matches!(j["state"].as_str(), Some("applying" | "starting"))
    });
    assert_eq!(ready["state"], "ready", "{ready}");
    let server = accepted["serverId"].as_str().unwrap().to_owned();
    let server_id: Uuid = server.parse().unwrap();
    host.router.import_worker(server_id).expect("worker");
    let (_, info) = host.call("GET", "/v1/host", Value::Null, &host.owner);
    assert!(
        info["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("server-resource-packs-v1"))
    );
    let dir = host.router.imports().unwrap().servers_root().join(&server);
    let properties_path = dir.join("game").join("server.properties");
    let root = format!("/v1/servers/{server}");
    let base = format!("{root}/resource-packs");
    // Many requests from one peer: back off when the listener limits us.
    // An empty `auth` sends no credentials at all.
    let send = |auth: &str, method: &str, path: &str, headers: &str, body: &[u8]| {
        let until = std::time::Instant::now() + Duration::from_secs(65);
        let auth = if auth.is_empty() {
            String::new()
        } else {
            format!("Authorization: {auth}\r\n")
        };
        loop {
            let mut wire = host.wire();
            let (status, bytes, _) = wire.raw(method, path, &format!("{auth}{headers}"), body);
            if status == 429 && std::time::Instant::now() < until {
                std::thread::sleep(Duration::from_secs(2));
                continue;
            }
            return (status, bytes, wire.3.clone());
        }
    };
    let json_send = |auth: &str, method: &str, path: &str, headers: &str, body: &[u8]| {
        let (status, bytes, headers) = send(auth, method, path, headers, body);
        let value = serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null);
        (status, value, headers)
    };
    let audited = |action: &str| {
        host.state
            .destructive_calls(200)
            .unwrap()
            .into_iter()
            .filter(|call| call.action == action)
            .count()
    };
    let if_match = |tag: &str| format!("If-Match: \"{tag}\"\r\n");

    // The player download is anonymous and unchanged: no release yet.
    let missing = format!("{base}/{}.zip", "ab".repeat(32));
    let (status, body, headers) = send("", "GET", &missing, "", b"");
    assert_eq!(status, 404, "{}", String::from_utf8_lossy(&body));
    assert_ne!(headers["content-type"], "application/problem+json");
    // The management routes beside it need a session.
    let draft_path = format!("{base}/draft");
    for path in [base.as_str(), draft_path.as_str()] {
        let (status, _, _) = send("", "GET", path, "", b"");
        assert_eq!(status, 401, "{path}");
    }

    // The summary, with a strong ETag over its body.
    let (status, summary, headers) = json_send(&host.owner, "GET", &base, "", b"");
    assert_eq!(status, 200, "{summary}");
    assert_eq!(summary["configured"], false, "{summary}");
    assert!(summary["active"].is_null() && summary["latestBuild"].is_null());
    assert!(headers["etag"].to_str().unwrap().starts_with('"'));
    let (status, _, headers) = json_send(&host.owner, "POST", &base, "", b"");
    assert_eq!(
        (status, &headers["allow"]),
        (405, &http::HeaderValue::from_static("GET"))
    );

    // The draft names its revision.
    let (status, draft, headers) = json_send(&host.owner, "GET", &draft_path, "", b"");
    assert_eq!(status, 200, "{draft}");
    let r0 = draft["revision"].as_str().unwrap().to_owned();
    assert_eq!(headers["etag"], format!("\"{r0}\""));
    assert!(draft["settings"].is_null(), "{draft}");

    // An archive through the shared uploads.
    let archive = resource_pack_zip();
    let sha = format!("{:x}", Sha256::digest(&archive));
    let uploads = format!("{root}/uploads");
    let begin = json!({"purpose":"resourcePack","size":archive.len(),"sha256":sha}).to_string();
    let (status, problem, _) = json_send(&host.owner, "POST", &uploads, "", begin.as_bytes());
    assert_eq!(
        (status, &problem["code"]),
        (400, &json!("idempotency_key_required"))
    );
    let keyed = "Idempotency-Key: rp-upload-key-00001\r\n";
    let (status, upload, headers) =
        json_send(&host.owner, "POST", &uploads, keyed, begin.as_bytes());
    assert_eq!(status, 201, "{upload}");
    let upload_id = upload["uploadId"].as_str().unwrap().to_owned();
    assert!(upload_id.starts_with("rp-"), "{upload}");
    assert_eq!(
        (&upload["purpose"], &upload["received"]),
        (&json!("resourcePack"), &json!(0))
    );
    assert_eq!(headers["location"], format!("{uploads}/{upload_id}"));
    let (status, same, _) = json_send(&host.owner, "POST", &uploads, keyed, begin.as_bytes());
    assert_eq!((status, &same["uploadId"]), (201, &json!(upload_id)));
    let staged = format!("{uploads}/{upload_id}");
    let range = format!(
        "Content-Range: bytes 0-{}/{}\r\n",
        archive.len() - 1,
        archive.len()
    );
    let (status, progress, _) = json_send(&host.owner, "PUT", &staged, &range, &archive);
    assert_eq!(status, 200, "{progress}");
    assert_eq!(progress["received"], archive.len());
    // Another device of the same account cannot see it.
    let (status, problem, _) = json_send(&host.stranger, "GET", &staged, "", b"");
    assert_eq!(status, 404, "{problem}");

    // The first edit names every member; the layer takes the upload.
    let settings = json!({
        "publicOrigin": "https://packs.example.invalid",
        "minecraftVersion": "26.1",
        "format": {"major": 46, "minor": 0},
        "description": "Wire pack",
        "required": false,
        "prompt": "",
        "layers": [{"id": "base", "source": {"type": "upload", "uploadId": upload_id}}],
    })
    .to_string();
    let (status, problem, _) =
        json_send(&host.owner, "PATCH", &draft_path, "", settings.as_bytes());
    assert_eq!(
        (status, &problem["code"]),
        (428, &json!("precondition_required"))
    );
    assert_eq!(problem["type"], "urn:vesta:problem:precondition_required");
    let (status, problem, _) = json_send(
        &host.owner,
        "PATCH",
        &draft_path,
        &if_match("99"),
        settings.as_bytes(),
    );
    assert_eq!(
        (status, &problem["code"]),
        (412, &json!("precondition_failed"))
    );
    let (status, _, _) = json_send(
        &host.owner,
        "PATCH",
        &draft_path,
        &if_match(&r0),
        br#"{"description":"Only this"}"#,
    );
    assert_eq!(status, 400, "a first edit needs every member");
    let (status, draft, headers) = json_send(
        &host.owner,
        "PATCH",
        &draft_path,
        &if_match(&r0),
        settings.as_bytes(),
    );
    assert_eq!(status, 200, "{draft}");
    let r1 = draft["revision"].as_str().unwrap().to_owned();
    assert_ne!(r1, r0);
    assert_eq!(headers["etag"], format!("\"{r1}\""));
    assert_eq!(
        draft["settings"]["layers"][0]["source"],
        json!({"type": "upload", "sha256": sha}),
        "{draft}"
    );
    // The upload was used up; the same request again replays.
    let (status, problem, _) = json_send(&host.owner, "GET", &staged, "", b"");
    assert_eq!(
        (status, &problem["code"]),
        (404, &json!("upload_not_found"))
    );
    let (status, again, _) = json_send(
        &host.owner,
        "PATCH",
        &draft_path,
        &if_match(&r0),
        settings.as_bytes(),
    );
    assert_eq!((status, &again["revision"]), (200, &json!(r1)), "{again}");
    let (status, problem, _) = json_send(
        &host.owner,
        "PATCH",
        &draft_path,
        &if_match(&r0),
        br#"{"description":"Other"}"#,
    );
    assert_eq!(
        (status, &problem["code"]),
        (412, &json!("precondition_failed"))
    );

    // Build: an operation in the collection.
    let builds = format!("{base}/builds");
    let (status, problem, _) = json_send(&host.owner, "POST", &builds, "", b"");
    assert_eq!(
        (status, &problem["code"]),
        (428, &json!("precondition_required"))
    );
    let (status, problem, _) = json_send(&host.owner, "POST", &builds, &if_match(&r1), b"");
    assert_eq!(
        (status, &problem["code"]),
        (400, &json!("idempotency_key_required"))
    );
    let build_key = format!("{}Idempotency-Key: rp-build-key-000001\r\n", if_match(&r1));
    let (status, op, headers) = json_send(&host.owner, "POST", &builds, &build_key, b"");
    assert_eq!(status, 202, "{op}");
    let op_id = op["operationId"].as_str().unwrap().to_owned();
    assert!(op_id.starts_with("resource-pack-build-"), "{op}");
    assert_eq!(op["kind"], "resourcePack.build");
    let operation = format!("{root}/operations/{op_id}");
    assert_eq!(headers["location"], operation);
    let (status, same, _) = json_send(&host.owner, "POST", &builds, &build_key, b"");
    assert_eq!((status, &same["operationId"]), (202, &json!(op_id)));
    let until = std::time::Instant::now() + Duration::from_secs(30);
    let built = loop {
        let (status, value, _) = json_send(&host.owner, "GET", &operation, "", b"");
        assert_eq!(status, 200, "{value}");
        if !matches!(value["state"].as_str(), Some("queued" | "running")) {
            break value;
        }
        assert!(std::time::Instant::now() < until, "{value}");
        std::thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(built["state"], "succeeded", "{built}");
    let release = built["result"]["release"].clone();
    let release_id = release["releaseId"].as_str().unwrap().to_owned();
    let release_sha = release["sha256"].as_str().unwrap().to_owned();
    // Players are sent the public path behind the configured origin.
    assert_eq!(
        release["url"],
        format!("https://packs.example.invalid{base}/{release_sha}.zip"),
        "{release}"
    );
    assert!(release.get("artifactName").is_none(), "{release}");
    let (status, list, _) = json_send(
        &host.owner,
        "GET",
        &format!("{root}/operations?kind=resourcePack&state=finished"),
        "",
        b"",
    );
    assert_eq!(status, 200, "{list}");
    assert_eq!(list["items"][0]["operationId"], json!(op_id), "{list}");
    let (status, _, _) = json_send(&host.owner, "POST", &format!("{operation}/cancel"), "", b"");
    assert_eq!(status, 200, "a finished build has nothing to stop");

    // Players are served activated releases only, as before.
    let public = format!("{base}/{release_sha}.zip");
    let (status, _, _) = send("", "GET", &public, "", b"");
    assert_eq!(status, 404);

    // A pack set up outside Vesta: the plan says applying takes it over.
    let original = std::fs::read_to_string(&properties_path).unwrap();
    let external = "https://elsewhere.invalid/theirs.zip";
    let with_external = original
        .lines()
        .filter(|l| !l.starts_with("resource-pack="))
        .chain([format!("resource-pack={external}").as_str()])
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    std::fs::write(&properties_path, &with_external).unwrap();
    let plans = format!("{base}/plans");
    let body = json!({"releaseId": release_id}).to_string();
    let (status, _, _) = json_send(&host.owner, "POST", &plans, "", br#"{"release":"x"}"#);
    assert_eq!(status, 400);
    let (status, plan, headers) = json_send(&host.owner, "POST", &plans, "", body.as_bytes());
    assert_eq!(status, 201, "{plan}");
    let digest = plan["digest"].as_str().unwrap().to_owned();
    assert_eq!(headers["etag"], format!("\"{digest}\""));
    assert_eq!(plan["changes"]["takesOverExternalPack"], true, "{plan}");
    assert_eq!(plan["changes"]["previousPackUrl"], external, "{plan}");
    assert_eq!(
        plan["changes"]["properties"]["resource-pack"], release["url"],
        "{plan}"
    );
    assert!(
        !plan.to_string().to_lowercase().contains("confirmation"),
        "{plan}"
    );
    let apply = format!("{plans}/{}/apply", plan["planId"].as_str().unwrap());
    let matching = if_match(&digest);

    let before = audited("resource_pack.apply");
    let (status, problem, _) = json_send(&host.owner, "POST", &apply, "", b"");
    assert_eq!(
        (status, &problem["code"]),
        (428, &json!("precondition_required"))
    );
    let (status, problem, _) =
        json_send(&host.owner, "POST", &apply, &if_match(&"0".repeat(64)), b"");
    assert_eq!(
        (status, &problem["code"]),
        (412, &json!("precondition_failed"))
    );
    assert_eq!(audited("resource_pack.apply"), before + 2);
    let (status, _, headers) = json_send(&host.owner, "GET", &apply, "", b"");
    assert_eq!(
        (status, &headers["allow"]),
        (405, &http::HeaderValue::from_static("POST"))
    );
    let unknown = format!("{plans}/{}/apply", "0".repeat(32));
    let (status, problem, _) = json_send(&host.owner, "POST", &unknown, &matching, b"");
    assert_eq!((status, &problem["code"]), (404, &json!("plan_not_found")));

    // A stranger has no such server; a server admin is not the Host owner.
    let (status, problem, _) = json_send(&host.stranger, "POST", &apply, &matching, b"");
    assert_eq!(
        (status, &problem["code"]),
        (404, &json!("server_not_found"))
    );
    let stranger = host
        .state
        .device(host.devices.1)
        .unwrap()
        .unwrap()
        .account_id;
    let revision = host.state.snapshot().unwrap().revision;
    host.state
        .set_server_role(
            Actor::LocalRecovery,
            server_id,
            stranger,
            Some(HostServerRole::Admin),
            revision,
        )
        .unwrap();
    for (method, path, headers, body) in [
        ("GET", base.as_str(), "", &b""[..]),
        ("GET", draft_path.as_str(), "", &b""[..]),
        (
            "PATCH",
            draft_path.as_str(),
            if_match(&r1).as_str(),
            br#"{"description":"x"}"#,
        ),
        ("POST", builds.as_str(), build_key.as_str(), b""),
        ("POST", plans.as_str(), "", body.as_bytes()),
        ("POST", apply.as_str(), matching.as_str(), b""),
        ("POST", uploads.as_str(), keyed, begin.as_bytes()),
    ] {
        let (status, problem, _) = json_send(&host.stranger, method, path, headers, body);
        assert_eq!(
            (status, &problem["code"]),
            (403, &json!("management_forbidden")),
            "{method} {path}"
        );
    }
    // A plan made, then the properties change under it: stale, nothing written.
    let (status, stale, _) = json_send(&host.owner, "POST", &plans, "", body.as_bytes());
    assert_eq!(status, 201, "{stale}");
    std::fs::write(
        &properties_path,
        format!("{with_external}# changed by hand\n"),
    )
    .unwrap();
    let stale_apply = format!("{plans}/{}/apply", stale["planId"].as_str().unwrap());
    let (status, problem, _) = json_send(
        &host.owner,
        "POST",
        &stale_apply,
        &if_match(stale["digest"].as_str().unwrap()),
        b"",
    );
    assert_eq!((status, &problem["code"]), (412, &json!("plan_stale")));
    let (_, summary, _) = json_send(&host.owner, "GET", &base, "", b"");
    assert!(summary["activationOperationId"].is_null(), "{summary}");
    // So is the first plan now; review again and apply exactly once.
    let (status, problem, _) = json_send(&host.owner, "POST", &apply, &matching, b"");
    assert_eq!((status, &problem["code"]), (412, &json!("plan_stale")));
    let (status, plan, _) = json_send(&host.owner, "POST", &plans, "", body.as_bytes());
    assert_eq!(status, 201, "{plan}");
    let apply = format!("{plans}/{}/apply", plan["planId"].as_str().unwrap());
    let matching = if_match(plan["digest"].as_str().unwrap());
    let (status, applied, _) = json_send(&host.owner, "POST", &apply, &matching, b"");
    assert_eq!(status, 200, "{applied}");
    assert_eq!(applied["release"]["releaseId"], json!(release_id));
    assert_eq!(applied["restartNeeded"], true);
    let written = std::fs::read_to_string(&properties_path).unwrap();
    assert!(
        written.contains(&format!(
            "resource-pack-sha1={}",
            release["sha1"].as_str().unwrap()
        )),
        "{written}"
    );
    assert!(written.contains("# changed by hand"), "{written}");
    let (status, again, _) = json_send(&host.owner, "POST", &apply, &matching, b"");
    assert_eq!(
        (status, &again["release"]["releaseId"]),
        (200, &json!(release_id))
    );
    assert_eq!(std::fs::read_to_string(&properties_path).unwrap(), written);
    let (_, summary, _) = json_send(&host.owner, "GET", &base, "", b"");
    assert_eq!(
        summary["active"]["releaseId"],
        json!(release_id),
        "{summary}"
    );

    // The activated pack downloads anonymously, exactly as the old flow
    // serves it, beside the authenticated routes.
    let (status, bytes, headers) = send("", "GET", &public, "", b"");
    assert_eq!(status, 200);
    assert_eq!(format!("{:x}", Sha256::digest(&bytes)), release_sha);
    assert_eq!(headers["content-type"], "application/zip");
    assert_eq!(headers["content-length"], bytes.len().to_string().as_str());
    assert_eq!(
        headers["cache-control"],
        "public, max-age=31536000, immutable"
    );
    assert_eq!(headers["etag"], format!("\"{release_sha}\""));
    assert_eq!(headers["x-content-type-options"], "nosniff");
    let (status, _, _) = send("", "GET", &draft_path, "", b"");
    assert_eq!(status, 401);
    // A session is not needed and changes nothing; nor does another
    // server's role.
    let (status, signed_bytes, _) = send(&host.owner, "GET", &public, "", b"");
    assert_eq!((status, &signed_bytes), (200, &bytes));
    let (status, other_bytes, _) = send(&host.stranger, "GET", &public, "", b"");
    assert_eq!((status, &other_bytes), (200, &bytes));
    assert_eq!(summary["latestBuild"]["operationId"], json!(op_id));

    // An activation that ended neither before nor after: recovery through
    // the operations collection.
    let db = walk_for(&dir, "vesta-state.db").expect("server state database");
    let connection = rusqlite::Connection::open(&db).unwrap();
    connection.busy_timeout(Duration::from_secs(10)).unwrap();
    let release_body: String = connection
        .query_row(
            "SELECT body FROM hosted_pack_releases WHERE id=?",
            [&release_id],
            |r| r.get(0),
        )
        .unwrap();
    let pending = json!({
        "release": serde_json::from_str::<Value>(&release_body).unwrap(),
        "before": "0".repeat(64),
        "after": "1".repeat(64),
        "principal": "someone",
        "device": "somewhere",
        "key": "interrupted",
        "digest": "2".repeat(64),
        "started_at_ms": 7,
    });
    connection
        .execute(
            "UPDATE hosted_pack_state SET pending=?,recovery=1 WHERE singleton=1",
            [pending.to_string()],
        )
        .unwrap();
    drop(connection);
    let (_, summary, _) = json_send(&host.owner, "GET", &base, "", b"");
    assert_eq!(summary["recoveryRequired"], true, "{summary}");
    let activation = summary["activationOperationId"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(activation.starts_with("resource-pack-activation-"));
    let (status, list, _) = json_send(
        &host.owner,
        "GET",
        &format!("{root}/operations?kind=resourcePack.activate&state=recovery_required"),
        "",
        b"",
    );
    assert_eq!(status, 200, "{list}");
    let op = list["items"][0].clone();
    assert_eq!(op["operationId"], json!(activation), "{list}");
    assert_eq!(op["recovery"]["choices"], json!(["keepCurrent"]));
    let current = format!(
        "{:x}",
        Sha256::digest(std::fs::read(&properties_path).unwrap())
    );
    assert_eq!(op["recovery"]["propertiesSha256"], json!(current), "{op}");
    // No new activation while this one is unsettled.
    let (status, plan, _) = json_send(&host.owner, "POST", &plans, "", body.as_bytes());
    assert_eq!(status, 201, "{plan}");
    let (status, problem, _) = json_send(
        &host.owner,
        "POST",
        &format!("{plans}/{}/apply", plan["planId"].as_str().unwrap()),
        &if_match(plan["digest"].as_str().unwrap()),
        b"",
    );
    assert_eq!(
        (status, &problem["code"]),
        (409, &json!("resource_pack_recovery_required"))
    );
    let resolve = format!("{root}/operations/{activation}/resolve");
    let (status, problem, _) = json_send(
        &host.owner,
        "POST",
        &format!("{root}/operations/{activation}/cancel"),
        "",
        b"",
    );
    assert_eq!(
        (status, &problem["code"]),
        (409, &json!("operation_not_cancellable"))
    );
    for bad in [
        json!({"choice": "rollback", "propertiesSha256": current}),
        json!({"choice": "keepCurrent"}),
    ] {
        let (status, _, _) = json_send(
            &host.owner,
            "POST",
            &resolve,
            "",
            bad.to_string().as_bytes(),
        );
        assert_eq!(status, 400, "{bad}");
    }
    let (status, problem, _) = json_send(
        &host.owner,
        "POST",
        &resolve,
        "",
        json!({"choice": "keepCurrent", "propertiesSha256": "0".repeat(64)})
            .to_string()
            .as_bytes(),
    );
    assert_eq!(
        (status, &problem["code"]),
        (412, &json!("precondition_failed"))
    );
    let keep = json!({"choice": "keepCurrent", "propertiesSha256": current}).to_string();
    let (status, problem, _) = json_send(&host.stranger, "POST", &resolve, "", keep.as_bytes());
    assert_eq!(
        (status, &problem["code"]),
        (403, &json!("management_forbidden"))
    );
    let (status, settled, _) = json_send(&host.owner, "POST", &resolve, "", keep.as_bytes());
    assert_eq!(status, 200, "{settled}");
    assert!(settled["recovery"].is_null(), "{settled}");
    assert_eq!(std::fs::read_to_string(&properties_path).unwrap(), written);
    let (status, _, _) = json_send(
        &host.owner,
        "GET",
        &format!("{root}/operations/{activation}"),
        "",
        b"",
    );
    assert_eq!(status, 404);
    let (_, summary, _) = json_send(&host.owner, "GET", &base, "", b"");
    assert_eq!(summary["recoveryRequired"], false, "{summary}");
    // Builds have no recovery.
    let (status, problem, _) = json_send(
        &host.owner,
        "POST",
        &format!("{operation}/resolve"),
        "",
        keep.as_bytes(),
    );
    assert_eq!(
        (status, &problem["code"]),
        (409, &json!("operation_not_recoverable"))
    );
    // And the player download still answers as it did.
    let (status, again, _) = send("", "GET", &public, "", b"");
    assert_eq!(status, 200);
    assert_eq!(format!("{:x}", Sha256::digest(&again)), release_sha);
}

/// An invalid uploaded-archive plan must not finalize the staged pack upload.
#[test]
fn v1_pack_plan_refuses_before_finalizing_upload() {
    use sha2::{Digest, Sha256};
    let host = create_host(Arc::new(FakeInstaller::default()));
    let job = host.create_plan(new_body("PackPlanRefuse", None, Some(1024)));
    let (status, accepted) = host.create_apply(&job, "pack-plan-refuse-create", json!({}));
    assert_eq!(status, 202, "{accepted}");
    let id = accepted["operationId"].as_str().unwrap().to_owned();
    let ready = host.create_wait(&id, Duration::from_secs(60), |j| {
        !matches!(j["state"].as_str(), Some("applying" | "starting"))
    });
    assert_eq!(ready["state"], "ready", "{ready}");
    let server = accepted["serverId"].as_str().unwrap().to_owned();
    let server_id: Uuid = server.parse().unwrap();
    host.router.import_worker(server_id).expect("worker");

    let root = format!("/v1/servers/{server}");
    let plans = format!("{root}/pack/plans");
    let uploads = format!("{root}/uploads");
    let send = |method: &str, path: &str, headers: &str, body: &[u8]| {
        let until = std::time::Instant::now() + Duration::from_secs(65);
        loop {
            let mut wire = host.wire();
            let (status, bytes, _) = wire.raw(
                method,
                path,
                &format!("Authorization: {}\r\n{headers}", host.owner),
                body,
            );
            if status == 429 && std::time::Instant::now() < until {
                std::thread::sleep(Duration::from_millis(200));
                continue;
            }
            let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            return (status, value);
        }
    };

    let archive = mrpack(json!({"minecraft": "26.1"}), json!([]));
    let sha = format!("{:x}", Sha256::digest(&archive));
    let begin = json!({"purpose":"packArchive","size":archive.len(),"sha256":sha}).to_string();
    let (status, upload) = send(
        "POST",
        &uploads,
        "Idempotency-Key: pack-plan-refuse-upload\r\n",
        begin.as_bytes(),
    );
    assert_eq!(status, 201, "{upload}");
    let upload_id = upload["uploadId"].as_str().unwrap().to_owned();
    let staged = format!("{uploads}/{upload_id}");
    let range = format!(
        "Content-Range: bytes 0-{}/{}\r\n",
        archive.len() - 1,
        archive.len()
    );
    let (status, progress) = send("PUT", &staged, &range, &archive);
    assert_eq!(status, 200, "{progress}");
    let (status, before) = send("GET", &staged, "", b"");
    assert_eq!(status, 200, "{before}");
    assert_eq!(before["received"], archive.len());
    let db = walk_for(
        &host.temp.path().join("servers").join(&server),
        "vesta-state.db",
    )
    .expect("server state database");
    let complete = |path: &std::path::Path| {
        let connection = rusqlite::Connection::open(path).unwrap();
        connection
            .query_row(
                "SELECT complete FROM pack_workspace_uploads WHERE upload_id=?",
                [&upload_id],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
    };
    assert_eq!(complete(&db), 0);

    // Unknown field: parse fails before finish_upload.
    let bad = json!({"source":"upload","uploadId":upload_id,"bogus":true}).to_string();
    let (status, problem) = send("POST", &plans, "", bad.as_bytes());
    assert_eq!(status, 400, "{problem}");
    let (status, after) = send("GET", &staged, "", b"");
    assert_eq!(status, 200, "{after}");
    assert_eq!(after["received"], archive.len());
    assert_eq!(
        complete(&db),
        0,
        "refused plan must leave the archive unfinished"
    );
}

/// A stale or invalid resource-pack draft PATCH must not consume a staged upload.
#[test]
fn v1_resource_pack_draft_refuses_before_consuming_upload() {
    use sha2::{Digest, Sha256};
    let host = create_host(Arc::new(FakeInstaller::default()));
    let job = host.create_plan(new_body("RpStale", None, Some(1024)));
    let (status, accepted) = host.create_apply(&job, "rp-stale-create-key", json!({}));
    assert_eq!(status, 202, "{accepted}");
    let id = accepted["operationId"].as_str().unwrap().to_owned();
    let ready = host.create_wait(&id, Duration::from_secs(60), |j| {
        !matches!(j["state"].as_str(), Some("applying" | "starting"))
    });
    assert_eq!(ready["state"], "ready", "{ready}");
    let server = accepted["serverId"].as_str().unwrap().to_owned();
    let server_id: Uuid = server.parse().unwrap();
    host.router.import_worker(server_id).expect("worker");

    let root = format!("/v1/servers/{server}");
    let draft_path = format!("{root}/resource-packs/draft");
    let uploads = format!("{root}/uploads");
    let send = |method: &str, path: &str, headers: &str, body: &[u8]| {
        let until = std::time::Instant::now() + Duration::from_secs(65);
        loop {
            let mut wire = host.wire();
            let (status, bytes, _) = wire.raw(
                method,
                path,
                &format!("Authorization: {}\r\n{headers}", host.owner),
                body,
            );
            if status == 429 && std::time::Instant::now() < until {
                std::thread::sleep(Duration::from_millis(200));
                continue;
            }
            let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            return (status, value);
        }
    };
    let if_match = |tag: &str| format!("If-Match: \"{tag}\"\r\n");

    let (status, draft) = send("GET", &draft_path, "", b"");
    assert_eq!(status, 200, "{draft}");
    let r0 = draft["revision"].as_str().unwrap().to_owned();

    let archive = resource_pack_zip();
    let sha = format!("{:x}", Sha256::digest(&archive));
    let begin = json!({"purpose":"resourcePack","size":archive.len(),"sha256":sha}).to_string();
    let (status, upload) = send(
        "POST",
        &uploads,
        "Idempotency-Key: rp-stale-upload-0001\r\n",
        begin.as_bytes(),
    );
    assert_eq!(status, 201, "{upload}");
    let upload_id = upload["uploadId"].as_str().unwrap().to_owned();
    let staged = format!("{uploads}/{upload_id}");
    let range = format!(
        "Content-Range: bytes 0-{}/{}\r\n",
        archive.len() - 1,
        archive.len()
    );
    let (status, progress) = send("PUT", &staged, &range, &archive);
    assert_eq!(status, 200, "{progress}");

    let settings = json!({
        "publicOrigin": "https://packs.example.invalid",
        "minecraftVersion": "26.1",
        "format": {"major": 46, "minor": 0},
        "description": "Stale",
        "required": false,
        "prompt": "",
        "layers": [{"id": "base", "source": {"type": "upload", "uploadId": upload_id}}],
    })
    .to_string();
    let (status, problem) = send("PATCH", &draft_path, &if_match("99"), settings.as_bytes());
    assert_eq!(
        (status, problem["code"].as_str()),
        (412, Some("precondition_failed")),
        "{problem}"
    );
    let (status, still) = send("GET", &staged, "", b"");
    assert_eq!(status, 200, "{still}");
    assert_eq!(still["received"], archive.len());

    let invalid = json!({
        "publicOrigin": "https://packs.example.invalid",
        "minecraftVersion": "26.1",
        "format": {"major": -1, "minor": 0},
        "description": "Bad",
        "required": false,
        "prompt": "",
        "layers": [{"id": "base", "source": {"type": "upload", "uploadId": upload_id}}],
    })
    .to_string();
    let (status, problem) = send("PATCH", &draft_path, &if_match(&r0), invalid.as_bytes());
    assert_eq!(status, 400, "{problem}");
    let (status, still) = send("GET", &staged, "", b"");
    assert_eq!(status, 200, "{still}");
    assert_eq!(still["uploadId"], upload_id);
}

/// The first file named `name` under `dir`.
fn walk_for(dir: &std::path::Path, name: &str) -> Option<std::path::PathBuf> {
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        if path.file_name().is_some_and(|n| n == name) {
            return Some(path);
        }
        if path.is_dir()
            && let Some(found) = walk_for(&path, name)
        {
            return Some(found);
        }
    }
    None
}

#[test]
fn v1_settings_documents_take_their_revisions() {
    use vesta_control::machine::owners::{Actor, ServerRole as HostServerRole};
    let host = create_host(Arc::new(FakeInstaller::default()));
    let job = host.create_plan(new_body("Settings", None, Some(1024)));
    let (status, accepted) = host.create_apply(&job, "settings-create-key", json!({}));
    assert_eq!(status, 202, "{accepted}");
    let id = accepted["operationId"].as_str().unwrap().to_owned();
    let ready = host.create_wait(&id, Duration::from_secs(60), |j| {
        !matches!(j["state"].as_str(), Some("applying" | "starting"))
    });
    assert_eq!(ready["state"], "ready", "{ready}");
    let server = accepted["serverId"].as_str().unwrap().to_owned();
    let server_id: Uuid = server.parse().unwrap();
    host.router.import_worker(server_id).expect("worker");
    let (_, info) = host.call("GET", "/v1/host", Value::Null, &host.owner);
    for capability in [
        "server-appearance-v1",
        "server-motd-v1",
        "server-sleep-v1",
        "server-eula-v1",
        "server-properties-v1",
        "server-java-v1",
        "server-audit-v1",
        "server-storage-v1",
    ] {
        assert!(
            info["capabilities"]
                .as_array()
                .unwrap()
                .contains(&json!(capability)),
            "{capability}"
        );
    }
    // SFTP stays the Host's; no per-server SFTP is offered.
    assert!(
        !info["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("server-sftp-v1"))
    );
    let base = format!("/v1/servers/{server}");
    // Many requests from one peer: back off when the listener limits us.
    let send = |auth: &str, method: &str, path: &str, headers: &str, body: &[u8]| {
        let until = std::time::Instant::now() + Duration::from_secs(65);
        loop {
            let mut wire = host.wire();
            let (status, bytes, _) = wire.raw(
                method,
                path,
                &format!("Authorization: {auth}\r\n{headers}"),
                body,
            );
            if status == 429 && std::time::Instant::now() < until {
                std::thread::sleep(Duration::from_secs(2));
                continue;
            }
            let value = serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null);
            return (status, value, wire.3.clone(), bytes);
        }
    };
    let owner = host.owner.clone();
    let json = |method: &str, path: &str, headers: &str, body: Value| {
        let bytes = if body.is_null() {
            Vec::new()
        } else {
            serde_json::to_vec(&body).unwrap()
        };
        let (status, value, headers, _) = send(&owner, method, path, headers, &bytes);
        (status, value, headers)
    };
    let matching = |revision: &Value| format!("If-Match: \"{}\"\r\n", revision.as_str().unwrap());
    let code = |value: &Value| value["code"].as_str().unwrap_or_default().to_owned();

    // Appearance: its own revision, If-Match on every change, replay safe.
    let appearance = format!("{base}/appearance");
    let (status, doc, headers) = json("GET", &appearance, "", Value::Null);
    assert_eq!(status, 200, "{doc}");
    let revision = doc["revision"].clone();
    assert_eq!(
        headers["etag"],
        format!("\"{}\"", revision.as_str().unwrap())
    );
    assert_eq!(doc["iconSource"], "launcher");
    let rename = json!({"name": "Renamed"});
    let (status, problem, headers) = json("PATCH", &appearance, "", rename.clone());
    assert_eq!(
        (status, code(&problem)),
        (428, "precondition_required".into())
    );
    assert_eq!(headers["content-type"], "application/problem+json");
    let (status, problem, _) = json("PATCH", &appearance, "If-Match: \"77\"\r\n", rename.clone());
    assert_eq!(
        (status, code(&problem)),
        (412, "precondition_failed".into())
    );
    assert_eq!(problem["currentRevision"], revision);
    let (status, renamed, _) = json("PATCH", &appearance, &matching(&revision), rename.clone());
    assert_eq!(status, 200, "{renamed}");
    assert_eq!(renamed["name"], "Renamed");
    assert_ne!(renamed["revision"], revision);
    // The same request again returns the first result.
    let (status, again, _) = json("PATCH", &appearance, &matching(&revision), rename);
    assert_eq!((status, &again["revision"]), (200, &renamed["revision"]));
    let (status, _, _) = json(
        "PATCH",
        &appearance,
        &matching(&renamed["revision"]),
        json!({"title": "x"}),
    );
    assert_eq!(status, 400);
    let (status, _, headers) = json("PUT", &appearance, "", Value::Null);
    assert_eq!(
        (status, &headers["allow"]),
        (405, &http::HeaderValue::from_static("GET, PATCH"))
    );

    // The launcher icon: a small direct body with its own validator.
    let icon = format!("{base}/appearance/icon");
    let png = vesta_control::motd::fallback_icon();
    let (status, problem, _, _) = send(&owner, "PUT", &icon, "", &png);
    assert_eq!(
        (status, code(&problem)),
        (428, "precondition_required".into())
    );
    let (status, set, headers, _) = send(&owner, "PUT", &icon, "If-None-Match: *\r\n", &png);
    assert_eq!(status, 200, "{set}");
    let icon_revision = set["iconRevision"].as_str().unwrap().to_owned();
    assert_eq!(headers["etag"], format!("\"{icon_revision}\""));
    let (status, _, headers, bytes) = send(&owner, "GET", &icon, "", b"");
    assert_eq!(
        (status, &headers["content-type"]),
        (200, &"image/png".parse::<http::HeaderValue>().unwrap())
    );
    assert!(!bytes.is_empty());
    let (status, _, _, _) = send(
        &owner,
        "GET",
        &icon,
        &format!("If-None-Match: \"{icon_revision}\"\r\n"),
        b"",
    );
    assert_eq!(status, 304);
    let stale_icon = format!("If-Match: \"{}\"\r\n", "0".repeat(64));
    let (status, problem, _, _) = send(&owner, "DELETE", &icon, &stale_icon, b"");
    assert_eq!(
        (status, code(&problem)),
        (412, "precondition_failed".into())
    );
    assert_eq!(problem["currentRevision"], json!(icon_revision));
    let (status, _, _, _) = send(
        &owner,
        "DELETE",
        &icon,
        &format!("If-Match: \"{icon_revision}\"\r\n"),
        b"",
    );
    assert_eq!(status, 204);
    let (status, problem, _, _) = send(&owner, "GET", &icon, "", b"");
    assert_eq!((status, code(&problem)), (404, "icon_not_found".into()));
    let (status, _, _, _) = send(
        &owner,
        "GET",
        &format!("{base}/appearance/game-icon"),
        "",
        b"",
    );
    assert!(matches!(status, 200 | 404), "{status}");

    // MOTD: a separate document from sleep, with its own revision.
    let motd = format!("{base}/motd");
    let (status, doc, _) = json("GET", &motd, "", Value::Null);
    assert_eq!(status, 200, "{doc}");
    assert!(
        doc["states"]["crash_loop"]["versionName"].is_string(),
        "{doc}"
    );
    let revision = doc["revision"].clone();
    let change = json!({"loginMessage": "Back in a moment"});
    let (status, problem, _) = json("PATCH", &motd, "", change.clone());
    assert_eq!(
        (status, code(&problem)),
        (428, "precondition_required".into())
    );
    let (status, saved, headers) = json("PATCH", &motd, &matching(&revision), change);
    assert_eq!(status, 200, "{saved}");
    assert_eq!(saved["loginMessage"], "Back in a moment");
    assert_eq!(
        headers["etag"],
        format!("\"{}\"", saved["revision"].as_str().unwrap())
    );
    let (status, problem, _) = json(
        "PATCH",
        &motd,
        &matching(&revision),
        json!({"loginMessage": "Another"}),
    );
    assert_eq!(
        (status, code(&problem)),
        (412, "precondition_failed".into())
    );
    assert_eq!(problem["currentRevision"], saved["revision"]);
    let (status, _, _) = json(
        "PATCH",
        &motd,
        &matching(&saved["revision"]),
        json!({"states": {"nowhere": {}}}),
    );
    assert_eq!(status, 400);
    let (status, preview, _) = json(
        "POST",
        &format!("{motd}/preview"),
        "",
        json!({"state": "sleeping", "document": {"loginMessage": "Unsaved"}}),
    );
    assert_eq!(status, 200, "{preview}");
    assert_eq!(preview["preview"]["state"], "sleeping");
    assert!(preview["preview"]["plainLines"].is_array(), "{preview}");
    assert!(preview["placeholders"].is_array(), "{preview}");
    let (status, _, _) = json(
        "POST",
        &format!("{motd}/preview"),
        "",
        json!({"state": "nope"}),
    );
    assert_eq!(status, 400);

    // Sleep.
    let sleep = format!("{base}/sleep");
    let (status, doc, _) = json("GET", &sleep, "", Value::Null);
    assert_eq!(status, 200, "{doc}");
    assert!(
        doc.get("onAgentStart").is_none(),
        "startup lives in the server settings"
    );
    let revision = doc["revision"].clone();
    let change = json!({"idleSeconds": 900});
    let (status, problem, _) = json("PATCH", &sleep, "", change.clone());
    assert_eq!(
        (status, code(&problem)),
        (428, "precondition_required".into())
    );
    let (status, problem, _) = json("PATCH", &sleep, "If-Match: \"999\"\r\n", change.clone());
    assert_eq!(
        (status, code(&problem)),
        (412, "precondition_failed".into())
    );
    assert_eq!(problem["currentRevision"], revision);
    let (status, saved, _) = json("PATCH", &sleep, &matching(&revision), change);
    assert_eq!(status, 200, "{saved}");
    assert_eq!(saved["idleSeconds"], 900);
    assert_ne!(saved["revision"], revision);
    let (status, problem, _) = json(
        "PATCH",
        &sleep,
        &matching(&saved["revision"]),
        json!({"idleSeconds": 1}),
    );
    assert_eq!((status, code(&problem)), (422, "settings_invalid".into()));

    // EULA: only an explicit answer is recorded. This test only ever
    // declines; nothing here agrees to the Minecraft EULA.
    let eula = format!("{base}/eula");
    let (status, doc, _) = json("GET", &eula, "", Value::Null);
    assert_eq!(status, 200, "{doc}");
    let revision = doc["revision"].clone();
    let decline = json!({"accepted": false});
    let (status, problem, _) = json("PUT", &eula, "", decline.clone());
    assert_eq!(
        (status, code(&problem)),
        (428, "precondition_required".into())
    );
    let (status, problem, _) = json("PUT", &eula, "If-Match: \"other\"\r\n", decline.clone());
    assert_eq!(
        (status, code(&problem)),
        (412, "precondition_failed".into())
    );
    assert_eq!(problem["currentRevision"], revision);
    let (status, saved, _) = json("PUT", &eula, &matching(&revision), decline.clone());
    assert_eq!(status, 200, "{saved}");
    assert_eq!(saved["accepted"], false);
    assert_eq!(saved["revision"].as_str().map(str::len), Some(64));
    // The same request again returns the first result.
    let (status, again, _) = json("PUT", &eula, &matching(&revision), decline);
    assert_eq!((status, &again["revision"]), (200, &saved["revision"]));
    let (status, _, _) = json("PUT", &eula, &matching(&saved["revision"]), json!({}));
    assert_eq!(status, 400);

    // server.properties: one request, no confirmation step.
    let properties = format!("{base}/properties");
    let (status, doc, _) = json("GET", &properties, "", Value::Null);
    assert_eq!(status, 200, "{doc}");
    let revision = doc["revision"].clone();
    assert_eq!(revision.as_str().map(str::len), Some(64));
    let change = json!({"values": {"motd": "Hello there"}});
    let (status, problem, _) = json("PATCH", &properties, "", change.clone());
    assert_eq!(
        (status, code(&problem)),
        (428, "precondition_required".into())
    );
    let stale = format!("If-Match: \"{}\"\r\n", "0".repeat(64));
    let (status, problem, _) = json("PATCH", &properties, &stale, change.clone());
    assert_eq!(
        (status, code(&problem)),
        (412, "precondition_failed".into())
    );
    assert_eq!(problem["currentRevision"], revision);
    let (status, saved, _) = json("PATCH", &properties, &matching(&revision), change);
    assert_eq!(status, 200, "{saved}");
    assert_eq!(saved["values"]["motd"], "Hello there");
    assert_eq!(saved["restartNeeded"], true);
    // Weakening a security setting applies at once; the launcher warns.
    let (status, weakened, _) = json(
        "PATCH",
        &properties,
        &matching(&saved["revision"]),
        json!({"values": {"online-mode": false}}),
    );
    assert_eq!(status, 200, "{weakened}");
    assert_eq!(weakened["values"]["online-mode"], false);
    assert!(!weakened.to_string().contains("confirmation"));
    let (status, problem, _) = json(
        "PATCH",
        &properties,
        &matching(&weakened["revision"]),
        json!({"values": {"no-such-key": true}}),
    );
    assert_eq!((status, code(&problem)), (422, "settings_invalid".into()));

    // Java: PUT checks the software revision first. Nothing is selected or
    // downloaded here.
    let java = format!("{base}/java");
    let (status, doc, _) = json("GET", &java, "", Value::Null);
    assert_eq!(status, 200, "{doc}");
    let revision = doc["revision"].clone();
    assert!(doc["runtimes"].is_array(), "{doc}");
    let target = json!({"runtime": {"major": 21}});
    let (status, problem, _) = json("PUT", &java, "", target.clone());
    assert_eq!(
        (status, code(&problem)),
        (428, "precondition_required".into())
    );
    let (status, problem, _) = json("PUT", &java, "If-Match: \"999\"\r\n", target);
    assert_eq!(
        (status, code(&problem)),
        (412, "precondition_failed".into())
    );
    assert_eq!(problem["currentRevision"], revision);
    let (status, _, _) = json(
        "PUT",
        &java,
        &matching(&revision),
        json!({"runtime": {"major": 21, "id": "x"}}),
    );
    assert_eq!(status, 400);

    // SFTP belongs to the Host: even the Host owner gets 403 here, and
    // nothing reaches the worker's listener or keys. The old per-server
    // `manage/sftp` route is retired.
    let sftp = format!("{base}/sftp");
    let keys = format!("{sftp}/keys");
    let (status, problem, _, _) = send(&owner, "GET", &format!("{base}/manage/sftp"), "", b"");
    assert_eq!(
        (status, code(&problem)),
        (410, "legacy_endpoint_removed".into()),
        "{problem}"
    );
    for (method, path, headers, body) in [
        ("GET", &sftp, String::new(), Value::Null),
        (
            "PATCH",
            &sftp,
            stale.clone(),
            json!({"config": {"limits": {"idleTimeoutSecs": 300}}}),
        ),
        ("GET", &keys, String::new(), Value::Null),
        (
            "POST",
            &keys,
            "Idempotency-Key: settings-sftp-key-0001\r\n".to_owned(),
            json!({"principalId": Uuid::new_v4(), "label": "laptop", "publicKey": "ssh-ed25519 AAAA"}),
        ),
    ] {
        let (status, problem, _) = json(method, path, &headers, body);
        assert_eq!(
            (status, code(&problem)),
            (403, "management_forbidden".into()),
            "{method} {path}"
        );
    }
    let audited = || {
        host.state
            .destructive_calls(200)
            .unwrap()
            .into_iter()
            .filter(|call| call.action == "sftp.key.revoke")
            .count()
    };
    let before = audited();
    let (status, problem, _) = json(
        "DELETE",
        &format!("{keys}/{}", Uuid::new_v4()),
        "",
        Value::Null,
    );
    assert_eq!(
        (status, code(&problem)),
        (403, "management_forbidden".into())
    );
    assert_eq!(audited(), before + 1);

    // Audit and storage.
    let (status, page, _) = json("GET", &format!("{base}/audit?limit=2"), "", Value::Null);
    assert_eq!(status, 200, "{page}");
    assert!(page["items"].as_array().unwrap().len() <= 2);
    if let Some(next) = page["next"].as_str() {
        let (status, more, _) = json(
            "GET",
            &format!("{base}/audit?cursor={next}"),
            "",
            Value::Null,
        );
        assert_eq!(status, 200, "{more}");
    }
    let (status, _, _) = json("GET", &format!("{base}/audit?sort=up"), "", Value::Null);
    assert_eq!(status, 400);
    let (status, usage, _) = json("GET", &format!("{base}/storage"), "", Value::Null);
    assert_eq!(status, 200, "{usage}");
    assert!(usage.get("bytes").is_some(), "{usage}");

    // A stranger has no such server.
    for path in [&appearance, &motd, &sleep, &eula, &properties, &sftp] {
        let (status, problem, _, _) = send(&host.stranger, "GET", path, "", b"");
        assert_eq!(
            (status, code(&problem)),
            (404, "server_not_found".into()),
            "{path}"
        );
    }
    // A viewer can read what the role shows but changes nothing; SFTP and
    // Java belong to the Host owner.
    let stranger = host
        .state
        .device(host.devices.1)
        .unwrap()
        .unwrap()
        .account_id;
    let snapshot = host.state.snapshot().unwrap().revision;
    host.state
        .set_server_role(
            Actor::LocalRecovery,
            server_id,
            stranger,
            Some(HostServerRole::Viewer),
            snapshot,
        )
        .unwrap();
    let (_, doc, _) = json("GET", &appearance, "", Value::Null);
    let (_, eula_doc, _) = json("GET", &eula, "", Value::Null);
    let (_, props, _) = json("GET", &properties, "", Value::Null);
    for (method, path, headers, body) in [
        (
            "PATCH",
            &appearance,
            matching(&doc["revision"]),
            json!({"name": "Mine"}),
        ),
        (
            "PUT",
            &eula,
            matching(&eula_doc["revision"]),
            json!({"accepted": false}),
        ),
        (
            "PATCH",
            &properties,
            matching(&props["revision"]),
            json!({"values": {"motd": "Mine"}}),
        ),
        ("GET", &sftp, String::new(), Value::Null),
        ("GET", &java, String::new(), Value::Null),
    ] {
        let bytes = if body.is_null() {
            Vec::new()
        } else {
            serde_json::to_vec(&body).unwrap()
        };
        let (status, problem, _, _) = send(&host.stranger, method, path, &headers, &bytes);
        assert_eq!(
            (status, code(&problem)),
            (403, "management_forbidden".into()),
            "{method} {path}"
        );
    }
}

/// Replaying a successful properties port change must not push the Host
/// registry back to the older port once a later write has committed.
#[test]
fn v1_properties_port_replay_keeps_registry_at_committed_port() {
    let host = create_host(Arc::new(FakeInstaller::default()));
    let port_a = free_port();
    let port_b = free_port();
    let job = host.create_plan(new_body("PortReplay", Some(port_a), Some(1024)));
    let (status, accepted) = host.create_apply(&job, "port-replay-create-key", json!({}));
    assert_eq!(status, 202, "{accepted}");
    let id = accepted["operationId"].as_str().unwrap().to_owned();
    let ready = host.create_wait(&id, Duration::from_secs(60), |j| {
        !matches!(j["state"].as_str(), Some("applying" | "starting"))
    });
    assert_eq!(ready["state"], "ready", "{ready}");
    let server = accepted["serverId"].as_str().unwrap().to_owned();
    let server_id: Uuid = server.parse().unwrap();
    host.router.import_worker(server_id).expect("worker");
    assert_eq!(
        host.state.server(server_id).unwrap().unwrap().game_port,
        port_a
    );

    let properties = format!("/v1/servers/{server}/properties");
    let send = |auth: &str, method: &str, path: &str, headers: &str, body: &[u8]| {
        let until = std::time::Instant::now() + Duration::from_secs(65);
        loop {
            let mut wire = host.wire();
            let (status, bytes, headers_out) = wire.raw(
                method,
                path,
                &format!("Authorization: {auth}\r\n{headers}"),
                body,
            );
            if status == 429 && std::time::Instant::now() < until {
                std::thread::sleep(Duration::from_millis(200));
                continue;
            }
            let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            return (status, value, headers_out);
        }
    };
    let matching = |revision: &str| format!("If-Match: \"{revision}\"\r\n");

    let (status, doc, _) = send(&host.owner, "GET", &properties, "", b"");
    assert_eq!(status, 200, "{doc}");
    let rev0 = doc["revision"].as_str().unwrap().to_owned();
    let change_a = json!({"values": {"server-port": port_a}});
    let body_a = serde_json::to_vec(&change_a).unwrap();
    // First intent: keep port A (same as create). Establishes the receipt.
    let (status, saved_a, _) = send(&host.owner, "PATCH", &properties, &matching(&rev0), &body_a);
    assert_eq!(status, 200, "{saved_a}");
    let rev_a = saved_a["revision"].as_str().unwrap().to_owned();

    let change_b = json!({"values": {"server-port": port_b}});
    let (status, saved_b, _) = send(
        &host.owner,
        "PATCH",
        &properties,
        &matching(&rev_a),
        &serde_json::to_vec(&change_b).unwrap(),
    );
    assert_eq!(status, 200, "{saved_b}");
    assert_eq!(saved_b["values"]["server-port"], port_b);
    assert_eq!(
        host.state.server(server_id).unwrap().unwrap().game_port,
        port_b
    );

    // Replay the first intent while both ports are free: file and registry stay at B.
    let (status, again, _) = send(&host.owner, "PATCH", &properties, &matching(&rev0), &body_a);
    assert_eq!(status, 200, "{again}");
    assert_eq!(again["values"]["server-port"], port_b);
    assert_eq!(
        host.state.server(server_id).unwrap().unwrap().game_port,
        port_b,
        "replay must not roll the registry back to the older request port"
    );
    let on_disk = std::fs::read_to_string(
        host.temp
            .path()
            .join("servers")
            .join(&server)
            .join("game/server.properties"),
    )
    .unwrap();
    assert!(
        on_disk.contains(&format!("server-port={port_b}")),
        "{on_disk}"
    );
}

/// Viewer and Pack User must be refused before Host port occupancy is probed.
#[test]
fn v1_properties_port_preflight_waits_for_config_edit() {
    use vesta_control::machine::owners::{Actor, ServerRole as HostServerRole};
    let host = create_host(Arc::new(FakeInstaller::default()));
    let server = refusal_server(&host, "PortGuard", HostServerRole::Viewer);
    let server_id: Uuid = server.parse().unwrap();
    let hold = std::net::TcpListener::bind(("0.0.0.0", 0)).unwrap();
    let occupied = hold.local_addr().unwrap().port();
    let properties = format!("/v1/servers/{server}/properties");
    let send = |auth: &str, headers: &str, body: &[u8]| {
        let until = std::time::Instant::now() + Duration::from_secs(65);
        loop {
            let mut wire = host.wire();
            let (status, bytes, _) = wire.raw(
                "PATCH",
                &properties,
                &format!("Authorization: {auth}\r\n{headers}"),
                body,
            );
            if status == 429 && std::time::Instant::now() < until {
                std::thread::sleep(Duration::from_millis(200));
                continue;
            }
            let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            return (status, value);
        }
    };
    let (status, doc) = host.call("GET", &properties, Value::Null, &host.owner);
    assert_eq!(status, 200, "{doc}");
    let headers = format!("If-Match: \"{}\"\r\n", doc["revision"].as_str().unwrap());
    let body = serde_json::to_vec(&json!({"values": {"server-port": occupied}})).unwrap();
    let before = host.state.server(server_id).unwrap().unwrap().game_port;

    let (status, problem) = send(&host.stranger, &headers, &body);
    assert_eq!(
        (status, problem["code"].as_str()),
        (403, Some("management_forbidden")),
        "{problem}"
    );

    let revision_host = host.state.snapshot().unwrap().revision;
    let account = host
        .state
        .device(host.devices.1)
        .unwrap()
        .unwrap()
        .account_id;
    host.state
        .set_server_role(
            Actor::LocalRecovery,
            server_id,
            account,
            Some(HostServerRole::PackUser),
            revision_host,
        )
        .unwrap();
    let (status, problem) = send(&host.stranger, &headers, &body);
    assert_eq!(
        (status, problem["code"].as_str()),
        (403, Some("management_forbidden")),
        "{problem}"
    );

    // Owner still sees the occupancy conflict after the authority checks.
    let (status, problem) = send(&host.owner, &headers, &body);
    assert_eq!(status, 409, "{problem}");
    assert!(
        problem["code"] == "game_port_in_use"
            || problem["reason"] == "game_port_in_use"
            || problem["code"] == "conflict",
        "{problem}"
    );
    assert_eq!(problem["reason"], "game_port_in_use");
    assert_eq!(
        host.state.server(server_id).unwrap().unwrap().game_port,
        before
    );
    drop(hold);
}

/// v1 players, the moderation lists, console, metrics and members: each list
/// takes its own precondition, moderation is one request bound to the
/// running game (an operator grant too), and a stranger finds nothing.
#[test]
fn v1_players_moderation_console_metrics_and_members() {
    let host = create_host(Arc::new(FakeInstaller::default()));
    let job = host.create_plan(new_body("Players", None, Some(1024)));
    let (status, accepted) = host.create_apply(&job, "players-create-key", json!({}));
    assert_eq!(status, 202, "{accepted}");
    let id = accepted["operationId"].as_str().unwrap().to_owned();
    let ready = host.create_wait(&id, Duration::from_secs(60), |j| {
        !matches!(j["state"].as_str(), Some("applying" | "starting"))
    });
    assert_eq!(ready["state"], "ready", "{ready}");
    let server = accepted["serverId"].as_str().unwrap().to_owned();
    let server_id: Uuid = server.parse().unwrap();
    host.router.import_worker(server_id).expect("worker");
    let (_, info) = host.call("GET", "/v1/host", Value::Null, &host.owner);
    for capability in [
        "server-players-v1",
        "server-console-v1",
        "server-metrics-v1",
        "server-members-v1",
    ] {
        assert!(
            info["capabilities"]
                .as_array()
                .unwrap()
                .contains(&json!(capability)),
            "{capability}"
        );
    }
    let base = format!("/v1/servers/{server}");
    let send = |auth: &str, method: &str, path: &str, headers: &str, body: &[u8]| {
        let until = std::time::Instant::now() + Duration::from_secs(65);
        loop {
            let mut wire = host.wire();
            let (status, bytes, _) = wire.raw(
                method,
                path,
                &format!("Authorization: {auth}\r\n{headers}"),
                body,
            );
            if status == 429 && std::time::Instant::now() < until {
                std::thread::sleep(Duration::from_secs(2));
                continue;
            }
            let value = serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null);
            return (status, value, wire.3.clone());
        }
    };
    let as_user = |auth: &str, method: &str, path: &str, headers: &str, body: Value| {
        let bytes = if body.is_null() {
            Vec::new()
        } else {
            serde_json::to_vec(&body).unwrap()
        };
        send(auth, method, path, headers, &bytes)
    };
    let owner = host.owner.clone();
    let json = |method: &str, path: &str, headers: &str, body: Value| {
        as_user(&owner, method, path, headers, body)
    };
    let matching = |revision: &Value| format!("If-Match: \"{}\"\r\n", revision.as_str().unwrap());
    let keyed = |key: &str| format!("Idempotency-Key: {key}\r\n");
    let code = |value: &Value| value["code"].as_str().unwrap_or_default().to_owned();
    let names = |list: &Value| {
        list["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v["name"].as_str().map(str::to_owned))
            .collect::<Vec<_>>()
    };

    // Stopped: nobody is online and the roster is unknown.
    let (status, players, _) = json("GET", &format!("{base}/players"), "", Value::Null);
    assert_eq!(status, 200, "{players}");
    assert_eq!(
        (&players["known"], &players["items"], &players["next"]),
        (&json!(false), &json!([]), &Value::Null)
    );
    // Offline mode: whitelist adds need no profile lookup.
    let (_, props, _) = json("GET", &format!("{base}/properties"), "", Value::Null);
    let (status, props, _) = json(
        "PATCH",
        &format!("{base}/properties"),
        &matching(&props["revision"]),
        json!({"values": {"online-mode": false}}),
    );
    assert_eq!(status, 200, "{props}");

    // The whitelist while stopped: an edit of the file under its revision.
    let whitelist = format!("{base}/whitelist");
    let (status, list, _) = json("GET", &whitelist, "", Value::Null);
    assert_eq!(status, 200, "{list}");
    assert_eq!(list["enforced"], false);
    assert_eq!(list["settingsRevision"], props["revision"]);
    let revision = list["revision"].clone();
    let steve = format!("{whitelist}/Steve");
    let (status, problem, headers) = json("PUT", &steve, "", Value::Null);
    assert_eq!(
        (status, code(&problem)),
        (428, "precondition_required".into())
    );
    assert_eq!(headers["content-type"], "application/problem+json");
    let stale = format!("If-Match: \"{}\"\r\n", "0".repeat(64));
    let (status, problem, _) = json("PUT", &steve, &stale, Value::Null);
    assert_eq!(
        (status, code(&problem)),
        (412, "precondition_failed".into())
    );
    assert_eq!(problem["currentRevision"], revision);
    let (status, added, _) = json("PUT", &steve, &matching(&revision), Value::Null);
    assert_eq!(status, 200, "{added}");
    assert_eq!(names(&added), ["Steve"]);
    assert_ne!(added["revision"], revision);
    // A lost reply retried: the same change, not a second one.
    let (status, again, _) = json("PUT", &steve, &matching(&revision), Value::Null);
    assert_eq!((status, names(&again)), (200, vec!["Steve".to_owned()]));
    let (status, removed, _) = json("DELETE", &steve, &matching(&added["revision"]), Value::Null);
    assert_eq!(status, 200, "{removed}");
    assert!(names(&removed).is_empty(), "{removed}");
    let (status, _, _) = json(
        "PUT",
        &format!("{whitelist}/not%20a%20name"),
        &matching(&removed["revision"]),
        Value::Null,
    );
    assert_eq!(status, 400);
    // Enforcing it is a server.properties change under that file's revision.
    let (status, problem, _) = json("PATCH", &whitelist, "", json!({"enforced": true}));
    assert_eq!(
        (status, code(&problem)),
        (428, "precondition_required".into())
    );
    let (status, problem, _) = json("PATCH", &whitelist, &stale, json!({"enforced": true}));
    assert_eq!(
        (status, code(&problem)),
        (412, "precondition_failed".into())
    );
    assert_eq!(problem["currentRevision"], props["revision"]);
    let (status, enforced, _) = json(
        "PATCH",
        &whitelist,
        &matching(&props["revision"]),
        json!({"enforced": true}),
    );
    assert_eq!(status, 200, "{enforced}");
    assert_eq!(enforced["enforced"], true);
    let (status, _, _) = json(
        "PATCH",
        &whitelist,
        &matching(&enforced["settingsRevision"]),
        json!({"enforced": true, "offline": true}),
    );
    assert_eq!(status, 400);
    for list in ["ops", "bans"] {
        let (status, value, _) = json("GET", &format!("{base}/{list}"), "", Value::Null);
        assert_eq!(status, 200, "{value}");
        assert_eq!(
            (&value["items"], &value["next"]),
            (&json!([]), &Value::Null)
        );
    }

    // Running: moderation is one request bound to the game's generation.
    let (status, started, _) = json(
        "POST",
        &format!("{base}/power"),
        &keyed("players-power-start-01"),
        json!({"action": "start"}),
    );
    assert_eq!(status, 202, "{started}");
    let generation = wait_generation(&host, &server, None);
    let (status, players, _) = json("GET", &format!("{base}/players"), "", Value::Null);
    assert_eq!(status, 200, "{players}");
    if players["known"] == true {
        assert_eq!(players["generation"], generation);
    }
    let kick = format!("{base}/players/Steve/kick");
    let target = json!({"expectedGeneration": generation, "reason": "Be right back"});
    let (status, problem, _) = json("POST", &kick, "", target.clone());
    assert_eq!(
        (status, code(&problem)),
        (400, "idempotency_key_required".into())
    );
    let (status, kicked, headers) = json(
        "POST",
        &kick,
        &keyed("players-kick-steve-01"),
        target.clone(),
    );
    assert_eq!(status, 202, "{kicked}");
    assert_eq!(kicked["kind"], "players.moderate");
    assert!(headers.contains_key("location"));
    let (status, replay, _) = json("POST", &kick, &keyed("players-kick-steve-01"), target);
    assert_eq!(
        (status, &replay["operationId"]),
        (202, &kicked["operationId"])
    );
    let mut other = generation.clone().into_bytes();
    other[0] = if other[0] == b'0' { b'1' } else { b'0' };
    let other = String::from_utf8(other).unwrap();
    let (status, problem, _) = json(
        "POST",
        &format!("{base}/players/Steve/kill"),
        &keyed("players-kill-stale-01"),
        json!({"expectedGeneration": other}),
    );
    assert_eq!(
        (status, code(&problem)),
        (412, "precondition_failed".into()),
        "{problem}"
    );
    let (status, problem, _) = json(
        "POST",
        &format!("{base}/players/Steve/kick"),
        &keyed("players-kick-closed-01"),
        json!({"expectedGeneration": generation, "durationSeconds": 5}),
    );
    assert_eq!((status, code(&problem)), (400, "invalid_request".into()));
    // An operator grant: no confirmation step for the caller.
    let (status, opped, _) = json(
        "PUT",
        &format!("{base}/ops/Steve"),
        &keyed("players-op-steve-0001"),
        json!({"expectedGeneration": generation}),
    );
    assert_eq!(status, 202, "{opped}");
    assert_ne!(opped["state"], "awaiting_confirmation", "{opped}");
    let (status, banned, _) = json(
        "PUT",
        &format!("{base}/bans/Griefer"),
        &keyed("players-ban-griefer-1"),
        json!({"expectedGeneration": generation, "reason": "Griefing"}),
    );
    assert_eq!(status, 202, "{banned}");
    // The whitelist while running: kept for this run, followed by id.
    let alex = format!("{whitelist}/Alex");
    let (status, problem, _) = json("PUT", &alex, &matching(&removed["revision"]), Value::Null);
    assert_eq!((status, code(&problem)), (409, "game_not_stopped".into()));
    let (status, problem, _) = json(
        "PUT",
        &alex,
        &format!(
            "{}{}",
            matching(&removed["revision"]),
            keyed("players-both-pre-001")
        ),
        json!({"expectedGeneration": generation}),
    );
    assert_eq!((status, code(&problem)), (400, "invalid_request".into()));
    let (status, change, headers) = json(
        "PUT",
        &alex,
        &keyed("players-alex-allow-01"),
        json!({"expectedGeneration": generation}),
    );
    assert_eq!(status, 202, "{change}");
    let change_id = change["changeId"].as_str().unwrap().to_owned();
    assert_eq!(
        headers["location"],
        format!("{base}/whitelist/changes?ids={change_id}")
    );
    let (status, changes, _) = json(
        "GET",
        &format!("{base}/whitelist/changes?ids={change_id}"),
        "",
        Value::Null,
    );
    assert_eq!(status, 200, "{changes}");
    assert_eq!(changes["items"].as_array().unwrap().len(), 1, "{changes}");

    // Console: a line for this run, then the history.
    let console = format!("{base}/console");
    let line = json!({"command": "say hello from v1", "expectedGeneration": generation});
    let (status, problem, _) = json("POST", &console, "", line.clone());
    assert_eq!(
        (status, code(&problem)),
        (400, "idempotency_key_required".into())
    );
    let (status, sent, _) = json("POST", &console, &keyed("players-console-say-1"), line);
    assert_eq!(status, 202, "{sent}");
    assert_eq!(sent["kind"], "console.command");
    let commands = host
        .temp
        .path()
        .join("servers")
        .join(&server)
        .join("game/fixture-commands");
    let until = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        let seen = std::fs::read_to_string(&commands).unwrap_or_default();
        if ["kick Steve", "op Steve", "ban Griefer", "say hello from v1"]
            .iter()
            .all(|c| seen.contains(c))
        {
            break;
        }
        assert!(std::time::Instant::now() < until, "{seen}");
        std::thread::sleep(Duration::from_millis(250));
    }
    let (status, page, _) = json("GET", &format!("{console}?limit=20"), "", Value::Null);
    assert_eq!(status, 200, "{page}");
    assert!(
        page["items"].is_array() && page.get("latestCursor").is_some(),
        "{page}"
    );
    let (status, _, _) = json("GET", &format!("{console}?sort=up"), "", Value::Null);
    assert_eq!(status, 400);
    let (status, activity, _) = json(
        "GET",
        &format!("{base}/players/activity?limit=5"),
        "",
        Value::Null,
    );
    assert_eq!(status, 200, "{activity}");
    assert!(activity["items"].is_array(), "{activity}");
    let audited = host
        .state
        .destructive_calls(200)
        .unwrap()
        .into_iter()
        .map(|call| call.action)
        .collect::<Vec<_>>();
    for action in [
        "players.kick",
        "players.kill",
        "players.op",
        "players.ban",
        "console.command",
    ] {
        assert!(audited.iter().any(|a| a == action), "{action}: {audited:?}");
    }

    // Metrics: settings under their revision, history by step.
    let settings = format!("{base}/metrics/settings");
    let (status, doc, headers) = json("GET", &settings, "", Value::Null);
    assert_eq!(status, 200, "{doc}");
    assert_eq!(
        headers["etag"],
        format!("\"{}\"", doc["revision"].as_str().unwrap())
    );
    let change = json!({"settings": doc["settings"]});
    let (status, problem, _) = json("PATCH", &settings, "", change.clone());
    assert_eq!(
        (status, code(&problem)),
        (428, "precondition_required".into())
    );
    let (status, problem, _) = json("PATCH", &settings, "If-Match: \"999\"\r\n", change.clone());
    assert_eq!(
        (status, code(&problem)),
        (412, "precondition_failed".into())
    );
    assert_eq!(problem["currentRevision"], doc["revision"]);
    let (status, saved, _) = json("PATCH", &settings, &matching(&doc["revision"]), change);
    assert_eq!(status, 200, "{saved}");
    let (status, _, _) = json(
        "PATCH",
        &settings,
        &matching(&saved["revision"]),
        json!({"settings": {"nope": 1}}),
    );
    assert_eq!(status, 400);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    let history = format!(
        "{base}/metrics?series=game_cpu_percent&from={}&step=10000",
        now - 3_600_000
    );
    let (status, series, headers) = json("GET", &history, "", Value::Null);
    assert_eq!(status, 200, "{series}");
    assert!(series["timestamps"].is_array(), "{series}");
    assert!(series["series"]["game_cpu_percent"].is_object(), "{series}");
    assert_eq!(series["resolution"], "raw");
    assert!(series["cursor"].is_string(), "{series}");
    let etag = headers["etag"].to_str().unwrap().to_owned();
    let (status, _, _) = json(
        "GET",
        &history,
        &format!("If-None-Match: {etag}\r\n"),
        Value::Null,
    );
    assert!(matches!(status, 200 | 304), "{status}");
    for query in [
        "series=nope&from=0&step=10000",
        "series=game_cpu_percent&from=0",
        "series=game_cpu_percent&from=0&step=10",
        "series=game_cpu_percent&series=game_cpu_percent&from=0&step=10000",
    ] {
        let (status, _, _) = json("GET", &format!("{base}/metrics?{query}"), "", Value::Null);
        assert_eq!(status, 400, "{query}");
    }
    let (status, summary, _) = json("GET", &base, "", Value::Null);
    assert_eq!(status, 200, "{summary}");
    assert!(summary["metrics"]["revision"].is_string(), "{summary}");

    // Members, roles and invitations: answered by the Host.
    let members = format!("{base}/members");
    let (status, page, _) = json("GET", &members, "", Value::Null);
    assert_eq!(status, 200, "{page}");
    assert!(!page["items"].as_array().unwrap().is_empty(), "{page}");
    assert!(page["items"][0].get("displayName").is_some(), "{page}");
    assert!(page["items"][0].get("version").is_none(), "{page}");
    let revision = page["revision"].clone();
    let (status, _, _) = json("GET", &format!("{members}?offset=1"), "", Value::Null);
    assert_eq!(status, 400);
    for path in [
        &members,
        &whitelist,
        &console,
        &settings,
        &format!("{base}/roles"),
    ] {
        let (status, problem, _) = as_user(&host.stranger, "GET", path, "", Value::Null);
        assert_eq!(
            (status, code(&problem)),
            (404, "server_not_found".into()),
            "{path}"
        );
    }
    let stranger = host
        .state
        .device(host.devices.1)
        .unwrap()
        .unwrap()
        .account_id;
    let grant = format!("{members}/{stranger}/roles");
    let viewer = json!({"add": ["viewer"], "remove": []});
    let (status, problem, _) = json("PUT", &grant, "", viewer.clone());
    assert_eq!(
        (status, code(&problem)),
        (428, "precondition_required".into())
    );
    let (status, problem, _) = json("PUT", &grant, "If-Match: \"1\"\r\n", viewer.clone());
    assert_eq!(
        (status, code(&problem)),
        (412, "precondition_failed".into())
    );
    assert_eq!(problem["currentRevision"], revision);
    let (status, row, _) = json("PUT", &grant, &matching(&revision), viewer);
    assert_eq!(status, 200, "{row}");
    assert_eq!(row["roles"][0]["role"]["id"], "viewer", "{row}");
    assert_ne!(row["revision"], revision);
    assert!(
        host.state
            .destructive_calls(200)
            .unwrap()
            .iter()
            .any(|call| call.action == "member.roles")
    );
    // A viewer reads but changes nothing here.
    let (status, _, _) = as_user(&host.stranger, "GET", &whitelist, "", Value::Null);
    assert_eq!(status, 200);
    for (method, path, headers, body) in [
        (
            "POST",
            kick.clone(),
            keyed("players-viewer-kick-1"),
            json!({"expectedGeneration": generation}),
        ),
        (
            "PUT",
            format!("{whitelist}/Bob"),
            keyed("players-viewer-wl-01"),
            json!({"expectedGeneration": generation}),
        ),
        (
            "POST",
            console.clone(),
            keyed("players-viewer-say-1"),
            json!({"command": "say hi", "expectedGeneration": generation}),
        ),
        (
            "PATCH",
            settings.clone(),
            matching(&saved["revision"]),
            json!({"settings": saved["settings"]}),
        ),
        (
            "POST",
            format!("{base}/invitations"),
            String::new(),
            json!({"role": "viewer", "expiresMinutes": 60}),
        ),
    ] {
        let (status, problem, _) = as_user(&host.stranger, method, &path, &headers, body);
        assert_eq!(
            (status, code(&problem)),
            (403, "management_forbidden".into()),
            "{method} {path}: {problem}"
        );
    }
    let (status, roles, _) = json("GET", &format!("{base}/roles"), "", Value::Null);
    assert_eq!(status, 200, "{roles}");
    assert!(roles["items"].as_array().unwrap().len() >= 5, "{roles}");
    assert!(roles["revision"].is_string(), "{roles}");
    let (status, catalog, _) = json(
        "GET",
        &format!("{base}/roles/capabilities"),
        "",
        Value::Null,
    );
    assert_eq!(status, 200, "{catalog}");
    assert!(!catalog["items"].as_array().unwrap().is_empty());
    let (status, invite, _) = json(
        "POST",
        &format!("{base}/invitations"),
        "",
        json!({"role": "viewer", "expiresMinutes": 60}),
    );
    assert_eq!(status, 201, "{invite}");
    let invite_id = invite["id"].as_str().unwrap().to_owned();
    let (status, invites, _) = json("GET", &format!("{base}/invitations"), "", Value::Null);
    assert_eq!(status, 200, "{invites}");
    assert_eq!(invites["items"][0]["id"], invite_id);
    let (status, _, _) = json(
        "DELETE",
        &format!("{base}/invitations/{invite_id}"),
        "",
        Value::Null,
    );
    assert_eq!(status, 204);
    // Revoking again changes nothing.
    let (status, problem, _) = json(
        "DELETE",
        &format!("{base}/invitations/{invite_id}"),
        "",
        Value::Null,
    );
    assert_eq!(status, 204, "{problem}");
    let (_, invites, _) = json("GET", &format!("{base}/invitations"), "", Value::Null);
    assert_eq!(invites["items"], json!([]));
    let (status, problem, _) = json(
        "GET",
        &format!("{members}/{stranger}/devices"),
        "",
        Value::Null,
    );
    assert_eq!((status, code(&problem)), (404, "not_supported".into()));

    // Take the role back (Undo of the grant) and stop the game.
    let (_, page, _) = json("GET", &members, "", Value::Null);
    let (status, row, _) = json(
        "PUT",
        &grant,
        &matching(&page["revision"]),
        json!({"add": [], "remove": ["viewer"]}),
    );
    assert_eq!(status, 200, "{row}");
    let (status, problem, _) = as_user(&host.stranger, "GET", &members, "", Value::Null);
    assert_eq!((status, code(&problem)), (404, "server_not_found".into()));
    let (status, stopped, _) = json(
        "POST",
        &format!("{base}/power"),
        &keyed("players-power-stop-01"),
        json!({"action": "stop", "expectedGeneration": generation}),
    );
    assert_eq!(status, 202, "{stopped}");
    let until = std::time::Instant::now() + Duration::from_secs(60);
    while card_state(&host, &server) != "stopped" {
        assert!(std::time::Instant::now() < until, "not stopped");
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// v1 content, automations and notifications. Content changes and
/// automation runs join the operations collection; changes need their
/// precondition first; an update is planned, reviewed and applied with its
/// digest; removal is audited and undone from the trash; a stranger finds
/// nothing and a viewer changes nothing.
#[test]
fn v1_content_automations_and_notifications() {
    let host = create_host(Arc::new(FakeInstaller::default()));
    let job = host.create_plan(new_body("Content", None, Some(1024)));
    let (status, accepted) = host.create_apply(&job, "content-create-key", json!({}));
    assert_eq!(status, 202, "{accepted}");
    let id = accepted["operationId"].as_str().unwrap().to_owned();
    let ready = host.create_wait(&id, Duration::from_secs(60), |j| {
        !matches!(j["state"].as_str(), Some("applying" | "starting"))
    });
    assert_eq!(ready["state"], "ready", "{ready}");
    let server = accepted["serverId"].as_str().unwrap().to_owned();
    let server_id: Uuid = server.parse().unwrap();
    host.router.import_worker(server_id).expect("worker");
    let (_, info) = host.call("GET", "/v1/host", Value::Null, &host.owner);
    for capability in [
        "server-content-v1",
        "server-automation-v1",
        "server-notifications-v1",
    ] {
        assert!(
            info["capabilities"]
                .as_array()
                .unwrap()
                .contains(&json!(capability)),
            "{capability}"
        );
    }
    let base = format!("/v1/servers/{server}");
    let send = |auth: &str, method: &str, path: &str, headers: &str, body: &[u8]| {
        let until = std::time::Instant::now() + Duration::from_secs(65);
        loop {
            let mut wire = host.wire();
            let (status, bytes, _) = wire.raw(
                method,
                path,
                &format!("Authorization: {auth}\r\n{headers}"),
                body,
            );
            if status == 429 && std::time::Instant::now() < until {
                std::thread::sleep(Duration::from_secs(2));
                continue;
            }
            let value = serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null);
            return (status, value, wire.3.clone());
        }
    };
    let as_user = |auth: &str, method: &str, path: &str, headers: &str, body: Value| {
        let bytes = if body.is_null() {
            Vec::new()
        } else {
            serde_json::to_vec(&body).unwrap()
        };
        send(auth, method, path, headers, &bytes)
    };
    let owner = host.owner.clone();
    let json = |method: &str, path: &str, headers: &str, body: Value| {
        as_user(&owner, method, path, headers, body)
    };
    let keyed = |key: &str| format!("Idempotency-Key: {key}\r\n");
    let matching = |tag: &str| format!("If-Match: \"{tag}\"\r\n");
    let code = |value: &Value| value["code"].as_str().unwrap_or_default().to_owned();
    let sha = |bytes: &[u8]| {
        use sha2::Digest;
        format!("{:x}", sha2::Sha256::digest(bytes))
    };
    let audited = |action: &str| {
        host.state
            .destructive_calls(200)
            .unwrap()
            .iter()
            .any(|call| call.action == action)
    };

    // The inventory, paged. Items are named by their path as one segment.
    let game = host.temp.path().join("servers").join(&server).join("game");
    std::fs::create_dir_all(game.join("resourcepacks")).unwrap();
    std::fs::write(game.join("resourcepacks/one.zip"), b"pack one").unwrap();
    std::fs::write(game.join("resourcepacks/two.zip"), b"pack two").unwrap();
    let one = "resourcepacks%2Fone.zip";
    let two = "resourcepacks%2Ftwo.zip";
    let content = format!("{base}/content");
    let (status, page, headers) = json("GET", &content, "", Value::Null);
    assert_eq!(status, 200, "{page}");
    assert!(headers.contains_key("etag"));
    let listed = page["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["itemId"] == one)
        .cloned()
        .unwrap_or_else(|| panic!("{page}"));
    assert_eq!(
        (&listed["kind"], &listed["enabled"], &listed["path"]),
        (
            &json!("resource_pack"),
            &json!(true),
            &json!("resourcepacks/one.zip")
        )
    );
    assert_eq!(listed["sha256"], sha(b"pack one"));
    let (status, first, _) = json("GET", &format!("{content}?limit=1"), "", Value::Null);
    assert_eq!(status, 200, "{first}");
    assert_eq!(first["items"].as_array().unwrap().len(), 1);
    let cursor = first["next"].as_str().unwrap().to_owned();
    let (status, second, _) = json(
        "GET",
        &format!("{content}?limit=1&cursor={cursor}"),
        "",
        Value::Null,
    );
    assert_eq!(status, 200, "{second}");
    assert_ne!(second["items"][0]["itemId"], first["items"][0]["itemId"]);
    // A file added between pages makes the cursor stale.
    std::fs::write(game.join("resourcepacks/three.zip"), b"pack three").unwrap();
    let (status, problem, headers) = json(
        "GET",
        &format!("{content}?limit=1&cursor={cursor}"),
        "",
        Value::Null,
    );
    assert_eq!((status, code(&problem)), (409, "cursor_stale".into()));
    assert_eq!(headers["content-type"], "application/problem+json");
    std::fs::remove_file(game.join("resourcepacks/three.zip")).unwrap();
    let (status, _, _) = json(
        "GET",
        &format!("{content}?view=everything"),
        "",
        Value::Null,
    );
    assert_eq!(status, 400);
    let (status, summary, _) = json("GET", &format!("{content}?view=summary"), "", Value::Null);
    assert_eq!(status, 200, "{summary}");
    let item = format!("{content}/{one}");
    let (status, read, headers) = json("GET", &item, "", Value::Null);
    assert_eq!(status, 200, "{read}");
    assert_eq!(headers["etag"], format!("\"{}\"", sha(b"pack one")));
    let (status, problem, _) = json(
        "GET",
        &format!("{content}/resourcepacks%2Fmissing.zip"),
        "",
        Value::Null,
    );
    assert_eq!((status, code(&problem)), (404, "content_not_found".into()));

    // Disable: the precondition is checked before anything is staged; the
    // game is stopped, so it applies at once.
    let off = json!({"enabled": false});
    let key = keyed("content-disable-one-01");
    let (status, problem, _) = json("PATCH", &item, &key, off.clone());
    assert_eq!(
        (status, code(&problem)),
        (428, "precondition_required".into())
    );
    let stale = format!("{key}{}", matching(&"0".repeat(64)));
    let (status, problem, _) = json("PATCH", &item, &stale, off.clone());
    assert_eq!(
        (status, code(&problem)),
        (412, "precondition_failed".into())
    );
    assert_eq!(problem["currentSha256"], sha(b"pack one"));
    let (status, problem, _) = json("PATCH", &item, &matching(&sha(b"pack one")), off.clone());
    assert_eq!(
        (status, code(&problem)),
        (400, "idempotency_key_required".into())
    );
    let fresh = format!("{key}{}", matching(&sha(b"pack one")));
    let (status, disabled, _) = json("PATCH", &item, &fresh, off.clone());
    assert_eq!(status, 200, "{disabled}");
    assert_eq!(
        (
            &disabled["kind"],
            &disabled["state"],
            &disabled["result"]["itemId"]
        ),
        (
            &json!("content.disable"),
            &json!("succeeded"),
            &json!("resourcepacks%2Fone.zip.disabled")
        )
    );
    assert!(game.join("resourcepacks/one.zip.disabled").is_file());
    // A lost reply retried: the same change, not a second one.
    let (status, again, _) = json("PATCH", &item, &fresh, off.clone());
    assert_eq!(
        (status, &again["operationId"]),
        (200, &disabled["operationId"])
    );
    let principal = disabled["actor"]["principalId"]
        .as_str()
        .unwrap()
        .to_owned();
    let disabled_item = format!("{content}/resourcepacks%2Fone.zip.disabled");
    let (status, problem, _) = json(
        "PATCH",
        &disabled_item,
        &format!(
            "{}{}",
            keyed("content-disable-one-02"),
            matching(&sha(b"pack one"))
        ),
        off,
    );
    assert_eq!((status, code(&problem)), (409, "content_unchanged".into()));

    // Remove: audited, to the trash; Undo restores it from there.
    let (status, problem, _) = json(
        "DELETE",
        &disabled_item,
        &keyed("content-remove-one-01"),
        Value::Null,
    );
    assert_eq!(
        (status, code(&problem)),
        (428, "precondition_required".into())
    );
    let (status, removed, _) = json(
        "DELETE",
        &disabled_item,
        &format!(
            "{}{}",
            keyed("content-remove-one-01"),
            matching(&sha(b"pack one"))
        ),
        Value::Null,
    );
    assert_eq!(status, 200, "{removed}");
    assert_eq!(removed["kind"], "content.remove");
    assert!(audited("content.remove"));
    assert!(!game.join("resourcepacks/one.zip.disabled").exists());
    let trash = removed["result"]["trashId"].as_str().unwrap().to_owned();
    let (status, restored, _) = json(
        "POST",
        &format!("{base}/trash/{trash}/restore"),
        &keyed("content-undo-remove-01"),
        Value::Null,
    );
    assert_eq!(status, 200, "{restored}");
    assert!(game.join("resourcepacks/one.zip.disabled").is_file());

    // Content changes join the operations collection.
    let operations = format!("{base}/operations");
    let removed_id = removed["operationId"].as_str().unwrap().to_owned();
    let (status, all, _) = json(
        "GET",
        &format!("{operations}?kind=content"),
        "",
        Value::Null,
    );
    assert_eq!(status, 200, "{all}");
    assert_eq!(all["items"].as_array().unwrap().len(), 2, "{all}");
    let (status, only, _) = json(
        "GET",
        &format!("{operations}?kind=content.remove&state=succeeded"),
        "",
        Value::Null,
    );
    assert_eq!(status, 200, "{only}");
    assert_eq!(only["items"][0]["operationId"], removed_id.as_str());
    assert_eq!(only["items"].as_array().unwrap().len(), 1);
    for state in ["active", "running", "failed"] {
        let (status, none, _) = json(
            "GET",
            &format!("{operations}?kind=content&state={state}"),
            "",
            Value::Null,
        );
        assert_eq!((status, &none["items"]), (200, &json!([])), "{state}");
    }
    let (status, _, _) = json(
        "GET",
        &format!("{operations}?kind=content&state=bogus"),
        "",
        Value::Null,
    );
    assert_eq!(status, 400);
    let (status, page, _) = json(
        "GET",
        &format!("{operations}?kind=content&actor=me&order=newest&limit=1"),
        "",
        Value::Null,
    );
    assert_eq!(status, 200, "{page}");
    assert_eq!(page["items"][0]["operationId"], removed_id.as_str());
    let (status, rest, _) = json(
        "GET",
        &format!(
            "{operations}?kind=content&actor=me&order=newest&limit=1&cursor={}",
            page["next"].as_str().unwrap()
        ),
        "",
        Value::Null,
    );
    assert_eq!(status, 200, "{rest}");
    assert_eq!(rest["items"][0]["operationId"], disabled["operationId"]);
    let op = format!("{operations}/{removed_id}");
    let (status, read, _) = json("GET", &op, "", Value::Null);
    assert_eq!((status, &read["state"]), (200, &json!("succeeded")));
    let (status, read, _) = json("POST", &format!("{op}/cancel"), "", Value::Null);
    assert_eq!((status, &read["state"]), (200, &json!("succeeded")));
    let (status, problem, _) = json(
        "POST",
        &format!("{op}/resolve"),
        "",
        json!({"choice": "anything"}),
    );
    assert_eq!(
        (status, code(&problem)),
        (409, "operation_not_recoverable".into())
    );
    let (status, problem, _) = json("GET", &format!("{op}/steps"), "", Value::Null);
    assert_eq!(
        (status, code(&problem)),
        (404, "operation_not_found".into())
    );

    // Update plans: nothing changes until the reviewed digest is applied.
    crate::manage::content_v1::TEST_SOURCES.store(true, Ordering::SeqCst);
    let plans = format!("{content}/plans");
    let update = |sha256: &str| {
        json!({"updates": [{
            "itemId": two, "sha256": sha256, "provider": "modrinth",
            "projectId": "proj", "versionId": "ver",
        }]})
    };
    let (status, problem, _) = json("POST", &plans, "", update(&"0".repeat(64)));
    assert_eq!(
        (status, code(&problem)),
        (412, "precondition_failed".into())
    );
    assert_eq!(problem["currentSha256"], sha(b"pack two"));
    let mut wrong = update(&sha(b"pack two"));
    wrong["updates"][0]["provider"] = json!("elsewhere");
    let (status, _, _) = json("POST", &plans, "", wrong);
    assert_eq!(status, 400);
    let (status, plan, headers) = json("POST", &plans, "", update(&sha(b"pack two")));
    assert_eq!(status, 201, "{plan}");
    let digest = plan["digest"].as_str().unwrap().to_owned();
    assert_eq!(headers["etag"], format!("\"{digest}\""));
    assert_eq!(plan["changes"][0]["from"]["sha256"], sha(b"pack two"));
    assert_eq!(plan["changes"][0]["to"]["filename"], "proj-ver.zip");
    let apply = format!("{plans}/{}/apply", plan["planId"].as_str().unwrap());
    let (status, problem, _) = json("POST", &apply, "", Value::Null);
    assert_eq!(
        (status, code(&problem)),
        (428, "precondition_required".into())
    );
    let (status, problem, _) = json("POST", &apply, &matching("not-the-digest"), Value::Null);
    assert_eq!(
        (status, code(&problem)),
        (412, "precondition_failed".into())
    );
    let (status, problem, _) = json(
        "POST",
        &format!("{plans}/{}/apply", Uuid::new_v4()),
        &matching(&digest),
        Value::Null,
    );
    assert_eq!((status, code(&problem)), (404, "plan_not_found".into()));
    // The item changed after review: the plan no longer applies.
    std::fs::write(game.join("resourcepacks/two.zip"), b"pack two, edited").unwrap();
    let (status, problem, _) = json("POST", &apply, &matching(&digest), Value::Null);
    assert_eq!((status, code(&problem)), (412, "plan_stale".into()));
    assert!(audited("content.update"));
    crate::manage::content_v1::TEST_SOURCES.store(false, Ordering::SeqCst);

    // Automations: a manual one that leaves a note in the inbox.
    let automations = format!("{base}/automations");
    let definition = json!({
        "trigger": {"kind": "manual"},
        "steps": [{
            "id": "hello",
            "action": {"kind": "notify", "severity": "info", "title": "Hello", "body": "From an automation"},
            "timeoutSecs": 30,
        }],
    });
    let create = json!({
        "name": "Greeter", "executionPrincipalId": principal,
        "definition": definition, "enabled": true,
    });
    let (status, problem, _) = json("POST", &automations, "", create.clone());
    assert_eq!(
        (status, code(&problem)),
        (400, "idempotency_key_required".into())
    );
    let mut snake = create.clone();
    snake["definition"]["steps"][0] = json!({
        "id": "hello", "action": {"kind": "start"}, "timeout_secs": 30,
    });
    let (status, _, _) = json("POST", &automations, &keyed("automation-snake-01"), snake);
    assert_eq!(status, 400);
    let (status, made, headers) = json(
        "POST",
        &automations,
        &keyed("automation-create-01"),
        create.clone(),
    );
    assert_eq!(status, 201, "{made}");
    assert!(headers.contains_key("location"));
    assert_eq!(made["definition"]["steps"][0]["timeoutSecs"], 30);
    let automation = made["automationId"].as_str().unwrap().to_owned();
    let (status, again, _) = json("POST", &automations, &keyed("automation-create-01"), create);
    assert_eq!(
        (status, &again["automationId"]),
        (201, &made["automationId"])
    );
    let (status, list, _) = json("GET", &automations, "", Value::Null);
    assert_eq!(status, 200, "{list}");
    assert_eq!(list["items"].as_array().unwrap().len(), 1);
    assert!(list["items"][0].get("definition").is_none());
    let one_automation = format!("{automations}/{automation}");
    let (status, read, headers) = json("GET", &one_automation, "", Value::Null);
    assert_eq!(status, 200, "{read}");
    let revision = read["revision"].to_string();
    assert_eq!(headers["etag"], format!("\"{revision}\""));
    let rename = json!({"name": "Greeter 2"});
    let (status, problem, _) = json("PATCH", &one_automation, "", rename.clone());
    assert_eq!(
        (status, code(&problem)),
        (428, "precondition_required".into())
    );
    let (status, problem, _) = json("PATCH", &one_automation, &matching("999"), rename.clone());
    assert_eq!(
        (status, code(&problem)),
        (412, "precondition_failed".into())
    );
    let (status, renamed, _) = json(
        "PATCH",
        &one_automation,
        &matching(&revision),
        rename.clone(),
    );
    assert_eq!(status, 200, "{renamed}");
    assert_eq!(renamed["name"], "Greeter 2");
    // Sent again under the same revision: the same change.
    let (status, again, _) = json("PATCH", &one_automation, &matching(&revision), rename);
    assert_eq!((status, &again["revision"]), (200, &renamed["revision"]));
    let (status, paused, _) = json(
        "PATCH",
        &one_automation,
        &matching(&renamed["revision"].to_string()),
        json!({"enabled": false}),
    );
    assert_eq!(
        (status, &paused["enabled"]),
        (200, &json!(false)),
        "{paused}"
    );
    let run = format!("{one_automation}/run");
    let (status, problem, _) = json("POST", &run, &keyed("automation-run-paused"), Value::Null);
    assert_eq!(
        (status, code(&problem)),
        (409, "automation_conflict".into())
    );
    let (status, resumed, _) = json(
        "PATCH",
        &one_automation,
        &matching(&paused["revision"].to_string()),
        json!({"enabled": true}),
    );
    assert_eq!(status, 200, "{resumed}");
    let (status, problem, _) = json("POST", &run, "", Value::Null);
    assert_eq!(
        (status, code(&problem)),
        (400, "idempotency_key_required".into())
    );
    let (status, started, headers) = json("POST", &run, &keyed("automation-run-01"), Value::Null);
    assert_eq!(status, 202, "{started}");
    assert_eq!(started["kind"], "automation");
    assert!(headers.contains_key("location"));
    let run_op = format!("{operations}/{}", started["operationId"].as_str().unwrap());
    let until = std::time::Instant::now() + Duration::from_secs(60);
    let finished = loop {
        let (status, read, _) = json("GET", &run_op, "", Value::Null);
        assert_eq!(status, 200, "{read}");
        if read["finishedAtMs"].is_number() {
            break read;
        }
        assert!(
            std::time::Instant::now() < until,
            "run did not finish: {read}"
        );
        std::thread::sleep(Duration::from_millis(250));
    };
    assert_eq!(finished["state"], "succeeded", "{finished}");
    assert_eq!(
        finished["details"]["definition"]["steps"][0]["timeoutSecs"],
        30
    );
    let (status, steps, _) = json("GET", &format!("{run_op}/steps"), "", Value::Null);
    assert_eq!(status, 200, "{steps}");
    assert_eq!(steps["items"][0]["state"], "succeeded", "{steps}");
    let (status, runs, _) = json(
        "GET",
        &format!("{operations}?kind=automation&workflow={automation}&state=finished"),
        "",
        Value::Null,
    );
    assert_eq!(status, 200, "{runs}");
    assert_eq!(runs["items"][0]["operationId"], started["operationId"]);
    let (status, none, _) = json(
        "GET",
        &format!("{operations}?kind=automation&state=recovery_required"),
        "",
        Value::Null,
    );
    assert_eq!((status, &none["items"]), (200, &json!([])));
    let (status, read, _) = json("POST", &format!("{run_op}/cancel"), "", Value::Null);
    assert_eq!((status, &read["state"]), (200, &json!("succeeded")));
    let (status, problem, _) = json(
        "POST",
        &format!("{run_op}/resolve"),
        "",
        json!({"choice": "discard"}),
    );
    assert_eq!(
        (status, code(&problem)),
        (409, "operation_not_recoverable".into())
    );

    // The inbox: the run's note is unread until marked read up to it.
    let notifications = format!("{base}/notifications");
    let (status, unread, _) = json(
        "GET",
        &format!("{notifications}?unread=true"),
        "",
        Value::Null,
    );
    assert_eq!(status, 200, "{unread}");
    let note = unread["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["title"] == "Hello")
        .cloned()
        .unwrap_or_else(|| panic!("{unread}"));
    assert!(unread["unreadCount"].as_u64().unwrap() >= 1);
    let up_to = unread["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|n| n["cursor"].as_i64())
        .max()
        .unwrap();
    assert!(note["cursor"].as_i64().unwrap() <= up_to);
    for _ in 0..2 {
        let (status, read, _) = json(
            "POST",
            &format!("{notifications}/read"),
            "",
            json!({"upTo": up_to}),
        );
        assert_eq!(status, 200, "{read}");
        assert_eq!(read["unreadCount"], 0, "{read}");
    }
    let (status, unread, _) = json(
        "GET",
        &format!("{notifications}?unread=true"),
        "",
        Value::Null,
    );
    assert_eq!((status, &unread["items"]), (200, &json!([])));
    let (status, all, _) = json("GET", &notifications, "", Value::Null);
    assert_eq!(status, 200, "{all}");
    assert!(all["resume"].is_string(), "{all}");
    let (status, settings, _) = json("GET", &format!("{notifications}/settings"), "", Value::Null);
    assert_eq!((status, &settings["configurable"]), (200, &json!(false)));
    let (status, _, headers) = json("PATCH", &format!("{notifications}/settings"), "", json!({}));
    assert_eq!((status, headers["allow"].to_str().unwrap()), (405, "GET"));

    // Deleting an automation is audited; its runs stay in the collection.
    let (_, read, _) = json("GET", &one_automation, "", Value::Null);
    let (status, problem, _) = json("DELETE", &one_automation, "", Value::Null);
    assert_eq!(
        (status, code(&problem)),
        (428, "precondition_required".into())
    );
    let (status, _, _) = json(
        "DELETE",
        &one_automation,
        &matching(&read["revision"].to_string()),
        Value::Null,
    );
    assert_eq!(status, 204);
    assert!(audited("automation.delete"));
    let (status, problem, _) = json("GET", &one_automation, "", Value::Null);
    assert_eq!(
        (status, code(&problem)),
        (404, "automation_not_found".into())
    );
    let (status, _, _) = json("GET", &run_op, "", Value::Null);
    assert_eq!(status, 200);

    // A stranger finds nothing; a viewer reads none of it and changes nothing.
    for path in [
        content.clone(),
        automations.clone(),
        notifications.clone(),
        format!("{operations}?kind=content"),
    ] {
        let (status, problem, _) = as_user(&host.stranger, "GET", &path, "", Value::Null);
        assert_eq!(
            (status, code(&problem)),
            (404, "server_not_found".into()),
            "{path}"
        );
    }
    let members = format!("{base}/members");
    let (_, page, _) = json("GET", &members, "", Value::Null);
    let stranger = host
        .state
        .device(host.devices.1)
        .unwrap()
        .unwrap()
        .account_id;
    let grant = format!("{members}/{stranger}/roles");
    let (status, row, _) = json(
        "PUT",
        &grant,
        &matching(page["revision"].as_str().unwrap()),
        json!({"add": ["viewer"], "remove": []}),
    );
    assert_eq!(status, 200, "{row}");
    for (method, path, headers, body) in [
        ("GET", content.clone(), String::new(), Value::Null),
        ("GET", automations.clone(), String::new(), Value::Null),
        ("GET", notifications.clone(), String::new(), Value::Null),
        (
            "GET",
            format!("{operations}?kind=content"),
            String::new(),
            Value::Null,
        ),
        (
            "GET",
            format!("{operations}?kind=automation"),
            String::new(),
            Value::Null,
        ),
        (
            "POST",
            automations.clone(),
            keyed("automation-viewer-01"),
            json!({"name": "x", "executionPrincipalId": principal, "definition": definition}),
        ),
        (
            "DELETE",
            format!("{content}/{two}"),
            format!(
                "{}{}",
                keyed("content-viewer-rm-01"),
                matching(&sha(b"pack two, edited"))
            ),
            Value::Null,
        ),
        (
            "POST",
            plans.clone(),
            String::new(),
            update(&sha(b"pack two, edited")),
        ),
    ] {
        let (status, problem, _) = as_user(&host.stranger, method, &path, &headers, body);
        assert_eq!(status, 403, "{method} {path}: {problem}");
    }
    let (_, page, _) = json("GET", &members, "", Value::Null);
    let (status, row, _) = json(
        "PUT",
        &grant,
        &matching(page["revision"].as_str().unwrap()),
        json!({"add": [], "remove": ["viewer"]}),
    );
    assert_eq!(status, 200, "{row}");
}

/// A ready server for the refusal tests below. The second device's account
/// holds `role` on it.
fn refusal_server(
    host: &Host,
    name: &str,
    role: vesta_control::machine::owners::ServerRole,
) -> String {
    use vesta_control::machine::owners::Actor;
    let job = host.create_plan(new_body(name, None, Some(1024)));
    let (status, accepted) = host.create_apply(&job, &format!("{name}-create-key"), json!({}));
    assert_eq!(status, 202, "{accepted}");
    let id = accepted["operationId"].as_str().unwrap().to_owned();
    let ready = host.create_wait(&id, Duration::from_secs(60), |j| {
        !matches!(j["state"].as_str(), Some("applying" | "starting"))
    });
    assert_eq!(ready["state"], "ready", "{ready}");
    let server = accepted["serverId"].as_str().unwrap().to_owned();
    let server_id: Uuid = server.parse().unwrap();
    host.router.import_worker(server_id).expect("worker");
    let account = host
        .state
        .device(host.devices.1)
        .unwrap()
        .unwrap()
        .account_id;
    let revision = host.state.snapshot().unwrap().revision;
    host.state
        .set_server_role(
            Actor::LocalRecovery,
            server_id,
            account,
            Some(role),
            revision,
        )
        .unwrap();
    server
}

/// One request as `auth`, backing off when the listener limits this peer.
fn refusal_send(
    host: &Host,
    auth: &str,
    method: &str,
    path: &str,
    headers: &str,
    body: &[u8],
) -> (u16, Value, http::HeaderMap) {
    let until = std::time::Instant::now() + Duration::from_secs(65);
    loop {
        let mut wire = host.wire();
        let (status, bytes, _) = wire.raw(
            method,
            path,
            &format!("Authorization: {auth}\r\n{headers}"),
            body,
        );
        if status == 429 && std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_secs(2));
            continue;
        }
        let value = serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null);
        return (status, value, wire.3.clone());
    }
}

/// The server's audit record, as its owner reads it.
fn refusal_audit(host: &Host, server: &str) -> Vec<Value> {
    let path = format!("/v1/servers/{server}/audit?limit=200");
    let (status, page, _) = refusal_send(host, &host.owner, "GET", &path, "", b"");
    assert_eq!(status, 200, "{page}");
    page["items"].as_array().unwrap().clone()
}

/// Nothing recorded since `before` says a change was done.
fn assert_nothing_done(before: &[Value], after: &[Value]) {
    let done: Vec<_> = after[before.len()..]
        .iter()
        .filter(|item| matches!(item["outcome"].as_str(), Some("succeeded" | "accepted")))
        .collect();
    assert!(done.is_empty(), "{done:?}");
}

/// `access-sources.manage` guards the access-sources document: a viewer can
/// neither read nor change it, and a refused change leaves it as it was.
#[test]
fn v1_access_sources_patch_is_refused_without_the_permission() {
    use vesta_control::machine::owners::ServerRole;
    let host = create_host(Arc::new(FakeInstaller::default()));
    let server = refusal_server(&host, "AccessSources", ServerRole::Viewer);
    let path = format!("/v1/servers/{server}/access-sources");
    let (status, before, headers) = refusal_send(&host, &host.owner, "GET", &path, "", b"");
    assert_eq!(status, 200, "{before}");
    let etag = headers["etag"].to_str().unwrap().to_owned();
    // Through a Host only the whitelist sync and its roles change.
    let flipped = !before["syncWhitelist"].as_bool().unwrap();
    let body = serde_json::to_vec(&json!({"syncWhitelist": flipped})).unwrap();
    let matching = format!("If-Match: {etag}\r\n");
    let audit = refusal_audit(&host, &server);

    let (status, problem, _) = refusal_send(&host, &host.stranger, "GET", &path, "", b"");
    assert_eq!(
        (status, &problem["code"]),
        (403, &json!("management_forbidden")),
        "{problem}"
    );
    let (status, problem, _) =
        refusal_send(&host, &host.stranger, "PATCH", &path, &matching, &body);
    assert_eq!(
        (status, &problem["code"]),
        (403, &json!("management_forbidden")),
        "{problem}"
    );

    let (status, after, headers) = refusal_send(&host, &host.owner, "GET", &path, "", b"");
    assert_eq!((status, &after), (200, &before));
    assert_eq!(headers["etag"].to_str().unwrap(), etag);
    assert_nothing_done(&audit, &refusal_audit(&host, &server));
    // The same request from the owner is a valid change.
    let (status, changed, _) = refusal_send(&host, &host.owner, "PATCH", &path, &matching, &body);
    assert_eq!(
        (status, &changed["syncWhitelist"]),
        (200, &json!(flipped)),
        "{changed}"
    );
}

/// `backups.restore` guards a backup point's metadata: a server admin (who
/// can make backups but not restore them) cannot relabel or keep a point,
/// and a refused change leaves the point as it was.
#[test]
fn v1_backup_point_metadata_patch_is_refused_without_the_permission() {
    use vesta_control::machine::owners::ServerRole;
    let host = create_host(Arc::new(FakeInstaller::default()));
    let server = refusal_server(&host, "BackupPoint", ServerRole::Admin);
    // One profile, and one point made by it.
    let backups = format!("/v1/servers/{server}/backups");
    let settings = format!("{backups}/settings");
    let (status, current, headers) = refusal_send(&host, &host.owner, "GET", &settings, "", b"");
    assert_eq!(status, 200, "{current}");
    let profile = br#"{"profiles":[{"name":"daily","mode":"stopped","keepLast":7}],"initializeRepository":true}"#;
    let revision = format!("If-Match: {}\r\n", headers["etag"].to_str().unwrap());
    let (status, saved, _) =
        refusal_send(&host, &host.owner, "PATCH", &settings, &revision, profile);
    assert_eq!(status, 200, "{saved}");
    let (status, run, _) = refusal_send(
        &host,
        &host.owner,
        "POST",
        &backups,
        "Idempotency-Key: backup-point-refusal-0001\r\n",
        b"{}",
    );
    assert_eq!(status, 202, "{run}");
    let operation = format!(
        "/v1/servers/{server}/operations/{}",
        run["operationId"].as_str().unwrap()
    );
    let until = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        let (_, op, _) = refusal_send(&host, &host.owner, "GET", &operation, "", b"");
        if !matches!(op["state"].as_str(), Some("queued" | "running")) {
            assert_eq!(op["state"], "succeeded", "{op}");
            break;
        }
        assert!(
            std::time::Instant::now() < until,
            "backup did not finish: {op}"
        );
        std::thread::sleep(Duration::from_millis(250));
    }
    let (status, list, _) = refusal_send(&host, &host.owner, "GET", &backups, "", b"");
    assert_eq!(status, 200, "{list}");
    let point = list["items"][0]["backupId"]
        .as_str()
        .expect("a backup point")
        .to_owned();
    let path = format!("{backups}/{point}/metadata");
    let (status, before, headers) = refusal_send(&host, &host.owner, "GET", &path, "", b"");
    assert_eq!(status, 200, "{before}");
    let etag = headers["etag"].to_str().unwrap().to_owned();
    let body = br#"{"label":"Before the update","kept":true}"#;
    let matching = format!("If-Match: {etag}\r\n");
    let audit = refusal_audit(&host, &server);

    let (status, problem, _) = refusal_send(&host, &host.stranger, "PATCH", &path, &matching, body);
    assert_eq!(
        (status, &problem["code"]),
        (403, &json!("management_forbidden")),
        "{problem}"
    );

    let (status, after, headers) = refusal_send(&host, &host.owner, "GET", &path, "", b"");
    assert_eq!((status, &after), (200, &before));
    assert_eq!(headers["etag"].to_str().unwrap(), etag);
    assert_nothing_done(&audit, &refusal_audit(&host, &server));
    // The same request from the owner is a valid change.
    let (status, changed, _) = refusal_send(&host, &host.owner, "PATCH", &path, &matching, body);
    assert_eq!(
        (status, &changed["label"], &changed["kept"]),
        (200, &json!("Before the update"), &json!(true)),
        "{changed}"
    );
}

/// Downloading a Java runtime is the owner's, like the other Java changes: a
/// server admin is refused, and no download is queued.
#[test]
fn v1_java_download_is_refused_without_the_permission() {
    use vesta_control::machine::owners::ServerRole;
    let host = create_host(Arc::new(FakeInstaller::default()));
    let server = refusal_server(&host, "JavaDownload", ServerRole::Admin);
    let java = format!("/v1/servers/{server}/java");
    let operations = format!("/v1/servers/{server}/operations");
    let (status, before, _) = refusal_send(&host, &host.owner, "GET", &java, "", b"");
    assert_eq!(status, 200, "{before}");
    let (status, queued, _) = refusal_send(&host, &host.owner, "GET", &operations, "", b"");
    assert_eq!(status, 200, "{queued}");
    let audit = refusal_audit(&host, &server);

    // The body and key are checked before the caller is: a 403 means this
    // request was otherwise acceptable. (The owner's would start a real
    // download, so it is not sent here.)
    let (status, problem, _) = refusal_send(
        &host,
        &host.stranger,
        "POST",
        &format!("{java}/download"),
        "Idempotency-Key: java-download-refused-0001\r\n",
        br#"{"major":21}"#,
    );
    assert_eq!(
        (status, &problem["code"]),
        (403, &json!("management_forbidden")),
        "{problem}"
    );

    let (status, after, _) = refusal_send(&host, &host.owner, "GET", &java, "", b"");
    assert_eq!((status, &after), (200, &before));
    let (status, still, _) = refusal_send(&host, &host.owner, "GET", &operations, "", b"");
    assert_eq!((status, &still), (200, &queued));
    assert_nothing_done(&audit, &refusal_audit(&host, &server));
}

#[path = "host_v1_tests.rs"]
mod host_v1;

#[path = "audit_ports.rs"]
mod audit_ports;
#[path = "capability_ports.rs"]
mod capability_ports;
#[path = "ticket_ports.rs"]
mod ticket_ports;
#[path = "websocket_ports.rs"]
mod websocket_ports;

#[path = "pack_apply_ports.rs"]
mod pack_apply_ports;

#[path = "files_ports.rs"]
mod files_ports;
