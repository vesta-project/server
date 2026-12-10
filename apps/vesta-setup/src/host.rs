//! Machine Host launcher for installer first-run: the installed `vesta-agent host`
//! owns Host claim (`/v1/host/discovery`, `/v1/host/claim`) and server creation
//! (`POST /v1/servers`). Setup only publishes an absent-only machine `host.toml`,
//! holds the host lock and supervises that one foreground child.
//! No game process, machine-wide authority, or remote setup-code issuance.
use crate::engine::{self, Receipt, Result};
use fs2::FileExt;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, pem::PemObject};
use sha2::{Digest, Sha256};
use std::{
    fs::OpenOptions,
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpStream},
    path::Path,
    process::{Command, Stdio},
    sync::Arc,
    time::Duration,
};

fn raw_credentials(root: &Path) -> Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)> {
    let cert = engine::read_private(&root.join("private").join("certificate.pem"), 16384)?;
    let key = engine::read_private(&root.join("private").join("key.pem"), 16384)?;
    let certificates: Vec<_> = CertificateDer::pem_slice_iter(&cert)
        .collect::<std::result::Result<_, _>>()
        .map_err(|_| "setup_tls_invalid")?;
    if certificates.len() != 1 {
        return Err("setup_tls_invalid".into());
    }
    let key = PrivateKeyDer::from_pem_slice(&key).map_err(|_| "setup_tls_invalid")?;
    Ok((certificates, key))
}
fn credentials(
    root: &Path,
    receipt: &Receipt,
) -> Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)> {
    let (cert, key) = raw_credentials(root)?;
    if hex::encode(Sha256::digest(cert[0].as_ref())) != receipt.tls_sha256 {
        return Err("setup_tls_identity_changed".into());
    }
    Ok((cert, key))
}
pub fn identity_fingerprint(root: &Path) -> Result<String> {
    let (cert, key) = raw_credentials(root)?;
    let fingerprint = hex::encode(Sha256::digest(cert[0].as_ref()));
    rustls::ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|_| "setup_tls_invalid")?
        .with_no_client_auth()
        .with_single_cert(cert, key)
        .map_err(|_| "setup_tls_invalid")?;
    Ok(fingerprint)
}
pub(crate) struct HostLease {
    pub(crate) root: std::path::PathBuf,
    _file: std::fs::File,
}
pub(crate) fn acquire_host_lease(root: &Path) -> Result<HostLease> {
    engine::guard(&root.join("private/uninstall-pending"))?;
    engine::read_receipt(root)?;
    let directory = vesta_state::StateDirectory::new(root.join("private"), None)
        .map_err(|_| "setup_private_directory_refused")?;
    directory
        .prepare()
        .map_err(|_| "setup_private_directory_refused")?;
    let lock_path = root.join("private").join("host.lock");
    engine::guard(&lock_path)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .map_err(|_| "setup_host_lock_failed")?;
    directory
        .tighten_file(&lock_path)
        .map_err(|_| "setup_private_permissions_failed")?;
    lock.try_lock_exclusive()
        .map_err(|_| "setup_host_already_running")?;
    if root.join("private/uninstall-pending").exists() {
        return Err("setup_uninstall_pending".into());
    }
    Ok(HostLease {
        root: root.to_owned(),
        _file: lock,
    })
}
pub fn serve(root: &Path) -> Result<()> {
    // Covers the immutable bootstrap, selected setup wrapper and the Host child.
    // Keep the watchdog alive through all inner resource destructors.
    let monitor =
        vesta_control::shutdown_signal::ShutdownMonitor::register().map_err(str::to_owned)?;
    let watchdog = vesta_control::process_shutdown::ExitWatchdog::arm(monitor.observer())
        .map_err(str::to_owned)?;
    let result = serve_monitored(root, &monitor, &watchdog);
    monitor.complete();
    watchdog.finish();
    result
}
fn serve_monitored(
    root: &Path,
    monitor: &vesta_control::shutdown_signal::ShutdownMonitor,
    watchdog: &vesta_control::process_shutdown::ExitWatchdog,
) -> Result<()> {
    let shutdown = monitor.observer();
    crate::activation::ensure_host_running(&shutdown)?;
    if crate::activation::delegate_host(root, &shutdown)?.is_some() {
        return Ok(());
    }
    engine::guard(&root.join("private/uninstall-pending"))?;
    if root.join("private/uninstall-pending").exists() {
        return Err("setup_uninstall_pending".into());
    }
    let receipt = engine::read_receipt(root)?;
    let lease = acquire_host_lease(root)?;
    crate::updates::start_check(root, &receipt.release_manifest_sha256);
    // An explicit new host invocation consumes a previous clean stop request.
    // Hold the host lock first so a duplicate invocation cannot cancel a stop.
    let stop = root.join("private").join("stop-request");
    if stop.exists() {
        if engine::read_private(&stop, 128)? != receipt.installation_id.as_bytes() {
            return Err("setup_stop_request_invalid".into());
        }
        std::fs::remove_file(&stop).map_err(|_| "setup_restart_failed")?;
    }
    credentials(root, &receipt)?;
    ensure_host_config(root, &receipt)?;
    run_agent(root, &receipt, &lease, &shutdown, watchdog)
}

