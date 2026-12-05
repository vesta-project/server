//! End-to-end supervision with the real `vesta-supervisor` executable and a real host:
//! agent exit leaves the game running, a new agent adopts it without relaunching, and
//! a supervisor crash leaves a recorded game that blocks any duplicate launch.
//! The game is an owned inert copy of this test executable. No Minecraft or Java.
use std::{
    ffi::OsStr,
    fs,
    io::{BufRead, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;
use vesta_control::{
    config::HostConfiguration,
    host::{Host, HostShutdown, supervised_launch},
    identity::{Capability, DeviceId, PrincipalId, Subject},
    machine::{
        HostState,
        imports::{
            FolderBrowser,
            jobs::{HostEnvironment, ImportJobs},
        },
        owners::Actor,
        registry::{ServerEntry, ServerState, Visibility},
        startup::StartupAction,
    },
    operations::{GameCommand, LocalAction},
    worker::{ServerSubject, ServerWorker, WorkerShutdown},
};
use vesta_state::SystemClock;
use vesta_supervisor::{
    RemoteProcess, SupervisorClient, record,
    wire::{Op, Reply},
};

const MARKER: &[u8] = b"owned-inert-supervisor-e2e-v1";
const WAIT: Duration = Duration::from_secs(30);

#[test]
fn inert_e2e_game() {
    if fs::read("inert-e2e").ok().as_deref() != Some(MARKER) {
        return;
    }
    let (sender, receiver) = std::sync::mpsc::channel();
    thread::spawn(move || {
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            if sender.send(line).is_err() {
                return;
            }
        }
    });
    // A real server keeps running when its supervisor's pipes close; so does this one.
    {
        let mut out = std::io::stdout();
        let _ = writeln!(out, "inert-e2e-ready");
        let _ = writeln!(
            out,
            "[12:00:00] [Server thread/INFO]: Done (0.123s)! For help, type \"help\""
        );
        let _ = out.flush();
    }
    let mut sequence = 0;
    loop {
        if Path::new("agent-offline").exists() {
            let mut out = std::io::stdout();
            let _ = writeln!(out, "inert-e2e-offline {sequence}");
            let _ = out.flush();
        }
        sequence += 1;
        if Path::new("release-game").exists() {
            std::process::exit(0);
        }
        match receiver.recv_timeout(Duration::from_millis(5)) {
            Ok(line) if line == "stop" => std::process::exit(0),
            _ => {}
        }
    }
}

fn eventually(mut check: impl FnMut() -> bool, what: &str) {
    let until = Instant::now() + WAIT;
    while !check() {
        assert!(Instant::now() < until, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(25));
    }
}

struct Layout {
    _temp: tempfile::TempDir,
    root: PathBuf,
    host: PathBuf,
    game: PathBuf,
}
impl Layout {
    fn new() -> Self {
        Self::inside(None)
    }

    fn inside(server_id: Option<Uuid>) -> Self {
        let temp = if cfg!(target_os = "linux") && server_id.is_some() {
            // Exercise /proc/self/fd routing for a socket path longer than sun_path.
            tempfile::Builder::new()
                .prefix("host-with-a-long-data-directory-name-for-testing-supervisor-socket-addressing-")
                .tempdir()
        } else {
            tempfile::tempdir()
        }.unwrap();
        let root = match server_id {
            Some(id) => temp.path().join("servers").join(id.to_string()),
            None => temp.path().to_owned(),
        };
        let game = root.join("game");
        fs::create_dir_all(&game).unwrap();
        fs::write(game.join("inert-e2e"), MARKER).unwrap();
        let executable = if cfg!(windows) { "inert.exe" } else { "inert" };
        fs::copy(std::env::current_exe().unwrap(), game.join(executable)).unwrap();
        fs::write(
            root.join("launch.toml"),
            format!(
                "[minecraft]\nworking-directory = 'game'\n[launch]\nkind = 'native'\nexecutable = '{executable}'\nargs = ['--exact', 'inert_e2e_game', '--nocapture']\nstop = 'console-stop'\n"
            ),
        )
        .unwrap();
        let host = root.join("host.toml");
        fs::write(
            &host,
            "schema-version = 1\n[paths]\nstate = 'state'\ngame = 'game'\nscan-roots = ['game']\nlaunch-definition = 'launch.toml'\n[pack]\nname = 'Supervised'\nversion = '1.0.0'\nrevision = 1\nminimum-revision = 1\nminecraft-version = '1.21.1'\n[pack-access]\nmode = 'minecraft'\n[listener]\nmode = 'disabled'\n[process]\nsupervision = 'separate'\n",
        )
        .unwrap();
        Self {
            _temp: temp,
            root,
            host,
            game,
        }
    }
    fn config(&self) -> HostConfiguration {
        HostConfiguration::load_file(&self.host, &self.root).unwrap()
    }
    fn spawn_supervisor(&self) -> (std::process::Child, Arc<SupervisorClient>) {
        let launch = supervised_launch(&self.config()).unwrap();
        launch.state.prepare().unwrap();
        let client = Arc::new(SupervisorClient::new(&launch.state).unwrap());
        let (child, _) = vesta_supervisor::spawn_detached(
            &client,
            Path::new(env!("CARGO_BIN_EXE_vesta-supervisor")),
            &[
                OsStr::new("--host"),
                self.host.as_os_str(),
                OsStr::new("--base"),
                self.root.as_os_str(),
            ],
            // The test harness may itself run inside a no-breakaway job.
            vesta_supervisor::Containment::AllowContained,
        )
        .unwrap();
        (child, client)
    }
    fn open_host(&self, client: Arc<SupervisorClient>) -> Host {
        let config = self.config();
        let identity = supervised_launch(&config).unwrap().identity;
        let remote = RemoteProcess::attach(client, identity).unwrap();
        Host::open_with(config, Arc::new(SystemClock), Some(remote)).unwrap()
    }
    fn record(&self) -> Option<record::GenerationRecord> {
        let launch = supervised_launch(&self.config()).unwrap();
        record::read(&launch.state.supervisor().unwrap()).unwrap()
    }
}

fn close(host: Host) {
    match host.shutdown(Duration::from_secs(20)).unwrap() {
        HostShutdown::Complete => {}
        HostShutdown::TimedOut(_) => panic!("agent shutdown must not wait for a supervised game"),
    }
}

#[test]
fn agent_exit_keeps_the_game_and_a_supervisor_crash_blocks_duplicates() {
    let layout = Layout::new();
    // Supervision is opt-in and must be satisfied by an attached supervisor.
    assert_eq!(
        Host::open(layout.config(), Arc::new(SystemClock))
            .err()
            .map(|e| e.code()),
        Some("host_supervisor_required")
    );
    let (mut supervisor, client) = layout.spawn_supervisor();
    let host = layout.open_host(client.clone());
    host.runtime()
        .local_handle()
        .request(LocalAction::Start)
        .unwrap();
    let generation = host.runtime().game_snapshot().unwrap().generation.unwrap();
    // Readiness flows from the supervisor's console mirror; without server.properties
    // there is no probe target, so readiness is log-only and says so.
    let status = host.runtime().network_handle();
    eventually(
        || {
            status.readiness().is_ok_and(|view| {
                view.readiness == vesta_control::operations::readiness::Readiness::Ready
                    && !view.probed
            })
        },
        "log-only readiness",
    );
    let health = status.supervision().unwrap().expect("supervised health");
    assert!(!health.restart_enabled);
    assert!(!health.crash_loop);
    let recorded = layout.record().expect("generation recorded");
    assert_eq!(recorded.generation, generation.to_hex());
    assert!(recorded.held());

    // Agent exits: the game and supervisor keep running.
    close(host);
    assert!(layout.record().unwrap().held());
    assert!(supervisor.try_wait().unwrap().is_none());

    // A new agent adopts the same generation and never launches another.
    let host = layout.open_host(client.clone());
    let status = host.runtime().network_handle();
    eventually(
        || host.runtime().game_snapshot().unwrap().generation == Some(generation),
        "adopted generation",
    );
    assert_eq!(
        host.runtime().local_handle().request(LocalAction::Start),
        Err("local_start_refused")
    );
    host.runtime()
        .local_handle()
        .request(LocalAction::Stop)
        .unwrap();
    eventually(|| layout.record().is_none(), "record cleared after stop");
    host.runtime()
        .local_handle()
        .request(LocalAction::Start)
        .unwrap();
    let second = host.runtime().game_snapshot().unwrap().generation.unwrap();
    assert_ne!(second, generation);
    // Let the new game finish starting (its output is mirrored) before the crash.
    eventually(
        || {
            status.readiness().is_ok_and(|view| {
                view.readiness == vesta_control::operations::readiness::Readiness::Ready
            })
        },
        "second generation ready",
    );

    // Supervisor crash: the game survives with its record, and is never killed.
    supervisor.kill().unwrap();
    supervisor.wait().unwrap();
    let orphan = layout.record().expect("record survives supervisor crash");
    assert!(orphan.held());
    // The agent lost its supervisor: shutdown reports either the observation
    // failure or an unconfirmed offline-listener release, depending on which
    // observes the dead channel first. It never waits on, stops or kills the game.
    match host.shutdown(Duration::from_secs(20)) {
        Ok(HostShutdown::Complete) => {}
        Err(error) => assert!(
            matches!(
                error.code(),
                "game_observe_failed" | "state_offline_release_uncertain"
            ),
            "unexpected shutdown failure: {}",
            error.code()
        ),
        Ok(HostShutdown::TimedOut(_)) => panic!("shutdown must not wait for a lost supervisor"),
    }
    assert!(orphan.held(), "agent shutdown must leave the orphan alive");

    let (mut replacement, client) = layout.spawn_supervisor();
    let remote = RemoteProcess::attach(
        client.clone(),
        supervised_launch(&layout.config()).unwrap().identity,
    )
    .unwrap();
    assert!(remote.orphan_running());
    drop(remote);
    let launch = supervised_launch(&layout.config()).unwrap();
    assert!(vesta_supervisor::instance_busy(&launch.state).unwrap());
    // Switching the same server back to in-process mode cannot launch beside it.
    let in_process = layout.root.join("host-in-process.toml");
    fs::write(
        &in_process,
        fs::read_to_string(&layout.host)
            .unwrap()
            .replace("[process]\nsupervision = 'separate'\n", ""),
    )
    .unwrap();
    assert_eq!(
        Host::open(
            HostConfiguration::load_file(&in_process, &layout.root).unwrap(),
            Arc::new(SystemClock)
        )
        .err()
        .map(|e| e.code()),
        Some("host_supervised_game_running")
    );
    // An attachment bound to a different launch identity is never accepted.
    assert_eq!(
        RemoteProcess::attach(client.clone(), "0".repeat(64)).err(),
        Some("supervisor_launch_mismatch")
    );
    assert_eq!(
        client.call(Op::Shutdown, Duration::from_secs(2)).unwrap(),
        Reply::Refused {
            code: "supervisor_game_running".into()
        }
    );

    // Only the game's own exit clears the block.
    fs::write(layout.game.join("release-game"), b"release").unwrap();
    eventually(|| !orphan.held(), "orphan exits");
    eventually(
        || {
            client
                .call(Op::Shutdown, Duration::from_secs(2))
                .is_ok_and(|reply| reply == Reply::ShuttingDown)
        },
        "idle supervisor shuts down",
    );
    eventually(
        || replacement.try_wait().unwrap().is_some(),
        "supervisor exit",
    );
    assert!(layout.record().is_none());
}

#[test]
fn start_on_agent_start_launches_once_and_never_duplicates() {
    let layout = Layout::new();
    let text = fs::read_to_string(&layout.host).unwrap();
    fs::write(
        &layout.host,
        text.replace(
            "supervision = 'separate'\n",
            "supervision = 'separate'\nstart-on-agent-start = true\n",
        ),
    )
    .unwrap();
    let (mut supervisor, client) = layout.spawn_supervisor();
    let host = layout.open_host(client.clone());
    let status = host.runtime().network_handle();
    eventually(
        || status.game_snapshot().unwrap().generation.is_some(),
        "started on agent start",
    );
    let generation = status.game_snapshot().unwrap().generation.unwrap();
    eventually(
        || {
            status.readiness().is_ok_and(|view| {
                view.readiness == vesta_control::operations::readiness::Readiness::Ready
            })
        },
        "game ready",
    );
    close(host);
    // A second agent start finds the running generation and starts nothing.
    let host = layout.open_host(client.clone());
    let status = host.runtime().network_handle();
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(status.game_snapshot().unwrap().generation, Some(generation));
    assert_eq!(layout.record().unwrap().generation, generation.to_hex());
    host.runtime()
        .local_handle()
        .request(LocalAction::Stop)
        .unwrap();
    close(host);
    eventually(
        || {
            client
                .call(Op::Shutdown, Duration::from_secs(2))
                .is_ok_and(|reply| reply == Reply::ShuttingDown)
        },
        "idle supervisor shuts down",
    );
    eventually(
        || supervisor.try_wait().unwrap().is_some(),
        "supervisor exit",
    );
}

struct AgentChild(Child);
impl Drop for AgentChild {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

#[cfg(unix)]
fn terminate_agent(pid: u32) -> bool {
    Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status()
        .is_ok_and(|status| status.success())
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn terminate_agent(pid: u32) -> bool {
    use std::ffi::c_void;
    #[link(name = "user32")]
    unsafe extern "system" {
        fn FindWindowW(class: *const u16, title: *const u16) -> *mut c_void;
        fn GetWindowThreadProcessId(window: *mut c_void, owner: *mut u32) -> u32;
        fn PostMessageW(window: *mut c_void, message: u32, wparam: usize, lparam: isize) -> i32;
    }
    let class: Vec<u16> = format!("VestaShutdown{pid}")
        .encode_utf16()
        .chain([0])
        .collect();
    let mut owner = 0;
    // Match the test-owned child's native shutdown window, with the same
    // message and Terminate reason used by the Windows wrapper.
    unsafe {
        let window = FindWindowW(class.as_ptr(), std::ptr::null());
        !window.is_null()
            && GetWindowThreadProcessId(window, &mut owner) != 0
            && owner == pid
            && PostMessageW(window, 0x8056, 1, 0) != 0
    }
}

fn open_test_managed_worker(config: &HostConfiguration) -> vesta_supervisor::Result<RemoteProcess> {
    use vesta_supervisor::{Containment, spawn_detached};
    let launch = supervised_launch(config).map_err(|error| error.code())?;
    let client = Arc::new(SupervisorClient::new(&launch.state)?);
    let mut remote = RemoteProcess::attach(client, launch.identity)?;
    let (source, base) = (config.source().to_owned(), config.base().to_owned());
    remote.manage_lifetime(move |client| {
        let (mut child, hello) = spawn_detached(
            client,
            Path::new(env!("CARGO_BIN_EXE_vesta-supervisor")),
            &[
                OsStr::new("--managed"),
                OsStr::new("--host"),
                source.as_os_str(),
                OsStr::new("--base"),
                base.as_os_str(),
            ],
            Containment::RequireIndependent,
        )?;
        thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(hello)
    });
    Ok(remote)
}

/// Cargo 1.96 can put this binary in a kill-on-close Windows job that
/// forbids breakaway. CI runs the compiled test binary directly, as can developers.
#[cfg(windows)]
fn can_launch_independent_supervisor() -> bool {
    use std::os::windows::process::CommandExt;
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;

    match Command::new(env!("CARGO_BIN_EXE_vesta-agent"))
        .arg("version")
        .stdout(Stdio::null())
        .creation_flags(CREATE_BREAKAWAY_FROM_JOB)
        .status()
    {
        Ok(exit) => {
            assert!(exit.success(), "breakaway probe failed: {exit}");
            true
        }
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            vesta_supervisor::pipe_security::job_allows_independent_lifetime()
        }
        Err(error) => panic!("unable to run the Windows breakaway probe: {error}"),
    }
}

#[test]
fn host_agent_restart_preserves_managed_game_and_replays_offline_output() {
    #[cfg(windows)]
    if !can_launch_independent_supervisor() {
        assert!(
            std::env::var_os("VESTA_REQUIRE_RESTART_E2E").is_none(),
            "the Windows job forbids supervisor breakaway; run the test binary directly"
        );
        eprintln!("skipped: the Windows job forbids supervisor breakaway");
        return;
    }
    let server_id = Uuid::new_v4();
    let layout = Layout::inside(Some(server_id));
    let root = layout._temp.path();
    // Existing Host-managed server documents may explicitly select in-process
    // supervision. Host mode must replace that choice at startup.
    fs::write(
        &layout.host,
        fs::read_to_string(&layout.host)
            .unwrap()
            .replace("supervision = 'separate'", "supervision = 'in-process'"),
    )
    .unwrap();
    let launch = supervised_launch(
        &HostConfiguration::load_managed_file(&layout.host, &layout.root).unwrap(),
    )
    .unwrap();
    launch.state.prepare().unwrap();
    let records = launch.state.supervisor().unwrap();
    let client = SupervisorClient::new(&launch.state).unwrap();
    struct Cleanup<'a>(&'a Path, &'a SupervisorClient);
    impl Drop for Cleanup<'_> {
        fn drop(&mut self) {
            let _ = fs::write(self.0.join("release-game"), []);
            let until = Instant::now() + Duration::from_secs(3);
            loop {
                match self.1.call(Op::Shutdown, Duration::from_secs(1)) {
                    Ok(Reply::ShuttingDown) | Err(_) => break,
                    _ if Instant::now() >= until => break,
                    _ => thread::sleep(Duration::from_millis(25)),
                }
            }
        }
    }
    let _cleanup = Cleanup(&layout.game, &client);

    let clock = Arc::new(SystemClock);
    let account = Uuid::new_v4();
    let actor = Actor::Account(account);
    let state_path = root.join("host-state");
    let state = HostState::open(&state_path, clock.clone()).unwrap();
    let device = state
        .claim(account, "Disposable test device", [7; 32])
        .unwrap();
    let snapshot = state
        .register_server(
            actor,
            &ServerEntry {
                server_id,
                name: "Inert managed server".into(),
                game_port: 25565,
                state: ServerState::Registered,
                visibility: Visibility::Private,
            },
            state.snapshot().unwrap().revision,
        )
        .unwrap();
    state
        .patch_startup(
            actor,
            server_id,
            snapshot.revision,
            Default::default(),
            Some(StartupAction::Start),
            None,
        )
        .unwrap();
    state.database().close().unwrap();

    let fixtures =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../crates/vesta-transport/tests/fixtures");
    for (source, target) in [
        ("test-only-server.pem", "certificate.pem"),
        ("test-only-server-key.pem", "key.pem"),
    ] {
        fs::copy(fixtures.join(source), root.join(target)).unwrap();
    }
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let host_config = root.join("host.toml");
    fs::write(&host_config, format!(
        "state='host-state'\ncertificate='certificate.pem'\nprivate-key='key.pem'\nbind='127.0.0.1'\nport={port}\n"
    )).unwrap();
    let stderr_path = root.join("agent-stderr");
    let mut agent = AgentChild(
        Command::new(env!("CARGO_BIN_EXE_vesta-agent"))
            .arg("host")
            .arg(&host_config)
            .current_dir(root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(fs::File::create(&stderr_path).unwrap())
            .spawn()
            .unwrap(),
    );
    let read_record = || record::read(&records).unwrap();
    let wait_start = Instant::now() + WAIT;
    eventually(
        || {
            assert!(
                agent.0.try_wait().unwrap().is_none(),
                "{}",
                fs::read_to_string(&stderr_path).unwrap()
            );
            let observed = vesta_supervisor::probe(&client);
            if observed.as_ref().is_ok_and(|hello| {
                hello
                    .as_ref()
                    .is_some_and(|status| status.snapshot.generation.is_some())
            }) {
                return true;
            }
            assert!(
                Instant::now() < wait_start,
                "startup status: {observed:?}; {}",
                fs::read_to_string(&stderr_path).unwrap()
            );
            false
        },
        "Host startup to launch the supervised generation",
    );
    let first = read_record().unwrap();
    assert!(matches!(
        client.call(Op::Hello, Duration::from_secs(2)).unwrap(),
        Reply::Hello(hello) if hello.supervisor_version.is_none()
    ));
    let hello = vesta_supervisor::probe(&client).unwrap().unwrap();
    assert_eq!(
        hello.supervisor_version.as_deref(),
        Some(vesta_supervisor::RELEASE_VERSION)
    );
    assert_eq!(
        hello.snapshot.generation.as_deref(),
        Some(first.generation.as_str())
    );
    #[cfg(target_os = "linux")]
    {
        // SAFETY: getsid only observes the session ID of the supplied PID.
        #[allow(unsafe_code)]
        let session = unsafe { libc::getsid(hello.supervisor_pid.try_into().unwrap()) };
        assert_eq!(u32::try_from(session).unwrap(), hello.supervisor_pid);
    }

    assert!(terminate_agent(agent.0.id()));
    eventually(
        || agent.0.try_wait().unwrap().is_some(),
        "clean Host Agent exit",
    );
    let stderr = fs::read_to_string(&stderr_path).unwrap();
    assert!(agent.0.wait().unwrap().success(), "{stderr}");
    assert!(stderr.contains("host_shutdown_complete"), "{stderr}");
    fs::write(layout.game.join("agent-offline"), []).unwrap();
    let mut offline_lines = Vec::new();
    eventually(
        || {
            if let Ok(Reply::Sync(page)) =
                client.call(Op::Sync { after: 0 }, Duration::from_secs(2))
            {
                offline_lines = page
                    .lines
                    .into_iter()
                    .map(|line| line.text)
                    .filter(|line| line.starts_with("inert-e2e-offline "))
                    .take(3)
                    .collect();
            }
            offline_lines.len() == 3
        },
        "numbered output produced after the first Agent exited",
    );
    fs::remove_file(layout.game.join("agent-offline")).unwrap();

    let state = HostState::open(&state_path, clock.clone()).unwrap();
    let jobs = ImportJobs::open(
        state.clone(),
        Arc::new(FolderBrowser::new(vec![], vec![]).unwrap()),
        &root.join("servers"),
        Arc::new(HostEnvironment {
            java_cache: root.join("java"),
        }),
    )
    .unwrap();
    let worker = jobs
        .open_worker(server_id, clock, true, open_test_managed_worker)
        .unwrap();
    let snapshot = state.snapshot().unwrap();
    let network = worker
        .handle()
        .authorize(ServerSubject {
            host_id: snapshot.host_id,
            server_id,
            account_id: account,
            device_id: device.device_id,
            generation: snapshot.auth_generation,
            issued_at_ms: state.now_ms(),
            expires_at_ms: state.now_ms() + 30_000,
            capabilities: [Capability::LifecycleStop, Capability::LifecycleStart]
                .map(|cap| cap.id().into())
                .to_vec(),
        })
        .unwrap();
    let runtime = network.runtime();
    let generation = runtime.game_snapshot().unwrap().generation.unwrap();
    assert_eq!(generation.to_hex(), first.generation);
    let attached = read_record().unwrap();
    assert_eq!(attached.pid, first.pid);
    assert_eq!(attached.process_start, first.process_start);
    assert!(attached.held());
    assert_eq!(
        vesta_supervisor::probe(&client)
            .unwrap()
            .unwrap()
            .supervisor_pid,
        hello.supervisor_pid
    );

    assert_eq!(
        runtime.supervisor_version().unwrap().as_deref(),
        Some(vesta_supervisor::RELEASE_VERSION)
    );
    assert!(!runtime.supervisor_update_pending().unwrap());
    let replay = runtime.console_snapshot(0, 100).unwrap();
    for line in offline_lines {
        assert!(
            replay.lines.iter().any(|entry| entry.text == line),
            "missing offline output: {line}"
        );
    }

    let subject = Subject {
        principal: PrincipalId::parse(&account.to_string()).unwrap(),
        device: DeviceId::parse(&device.device_id.to_string()).unwrap(),
    };
    runtime
        .submit_game(
            &subject,
            GameCommand::Stop {
                expected_generation: generation,
            },
            "e2e-stop",
        )
        .unwrap();
    eventually(
        || {
            !first.held()
                && read_record().is_none()
                && matches!(vesta_supervisor::probe(&client), Ok(None))
        },
        "explicit Stop to retire the game and supervisor",
    );
    // Stopped-world/file maintenance still gets its own supervisor hold.
    let hold = vesta_control::files::StoppedGuard::acquire(runtime, &launch.state).unwrap();
    hold.check().unwrap();
    drop(hold);
    let replacement = vesta_supervisor::probe(&client).unwrap().unwrap();
    assert_ne!(replacement.supervisor_pid, hello.supervisor_pid);
    runtime
        .submit_game(&subject, GameCommand::Start, "e2e-start-again")
        .unwrap();
    eventually(
        || {
            runtime
                .game_snapshot()
                .unwrap()
                .generation
                .is_some_and(|generation| {
                    read_record().is_some_and(|record| {
                        record.held()
                            && record.generation == generation.to_hex()
                            && record.generation != first.generation
                    })
                })
        },
        "Start to create a fresh supervisor and generation",
    );
    let generation = runtime.game_snapshot().unwrap().generation.unwrap();
    runtime
        .submit_game(
            &subject,
            GameCommand::Stop {
                expected_generation: generation,
            },
            "e2e-stop-again",
        )
        .unwrap();
    eventually(
        || read_record().is_none() && matches!(vesta_supervisor::probe(&client), Ok(None)),
        "replacement supervisor to exit after Stop",
    );
    assert!(matches!(
        worker.shutdown_detached(WAIT).unwrap(),
        WorkerShutdown::Complete
    ));
}
