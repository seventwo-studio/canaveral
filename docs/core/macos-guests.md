# macOS install and slot recovery

Supply a read-only local IPSW and its SHA-256 digest. The optional
`boot.MacOsRestore.restore.staging_policy` accepts `clone-only` and
`copy-fallback`. The latter is the default for existing specs. For a disk
budget that cannot hold a second image, probe the signed ARM64 helper with
`--restore-staging-policy clone-only` and set `staging_policy` to
`"clone-only"` in the spec. The probe checks helper support. The clone itself
requires the source and each staging destination to support APFS cloning.
Preflight stages in the account's temporary directory and configuration stages
in the instance directory. A clone refusal yields `mac_os_restore_clone_unavailable`
and removes the failed stage in either path.
At preflight start the helper removes abandoned, account-owned stages older
than five minutes. It skips active stages and symlinks. A preflight timeout
at 300 seconds or a framework metadata timeout returns
`mac_os_restore_timed_out`. The same code reports a 120-second configure
RPC timeout, with the configuration outcome unknown until reconciled.

Compatibility inspection and installation use a private hash-verified copy.
Compatibility inspection allows up to 60 seconds for the framework metadata
callback once the copy is ready. The helper checks the staged directory and
file identities and the file size before handing its URL to Virtualization.
Every parent is checked for ownership and replacement permissions.
`VZMacOSInstaller` takes a file URL. A process with the helper's UID or root
access can still replace the pathname after the last check, which runs
immediately before installer construction, and before the framework's last
open of the URL. Keep staging on the private, owner-only filesystem tree
and dedicate the service account to Canaveral. Exclude other same-UID
and privileged writers throughout installation. After the first boot,
the operator re-reads the installed build from inside the guest, for
example with `sw_vers -buildVersion`, and compares it with the intended
restore build before accepting the installation.

After an install request is acknowledged, query
`AppleDriver::observe_macos_install` with its generation and supervisor
token. The outcomes are `Installing`, `Installed`, `InstallFailed` with
a reason, and `InstallCancelled`. The in-progress receipt needs matching
live helper evidence. A failed terminal receipt write holds the slot and
returns `mac_os_install_outcome_unavailable` until recovery can flush
both the receipt file and its containing directory.
Boot only after `Installed`. After a successful installer callback, the
helper allows two seconds for Virtualization to report a stopped VM. Delegate
and state notifications wake the wait. The helper confirms the current
framework state before publishing the installed receipt. If the wait expires,
the install outcome stays unknown and the helper uses the ordinary fenced stop
path. An unconfirmed stop reply can arrive before that path publishes its
generation-matched proof. The driver checks for the proof within its existing
three-second stop budget.

After a deadline, stop request, or launcher loss during installation, the
helper cancels the installer and waits for its callback before attempting a
framework stop. Cancellation wins over a later success callback. A slot stays
charged until positive stop evidence, including if the watchdog exits the
helper. A stopped VM can still have an unknown installation outcome. The
generation-bound `Installed` receipt is the evidence for reusing an installed
disk. If an attempt has a receipt but lacks that evidence, the driver holds
the media for operator inspection. Preserve the disk, inspect any installed
build independently, and explicitly provision a new instance if reinstalling.

Use one host service account across workload pools. Run
`--macos-init-empty-slots` as that account before first use or during
journal repair. On standard input supply `{"roots":[...]}` with the absolute
Apple driver state roots for all pools on that account. The helper remembers
new roots when it reserves slots. Provisioning checks those roots, the
independent ownership inventory, and account processes. It reports paths
with unconfirmed writers and PIDs it cannot clear. Only a fresh account with
no earlier pools can start with an empty root list.

The private `.canaveral-macos-slots.ownership` directory holds the host-wide
lock and ownership inventory. A helper waits up to two seconds for the lock
before reporting `mac_os_slot_journal_unavailable`, which the caller can
retry. The sequence advances in a service-account-owned Darwin POSIX
shared memory object before any on-disk update. The versioned object holds
the boot UUID and the journal UUID alongside the sequence. It survives
daemon and helper exits and has no filesystem pathname. Admission requires
the object's identity and sequence to match the inventory. Restoring both
files or interrupting publication can leave admission held.

An empty kernel object can also result from removal during the same boot.
Automatic recovery from it requires a different boot UUID on the same host
and an empty live census of this account's VM helpers and virtualization
services. A live or unidentifiable writer, an unavailable census, or an
identity mismatch returns `mac_os_slot_journal_unavailable` and holds
admission. The existing per-generation stop proofs still apply.

Darwin's shared-memory namespace is global. Another local account can
create the predictable `/cnv-mac-slots-<euid>` name before the service
account does. Ownership and permission checks hold admission with
`mac_os_slot_journal_unavailable` if the name is occupied by a foreign
object. Check for competing local accounts if the error persists after
journal repair. A host reboot clears the object. Preserve the journal
and ownership inventory and run the provisioning checks again before
admitting guests.

For repair, retain the ownership inventory, independently account for
every writer, and move the unreadable or rolled-back journal aside before
provisioning. Use generation-matched stop receipts or operator attestations
before clearing uncertain writers. Before upgrading from a helper with
an unversioned watermark, stop all legacy helpers and guests, move the
old journal aside, and provision again. Use the same helper for every pool.
The service account needs access to POSIX shared memory and must be
dedicated to Canaveral. This mechanism assumes the account's processes
remain visible to the census and the watermark's contents are trusted.
A same-user or root process that can forge the watermark or hide or kill
helper processes is outside that protection.

The kernel host UUID and boot session UUID are recorded in the daemon's
generation-bound protected owner record before it launches the helper.
The helper verifies the run and fresh kernel values against that record
before reserving a slot or starting the framework. Its ownership inventory
records the same values. A reboot proves a generation stopped only when
the daemon's owner record agrees with the authenticated inventory and the
current kernel reports a different boot on the same host. The helper's attach file is mutable
and provides no macOS reboot proof. A force-stop can recover an abandoned
reservation if it acquires the old helper's exclusive lease and the
ownership inventory proves that generation never entered the framework's
install or start path. The current helper writes a per-generation stop
receipt bound to its recorded PID. Slot recovery after a verified reboot or
under an exclusive lease writes a separate receipt naming the full run.

An operator who has independently proved a writer quiescent can run the
signed helper as the service account from the exact instance directory
with `--macos-attest-stopped`. Pass `{"run": ..., "reason": "..."}` on
standard input with the original private run reference and the evidence
for the determination. A live lease or a mismatched ownership record
blocks the operation. Reconciliation can finish from a durable attestation
after an interruption. Keep attestations with instance state and omit
run references from logs.