/// Host state directory, relative to `host.toml` (the installation root).
const HOST_STATE: &str = "private/host-state";

/// The machine Host configuration `vesta-agent host` reads (see
/// `protocol/host-v1/LAUNCHER_GUIDE.md`). Paths are relative to `host.toml`, which
/// sits at the installation root. First-run wizard installs stay loopback-only;
/// an operator opens the Host to the LAN by editing `local-only`/`bind` and
/// adding `discovery-interfaces`.
fn host_configuration(receipt: &Receipt) -> String {
    let mut text = format!(
        "# Generated once by vesta-setup for `vesta-agent host`. Setup never overwrites this\n\
         # file; edit it to change the Host and restart the host process.\n\
         state = '{HOST_STATE}'\n\
         certificate = 'private/certificate.pem'\n\
         private-key = 'private/key.pem'\n\
         bind = '127.0.0.1'\n\
         port = {}\n\
         local-only = true\n\
         servers = 'servers'\n\
         java-cache = 'java'\n",
        receipt.answers.port
    );
    // A copied export chosen in the wizard becomes the Host's import root, so the
    // owner can import it with `POST /v1/servers {"source":"import","path":...}`.
    // TOML literal strings cannot hold `'`; such a path is left for the operator.
    if let Some(path) = receipt
        .answers
        .existing_server
        .as_deref()
        .and_then(Path::to_str)
        .filter(|p| !p.contains(['\'', '\n', '\r']))
    {
        text.push_str(&format!("import-roots = ['{path}']\n"));
    }
    text
}

/// Absent-only: an existing `host.toml` (generated earlier or operator-edited) is
/// never verified against the template and never replaced.
pub(crate) fn ensure_host_config(root: &Path, receipt: &Receipt) -> Result<()> {
    let target = root.join("host.toml");
    engine::guard(&target)?;
    if target.exists() {
        return Ok(());
    }
    match publish_document(root, "host.toml", host_configuration(receipt).as_bytes()) {
        // A concurrent operator write won the race; theirs stands.
        Err(error) if error == "setup_publication_conflict" => Ok(()),
        other => other,
    }
}

/// Explicit OS-local runtime/entrypoint selection.
///
/// LEFTOVER (pending-only): the Host chooses and downloads Java itself
/// (`java-cache`) and imports go through `POST /v1/servers`, so nothing reads
/// `private/first-server.json` any more. Kept compiling for the CLI and its
/// validation tests until the first-server provisioning code is removed.
pub fn configure_server(
    root: &Path,
    java: std::path::PathBuf,
    adoption_jar: Option<String>,
    adoption_argfile: Option<String>,
    copied_export_confirmed: bool,
) -> Result<()> {
    let receipt = engine::read_receipt(root)?;
    if receipt.phase == "activated" {
        return Err("setup_already_activated_use_app".into());
    }
    let _lock = engine::lock_existing_installation(root)?;
    engine::guard(&java)?;
    if !java.is_file()
        || [adoption_jar.as_ref(), adoption_argfile.as_ref()]
            .into_iter()
            .flatten()
            .any(|p| vesta_control::files::RelativePath::parse(p).is_err())
        || adoption_jar.is_some() && adoption_argfile.is_some()
    {
        return Err("setup_local_configuration_invalid".into());
    }
    if (adoption_jar.is_some() || adoption_argfile.is_some())
        && receipt.answers.existing_server.is_none()
    {
        return Err("setup_copied_export_not_selected".into());
    }
    if receipt.answers.existing_server.is_some()
        && (!copied_export_confirmed || (adoption_jar.is_none() && adoption_argfile.is_none()))
    {
        return Err("setup_confirm_copied_export_required".into());
    }
    let config = vesta_control::onboarding::provisioning::LocalConfiguration {
        java,
        adoption_jar,
        adoption_argfile,
        copied_export_confirmed,
    };
    engine::write_private(
        root,
        "first-server.json",
        &serde_json::to_vec(&config).map_err(|_| "setup_write_failed")?,
    )
}

