# macOS install and slot recovery

Supply a read-only local IPSW and its digest. Both compatibility inspection
and installation use a private hash-verified copy. Compatibility inspection
allows up to 60 seconds for the framework metadata callback once the copy is
ready. After an install request is acknowledged, query
`AppleDriver::observe_macos_install` with its generation and supervisor
token. The durable outcomes are `Installing`, `Installed`,
`InstallFailed` with a reason, and `InstallCancelled`. Boot only after
`Installed`. Acknowledged cancellation wins over a later success callback.
A new generation rebuilds incomplete media after stop has been proven.

Use one host service account across workload pools. Its private slot journal
requires explicit provisioning. After independently accounting for all local
guests and disk writers, run the signed helper as that account with
`--macos-init-empty-slots` to provision an empty pool. This command can
complete interrupted provisioning with a lock file alone. It refuses to
overwrite an existing journal. A lost, damaged or older-format journal
requires operator reconciliation before provisioning an empty replacement.
Never initialize an empty journal while a local guest or writer may survive.

The helper records Darwin's host UUID from `gethostuuid` and kernel boot
session UUID from `kern.bootsessionuuid` with each reservation. Recovery uses
fresh local OS values and requires the recorded host to match before accepting
a changed boot session. Missing or invalid identities prove nothing. A
generation-matched stop proof is synced before the journal frees its slot.
A force-stop can recover an abandoned reservation if it acquires the old
helper's exclusive lease and the journal proves that generation never
entered the framework's install or start path.

After a deadline, stop request, or launcher loss, the helper requests
installer cancellation and waits for its completion callback. The independent
watchdog bounds helper exit. A missing callback leaves the VM and disk
writer uncertain and charged against the journal. Recover with matching
generation stop proof, a verified reboot on the same host, or a recorded
operator attestation. Disappearance of a file or process and an unanswered
control channel never release a slot.

Only after independently proving the writer is quiescent, the operator can
run the signed helper with `--macos-attest-stopped` from the exact instance
directory under the service account. Pass the JSON object `{"run": ..., "reason": "..."}`
on standard input, with the original private run reference and the evidence
for the determination. An active helper lease or a mismatched journal record
blocks the operation. Keep the resulting attestation private with the
instance state until reconciliation. Do not copy run references into logs.
