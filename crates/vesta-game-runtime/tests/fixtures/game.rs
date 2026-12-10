//! Inert child for runtime tests only. Never Minecraft, a provider or a supervisor.
use std::{
    env,
    fs::{self, OpenOptions},
    io::{self, BufRead, Write},
    process, thread,
    time::Duration,
};

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let mode = args.first().map(String::as_str).unwrap_or("graceful");
    if mode == "hold-pipes" {
        // Bounded, test-only inherited-handle witness. Always self-terminates.
        fs::write("descendant-ready", b"ready").expect("fixture descendant handshake");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !std::path::Path::new("release-descendant").exists()
            && std::time::Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(5));
        }
        return;
    }
    #[cfg(windows)]
    let _lifetime_lease = {
        use std::os::windows::fs::OpenOptionsExt;
        OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .share_mode(0)
            .open("lifetime-lease")
            .expect("fixture lifetime lease")
    };
    let mut starts = OpenOptions::new()
        .create(true)
        .append(true)
        .open("starts.txt")
        .expect("fixture starts");
    writeln!(starts, "start").expect("fixture starts write");
    fs::write(
        "cwd.txt",
        env::current_dir()
            .expect("fixture cwd")
            .to_string_lossy()
            .as_bytes(),
    )
    .expect("fixture cwd write");
    // Length-prefixed bytes provide a literal argv oracle without quoting/JSON ambiguity.
    let mut recorded = Vec::new();
    for arg in &args {
        recorded.extend_from_slice(&(arg.len() as u64).to_le_bytes());
        recorded.extend_from_slice(arg.as_bytes());
    }
    fs::write("args.bin", recorded).expect("fixture argv write");
    println!("fixture-ready");
    eprintln!("fixture-stderr-ready");
    io::stdout().flush().expect("fixture flush");
    if mode == "isolated-probe" {
        let blocked = std::path::Path::new(&args[1]);
        let read_only = std::path::Path::new(&args[2]);
        assert!(
            env::var_os("VESTA_TEST_INHERITED_SENTINEL").is_none(),
            "inherited environment leaked"
        );
        assert!(fs::read(blocked).is_err(), "protected file was readable");
        assert!(
            fs::write(blocked, b"unexpected").is_err(),
            "protected file was writable"
        );
        assert_eq!(fs::read(read_only).unwrap(), b"runtime-readable");
        assert!(
            fs::write(read_only, b"unexpected").is_err(),
            "runtime was writable"
        );
        #[cfg(target_os = "linux")]
        {
            let runtime = read_only.parent().unwrap().to_str().unwrap();
            let runtime = runtime
                .replace('\\', "\\134")
                .replace(' ', "\\040")
                .replace('\t', "\\011");
            let mounts = fs::read_to_string("/proc/self/mountinfo").unwrap();
            assert!(
                mounts.lines().any(|line| {
                    let mut fields = line.split_ascii_whitespace().skip(4);
                    fields.next() == Some(runtime.as_str())
                        && fields
                            .next()
                            .is_some_and(|flags| flags.split(',').any(|flag| flag == "ro"))
                }),
                "fixture runtime is not mounted read-only"
            );
            let tmp = std::path::PathBuf::from(env::var_os("TMPDIR").unwrap());
            fs::write(tmp.join("canary"), b"private temporary data").unwrap();
            assert!(fs::read(&args[4]).is_err(), "sibling witness was readable");
            assert!(std::os::unix::net::UnixStream::connect(&args[5]).is_err());
            assert!(!std::path::Path::new(&format!("/proc/self/fd/{}", args[6])).exists());
            for (namespace, host_identity) in ["pid", "ipc"].into_iter().zip(&args[7..]) {
                let identity = fs::read_link(format!("/proc/self/ns/{namespace}")).unwrap();
                assert_ne!(identity.as_os_str(), host_identity.as_str());
            }
            assert!(std::path::Path::new(&args[3]).is_file());
            let result = process::Command::new(&args[3]).arg("hold-pipes").output();
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        }
        fs::write("isolation-verified", b"checked").unwrap();
        println!("isolation-verified");
        io::stdout().flush().unwrap();
    }
    if mode == "crash" {
        process::exit(23);
    }
    if mode == "inherit-pipes" || mode == "inherit-pipes-running" {
        fs::write("parent-pid", process::id().to_string()).expect("fixture pid");
        let descendant = process::Command::new(env::current_exe().expect("fixture executable"))
            .arg("hold-pipes")
            .stdin(process::Stdio::null())
            .stdout(process::Stdio::inherit())
            .stderr(process::Stdio::inherit())
            .spawn()
            .expect("fixture inherited pipes");
        // Inherited-pipe witness for owned process-family cleanup.
        // The descendant has explicit release and a ten-second self-termination fallback.
        drop(descendant);
        if mode == "inherit-pipes" {
            return;
        }
    }
    if mode == "closed-stdin" {
        // This mode never reads; the pipe can fill while the child stays alive.
        loop {
            thread::sleep(Duration::from_millis(20));
        }
    }
    let mut commands = OpenOptions::new()
        .create(true)
        .append(true)
        .open("commands.txt")
        .expect("fixture commands");
    for line in io::stdin().lock().lines() {
        let line = line.expect("fixture stdin");
        writeln!(commands, "{line}").expect("fixture command write");
        commands.flush().expect("fixture command flush");
        match line.as_str() {
            "stop" if mode == "ignore-stop" => println!("stop-ignored"),
            "stop" if mode == "slow-stop" => {
                println!("stop-pending");
                io::stdout().flush().expect("fixture pending flush");
                // Test releases explicitly, not by hoping a sleep races the timeout.
                while !std::path::Path::new("release-stop").exists() {
                    thread::sleep(Duration::from_millis(5));
                }
                println!("fixture-stopped");
                return;
            }
            "stop" => {
                println!("fixture-stopped");
                return;
            }
            "crash" => process::exit(23),
            "flood" => {
                // Each stream alone exceeds a normal pipe's capacity, without snapshots.
                let chunk = "x".repeat(4096);
                for _ in 0..1024 {
                    println!("{chunk}");
                    eprintln!("{chunk}");
                }
                println!("flood-stdout-done");
                eprintln!("flood-stderr-done");
            }
            "long-line" => {
                let chunk = [b'x'; 8192];
                let mut stdout = io::stdout().lock();
                for _ in 0..128 {
                    stdout.write_all(&chunk).expect("fixture long line");
                }
                stdout
                    .write_all(b"\nafter-long-line\n")
                    .expect("fixture next line");
            }
            _ => println!("echo:{line}"),
        }
        io::stdout().flush().expect("fixture stdout flush");
        io::stderr().flush().expect("fixture stderr flush");
    }
}
