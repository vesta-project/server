# Vesta host setup

`vesta-setup` installs the signed Vesta host bundle and starts the machine Host (`vesta-agent host`) on a loopback TLS endpoint. First-run is Host claim, then Host create: the launcher claims the Host with a short-lived setup code and a verified Minecraft account (`/v1/host/discovery`, `/v1/host/claim`), and the owner then creates or imports servers with `POST /v1/servers`. Launcher onboarding UI remains future work. Installation updates stay OS-local; the claimed owner is the Host owner. No setup or onboarding action starts Minecraft or accepts its EULA.

The setup CLI targets Windows x86-64, Linux x86-64, and Linux ARM64. Automatic setup-host startup is available on Windows when PowerShell and Task Scheduler are available, and on Linux when the current user's systemd session is available. This setup-host option is distinct from each managed server agent's boot policy. macOS and other targets are unsupported. Windows and isolated Ubuntu 24.04 installation tests are recorded; Linux ARM64 remains untested. There is no live Minecraft launch in this setup path.

Focused verification covers a real Host on a pinned TLS identity, resume/recovery, manual stop/restart, signature and artifact rejection, strict headless input, Windows junction rejection, port rechecks, platform path handling, external-result validation, terminal frame bounds, and 40 captured production-renderer states. Windows interactive uninstall paths have also been exercised through a PTY. Clean Ubuntu terminal testing found an invalid quoted systemd WorkingDirectory, now covered by an explicit systemd parser regression test. Automatic registrations are tested only in the disposable Ubuntu environment, not on the development host. See the dated clean-install reports for actual outcomes and remaining coverage.

## Install interactively

For Linux system installations, follow the [Linux setup guide](LINUX_INSTALL.md). The rest of this guide describes the portable setup flow.

For direct native invocation:

Use exactly one verified release source: an absolute local release directory or an HTTPS release URL. Both require the release manifest SHA-256 pin and the Ed25519 public release key supplied by the distributor.

```text
vesta-setup --bundle-dir <release-directory> \
  --manifest-sha256 <64-hex-character-pin> \
  --release-key <64-hex-character-public-key>
```

For an HTTPS release, replace `--bundle-dir <release-directory>` with `--bundle-url <https-base-url>`. A local release directory contains `manifest.json`, `manifest.sig`, and the listed artifacts. Setup checks the pinned manifest, signature, target, and artifact hashes before installing. Do not copy verification values from an untrusted source.

The interactive wizard chooses a dedicated Vesta host folder, optionally records the location of an existing Minecraft directory, offers the default HTTPS port 8443 or a custom port, checks availability, and asks whether the host should start at user sign-in or manually. A busy default port can be rechecked. The TLS listener is verified after startup. An existing game directory remains in place; Vesta installs to a separate host root. No game files are launched or changed by this setup stage.

`--no-color` disables terminal colors and `--ascii` uses ASCII framing. Setup checks terminal capabilities and may require an interactive terminal for the wizard.

## Headless install and answer-file schema

Headless mode uses the same answer validation as the wizard. It requires both `--answers` and `--yes`:

```text
vesta-setup --bundle-dir <release-directory> \
  --manifest-sha256 <64-hex-character-pin> \
  --release-key <64-hex-character-public-key> \
  --answers <answers.json> --yes
```

Schema version 1 accepts exactly these fields. Paths must be absolute; the host root must be a dedicated directory that does not overlap the optional existing Minecraft directory.

```json
{
  "schema": 1,
  "root": "C:\\Vesta\\hosts\\default",
  "existing_server": null,
  "startup": "manual",
  "port": 8443
}
```

`existing_server` is either `null` or an absolute path to a detected existing Minecraft server directory. `startup` is `manual` or `automatic`. `port` defaults to 8443 when omitted; a custom port must be nonzero and available on IPv4 loopback. The optional `external_probe` field is described below. Unknown fields, relative paths, overlapping paths, link/reparse-point paths, and non-empty unrelated destination folders are rejected. Windows accepts either slash spelling and displays native backslashes; Unix preserves case and literal backslashes in filenames. If setup already began in the destination, rerun with the same answer values and the same release manifest to resume; changing either requires a new host root.

## External reachability checks

An external check is separate from the required local TLS readiness check. Configure an operator-hosted HTTPS probe using `VESTA_SETUP_PROBE_URL=https://probe.example.org/v1/check` before starting interactive setup. The wizard asks before sending the public source address, selected port, and TLS fingerprint to that service. Without a configured probe, setup reports external access as not checked. No third-party checker is silently selected.

Headless answers can include `"external_probe": {"url": "https://probe.example.org/v1/check", "consent": true}`. The URL must be clean HTTPS without credentials, query parameters, or fragments. Explicit consent is required. Probe checks are bounded to eight seconds and reject redirects, oversized or malformed replies, and mismatched request nonces, installation IDs, ports, or TLS fingerprints.

