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
has no listening socket. An optional parent-loss grace of up to five seconds
allows a successor to attach over two 0600 named pipes in the 0700 instance
directory.

FIFOs carry no peer credentials, so neither side authenticates the writer
or its process. The attach capability is the generation-bound ticket in
`attach.json` together with owner-only permissions. The driver refuses to
launch with reconnect grace, and the driver and helper refuse to create,
open or use the FIFOs, when the instance directory or either FIFO grants any
group or other permission or belongs to another user. Both sides also check
the FIFOs' device and inode identities on open and before every use. The
helper pauses before accepting the ticket and rotates it before
acknowledging each attachment.

Each accepted attach returns a fresh `session` in `attached`. Every later
request over the FIFOs must carry it in the frame's `session` field. The
helper refuses a request with any other session or none, and any further
request on standard I/O, as `instance_not_owned`. An accepted attach
therefore revokes the previous channel, so exactly one controller exists at
a time. In the driver process, an attach poisons the channel object it
supersedes, whichever backend holds it, and a channel the helper refuses as
not owned poisons itself. A poisoned channel never writes again; the next
call attaches afresh. The helper clears the session and detaches after a
malformed frame, and a successor can retry within the grace period.

The attach's `parent_pid` is not authenticated and is never evidence by
itself. After parent loss the helper watches the named process for exit.
While attached, it admits another attach only when the presented PID
matches the watched one, which keeps honest callers in different processes
from displacing each other but is not a security boundary. A re-attach
from the watched process recovers control when a timeout, a lost
acknowledgement or an unmatched reply invalidated the driver's side of the
FIFO channel, which the helper cannot see because peer closure of a FIFO
opened for reading and writing produces no end of file. The driver discards
stale reply bytes and skips whole replies with other IDs before accepting
the acknowledgement. The helper still stops the guest when the watched
process exits and the grace period ends unattached. Resuming requires an
explicit request and the existing deadline remains effective throughout.
Grace defaults to zero.

### How a control channel ends

Every way a control channel can end leaves the run in exactly one of three
outcomes. **Control**: the legitimate controller keeps control, or regains it
by attaching with the current ticket. **Self-stop**: the helper detaches,
which clears the session, pauses the guest and starts the grace period, and
it force-stops the guest when the grace period ends unattached, as on parent
loss. **Uncertain**: the driver reports `OutcomeUnknown` or a refusal and does
not touch the helper.

A driver's channel holds evidence of control while `attach.json` still
carries the ticket it saw when it took control: the launch ticket for the
launching parent, or the ticket read after the attach acknowledgement and
confirmed by the following `hello`. Every accepted attach rotates the ticket,
so a later controller always removes that evidence. A stop that fails may
fall back to terminating the helper only through a channel that still holds
it. A stop the helper refuses as `instance_not_owned` never does. A refused
call records nothing; the driver's next call attaches afresh with the current
ticket and so becomes the controller again.

