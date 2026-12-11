# Linux sandboxes

A Linux sandbox is a disposable microVM for one ephemeral workload.
Firecracker gives it native KVM, the requested vCPU count and memory, a
private writable copy of a digest-checked raw disk, and direct kernel
boot with an optional initrd. It can also have one isolated virtio NIC
and a private agent stream.

## Engine installation

Firecracker and its Jailer run as separate Apache-2.0 executables. Both
architectures use v1.18.0. Install the two members as `firecracker` and
`jailer` under `<engine_store>/v1.18.0/<x86_64|aarch64>/`. The
installer verifies the archive SHA-256 before extraction. The driver
checks both executables before preparing and launching an instance.
The adapter verifies the opened Jailer descriptor before exec and copies
the verified Firecracker bytes to a root-owned path for Jailer.

To update the pins, obtain the release's asset digests from GitHub with
`gh api repos/firecracker-microvm/firecracker/releases/tags/<version>`
and compare the SHA-256 of each downloaded archive with its asset
digest. Extract each verified archive's `SHA256SUMS`, hash its two
versioned executables separately, and compare each hash with the entry
for that architecture and executable. Update `engine_pin`, the
portable pin test, and the fixture installer together. [Upstream release](https://github.com/firecracker-microvm/firecracker/releases/tag/v1.18.0)

The state root needs a short path on an executable filesystem. It and
the engine store must have root-owned, non-writable-by-others
ancestors with no symlinks. The state root itself is owner-only. The
operator supplies trusted kernel and initrd paths with the same ancestor
requirements. The optional TAP needs `/dev/net/tun` and a trusted
iproute2 executable at `/usr/bin/ip`, `/usr/sbin/ip`, `/bin/ip`, or
`/sbin/ip`. The launcher checks those paths and executes the opened
binary. The launcher needs a dedicated
writable cgroup v2 subtree and early helper dispatch via
`qemu::run_helper`. Host root, the launch helper, and those host inputs
are trusted.

## Isolation and recovery

Provision a small numeric ID range starting at 65,536 or higher. This
floor excludes the conventional low system and login IDs, the
systemd dynamic ID band, and the 65,534 overflow identity. The driver
checks the configured range against the host user and group databases
at configuration and again before each reservation. Lookup errors block
allocation. The operator must reserve non-overlapping ranges on the
same host and exclude subordinate IDs from `/etc/subuid`, `/etc/subgid`,
or the site's subordinate ID provider. Host account lookup cannot detect
either overlap. The operator must keep the assigned IDs reserved for the
full lifetime of each instance.

The driver records the assigned identity and
supervisor verifier in a durable receipt before writing any jail-owned
file. It releases the identity only after removing the instance's
files and confirming the generation cannot run. A failed prepare removes
its unpublished staging files before releasing the ID. A later allocation
can reclaim an interrupted prepare once it owns that instance's lock and
finds no published or detached directory. A same-ID retry can keep its
receipt if it has not been reclaimed. A retry of destroy can use the separate
identity receipt after the detached directory's inner record is gone.
Preparation creates the staging directory itself with an ownership
marker and records its device, inode and marker in the receipt, the
owner record and, at destroy, the identity receipt. Reclaim, retried
preparation and destroy open that directory without following links,
check the identity and remove contents relative to the descriptor,
without crossing into another mount. Jail teardown removes links and
device nodes themselves, never their targets. A directory that does not
match is refused with `instance_not_owned` and left untouched.
Drain instances created by the earlier fixed-identity driver before
enabling the range. [Firecracker v1.18.0 production guidance](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/prod-host-setup.md)

The watchdog admits the adapter as PID 1 of a new PID namespace.
Jailer and Firecracker stay inside that namespace and the workload
cgroup. Jailer switches to the assigned UID and GID, sets up the chroot,
and leaves Firecracker's default seccomp filters enabled. The adapter
retains its watchdog parent-death signal. Linux kills the namespace's
remaining processes if PID 1 dies, while the watchdog writes
`cgroup.kill` on its ordinary and error exits. The Jailer's optional
`--new-pid-ns` is unnecessary because the namespace already includes
the adapter and the engine. [Pinned Jailer documentation](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/jailer.md)

The optional TAP has no addresses and lives in a private network
namespace with no host link or routes. The TAP disappears when its
namespace loses its last process. The guest agent listens on AF_VSOCK
port 1024. Under the instance lock that lifecycle operations use, the
driver checks the handle's ownership, refuses an instance with a durable
destroy intent, opens the expected Unix socket beneath the verified
instance directory without following links, connects to it and verifies
the peer UID and GID against the reservation. The connected stream stays
bound to that listener, so a destroy and same-ID replacement after the
lock is released cannot redirect it. The driver then performs the
handshake before returning an ordered stream.

Prepare and every mutation use `Driver::for_supervisor(&token)`.
`start_paused` configures the microVM without executing guest
instructions. A generation-bound watchdog deadline authorizes the first
resume. A stale fencing epoch cannot replace it. Destroy proves the
workload absent before removing its jail, writable disk, boot files,
sockets, and logs. Linux removes processes, cgroups, and namespaces on
reboot. The recorded boot ID prevents an old generation from
identifying a new process. Linux QEMU and Firecracker retain at most
4 MiB from the current launch and replace that log on the next launch.

## Callers and verification

Call `select_engine(&VmSpec, SandboxBoundary::JailedMicroVm)` with the
full device request. Firecracker handles direct kernel boot with the
minimal device set and either `Network::None` or `Network::Isolated`.
Other requests require the caller to explicitly pass
`SandboxBoundary::HostCredentials` to select QEMU. The legacy attachment
name `"isolated"` is refused even with that acceptance. Use
`Network::Isolated` to request the private network.
That QEMU path runs with the helper's host credentials and currently
lacks a chroot, credential drop, and QEMU seccomp. It refuses
`Network::Isolated` and additional devices it cannot provide. Using it
for hostile sandboxes requires matching private network and agent
transports, per-instance credentials, explicit privilege dropping, and
testing `-sandbox on` with disk and device access under those credentials.

Use `FirecrackerDriver::new(Config) -> Result<FirecrackerDriver>` and
pass a resolved `LocalImage` as the `BootDisk` in the spec. The driver
supplies `connect_agent(&InstanceHandle, Duration) -> io::Result<UnixStream>`.
Apple direct kernel boot can use the same `VmSpec` and `Driver` with
its own stream adapter.

The required x86-64 KVM job uses pinned Linux 6.18.62 binaries and
builds a static echo init. It exercises lifecycle, crash recovery,
watchdog loss, identity isolation, and the agent stream. The network
test also places a reachable TCP canary directly on the TAP to check that
the guest detects a broken boundary. Setup or KVM absence fails the job.
The fixture logs the source commit and dirty state. Labs using metadata-free
snapshots pass `CNV_FIXTURE_SOURCE_HEAD` and `CNV_FIXTURE_SOURCE_DIRTY` from
the source checkout. `force_stop` has a two-second caller budget. The native
deadline test uses that duration to bound task containment after expiry.
Its watchdog-loss ceiling and readiness windows accommodate test scheduling.
ARM64 uses the same fixture in the nested-KVM lab. A physical host
reboot and suspend timing require additional native runs. The Apple
backend, image store, routed attachments and ephemeral API remain
separate work.
