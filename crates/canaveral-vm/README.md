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
that many UTF-8 bytes. The cap is 1 MiB. A frame is `{id, message}`, and
messages use `{kind, body}` with the body omitted for unit variants. Responses
echo the request ID. Exchange `hello {versions}` and `hello {version}` to
negotiate the protocol. Protected requests use v2 and add an `owner` field
to the frame. Unknown messages, malformed frames, wrong generations,
and unsupported versions cannot establish stop. See the protocol fixture
for wire examples.

| Request | Body | Reply |
| --- | --- | --- |
| `hello` | `versions` | `hello` with `version` |
| `attach` | `run`, `ticket`, `parent_pid` | `ack` |
| `configure` | `run`, `spec`, `supervised` | `ack` |
| `arm` | `run`, `instant`, `epoch` | `ack` |
| `start`, `pause`, `resume` | `run` | `ack` |
| `install` (v2, macOS guest) | `run` | `ack` once scheduled |
| `observe` | `run` | `observed` carrying `Observation` |
| `stop` | `run` | `stopped` with generation and `StopOutcome` |

Any request can receive `error` carrying `DriverError`. The control channel
has no listening socket. An optional parent-loss grace of up to five seconds
allows a successor to attach over two 0600 named pipes in the 0700 instance
directory. The helper pauses before accepting the generation-bound ticket.
It rotates the ticket before acknowledging each attachment, checks both
FIFO device and inode identities when opening and using them, and detaches
after a malformed frame. A successor can retry within the grace period.
The helper watches the successor for exit. Resuming requires an explicit
request and the existing deadline remains effective throughout. Grace
defaults to zero.

The service UID and root are trusted. A same-UID process can read the fresh
ticket, write or interleave frames, pass another process's PID, and tamper
with private state. A multi-tenant Mac requires a socket that authenticates
the peer's audit token and code signature or a dedicated service UID.

The helper polls the continuous clock off the VM actor every 5 ms. It requests
a framework stop at expiry and calls `_exit` if still alive one second after
the deadline. The poll and one-second margin depend on host scheduling.
The native trial measures the resulting latency. It watches parent exit off
the actor, with a one-second fallback for stop or a verified pause before
reconnect grace. The helper acknowledges IOKit sleep after a verified pause or stop. On wake it fences
an expired guest or one whose sleep was never acknowledged. Resuming a
guest after an acknowledged sleep requires an explicit request.

The Virtualization framework's XPC service runs outside the helper
process. Even a reaped helper leaves the guest and its disk writer
indeterminate. The driver reports `OutcomeUnknown` in that case, and the
supervisor must withhold failover and storage reuse. Recovery checks the
helper PID and process start time again immediately before signalling a
reattached helper. Darwin's PID-based signal leaves a scheduling window
between the identity check and the signal. Positive stop evidence is
a generation-matched framework stop or a recorded prior host boot. A
missing rendezvous record provides no boot evidence. A legacy stopped
state without corroboration may have come from acknowledging helper exit.
Native qualification must establish service lifetime and stop latency before
failover.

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

## macOS guests

Use `Boot::MacOsRestore` with a read-only local IPSW and its SHA-256, plus a
read-only, digest-pinned blank raw disk as `BootDisk`. The helper checks the
restore image against the Apple silicon host and requested CPU and memory.
Give the writable instance storage room for the disk and IPSW if cloning is
unavailable. The macOS shape uses `Network::None` and can expose a raw vsock
channel. Use a guest-side listener for channel tests.

Prepare with the supervisor token, call `start_paused`, arm the generation,
then call `AppleDriver::install_macos` for its `RunRef`. Poll
`observe_macos_install` for the durable installation outcome. While
`Installing`, renew the deadline as needed. After `Installed`, `resume`
boots the guest. Replays use the same install operation. An attempted install
without a durable installed receipt keeps its media for operator inspection.
A reinstall uses a new instance. The disk, auxiliary storage, hardware model
copy and machine identifier belong to the instance. Restart after a proved stop uses the installed disk and
the same machine identifier.

Use one dedicated host service account across all Canaveral workload pools.
The helper reserves two macOS slots across its instance roots and retains a
slot until framework stop is proved. Apple's framework can also refuse
admission when other software occupies the host limit. Keep the service
account's slot journal and instance state intact while resolving uncertainty.
See the [macOS recovery guide](../../docs/core/macos-guests.md) for
provisioning and recovery.
Use licensed Apple-branded hardware, permitted restore media, an entitled
helper, and a use permitted by the licence for that release. Check the
virtualization and service-use terms before offering guest access to others.
[Apple Virtualization installation guide](https://developer.apple.com/documentation/virtualization/installing-macos-on-a-virtual-machine)
and [macOS Tahoe licence §§2B(iii), 3](https://www.apple.com/legal/sla/docs/macOSTahoe.pdf#page=2).

## Supervised instance ownership

The placement path issues a `SupervisorToken` and provisions the supervisor's
private authority record outside the instance directory before preparing the
VM through `Driver::for_supervisor(&token)`. Preparation through this handle
writes the SHA-256 digest of two randomly generated UUIDv4 byte strings in the
instance's owner record. A retry or restart must use the same token. The
driver compares digests in constant time. Legacy instance records without a
verifier remain ordinary instances. A scoped handle cannot convert one into
a protected instance or replace a protected instance's token. Protected records use a versioned envelope that older
driver binaries cannot open.

| Driver operation | Protected instance policy |
| --- | --- |
| `prepare` | Use the scoped handle to prepare or retry an existing protected instance. |
| `start` | Always refused. Use paused start, arm, then resume. |
| `start_paused`, `arm_deadline`, `pause`, `resume`, `force_stop` | Require the scoped handle, even for equal-epoch renewal and stop. |
| `acknowledge_exit`, `destroy` | Require the scoped handle because these operations can make the instance or disk reusable. |
| `probe`, `list`, `observe`, `continuous_now`, `stop_bound` | Open to ordinary handles. Observation changes no execution authority. |

Linux's additional `system_powerdown` is available only through the ordinary
QEMU API and always refuses protected runs. The supervisor uses its bounded
force-stop path for protected workloads. Independent
watchdog fencing uses the already-owned run and does not rely on token recovery.
A missing authority record or token blocks adoption and new authority. The
existing watchdog and service interlock remain responsible for a surviving run.

Protected Apple runs require helper protocol v2. Configuration carries the
verifier and the token; every later mutation carries its own token. The helper
checks both the run generation and the verifier. Reattachment changes the
helper's watched parent and cancels its reconnect grace, so protected attach
also requires the token. Ordinary observers can read durable stop evidence
and see unknown for an unconfirmed protected run. Linux QMP observation does
not adopt the process or change its watchdog. Ordinary runs negotiate v2 or
v1 and send no token. The driver reports `ProtectedHelperProtocolUnsupported`
when a helper offers only v1 for a protected run.

This capability protects against wrong daemon wiring and other components
holding an ordinary driver handle. A hostile process with the same user's
file access can read the supervisor record or tamper with local state and
requires a separate process or service identity boundary.
