# Seamless Host Updates & Decoupled Supervision Plan

**Date:** 2026-11-29  
**Baseline:** `origin/main` (`f30b43c`)  
**Branch:** `feat/seamless-host-updates` (`V:\hm\server`)  
**Scope:** Both Linux (`systemd`) and Windows (Task Scheduler / future Service), plus Launcher (`V:\launcher`) UI and reconnect integration.  
**Legacy Compatibility Policy:** Vesta Server is pre-release with no published official builds. Do **not** preserve legacy standalone single-server updater flows, `in_process` Host workers, or flat `<root>/bin` upgrade migrations. Make a clean cut to the Host model.

---

## 1. Product Goals & Non-Negotiable Requirements

Make Vesta Server updates effortless: in **95%+ of releases**, server owners should not have to worry about clicking **Update**—or even notice an automated update happened.

1. **Seamless 1-click experience & minimal downtime:** Routine updates complete in **~1–3 seconds** of Agent reconnect time with **zero player disconnects**.
2. **Easy automation:** Native Host-level update policies (channel, background pre-staging, auto-apply for zero-downtime updates, optional maintenance windows, and per-server "restart when 0 players" rules for rare supervisor updates).
3. **In the App, not a script:** Triggered, monitored, and configured inside the Vesta Launcher—no SSH or `sudo bash install.sh` reruns.
4. **Non-blocking:** Background download/verification blocks nothing; preparing/draining blocks only *new* heavy mutating jobs so in-flight work finishes cleanly without starvation; Minecraft gameplay and console stay live.
5. **Never kills the running game process:** `vesta-agent` hot-swaps while every Minecraft server stays alive under its own `vesta-supervisor`.
6. **Fast:** Releases are pre-staged and verified on disk before cutover; cutover itself is an atomic pointer flip + quick Agent restart.
7. **Self-healing rollback:** If a candidate crashes on boot, fails DB migration, or fails to reattach to every live `vesta-supervisor`, the Host automatically restores the previous release and pre-cutover DB snapshots—while games remain online.
8. **Host-level delegable permission:** Managed via a Host-level capability (`host.updates.manage`, granted automatically to Host Owners and delegable to trusted Host collaborators; never grantable on per-server roles).
9. **Cross-platform parity (Linux + Windows):** Shared core verification/state machine with careful, OS-native adapters for systemd vs. Windows process/file semantics.
10. **Clean separation:** Vesta Host updates are completely separate from Minecraft server software / loader / modpack updates.

---

## 2. Target Architecture: *"Agent Swaps Live, Games Don't Blink"*

```text
Launcher (1-click / Auto-policy / Transparent ~2s Reconnect)
   │  HTTPS / SSE ("host.restarting", "503 host_updating" retry)
   ▼
vesta-agent  (unprivileged, hot-swapped in ~1-3s, holds ALL product logic)
   │  ├── local trigger ────────▶ vesta-updater (tiny privileged/OS-native swap helper:
   │  │                                          re-verifies Ed25519 + SHA-256, flips pointer,
   │  │                                          snapshots DBs, restarts agent, verifies health,
   │  │                                          auto-rolls back on failure)
   │  └── local IPC (stable v1) ─▶ vesta-supervisor #1 (outside Agent cgroup/Job) ──▶ Java (live!)
   │                            ─▶ vesta-supervisor #2 (outside Agent cgroup/Job) ──▶ Java (live!)
```

### Core Invariants

1. **One process model—universal thin per-server supervision:**
   - Remove the `in_process` vs. `separate` toggle for Host-managed servers (`crates/vesta-control/src/host.rs`, `crates/vesta-control/src/machine/imports/commit.rs`, `apps/vesta-agent/src/host_mode.rs`).
   - Every Host-managed server runs under its own `vesta-supervisor`.
   - Keep `vesta-supervisor` ruthlessly minimal: spawn Java from its validated launch binding, own stdio pipes + bounded console ring buffer, track generation/PID/start-time/exit, and speak a small versioned local IPC protocol (`wire.rs`). All product features stay in `vesta-agent`.
   - Because `vesta-supervisor` rarely changes and `vesta-agent` preserves compatibility with the running supervisor IPC version across routine releases, **95%+ of Vesta updates are Agent-only hot-swaps**.