External results are `reachable`, `unreachable`, `unavailable`, or `not_checked`; none prevents a locally ready installation from completing. Local readiness proves that the TLS listener is running on this computer, not that a firewall or router permits internet access. The first-run Host is configured loopback-only (`local-only = true`), so direct public access is expected to be unreachable unless an explicitly configured forwarding path reaches it. Setup does not silently change firewall rules, NAT mappings, or listener exposure.

The stateless service and its deployment contract are documented in [scripts/reachability-probe](../../scripts/reachability-probe/README.md). Deploy it on a separate public network; there is no published Vesta probe URL in this repository. It probes only its request's TCP source address, verifies the pinned Host identity, and accepts no arbitrary target address. A reverse proxy that replaces the source with a private address is unsupported.

## Host lifecycle commands

All lifecycle commands take the installed host root. Quote paths that contain spaces.

```text
vesta-setup status --root <host-root>
vesta-setup host --root <host-root>
vesta-setup stop --root <host-root>
vesta-setup activate --root <host-root>      # retired; always refuses
```

`status` prints JSON with `phase`, `installation_id`, `host_ready` (and `pending_host_ready`, kept as an alias for existing consumers), and the last `external_access` result. Readiness is a pinned-TLS `GET /v1/host/discovery` that must report this installation's certificate fingerprint, `protocol` `host-v1` and a `hostId`; it is not a Minecraft or per-server readiness signal. The external result is a setup-time snapshot, not continuous monitoring.

`host` runs the machine Host in the foreground: it holds the host lock, publishes `<host-root>/host.toml` if absent (never overwriting an existing or operator-edited file) and runs `vesta-agent host <host-root>/host.toml` as its single supervised child. It never starts a per-server `serve` listener or pending setup transport, whatever the receipt phase. The normal installer launches this process in the background so setup can verify the endpoint before it exits.

`stop` writes a local stop request. The running host process notices it shortly, interrupts the Host child and exits cleanly. This does not uninstall Vesta or remove the automatic startup registration. To run the Host again, launch `vesta-setup host --root <host-root>` or rerun setup with its original options.

The generated `host.toml` uses the installation's existing `private/certificate.pem` and `private/key.pem`, state under `private/host-state`, `servers = 'servers'`, `java-cache = 'java'`, the installed port, `bind = '127.0.0.1'` and `local-only = true`. A copied export chosen in the wizard is added as `import-roots`. To expose the Host on the LAN, edit `bind`/`local-only` and add `discovery-interfaces` (see `protocol/host-v1/LAUNCHER_GUIDE.md`), then restart. Setup never regenerates the file.

## Host claim and server create

The TLS leaf fingerprint and installation ID in `private/handoff.json` (`status` `awaiting_host_claim`, `app_uri` `vesta://host?...`) must match the actual endpoint before the launcher sends any account step. The descriptor is public identity, never a setup code or session credential. The endpoint is the Host's: it speaks the Host protocol in `protocol/host-v1/LAUNCHER_GUIDE.md`, and the earlier per-server pending routes (`/api/v3/setup*`, `/api/v3/status`, `/api/v3/manage/*`) no longer exist on it. Their replacements:

| Method/route | Contract |
| --- | --- |
| GET /v1/host/discovery | Public: `hostId`, `protocol`, TLS `fingerprint` and `claimState` (`unclaimed`/`claimed`). A hint; the pinned TLS identity is the authority. No credential. |
| POST /v1/host/pake/start and /pake/finish | Setup-code PAKE bound to this TLS connection and the pinned fingerprint. Replaces the pending invitation. |
| POST /v1/host/accounts/challenge and /accounts/complete | Minecraft account proof under the PAKE token (replaces `/api/v3/manage/minecraft/*`). |
| POST /v1/host/claim | Claims the Host once: the first verified account becomes primary owner and enrolls the device key. Lost-reply retries are idempotent; a second claim is refused. Replaces `POST /api/v3/setup/claim`. |
| POST /v1/host/sessions/challenge and /sessions | Signed device session on later launches (replaces `/api/v3/manage/session*`). |
| POST /v1/servers | Authenticated owner plans a server (`new`, `modpack`, `upload`, `restore` or `import` of a folder under an import root) and receives a `planning` operation (202); never host paths other than an import-root folder. Replaces `POST /api/v3/setup/plan`. |
| GET /v1/host/operations/<id> | Bounded persisted job state, phase, safe error and `review`. Replaces `GET /api/v3/setup/jobs/<uuid>`. |
| POST /v1/host/operations/<id>/apply | `Idempotency-Key`, `If-Match` review digest, warning acknowledgements and the owner's own `eulaAccepted`. Replaces `POST /api/v3/setup/apply`. |

