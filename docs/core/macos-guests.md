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

Compatibility inspection and installation use a private hash-verified copy.
Compatibility inspection allows up to 60 seconds for the framework metadata
callback once the copy is ready. The helper checks the staged directory and
file identities and the file size before handing its URL to Virtualization.
Every parent is checked for ownership and replacement permissions.
`VZMacOSInstaller` takes a file URL. A process with the helper's UID or root
access can still replace the pathname after the last check, which runs
immediately before installer construction, and before the framework's last
open of the URL.

After an install request is acknowledged, query
`AppleDriver::observe_macos_install` with its generation and supervisor
token. The outcomes are `Installing`, `Installed`, `InstallFailed` with
a reason, and `InstallCancelled`. The in-progress receipt needs matching
live helper evidence. A failed terminal receipt write holds the slot and
returns `mac_os_install_outcome_unavailable` until the outcome can be read.
Boot only after `Installed`. After a deadline, stop request, or launcher
loss, the helper requests cancellation and waits for the completion callback.
Cancellation wins over a later success callback. An interrupted install
keeps its slot until there is positive stop evidence, even if the independent
watchdog exits the helper. A new generation rebuilds incomplete media
after stop has been proven.

Use one host service account across workload pools. Run
`--macos-init-empty-slots` as that account before first use or during
journal repair. On standard input supply `{"roots":[...]}` with the absolute
Apple driver state roots for all pools on that account. The helper remembers
new roots when it reserves slots. Provisioning checks those roots, the
independent ownership inventory, and account processes. It reports paths
with unconfirmed writers and PIDs it cannot clear. Only a fresh account with
no earlier pools can start with an empty root list.

The private `.canaveral-macos-slots.ownership` directory holds the host-wide
lock and ownership inventory. Its sequence and reservation snapshot are
persisted before the matching `.canaveral-macos-slots/slots.json`. A crash
between writes blocks admission while cleanup can still use the ownership
inventory. Keep that inventory during repair. Account for every writer
and move an unreadable or rolled-back journal aside before provisioning.
Stop all legacy helpers before migrating and use the new helper for every
pool. Rollbacks to helpers that predate the ownership inventory bypass these
checks. The service account and its private state are trusted.

The kernel host UUID and boot session UUID are recorded in the daemon's
generation-bound protected owner record before it launches the helper.
The helper verifies the run and fresh kernel values against that record
before reserving a slot or starting the framework. Its ownership inventory
records the same values. Recovery compares saved values with
fresh kernel values for the same host. The helper's attach file is mutable
and provides no macOS reboot proof. A force-stop can recover an abandoned
reservation if it acquires the old helper's exclusive lease and the
ownership inventory proves that generation never entered the framework's
install or start path.

An operator who has independently proved a writer quiescent can run the
signed helper as the service account from the exact instance directory
with `--macos-attest-stopped`. Pass `{"run": ..., "reason": "..."}` on
standard input with the original private run reference and the evidence
for the determination. A live lease or a mismatched ownership record
blocks the operation. Reconciliation can finish from a durable attestation
after an interruption. Keep attestations with instance state and omit
run references from logs.
