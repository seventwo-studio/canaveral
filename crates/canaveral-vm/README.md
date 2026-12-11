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

The watchdog holds the instance lock from before it reads the launch intent
until it has authorized QEMU to execute. It then releases the lock, writes
one byte to its standard output, a socket that only the launching start holds,
and shuts down its side, so the start sees end of file even if that byte is
lost. The watchdog's exit closes that socket instead. The launching start waits
for that byte or that end of file and for nothing else.

The startup deadline is set five seconds ahead when the start builds the
launch intent and is stored in it, so writing the intent durably and spawning
the watchdog use up part of the window. The watchdog checks the stored deadline
when it reads the intent and before it spawns the bootstrap. After it has
durably recorded the process identity, it reads the intent again and checks the
deadline immediately before it writes the bootstrap's one-byte authorization.
On expiry it kills and reaps the unauthorized bootstrap and records that
generation as stopped. The bootstrap checks the deadline again after its last
blocking step, just before exec, and exits on expiry. Its recorded identity
then leaves the run `ExitedUnverified`. Only scheduling delay after a final
check and the exec call itself are not covered.

The deadline caps the start's waits after it has launched the watchdog: the
handover, the instance lock and QMP. Expiry before confirmation yields
`OutcomeUnknown(LaunchNotConfirmedWithinStartupWindow)`, or
`OutcomeUnknown(QmpStateChangeUnconfirmed)` if a submitted QMP change loses
its reply or readback. Earlier lock waits, hashing the base, the synchronous
intent write and the watchdog spawn are outside the startup window. After the
handover the start takes the instance lock with the ordinary 250 ms timeout.
Any other holder, including an instance whose ID shares the lock file's first
byte, or any lock error,
yields `OutcomeUnknown(InstanceLockUnavailable)` without a retry. Only the
generation this start recorded can succeed. A different current generation
yields `Failed(LaunchWasCancelled)`. An ordinary start succeeds only after QMP
reports that generation running, and a halted or suspended report yields
`Failed(HypervisorDidNotChangeState)`. QMP discovery uses short, retryable
attempts. Once discovery reports prelaunch, the driver submits `cont` once
under the instance lock with a short write budget. The driver records the
submission claim first so an ambiguous reply cannot trigger a second startup
`cont` for the same generation. It releases the instance lock while waiting for
the reply and running readback within the remaining startup window, then
reacquires it to check the generation, halt record and process before
succeeding. Adopting a pending launch uses that run's recorded startup
deadline. Adoption of an established run retries QMP for up to the normal
five-second start timeout and leaves a paused or suspended guest in its
current state.

Force-stop has a two-second caller budget and can acquire the instance lock
while startup waits for QMP confirmation. A timeout yields uncertainty and a
stop worker may still be finishing. A finite QMP attempt requests halt, queries
status, then requests quit. Independent signal escalation proceeds if QMP or
its filesystem lookup stalls. SIGTERM, SIGKILL and optional `cgroup.kill`
follow as needed. The driver records any halt proof after issuing escalation
and establishing containment. A blocked or interrupted record write cannot
keep vCPUs running. The watchdog's deadline stop can take the instance lock
late. It rereads the launch intent under that lock and writes end and halt
records only while its generation is still current, so it cannot replace a
newer generation's records. Its escalation against its own pinned process does
not depend on that check. A QMP S3 report is exposed as `Suspended`.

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

The driver launches the helper with two arguments: its own PID and the run
generation. The initial control channel uses inherited stdin and stdout. Each direction
sends a four-byte unsigned big-endian JSON byte count followed by exactly
that many UTF-8 bytes. The cap is 1 MiB on standard I/O. On the attach FIFOs
a whole frame, length prefix included, is at most 512 bytes (`PIPE_BUF` on
macOS), so each frame is a single atomic write and a reader can skip stale
replies frame by frame. Both sides refuse a larger FIFO frame before writing
it and refuse a larger announced length when reading. Every message sent over
the FIFOs fits with its widest field values; `configure`, which carries the
spec, is only sent over standard I/O. A frame is `{id, session?, owner?, message}`,
and messages use `{kind, body}` with the body omitted for unit variants. Responses
echo the request ID. Exchange `hello {versions}` and `hello {version}` to
negotiate the protocol. The driver offers versions 2 and 1. Version 2 adds the
supervisor `owner` to the frame and `supervisor_verifier` to `configure`; a
protected run speaks only version 2. Unknown messages, malformed frames, wrong generations,
and unsupported versions cannot establish stop. See the protocol fixture
for wire examples ([v1](tests/apple-protocol-v1.json),
[v2](tests/apple-protocol-v2.json)).

