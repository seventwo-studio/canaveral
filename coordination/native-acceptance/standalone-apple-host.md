# Standalone host trial on an Apple host, 2 December 2026

Status: Apple trial passed on one Mac, with one delete failure that a
missing setup step caused and a retry recovered. Linux pending. The
enroll step did not run. Standalone mode stays **fixture-verified only**
under the [acceptance limits](../../docs/standalone-host.md#acceptance-limits):
the contract needs an Apple and a Linux host, each enrolling with local
work present.

## Setup

- One Apple silicon Mac Studio (M4 Max, 14 cores, 36 GB) on macOS 27.2.1
  (26B131), Xcode 27.2, Node.js 26.13, Rust 1.99.1.
- Source `4822ccdd` (`feat/integrate-boundaries`, the integrated head of
  the component boundaries stages), built from a worktree:
  `npm --prefix coordination ci --ignore-scripts`,
  `npm --prefix coordination run build`, and `swift build --product
  CanaveralVMRunner` in `VirtualMachines/`.
- The runner was signed with a stable Apple Development identity, the
  `app.canaveral.vm-runner` identifier and
  `VirtualMachines/Virtualization.entitlements`. `codesign --verify
  --strict` passed, and the signature showed the Apple Development
  authority and the virtualization entitlement. It was not ad hoc signed.
- The daemon ran as the logged-in user inside the GUI login session, as a
  one-shot job started for the trial, not an installed service. Its state
  directory, VM storage, runner copy and image were under the user's
  temporary directory. Nothing was installed system-wide, and nothing
  needed elevated privileges.
- The template was `linux-server` (Linux, arm64, headless, 2 CPU,
  2 GiB, 10 GiB), with the official Ubuntu 24.04 arm64 cloud image as a
  QCOW2 file (617 MB, SHA-256 matching the published image). It had no
  `prepare` section and no guest access, so local creation accepted it.
  Host capacity was exactly one such machine.

```json
{
  "name": "standalone-trial", "provider": "apple", "pollIntervalSeconds": 1,
  "runner": "/ABS/CanaveralVMRunner", "storage": "/ABS/disks",
  "capacity": { "cpu": 2, "memoryMiB": 2048, "diskGiB": 10 },
  "templates": [{ "id": "linux-server", "revision": "1", "os": "linux",
    "arch": "arm64", "mode": "headless", "image": "/ABS/noble-arm64.qcow2",
    "minimum": { "cpu": 2, "memoryMiB": 2048, "diskGiB": 10 }, "memoryStepMiB": 1024 }]
}
```

## Commands

```sh
canaverald --standalone --check --config host.json --state STATE
canaverald local-api credential create --state STATE --owner trial-a \
  --name trial-a --scope host:read --scope host:access --scope host:write \
  --output CREDS/a.token          # and the same for owner trial-b
canaverald --standalone --config host.json --state STATE
curl --unix-socket STATE/local-api/api.sock -H @CREDS/a.hdr http://l/v1/...
```

`CREDS/a.hdr` held the `Authorization: Bearer` line, built from the token
file without printing it. Token and header files were mode 0600 in a 0700
directory. No secret was printed, logged or committed.

## Results

| Step | Result |
| --- | --- |
| `--standalone --check` | `passed`; `apple` runtime prerequisite validation completed |
| Credential create (two owners) | Metadata only on stdout; secrets written once to 0600 files; `list` showed both |
| Daemon start | Logged `{"service":"canaverald","listening":true}` only. `local-api/` was 0700 and `api.sock` 0600. The daemon had no internet sockets at start or after all API calls. The environment had no controller, orchestrator or enrollment variables. No URL, setup file or enrollment token was configured |
| `GET /v1/host` without a credential | 401 `unauthenticated` |
| `GET /v1/host` | 200, `mode: "standalone"`, modules `apple` and `cold-storage` `ready` |
| `GET /v1/host/modules` | 200; `apple` declared lifecycle, files, display, terminal, input and accessibility, with no findings |
| `GET /v1/host/inventory` | 200, the `--inventory` document; `apple-virtualization` `verified` |
| `POST /v1/machines` (owner a) | 201 in 4 s; `observed: "running"`, `ready: true` 8 s after the request |
| Native evidence | `CanaveralVMRunner run <storage>/<native-id>/...` and the `com.apple.Virtualization.VirtualMachine` XPC process were running. Their resident memory grew to about 790 MB. `status.json` showed `phase: "Running"`, and a 10 GiB disk was created. The native ID differed from the public machine ID, as specified |
| `GET /v1/targets/machine:{id}/capabilities` | 200; `state: "ready"`; only `lifecycle` (`start`, `stop`, `delete`), as expected for an image without guest access |
| `POST .../files/list` | 409 `capability_unsupported` |
| Owner b: `GET /v1/machines` | `[]` |
| Owner b: `GET /v1/machines/{id}`, capabilities, `lifecycle/stop` on owner a's machine | 404 `not_found` each; the machine kept running |
| Owner b: create while a's machine held capacity | 409 `conflict` ("insufficient unreserved capacity"); no storage created |
| `GET /v1/leases` | 404 `not_found` |
| Request with an `Origin` header | 403 `forbidden` |
| `POST .../lifecycle/stop` | `stopped` 10 s later; `status.json` `stopReason: "guest"`; no runner or VZ process remained |
| `POST .../lifecycle/start`, then `stop` | `running` in 6 s; `stopped` 10 s after stop; no native process remained |
| `POST .../lifecycle/delete`, first attempt | **Failed closed**: 409 `helper_cancellation_uncertain`, `outcome: "unknown"`. The machine became `unknown`, the reservation stayed held and storage stayed in place. See [delete failure](#delete-failure) |
| `POST .../lifecycle/delete`, retry after installing the helper | 200 `observed: "deleted"` in under 1 s. The deletion journal was `complete`, the storage root was empty, the admission row showed `held=0`, and `GET` returned 404 |
| Capacity release | Owner b's create, refused earlier, now returned 201. It reached `running` in 11 s, and owner a got 404 on it. Stop took 9 s and the first delete attempt succeeded. Both admission rows showed `held=0`, storage was empty and both owners' lists were `[]` |
| Daemon stop (SIGTERM) | Exit 0 and the socket was removed. No runner or VZ process remained. The daemon log held only the listening line |

## Delete failure

The Apple provider removes owned storage through the Rust
`apple-native-helper`. It looks for the helper beside the built
`providers/apple.js`, or at the path set by `nativeHelper`
(`coordination/src/providers/apple.ts:351`). The trial built
coordination and the Swift runner as
[running.md](../../docs/running.md) describes for Apple hosts, but not
the Rust helpers, so the helper was absent.

- **Fact.** The deletion journal reached `planned`, and the `quarantine`
  helper call failed (`coordination/src/providers/apple.ts:803`). The
  local API changed every error into `helper_cancellation_uncertain`
  (`coordination/src/host/local-api/machines.ts:197`). The daemon logged
  nothing, so the cause was found by reading the journal and the code.
- **Fact.** After `cargo build -p canaveral-apple-native -p
  canaveral-mobile-native --bins --locked` and
  `node script/prepare_native.mjs`, the same delete request succeeded
  with the same deletion ID. No daemon restart was needed. The
  uncertain-operation recovery worked: nothing was released before
  removal was proven.
- **Gap.** `canaverald --check` and the `apple` module status passed
  without the helper (`coordination/src/providers/apple.ts:412`), and
  local creation advertised `delete`
  (`coordination/src/host.ts:2703`). A host can therefore create local
  machines that it cannot delete. The Apple section of `running.md` does
  not say to build the helpers from source. Packaged releases include
  the helper (`script/prepare_native.mjs`). Whether a packaged host
  passes this step was not tested.
- **Observation.** The credential and host identity lock files
  (`credentials.lock.sqlite`, `host-identity.lock.sqlite`), and the
  socket marker database, are mode 0644. They sit inside the 0700
  `local-api` directory, so other users cannot reach them.
- **Observation.** No `console.log` appeared beside `status.json` for the
  headless Linux guest during these short runs, so guest boot progress
  was not observed beyond the hypervisor state and the guest-initiated
  graceful shutdown.

## Not done

- **Linux leg:** not run. Native acceptance still needs a Linux host.
- **Enroll with local work present:** not run, because contacting a
  controller was outside this trial's authorization.
- **Capability routes beyond lifecycle:** files, terminal, display, input
  and accessibility need a guest-access template, and local creation
  refuses templates that need preparation. They were not exercised.
- Credential revocation during an open session, loopback TCP, a daemon
  restart with a running local machine, power-off and an Apple host
  installed from a packaged release were outside this trial.

## Cleanup

The daemon stopped, and the one-shot session job was removed. No
`canaverald`, `CanaveralVMRunner` or `com.apple.Virtualization.VirtualMachine`
process remained. The trial's temporary directory was deleted: state,
credentials, socket, VM disks, the runner copy and the image clone.
Build output was also deleted: coordination `dist` and `node_modules`,
the Swift `.build`, the Cargo `target` and the packaged `native`
directory. No download was made.
