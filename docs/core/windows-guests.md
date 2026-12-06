# Windows guests on Linux

Windows guests use direct x86-64 QEMU/KVM. The driver accepts
`Boot::Windows` with `WindowsBoot`, `WindowsFirmware` and
`PinnedWindowsMedia`. Set at least two vCPUs and 4096 MiB of memory. Use the
driver's configured resource limits to cap larger requests. The driver
requires a trusted x86-64 QEMU executable, `qemu-img`, and a trusted local
`swtpm` with TPM 2.0 support. Set the latter with `QemuDriver::with_swtpm`.

Supply an absolute path and SHA-256 for each input:

- A raw base disk and a read-only UEFI code image.
- A matching UEFI variables template. For Secure Boot, supply a Secure
  Boot firmware build and a template with the intended keys enrolled.
  `secure_boot` defaults to true and enables QEMU's protected pflash
  writes and SMM. The pin identifies the selected build and template.
- A licensed Windows installer ISO. Optional driver and unattended-answer
  ISOs are separate pinned inputs. The driver creates no answer files and
  supplies no credentials. Keep secrets out of the media. Canaveral
  bundles and fetches neither media nor a Windows licence.

The fixed machine is `pc-q35-8.2` and the enforced CPU model is
`Skylake-Client-noTSX-IBRS`. Windows sees a SATA AHCI disk and optical drives,
VGA, a TPM 2.0 TIS device and, only with a named tap attachment, an Intel
`e1000e` adapter. These avoid a VirtIO storage or network requirement during
stock Windows setup. Use the optional driver ISO for devices that your
Windows edition or installer requires drivers for. Confirm the adapter
with the intended guest release.

## Install, stop and run

1. Prepare and start paused through the supervisor-scoped driver. Arm the
   generation before resuming. `QemuDriver::windows_phase` reports the
   durable media configuration, either `Install` or `Run`. Use normal
   driver observation for power state.
2. Finish installation using the supplied media. The install phase prefers
   optical media for the first boot. An unattended image must handle the
   Windows Setup reboots correctly.
3. After the operator or installer has established success, stop through the
   driver. QEMU keeps QMP available after guest shutdown for a positive halt.
   Once both QEMU and
   swtpm are stopped, call `QemuDriver::complete_windows_install` with that
   generation and its supervisor token. The driver requires execution
   evidence and a confirmed halt before committing the operator's outcome.
   A crash between completion writes holds admission until the caller
   repeats completion with the same stopped generation.
4. Start again in `Run` without optical media. Firmware variables and TPM
   files remain private to the instance across stops and restarts. Destroy
   removes that state after containment is established.

The driver verifies a private copy of each medium and passes the checked
descriptors to QEMU. An independent launch fence preserves both process
identities if the runtime journal is lost or rolled back. The watchdog
applies a single deadline to the pair. A live or unverified writer holds
the instance. The stage and deletion receipts retain private state ownership
across interruption. Retry preparation or destruction through the same
owner scope. Preserve private ownership records when recovering state.

## Native rehearsal

Hosted Linux tests use a stand-in QEMU, synthetic media, and both a fixture
TPM and installed swtpm. Run the native rehearsal on an authorized x86-64
Linux KVM host using the pinned QEMU machine, matching firmware and licensed
media. Capture unattended setup and guest-boot evidence, or inspect the disk after
halt. Verify Secure Boot, TPM 2.0, variable
and TPM persistence after install and reboot, optical media removal, and
stop proof for both processes after launcher loss. Record tool versions,
firmware/media digests and evidence timestamps. The ARM64 Mac lab can
exercise Linux fixtures and the real swtpm sidecar with synthetic media.

The hosted fixtures establish argument and lifecycle behavior. A Windows
boot and installation remain unverified. Guest agent, RDP or SSH, Windows
hosts, Hyper-V, live migration and stateful mobility are outside this
package.