| Request | Body | Reply |
| --- | --- | --- |
| `hello` | `versions` | `hello` with `version` |
| `attach` | `run`, `ticket`, `parent_pid` | `attached` with `session` |
| `configure` | `run`, `spec`, `supervised`, `supervisor_verifier?` | `ack` |
| `arm` | `run`, `instant`, `epoch` | `ack` |
| `start`, `pause`, `resume` | `run` | `ack` |
| `install` (v2, macOS guest) | `run` | `ack` once scheduled |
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

The helper serializes admission and guest operations. The
[shared transition scenarios](tests/apple-control-transitions.json) exercise
the control contract in the Swift helper and the Rust process fixture.

| Control state | Event | Next state and effect |
| --- | --- | --- |
| Launch | Negotiated inherited stdio | The launch parent controls stdio. Only `configure` creates a guest. A failed configuration publishes stop proof. |
| Launch, attached-unconfirmed, attached | Current ticket and run, valid FIFO, same watched PID, no guest operation in flight | Attached-unconfirmed. Revoke the old channel, publish a new ticket, then return a new session with a five-second confirmation deadline. |
| Detached | Current ticket and run, valid FIFO, live controller PID | Attached-unconfirmed. Watch the new PID and use the same ticket and confirmation rules. |
| Attached-unconfirmed | Supported `hello` with the current session before its deadline | Attached. Leave the guest and its lease unchanged. |
| Launch, attached-unconfirmed, attached | Watched parent exit, current transport failure, or attach confirmation expires | Detached. Revoke control and rotate the ticket. An existing guest keeps its current state. With no guest, the helper can exit with proof. |
| Detached | Ticket publication fails on attach or detach | Keep the guest and revoke control. Refuse all attaches and retry publishing the new in-memory ticket. A failed write never extends or cancels an armed lease. |
| Launch with a guest, attached | No traffic for 30 seconds outside a guest operation | Detached. Revoke control and rotate the ticket. Guest execution and any lease deadline are unaffected. |
| Any live state | Authorized stop, armed lease expiry, or failed armed sleep fence | Stopping. Refuse further control and force-stop. If force-stop fails at lease expiry and the guest still runs, attempt a pause while stop remains unproved. |
| Stopping | Framework confirms stop or the guest was never started | Stopped. Publish generation-matched stop proof and acknowledge a requested stop. |
| Stopping | No positive stop proof by the hard deadline | Exit without proof. The driver keeps the run uncertain. |

An unarmed guest can run indefinitely across daemon restarts. An armed guest
has a suspend-inclusive workload deadline established by `arm`. Detach and
reattach leave it in force. Only an authorized `arm` before expiry can renew
it. At expiry the helper refuses attachment and starts fencing, even with no
controller. Planned sleep pauses armed guests and wake never resumes them.
A paused guest resumes only by an authorized `resume`. `start` starts a
configured guest or acknowledges a running one. The driver also verifies a
generation-matched running observation before returning from an issued start.

Every FIFO request after attach carries the issued `session`. Requests
without the current session and stale stdio requests receive
`instance_not_owned`. The helper checks expiry before admitting a request.
It uses the suspend-inclusive clock for attach confirmation and the workload
lease. A half-completed frame, invalid FIFO identity or permissions, failed
reply write or stdio EOF revokes the affected channel. Idle channels need no
keepalives, including during long framework operations.

In the driver, a matched attach acknowledgement supersedes the previous
local channel. A refused attach leaves it usable. A timeout, malformed
reply, wrong reply ID or ownership refusal breaks stdio and FIFO channels.
Recovery uses a fresh attach for a broken channel. During attach it can
skip complete late replies for other IDs. A failed stop remains uncertain.
Only the helper can stop the guest. The driver closes its descriptors and
reaps its own child without sending the helper a signal. The one exception
is a child that holds no guest because it received no configuration or
refused or failed the configuration it received. The driver closes its
input, waits up to a second for it to exit, then kills it and waits up to
another second. The kill targets the owned child handle under the lock
that also guards reaping it, so it cannot reach a reused PID.

A child that is still running after that, and a child whose channel is
dropped before it exits, passes to one background reaper shared by the
process. Its single thread registers each child once, keeps the child's
handle until it is reaped and ends when no children remain. Both cleanup
paths hand over the same owned child handle, and the reaper identifies a
child by that handle, never by PID: a child reaped by a relaunch check can
leave its entry behind until the next poll while its PID already names a
new child. A helper that refuses to die, or whose exit cannot be confirmed
because waiting for it fails, stays registered, and its instance cannot
launch again.