/// Generated documents publish absent-only, or verify an identical prior effect.
/// A foreign config is never overwritten, including after a lost DB commit.
fn publish_document(root: &Path, relative: &str, bytes: &[u8]) -> Result<()> {
    if !matches!(
        relative,
        "host.toml" | "private/launch.toml" | "private/consumer.json"
    ) {
        return Err("setup_file_invalid".into());
    }
    let target = root.join(relative);
    engine::guard(&target)?;
    if target.exists() {
        return if engine::read_private(&target, 65536)? == bytes {
            Ok(())
        } else {
            Err("setup_publication_conflict".into())
        };
    }
    let stage = root.join("private").join(format!(
        ".setup-publication-{}",
        uuid::Uuid::new_v4().simple()
    ));
    let result = (|| {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&stage)
            .map_err(|_| "setup_write_failed")?;
        let private = vesta_state::StateDirectory::new(root.join("private"), None)
            .map_err(|_| "setup_private_directory_refused")?;
        private
            .tighten_file(&stage)
            .map_err(|_| "setup_private_permissions_failed")?;
        file.write_all(bytes)
            .and_then(|_| file.sync_all())
            .map_err(|_| "setup_write_failed")?;
        drop(file);
        engine::guard(&target)?;
        match std::fs::hard_link(&stage, &target) {
            Ok(()) => (),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if engine::read_private(&target, 65536)? != bytes {
                    return Err("setup_publication_conflict".into());
                }
            }
            Err(_) => return Err("setup_write_failed".into()),
        }
        #[cfg(unix)]
        std::fs::File::open(target.parent().ok_or("setup_path_invalid")?)
            .and_then(|d| d.sync_all())
            .map_err(|_| "setup_write_failed")?;
        Ok(())
    })();
    let cleanup = std::fs::remove_file(&stage);
    if result.is_ok() && cleanup.is_err() {
        return Err("setup_publication_cleanup_failed".into());
    }
    result
}

