//! Linux system installation reuses the signed release loader; development input is explicit.
pub const ERROR_DISPLAYED: &str = "setup_error_displayed";

#[cfg(target_os = "linux")]
pub fn run(args: &[String]) -> Result<(), String> {
    use crate::wizard::{self, linux};
    use std::{
        collections::{BTreeMap, BTreeSet},
        path::PathBuf,
        process::Command,
    };
    let mut values = BTreeMap::new();
    let mut flags = BTreeSet::new();
    let mut forwarded = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let key = args[i].as_str();
        match key {
            "--no-start" | "--no-service" | "--yes" | "--local-only" | "--no-color" | "--ascii" => {
                flags.insert(key);
            }
            "--root" | "--port" | "--name" | "--server-dir" | "--answers" | "--from-dir"
            | "--tag" | "--channel" | "--bundle-url" | "--bundle-dir" | "--manifest-sha256"
            | "--release-key" | "--asset-prefix" => {
                i += 1;
                let value = args
                    .get(i)
                    .filter(|v| !v.starts_with("--"))
                    .ok_or("Missing option value")?;
                if values.insert(key, value.clone()).is_some() {
                    return Err("Duplicate option".into());
                }
                if matches!(key, "--server-dir" | "--answers") {
                    forwarded.extend([key.to_owned(), value.clone()]);
                }
            }
            _ => return Err(format!("Unknown Linux installation option: {key}")),
        }
        i += 1;
    }
    require_root()?;
    let mut terminal =
        wizard::Terminal::new(!flags.contains("--no-color"), !flags.contains("--ascii"));
    let interactive =
        terminal.is_interactive() && !flags.contains("--yes") && !values.contains_key("--answers");
    let mut setup = linux::Setup {
        root: values
            .get("--root")
            .cloned()
            .unwrap_or_else(|| "/var/lib/vesta".into()),
        port: values
            .get("--port")
            .cloned()
            .unwrap_or_else(|| "25500".into()),
        import: values.get("--server-dir").map(String::as_str),
        startup: if flags.contains("--no-service") {
            linux::Startup::Manual
        } else if flags.contains("--no-start") {
            linux::Startup::AtBoot
        } else {
            linux::Startup::Automatic
        },
        name: values
            .get("--name")
            .map(|name| linux::name(name))
            .transpose()?,
        local_only: flags.contains("--local-only"),
    };
    let stage = std::env::temp_dir().join(format!("vesta-linux-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&stage).map_err(|e| e.to_string())?;
    let mut confirmed = false;
    let result = (|| {
        let binaries = if let Some(dir) = values.get("--from-dir") {
            eprintln!("WARNING: UNVERIFIED DEVELOPMENT installation from local binaries.");
            let dir = PathBuf::from(dir)
                .canonicalize()
                .map_err(|e| e.to_string())?;
            if interactive {
                setup.confirm(&mut terminal, "Local development build")?;
                confirmed = true;
            }
            dir
        } else {
            let release = if values.contains_key("--bundle-url")
                || values.contains_key("--bundle-dir")
            {
                crate::release::load(crate::release::Source {
                    local: values.get("--bundle-dir").map(PathBuf::from),
                    base_url: values.get("--bundle-url").cloned(),
                    manifest_sha256: values
                        .get("--manifest-sha256")
                        .cloned()
                        .ok_or("Manifest pin required")?,
                    release_key: values
                        .get("--release-key")
                        .cloned()
                        .ok_or("Release key required")?,
                    asset_prefix: values.get("--asset-prefix").cloned(),
                })?
            } else {
                if values.contains_key("--tag") && values.contains_key("--channel") {
                    return Err("Choose tag or channel".into());
                }
                let tag = match values.get("--tag") {
                    Some(t) => t.clone(),
                    None => {
                        let channel = values.get("--channel").map(String::as_str);
                        if channel.is_some_and(|channel| !matches!(channel, "stable" | "nightly")) {
                            return Err("Invalid channel".into());
                        }
                        let entries = crate::release::official::catalog()?;
                        if interactive && channel.is_none() {
                            wizard::select_package(&mut terminal, &entries)?
                        } else {
                            crate::release::official::latest(&entries, channel != Some("stable"))?
                                .to_owned()
                        }
                    }
                };
                crate::release::official::load(
                    &tag,
                    include_str!("../../../scripts/bootstrap/release-public-key.txt").trim(),
                )?
            };
            if interactive {
                setup.confirm(&mut terminal, &release.manifest.version)?;
                confirmed = true;
            }
            release.install(&stage, &mut |_, _, _| {})?;
            if release.update_metadata_present()? {
                use std::time::{SystemTime, UNIX_EPOCH};
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .ok()
                    .and_then(|elapsed| i64::try_from(elapsed.as_millis()).ok())
                    .ok_or("Updater trust clock unavailable")?;
                let metadata = release.verified_update_metadata(now)?;
                let layout_root = stage.join("updater-layout");
                let layout = vesta_update::ReleaseLayout::new(&layout_root);
                let (manifest, signature) = release.signed_manifest()?;
                layout.install_verified_files(&release.manifest, manifest, signature, &stage)?;
                layout.set_current(&vesta_update::ReleasePointer {
                    version: metadata.version,
                    manifest_sha256: metadata.manifest_sha256,
                    sequence: metadata.sequence,
                    activated_at_ms: now,
                })?;
                let descriptor = stage.join("updater-trust.json");
                let trust = vesta_update::UpdaterState {
                    schema: 1,
                    release_key: release.release_key().to_owned(),
                    channel: metadata.channel,
                    sequence_floor: metadata.sequence,
                    last_seen_ms: now,
                    last_outcome: None,
                };
                let bytes =
                    serde_json::to_vec(&trust).map_err(|_| "Updater trust could not be encoded")?;
                std::fs::write(&descriptor, bytes)
                    .map_err(|_| "Updater trust could not be staged")?;
                forwarded.push("--updater-trust-file".into());
                forwarded.push(descriptor.to_string_lossy().into_owned());
                forwarded.push("--updater-layout".into());
                forwarded.push(layout_root.to_string_lossy().into_owned());
            }
            stage.join("bin")
        };
        if values.contains_key("--port") || (interactive && !setup.existing()) {
            forwarded.extend(["--port".into(), setup.port]);
        }
        if interactive || values.contains_key("--root") {
            forwarded.extend(["--root".into(), setup.root]);
        }
        if let Some(name) = setup.name {
            forwarded.extend(["--name".into(), name]);
        }
        if setup.local_only {
            forwarded.push("--local-only".into());
        }
        if let Some(startup) = setup.startup.option() {
            forwarded.push(startup.into());
        }
        if flags.contains("--yes") {
            forwarded.push("--yes".into());
        }
        let mut installer = Command::new("bash");
        installer
            .arg("-c")
            .arg(SCRIPT)
            .arg("vesta-linux-install")
            .arg("install")
            .arg(binaries)
            .args(forwarded);
        if interactive {
            let output = installer
                .arg("--json")
                .output()
                .map_err(|e| e.to_string())?;
            if !output.status.success() {
                let diagnostics = String::from_utf8_lossy(&output.stderr);
                return Err(diagnostics.lines().rev().find_map(|line| line.strip_prefix("Vesta Server: "))
                    .unwrap_or("The system installer reported an error. Check sudo journalctl -u vesta.service for details.").to_owned());
            }
            return linux::finish(&mut terminal, &output.stdout);
        }
        let status = installer.status().map_err(|e| e.to_string())?;
        if status.success() {
            Ok(())
        } else {
            Err("Linux installation incomplete; correct the reported error and rerun the same command".into())
        }
    })();
    let _ = std::fs::remove_dir_all(stage);
    if confirmed && let Err(ref error) = result {
        linux::show_failure(&mut terminal, error)?;
        return Err(ERROR_DISPLAYED.into());
    }
    result
}
#[cfg(target_os = "linux")]
fn require_root() -> Result<(), String> {
    let output = std::process::Command::new("id")
        .arg("-u")
        .output()
        .map_err(|e| e.to_string())?;
    if output.stdout != b"0\n" {
        return Err("Installing Vesta Server requires root. Run the command with sudo (sudo bash install.sh ...).".into());
    }
    Ok(())
}
#[cfg(target_os = "linux")]
pub fn admin(args: &[std::ffi::OsString]) -> std::process::ExitCode {
    if let Err(e) = require_root() {
        eprintln!("{e}");
        return std::process::ExitCode::FAILURE;
    }
    match std::process::Command::new("bash")
        .arg("-c")
        .arg(SCRIPT)
        .arg("vesta-linux-admin")
        .args(args)
        .status()
    {
        Ok(s) => std::process::ExitCode::from(s.code().unwrap_or(1) as u8),
        Err(e) => {
            eprintln!("{e}");
            std::process::ExitCode::FAILURE
        }
    }
}
#[cfg(target_os = "linux")]
const SCRIPT: &str = include_str!("linux-service.sh");
/// Written by the system installer; its presence marks a system installation.
pub const DATA_ROOT_RECORD: &str = "/usr/local/lib/vesta/data-root";

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    #[test]
    fn linux_unit_is_system_hardened_and_runs_host() {
        let o = std::process::Command::new("bash")
            .args(["-c", SCRIPT, "test", "print-unit", "/var/lib/vesta"])
            .output()
            .unwrap();
        assert!(o.status.success());
        let s = String::from_utf8(o.stdout).unwrap();
        for needle in [
            "User=vesta",
            "KillSignal=SIGTERM",
            "KillMode=process",
            "SendSIGKILL=no",
            "TimeoutStopSec=90",
            "host /var/lib/vesta/host.toml",
            "WantedBy=multi-user.target",
            "NoNewPrivileges=true",
            "ProtectSystem=strict",
            "ProtectHome=false",
        ] {
            assert!(s.contains(needle), "{needle}");
        }
        assert!(!s.contains("ProtectHome=read-only"));
        assert!(!s.contains("ProtectHome=true"));
        assert!(!s.contains("--user"));
        for open in ["/home", "/srv", "/opt", "/mnt", "/var"] {
            assert!(
                !s.contains(&format!("InaccessiblePaths={open}"))
                    && !s.contains(&format!("InaccessiblePaths= {open}")),
                "{open} must stay visible"
            );
        }
    }
    #[test]
    fn linux_rerun_preserves_existing_configuration() {
        let dir = tempfile::tempdir().unwrap();
        let decision = || {
            std::process::Command::new("bash")
                .args(["-c", SCRIPT, "test", "resume-decision"])
                .arg(dir.path())
                .output()
                .unwrap()
                .stdout
        };
        assert_eq!(decision(), b"create\n");
        std::fs::write(dir.path().join("host.toml"), "operator edits").unwrap();
        assert_eq!(decision(), b"preserve\n");
    }
    #[test]
    fn linux_upgrade_stages_before_stopping_and_rolls_back_failed_swap() {
        use std::{
            fs,
            os::unix::fs::{PermissionsExt, symlink},
            process::Command,
        };

        for failure in ["stage", "swap", "start", "none", "guided"] {
            let succeeds = matches!(failure, "none" | "guided");
            let temp = tempfile::Builder::new()
                .prefix("vesta-upgrade-")
                .tempdir()
                .unwrap();
            let path = temp.path();
            for directory in ["lib", "bin", "units", "systemd", "host", "payload", "mock"] {
                fs::create_dir(path.join(directory)).unwrap();
            }
            let script = [
                ("/usr/local/lib/vesta", "lib"),
                ("/usr/local/bin", "bin"),
                ("/etc/systemd/system", "units"),
                ("/run/systemd/system", "systemd"),
                ("/var/lib/vesta-updater", "updater-state"),
            ]
            .into_iter()
            .fold(SCRIPT.to_owned(), |script, (from, to)| {
                script.replace(from, path.join(to).to_str().unwrap())
            });
            let executable = |name: &str, body: &str| {
                let file = path.join(name);
                fs::write(&file, body).unwrap();
                fs::set_permissions(file, fs::Permissions::from_mode(0o755)).unwrap();
            };
            for name in ["vesta", "vesta-agent", "vesta-setup", "vesta-supervisor"] {
                executable(&format!("payload/{name}"), "new");
                executable(&format!("lib/{name}"), "old");
            }
            fs::create_dir_all(path.join("layout/releases/new")).unwrap();
            executable("layout/releases/new/vesta-agent", "versioned new");
            fs::write(path.join("layout/current.json"), "new pointer").unwrap();
            symlink("releases/new", path.join("layout/current")).unwrap();
            fs::create_dir_all(path.join("lib/releases/old")).unwrap();
            executable("lib/releases/old/vesta-agent", "versioned old");
            fs::write(path.join("lib/current.json"), "old pointer").unwrap();
            symlink("releases/old", path.join("lib/current")).unwrap();
            fs::write(path.join("descriptor.json"), "installer trust fixture").unwrap();
            executable(
                "payload/vesta-updater",
                "#!/bin/bash\n[[ $1 == provision-trust && -f $3 ]]\n",
            );
            fs::write(path.join("bin/vesta"), "old wrapper").unwrap();
            fs::write(path.join("units/vesta.service"), "old unit").unwrap();
            fs::write(
                path.join("lib/data-root"),
                path.join("host").to_str().unwrap(),
            )
            .unwrap();
            fs::write(path.join("host/host.toml"), "local-only = true\n").unwrap();
            executable(
                "mock/id",
                "#!/bin/bash\nif [[ $* == '-u vesta' ]]; then echo 222; else echo 0; fi\n",
            );
            executable(
                "mock/getent",
                "#!/bin/bash\necho 'vesta:x:222:222::/:/usr/sbin/nologin'\n",
            );
            executable(
                "mock/install",
                r#"#!/bin/bash
args=()
while (($#)); do
 case $1 in -o|-g) shift 2;; *) args+=("$1"); shift;; esac
done
if [[ $FAILURE == stage && ${args[-1]} == */.install-*/vesta-agent ]]; then exit 1; fi
exec /usr/bin/install "${args[@]}"
"#,
            );
            executable(
                "mock/mv",
                r#"#!/bin/bash
if [[ $FAILURE == swap && $3 == */.install-*/vesta-agent ]]; then exit 1; fi
exec /usr/bin/mv "$@"
"#,
            );
            executable(
                "mock/systemctl",
                r#"#!/bin/bash
echo "$*" >> "$TEST_ROOT/calls"
if [[ $FAILURE == start && $1 == start && $(cat "$TEST_ROOT/lib/vesta-agent") == new ]]; then exit 1; fi
"#,
            );
            executable("payload/vesta", "#!/bin/bash\necho '{\"claimed\":true}'\n");
            let output = Command::new("bash")
                .args(["-c", &script, "test", "install"])
                .arg(path.join("payload"))
                .arg("--root")
                .arg(path.join("host"))
                .arg("--updater-trust-file")
                .arg(path.join("descriptor.json"))
                .arg("--updater-layout")
                .arg(path.join("layout"))
                .args((failure == "guided").then_some("--json"))
                .env(
                    "PATH",
                    format!("{}:/usr/bin:/bin", path.join("mock").display()),
                )
                .env("TEST_ROOT", path)
                .env("FAILURE", failure)
                .output()
                .unwrap();
            assert_eq!(
                output.status.success(),
                succeeds,
                "{failure}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let calls = fs::read_to_string(path.join("calls")).unwrap_or_default();
            assert_eq!(
                calls.contains("stop vesta.service"),
                failure != "stage",
                "{failure}: {calls}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(
                calls.matches("start vesta.service").count(),
                match failure {
                    "stage" => 0,
                    "start" => 2,
                    _ => 1,
                },
                "{calls}"
            );
            let expected = if succeeds { "new" } else { "old" };
            assert_eq!(
                fs::read_to_string(path.join("lib/vesta-agent")).unwrap(),
                expected
            );
            assert_eq!(
                fs::read_to_string(path.join("lib/current.json")).unwrap(),
                format!("{expected} pointer")
            );
            assert_eq!(
                fs::read_to_string(path.join("lib/current/vesta-agent")).unwrap(),
                format!("versioned {expected}")
            );
            if succeeds {
                assert!(
                    fs::read_to_string(path.join("units/vesta.service"))
                        .unwrap()
                        .contains(&format!(
                            "ExecCondition=!{} check-agent-start --state-dir {}",
                            path.join("lib/vesta-updater").display(),
                            path.join("updater-state").display()
                        ))
                );
                assert!(calls.contains("restart vesta-updater.socket"));
            }
            if failure == "guided" {
                let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
                assert_eq!(result["state"], "claimed");
                assert_eq!(result["port"], 25500);
                assert_eq!(result["local_only"], true);
                assert!(result.get("code").is_none());
            }
            if !succeeds {
                assert_eq!(fs::read_to_string(path.join("lib/vesta")).unwrap(), "old");
                assert_eq!(
                    fs::read_to_string(path.join("units/vesta.service")).unwrap(),
                    "old unit"
                );
                assert_eq!(
                    fs::read_to_string(path.join("bin/vesta")).unwrap(),
                    "old wrapper"
                );
            }
            assert_eq!(
                fs::read_to_string(path.join("host/host.toml")).unwrap(),
                "local-only = true\n"
            );
        }
    }
    #[test]
    fn linux_host_update_never_enters_legacy_consumer_health() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("host")).unwrap();
        let error = crate::updates::run(&[
            "activate".into(),
            "--root".into(),
            root.path().display().to_string(),
        ])
        .unwrap_err();
        assert!(error.contains("Host-mode signed update trials"));
    }
    #[test]
    fn linux_import_root_list_and_remove_are_wired() {
        assert!(SCRIPT.contains("import_action=${1:-}"));
        assert!(SCRIPT.contains("add|list|remove)"));
        assert!(SCRIPT.contains("No import folders registered."));
        assert!(SCRIPT.contains("linux-acl remove"));
        assert!(SCRIPT.contains("Import root removed:"));
    }
    #[test]
    fn linux_options_reject_bad_ports_and_unsafe_roots_before_changes() {
        for args in [
            vec!["install", "/missing", "--port", "0"],
            vec!["install", "/missing", "--root", "/"],
            vec!["install", "/missing", "--unknown"],
        ] {
            assert!(
                !std::process::Command::new("bash")
                    .arg("-c")
                    .arg(SCRIPT)
                    .arg("test")
                    .args(args)
                    .status()
                    .unwrap()
                    .success()
            );
        }
    }
}
#[cfg(target_os = "linux")]
pub fn identity(root: &std::path::Path) -> Result<(), String> {
    require_root()?;
    if root.join("key.pem").exists() || root.join("certificate.pem").exists() {
        if root.join("key.pem").exists() && root.join("certificate.pem").exists() {
            return Ok(());
        }
        return Err(
            "Incomplete TLS identity; restore the missing identity file before rerunning".into(),
        );
    }
    let key = rcgen::KeyPair::generate().map_err(|e| e.to_string())?;
    let cert = rcgen::CertificateParams::new(vec!["localhost".into(), "127.0.0.1".into()])
        .map_err(|e| e.to_string())?
        .self_signed(&key)
        .map_err(|e| e.to_string())?;
    std::fs::write(root.join("key.pem"), key.serialize_pem()).map_err(|e| e.to_string())?;
    std::fs::write(root.join("certificate.pem"), cert.pem()).map_err(|e| e.to_string())
}
