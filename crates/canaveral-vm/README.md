# Canaveral VM drivers

`Driver` is a synchronous, platform-neutral interface. Prepare persists an
immutable specification and returns a serializable ownership handle. Keep the
handle private. Reuse it after a driver restart. `Refused` means the operation
made no lifecycle change, `Failed` means the resulting state is known, and
`OutcomeUnknown` requires observation before another decision.
`testing::driver_conformance` runs the lifecycle and crash checkpoints against
a fixture that can reopen a driver over the same state.

## Linux QEMU

Supply absolute paths to a trusted native-architecture QEMU, `qemu-img`, and
an executable that dispatches the private `run_helper` entry before its
normal CLI. Use ordinary ELF executables without set-ID bits or file
capabilities. The example helper can be used for operator trials. KVM is required
in production. The `testing` feature has an explicit software-emulation
option. The caller creates an owner-only state root on a local filesystem,
sets resource limits, and keeps base, kernel and firmware files under trusted
host control. Use a raw base image with no write permission bits. Prepare
checks its SHA-256 and creates a per-instance qcow2 overlay. Firmware variables
are copied from the supplied template. Put the serial and agent paths directly
inside the instance directory. A named Linux network attachment is a caller-
managed tap. No network is configured by the driver.

The driver syncs ownership and launch-intent records before spawning. The
watchdog writes the host boot ID, PID, PID start time and per-launch token
durably before releasing a pipe gate that permits QEMU to execute. A
crash with no PID record leaves a launch intent that can be cancelled by
`force_stop`. Its bootstrap cannot run vCPUs. Signals use a pidfd after
verifying the recorded identity. The QMP peer must be the same process, and the
socket and instance directory are owner-only. The process group and optional
delegated cgroup are per launch. The bootstrap moves itself into the cgroup
before executing QEMU.

A certified stop takes up to two seconds under ordinary scheduling and local
filesystem conditions. The driver uses QMP `stop` and `query-status`, records
halt before sending `quit`, then escalates to SIGTERM, SIGKILL and, if needed,
`cgroup.kill`. It verifies process exit and cgroup emptiness. An exit without
the earlier halt evidence is `ExitedUnverified`. An unresponsive kernel,
unreadable identity or live process without a stop proof yields uncertainty.
Linux reports process exit through the pidfd even while the kernel retains a
zombie for its parent to reap. Destroy can remove disposable files after an
unverified exit once process absence and cgroup emptiness are established.

For supervised starts, call `start_paused`, `arm_deadline`, then `resume`.
Use a same-boot `BootInstant` from `CLOCK_BOOTTIME`. A boot-time timerfd wakes
the watchdog when the deadline expires. The watchdog retains the
deadline across caller hangs, restarts or death while its own process survives.
Its death sends SIGKILL to QEMU through Linux's parent-death signal. Run the
watchdog outside any daemon restart policy that kills its entire service
cgroup if workloads should survive that restart. If a stalled caller holds
the instance lock, the watchdog still attempts a bounded stop. That path
cannot certify that a concurrent caller did not resume after QMP reported
halt. Deadlines count suspend and are acted on after wake when userspace runs
again. Pre-sleep pause, wake admission, lease rules, kernel stalls and host
reboot recovery beyond local observation belong to the supervisor or native
qualification.

## Verification

Ordinary tests cover the portable contract and, on Linux, QMP protocol,
launch cuts, process identity, escalation and watchdog expiry with fixture
processes. They do not prove native guest boot, KVM, firmware or tap behavior,
delegated cgroup enforcement, suspend/wake timing, or the real VM stop bound.

On an operator-approved Linux KVM host, set `CNV_QEMU_SYSTEM`, `CNV_QEMU_IMG`,
`CNV_QEMU_BASE` (absolute read-only raw image), `CNV_QEMU_BASE_SHA256`,
`CNV_QEMU_KERNEL`, `CNV_QEMU_CMDLINE` (with the guest serial console enabled),
and `CNV_QEMU_SERIAL_MARKER` for the expected boot milestone. Set
`CNV_QEMU_INITRD` or `CNV_QEMU_CGROUP` when needed. This trial checks direct
kernel boot, serial output, pause, resume and stop.

```sh
cargo build --locked -p canaveral-vm --example qemu-helper
CNV_QEMU_HELPER="$PWD/target/debug/examples/qemu-helper" \
  cargo test --locked -p canaveral-vm --test native real_qemu_kvm_boot -- --ignored
```
