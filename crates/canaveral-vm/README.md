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
negotiate version 1. Unknown messages, malformed frames, wrong generations,
and unsupported versions cannot establish stop. See the protocol fixture
for wire examples.

| Request | Body | Reply |
| --- | --- | --- |
| `hello` | `versions` | `hello` with `version` |
| `attach` | `run`, `ticket`, `parent_pid` | `ack` |
| `configure` | `run`, `spec`, `supervised` | `ack` |
| `arm` | `run`, `instant`, `epoch` | `ack` |
| `start`, `pause`, `resume` | `run` | `ack` |
| `observe` | `run` | `observed` carrying `Observation` |
| `stop` | `run` | `stopped` with generation and `StopOutcome` |

Any request can receive `error` carrying `DriverError`. The control channel
has no listening socket. An optional parent-loss grace of up to five seconds
allows a successor to attach over two 0600 named pipes in the 0700 instance
directory. The helper pauses before accepting the generation-bound ticket.
It watches the successor for exit and does not resume automatically. The
existing deadline remains effective throughout. Grace defaults to zero.
The service UID and root are trusted. Another process with the service UID
can read the ticket and tamper with the private state. Use a dedicated
service identity for isolation from unrelated local processes.

The helper uses a continuous clock and IOKit sleep notifications. It waits
for pause or stop proof before acknowledging sleep and leaves a guest
paused after wake. A deadline expiring asleep is enforced on wake. The
native trial must establish platform behavior and latency before this
adapter is used for failover.

The helper hashes an APFS clone of the base descriptor, or hashes the bytes
it copies from that descriptor when cloning is unavailable. It never uses the
original base pathname as the framework's disk. The framework's regular-file
attachment accepts a URL. The helper holds the writable image descriptor and
checks the named image's inode at attachment and before first start. The
private directory and trusted UID protect that pathname between checks.
