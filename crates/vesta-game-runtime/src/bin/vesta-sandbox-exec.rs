// Build the pinned shared helper entrypoint with the Server workspace lockfile.
fn main() {
    #[cfg(target_os = "linux")]
    std::process::exit(vesta_sandbox::landlock_exec::run_landlock_exec_cli(
        std::env::args(),
    ));

    #[cfg(not(target_os = "linux"))]
    std::process::exit(1);
}
