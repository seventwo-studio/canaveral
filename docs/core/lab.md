# Linux rehearsal lab

Use the lab to run privileged Linux tests on an Apple silicon Mac. Each
result is a **single-machine rehearsal**. The architecture's
[phase 0 and phase 1 proofs](../architecture.md#build-order) require separate
real machines, and phase 2 requires leasing each environment kind on real
hardware.

## Harness invariants

`script/lab/lab` holds these invariants. The `core/lab-linux` and
`core/lab-macos` jobs test each one with a stubbed `limactl` that records
its arguments and reports a configurable effective configuration. They
prove the harness's checks and the commands it sends, not Lima's or a
guest's behaviour.

1. **Host isolation.** A guest never gets a writable host mount. It gets
   only what [`ubuntu.yaml`](../../script/lab/ubuntu.yaml) defines: no
   mounts, one port forward rule that ignores every guest port, and the
   Lima `user-v2` network. See [what is enforced](#what-is-enforced).
2. **Ownership.** The harness stops, deletes or changes only instances it
   created. `create` runs under the lab's lifecycle lock and writes a random
   token into the new instance's own `lima.yaml` (its `message` field).
   The harness stamps the instance as its own only after its
   `limactl create` succeeded and the new `lima.yaml` carries that token.
   Every command that touches an instance checks that the stamp and
   `lima.yaml` carry the same token.
3. **Capacity and recovery.** Booting requires free memory and disk
   headroom, as described below, and a failed or interrupted boot stops the
   guest the harness started and records a [recovery state](#recovery-states).
4. **Prerequisites fail before side effects.** `networks-native`,
   `mesh-native` and `executor-native` resolve the ref and check that it
   contains every file their suite needs before syncing anything into the
   guest. The error names each missing file. `container-runtime` checks for
   the synced runtime pins in the guest before downloading anything.
5. **Coverage evidence.** Each platform job maps its own test names, so a
   test that runs only on macOS cannot be satisfied by the Linux job. The
   native-suite coverage IDs name the stubbed dispatch they test.

### What is enforced

The harness uses only a lab-owned Lima home. It creates the home itself,
with mode 0700 and a `.canaveral-lab-home` marker, and refuses a home that:

- it did not create (no marker);
- is a symlink, is owned by another user or is writable by group or others;
- lies below a directory, from `/` down to its parent, that is not a real
  directory owned by root or you, or that is writable by group or others
  without the sticky bit;
- has a `_config` directory that is not private, or that holds anything
  other than Lima's generated `user` and `user.pub` and the harness's
  pinned `networks.yaml`;
- has a pending journal (`.canaveral-lab-pending`) that is not a private
  directory.

The harness resolves the home's parent once, following symlinks such as
macOS's `/tmp` and `/var`, checks every directory on the physical path
and passes only that path to Lima. The default `~/.lima-canaveral` and
homes below `/tmp` or `$TMPDIR` pass these checks.
They use POSIX ownership and mode bits; access control lists are not read.

The trust boundary is your account. The checks stop another local account
from replacing the home or an ancestor before Lima reads it when filesystem
ACLs grant no additional access. The harness checks POSIX ownership and
permissions. Processes running as your account are trusted.

Lima chooses what backs an instance's `lima: user-v2` network from
`_config/networks.yaml`. In Lima v2.3.0 (`pkg/networks`) a network whose mode
is `user-v2` runs gvisor-tap-vsock as you, without sudo; any other mode
starts the privileged `socket_vmnet` helper and can attach the guest to a
host network. Before Lima runs, the harness writes
[`networks.yaml`](../../script/lab/networks.yaml), which defines only
`user-v2` in that mode on 192.168.104.0/24, and refuses a home whose copy
differs by any byte or is not a private, caller-owned regular file with a
single link. To adopt a home with Lima's generated copy, remove
`_config/networks.yaml` and let the harness write its own.

Lima 2.3 merges `_config/default.yaml` and `_config/override.yaml` into
every instance whenever it loads one, and embeds `_config/base.yaml` into a
new instance, so any of them refuses the home. The harness also removes
every `LIMA_*` and `LIMACTL_*` variable except `LIMA_HOME` before running
`limactl`.

Before every boot, after `create` and on each `start`, the harness reads the
effective configuration with `limactl list --json` and refuses to boot when
any of these differs from the allowed set:

| Setting | Allowed value |
| --- | --- |
| `mounts`, `copyToHost`, `additionalDisks`, `blockDevices`, `provision`, `caCerts.files`, `caCerts.certs` | Empty |
| `base` | Absent |
| `portForwards` | Exactly one rule: guest IP `0.0.0.0` with `guestIPMustBeZero: false`, guest ports 1 to 65535, protocol `any`, `ignore: true`, and no reverse, static or socket forwarding |
| `networks` | Exactly one, `lima: user-v2`, with no socket and no `vzNAT` |
| `ssh.forwardAgent`, `ssh.forwardX11`, `ssh.forwardX11Trusted`, `ssh.loadDotSSHPubKeys` | `false` |
| `rosetta.enabled`, `vmOpts.vz.rosetta.enabled`, `audio.microphone` | Not enabled |
| `video.display` and `audio.device` | `none`, and empty or `none` |
| `propagateProxyEnv` | `false` |
| `vmType` | `vz` |
| `images` | Only the pinned Ubuntu image and digest |
| CPUs, memory, disk and `nestedVirtualization` | The values of the profile and `--no-nested` choice used at creation |

A refused instance stays unbooted in the `config-refused` state. The check
does not cover settings that grant no access to the host, such as `env`,
`dns`, `timezone` and the host resolver. Lima's own SSH forward listens
only on Mac loopback. A guest booted outside the harness is not checked.

## Start a guest

Use Lima 2.3 or later, Git and `jq`. Nested KVM requires an M3 or later with macOS 15
or later. On a Mac without nested virtualisation, pass `--no-nested` to
`create` for installer and mesh rehearsals. Verify that the guest can
open `/dev/kvm` before running a KVM test.

| Command | Effect |
| --- | --- |
| `script/lab/lab create cnv-lab-a` | Create, boot and provision a new guest. |
| `script/lab/lab sync cnv-lab-a /path/to/worktree` | Copy tracked files and unignored edits from the worktree. |
| `script/lab/lab sync cnv-lab-a /path/to/worktree COMMIT` | Copy the committed tree at a ref or SHA. |
| `script/lab/lab run cnv-lab-a -- cargo test --locked -p canaverald` | Run in the guest source directory as the Lima user. |
| `script/lab/lab run cnv-lab-a --root -- sh -ec 'test -c /dev/kvm; exec 3<>/dev/kvm'` | Verify root can open nested KVM inside the guest. |
| `script/lab/lab stop cnv-lab-a` | Shut down the guest and retain its disk. |
| `script/lab/lab start cnv-lab-a` | Boot the retained guest and retry provisioning if it did not finish. |
| `script/lab/lab destroy cnv-lab-a` | Delete a stopped guest and its disk. |
| `script/lab/lab list` | Show lab guests, their recovery states and unfinished creates. |
| `script/lab/lab clean cnv-lab-a` | Remove an unfinished create, or a stopped guest that never became ready. |
| `script/lab/lab --help` | Show syntax and valid names. |

The template pins Ubuntu 24.04 Server ARM64 release `20261017` at
`sha256:50e24e1fb79e89116e939d90aa7738f7af48c442fa1bc2510131e0b39c50348e`.
Lima verifies the image before boot. Node 24.11.0 matches CI and is
verified against the distribution checksums. Cargo uses the copied tree's
`rust-toolchain.toml`, including its component list. Provisioning installs
the Linux mesh CI tools (`iproute2`, `tcpdump`, `wireguard-tools` and
`xxd`), their runtime prerequisites, build tools, QEMU for ARM64 and tools
for preparing a small native boot fixture. APT resolves package updates
through Ubuntu's signed repositories, so record the actual package and
kernel versions with each trial.

The lab uses its own Lima home at `~/.lima-canaveral`. Override it with
an absolute `CANAVERAL_LAB_HOME` naming a directory that does not exist
yet in an existing parent; the harness creates it. Keep that path short
for macOS's Unix socket limit. Instance names begin with `cnv-lab-`.
Lima caches the downloaded image in its usual download cache. Each guest
has 4 vCPUs, 6 GiB of RAM and a 30 GiB sparse disk.

### Capacity

`create` and `start` refuse to boot unless all of these hold:

- Free memory, from `memory_pressure` and `hw.memsize`, is at least 8 GiB
  for the host plus the memory of each guest about to boot: this guest in
  the default profile, the remaining cluster guests in the cluster profile.
- The one-minute load average is below 12.
- Free space on the Lima volume covers the maximum disk size of every
  instance in the lab home, as Lima reports it, plus the requested disk,
  less the space those disks already occupy, plus a 50 GiB margin. A first
  default guest needs 80 GiB free. An instance whose disk size cannot be
  read refuses the boot.
- At most two guests are active in the default profile. The cluster
  profile allows three, all created with that profile in a dedicated home,
  and leaves four logical CPUs for the host after every active VM.

### Recovery states

The harness records each lab guest's state in the instance directory.
`lab list` prints it with Lima's status. A failed or interrupted (INT or
TERM) boot or provisioning stops the guest the harness started before the
command exits.

| State | Meaning | Recovery |
| --- | --- | --- |
| `pending` (`creating`, `create-failed`, `interrupted`) | `limactl create` did not finish under this harness. The record holds the create's token; no ownership stamp exists. | `lab clean NAME` deletes the instance only if its `lima.yaml` carries that token, removes an empty directory, and otherwise leaves the instance untouched. It refuses a record that is a symlink, has another hard link, is readable or writable by group or others, or lacks a well-formed token; `lab list` shows such a record as `refused`. |
| `created` | Created and stamped, not yet booted. | `lab start NAME` or `lab clean NAME`. |
| `config-refused` | The effective configuration differs from the allowed set. Never booted by the harness. | Fix the Lima home, then `lab start NAME`, or `lab clean NAME`. |
| `booting`, `provisioning` | The harness was killed without a chance to recover. The guest may be running. | `lab stop NAME`, then `lab start NAME` or `lab clean NAME`. |
| `boot-failed`, `provision-failed`, `interrupted` | The step failed or was interrupted and the guest was stopped. | `lab start NAME` retries boot and provisioning; `lab clean NAME` removes it. |
| `ready` | Booted and provisioned. | `lab stop NAME` and `lab destroy NAME`. |

`clean` refuses a ready guest and one that is not stopped. A stale
`.canaveral-lab-lock` left by a killed harness must be removed by hand
after checking that no lab command is running.

Use the [three-guest cluster recipe](../../script/lab/cluster.md) for the
smaller, opt-in cluster profile and direct containerd setup. The recipe
**requires a compatible ref that main does not yet provide**.
Its project checks use `script/lab/project-probe.sh` for DNS and HTTP
from inside a task's network namespace. They use
`script/lab/capture-http.sh` for a DNS and HTTP capture on the project
bridge. Both accept `--help`.

Guests share Lima's unprivileged `user-v2` network. Use
`ip -br -4 addr show` in each guest to confirm its address before a
multi-node trial. Lima automatically forwards only its loopback SSH
listener. Use `run` to reach guest-loopback endpoints or `forward` for one
explicit Mac-loopback tunnel.
Run namespace, routing, service and account operations inside the guest.
The guest has only the effective settings listed in
[what is enforced](#what-is-enforced).
[Lima user-mode networking](https://lima-vm.io/docs/config/network/user-v2/).

Use only trusted source trees. For worktree snapshots, review unignored files
before syncing. Ignored build output, Git metadata and submodule contents
are omitted. Each sync replaces the guest source directory and preserves
`/opt/canaveral-lab/target`; finish commands using the current source
before syncing another tree. Build as the Lima user and elevate the
privileged test or helper, so the build cache stays writable by the user.

`run` passes the command and its arguments through, streams stdout and
stderr and returns the guest exit status. Use an explicit `bash -c` for
a guest pipeline or shell expression. To record a trial, redirect both
streams to a private file outside the repository. Include the commit SHA,
UTC start and end times, command line, guest OS, kernel and tool versions,
and exit status. Keep setup credentials, passwords, session files and key
material inside the guest and out of logs. Stop all guests when finished and
retain them if another author will reuse them. Local host tests exercise
the harness against a stubbed `limactl` with
`node --test script/lab/lab.test.mjs`, which the required `core/lab-linux`
and `core/lab-macos` jobs also run.

## Reproduce the Linux suites

**Requires a compatible ref that main does not yet provide.** These suites
use `script/core/host-executor-fixture.sh`, the `canaveral-network` crate
and the daemon `mesh_linux_wire` test, none of which is on main. Each
command resolves REF and checks the files its suite needs before syncing,
and names any that are missing. The coverage IDs for these commands record
only the stubbed dispatch; the suites themselves run in their own hosted
jobs on refs that contain them.

Run the hosted `Linux mesh wire` steps from a trusted source ref. The command
archives that ref into a running guest and runs the portable checks, wire
fixture, enrolled daemon fixture and coverage check there. Guest provisioning
already installs the job's `iproute2`, `tcpdump`, `wireguard-tools`, and `xxd`
packages. The fixtures need Linux 6.6 or later with WireGuard, TCX and BPF
including `BPF_PROG_RUN`. They obtain `CAP_NET_ADMIN` and `CAP_BPF` inside
the guest, mount private bpffs and use private lock directories.

```sh
script/lab/lab mesh-native cnv-lab-c1 /path/to/mesh-worktree REF
```

For the hosted **Project network packets (Ubuntu)** fixture, use a running
cluster-profile guest with `iproute2`, `nftables`, `conntrack`,
`iputils-ping`, `iputils-arping` and `tcpdump`. Run one fixture at a time
per guest and select a trusted ref. The command replaces the guest source
with a Git archive, reuses the guest-only Cargo cache and lets the fixture
enter its privileged namespaces inside the guest.

```sh
script/lab/lab networks-native cnv-lab-c1 /path/to/networks-worktree REF
```

For the hosted **Enrolled Linux container executor (Ubuntu)** fixture,
use a running cluster-profile guest with `iproute2`, `nftables`,
`conntrack`, Go and OpenSSL. The fixture uses a private containerd socket,
test daemons, and a disposable network namespace. The harness archives the
trusted ref and supplies guest scratch space for the fixture.

```sh
script/lab/lab executor-native cnv-lab-c1 /path/to/executor-worktree REF
```

The QEMU and installer trials also **require a compatible ref that main
does not yet provide**: the installer commands are in
`crates/canaveral-install/TRIAL.md`, which is not on main, and the harness
does not check these refs. For QEMU, follow the verification section in
`crates/canaveral-vm/README.md` on the driver ref. Build the helper and
native test as the Lima user. Run the native test with a KVM-capable
identity, a checksummed raw base, an ARM64 kernel and initramfs with a
serial readiness marker. A delegated cgroup v2 subtree adds a check on
the placement of QEMU and its watchdog. The installer uses a fresh
systemd guest and the commands in `crates/canaveral-install/TRIAL.md`
on the installer ref. An embedded dashboard build allows the installed
binary to serve the production bundle through the same guest API listener.

## Rehearse Apple virtualisation

The rehearsal builds against the `SupervisorToken` type in `canaveral-vm`,
which main has had since #195; building it against main is unverified. The
**macOS examples require a compatible ref that main does not yet provide**:
they also build against the `MacOs*` restore and installation types, which
are not on main. The command checks REF for these types before building,
signing or writing evidence.

Run `script/lab/apple /path/to/worktree REF /path/to/private-evidence [MODE]`
as a non-root user in an operator-approved macOS login session. Supply
the development identity through `CNV_APPLE_SIGN_IDENTITY` in that session.
Use `CNV_APPLE_SIGN_KEYCHAIN` if a specific keychain is required. The command
requires an Apple silicon Mac, Xcode, the ref's Rust toolchain, `jq`, and
`qemu-img` (or its path in `CNV_APPLE_QEMU_IMG`). It prints
memory pressure, load, and free disk and needs normal pressure and at least
40 GiB free. Use an empty private evidence directory outside Git worktrees.

The command builds the driver and helper from an archive of the selected
ref. It verifies the Ubuntu ARM64 disk, kernel and initrd from the same
release pinned above, and verifies the helper's development signature and
virtualisation entitlement. The guest has no network interface. A serial
root mount followed by systemd or an explicit guest readiness marker
establishes guest boot. A throwaway guest echo server tests the helper's
local vsock relay. A missing reply fails that proof, while the command
continues through the deadline and cleanup checks.

The default `exchange` mode sends and receives bytes, then closes the relay.
`half-close` keeps the host read half and guest write half open until fencing.
`late-close` closes the relay about 600 ms before the deadline and then kills
the launcher. `control` boots without a socket device. `all` runs the four
cases sequentially with one build and stops the sequence if runtime cleanup
is unproven. Each case records continuous-clock timings and the helper's
fence log events with UTC timestamps.

Except in `late-close`, the launcher is killed two seconds before the armed deadline. A
generation-matched framework stop in the interval between deadline and
reconnect-grace expiry establishes independent fencing in this trial. A fresh
driver checks durable stop evidence before removal and checks for empty
inventory. If framework stop cannot be proven, the command retains the runtime
directory and reports its path. This rehearses post-deadline recovery, with the original
launcher gone. Successful live reattachment within grace, EFI, host sleep,
bridged networking, timing guarantees under load and independent-machine
acceptance require other trials.

### macOS restore guests

Fetch the IPSW to an empty private evidence directory. The fetch command
uses the host framework’s `VZMacOSRestoreImage.latestSupported` HTTPS URL
on Apple’s servers. It checks the advertised byte count against the disk
budget before downloading. It then verifies the downloaded size and reads
the image with the framework to check its build, version and hardware
requirements. It records the SHA-256 and retains a read-only IPSW. Use
a separate empty evidence directory for the install rehearsal.
Set `CNV_APPLE_MACOS_WORK_ROOT` on fetch to retain the IPSW on an external
volume while keeping verification evidence internal. The fetch checks both
volumes and publishes the image after size, framework metadata and digest
verification.

```sh
script/lab/apple macos-plan FREE_KIB IPSW_BYTES
script/lab/apple macos-split-plan INTERNAL_FREE_KIB EXTERNAL_FREE_KIB IPSW_BYTES
script/lab/apple macos-fetch /path/to/private-fetch-evidence
script/lab/apple /path/to/worktree REF /path/to/private-run-evidence macos RESTORE_IPSW SHA256
```

The download plan reserves a 40 GiB sparse guest disk at its full size,
1 GiB for working files, the IPSW and a 25 GiB free-space floor. The
launch plan accounts for the IPSW already on disk. Keep the IPSW, builds,
runtime and retained disk on the same APFS volume. The harness requires
a successful same-volume `clonefile` for the staging copy. The harness
probes the signed helper with `--restore-staging-policy clone-only` and
sets `staging_policy: "clone-only"` in the restore spec.
Clone refusal stops the rehearsal. Run one rehearsal at a time with no
other macOS guest running. Preflight records the name, CPU count and
memory allocation of active Lima Linux guests without changing them.
It refuses a VM it cannot identify as a Lima Linux guest. Reserve 8 GiB
per planned guest, up to two, and require at least 40% projected free
memory and a one-minute load below 12. On a memory or load miss, sample
again each minute for up to 15 minutes.

The macOS runner uses an optimized build because the driver verifies the
full IPSW for each admission.

Set `CNV_APPLE_MACOS_WORK_ROOT` to an external scratch directory containing
the public IPSW, and optionally `CNV_APPLE_MACOS_BUILD_ROOT` to a separate
build directory on that volume. The split budget reserves 100 GiB free
externally plus working files and room for one retained disk. The driver
keeps its active disk, restore staging and private control files in the
same instance directory, so those stay on the internal volume with the
journal and evidence. The internal budget reserves 25 GiB free, the disk,
working files and one full restore copy. The split path uses
`copy-fallback` because both helper staging destinations are internal.
Set `CNV_APPLE_STAGE_RESTORE_INTERNAL=1` to make the budgeted full copy
once before running the driver. The harness guards the copy on both
volumes, verifies its digest and probes an APFS clone on the internal
volume. The driver receives that internal image with `clone-only`.
The external volume holds the
public inputs and unsigned build output. Copy the helper and runner back
to private scratch before signing and running them.

To provision slots, set `CNV_APPLE_INIT_MACOS_SLOTS=1` after accounting for
all local guests and disk writers. Set `CNV_APPLE_MACOS_ROOTS_FILE` to a
private JSON file with `{"roots": [...]}` containing the absolute paths of
all existing Apple driver pools for the account. The harness adds its new
root. An existing journal requires separate operator reconciliation before
provisioning. After that reconciliation and after draining account VM
writers, the operator may set `CNV_APPLE_MIGRATE_LEGACY_SLOTS=1` to
archive an empty legacy journal. Where an older ownership inventory
exists, it must agree with the journal and stays in place. Successful
provisioning with the current helper verifies access to its boot-bound
POSIX shared-memory watermark.

The download and installer record free disk space about every 20 seconds.
Below 15 GiB, the fetch stops the transfer and removes the partial file.
During installation the harness stops the guest through the driver and
keeps the evidence. With split storage it checks both volumes, with a
15 GiB internal stop threshold and a 100 GiB external stop threshold.
It also stops the guest if the install exceeds 90
minutes. If the framework refuses the 40 GiB disk, report the requested
minimum if available and leave the disk size unchanged.

The install milestone is the driver's generation-matched `Installed`
outcome from `observe_macos_install`. The harness records `InstallFailed`
with its typed reason and `InstallCancelled` as terminal outcomes. The
driver checks live helper evidence before reporting an in-progress receipt.
The harness records `mac_os_install_outcome_unavailable` and retains
the media for inspection when installation lacks an `Installed` receipt,
even if a separate stop is proved. After
`Installed`, the harness starts the guest, observes `Running` for
60 seconds, pauses it and resumes it. It kills the launcher before expiry,
checks the generation-matched stop proof, and restarts the same instance
with a fresh generation while checking continuity of the disk, auxiliary
storage and machine identifier. Admission uses that instance and a second,
configured but uninstalled guest in a separate root. The third request
must return the typed limit refusal. With proved stops, the harness retains
one installed disk at `macos/installed.raw` in the evidence directory.
With split storage it exports that disk after stop proof and cleanup,
verifies its digest, and records the external path in the cleanup log.
The retained disk is an artifact of that instance.

The private evidence includes per-PID install and fence NDJSON from
Unified Log, plus driver stop replies and the generation-matched receipt
timestamps. A build read from inside the guest needs an existing guest
access path. The default isolated, headless rehearsal has neither network
access nor an agent connection.

This rehearsal exercises framework lifecycle observations on one Mac.
Guest-side readiness, vsock listener provisioning and unattended
first-boot setup are out of scope.

## Rehearsal map

In the two-guest topology, one guest can run several daemons on separate
addresses with separate state directories. Use distinct Linux namespaces
for links that need independent faults. Test a clean boot with `stop`
then `start`. For abrupt loss, forcibly stop only the disposable guest
playing the lost host, or kill its daemon and guest process to rehearse
process loss. For a live partition, drop traffic on the selected link
inside the guest, leaving its supervisor runnable. Freezing processes and
releasing them after their deadline exercises overdue admission. It does
not reproduce host suspend, kernel clock behaviour or pre-sleep callbacks.

Branch names below identify implementations or models available to try
together once their integration exists. **Partly** means the lab can run
a smaller proof or reproduce only part of the specified fault. The phase
1 [acceptance list](../architecture.md#what-phase-1-must-prove) defines
the exact workload and timing requirements.

| Proof | Lab | Branches or components | Topology and remaining gap |
| --- | --- | --- | --- |
| 0. Single-node install | Partly | `feat/core-installer`, dashboard bundle from `feat/typescript-sdk-dashboard` | A fresh Linux guest runs both roles under systemd. The guest CLI creates an organisation, project and key and checks them after a cold boot. The macOS half needs a separate Mac or a provisioned macOS guest for rehearsal. |
| 1.1 Three voters, host power loss | Partly | `feat/control-replication`, `feat/scheduler`, `feat/lease-heartbeats`, `feat/vm-supervised-ownership` | Guest A holds three separate voter processes and a replacement host, guest B the original KVM VM. Stop B abruptly. Voters share a physical failure domain, and the isolated branches need the integrated placement and replacement path. |
| 1.2 Live partition, then paused and killed daemon | Partly | `feat/mesh-macos`, `feat/lease-heartbeats`, `feat/vm-supervised-ownership` | Guest A holds control and the replacement host, B the original host and its QEMU watchdog. Drop only the link inside B, then repeat with B's daemon stopped by SIGSTOP and SIGKILL. The Mac-native command separately tests the Apple helper's deadline after its launcher dies. End-to-end fencing before replacement needs integration. |
| 1.3 Sleep past deadline and wake | Partly | `feat/host-supervisor`, `feat/vm-supervised-ownership`, `feat/mesh-macos` | Guest A holds control, B the VM. Exercise overdue resume with B's workload frozen and authority withdrawn. Real sleep, pre-sleep pause hooks, elapsed-time semantics and mesh re-admission need native suspend and integrated wiring. |
| 1.4 Deposed leader still receives heartbeats | Partly | `feat/control-replication`, `feat/lease-heartbeats`, `feat/host-supervisor` | Put the old voter and host in B, two voters in A. Cut old leader quorum traffic while leaving host-to-old-leader traffic. The pieces can be exercised independently. Show both refusal and a real VM stop once the transport, grants and supervisor are wired together. |
| 1.5 Sequential leader losses and one-way split | Partly | `feat/control-replication`, `feat/lease-loss-model`, `feat/mesh-macos` | Run at least three voter processes across A and B. Drop selected directions at guest namespace boundaries and rotate the isolated voter. The model explores safety, but this arrangement shares failure domains and needs end-to-end VM replacement wiring. |
| 1.6 Leader and membership change within one lease | Partly | `feat/control-replication`, `feat/store-membership-safety`, `feat/lease-heartbeats` | Use isolated voter processes across A and B. Replace a voter and transfer leadership while a host in B holds a lease. Can exercise membership and lease decisions, with a timed live lost-node proof still requiring their integration. |
| 1.7 Two-node recovery with approval | Partly | `feat/lease-loss-model`, `feat/control-replication`, `feat/host-supervisor` | One voter and host per guest. Block both directions, power off B, approve recovery in A and boot B. The exact two-node guest layout fits, but operator recovery, return cleanup and duplicate-free workload restart need a complete end-to-end path. |
| 1.8 Two of four voters lost; concurrent recovery | Partly | `feat/lease-loss-model`, `feat/store-membership-safety`, `feat/control-replication` | Two voter processes per guest. Kill one per guest, exercise concurrent recovery in the survivors and crash an acknowledger. Old epoch, cleanup acknowledgement and incarnation checks can be rehearsed in the model. The lab cannot independently power off four machines, and the full recovery path needs integration. |
| 1.9 Relay misses a revocation | Partly | `feat/mesh-macos`, `feat/mesh-control`, `feat/lease-heartbeats` | Run relay in a guest namespace in B and peers across A and B. Block the control link delivering revocations to B, leave the data path up and test expiry then re-admission. The wire suite checks the closed relay boundary. A real control-plane revocation replay before forwarding needs integrated roles. |
| 1.10 Planned and unplanned single-control maintenance | Partly | `feat/lease-loss-model`, `feat/lease-heartbeats`, `feat/host-supervisor` | Control in A, protected VM and supervisor in B. Stop A after acknowledged maintenance, at each pre-acknowledgement point and without warning beyond the lease. The model and supervisor cover slices. Full control maintenance issuance, propagation and restart need integration. |
| 1.11 Default timing home-network soak | No | Integrated phase 1 branches | Two guests can soak traffic and leases over user-mode networking. Shared CPU, clocks, uplink and power cannot exercise an ordinary home network across independent machines. |
| 2. Linux sandboxes | Partly | `feat/ephemeral-queue`, `feat/ephemeral-capabilities`, `feat/sandbox-firecracker` driver work | Linux guest can host a nested KVM microVM if the device and Firecracker kernel work. Agent lease, isolated guest access and cleanup need the Firecracker driver and end-to-end queue integration. |
| 2. Mobile devices | No | `feat/ephemeral-queue`, `feat/ephemeral-capabilities`; Android and iOS drivers pending | iOS needs Xcode and a bootable macOS guest with compatible Simulator. Android needs a compatible emulator and acceleration. Neither is provisioned or integrated by this Linux lab. |
| 2. Full desktops | Partly | `feat/vm-supervised-ownership`, `feat/vm-macos-guests`, `feat/ephemeral-capabilities` | Nested QEMU and the signed Apple helper can boot Linux. The macOS restore rehearsal targets framework installation, lifecycle and admission. Desktop setup, display and guest-agent wiring still need integration. |
| 2. Browser sessions | Partly | `feat/ephemeral-queue`, `feat/ephemeral-capabilities`; browser driver pending | A Linux guest can run an isolated browser process. The browser driver, leased target and capability integration are needed to rehearse the agent-facing proof. |

A macOS rehearsal would need a separate, provisioned Apple-silicon macOS
guest booted via Virtualization.framework, a compatible restore image,
and an operator-approved path for signing and entitling the Apple helper
and running the system installer and userspace mesh tunnel and route
operations inside that guest. Confirm separately whether the guest can
run Apple virtualisation workloads and Simulator. The Linux harness
does not provision that guest or use Mac host privileges.