Configuration is the only request that creates a guest, and a refused or
failed configuration creates none. Every exit after the launch intent is
persisted that leaves no guest therefore gives explicit never-launched
proof: a spawn refusal, a rendezvous that cannot be written before spawn, a
child reaped before any request reached it, a failed negotiation, a v1-only
helper for a protected run, or a configuration the helper refuses or fails.
The driver records the proof before releasing the helper and caches no
session, so stop and a retry both succeed without the helper. An uncertain
configuration, such as a timeout, keeps the session for observation and
stop and can leave uncertainty.

Each helper is bound to the generation it was launched for. The generation
comes from the helper's own arguments, which no later launch can change. The
helper accepts only a rendezvous for that generation and otherwise exits
without proof, so a helper that wakes after a later launch replaced
`attach.json` cannot adopt it. Stop proof names the helper's launch
generation and its PID, in a file named for that generation,
`framework-stopped-<generation>.json`. A helper of one generation therefore
never replaces another generation's proof, whatever admission allowed. The
driver reads only the current generation's file and accepts it only when
the PID is the helper recorded for that generation in
`helper-process.json`. A launch removes proof files for other generations.

Every launch rewrites the instance's shared names: `attach.json`, both
FIFOs and `helper-process.json`. A new generation therefore launches only
once the instance's previous helper is gone. The earlier run's stop proof
stands, but `start` waits up to a second and then refuses with
`InstanceStillHasALiveProcess` while this process holds an unreaped helper
for the instance or the recorded helper identity is still live.

Another daemon process holds no child handle for that helper, so the
decision rests on recorded evidence and the kernel's process information,
and it fails closed. Admission first applies the earlier-boot rule that
observation uses: when `attach.json` is readable and valid and records a
boot session other than the current one, which must also be readable, the
previous helper is gone, whatever `helper-process.json` holds. Every
launch rewrites `attach.json` before it spawns a helper, so no helper for
the instance has been spawned in this boot. When the rendezvous or the
current boot session cannot be read, or the rendezvous is from the current
boot, the identity record decides. Without one, no helper was recorded and
the launch proceeds. Otherwise the recorded helper is gone only when the
kernel reports no process at its PID (`ESRCH`, which Darwin also returns
for a zombie), or a zombie, or a different process at the PID. A different process is identified by its kernel unique ID
(`p_uniqueid` from `PROC_PIDUNIQIDENTIFIERINFO`), which is never reused
within a boot and which the kernel reports for any user's process. An
identity record from an earlier driver build has only the start time,
which `PROC_PIDTBSDINFO` reports only for this user's processes. `EPERM`
proves nothing about whether the helper still runs: it only says the
kernel would not describe the process. Any failed query, including
`EPERM`, and an unreadable identity record refuse with
`CannotVerifyProcessIdentity`. Attaching to a recorded helper and checking
whether an attached helper exited follow the same rule and report
uncertainty instead of exit.

Helper exit alone cannot
establish stopped vCPUs or a released disk writer because the framework's
service runs outside the helper. A generation-matched framework stop or a
recorded prior host boot establishes stopped state. Observation also checks
the earlier-boot rule first: a readable, valid `attach.json` for the run's
generation from an earlier boot establishes the stop even when the stop
proof or `helper-process.json` cannot be read. Native qualification
must establish service lifetime and stop latency before failover or storage
reuse.

The service UID and root are trusted. A same-UID process can read the fresh
ticket, tamper with private state and present another PID. The PID selects
the watched process and keeps honest callers apart. A multi-tenant Mac
requires a socket that authenticates the peer's audit token and code
signature or a dedicated service UID. Use matching driver and helper builds.

The helper polls the continuous clock off the VM actor every 5 ms. An
expired lease requests a framework stop with a one-second hard fallback.
An explicit stop also has a one-second hard fallback while proof is
outstanding. The fallback exits the helper without publishing stop proof.
Host scheduling governs latency. For an armed guest, IOKit sleep is
acknowledged after a verified pause or stop. On wake an expired guest or one
whose sleep was never acknowledged is fenced.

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

### Upgrading from an earlier helper build

Earlier helper builds wrote stop proof as a bare generation to the shared
name `framework-stopped.json`. A helper of another generation could have
written that file, so this build never accepts it as stop proof. A run can
be stranded by it on the boot of the upgrade: the earlier helper stopped
on its own, for example at lease expiry, wrote only that proof and exited
before `run.json` recorded a confirmed stop. On that boot observation
reports uncertainty, and `force_stop`, `acknowledge_exit` and `destroy`
cannot settle the run, because helper exit is not containment.

