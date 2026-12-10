//! Opt-in native sandbox acceptance with an inert fixture, never Minecraft.
#![cfg_attr(target_os = "linux", allow(unsafe_code))]
use std::{
    fs,
    time::{Duration, Instant},
};
use vesta_game_runtime::{
    console::ConsoleCapture,
    isolation::ServerIsolation,
    process::{GameProcess, GracefulStop, LaunchSpec, RuntimeError, WaitOutcome},
};

#[test]
#[ignore = "requires a disposable native lab and a verified sandbox helper"]
fn headless_native_permissions_stdio_exit_and_owner_identity() {
    assert_eq!(
        std::env::var("VESTA_RUN_NATIVE_SERVER_SANDBOX_TEST").as_deref(),
        Ok("1")
    );
    let root = tempfile::tempdir().unwrap();
    let game = root.path().join("game");
    let private = root.path().join("private");
    for path in [&game, &private] {
        fs::create_dir(path).unwrap();
    }
    #[cfg(target_os = "linux")]
    let runtime = std::path::PathBuf::from(
        std::env::var_os("VESTA_NATIVE_SERVER_SANDBOX_FIXTURE_RUNTIME").expect(
            "root-owned fixture runtime containing owned-fixture, unapproved-fixture and read-only",
        ),
    );
    #[cfg(not(target_os = "linux"))]
    let runtime = root.path().join("runtime");
    let program = runtime.join(format!("owned-fixture{}", std::env::consts::EXE_SUFFIX));
    let blocked = private.join("witness");
    let read_only = runtime.join("read-only");
    fs::write(&blocked, b"private-unchanged").unwrap();
    #[cfg(not(target_os = "linux"))]
    {
        fs::create_dir(&runtime).unwrap();
        fs::copy(env!("CARGO_BIN_EXE_vesta-game-fixture"), &program).unwrap();
        fs::write(&read_only, b"runtime-readable").unwrap();
    }
    let args = vec![
        "isolated-probe".into(),
        blocked.to_str().unwrap().into(),
        read_only.to_str().unwrap().into(),
    ];
    #[cfg(target_os = "linux")]
    let (args, _descriptor, _listener) = {
        use std::os::{
            fd::{AsRawFd, FromRawFd, OwnedFd},
            unix::net::UnixListener,
        };

        let mut args = args;
        let sibling = root.path().join("sibling");
        fs::create_dir(&sibling).unwrap();
        let sibling_witness = sibling.join("witness");
        fs::write(&sibling_witness, b"sibling-unchanged").unwrap();
        let socket = private.join("fixture.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let file = fs::File::open(&blocked).unwrap();
        // SAFETY: fcntl duplicates this owned file without CLOEXEC for the canary.
        let fd = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_DUPFD, 128) };
        assert!(fd >= 128);
        // SAFETY: fcntl returned a new descriptor owned by this test.
        let descriptor = unsafe { OwnedFd::from_raw_fd(fd) };
        for path in [runtime.join("unapproved-fixture"), sibling_witness, socket] {
            assert!(path.exists());
            args.push(path.to_str().unwrap().into());
        }
        args.push(fd.to_string());
        for namespace in ["pid", "ipc"] {
            let identity = fs::read_link(format!("/proc/self/ns/{namespace}")).unwrap();
            args.push(identity.to_str().unwrap().into());
        }
        (args, descriptor, listener)
    };
    let make_spec = || {
        LaunchSpec::new(
            program.clone(),
            args.clone(),
            game.clone(),
            GracefulStop::MinecraftCommand,
        )
        .unwrap()
        .with_isolation(ServerIsolation::new(vec![runtime.clone()], vec![private.clone()]).unwrap())
        .unwrap()
    };
    let console = ConsoleCapture::new();
    let mut process = GameProcess::new(console.clone());
    let generation = process
        .start(make_spec())
        .expect("requested native isolation must be enforceable, never skipped/fallback");
    assert!(process.native_id().is_some());
    assert!(process.native_game_id().is_none());
    let deadline = Instant::now() + Duration::from_secs(10);
    while !game.join("isolation-verified").exists() && Instant::now() < deadline {
        process.poll().unwrap();
        std::thread::sleep(Duration::from_millis(5));
    }
    let verified = game.join("isolation-verified").exists();
    // Always request the fixture's clean stop before asserting output witnesses.
    let exit = process.stop(generation, Duration::from_secs(10)).unwrap();
    assert!(
        verified,
        "restricted fixture did not verify its permissions"
    );
    let WaitOutcome::Exited(exit) = exit else {
        panic!("sandbox failed to relay graceful stop")
    };
    assert!(exit.success && !exit.output_failed && !exit.stdin_failed);
    assert_eq!(fs::read(&blocked).unwrap(), b"private-unchanged");
    assert_eq!(fs::read(&read_only).unwrap(), b"runtime-readable");
    assert_eq!(
        fs::read_to_string(game.join("commands.txt")).unwrap(),
        "stop\n"
    );
    assert!(process.native_game_id().is_none());
    let denied = process.start_guarded(&make_spec(), |_| Err::<(), _>("fresh authority refusal"));
    assert!(matches!(
        denied,
        Err(vesta_game_runtime::process::GuardedError::Guard(
            "fresh authority refusal"
        ))
    ));
    assert_eq!(
        fs::read_to_string(game.join("starts.txt")).unwrap(),
        "start\n"
    );
    assert_ne!(
        RuntimeError::IsolationUnavailable.code(),
        RuntimeError::SpawnFailed.code()
    );
    #[cfg(target_os = "linux")]
    {
        let alias = game.join("ownership-canary");
        fs::hard_link(&blocked, &alias).unwrap();
        assert!(matches!(
            process.start(make_spec()),
            Err(RuntimeError::IsolationUnavailable)
        ));
        fs::remove_file(alias).unwrap();
        assert_eq!(
            fs::read_to_string(game.join("starts.txt")).unwrap(),
            "start\n"
        );
    }
}