2. **Lazy per-server supervisor upgrades:**
   - `vesta-agent` resolves `vesta-supervisor` as a sibling executable next to `current_exe()` (`apps/vesta-agent/src/supervision.rs`).
   - After an Agent hot-swap from `0.5.0` to `0.5.1`, the new `0.5.1/vesta-agent` reattaches to already-running `0.5.0/vesta-supervisor` processes without restarting games.
   - The next time any individual Minecraft server stops and starts again, `0.5.1/vesta-agent` launches `0.5.1/vesta-supervisor`.
   - Servers still running an older supervisor binary report `supervisor_update_pending: true` in status so the UI can show a subtle indicator or apply on an empty-server maintenance rule.
   - Only a release explicitly declaring a **breaking** supervisor IPC or Host-wide maintenance requirement in its signed manifest requires a game restart; it never silently kills a live game.
3. **Versioned immutable payload layout (both OSes):**
   ```text
   Linux:   /usr/local/lib/vesta/
            ├── vesta-updater            (root:root, 0755, tiny & stable)
            ├── current -> releases/0.5.1
            ├── previous -> releases/0.5.0
            └── releases/
                ├── 0.5.0/  { vesta-agent, vesta-supervisor, vesta, manifest.json }
                └── 0.5.1/  { vesta-agent, vesta-supervisor, vesta, manifest.json }

   Windows: <install-root>\
            ├── vesta-updater.exe        (tiny & stable bootstrapper + swapper)
            ├── current.json             (atomic temp+rename pointer to releases\<ver>)
            ├── previous.json            (pointer to last known-good release)
            └── releases\
                ├── 0.5.0\  { vesta-agent.exe, vesta-supervisor.exe, vesta.exe, manifest.json }
                └── 0.5.1\  { vesta-agent.exe, vesta-supervisor.exe, vesta.exe, manifest.json }
   ```
   - Never overwrite binaries in place. On Windows, a locked `releases\0.5.0\vesta-supervisor.exe` can run for weeks while `releases\0.5.1\vesta-agent.exe` is active; GC deletes old release directories only when unused (ignoring `ERROR_SHARING_VIOLATION` and retrying on later startups/ticks).

---

## 3. Concurrency & Blocking: The 3-Phase `UpdateBarrier`

To prevent race conditions (e.g., cutting over mid-software-upgrade or mid-backup) **and** prevent starvation (cascading new jobs keeping an update waiting indefinitely), introduce a single Host-wide `Arc<UpdateBarrier>` shared across `host_mode`, `host_router`, `machine::imports::Jobs`, `machine::creates`, and every `Worker` service.

### Barrier States

```rust
pub enum UpdatePhase {
    Idle,
    /// Downloading & verifying into isolated updates/staging/<ver>/; blocks NOTHING.
    Staging { target_version: String, progress_bytes: u64, total_bytes: Option<u64> },
    /// Admission fence UP: in-flight WorkGuards finish cleanly; new heavy jobs are rejected.
    Preparing { target_version: String, started_at: DateTime<Utc>, blockers: Vec<ActiveWorkSummary> },
    /// Active WorkGuards == 0: DB writes return 503 host_updating; snapshot + swap running.
    Cutover { target_version: String },
}
```

### RAII `WorkGuard` Contract

Every heavy or long-running mutating operation acquires `barrier.try_enter_work(WorkKind, server_id, label) -> Result<WorkGuard, BarrierRejected>` before starting work and holds the `WorkGuard` until completion/cleanup:

- **Fenced in `Preparing` (rejected with `409 host_update_preparing` + active blocker summary):**
  - Minecraft software installs / upgrades (`crates/vesta-control/src/software/`)
  - Backups and restores (`crates/vesta-control/src/backups/`) — **scheduled** backups see the fence and defer automatically until after cutover instead of logging an error
  - Server imports, creates, and deletes (`crates/vesta-control/src/machine/imports/`, `machine/creates/`)
  - Server lifecycle transitions: `start` / `stop` / `restart` (keeps the live supervisor generation set frozen for cutover verification)
  - Resource pack hosting/publish/sync jobs (`crates/vesta-control/src/resource_packs/hosting/`)
  - SFTP writes & destructive file mutations (`crates/vesta-control/src/sftp/`, file upload/write routes)
  - Operations queue new job claims (`crates/vesta-control/src/operations/queue.rs`)
  - Automation scheduled actions (`crates/vesta-control/src/host.rs`)
- **Remains ALLOWED during `Staging` and `Preparing`:**
  - All Minecraft gameplay & player traffic (owned by `vesta-supervisor`)
  - Live console viewing & sending game commands to running servers
  - All read-only Host & server queries (status, dashboards, files listing, logs, metrics, settings reads)
  - Already in-flight `WorkGuard` jobs (never killed; allowed to finish cleanly)