`AppleDriver::upgrade_preflight` finds these runs. Call it after upgrading
and again after any helper launched by an earlier build has exited. It
changes nothing and scans every instance directory under the driver root.
Each `UpgradeFinding` carries the instance ID, the run when `run.json` is
readable, and one of these states:

- `UpgradeState::LegacyStopProofOnly`: the owned instance's current run
  has no stop evidence this build accepts, and the legacy proof names its
  generation. A stop already confirmed in `run.json`, a never-launched
  record and an earlier-boot rendezvous still count, so those runs are not
  reported.
- `UpgradeState::UnreadableEvidence`: evidence the preflight needs cannot
  be read or parsed. It names the `EvidenceFile` (`owner.json`,
  `instance.lock`, `run.json`, `attach.json`, `helper-process.json`, the
  per-generation or legacy stop proof, or the current boot session) and the
  `EvidenceFault` (unreadable, malformed, or not private). The driver
  cannot tell whether such a run stopped and never treats it as stopped. An
  unreadable `owner.json` is reported by the directory's instance ID with
  no run.

One instance's unreadable evidence does not end the scan. Only failing to
read the driver root or to take its namespace lock fails the call.

To recover a run reported as `LegacyStopProofOnly`, reboot the host. After
the reboot the earlier-boot rule applies to observation and relaunch
admission alike: observation reports the run stopped, and stop, exit
acknowledgement, a new launch and `destroy` proceed. Until then keep these
readable and unchanged in the instance directory:

- `owner.json`, the owner record for the instance handle;
- `run.json`, naming the run's generation;
- `attach.json`, a regular file, not a symbolic link, owned by the service
  user with no group or other permissions, in the owner-only instance
  directory, holding that generation and the boot session it was launched
  in.

The driver must also be able to read the current boot session
(`kern.bootsessionuuid`). If either cannot be read, the run stays uncertain
after the reboot too, and relaunch admission falls back to
`helper-process.json`.
Once the rule holds, recovery does not read `helper-process.json`, the
per-generation stop proof or the legacy proof, so they may be missing or
unreadable. A new launch rewrites `helper-process.json` and removes the
legacy proof. For a run reported as `UnreadableEvidence`, restore the named
file first and run the preflight again.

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
writes the SHA-256 digest of the token's two random UUIDv4 byte strings in the
instance's owner record. A retry or restart must use the same token. The
driver compares digests in constant time. Legacy instance records without a
verifier remain ordinary instances. A scoped handle cannot convert one into
a protected instance or replace a protected instance's token. Protected owner
records use a versioned envelope that older driver binaries cannot open.

| Driver operation | Protected instance policy |
| --- | --- |
| `prepare` | Use the scoped handle to prepare or retry an existing protected instance. |
| `start` | Always refused. Use paused start, arm, then resume. |
| `start_paused`, `arm_deadline`, `pause`, `resume`, `force_stop` | Require the scoped handle, even for equal-epoch renewal and stop. |
| `acknowledge_exit`, `destroy` | Require the scoped handle because these operations can make the instance or disk reusable. |
| `probe`, `list`, `observe`, `continuous_now`, `stop_bound` | Open to ordinary handles. Observation changes no execution authority. |

A missing token yields `SupervisorTokenRequired` and a different one
`SupervisorTokenMismatch`. A scoped handle used on a legacy instance also gets
`SupervisorTokenMismatch` for a mutation, so the supervisor can fall back to
an ordinary stop of a survivor prepared before ownership enforcement. Linux's
additional `system_powerdown` is available only through the ordinary QEMU API
and always refuses protected runs. Independent watchdog fencing uses the
already-owned run and does not rely on token recovery. If the supervisor loses
its record and token, the existing watchdog and service interlock remain
responsible for a surviving run.

Protected Apple runs require helper protocol v2. Configuration carries the
verifier and the token; every later mutation carries its own token. The helper
checks both the run generation and the verifier. An accepted attach revokes
the current controller and changes the watched parent, so a protected attach
also requires the token. The reply remains `attached {session}` and keeps the
session, revocation and confirmation rules above. A refused attach changes
neither the ticket nor the session. Ordinary observers read durable stop
evidence and see unknown for an unconfirmed protected run without attaching.
Linux QMP observation does not adopt the process or change its watchdog.
Ordinary runs negotiate v2 or v1 and send no token. The driver reports
`ProtectedHelperProtocolUnsupported` when a helper offers only v1 for a
protected run, records that the generation never held a guest and ends the
helper. A token holder that later reaches an unconfigured protected run's
helper over v1, after an interrupted launch, records the same proof.

This capability protects against wrong daemon wiring and other components
holding an ordinary driver handle. A hostile process with the same user's
file access can read the supervisor record or tamper with local state and
requires a separate process or service identity boundary.
