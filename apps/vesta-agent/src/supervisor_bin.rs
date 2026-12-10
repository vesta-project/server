//! Per-server process supervisor entrypoint. Started detached by `vesta-agent host`
//! (and formerly by retired `vesta-agent serve`) when `[process] supervision = "separate"`;
//! it has no network listener and launches only the launch definition named by the
//! validated host configuration.
mod shutdown;
mod shutdown_signal;
use std::{path::PathBuf, process::ExitCode};
use vesta_control::{config::HostConfiguration, host::supervised_launch};
use vesta_supervisor::SupervisorConfig;

const USAGE: &str = "Usage: vesta-supervisor [--managed] --host <host.toml> --base <directory>";

fn arguments() -> Option<(PathBuf, PathBuf, bool)> {
    let mut args = std::env::args_os().skip(1).peekable();
    let managed = args
        .next_if_eq(&std::ffi::OsString::from("--managed"))
        .is_some();
    let (mut host, mut base) = (None, None);
    while let Some(flag) = args.next() {
        let value = PathBuf::from(args.next()?);
        match flag.to_str()? {
            "--host" if host.is_none() => host = Some(value),
            "--base" if base.is_none() => base = Some(value),
            _ => return None,
        }
    }
    Some((host?, base?, managed))
}

fn main() -> ExitCode {
    if std::env::args_os().skip(1).eq([
        std::ffi::OsString::from("update"),
        std::ffi::OsString::from("capabilities"),
    ]) {
        println!(
            "{}",
            vesta_state::update_capabilities(vesta_supervisor::wire::VERSION)
        );
        return ExitCode::SUCCESS;
    }
    let Some((host, base, managed)) = arguments() else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    let config = if managed {
        HostConfiguration::load_managed_file(&host, &base)
    } else {
        HostConfiguration::load_file(&host, &base)
    };
    let launch = match config
        .map_err(|e| e.code())
        .and_then(|config| supervised_launch(&config).map_err(|e| e.code()))
    {
        Ok(launch) => launch,
        Err(code) => {
            eprintln!("supervisor_configuration_failed: {code}");
            return ExitCode::FAILURE;
        }
    };
    if launch.state.prepare().is_err() {
        eprintln!("supervisor_state_unavailable");
        return ExitCode::FAILURE;
    }
    let Ok(runtime) = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    else {
        eprintln!("supervisor_runtime_unavailable");
        return ExitCode::FAILURE;
    };
    let config = SupervisorConfig {
        state: launch.state,
        launch: launch.spec,
        launch_identity: launch.identity,
        restart: launch.restart,
    };
    runtime.block_on(async {
        let mut signals = match shutdown_signal::ShutdownSignal::register() {
            Ok(s) => s,
            Err(e) => {
                eprintln!("{e}");
                return ExitCode::FAILURE;
            }
        };
        let watchdog = match shutdown::ExitWatchdog::arm(signals.observer()) {
            Ok(w) => w,
            Err(e) => {
                eprintln!("{e}");
                return ExitCode::FAILURE;
            }
        };
        let stop = async {
            match signals.wait().await {
                Ok(request) => {
                    watchdog.begin(request);
                    request.reason.is_system()
                }
                Err(_) => std::future::pending::<bool>().await,
            }
        };
        let result = vesta_supervisor::run_with_shutdown(config, stop).await;
        signals.complete();
        watchdog.finish();
        match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(code) => {
                eprintln!("{code}");
                ExitCode::FAILURE
            }
        }
    })
}