/// Explicit OS-local command only; never served by any HTTP route. It is the
/// Host's own protected local channel: `vesta-agent setup-code --state <host-state>`
/// asks the running Host for a fresh claim code and prints it to this terminal.
pub fn setup_code(root: &Path) -> Result<()> {
    engine::read_receipt(root)?;
    let agent = agent_path(root);
    engine::guard(&agent)?;
    // Spelled exactly as the Host derives it (`host.toml` state, relative to its
    // directory): the Windows local channel name hashes this path text.
    let base = host_base(root)?;
    let status = Command::new(&agent)
        .arg("setup-code")
        .arg("--json")
        .arg("--state")
        .arg(base.join(HOST_STATE))
        .current_dir(root)
        .stdin(Stdio::null())
        .status()
        .map_err(|_| "setup_code_unavailable")?;
    if status.success() {
        Ok(())
    } else {
        Err("setup_code_unavailable".into())
    }
}
pub fn ready(receipt: &Receipt) -> bool {
    check_ready(receipt).unwrap_or(false)
}
/// Host readiness: the pinned local endpoint answers `GET /v1/host/discovery`
/// with this installation's TLS fingerprint and a Host identity. The local
/// credentials were already checked against the receipt while building the pin.
fn check_ready(receipt: &Receipt) -> Result<bool> {
    let body = pinned_local_json(
        receipt,
        SocketAddr::from((Ipv4Addr::LOCALHOST, receipt.answers.port)),
        "/v1/host/discovery",
    )?;
    Ok(body["fingerprint"] == receipt.tls_sha256
        && body["protocol"] == "host-v1"
        && body["hostId"]
            .as_str()
            .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok()))
}
pub(crate) fn pinned_local_json(
    receipt: &Receipt,
    address: SocketAddr,
    path: &str,
) -> Result<serde_json::Value> {
    if !address.ip().is_loopback()
        || !matches!(path, "/v1/host/discovery" | "/v1/setup/update-health")
    {
        return Err("setup_probe_target_refused".into());
    }
    let root = &receipt.answers.root;
    let (certificates, _) = credentials(root, receipt)?;
    let mut roots = rustls::RootCertStore::empty();
    for cert in certificates {
        roots.add(cert).map_err(|_| "setup_tls_invalid")?;
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|_| "setup_tls_invalid")?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let name = ServerName::try_from("localhost").map_err(|_| "setup_tls_invalid")?;
    let connection =
        rustls::ClientConnection::new(Arc::new(config), name).map_err(|_| "setup_tls_invalid")?;
    let addr = address;
    let socket = TcpStream::connect_timeout(&addr, Duration::from_millis(300))
        .map_err(|_| "setup_host_not_ready")?;
    socket
        .set_read_timeout(Some(Duration::from_millis(500)))
        .map_err(|_| "setup_host_not_ready")?;
    socket
        .set_write_timeout(Some(Duration::from_millis(500)))
        .map_err(|_| "setup_host_not_ready")?;
    let mut stream = rustls::StreamOwned::new(connection, socket);
    stream
        .write_all(
            format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .map_err(|_| "setup_host_not_ready")?;
    let mut bytes = Vec::new();
    // The server closes its underlying socket after the response. A missing TLS
    // close_notify after the complete HTTP body is harmless for this bounded probe.
    let mut buffer = [0; 1024];
    loop {
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => {
                bytes.extend_from_slice(&buffer[..n]);
                if bytes.len() > 4096 {
                    return Err("setup_response_invalid".into());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(_) => return Err("setup_host_not_ready".into()),
        }
    }
    let delimiter = bytes
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("setup_response_invalid")?;
    if !bytes.starts_with(b"HTTP/1.1 200 ") {
        return Err("setup_probe_status_invalid".into());
    }
    let body: serde_json::Value =
        serde_json::from_slice(&bytes[delimiter + 4..]).map_err(|_| "setup_response_invalid")?;
    Ok(body)
}

pub fn stop(root: &Path) -> Result<()> {
    let receipt = engine::read_receipt(root)?;
    if receipt.phase == "activated" {
        return Err("setup_active_agent_use_agent_stop".into());
    }
    engine::write_private(root, "stop-request", receipt.installation_id.as_bytes())
}
/// RETIRED: the first-server activation handoff no longer exists. The Host is
/// claimed and creates servers over `/v1/host/claim` and `POST /v1/servers`.
pub fn activate(root: &Path) -> Result<()> {
    engine::read_receipt(root)?;
    Err("setup_activate_retired_use_host_claim".into())
}
/// One spelling of the installation root for everything that must agree on the
/// Host's state path text. The Windows local channel name hashes that text, so the
/// Host child and `setup-code` both use the resolved root without a verbatim prefix,
/// however the caller spelled `--root` (short names, mixed separators, `\\?\`).
fn host_base(root: &Path) -> Result<std::path::PathBuf> {
    engine::guard(root)?;
    let resolved = root.canonicalize().map_err(|_| "setup_path_invalid")?;
    Ok(std::path::PathBuf::from(crate::paths::display(&resolved)))
}
fn agent_path(root: &Path) -> std::path::PathBuf {
    root.join("bin").join(if cfg!(windows) {
        "vesta-agent.exe"
    } else {
        "vesta-agent"
    })
}
/// Runs `vesta-agent host <root>/host.toml` in the foreground, holding the host
/// lock through `lease`. The explicit local stop request is forwarded to the child
/// as an interrupt; the process watchdog bounds the drain.
fn run_agent(
    root: &Path,
    receipt: &Receipt,
    lease: &HostLease,
    shutdown: &vesta_control::shutdown_signal::ShutdownObserver,
    watchdog: &vesta_control::process_shutdown::ExitWatchdog,
) -> Result<()> {
    crate::activation::ensure_host_running(shutdown)?;
    if crate::activation::run_registered(root, lease, shutdown)?.is_some() {
        return Ok(());
    }
    let agent = agent_path(root);
    let source = host_base(root)?.join("host.toml");
    engine::guard(&agent)?;
    engine::guard(&source)?;
    crate::activation::ensure_host_running(shutdown)?;
    let mut child = Command::new(agent)
        .arg("host")
        .arg(source)
        .current_dir(root)
        .stdin(Stdio::null())
        .spawn()
        .map_err(|_| "setup_agent_start_failed")?;
    let stopping = root.join("private").join("stop-request");
    let installation = receipt.installation_id.clone();
    let mut last = std::time::Instant::now();
    let result = vesta_control::process_shutdown::wait_owned_child_with_local_stop(
        &mut child,
        shutdown,
        || {
            if last.elapsed() < Duration::from_millis(100) {
                return false;
            }
            last = std::time::Instant::now();
            let requested = stopping.exists()
                && engine::read_private(&stopping, 128).is_ok_and(|b| b == installation.as_bytes());
            if requested {
                watchdog.begin_local();
            }
            requested
        },
    );
    if result.success() {
        Ok(())
    } else {
        Err("setup_agent_exited".into())
    }
}

#[cfg(test)]
mod publication_tests {
    use super::*;
    fn receipt(root: &Path, port: u16) -> Receipt {
        Receipt {
            schema: 1,
            installation_id: "1".repeat(32),
            answers: engine::Answers {
                schema: 1,
                root: root.to_owned(),
                existing_server: None,
                startup: engine::Startup::Manual,
                port,
                external_probe: None,
            },
            release_version: "fixture".into(),
            release_manifest_sha256: "2".repeat(64),
            phase: "installed".into(),
            tls_sha256: "3".repeat(64),
            startup_registered: false,
            external_status: Default::default(),
        }
    }
    #[test]
    fn machine_host_configuration_is_loopback_only_relative_and_absent_only() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("private")).unwrap();
        ensure_host_config(root.path(), &receipt(root.path(), 8443)).unwrap();
        let text = std::fs::read_to_string(root.path().join("host.toml")).unwrap();
        for line in [
            "state = 'private/host-state'",
            "certificate = 'private/certificate.pem'",
            "private-key = 'private/key.pem'",
            "bind = '127.0.0.1'",
            "port = 8443",
            "local-only = true",
            "servers = 'servers'",
            "java-cache = 'java'",
        ] {
            assert!(text.lines().any(|l| l == line), "{line}\n{text}");
        }
        assert!(!text.contains("import-roots"), "{text}");
        // A copied export chosen in the wizard becomes the Host import root.
        let mut with_export = receipt(root.path(), 8443);
        with_export.answers.existing_server = Some(root.path().join("copied-export"));
        let text = host_configuration(&with_export);
        let expected = format!(
            "import-roots = ['{}']",
            root.path().join("copied-export").to_str().unwrap()
        );
        assert!(text.lines().any(|l| l == expected), "{text}");
        // Existing (generated or operator-edited) configuration is never touched,
        // even when it no longer matches what setup would generate.
        std::fs::write(root.path().join("host.toml"), b"state = 'mine'\n").unwrap();
        ensure_host_config(root.path(), &receipt(root.path(), 9000)).unwrap();
        assert_eq!(
            std::fs::read(root.path().join("host.toml")).unwrap(),
            b"state = 'mine'\n"
        );
        assert_eq!(
            std::fs::read_dir(root.path().join("private"))
                .unwrap()
                .count(),
            0
        );
    }
    #[test]
    fn generated_documents_are_idempotent_and_never_replace_foreign_configuration() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("private")).unwrap();
        publish_document(root.path(), "private/launch.toml", b"owned-launch").unwrap();
        publish_document(root.path(), "private/launch.toml", b"owned-launch").unwrap();
        assert!(publish_document(root.path(), "private/launch.toml", b"different-launch").is_err());
        std::fs::write(root.path().join("host.toml"), b"operator-config").unwrap();
        assert!(publish_document(root.path(), "host.toml", b"generated-config").is_err());
        assert_eq!(
            std::fs::read(root.path().join("host.toml")).unwrap(),
            b"operator-config"
        );
        assert!(publish_document(root.path(), "../outside", b"refused").is_err());
        assert_eq!(
            std::fs::read_dir(root.path().join("private"))
                .unwrap()
                .count(),
            1
        );
    }
}
