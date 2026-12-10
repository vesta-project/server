# Optional server isolation

## Linux Phase 1

Release status is **blocked** on native containment, gameplay, and signed-update acceptance. The profile is an OS-local opt-in for Vesta-managed game roots. A server without an `[isolation]` stanza follows its usual startup path.

```toml
[isolation]
profile = "headless"
runtime-directories = ["/opt/vesta-java/jdk-21"]
```

The target for qualification is a patched Ubuntu 24.04 LTS x86_64 test host with a non-root Vesta service account, distro-managed `/usr/bin/bwrap` that passes its user-namespace probe, and Landlock ABI 2 or newer with Execute and Refer enforcement. A host where the namespace probe is denied is unavailable for this profile. Qualify the administrator-managed JDK 21 layout and workload combinations on that host.

- Use the managed `game` directory under the server base. Keep control documents, state, credentials, backup and restore destinations, sibling servers, and service sockets outside the game, runtime and system mounts. Use trusted parents on an ordinary local filesystem. Admission refuses game symlinks, multiply linked files, special files, and nested mounts. The selected runtime and its parents require root ownership and permissions that withhold writes from the service account. Use the runtime's actual directory path.
- The shared adapter gives the JVM a private mount view, PID and IPC namespaces, a minimal `/dev`, a clean environment, private temp and the normal console pipes. The game tree is writable. Declared runtimes and selected OS library, DNS, CA and time paths are read-only. Landlock applies to process execution using the selected executable and helper, including the ELF interpreters they require. Java bytecode and native libraries loaded in the JVM share the workload's policy.
- Networking follows the host's peer, LAN, loopback and Internet policy. Control listeners reachable from the game require independent authentication and explicit grants. Keep privileged filesystem sockets outside the mounted paths. Apply resource limits through the deployment's usual service controls.
- On a controlled stop, retire a Supervisor with the old launch identity before starting with a changed profile. Starts and restarts use the same policy, including crash recovery and the first start after a stopped software switch. The wrapper PID records generation ownership. JVM metrics remain unknown when that PID is the only identity available. Minecraft readiness is tracked separately.
- Admission failures return `game_isolation_unavailable`. Failures after spawning the wrapper follow the bounded launch-failure path. Vesta retains private preparation state until the child and its I/O are reaped.

## Helper delivery and upgrade order

Nightly checks out `launcher-revision` and builds `vesta-sandbox-exec` against the Server lockfile for Linux x86_64. It verifies the executable header, records the Launcher source and helper SHA-256, and retains the candidate separately from the compatibility bundle. Agent and Supervisor embed the exact expected helper bytes from that build. The running component and helper require root-owned files in a root-owned installation directory. An override or search path that resolves to a different executable fails admission. Builds with no embedded helper identity refuse Linux headless startup.

The compatibility bundle uses the existing artifact list. Its verifier accepts historical signed bundles plus the exact six-component Linux x86_64 list ending in `vesta-updater`, `vesta-sandbox-exec`. A helper-bearing signed package follows a verifier-first compatibility release. Establish which shipped versions can install that compatibility release before staging the helper. Use the normal signed package, versioned installation and updater pipeline to place the verified helper next to Agent and Supervisor. Verify setup, update, missing or corrupt helper, and rollback in disposable roots before making the payload available.

## Native acceptance

Build the pinned helper and runtime fixture on the target in a disposable lab. Build the test binaries with the absolute path to the helper in `VESTA_BUILD_SANDBOX_HELPER`. Stage the test driver and exact helper together under root-owned, service-readable parents. Stage two distinct copies of `vesta-game-fixture`, named `owned-fixture` and `unapproved-fixture`, in a separate root-owned runtime directory with a `read-only` file containing `runtime-readable`. Run the driver as the ordinary lab service account with `VESTA_NATIVE_SERVER_SANDBOX_FIXTURE_RUNTIME` set to that directory and `VESTA_RUN_NATIVE_SERVER_SANDBOX_TEST=1`.

```sh
VESTA_TEST_INHERITED_SENTINEL=1 ./isolated_process --ignored --exact headless_native_permissions_stdio_exit_and_owner_identity --test-threads=1
```

For the Supervisor fixture, stage its driver beside the same helper and place a separate root-owned copy of the Supervisor test executable in a runtime directory. Set `VESTA_NATIVE_SERVER_SANDBOX_SUPERVISOR_FIXTURE` to that copy. Select `isolated_stopped_replacement_retains_policy_and_rejects_another_runtime` with `--ignored --exact`. A native gate requires a successful sandbox startup and the expected canary results. Ordinary test runs list these lab fixtures as ignored.

Run native startup under the installed systemd unit in the disposable lab, with `ProtectSystem=strict` and `ReadWritePaths` pointing to the lab data root. Record the effective mount view and a successful constrained JVM launch. Record authenticated v1 and local CLI/REPL lifecycle, automatic crash restart, reattachment, stopped software replacement, and failures with absent helper, denied namespaces and unsafe roots. Check vanilla and one supported plugin server using independent EULA consent, remote join, DNS, graceful save and stop. Compare the same world and runtime with the profile disabled. The initial budgets are 250 ms median added warm startup, 20 MiB added steady wrapper RSS, and 5% p95 tick and save regression.

## Windows headless profile

The existing Windows profile uses AppContainer, ACL reconciliation, helper protocol 8 for interactive stdin and Stop, and process-family ownership. Ambient OS/application ACL grants and the AppContainer loopback limitation apply.
