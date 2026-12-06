# Container replica runtime

A replica is one placement. All its containers run on the same node and share a
create, start, stop and replace decision (D36). The local controller accepts
commands from a trusted reconciler. Each command names an organisation, workload,
generation, replica slot, node incarnation and execution permit. Cluster
authorization belongs to the caller.

| Operation | Local contract |
| --- | --- |
| Create | Validate all members, verify their image digests and prepare owned snapshots and container records. A successful create starts no tasks. |
| Start | Start each prepared member once. Acknowledge the replica only when all starts are confirmed. Uncertain dispatch holds the replica. |
| Stop | Signal the owned tasks, allow a bounded grace period, then kill as needed. Confirm stop after every task is gone and its cgroup is empty or removed. |
| Destroy | Remove owned records and active snapshots after confirmed stop. Keep the durable execution tombstone. |
| Observe | Report member states, or a degraded replica when members disagree. A replica exit requires evidence from every member. Readiness is an independent sample. |
| Record attested exclusion | Finish a pending destroy using a trusted supervisor or operator proof bound to the exact execution. Keep the evidence identity with the tombstone. |
| Prune cached image | Journal an explicit prune of an owned digest after all journal and engine references are gone. |
| Seal | Retire an acknowledged prefix of operation IDs. A prefix with unresolved dispatch refuses to seal. |

The reconciler allocates IDs monotonically and replays the same ID with the
same execution and payload after a lost response. Use a fresh observe ID for
current state. New exit and absence evidence has durable increasing sequence
numbers. Repeated evidence can retain its sequence. Readiness failure only
withdraws traffic (D37). Restart policy consumes whole-replica process-exit
evidence. Placement still needs confirmed exclusion before starting a
replacement under a fresh permit.

Persist the highest acknowledged sealed ID per execution and every destroyed
execution in committed state. Supply that current snapshot as AuthorityFloors
when opening the runtime and on every call. Read it independently of the
runtime filesystem. A caller that has lost committed authority keeps the
workload fenced. A destroyed floor that conflicts with a local active record
fails closed. The runtime keeps the highest floor it has received in memory.
At receipt capacity it reserves 64 durable refusal receipts. Exhausting that
reserve produces admission backpressure before a request receives an outcome.

Use a blocking worker for the synchronous runtime. Typed volume and secret
references are accepted as declarations and refused for execution until
attachment and delivery exist. Environment literals must contain no secrets.
Ports are declarations with no host listener or publication.

## Ownership and recovery

One exclusive owner holds the root's journal lock. Each CNVREPL3 journal
checkpoint carries a payload checksum. Its independent directory attribute pins
the successor digest and the journal lock identity. Publication flushes the
staged file and its directory entry, durably pins the successor, renames it and
flushes the directory again before dispatch. Recovery can publish the exact
pinned stage. It refuses an older checkpoint or a missing journal in an
initialized root. A privileged restore can replay the marker and journal
together. The committed floors prevent sealed operations and destroyed
executions from being replayed in that case. An old journal format refuses to
open. Reprovisioning requires confirmed exclusion of its workloads.

The private root is initialized for one organisation and checks that binding
on open and on requests. The organisation namespace records the journal UUID
and its founding execution. Container and active snapshot labels identify the
full execution. Tasks inherit their owned container association and OCI
ownership annotation. The network placeholder is an owned container label.

The controller publishes the operation stamp on each container before task
effects. If a replay finds every previously owned object still on the
preceding stamp, it can re-dispatch the same operation. Observations issue no
engine mutations. They can complete a pending stop when the right stamp and
ownership are present, every task is gone and the matching cgroups are empty
or removed. A pending destroy can finish automatically if the owned namespace
still accounts for the execution and container, snapshot, task and cgroup
absence is confirmed. Unaccounted-for effects stay held. An attestation requires
verified exclusion and quiescence of any outstanding engine call. The root and
socket are controlled by trusted local host processes.

## Native boundary

On dedicated Linux, the adapter uses containerd's API over a private Unix
socket with an owner-only directory and peer UID verification. The adapter
and engine must see the same host cgroup hierarchy. A separate supervisor
verifies the installed containerd. The adapter verifies its API version and
the pinned ctr, shim and runc binaries against the trusted receipt.

The pinned client fetches metadata by digest. The adapter validates the
selected manifest and checks declared layer sizes before unpack. An
installation puts containerd's entire root on a bounded local filesystem
and the journal on a distinct filesystem. The cache's device capacity bounds
unpacked data. The adapter checks free bytes and inode availability before and
during bounded fetch and unpack. Low space refuses admission or holds the
in-progress effect. Cache pruning removes only owned image references with
no active journal or engine references and requests synchronous engine cleanup.
The runtime checks for journal headroom before effects. The installer must
keep unrelated writers off the journal volume.

The OCI root is mounted read-only. The process runs as UID and GID 65534,
regardless of the image's configured user. There is no user namespace, so
65534 is the same host UID for these workloads. Dedicated Linux direct
execution must serve one organisation. Running this adapter directly on a
shared host would share the kernel and that host identity across tenants.

The policy drops all capabilities, sets no-new-privileges and installs a
fixed default-deny seccomp allowlist. Socket operations allow UNIX, IPv4 and
IPv6. Socketpair permits UNIX. NETLINK, VSOCK, namespace changes, mounts,
device creation and kernel administration are denied. The workload uses
private PID, network, IPC, UTS, mount and cgroup namespaces. File descriptors,
core dumps and per-UID process limits are explicit. The OOM score adjustment
favours killing workloads over standard-score host processes.

The runtime applies aggregate CPU, memory, swap and PID limits under a
dedicated delegated cgroup outside the daemon and engine cgroups. Each replica
has an intermediate group and every member has its own leaf limits. The
adapter compares the engine's cgroup view to the host before trusting stop
proof. The runtime has no privileged mode or host mount inputs. Network
attachment is an isolated placeholder.

Compatibility reference for the independently maintained syscall list is the
[Moby default seccomp profile](https://github.com/moby/profiles/blob/main/seccomp/default.json),
licensed under [Apache-2.0](https://github.com/moby/profiles/blob/main/LICENSE).
The required Linux job runs an ordinary image and an in-task denial probe,
and reads back resource and isolation settings from the kernel.

A shared host needs one Linux execution VM per organisation (A4). Every Mac
needs that Linux kernel, including a dedicated Mac. Shared-host isolation,
the Mac execution path and physical recovery require authorized native trials.