- **During `Cutover` (~1–3s):**
  - All Host and server DB/mutation endpoints return `503 host_updating` with `Retry-After: 2`.
  - Minecraft gameplay stays live; console output buffers inside each `vesta-supervisor`'s ring buffer.

### Manual vs. Automated Drain Rules

- **Manual 1-click Apply (`POST /v1/host/update/apply`):**
  - If not already pre-staged, runs `Staging` first (non-blocking).
  - Enters `Preparing` immediately (raising the fence so new jobs cannot starve it).
  - If `active_work == 0` (the common case), drain takes **0 ms** and transitions straight to `Cutover`.
  - If work is in flight, emits `update.draining` with the exact blocker list (e.g., *"Paper upgrade on Survival"*); owner can call `POST /v1/host/update/cancel` at any time during `Staging` or `Preparing` to drop the fence immediately.
- **Automated Policy Apply:**
  - Pre-stages in the background silently (`Staging` blocks nothing).
  - Calls `barrier.try_enter_cutover_if_idle()`—if **any** heavy job is currently running, it does **not** raise the `Preparing` fence; it backs off (e.g. 2 minutes) and retries when idle so automated updates never unexpectedly block an admin's workflow.

---

## 4. Host-Level Permissions

Align with the existing Host capability system (`crates/vesta-control/src/identity/capability.rs` & `crates/vesta-control/src/machine/access.rs`):

- Add **`Capability::HostUpdatesManage`** with stable persisted ID **`"host.updates.manage"`**:
  - Classified in `HOST_MANAGEMENT` and `host_scoped() == true` (delegable at Host scope; rejected on per-server role grants).
  - Automatically held by `HostRole::PrimaryOwner` and `HostRole::Owner`.
  - Grantable to specific Host accounts via `/v1/host/manage/*` (Host Access UI).
- **Route authorization:**
  - `GET /v1/host/update` & `GET /v1/host/update/events` → requires `HostView` (`host.view`) so collaborators can see current version and why a Host is briefly updating (policy/config details remain redaction-safe or scoped appropriately).
  - `POST /v1/host/update/check`, `POST /v1/host/update/apply`, `POST /v1/host/update/cancel`, `PATCH /v1/host/update/policy` → requires `HostUpdatesManage` (`host.updates.manage`).

---

## 5. Platform-Specific Design (Linux & Windows)

### 5.1 Linux (`systemd` System Installation)

1. **Privilege separation without always-running root daemons:**
   - `vesta.service` continues running `vesta-agent` as unprivileged `User=vesta` with `ProtectSystem=strict`, `ReadWritePaths=/var/lib/vesta`, and `NoNewPrivileges=true`.
   - Install a socket-activated root unit pair:
     - `/etc/systemd/system/vesta-updater.socket` (Unix socket owned by `root:vesta`, mode `0660`, e.g. `/run/vesta-updater/updater.sock`).
     - `/etc/systemd/system/vesta-updater.service` (`User=root`, `Type=oneshot`, exits immediately after swap/rollback).
   - `vesta-agent` stages the downloaded bundle under `/var/lib/vesta/updates/staging/<ver>/`, then sends a small structured request over `vesta-updater.socket`.
   - **`vesta-updater` trusts NOTHING from `/var/lib/vesta` blindly:** it re-verifies the Ed25519 signature, target architecture, expiry, anti-rollback sequence floor (stored in root-owned `/var/lib/vesta-updater/state.json` or `/etc/vesta/updater-state.json`), and SHA-256 of every opened binary file against the root-owned pinned release public key before copying into `/usr/local/lib/vesta/releases/<ver>/`.
   - Even a compromised mod running under `vesta` cannot install unsigned code or downgrade.
2. **Decoupled supervisor survival across `systemctl restart vesta.service`:**
   - Change `vesta.service` in `apps/vesta-setup/src/linux-service.sh`:
     - `ExecStart=/usr/local/lib/vesta/current/vesta-agent host $root/host.toml`
     - **`KillMode=process`** (replacing `KillMode=mixed`!) and **`SendSIGKILL=no`** (or explicit graceful timeout) so stopping/restarting `vesta.service` sends `SIGTERM` **only** to `vesta-agent` and never signals detached `vesta-supervisor` or `java` processes.
   - Update Linux `vesta-supervisor` spawn (`crates/vesta-supervisor/src/lib.rs`) to call `setsid()` in `pre_exec` (replacing bare `process_group(0)`) so each supervisor runs in its own session with clean signal detachment.
   - Compile, fix any `cfg(target_os = "linux")` gaps, and runtime-verify `vesta-supervisor` on Linux (currently uncompiled/unrun per `docs/operations/supervisor.md:3`).
   - *(Future H11 note: when per-server Linux users land later, `vesta-supervisor` moves cleanly into per-server systemd units/scopes in `vesta-servers.slice` without changing the IPC or updater design.)*
