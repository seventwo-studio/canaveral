# Canaveral VM drivers

`Driver` is a synchronous, platform-neutral interface. Prepare persists an
immutable specification and returns a private, serializable ownership handle
and any host paths chosen for the requested serial log and agent channel. Use
`list` to rediscover owned instances on restart. Each start returns a `RunRef`.
Use its generation on all run mutations, including stop and deadline renewal.
Observation returns the current generation, including for interrupted launches.
Stale-generation requests are refused before changing the current run.

`Refused` means the operation made no lifecycle change, `Failed` gives a known
resulting state, and `OutcomeUnknown` requires observation before deciding what
to do next. Errors carry an `ErrorCode`. `ExitedUnverified` establishes
containment without pre-exit hypervisor halt evidence. To reuse its overlay,
explicitly acknowledge that exit on the observed generation. A previous boot's
generation is stopped. An expired intent that never published a PID is stopped
once the driver acquires the instance lock. `testing::driver_conformance` runs
these transitions against replaceable driver fixtures.

## Linux QEMU

Supply absolute paths to trusted native-architecture QEMU and `qemu-img`
binaries, and a helper executable with early dispatch to `run_helper`. Use
ordinary ELF executables without set-ID bits or file capabilities. Launch
marks inherited descriptors close-on-exec with `close_range`. The driver requires
Linux 5.11 or newer. KVM is required in production.
The `testing` feature has an explicit software-emulation option.

The caller supplies an owner-only local state root and controls the boot
artifact paths. Linux checks the read-only raw base's SHA-256 on an open
descriptor. The digest cache is keyed by device, inode, size, mtime and ctime.
Cache misses are hashed outside the instance lock. QEMU receives the verified
descriptor via `-add-fd` and uses `/dev/fdset/1` for its backing image. Changing
the pathname cannot switch that descriptor. The caller must keep the opened
inode immutable for the life of the run. EFI uses driver-configured firmware and a
per-instance copy of the variable store. A named attachment is a caller-owned
tap. Kernel and firmware inputs must remain under trusted host control.

Ownership and launch intent are synced before spawning. The watchdog durably
records the boot ID, PID namespace, PID, start ticks and a per-launch token before allowing
the bootstrap to execute QEMU. Process signals use the verified pidfd and QMP
peer credentials must match that process. The driver reports a mismatched PID
namespace as unknown. Startup failure records carry a generation, a stable
code and a short fixed detail.

Force-stop has a two-second caller budget. A timeout yields uncertainty and a
stop worker may still be finishing. A finite QMP attempt requests halt, queries
status, then requests quit. Independent signal escalation proceeds if QMP or
its filesystem lookup stalls. SIGTERM, SIGKILL and optional `cgroup.kill`
follow as needed. The driver records any halt proof after issuing escalation
and establishing containment. A blocked or interrupted record write cannot
keep vCPUs running. A QMP S3 report is exposed as `Suspended`.

Without a delegated cgroup, the watchdog signals the process group while its
unreaped child pins the group's identity. Other callers can use pidfd group
signals on Linux 6.9 and newer, and fall back to the verified leader pidfd on older
kernels. The watchdog retains group coverage while it holds its unreaped child. Stop checks for live members of the original group. Once the leader is proven gone
and the delegated cgroup is empty, the driver can exclude a reused group
whose members postdate the recorded end or are outside both the recorded
session and cgroup. Processes that
leave that group require cgroup containment. A delegated subtree under
`/sys/fs/cgroup` must be outside the caller's cgroup. The driver moves the
watchdog into one child cgroup before allowing QEMU to launch in its sibling.
The supervisor package owns unit and common-ancestor lifecycle policy.

For supervised starts, call `start_paused`, `arm_deadline`, then `resume`.
Use `continuous_now` and a same-boot deadline. The watchdog retains the deadline
and highest fencing epoch it has accepted for this run. An older epoch cannot
renew it. The private watchdog socket currently authenticates the effective
UID only. Any same-user process with access to the state directory can reach
it. The supervisor must supply an authenticated channel or isolate the helper
under a dedicated identity before relying on this boundary.

