# Linux sandboxes

A Linux sandbox is a disposable microVM for one ephemeral workload. On a
Linux node the Firecracker driver supplies the requested architecture, vCPU
count and memory, a private writable copy of one digest-checked raw root
disk, and direct kernel boot with an optional initrd. A sandbox can have one
isolated virtio NIC and a private agent stream.

## Engine and host requirements

Firecracker and its Jailer run as separate Apache-2.0 executables. Both
architectures use v1.18.0. The archive digests and member digests in
`firecracker::engine_pin(Architecture)` come from the release and the
verified archive's `SHA256SUMS`. Install the two members as `firecracker`
and `jailer` under `<engine_store>/v1.18.0/<x86_64|aarch64>/`. The
installer verifies the archive SHA-256 before extraction. The driver
checks both executables before preparing a new instance and before a new
launch. The launch helper checks them again. A supervisor can still
recover and stop a recorded run if the engine store becomes unavailable. Store directories and executables must be
root-owned, with group and other write permissions removed. See the
[upstream release](https://github.com/firecracker-microvm/firecracker/releases/tag/v1.18.0)
and the [example fixture installer](../../script/core/build-firecracker-fixture.sh).
The verification code accepts a directory and an engine's compiled
member pins, so QEMU can use it when it gains release pins.

The Linux setup needs native KVM, a writable cgroup v2 subtree separate
from the daemon's cgroup, a short private state path, and the trusted host
helper with early dispatch to `qemu::run_helper`. The Jailer bootstrap
requires root and starts Firecracker as the configured non-root UID and
GID in a chroot with Firecracker's default seccomp filters. Use a
dedicated UID and GID reserved for the installation. Kernel and initrd
inputs are operator-provided host files. The helper requires root
ownership and rejects writable-by-others or symlinked boot files. A
state directory or engine store change calls for draining the
installation before reconfiguration.

The optional TAP needs host `/dev/net/tun` and iproute2 at `/usr/sbin/ip`.
The TAP lives in the workload's private network namespace. That
namespace has no host network link, bridge, configured addresses or routes.
The default request has no virtio NIC. The agent listens on guest
AF_VSOCK port 1024. The node connects through the owner-only host Unix
socket with `firecracker::connect_agent`, which handles the Firecracker
handshake and returns an ordered byte stream. The TAP carries Ethernet
traffic and has no path to either endpoint of the agent channel.
Host root, the node's trusted helper, the selected kernel and the
configured engine store are part of the trust boundary.

## Ownership and recovery

Prepare and every later mutation use `Driver::for_supervisor(&token)`.
The disk copy and boot files are staged under an intent naming the
installation, instance and owner verifier. The published owner record
binds the instance to the engine configuration. An interrupted prepare
can be retried by that supervisor. Destroy first proves the generation's
processes absent, then durably detaches the instance directory. Its
owner record stays available during cleanup, so the same handle can
finish a partial destroy. The private root also holds a fixed set of
hashed instance lock files shared across operations.

Each launch records its boot and generation before creating the watchdog
and workload cgroups. The watchdog verifies the bootstrap process
identity before permitting exec. The workload cgroup contains the
adapter, Jailer and Firecracker, including any descendants. The
instance directory holds the generation's jail, a link to the writable
disk, kernel and initrd copies, device nodes, API and agent sockets,
watchdog sockets and lifecycle records, plus serial and engine
diagnostics. The TAP disappears when the workload's network namespace
loses its final process. The workload cgroup must be empty before
removal, and the watchdog cgroup is removed once empty. On a later
generation, the adapter rebuilds the jail after the previous run's
absence is established. Destroy removes the remaining instance files.
On reboot, Linux removes process, cgroup and network namespace state.
The boot ID in the record prevents a stale launch from identifying a
new process.

`start_paused` configures the microVM without executing guest
instructions. An armed, generation-bound watchdog deadline authorizes
the first resume. The watchdog uses a boot clock and can pause or
kill the workload without the daemon. A stale fencing epoch cannot
replace the deadline.

## Callers and verification

Call `select_engine(&VmSpec, needs_additional_devices)` once per sandbox
request. Firecracker handles direct kernel boot with the minimal device
set and either no network or `NamedAttachment("isolated")`. QEMU handles
requests with other boot or device requirements. A driver can still
refuse a request it cannot realize. The Linux constructor is
`FirecrackerDriver::new(Config) -> Result<FirecrackerDriver>`.
Pass a resolved `LocalImage` (the `BootDisk` path and SHA-256) in the
`VmSpec`, then use the existing `Driver` preparation and lifecycle
methods. At agent connect time call
`connect_agent(&Path, Duration) -> io::Result<UnixStream>` on
`Prepared::agent_socket` for Firecracker. Apple direct kernel boot
can use the same `VmSpec` and `Driver` contract with its own
transport-to-stream adapter.

The required `core/vm-firecracker` job uses x86-64 KVM. The same fixture
passed on ARM64 with nested KVM in the Linux lab. It downloads checksum-pinned Linux 6.18.62 binaries
from a fixed Firecracker CI build and compiles only the static echo init. It installs the verified engine under
`/var/lib/canaveral-firecracker` because Ubuntu may mount `/run` with `noexec`.
It exercises lifecycle, crash cleanup, the deadline after launcher death,
and traffic through vsock with a TCP canary at the same port outside the
guest's network namespace. The job fails if KVM is absent. A physical
host reboot with persistent state and physical suspend timing require
additional native runs. The Apple backend,
image-store lookups, routed attachments, snapshots, warm pools and the
ephemeral API are separate work.
