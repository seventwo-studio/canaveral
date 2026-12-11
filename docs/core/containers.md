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
| Record attested exclusion | Finish a pending destroy after the engine confirms absence. If the socket is unreachable, verify the supervisor's signed stop proof for the exact pending destroy. Keep the evidence identity with the tombstone. |
| Prune cached image | Journal an explicit prune of an owned digest when no live journal entry references it. A confirmed engine reference resolves the attempt as `PruneFailed(ImageReferenced)`. |
| Seal | Retire an acknowledged prefix of operation IDs after the reconciler commits it independently. A prefix with unresolved dispatch refuses to seal. |

The reconciler allocates IDs monotonically and replays the same ID with the
same execution and payload after a lost response. Use a fresh observe ID for
current state. New exit and absence evidence has durable increasing sequence
numbers. Repeated evidence can retain its sequence. Readiness failure only
withdraws traffic (D37). Restart policy consumes whole-replica process-exit
evidence. Placement still needs confirmed exclusion before starting a
replacement under a fresh permit.

Commit a root-wide operation prefix of at least N, then call
`seal_operations_through(N)` with that committed prefix. Allocate operation
IDs above the committed prefix even after restoring the runtime. Supply
current `AuthorityFloors` at open and on every call, independently of the
runtime filesystem. A caller that has lost committed authority keeps the
workload fenced. The runtime keeps the maximum root prefix and at most one
operation watermark per current execution.

Keep exact destroyed permits in committed state until a committed minimum
generation or node incarnation for the slot excludes them. Permits at the
current generation and incarnation require exact records. Compact them by
advancing either floor after exclusion, then retain the slot's minimum for
as long as an older request or runtime checkpoint can be restored. Each floor
collection supplied to one runtime call is capped at 1,024 entries. Pass the
records relevant to the executions the runtime can access, including the
requested execution. A committed retirement that conflicts with a local
active entry returns `DestroyFloorConflict` for that execution.
At receipt capacity it reserves 64 durable refusal receipts. Exhausting that
reserve produces admission backpressure before a request receives an outcome.

Use a blocking worker for the synchronous runtime. Typed volume and secret
references are accepted as declarations and refused for execution until
attachment and delivery exist. Environment literals must contain no secrets.
Ports are declarations with no host listener or publication.

## Ownership and recovery

One exclusive owner holds the root's journal lock. Each CNVREPL4 journal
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

The controller publishes the start stamp on each container before task
effects. If a replay finds every previously owned object still on the
preceding stamp, it can re-dispatch the same operation. A start attempt can
reuse an existing replica cgroup only when it opens as a directory directly
under the delegated parent without following symlinks and reports
`populated 0`. Transient predecessor lookups keep the operation held.
A terminal start preparation failure can resolve as `Failed` after removal of all staged
tasks and restoration of the preceding stamp. Stop and destroy can supersede
a held operation using its existing stamp and its durable predecessor.
Observation issues no engine mutations. It can complete a pending stop when the right stamp and
ownership are present, every task is gone and the matching cgroups are empty
or removed. A pending destroy can finish automatically if the owned namespace
still accounts for the execution and container, snapshot, task and cgroup
absence is confirmed. Unaccounted-for effects stay held. The attestation path
refuses any visible container, snapshot, task or populated cgroup of the
execution. For an unreachable socket, the supervisor signs the bytes from
`exclusion_challenge` with its Ed25519 key only after confirming exclusion
and quiescence of outstanding calls. Its verifying key is pinned at open.
The root and socket are controlled by trusted local host processes.

## Native boundary

On dedicated Linux, the adapter uses containerd's API over a private Unix
socket with an owner-only directory and peer UID verification. The adapter
and engine must see the same host cgroup hierarchy. A separate supervisor
verifies the installed containerd. The adapter verifies its API version and
the pinned ctr, shim and runc binaries against the trusted receipt.

The pinned client fetches metadata and content by digest. The adapter checks
declared sizes and streams the selected gzip or plain tar layers through an
expanded-byte budget before unpack. The budget charges for filesystem entries
and possible overlay hardlink copy-up. It rejects sparse and extended
headers that can override raw tar sizes, including per-entry PAX `x` headers
commonly present in BuildKit layers. An installation puts containerd's entire
root on a bounded local filesystem
and the journal on a distinct filesystem. The adapter checks free bytes and inode availability before and
during bounded fetch and unpack. Low space refuses admission or holds the
in-progress effect. Cache pruning removes only owned image references with
no active journal or engine references and requests synchronous engine cleanup.
The runtime checks for journal headroom before effects. The installer must
keep unrelated writers off the journal volume. Use a containerd umask that
lets the workload UID traverse generated snapshot directories, such as 022.
Keep the enclosing host cache and socket directories private. Active replica
snapshots carry a containerd GC root label from preparation until explicit
owned removal. Restarting a create during an in-flight image prune returns a
retryable refusal and leaves the operation ID available.
If containerd confirms a reference after journal admission, prune preserves
the image and engine objects and releases the in-flight reservation. This
includes stale container records left after a supervisor-attested destroy.
Reconcile those objects before submitting another prune with a fresh ID.

The OCI root is mounted read-only. The process runs as UID and GID 65534,
regardless of the image's configured user. There is no user namespace, so
65534 is the same host UID for these workloads. Dedicated Linux direct
execution must serve one organisation. Running this adapter directly on a
shared host would share the kernel and that host identity across tenants.

The policy drops all capabilities, sets no-new-privileges and installs a
fixed default-deny seccomp allowlist. The policy omits `fchmod`, `utimensat`,
`sendfile`, `memfd_create`, `timerfd_*` and `signalfd4`. Workloads that need
those syscalls can fail. x86-64 admits legacy syscall forms
with an unfiltered equivalent in the common policy. Its argumentless
`fork` and `vfork` use fixed flags that satisfy the namespace mask on
`clone`. Existing x86-64 objects with a previous exact profile can be
observed and removed. Recreate them to start with the updated policy.
Socket operations allow UNIX, IPv4 and
IPv6. Socketpair permits UNIX. NETLINK, VSOCK, namespace changes, mounts,
device creation and kernel administration are denied. The workload uses
private PID, network, IPC, UTS, mount and cgroup namespaces. File descriptor
and core dump limits are explicit. Process limits are enforced by cgroups.
The OOM score adjustment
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