Linux uses a `CLOCK_BOOTTIME` timerfd. Suspended time counts, and the watchdog
acts after wake when userspace runs again. The watchdog survives caller death
or a stall while its own process and cgroup remain runnable. Watchdog death
sends SIGKILL to the direct QEMU process. Pre-sleep pause and wake admission
belong to the supervisor. Kernel stalls and freezing a common ancestor of
both cgroups can prevent timely execution.

## Verification

Ordinary tests cover the portable contract and Linux fixture processes. They
do not establish native boot, KVM, firmware or tap behavior, delegated cgroup
enforcement, suspend/wake timing, or the real VM stop bound.

On an operator-approved Linux KVM host, set `CNV_QEMU_SYSTEM`, `CNV_QEMU_IMG`,
`CNV_QEMU_BASE` (absolute read-only raw image), `CNV_QEMU_BASE_SHA256`,
`CNV_QEMU_KERNEL`, `CNV_QEMU_CMDLINE` (with the guest serial console enabled),
and `CNV_QEMU_SERIAL_MARKER` for the expected boot milestone. Set
`CNV_QEMU_INITRD` or `CNV_QEMU_CGROUP` when needed. This trial checks direct
kernel boot, serial output, pause, resume and stop. With delegation configured,
it also checks that the watchdog and QEMU are in sibling cgroups outside the caller.

```sh
cargo build --locked -p canaveral-vm --example qemu-helper
CNV_QEMU_HELPER="$PWD/target/debug/examples/qemu-helper" \
  cargo test --locked -p canaveral-vm --test native real_qemu_kvm_boot -- --ignored
```

## Apple helper protocol

The initial control channel uses inherited stdin and stdout. Each direction
sends a four-byte unsigned big-endian JSON byte count followed by exactly
that many UTF-8 bytes. The cap is 1 MiB on standard I/O. On the attach FIFOs
a whole frame, length prefix included, is at most 512 bytes (`PIPE_BUF` on
macOS), so each frame is a single atomic write and a reader can skip stale
replies frame by frame. Both sides refuse a larger FIFO frame before writing
it and refuse a larger announced length when reading. Every message sent over
the FIFOs fits with its widest field values; `configure`, which carries the
spec, is only sent over standard I/O. A frame is `{id, session?, message}`,
and messages use `{kind, body}` with the body omitted for unit variants. Responses
echo the request ID. Exchange `hello {versions}` and `hello {version}` to
negotiate version 1. Unknown messages, malformed frames, wrong generations,
and unsupported versions cannot establish stop. See the protocol fixture
for wire examples.

| Request | Body | Reply |
| --- | --- | --- |
| `hello` | `versions` | `hello` with `version` |
| `attach` | `run`, `ticket`, `parent_pid` | `attached` with `session` |
| `configure` | `run`, `spec`, `supervised` | `ack` |
| `arm` | `run`, `instant`, `epoch` | `ack` |
| `start`, `pause`, `resume` | `run` | `ack` |
| `observe` | `run` | `observed` carrying `Observation` |
| `stop` | `run` | `stopped` with generation and `StopOutcome` |

Any request can receive `error` carrying `DriverError`. The control channel
uses inherited pipes or two 0600 named pipes in the 0700 instance directory.
The driver and helper check ownership and permissions on open and before
use, and verify that the FIFOs retain their recorded device and inode.
The helper authorizes attaches against its in-memory ticket. It publishes
a fresh ticket in an owner-only file by atomic rename on every accepted
attach and every detach. Replaying a ticket from a replaced record fails.

### Control ownership

The helper serializes admission and guest operations. The state table is
the control contract for the Swift helper and the Rust process fixture.