3. **Atomic pointer & self-updating `vesta-updater`:**
   - Flip `/usr/local/lib/vesta/current` via temporary symlink + atomic `rename(2)`.
   - If a verified release ships a newer `vesta-updater`, install via temp file + atomic `rename(2)` over `/usr/local/lib/vesta/vesta-updater`.

### 5.2 Windows (Task Scheduler / Future Service)

1. **Stable bootstrapper + `current.json` pointer (no symlinks required):**
   - Avoid NTFS symlinks (which require Administrator or Developer Mode).
   - Task Scheduler (and future Windows Service) registers `<install-root>\vesta-updater.exe run --root <data-root>`.
   - `vesta-updater.exe run` reads `<install-root>\current.json`, spawns `releases\<ver>\vesta-agent.exe host <host.toml>`, monitors it, and handles update handoffs requested via a local account-protected named pipe (`\\.\pipe\vesta-updater-<account-hash>`).
   - **Critical Windows Job Object invariant:** `vesta-updater.exe` must **never** place `vesta-agent.exe` into a Job Object that disallows `JOB_OBJECT_LIMIT_BREAKAWAY_OK`, so `vesta-supervisor.exe` can always break away cleanly via `CREATE_BREAKAWAY_FROM_JOB` (`crates/vesta-supervisor/src/lib.rs:89`, `pipe_security.rs:212`).