Jobs progress through planning -> review -> applying -> ready/online, or failed/blocked/interrupted. Apply refuses without `eulaAccepted: true` from the owner; setup and the installer never send it, and new servers keep `eula=false` until the owner accepts. Copied EULA/config/world/disabled files keep their exact bytes. Revocation refuses subsequent effects, and sessions do not survive a Host restart.

The Host chooses and downloads its own Java (`java-cache`), so there is no OS-local Java selection. `vesta-setup configure-server` still validates and records `private/first-server.json`, but nothing reads it; it prints that it is unused. `vesta-setup setup-code --root <host-root>` asks the running Host, over its protected local channel, for a fresh claim code and prints it only to the invoking terminal (`vesta-agent setup-code`). Do not include it in logs/reports. It authorizes only the Host claim by a verified account, not an anonymous owner.

The Host is a machine-level service, not a per-server agent, so there is no first-server handoff and no `activated` receipt phase for new installations: the launcher stays on the same pinned TLS identity and `hostId` across restarts, signing in again after each restart. Signed-update activation for Host installations is the Host trial path (`vesta-agent host` under the update trial environment), not the first-server consumer that older installations registered; setup's own `run_registered` no longer starts a first-server agent.
## Startup behavior

Both startup choices start the Host once as setup finishes so the installer can verify it. `manual` means setup does not register automatic startup; it does not mean the host remains stopped after installation. The manually started host lasts for its current process/session and can be stopped with the command above.

`automatic` registers a current-user logon start: a limited, interactive Windows Scheduled Task or a current-user systemd service. It starts at user sign-in/session startup, not at machine boot, and does not create a privileged machine service. This behavior depends on the user's platform session facilities being available.

## Uninstall

Use `vesta uninstall --root <host-root>` or `vesta-setup uninstall --root <host-root>`. Both require interactive confirmation and offer to preserve managed server data by default. Verified Bash and PowerShell bootstrap helpers can also perform uninstall. See [uninstall commands and safety](uninstall.md) for individual-server removal, path scope, Windows completion receipts and recovery.

## Reproduce terminal preview screenshots

The preview export uses the production Rust view constructors and renderer. It creates a new export directory containing `states.json` plus one `.ansi` file per state. The browser viewer renders the exported ANSI frames with xterm; it does not synthesize onboarding content.

From the repository root, export frames into a directory that does not already exist:

```powershell
cargo run -p vesta-setup -- preview --export 'V:\work\setup-frames'
```

Install the pinned preview tools, then start the local-only viewer with an absolute export path:

```powershell
cd scripts/setup-preview
npm ci
node server.mjs --states 'V:\work\setup-frames' --port 4318
```

Open `http://127.0.0.1:4318/`. Use the state selector or left/right arrow keys to move through frames. A direct capture URL is `http://127.0.0.1:4318/?state=<state-id>&capture=1`; capture mode hides the selector and leaves the small preview caption above the terminal.

To reproduce the screenshot set and gallery, leave the viewer running and use an installed Chromium-compatible browser executable. The output directory must be new:

```powershell
node scripts/setup-preview/capture.mjs `
  --browser 'C:\Program Files\Google\Chrome\Application\chrome.exe' `
  --url 'http://127.0.0.1:4318/' `
  --output 'V:\work\setup-captures'
```

The capture script visits each exported state, waits for xterm's write and browser layout to settle, and writes PNG files, a hash manifest, and `gallery.html`. Screenshots should be generated from the compiled Rust export and this viewer so review evidence stays tied to production renderer output.

## Existing server permissions

The folder browser uses the current OS account's read permissions. If AMP owns the server under a different account, setup cannot browse that private directory as your login user. Start a shell as the actual owning account with `sudo -H -u <server-owner> bash`, then run the normal installer command there. The installation and startup registration will belong to that account. Do not substitute `root` just to get past the browser: it would create a root-owned installation. Alternatively use a separate, owner-approved readable copy.

Setup does not change AMP permissions, ownership, services or source files and does not escalate itself. Permission errors leave parent navigation and manual path entry available. While entering a readable absolute path, a bounded contents preview updates before Enter. Channel choices show their latest published tag and install it directly; use an exact release tag to select an older version. Choosing Nightly does not silently enable automatic restarts or activation.

For an interrupted installation, select its existing Vesta folder and choose **Resume this installation** in the independent installer. Review shows the recorded version and restores its original port, startup and connection-check settings. Even if a newer nightly was initially selected, resume verifies the saved release under the same trusted key and requires its exact recorded manifest hash before continuing. If the saved release is unavailable or its proof has changed, setup stops without replacing the installation identity. Headless and explicitly pinned bundle commands still require their original release and settings; they never silently change the requested package. Choosing a new empty Vesta folder remains an alternative. Do not remove or change the AMP source folder to resolve a Vesta resume mismatch.