| State | Event | Next state and effect |
| --- | --- | --- |
| Unattached | Launch | The watched launch parent controls the inherited stdio channel. Only `configure` can create a guest, and it starts the control deadline. |
| Unattached | Configuration fails before installing a guest | Stopped. Publish the generation-matched proof and report the configuration failure. |
| Unattached, attached-unconfirmed, attached | Current ticket and run, valid FIFO, same watched PID, no guest command in flight | Attached-unconfirmed. Rotate the ticket, revoke the old channel, return a fresh session and start a five-second confirmation deadline. A same-parent replacement can recover from a broken stdio or FIFO exchange. |
| Grace | Current ticket and run, valid FIFO, live parent and arrival before grace expires | Attached-unconfirmed. Watch the new parent, rotate the ticket and issue the new session with the same five-second confirmation deadline. |
| Attached-unconfirmed | Version 1 `hello` with the current session before its deadline | Attached. Start the 30-second control window. A guest paused in grace stays paused until an explicit resume. |
| Unattached with a configured guest, attached | Valid request on the current channel before its deadline | Remain in the current state and renew the 30-second control window. The driver sends `hello` on an idle channel every five seconds. |
| Unattached, attached-unconfirmed, attached | Watched parent exit, current control deadline, or current transport failure | Revoke the channel and rotate the ticket. Verify the pause before opening grace. With no grace, an unverified pause or a ticket publication failure, enter stopping instead. |
| Grace | Another transport failure or stale request | Keep the existing grace deadline. |
| Unattached, attached | Authorized `stop` after negotiation | Stopping. Refuse further control and ask the framework to force-stop. |
| Any live state | Expired workload deadline, failed sleep fence, or expired grace | Stopping. Refuse further control and ask the framework to force-stop. |
| Stopping | Framework confirms stop or the guest was never started | Stopped. Write the generation-matched stop proof. For a requested stop, return `stopped` with the generation. |
| Stopping | Framework cannot confirm stop before the hard deadline | Exit without proof. The driver keeps the run uncertain. |

Every FIFO request after attach carries the issued `session`. Requests
without the current session and stale stdio requests receive
`instance_not_owned`. The helper checks expiry before admitting a request.
It uses the suspend-inclusive clock for confirmation, keepalive, grace and
the independent workload deadline. The 30-second window tolerates short
controller stalls. Grace defaults to five seconds and can be set to zero.
A controller that vanishes mid-attach or loses its FIFO endpoints cannot
keep an unconfirmed or silent session indefinitely, even while its process
lives. Current transport failure includes stdio EOF, malformed or stalled
input, invalid FIFO identity or permissions, and a failed reply write.

In the driver, a matched attach acknowledgement supersedes the previous
local channel. A refused attach leaves it usable. A timeout, malformed
reply, wrong reply ID or ownership refusal breaks stdio and FIFO channels.
Recovery uses a fresh attach for a broken channel. During attach it can
skip complete late replies for other IDs. A failed stop remains uncertain.
Only the helper can stop the guest. The driver closes its descriptors and
reaps its own child without sending the helper a signal.

A spawn refusal or an independently exited child reaped before any
request could create a guest gives explicit never-launched proof. All
other launch failures can leave uncertainty. Helper exit alone cannot
establish stopped vCPUs or a released disk writer because the framework's
service runs outside the helper. A generation-matched framework stop or a
recorded prior host boot establishes stopped state. Native qualification
must establish service lifetime and stop latency before failover or storage
reuse.

The service UID and root are trusted. A same-UID process can read the fresh
ticket, tamper with private state and present another PID. The PID selects
the watched process and keeps honest callers apart. A multi-tenant Mac
requires a socket that authenticates the peer's audit token and code
signature or a dedicated service UID. Use matching driver and helper builds.

The helper polls the continuous clock off the VM actor every 5 ms. If the
actor cannot handle loss of control, the helper calls `_exit` one second
after the control deadline or parent loss. A verified pause extends this
fallback through grace plus one second. A workload deadline independently
requests a framework stop with the same one-second hard fallback. Host
scheduling governs latency. IOKit sleep is acknowledged after a verified
pause or stop. On wake an expired guest or one whose sleep was never
acknowledged is fenced. Resuming after acknowledged sleep requires an
explicit request.

Off the VM actor, the helper hashes an APFS clone of the base descriptor or the bytes
it copies from that descriptor when cloning is unavailable. It never uses the
original base pathname as the framework's disk. The framework's regular-file
attachment accepts a URL. The helper holds the writable image descriptor,
checks the named image's inode at attachment and before first start, and
requires an existing overlay to match the recorded device, inode, size
and base digest. Guest writes change the overlay contents. The same UID
or root could swap a pathname to a different file for the framework's URL
open and swap it back before the next check. That race is inside the
trusted UID boundary.