| Exit | Guest | Session | Driver records | Outcome | Tests |
| --- | --- | --- | --- | --- | --- |
| The helper receives a request with a revoked or missing session | Unchanged | Current session kept; the request is refused as `instance_not_owned` | Nothing | Control | `ProtocolTests.testAcceptedAttachRevokesThePreviousFIFOSessionInTheRequestLoop`, `ProtocolTests.testPoisonedOrStalledFIFOFrameDetachesAndAReattachKeepsControl` |
| The driver is refused as not owned during `force_stop`, `pause`, `resume`, `observe` or `destroy` | Never signalled | Driver drops its channel; the helper keeps the other controller's session | Run record unchanged; the call returns `Refused(InstanceNotOwned)` | Control (the other controller) | `apple_driver::a_channel_without_control_never_signals_the_helper`, `apple_native::native_revoked_channel_never_signals_the_helper` |
| Another attach in the driver process supersedes a channel | Never signalled | The poisoned channel never writes again; the next call attaches afresh | Nothing | Control | `apple_native::native_accepted_attach_revokes_the_previous_channel` |
| The helper reads a malformed FIFO frame (poisoned channel) | Paused | Cleared; a controller with the current ticket may attach within the grace period | Nothing | Self-stop unless re-attached | `ProtocolTests.testPoisonedOrStalledFIFOFrameDetachesAndAReattachKeepsControl`, `ProtocolTests.testGarbledFIFOFrameCanBeFollowedByANewFrameAndReplacedFIFOIsRejected` |
| The driver reads a malformed reply | Not touched | Channel broken; the next call re-attaches from the watched process | `OutcomeUnknown`, run record unchanged | Uncertain, then control | `apple_native::native_recovery_and_descriptor_cleanup` (garble), `apple_driver::faults_cannot_confirm_a_running_or_stale_guest_stopped` |
| A FIFO frame stalls or is truncated for over a second in the helper | Paused | Cleared, as above | Nothing | Self-stop unless re-attached | `ProtocolTests.testPoisonedOrStalledFIFOFrameDetachesAndAReattachKeepsControl` |
| A driver exchange times out, or a lost acknowledgement leaves an attach unanswered | Not touched, except that a failed stop with evidence of control terminates the helper | Channel broken; the next call re-attaches from the watched process | `OutcomeUnknown`; a stop without evidence reports `CannotVerifyWorkloadStop`, with it `RunContainmentUnverified` | Uncertain, then control | `apple_native::native_recovery_and_descriptor_cleanup` (slow observe, lost acknowledgement, hung stop), `apple_native::native_revoked_channel_never_signals_the_helper`, `apple_driver::a_channel_without_control_never_signals_the_helper` |
| A reply carries another request's ID | Not touched | Channel broken; the next call re-attaches | `OutcomeUnknown` | Uncertain, then control | `apple_native::native_recovery_and_descriptor_cleanup` (wrong reply ID) |
| The FIFOs become invalid between two requests (loop guard) | Paused | Cleared; no FIFO is left to attach through | Nothing | Self-stop | `ProtocolTests.testFIFOInvalidatedBetweenRequestsDetachesTheController`, `ProtocolTests.testAcceptedAttachRevokesThePreviousFIFOSessionInTheRequestLoop` |
| The FIFOs become invalid inside a request | Paused | Cleared; no FIFO is left to attach through | Nothing | Self-stop | `ProtocolTests.testFIFOInvalidatedInsideARequestDetachesTheController` |
| The driver finds a FIFO or the directory replaced or widened | Not touched | The driver refuses to write; an attach is refused | `OutcomeUnknown` | Uncertain; the helper's own check detaches it | `canaveral_vm::apple::native::tests::fifo_permissions_are_owner_only_at_creation_and_before_use`, `ProtocolTests.testFIFOWireRefusesWiderPermissions` |
| The watched parent exits, or standard I/O ends or carries a malformed frame | Paused with grace; without grace, force-stopped, with a stop proof only if the stop is verified | Cleared | A successor recovers by the helper's proof or attaches | Self-stop unless re-attached | `SupervisorTests.testGracePausesBeforeAttachAndNeverResumesAutomatically`, `WatchdogProcessTests.testRealParentExitReachesBlockedActorWatchdog`, `apple_driver::parent_loss_recovery_follows_the_helpers_proof` |
| The helper exits: after a verified stop, at the end of grace, at the deadline or by its hard exit | Stopped with a framework stop proof, or indeterminate | Gone | `Stopped` with the proof; otherwise `OutcomeUnknown(RunContainmentUnverified)` and never reused | Self-stop or uncertain | `apple_driver::helper_exit_cannot_authorize_stop_acknowledgement_or_destroy`, `apple_native::native_recovery_and_descriptor_cleanup`, `WatchdogProcessTests.testRealHardExitWithBlockedActor` |
| The instance directory is not owner-only at launch | None was created | None | Launch refused before spawning and recorded as never run | Control (nothing ran) | `apple_native::native_reaped_unrequested_helper_never_ran`, `canaveral_vm::apple::native::tests::fifo_permissions_are_owner_only_at_creation_and_before_use` |
| The helper cannot publish the next ticket while accepting an attach | Force-stopped, with a stop proof only if the stop is verified; the helper exits | Gone | `Stopped` with the proof; otherwise `OutcomeUnknown` | Self-stop | None hosted: the helper exits its own process |

A launch the backend refuses before any helper can have run (the helper
cannot be spawned, the instance directory is not owner-only, or the helper
was killed and reaped before any request reached it) is recorded as stopped
with explicit proof that the generation never ran, so a retry or destroy on
the same boot needs no helper identity. The last case relies on the helper
creating a guest only on `configure`; a helper test fails if any other
request creates one. A launch that may have started a helper stays
uncertain.

The service UID and root are trusted. A same-UID process can read the fresh
ticket, attach and so revoke the current controller, write or interleave
frames, name another process's PID, and tamper with private state. A multi-tenant Mac requires a socket that authenticates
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