2. **Locked `.exe` files & self-update:**
   - Because each release lives in its own immutable `releases\<ver>\` directory, running `releases\0.5.0\vesta-supervisor.exe` processes stay locked without blocking `0.5.1` activation at all.
   - When `vesta-updater.exe` itself needs an update: rename running `vesta-updater.exe` → `vesta-updater.old.exe`, move verified new binary to `vesta-updater.exe`, and clean up `.old.exe` on next startup.
   - GC of obsolete `releases\<old>\` directories attempts removal opportunistically and ignores sharing violations while any old supervisor is still running.
3. **Security verification parity:**
   - `vesta-updater.exe` runs the exact same Ed25519 signature, SHA-256, target, and anti-rollback verification before writing `releases\<ver>\` or updating `current.json`.

---

## 6. Cutover, Readiness Trial, & Automatic Rollback State Machine

Executed durably by `vesta-updater` (journaled to `<updater-state>/transaction.json` so power loss mid-swap recovers cleanly):

1. **Pre-cutover handoff from old `vesta-agent`:**
   - Old `vesta-agent` drains `UpdateBarrier` to `0` active `WorkGuard`s, enters `Cutover` (`503 host_updating`), broadcasts `host.restarting { toVersion, etaSec: 3 }` over SSE, collects the **Live Supervisor Manifest** (`Vec<{ server_id, supervisor_pid, generation_id, supervisor_version }>`), flushes and cleanly closes SQLite connections (`host.db` + all server DBs), and hands control to `vesta-updater`.
2. **Pre-cutover SQLite snapshot:**
   - Using `rusqlite`'s online backup API (already present in `crates/vesta-state/src/database.rs:626`) or clean closed-DB copy, snapshot `host.db` and registered server DBs into `<data-root>/updates/snapshots/<prev-ver>/`.
3. **Activate candidate & run readiness trial (15s timeout):**
   - Atomically flip `current` → `<new-ver>` (preserving `previous` → `<prev-ver>`).
   - Start `<new-ver>/vesta-agent` with `--update-trial <trial-token-path>` (gating remote mutations while allowing readiness verification).
   - Candidate `vesta-agent` verifies:
     1. Exact running version matches `<new-ver>`.
     2. Host TLS identity & `host.db` open + migrations succeed.
     3. Every live server in the **Live Supervisor Manifest** reattaches successfully over local IPC and reports the **exact same `generation_id`**.
   - Candidate writes signed/atomic readiness receipt and opens normal remote traffic.
4. **Commit OR Automatic Rollback:**
   - **Success:** Mark `<new-ver>` committed healthy, clear transaction journal, emit `update.completed` on SSE, record audit event, schedule old-snapshot cleanup.
   - **Failure (process exit, timeout, migration error, or missing supervisor reattach):**
     - Terminate failed candidate `vesta-agent` (never touching supervisors/games!).
     - Restore pre-cutover DB snapshots from `updates/snapshots/<prev-ver>/` (zero lost user edits because remote writes were gated during the trial).
     - Flip `current` back to `<prev-ver>` and start `<prev-ver>/vesta-agent`.
     - Record structured `rolled_back { from_version, failed_version, reason, at }` outcome so the Launcher clearly explains what happened—while every Minecraft server remained online throughout.

---

## 7. Host API (`host-v1`) & Launcher Experience

### 7.1 `host-v1` Update Endpoints (`crates/vesta-transport/src/host_router.rs`)

| Route | Capability | Purpose |
|---|---|---|
| `GET /v1/host/update` | `host.view` | Current version, channel, policy, available/staged release metadata + impact preview (`zero_downtime`, `requires_game_restart`, `pending_supervisors: [{ server_id, running_version, target_version }]`), live `UpdatePhase` (including `draining.blockers`), and last outcome/rollback info. |
| `POST /v1/host/update/check` | `host.updates.manage` | Fetch signed release metadata now; returns updated status. |
| `POST /v1/host/update/apply` | `host.updates.manage` | Start staging (if needed) → raise `Preparing` barrier → cutover when drained. Idempotent if already in progress for same version. |
| `POST /v1/host/update/cancel` | `host.updates.manage` | Cancel during `Staging` or `Preparing` and immediately lower the barrier. Returns `409` if already in `Cutover`. |
| `PATCH /v1/host/update/policy` | `host.updates.manage` | Update `{ channel: "stable" \| "nightly", mode: "automatic" \| "stage_and_notify" \| "manual", auto_stage: bool, window?: { start_hour, end_hour, timezone }, supervisor_restart_policy?: { when_empty_minutes?: u32 } }`. |
| `GET /v1/host/update/events` | `host.view` | Lightweight SSE stream emitting `update.status`, `update.staging_progress`, `update.draining`, `host.restarting { to_version, eta_sec }`, `update.completed`, `update.rolled_back`. |

### 7.2 Launcher (`V:\launcher`) Integration

- **Transparent reconnect (`crates/vesta-server-client` & `vesta-launcher/src-tauri/src/servers/hosts.rs`):**
  - Track per-host `restarting_until` state on `host.restarting` SSE event or `503 host_updating` HTTP response.
  - In `host_using`, transparently retry transient disconnect / `503 host_updating` with tight backoff (`250ms → 500ms → 1s`, up to ~20s) before surfacing an offline error.
  - Keep Host cards and open server workspaces mounted in a calm **"Updating Host…"** indicator instead of flipping to **Offline / Try again**; console streams silently catch up from each supervisor's ring buffer on reconnect.
- **Host Settings UI (`apps/desktop-solid/src/pages/servers/host-settings.tsx`):**
  - New **Updates & Automation** card: current version, channel selector, 3-option policy (`Automatic`, `Stage & Notify`, `Manual`), optional daily window, 1-click **Update Now** with impact preview, live **Preparing / Waiting on [job] + Cancel** bar, and rollback alert if the last update self-reverted.
  - Host Access UI: expose the delegable `host.updates.manage` toggle alongside existing Host capabilities.
  - Per-server indicator: subtle *"Supervisor update pending (applies on next restart)"* badge when a server is still running an older supervisor binary.

---

## 8. Phased Implementation Slices & Verification Gates

Implement strictly one vertical slice at a time; each slice must compile and pass automated tests before moving to the next.

### Slice 1 — Universal Decoupled Supervision in Host Mode (`V:\hm\server`)
- **Goal:** Every Host-managed server runs under `vesta-supervisor` on both Linux and Windows; restarting `vesta-agent` leaves live child processes untouched and reattaches cleanly.
- **Key files:**
  - `crates/vesta-control/src/machine/imports/commit.rs` & `crates/vesta-control/src/machine/creates/` (always configure & open workers with separate supervision)
  - `apps/vesta-agent/src/host_mode.rs` & `apps/vesta-agent/src/supervision.rs` (attach/spawn per-server supervisor for every Host worker; remove `in_process` Host worker path)
  - `crates/vesta-control/src/host.rs` (retire legacy `in_process` Host-mode path / simplify supervision wiring)
  - `crates/vesta-supervisor/src/lib.rs` & `native.rs` (add `setsid()` on Linux; fix any Linux compilation/runtime issues)
  - `apps/vesta-setup/src/linux-service.sh` (switch `vesta.service` from `KillMode=mixed` to `KillMode=process`, `SendSIGKILL=no`)
- **Verification gate:**
  - Automated integration test: start Host mode → start a supervised dummy/stub server process → gracefully stop `vesta-agent` → start a fresh `vesta-agent` instance → verify child PID + `generation_id` stayed alive the entire time and console lines printed *during* the Agent restart are replayed from the ring buffer.
  - Verify compilation & tests on Windows locally and Linux CI/WSL.

### Slice 2 — `UpdateBarrier`, `host.updates.manage`, & Versioned `vesta-updater` (`V:\hm\server`)
- **Goal:** Complete host-wide drain fence, Host update capability, immutable `releases/<ver>/` layout, and `vesta-updater` binary with SQLite snapshot + trial + automatic rollback on Linux and Windows.
- **Key files:**
  - New `crates/vesta-control/src/machine/update_barrier.rs` (`UpdateBarrier`, `WorkGuard`, `UpdatePhase`) wired into imports, creates, software upgrades, backups/restores, pack hosting, SFTP writes, server start/stop/restart, operations queue, and automation.
  - `crates/vesta-control/src/identity/capability.rs` & `machine/access.rs` (add `Capability::HostUpdatesManage` / `host.updates.manage`).
  - `crates/vesta-update/` (versioned `releases/<ver>/` store, transaction journal, pre-cutover SQLite snapshot helper, compatibility/impact evaluator).
  - New `apps/vesta-updater/` binary + Linux `vesta-updater.socket` / `vesta-updater.service` in `apps/vesta-setup/src/linux-service.sh` + Windows `current.json` runner & named-pipe handoff in `apps/vesta-setup/src/platform.rs`.
  - Release packaging / CI updates so signed bundles ship the `vesta-updater` + `releases/<ver>/` contract cleanly.
- **Verification gate:**
  - Unit & integration tests for `UpdateBarrier`: staging blocks nothing; preparing rejects new jobs with `409 host_update_preparing` while letting in-flight `WorkGuard` finish; cancel drops barrier; auto-apply backs off if busy.
  - End-to-end updater test with fake signed release bundles: (a) happy-path hot-swap from `v1` to `v2` while a supervised process stays live; (b) forced-crash candidate `v2-bad` triggers automatic rollback to `v1` + DB snapshot restore while the supervised process stays live; (c) locked Windows `.exe` in `releases/v1/` does not block `v2` activation.

### Slice 3 — `host-v1` Update API, Background Pre-Staging, & Policy Scheduler (`V:\hm\server`)
- **Goal:** Expose the full update control plane over HTTPS/SSE and automate background checks, pre-staging, and policy-driven applies.
- **Key files:**
  - `protocol/host-v1/README.md` (document update routes, schemas, and `host.restarting` SSE events)
  - `crates/vesta-transport/src/host_router.rs` (new `/v1/host/update*` routes + SSE stream + `503 host_updating` middleware during `Cutover`)
  - `apps/vesta-agent/src/host_mode.rs` (background check/pre-stage/policy scheduler + handoff to `vesta-updater`)
- **Verification gate:**
  - HTTP/SSE contract tests covering `host.view` vs `host.updates.manage` authorization, `409 host_update_preparing`, `503 host_updating`, cancel mid-drain, and `host.restarting` emission.

### Slice 4 — Launcher 1-Click UI & Invisible Reconnect (`V:\launcher`)
- **Goal:** Make updates 1-click and virtually invisible inside the desktop Launcher.
- **Key files:**
  - `crates/vesta-server-client/src/host.rs` & `vesta-launcher/src-tauri/src/servers/hosts.rs` (host update client methods, SSE subscription, transparent retry on `host.restarting` / `503 host_updating`)
  - `apps/desktop-solid/src/features/servers/` (host update store/state, smooth "Updating Host…" banner without offline flash)
  - `apps/desktop-solid/src/pages/servers/host-settings.tsx` (**Updates & Automation** card, 1-click update + drain blocker/cancel UI, rollback notice) + Host Access toggle for `host.updates.manage` + per-server *"Supervisor update pending"* pill.
- **Verification gate:**
  - Client retry tests simulating a 2-second Host restart (`host.restarting` → connection drop → `503` → `200` on new version).
  - SolidJS UI checks for idle/available/staging/draining/cancel/updating/rolled-back states and permission gating.
