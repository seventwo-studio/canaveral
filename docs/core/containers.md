# Container replica runtime

A replica is one placement. All its containers run on the same node and share a
create, start, stop and replace decision (D36). The local controller accepts
commands from a trusted reconciler. Each command names an organisation, workload,
generation, replica slot, node incarnation and execution permit. This crate
performs no cluster authorization.

| Operation | Local contract |
| --- | --- |
| Create | Validate all members, pin their images by SHA-256 digest and prepare owned snapshots and container records. A successful create starts no tasks. |
| Start | Start each prepared member once. Report success only when all starts are confirmed. If dispatch becomes uncertain, hold the replica even if individual tasks are running. |
| Stop | Signal the owned tasks, allow a bounded grace period, then kill as needed. A confirmed stop requires every task to be gone and its cgroup empty or removed. |
| Destroy | Remove only owned container records and active snapshots after confirmed stop. Keep the durable execution tombstone. Organisation namespaces and shared image caches outlive an individual replica. |
| Observe | Report each member and the whole replica as running, exited with status, absent with evidence, or unknown. Unknown or incomplete inventory can hold the replica. Readiness is an independent caller-supplied sample and issues no engine commands. |
| Seal | Retire an acknowledged prefix of operation IDs. A sealed ID can never dispatch again. |

Replay the same ID with the same execution and payload after a lost response.
The durable reply records what that operation established. Use a fresh observe
ID for current state. Exit and absence evidence have durable increasing sequence
numbers when new evidence is recorded. Repeated evidence can retain its
sequence. Readiness failure only withdraws traffic (D37). Restart policy consumes
process-exit evidence, and placement still needs confirmed exclusion before
starting a replacement. A partly running replica is never ready to publish.

The reconciler must keep IDs increasing within the private root and seal only
after acknowledgements are reconciled. It must keep the original execution fenced
while its state is held. A local start is single-use, so a replacement requires a
fresh permit and a confirmed exclusion of the old execution. Typed volume and
secret references are accepted as declarations and refused for execution until
attachment and delivery exist. Environment literals must contain no secrets.
Ports are declarations with no host listener or publication. Call the
synchronous runtime from a blocking worker. The journal bounds replica
history and receipts. Sealing frees receipts and retains execution tombstones.
An observation reports a bounded sample of unfamiliar names.

## Ownership and recovery

One exclusive owner holds the root's journal lock. The private root is dedicated
to this adapter. Each `CNVREPL2` journal checkpoint carries a payload checksum.
Its independent directory attribute pins the next checkpoint digest and the
journal lock identity. Publication flushes the staged file and its directory
entry, durably pins the successor, renames it and flushes the directory again
before dispatch. Recovery can publish the exact pinned stage. It refuses an
older checkpoint and a missing journal in an initialized root. A complete
rollback of both the journal filesystem and the matching engine state is
outside this local check. The reconciler must retain committed placement and
exclusion evidence independently.

The organisation namespace records the journal UUID and its founding execution.
Exclusive replica containers and active snapshots carry their full execution
identity and journal UUID. Tasks inherit their owned container association and
OCI ownership annotation. The network placeholder is an owned container label.
Before task effects, every member's container also records the current
operation stamp. On restart a pending intent is held until matching object
stamps and complete inventory establish its outcome. An unlabelled,
substituted or unaccounted-for object supplies no mutation authority. The
adapter reports unfamiliar inventory without adopting it. A timed-out destroy
whose reply is lost can stay held for operator reconciliation because absence
alone cannot recover that receipt. The root and socket must be controlled by
trusted host processes. This design does not arbitrate a concurrent root
operator changing the same engine objects or restoring the whole installation.

## Native boundary

On dedicated Linux, the adapter uses containerd's API over a private Unix socket
with an owner-only directory and peer UID verification. Stop proof requires
that the adapter and engine see the same host cgroup hierarchy. A separate supervisor
owns and verifies the installed containerd. The adapter checks the API version
and verifies the pinned `ctr`, shim and runc binaries against the trusted receipt.
The pinned client pulls and unpacks by digest, and the adapter checks the
registered target digest before preparing a writable snapshot binding. The OCI
root is mounted read-only. The runc policy runs a non-root identity with empty
capability sets, no-new-privileges, a fixed default-deny seccomp allowlist,
separate PID, network, IPC, UTS, mount and cgroup namespaces, and CPU, memory
and PID limits through cgroup v2. The runtime has no privileged mode or host
mount inputs. Network attachment is an isolated placeholder.

A shared host needs one Linux execution VM per organisation (A4). Every Mac
needs that Linux kernel, including a dedicated Mac. This package supplies
neither VM provisioning nor the project network. The required Ubuntu job
exercises the direct Linux adapter with pinned containerd, runc and a real OCI
image. Portable tests on Ubuntu and macOS exercise the same lifecycle controller
with an engine fixture. Shared-host isolation, the Mac execution path and
physical recovery still require authorized native trials.
