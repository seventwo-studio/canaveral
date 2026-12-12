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
ownership annotation. An owned container label distinguishes a fresh isolated
namespace from an execution bound to a project attachment.

A journal never adopts a namespace labelled with another journal's UUID. A
host removed and joined again opens a fresh journal, so a namespace its
previous incarnation left behind refuses every create with `Ownership`. The
executor reads the label, with no effect, and logs the refusal as
`host_executor_namespace_foreign` with the previous journal's UUID and the
command that clears it. The host's receipt for the execution carries that
condition. Placement status shows the generic `remote_executor_refused` until
a later store format adds a named refusal to the host report. Any other
ownership refusal is `host_executor_ownership_refused`.

A re-joined host never adopts or cleans that namespace by itself. The labels
name a journal UUID and a founding execution, not a host incarnation, so the
host cannot prove from them that the old journal is fenced. A privileged
restore may still replay that journal, and an executor that was not stopped
could still write to the namespace. The operator makes that call. With the
executor stopped, run:

```sh
canaverald host-executor-clear-namespace \
  --queue /var/lib/canaveral/host-executor \
  --config /etc/canaveral/host-executor.json \
  --previous-journal <uuid from the log>
```

The command holds the executor's queue lock, so it refuses with
`host_executor_already_owned` while the executor runs. It opens the live
journal and refuses, deleting nothing, when:

| Condition | Meaning |
| --- | --- |
| `host_executor_namespace_is_live` | The UUID is the live journal's. |
| `host_executor_namespace_absent` | The organisation has no namespace. |
| `host_executor_namespace_label_mismatch` | The namespace names another journal, or none. |
| `host_executor_namespace_not_empty` | A container, task, active snapshot, lease or image another journal labelled remains. The log lists them. |

Otherwise it deletes the images that journal labelled, then the namespace,
confirms the namespace is gone and logs `host_executor_namespace_cleared`.
The next create makes a namespace of the live journal's own.

A journal removes its own namespace once it is empty, so a host removed after
a clean drain leaves nothing behind. The executor tries this only when its
queue holds no execution and no execution or recovery thread runs, so no
image preparer can be writing to the namespace, and only once the host has
stayed that way for 60 s. Any queued execution restarts the period. A
replacement dispatched after a restart or redeploy, which the lab saw arrive
5 to 12 s after the old replicas went, therefore finds its images in place
instead of pulling them again. An executor that stops with an empty queue,
such as one drained before its host is removed, tries the removal at once. The journal must also
account for no replica that is not destroyed and no pending operation. The
same checks as the operator's clear apply: only the journal's own label, and
no container, task, active snapshot, lease or other journal's image. The
journal's images go first, then the namespace, and only a confirmed removal
forgets the founding execution, so a crash in between never leaves a
namespace the journal would refuse. A refusal or engine error never fails an
execution: the executor logs `host_executor_namespace_retained` with the
reason once per changed reason and tries again after 30 s. A removal logs
`host_executor_namespace_removed`.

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

The registry client verifies image bytes before handing an OCI archive to the
adapter. The adapter imports and unpacks locally through the pinned ctr
binary. It uses containerd's content-addressed store and overlayfs
snapshotter. Containerd never contacts a registry during create. The adapter
checks free bytes and inodes before and during the bounded import and unpack.
The installation puts containerd's root on a bounded local filesystem and
the journal on a distinct filesystem. Low space refuses admission or holds the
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
fixed default-deny seccomp allowlist. Unlisted calls return `ENOSYS` so
libc can fall back to allowed interfaces. This lets musl retry positional
writes through `pwrite64`, and lets glibc use `preadv` and `pwritev` for
unflagged calls to the newer variants. Those vector calls operate on
already-open descriptors and caller buffers. `sendfile` uses the caller's
readable input and writable output descriptors directly.

The policy already admits `statx`, `faccessat2`, `epoll_pwait2`, `rseq`,
`membarrier` and `close_range`. It keeps `copy_file_range`, `splice` and
`tee` off the allowlist. Applications can use buffered I/O for file and
pipe transfers. `openat2` and `clone3` return `ENOSYS`. `openat` is
available, and ordinary process creation uses the restricted `clone` path.
File advice, locks and explicit mapped writeback (`fadvise64`, `flock` and
`msync`) stay outside this profile. It also excludes anonymous file creation
with `memfd_create`, directory changes by descriptor with `fchdir`, and
file timestamp, mode and owner changes through `utimensat`, `fchmod`,
`fchmodat`, `fchown` and `fchownat`. Thread signalling uses `tgkill`.
Timed waits can use `nanosleep` or an event poll timeout. The profile keeps
`tkill`, interval timer signals and process priority controls unavailable.

x86-64 admits legacy syscall forms
with an unfiltered equivalent in the common policy. Its argumentless
`fork` and `vfork` use fixed flags that satisfy the namespace mask on
`clone`. Existing objects with a previous exact profile can be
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
The required Linux job pulls an image from a loopback HTTPS registry using a
fixture CA, starts it in containerd, and checks its running state and cleanup.
The job also verifies shell writes to stdout and stderr, positional I/O,
file-to-socket transfer, syscall denials and kernel resource and isolation
settings. A separate comparison
shows that Go classifies the ambiguous entry as a directory and the
scanner refuses the layer before containerd receives it. This comparison
ends at the scanner and leaves containerd’s unpack behavior untested.

A shared host needs one Linux execution VM per organisation (A4). Every Mac
needs that Linux kernel, including a dedicated Mac. Shared-host isolation,
the Mac execution path and physical recovery require authorized native trials.

## Registry resolution and pull

The project's reading of the architecture is that the registry is an import
source for a project image. The daemon must enforce the project's allowed
image sources before resolving or pulling. The authenticated reconciler
supplies a locally applied project, its private staging directory with
reserved capacity, and an implementation of `RegistryCredentials`.

1. Parse the explicit DNS or IPv4 registry authority, repository, and tag or
   SHA-256 digest with `RegistryReference::parse`. Ports use HTTPS.
2. Resolve with the project's `RegistryClient`. A tag selects the root
   manifest or index once. Resolution verifies the selected native Linux
   manifest and its image configuration. Control must commit the serialized
   `ResolvedImage` with the project image revision behind `ImageRef` before
   issuing placement permits. For a multi-platform image, commit the same
   root digest across platforms and each admitted platform's manifest
   descriptor. Republishing a tag requires a new committed revision.
3. Pull the committed descriptor by digest with the same project identity.
   The node proves access by fetching the root, selected manifest, config and
   each layer under that project's authorization, even when containerd has
   the digest already. The bearer exchange requests only repository pull.
   It can be anonymous or use a project login explicitly approved for the
   source and exact token endpoint. HTTPS loads OS trust roots directly.
   `SSL_CERT_FILE` and `SSL_CERT_DIR` have no effect. Every endpoint uses
   the same IP policy, including DNS answers passed to the connector. The
   default accepts public addresses. Operators can allow exact RFC1918 or
   IPv6 ULA addresses through `RegistryClient::with_private_addresses`.
   Keep node API and cluster endpoints outside this operator allow-list.
   Redirects have a fixed limit and drop Basic authorization on every hop
   and bearer authorization on origin changes. The test-only plain HTTP
   mode accepts only IPv4 loopback.
4. Pass the `PulledImage` bundles to
   `Runtime::create_with_registry_images(project, request, spec, images, floors)`.
   Set each member's `ImageDigest` to the selected manifest digest. The caller
   checks that the project and execution mapping came from the same
   committed placement. The wrapper checks every supplied project and
   digest and invokes the ordinary create path. A missing or mismatched
   bundle returns `ImageNotPrepared` before dispatch and leaves the operation
   ID available. A successful create still needs a separate start command.

`PulledImage::process` projects the verified selected image config into
its `Entrypoint`, `Cmd` and environment. It accepts the runtime's fixed
working directory `/` and `Entrypoint` and `Cmd` items within the shared
argument bounds, and uses Linux entries verbatim. `ArgsEscaped` has no
Linux effect. A service container's declared `command` replaces
`Entrypoint` and drops `Cmd`, its `args` replace `Cmd`, and `args` alone
keep `Entrypoint`; the process is the entrypoint followed by its arguments. The host refuses a merged process that fails the
control API's argument rule (absolute executable, at most 64 items of at
most 4096 bytes each, 16384 bytes in total, no NUL) with
`host_executor_process_invalid`. The runtime sets UID and GID 65534,
mounts, ports and stop handling independently of image defaults. Image
labels and build directives have no effect on launch. A declared image
volume or active image healthcheck is refused by field. Configure
readiness on the service.

Pull enforces a deadline and per-project concurrency for transfers and
staged archives. The client reserves `staging_bytes` for the whole OCI
archive before writing it and holds the reservation until it closes the
archive. Pull caps manifest and config bodies, the layer count, each layer,
the total transfer and the expanded archive. It verifies compressed digests
and declared sizes, then checks each uncompressed layer digest against the
verified config. Accepted layers use plain tar or gzip tar. Pull refuses
foreign URLs, inline descriptors, ambiguous platforms and JSON field aliases
that containerd could interpret differently. Pull also refuses Docker’s
`application/vnd.docker.image.rootfs.diff.tar` media type because containerd
detects its compression by magic bytes, which could send a different tar to
the unpacker than the scanner validated.

Tar entries must have one unambiguous reading or the whole layer is refused.
The scanner checks the unsigned checksum, framing and format before it
interprets names and sizes. It accepts V7, USTAR and GNU headers with octal
sizes. It applies bounded local PAX path, linkpath, size, mtime, uid and gid,
and bounded GNU long names and links, to a single following entry. Sparse
records, unknown PAX keys and all xattrs are refused. Xattrs can change file
capabilities or overlay semantics. A non-directory name ending in a slash
is refused after accounting for USTAR prefixes and name overrides. Hardlinks
to a regular file proved fresh in the same layer incur the entry charge.
Other hardlinks retain the conservative lower-layer copy-up charge. The
scanner discards this proof when an unresolved path, whiteout or directory
replacement could invalidate it. An `UnpackBudget` error includes the
refused rule and a bounded, escaped entry name.

A partial pull leaves no usable archive. The next attempt fetches the same
digests into new anonymous files. The archive is flushed and synced before
the client returns its handle. Create journals its intent before importing
the archive. If import is interrupted, content already in containerd is
cache state. An uncertain create follows the ordinary observation and
cleanup protocol and can authorize start only after the prepared replica
is confirmed.

The node uses containerd for content and garbage collection in this
milestone. A shared storage image cache can reduce later transfers once
it can establish an equivalent project access proof and supply verified,
immutable bytes for local import. The daemon still needs per-project
staging reservations and admission within the engine's shared disk budget.

Known cost and open owner question: every launch pulls its images in
full, even when containerd already holds them. The client asks for a
token, fetches the index, manifest and config, downloads every layer,
scans it, writes and syncs the OCI archive, and then imports it. Lab runs
measured about 10 s per launch for `nginx` and about 2 s for `busybox`,
from authorization to pulled images, with the image already on the host.
A launch could skip the transfer for an image already held only if all
three of these hold:

- It fetches the root manifest and the config again by digest, so the
  registry still serves the image and the config is checked again.
- A durable local acceptance record exists, keyed by the manifest digest
  and the scanner and `PullLimits` version, because the scanner's verdict
  depends on those limits.
- A containerd lease holds the content from the check until create, so
  garbage collection cannot remove it in between.

Such a launch would cost roughly the registry round trips. The skip is not
built; it waits for the owner's decision.

## Replica placement

Control places a service one replica slot at a time. A host is a candidate
only when it passes every existing check: Linux, the container role,
dedicated tenancy for the service's organisation, active and neither
draining nor fenced, an enrolment key, a current mesh placement admission
to this controller, the image architecture, no conflicting capacity hold
and room in its permanent budget. The controller itself is never a
candidate.

Among the candidates, control prefers the host that already holds the
fewest replicas of the same service. Ties keep the existing order: a host
that needs no failover reserve first, then the lowest node ID. Three
replicas on three eligible hosts land on three hosts; three replicas on two
eligible hosts land two and one. Spreading only orders candidates. It never
makes an ineligible or full host placeable, and with fewer eligible hosts
than replicas the replicas share hosts. It compares replicas of one service
only, so two single-replica services, as in the trial below, still land on
the same host. The service definition has no setting for it.

A slot counts on a host while it holds a committed assignment there: from
the commit of its reservation (admitted), through its offer and run, while
it retires after a scale-down, until its release prunes the assignment,
whatever generation reserved it. The slot being placed never counts against
itself. The count reads only committed state and `Reserve` derives the
choice again when it applies, so every control node computes the same host
and a replay gives the same placement. A proposal read before another
replica committed is refused with `no_eligible_node`.

Running replicas are never moved to rebalance. A replica lost with its host
is placed again by the same rule once the committed fence releases its
assignment, so it prefers a host without a replica of the service. Scale-down
retires the highest slot first, wherever it runs. The slot number is the
replica's identity in its reservation, permit and execution records, and
the replica span only shrinks from the top, so retiring from the host that
holds the most replicas would need slots retired out of order. That is not
built.

On enrolled Linux hosts with routed project networking enabled, a project's
service name returns the eligible replica addresses on this host and on
other hosts. Traffic crosses the existing WireGuard mesh within that project.
A host using only the local adapter serves its local replicas. See
[project network deployment](workload-networks.md#routed-linux-hosts).

### Registry resolution during placement

The controller scans placement and cleanup while registry lookups run in
background tasks. Each controller keeps at most four service lookups in
flight, one per service, with an eight-second timeout for all images in
one lookup. A full pool defers new lookups to later scans. Placement of
already pinned services, scale-down and deletion continue.

A failed lookup retries after 4, 8, 16, 32, then at most 60 seconds,
rounded up to the next service scan. A committed pin or a spec edit
resets that service's backoff. The backoff is local to the controller
process. Control commits a lookup's result only if the service is still
desired at that generation.

### Placement status

A single service read (`GET` on the service, `cnv permanent ... service show`) carries
`replicaSteps`: one entry per desired replica slot with its
`remotePlacement` step. Control computes it from committed state when the
service is read and never stores it, so every control node at the same
committed index returns the same status, a replay returns it again and a
refused proposal or a retry changes nothing. Pages, watch events and write
responses carry the stored record without it.

| `state` | Meaning |
| --- | --- |
| `pending` | Not yet decided. The current generation awaits its first confirmed image-resolution outcome, a host qualifies and control has not reserved it, or the slot is not control's to place now: it still holds a reservation of an older generation, its restart policy has suppressed a replacement, or it has failover protection. |
| `placed` | The slot holds a reservation for the current generation on `nodeId`. |
| `blocked` | Committed state leaves no host for the slot; `reason` says why. |

While a slot is blocked the service also has one `placement_blocked`
condition with the lowest blocked slot's reason and the message
`Replica N`. It disappears when no slot is blocked. Reasons are public
vocabulary:

| `reason` | Cause |
| --- | --- |
| `image_source_not_allowed` | Project policy does not allow registry images. |
| `images_unresolved` | The current generation has no image pin and control has committed `registry_resolution_unconfirmed` after a failed or refused resolution. A first lookup leaves placement pending. A committed failure remains visible while control retries, until a pin commits or a new generation clears it. Project policy that disallows registry images uses `image_source_not_allowed`. |
| `volume_unavailable` | An attached volume is not ready or is held by another writer. |
| `no_eligible_host` | No host dedicated to the organisation, and no shared container host, exists. |
| `tenancy_not_dedicated` | A container host is shared, not dedicated to the organisation. |
| `platform_unsupported` | The host is not Linux. |
| `role_missing` | The host does not offer the container role. |
| `host_joining` | The host has not finished joining. |
| `host_removed` | The host is removed. |
| `host_fenced` | The host is fenced. |
| `host_draining` | The host is draining. |
| `host_not_enrolled` | The host has no enrolment key. |
| `mesh_admission_missing` | No unexpired committed mesh admission for the host's current incarnation and identity. |
| `project_network_pool_exhausted` | The installation has allocated all 256 project prefixes. |
| `project_host_slices_exhausted` | The project has allocated all 64 host slices. |
| `project_host_addresses_exhausted` | The host slice has reserved all 61 workload addresses. |
| `host_project_network_limit` | The host already holds eight project slices. |
| `project_network_cleanup_pending` | The prior host slice is awaiting confirmed removal. |
| `volume_host_mismatch` | The slot's volume lives on another host. |
| `capacity_held` | An ephemeral preemption hold reserves the host for another request. |
| `architecture_mismatch` | The host's architecture differs from the service's. |
| `insufficient_budget` | The host's permanent budget or capacity cannot hold the replica. |

The first three apply to the whole service and are checked first, in that
order. The rest come from judging each host. When hosts refuse for
different reasons, a host that could take the replica once its state,
admission or use changes counts before one that never could: a shared,
non-Linux, role-less or removed host, another architecture, or a budget
below the replica even with nothing reserved. Within the group that counts,
the status shows the reason furthest down this table, whatever the hosts'
order. A host with a closed mesh gate is therefore reported as
`mesh_admission_missing` even when another host has no budget at all,
while `insufficient_budget` from budget in use still outranks it. One host
that can take the replica makes the slot `pending`. No reason names a host.

A host dedicated to another organisation contributes nothing, whatever its
state, budget or role, so the status is the same as if it did not exist.
A shared host reports only `tenancy_not_dedicated`, and only when it
offers the container role. The other reasons come from hosts dedicated to
the service's organisation, so `insufficient_budget` can reflect use by
another project of the same organisation. Readers are the project's
owners, members and viewers and project keys with project read; other
organisations get the same answer as for a missing service.

The controller also requires that it observed the host's mesh admission
within five seconds on its own boot clock. That observation is not
committed, so the status cannot see it: a slot can show `pending` while
the controller still waits for a fresh admission.

## Enrolled Linux host supervisor

Direct execution uses an enrolled Linux node with the container role and
dedicated tenancy for the service organisation. Enable ordinary renewal on
the sole control voter with `--ordinary-renewal true` or
`CANAVERAL_CORE_ORDINARY_RENEWAL=true`. It defaults to off.
Control refuses to start renewal with `ordinary_renewal_requires_single_voter`
unless its store has one committed voter, itself, with no learners or
membership change in progress. The executor applies the same rule to its
verified control checkpoint. With a second voter, including during a joint
membership change, the supervisor refuses every launch with
`ordinary_renewal_requires_single_voter` before it contacts control. The
checkpoint does not list learners, so control alone enforces that part.
Project discovery uses a dedicated read of the serving voter's committed
snapshot. It checks the stable sole-voter roster and applied revision without
a Raft ReadIndex barrier. The generic `Store::read` contract and the legacy
service endpoint page still take ReadIndex. A multi-voter reader would need
proof of current read authority and of applied clock freshness within the
11-second consumer margin. The executor continues to require one voter.
This follows the project's restrictive reading of A4 and Fencing. A dedicated
node can also hold the VM role. Container executions always use the
container admission binding. Shared nodes need a separate organisation
runtime VM.

Run the supervisor as a separate service, outside both the daemon's lifetime
and the workload cgroup. Run both `serve` and `host-executor` as root
on the container host. The enrolment identity and queue must have the same
owner as both processes. Keep state and queue directories root-owned with
mode 0700 and their files with mode 0600. For a joined host enrolled as
another user, follow the re-enrolment procedure with a fresh root-owned
state directory and the prior node ID and incarnation.
Running `serve` as root gives the network-facing daemon full root. It
parses control replies and mesh traffic and holds the enrolment key, so a
flaw there is no longer contained by an unprivileged account. It needs root
only because the queue and the enrolment identity must have the
supervisor's owner, and the supervisor needs root for containerd, cgroups
and namespaces. A group-owned queue would remove that need: a root-owned
queue directory with mode 2770 and files with mode 0660, shared with an
unprivileged daemon through a dedicated group. That is not built. Both
processes currently require owner equality and mode 0600 on every queue and
identity file, and the change would need its own review.
Set `CANAVERAL_HOST_EXECUTOR_QUEUE` on the daemon and pass the same absolute
private directory to the supervisor. The daemon durably queues the exact
accepted dispatch. An observation reads receipts and never pulls or launches.
Run the supervisor with the daemon's enrolled state directory and its own
private configuration file.

```sh
canaverald host-executor --state-dir /var/lib/canaveral/node \
  --queue /var/lib/canaveral/host-executor \
  --config /etc/canaveral/host-executor.json
```

### Use the first control node as the container host

A dedicated control node may run tenant containers (D43). They share the host
kernel with the cluster CA key and the control database. A kernel or
container runtime escape can expose the key and every organisation's state
in that database, including organisations that have no containers on the
node. If you host more than one organisation, keep control nodes free of
tenant containers. See [the architecture decision](../architecture.md#decision-log).

1. Use the existing first Linux voter's root-owned state directory. Keep its
   API, TLS and replication settings. The committed enrolment endpoint must
   be reachable at an IP directly bound on this machine. For a new
   installation, set `--enrolment-bind` to that concrete address on the
   first boot. If the address comes from DHCP, reserve it so a lease renewal
   cannot change the committed address. The same-node check expects the TLS
   connection to use that address locally.
2. Keep the mesh worker running for this node's existing ID, or prepare and
   start it if needed. Create the private queue as root with
   `install -d -m 0700 "$QUEUE"`. Stop the existing `serve` process before
   starting it with the host settings. This briefly takes the only voter
   and its control API offline. Start `serve` with
   `--control true --host true --ordinary-renewal true`,
   its mesh configuration and `CANAVERAL_HOST_EXECUTOR_QUEUE` pointing to
   the private queue. Wait for `node-enrolment.json` in the daemon's state
   directory and use `canaverald status --local --state-dir "$STATE"
   --runtime-dir "$RUNTIME"` to confirm that the mesh gate is open. The
   daemon proves possession of the existing voter key through TLS reanchor
   and saves the member identity for the same node and incarnation.
3. The first node starts with `{"control":true,"host":["vm"]}`, shared
   tenancy and a zero permanent budget. Configure its roles as
   `{"control":true,"host":["container"]}`
   (include `"vm"` if used), set the dedicated tenancy and permanent budget,
   and prepare containerd, the image cache and the workload cgroup as in the
   runbook below. Choose a project network range unique to this host and
   compute the pinned tool digests from its installed binaries, including
   `nft`. Start the separate supervisor with the same state and
   queue. When following the joined-host examples below, use the first
   node's ID and paths for the executor setup.

The controller authenticates the placement challenge on the local TLS
connection and reads the mesh worker's live kernel gate before committing
or reusing an admission. The node still needs fresh admissions and
container leases. Restarting `serve` reuses the enrolled identity.
If control remains down, the independent supervisor and cgroup watchdog
contain the workloads by their existing deadlines.

The daemon retries transient enrolment failures and logs
`bootstrap_host_enrolment_retry`. If it logs
`bootstrap_host_enrolment_stopped` or `bootstrap_host_role_stopped`,
control continues serving and local placement stops. Correct the reported
host problem before restarting the daemon.

The host logs `control_endpoint_unreachable` when TCP cannot reach any
configured control endpoint, and `control_authentication_failed` when
a reachable endpoint rejects or fails certificate authentication.
`placement_poll_failed` and `placement_poll_recovered` mark the
start and end of placement poll failures.

| Configuration | Requirement | Condition |
| --- | --- | --- |
| `organisation` and the node's committed tenancy | Match the dedicated organisation | `host_executor_organisation_mismatch` or `host_executor_shared_container_host` |
| `containerdSocket`, `containerdVersion`, `ctr`, `shim`, `runc` | Private socket and exact installed versions and hashes | `host_executor_containerd_unavailable` or `host_executor_container_tool_unverified` |
| `cgroupParent`, `cpuMillis`, `memoryBytes`, `processLimit` | cgroup v2 delegated exclusively to this executor, with freeze and kill, outside the daemon, supervisor and engine cgroups | `host_executor_containerd_unavailable` |
| `runtimeRoot`, `networkRoot`, `registryStaging`, `imageRoot`, `imageCacheBytes`, `imageBytes` | Private local state and a separate bounded containerd cache filesystem | `host_executor_engine_unavailable` or `host_executor_network_journal_unavailable` |
| `range` with `base`, `prefix` and `project_prefix`, plus `ip`, `nft`, `nsenter`, `conntrack` | Reserved RFC1918 range and verified networking tools, in the managed network namespace | `host_executor_network_engine_unavailable` or `host_executor_network_tool_unverified` |
| `routedNetwork` | The same mode as every project network in the journal; see [switching modes](workload-networks.md) | `host_executor_network_mode_change_requires_drain` |
| Network namespaces | Kernel permission to create and bind-mount a network namespace visible to runc | `host_executor_namespace_unavailable` |
| Committed image descriptor | Verified pull from the project's anonymous HTTPS repository and supported launch defaults | `host_executor_committed_image_missing` or `host_executor_image_process_unsupported` |
| Process | The declared `command` and `args` over the image's `Entrypoint` and `Cmd` give an absolute executable within the argument bounds | `host_executor_process_invalid` |
| Organisation container namespace | Absent, or labelled with this executor's journal | `host_executor_namespace_foreign` or `host_executor_ownership_refused` |
| Control membership | Exactly one control voter in the verified checkpoint | `ordinary_renewal_requires_single_voter` |

Every tool entry has a `path` and a hexadecimal `sha256`. The current native
adapter needs root-owned trusted paths, namespace mount administration and
network administration. The worker writes a stub resolver configuration for
the project gateway on port 53. It uses no external workload egress.
Query project DNS from a workload attached to that project's bridge.
A query from the host network namespace is outside the bridge and times
out by design.
The host and control process need DNS and HTTPS access to the named registry
for image resolution and pull. `imageBytes` independently caps each image's
compressed transfer and expanded unpack budget, including archive framing
and filesystem allocation. Size it for the expanded layers. The example
uses 128 MiB to accommodate images such as the ARM64 nginx image with
57.2 MiB of regular files before unpack overhead. Its 64-process limit
leaves room for an nginx master and two auto workers on a two-vCPU host.

A dedicated host may have both VM and container roles. Container admission
still requires the dedicated tenancy and an exact committed container
permit. A VM role supplies no alternative authority for that permit.

The control service commits the container admission and an issuer obligation
before answering the first challenge. The admission binds the work and a
launch digest of the committed spec, including each container's command and
arguments, and the pinned images at that generation; the replica count is
excluded. The worker sends the digest of its own queued intent and accepts
only an admission with the same digest, and every renewal checks it against
committed state again, so a daemon or lane that substitutes a command,
argument or pin cannot obtain or keep authority. The worker checks the signed horizon
against the verified roster and the original suspend-counting send time.
The supervisor persists that authority before pulling or preparing tasks.
Linux releases an attached replica only after the cgroup watchdog is armed.
The watchdog freezes and kills the owned cgroup without a containerd RPC.
Cleanup requires physical and journal evidence. During recovery the executor
requests a cgroup freeze and kill, waits for frozen-and-empty evidence, and
reads the owned task inventory. An interrupted start with a durable
prepared record and matching inventory can be refused. A start that may
have run stays held for its slot after cleanup until control reports a
committed fence. When cleanup proves stop, destroy, detach and namespace
removal and no natural exit was recorded, the receipt becomes `absent` and
keeps any loss condition for that execution; otherwise it stays unknown.
The executor writes that receipt before it marks the cut done, and prunes
the execution only after control commits the report or a fence. Recovery
retries use a separate worker so the dispatch scan can continue serving
other slots.

An enrolled host supervises up to eight executions concurrently. Each uses
its own binding and watchdog. The container and network journals serialize
native mutations. A signed renewal first advances the watchdog, then
replaces the exact attachment's kernel deadline after checking its previous
live deadline and committed fence floor. Fencing one execution holds the
shared project network until that execution's cleanup applies the fence
locally. The worker first checks its own assignment in the local fence
floor: if it is there, the execution ends with
`host_executor_assignment_fenced`, whatever the refusal says, and the
periodic fence check also reads that local floor before it asks control.
Another execution whose extension is refused as held or stale keeps
its installed deadline and retries while that deadline has at least four
seconds left. Any other unconfirmed extension, or one without that margin,
ends the execution and is fenced. Each execution's loop observes its task
every 200 ms and rewrites the `Started` receipt from that observation, never
past the lease or the installed attachment deadline. It never waits for
control itself: the periodic fence-floor read, then the renewal, run on
threads of their own and the loop applies each result when it arrives, so
its receipt and its DNS bound stay current however long control takes.
Images are pulled and unpacked before the runtime is taken. The runtime
offers a preparer once it owns the organisation's engine namespace; create
then finds each image registered and unpacked to its committed top layer
and does not import again, and one import lock keeps a preparer and a
create from importing at once. The first replica of an organisation on a
host still unpacks inside create. While another execution holds the
runtime, no tick runs and the receipt lapses three seconds after the last
observation.
When a running execution loses its authority, the worker logs a warning and
records the condition in its local receipt: `host_executor_lease_expired`,
`host_executor_task_not_running`, `host_executor_attachment_cutoff_reached`,
`host_executor_attachment_renewal_unconfirmed`,
`host_executor_assignment_fenced` or `host_executor_boot_clock_unavailable`.
Cleanup keeps that condition. Control still observes `unknown`.
The task keeps running only while the supervisor reports it running under
an armed lease, after a tick and after a renewal reply alike. A natural exit
with exit evidence, including a status the task wait retained after the
task left inventory, is not a loss of authority, even if the lease expires
later: no condition is recorded and cleanup reports the exit only after it
proves teardown. Otherwise the worker names the lease expired
only when the supervisor confirmed that expiry for this execution, and a
task that stopped without either is `host_executor_task_not_running`. A renewal
the supervisor refuses logs `host_executor_renewal_refused`.
If the supervisor refuses to record a renewal request, the worker logs
`host_executor_renewal_recording_failed` and records that condition and the
cumulative count in `<permit>-renewal-status.json` in the private queue.
Successful request recording clears the condition and preserves the count.
The existing certified cutoff still applies while recording fails.
Finished queue files are pruned after control confirms a fence or commits a
terminal report for their exact execution. The terminal acknowledgement also
allows cleanup of a pre-launch refusal that never acquired a lease record.
The fence floor includes committed drain, service generation replacement,
and service deletion.
Malformed queue rows are flagged and skipped.
A full execution set reports `host_executor_execution_capacity`. Known
pre-launch refusals retain a condition in the local receipt and use
`executor_refused` in the control report. Control resolves the exact
unobserved run as absent and releases its permit before offering a fresh one.
The service shows the refusal as `remote_executor_refused`, or `no_executor`
when the host has no executor, naming the replica and the retired permit.
Each replica shows only its newest refusal, and none once a later permit of
that replica has reported, so a ready service lists no refusal it has moved
past.
An ambiguous launch stays unknown, and control holds the replica's start.
The condition names what control saw. `execution_launch_unconfirmed` means
the host accepted the launch but never reported a start.
`execution_supervision_lost` means the host reported a start and then
reported unknown, for example after its executor stopped and the receipt
lapsed. Both offer `observe_again` and `clear_hold` and release the same way.
A remote start hold recorded before these names existed shows the generic
`execution_start_indeterminate`, which a local start hold still uses. Control
renames it on the next change to any of the service's runs.

The host runs the declared named-port TCP probes from a disposable trusted
thread in the replica's pinned network namespace. A failed probe withdraws
readiness through the committed report path. The project resolver uses committed endpoint evidence. A local row also
requires the exact live attachment and a current running sample. A remote
row needs the corresponding host incarnation and prefix installed on the
mesh. Its stub listens at the project gateway on port 53 for UDP and TCP.
The stub runs in the host executor process. While the executor is stopped,
its workloads get no answers at all and their queries time out. Their
traffic stays allowed until the kernel attachment deadline, at most one
90 s lease after the last renewal, and answers return once the restarted
executor reports again.
The stub publishes IPv4 A records. An AAAA query for an existing ready
service returns an empty answer. While no endpoint of an existing service is
current, both return SERVFAIL, never NXDOMAIN.

### Service readiness timing

Each value below protects one thing; together they keep two promises. A
continuously healthy replica resolves continuously on its project network.
An answer never outlives the moment control would withdraw the endpoint, nor
the host's own authority.

| Interval | Value | What it protects |
| --- | --- | --- |
| Committed clock tick | every second, at most 5 s charged (`CLOCK_TICK_CAP`) | Logical time cannot jump far |
| Issuer margin | 10 s added to every control grant | A deadline survives one in-flight tick and one accumulated interval |
| Running grant | commit + 15 + 10 s | Readiness lapses without reports |
| Probe grant | commit + max(3 × interval + timeout, 15) + 10 s | A probe that stops reporting lapses |
| Consumer margin | 11 s (1 + 2 × tick cap) | A consumer stops before control's clock can reach `validUntil` |
| Host project endpoint read | one snapshot per project per 700 ms, cached at most 3 s | A committed withdrawal reaches DNS in 3 s; no call of the execution loop delays it |
| Stopped clock | 5 s after the last read that saw it advance | Answers stop when logical time stops |
| Report cadence | 2 s between scans, 250 ms between requests | Each execution reports in about 3 s alone and at most 7 s with eight |
| Poll withheld | no mesh grant: no poll, no new dispatch; executing work keeps the report cadence | A closed mesh gate never ends the readiness of work already running |
| Probe report window | interval + timeout | A probe result is not lost to phase between probes and reports |
| DNS answer TTL | 0 | No resolver extends an answer |
| Local DNS bound | 3 s after the loop's last running sample, or the probe lifetime, never past the attachment deadline | Lease loss, a failed probe pass or a dead loop stops answers in 3 s |
| Control unreachable | own running replicas from the last committed page while reads fail in transit, until the local DNS bound ends; at most 90 s after the last lease renewal | A host cut off from control keeps its own names no longer than its traffic |
| Attachment deadline | renewed every 4 s from the lease | The kernel cuts traffic without the executor |
| Executor stopped | no answers until it restarts; traffic until the attachment deadline, at most 90 s | Nothing answers for workloads the host no longer supervises |

A report carries a probe result when one is unreported and inside its window,
otherwise a running sample. Control counts an accepted probe result as a
running sample too, because the host sends one only while its running receipt
is current. A result cannot revive a lapsed observation: after a report that
control did not commit, the host sends a running sample. Checked containers
share their execution's report channel. The one with the most results control
has not seen goes first, older result first on a tie. An unreported result
holds back its container's next probe for at most one interval.

The invariant is that every report leaves at least `grant - 11 s` of serving
time, and the next report of the same kind arrives first. A running sample
leaves 14 s; a probe at least 14 s. With one checked container and a cadence
of up to 7 s, at least 7 s of serving time remains at the worst read, which
is the slack for a slow host or lost reads. Two checked containers each get a
result at most every other report, which holds with at least 5 s of slack up
to a 5 s cadence, about five executions on one host. More checked containers
or more executions need a faster report channel. Control admits 32 placement
requests per node in five seconds; the report loop uses at most 20.

A poll needs a mesh grant: an open gate, a verified direct path to the
controller and at least 10 s left. Without one the member withholds the
poll and logs `placement_poll_withheld` once, so nothing new is dispatched
and the final gate check before a start still applies. Reports need no
grant. When control answers a report or a mesh plan fetch `unavailable`, it
logs `control_store_unavailable` with the cause it reads from its store, as
the cluster contract describes. The member keeps observing the work it has seen executing and sends
its reports at the same cadence, one sweep per scan, and tries a poll again
before each sweep. Control still refuses a report from a fenced, removed or
stale-incarnation host, with a wrong enrolment key, or for a fenced
execution. The member remembers executing work only in memory, so after a
restart a poll must deliver it first. A frozen mesh worker therefore ends
remote answers but not the local readiness of running replicas.

A cut longer than the running grant lapses control's running observation,
so control refuses the first probe result after it as out of sequence
(`permanent_report_stale`). Control's sequence check is unchanged, and the
member never sends a refused report again. For work it has seen executing,
the member logs `placement_report_resync` and observes that work again at
the next scan step, with or without a mesh grant. It numbers the new report
after the progress control last acknowledged. The executor answers that
observation with a running sample, because the same acknowledged progress
seen twice means control committed nothing in between, and the running
sample re-establishes the observation. The replica therefore reports again
within about a second of the refusal, instead of when a poll next delivers
it after the mesh grant returns. A second refusal before any report is
accepted drops the work from the member's memory until a poll delivers it
with control's progress, as before.

A pending report that fails for want of a connection to control is retried
at the next scan step, 250 ms later, instead of after the 2 s pause. It
therefore reaches control within a step of the path returning. An answer
from control, such as `unavailable` or a rate limit, still waits the full
pause. Each step sends one request, which stays within the placement
allowance.

Known bound and open owner question: after a control cut longer than the
observation deadline, control resets a health-checked replica's probe
count when the replica's running observation returns. That replica's name
therefore returns only after one accepted running report and then
`success_threshold` accepted passing probe reports. A replica without a
health check returns with the running report. The option not taken would
credit a fresh passing probe that arrives together with the first
post-lapse running sample. The lead has put this question to the owner.

Lease heartbeats have a separate allowance of 36 requests per node in
five seconds. A normal round against the single voter uses two requests,
a term probe and a submission. At the four-second execution cadence,
eight executions can each start two rounds in one window. The allowance
also leaves two rounds for the ordinary supervisor mailbox. Endpoint reads,
placement reports and inventory do not spend this allowance.

When a client attachment commits, its first lookup for an already
published, continuously Ready service is eligible on the next 20 ms DNS
poll. The native fixture allows 250 ms for that first reply to cover local
packet delivery and scheduling. A service that has just turned Ready
still needs a fresh endpoint evidence read. Reads start on a 700 ms
cadence, with a 2 s bound per read. An older read can still be in flight
when readiness commits. The resolver can return SERVFAIL until it has
current evidence.

The worker shares one snapshot read across the project's executions. The
committed address plan admits at most eight project slices on a node,
including cleanup holds. Eight projects can send at most
`8 × ceil(5 / 0.7) = 64` requests per five seconds. The worker also enforces a
rolling 64-send limit during project churn. Control admits 64 endpoint reads
per node per five seconds on a budget separate from placement. The host logs
`host_executor_endpoint_reads_rate_limited` at warn when it starts receiving
rate-limit refusals. A lost read keeps the previous bound. Refused authority
and an unavailable committed clock withdraw the affected snapshot.

#### Local names while control is unreachable

Decision taken on 9 December 2026 by the lead under the owner's standing
instruction to take the recommended option. It awaits the owner's
confirmation and is not in the architecture's decision log.

While every endpoint read since the last committed page has failed in
transit (a network failure, no reachable leader, or control unavailable),
the host keeps answering from that page for its own replicas only. It
answers a replica while the supervision loop confirms its task within the
local DNS bound, 3 s after the loop last saw it, and never past the
attachment's kernel deadline, at most 90 s after the last lease renewal.
That is no longer than the replica's traffic is allowed anyway. The page
answers no other host's replica. Any reply from control ends this at
once. After a refusal, a rate limit or an unavailable clock the host
answers only from current evidence, as above. The first page control
returns governs, so a withdrawal committed during the cut applies on the
first successful read.

A read with no answer within its 2 s bound failed in transit, as on a path
that drops packets: the host records it like any other network failure
instead of letting the page lapse. Until a read sent while the page was
current is answered or recorded as failed, the page also keeps answering
the host's own replicas, for at most that bound plus one read period:
control has not answered since the page either, so the page cannot lapse
in the gap before the first failed read is recorded. A read sent after the
page lapsed holds nothing, and any answer ends the hold. A control endpoint that refuses or never
completes a connection is unreachable, not untrusted; only a connection
whose TLS handshake fails is reported against the trust bundle.

When the resolver stops answering a replica whose task still runs, the
host logs `host_executor_local_name_withdrawn` at warn, once per change of
cause: `row_absent` (control's page no longer lists it, its readiness
lapsed or control withdrew it), `read_failed`, `clock_stalled`, `slow_read`
(a slow or older read), `supervision_lapsed` (the loop's bound ended), or
`attachment_deadline`. The last marks the end of the hold through a cut:
the attachment's kernel deadline passed, so the name ends with the host's
network authority, before `host_executor_lease_expired` or
`host_executor_attachment_cutoff_reached` ends the execution. It is
logged from the first supervision tick at or after the deadline, or when
the execution's endpoints are withdrawn if that comes first. The resolver
already stops answering at the deadline itself; the line only names it.
The host logs `host_executor_local_name_restored` at info when answers
resume.

The kernel continues to enforce the installed network deadline while the
supervisor is dead. Its in-process cgroup watchdog dies with it. Restart the
supervisor independently of the daemon. Restart freezes and kills surviving
replica cgroups and checks that they are frozen and empty before it opens
containerd. The sweep uses the
executor's exclusively delegated cgroup subtree, so malformed queue files
and an unavailable engine cannot prevent it from requesting containment.
Workload processes can continue until the supervisor restarts and the
kernel confirms containment. The full host crash-cut matrix is pending.

### Run a server and client on an enrolled three-node cluster

Use node 1 as the sole Raft voter and control enrolment endpoint. It can
also report host inventory. Service placement uses a remote enrolled host.
Dedicate node 2 to the test organisation. Leave node 3 enrolled and shared
so both workloads land on node 2. Project networking and `.cnv` DNS cover
attachments on the same host. Follow the [Linux mesh setup](../../crates/canaverald/README.md#linux-mesh)
for all three nodes and confirm `directPathVerified: true` from node 2 to
node 1. For a fresh host, create its offer with `join-token create` and pass
it as a private file to `sudo canaverald join --system --state-dir "$STATE"
--offer-file "$OFFER"`. Join saves the verified control checkpoint with
the member identity. Member certificate renewal persists verified
checkpoint updates. Adding either host as a Raft learner prevents startup
with ordinary renewal enabled. Control does not refuse a membership change
while renewal is enabled, but any change, even an endpoint update or a
prepared intent that is later withdrawn, latches the renewal lane: no lease
renews again and every container lease ends within its 90 seconds. Disable
renewal and restart control before preparing any membership change.

On the operator machine, use an existing operator login. Set `API` to the
control origin and `SESSION` to the private session file. For a private
API CA, set `CANAVERAL_CORE_CA_CERT` to its PEM file.
Use a private working directory for the commands below.

~~~bash
umask 077
cnv() { canaverald --api "$API" --session-file "$SESSION" --output json "$@"; }
auth() { jq -r '"header = \"Authorization: Bearer " + .token + "\""' "$SESSION"; }
curl_ca=()
if [[ -n ${CANAVERAL_CORE_CA_CERT:-} ]]; then curl_ca=(--cacert "$CANAVERAL_CORE_CA_CERT"); fi
request() { curl --fail-with-body --silent --show-error "${curl_ca[@]}" --config <(auth) "$@"; }
id() { uuidgen | tr '[:upper:]' '[:lower:]'; }
ORG=$(id)
PROJECT=$(id)
SERVER=$(id)
CLIENT=$(id)
SERVER_IMAGE=$(id)
CLIENT_IMAGE=$(id)

cnv org create hello-lab --id "$ORG" --self-owner
cnv project --organisation "$ORG" create hello --id "$PROJECT"
cnv key --organisation "$ORG" --project "$PROJECT" create hello \
  --project-read --permanent-write > hello-key.json
base="$API/api/v1/organisations/$ORG/projects/$PROJECT"
request "$base/ephemeral-policy" |
  jq '.imageSources = ["registry"]' > registry-policy.json
request -X PUT -H 'Content-Type: application/json' \
  -H "Operation-Id: $(uuidgen)" --data-binary @registry-policy.json \
  "$base/ephemeral-policy"
~~~

The organisation policy and its installation ceiling must allow `registry`.
New organisations allow it by default. The project key can read the project
and submit permanent workloads. Use the owner session for policy changes.
An image ID in a workload refers to a project row in the control import
catalogue. The registry pull uses anonymous HTTPS and requires a public
address. Use the registry's literal API host in the reference. For Docker
Hub use `registry-1.docker.io`, for example
`registry-1.docker.io/nginxinc/nginx-unprivileged@sha256:<index-digest>`.
Control allows eight seconds to resolve the images for a service generation. The
project API key provides API access only.

Set `NODE2` to the enrolled host's node ID from `cnv node list`. Configure its
container role, tenancy and permanent budget using the existing node
revision. Permanent budgets start at zero. Inspect node 2 with
`cnv node usage "$NODE2"` and set a permanent budget that covers both
containers and fits within inventory. The example uses 1000 millicores
on a 2-vCPU node. Keep node 3 shared.

~~~bash
version=$(cnv node show "$NODE2" | jq -er .version)
printf '%s\n' '{"control":false,"host":["container"]}' > roles.json
jq -n --arg org "$ORG" '{kind:"dedicated",organisationId:$org}' > tenancy.json
jq -n '
  {cpuMillicores:0,memoryBytes:0,diskBytes:0,gpuMemoryBytes:0} as $zero |
  {permanent:($zero + {cpuMillicores:1000,memoryBytes:1073741824,diskBytes:536870912}),
   ephemeral:$zero,headroom:$zero,failoverReserve:null}' > budgets.json
cnv node update "$NODE2" --version "$version" --roles-file roles.json \
  --tenancy-file tenancy.json --budgets-file budgets.json
~~~

On node 2, start a private containerd instance as root with the approved
containerd and runc binaries. Install `ip`, `nsenter`, `nft` and `conntrack`.
Use verified root-owned binaries from the
[installer pins](../../crates/host-installer/src/pins.json). The standalone
installer's generated unit uses umask 0077. The executor currently needs an
engine that creates traversable snapshot directories, so use the private
unit below with umask 0022 and enclosing directories of mode 0700. Prepare a
dedicated cgroup v2 subtree with CPU, memory and PID controllers, and mount
a separate bounded filesystem for the image root. Choose an RFC1918 range that the node
reserves for project networks. This example uses a 512 MiB cache filesystem,
an existing root-owned `/var/lib/canaveral-host` directory with mode 0700,
and binaries under `/usr/local/bin`. Run in a root shell on the dedicated
host. Run the filesystem creation commands once on a new path.
Apply the forwarding sysctls in the namespace that runs the executor.
These settings affect its whole network namespace. The rehearsal uses a
dedicated Linux host for that namespace.

~~~bash
root=/var/lib/canaveral-host
QUEUE="$root/queue"
umask 077
install -d -m 0700 "$root"/{run,state,images,queue}
(set -o noclobber; : > "$root/cache.ext4") && truncate -s 512M "$root/cache.ext4" || exit 1
mkfs.ext4 -q "$root/cache.ext4"
mount -o loop,nodev,nosuid "$root/cache.ext4" "$root/images"
chmod 0700 "$root/images"
printf '%s\n' '+cpu +memory +pids' > /sys/fs/cgroup/cgroup.subtree_control
mkdir /sys/fs/cgroup/canaveral-executor
sysctl -qw net.ipv4.ip_forward=1 net.ipv4.conf.all.rp_filter=0 \
  net.ipv4.conf.default.rp_filter=0
if test -f /proc/sys/net/bridge/bridge-nf-call-iptables; then
  sysctl -qw net.bridge.bridge-nf-call-iptables=0
fi
cat > "$root/containerd.toml" <<EOF
version = 3
root = "$root/images"
state = "$root/state"
disabled_plugins = ["io.containerd.cri.v1.images", "io.containerd.cri.v1.runtime", "io.containerd.nri.v1.nri"]
[grpc]
  address = "$root/run/containerd.sock"
EOF
systemd-run --unit=canaveral-containerd --property=UMask=0022 \
  --setenv=PATH=/usr/local/bin:/usr/sbin:/usr/bin \
  /usr/local/bin/containerd --config "$root/containerd.toml"
socket="$root/run/containerd.sock"
ready=false
for attempt in {1..30}; do
  if test -S "$socket" && ctr --address "$socket" --timeout 1s version; then
    ready=true
    break
  fi
  sleep 1
done
if [[ $ready != true ]]; then
  journalctl -u canaveral-containerd -n 40 --no-pager
  exit 1
fi
chmod 0600 "$socket"
tool() {
  local path
  path=$(readlink -f "$(command -v "$1")") || return
  jq -n --arg path "$path" --arg sha "$(sha256sum "$path" | cut -d ' ' -f1)" \
    '{path:$path,sha256:$sha}'
}
# Set VERSION to the installed, approved containerd version without the v prefix.
jq -n --arg org "$ORG" --arg root "$root" --arg version "$VERSION" \
  --argjson ctr "$(tool ctr)" --argjson shim "$(tool containerd-shim-runc-v2)" \
  --argjson runc "$(tool runc)" --argjson ip "$(tool ip)" \
  --argjson nft "$(tool nft)" --argjson nsenter "$(tool nsenter)" \
  --argjson conntrack "$(tool conntrack)" '
  {organisation:$org,runtimeRoot:($root+"/runtime"),networkRoot:($root+"/network"),
   registryStaging:($root+"/registry-staging"),imageRoot:($root+"/images"),
   containerdSocket:($root+"/run/containerd.sock"),containerdVersion:$version,
   cgroupParent:"/sys/fs/cgroup/canaveral-executor",cpuMillis:1000,
   memoryBytes:268435456,processLimit:64,imageCacheBytes:536870912,imageBytes:134217728,
   range:{base:"10.80.0.0",prefix:24,project_prefix:28},
   ctr:$ctr,shim:$shim,runc:$runc,ip:$ip,nft:$nft,nsenter:$nsenter,conntrack:$conntrack}' \
  > "$root/executor.json"
systemd-run --unit=canaveral-host-executor --property=Restart=on-failure \
  "$(command -v canaverald)" host-executor --state-dir "$STATE" \
    --queue "$QUEUE" --config "$root/executor.json"
export CANAVERAL_HOST_EXECUTOR_QUEUE="$QUEUE"
canaverald serve --system --state-dir "$STATE" --runtime-dir "$RUNTIME" \
  --control false --host true --mesh-advertise "$MESH_ENDPOINT"
~~~

For service-managed `serve`, use `--system` to avoid dependence on `HOME`.
Keep explicit state, runtime, mesh and any custom config paths. Add the
same queue variable to the existing host service environment and restart it.
Node 3 runs the same host-only `serve` command with its own state, runtime
and mesh endpoint and no queue variable. The mesh workers run independently.
Node 1 keeps its existing API, TLS, replication, enrolment and mesh
arguments. Restart it once with `--ordinary-renewal true --registry-imports
/etc/canaveral-core/hello-imports.json` after installing the catalogue below.

The client is a stock public image with a declared command. It uses the
multi-architecture `busybox:1.37.0-musl` index,
`registry-1.docker.io/library/busybox@sha256:f6a95d611e0a8780fabdb2aec43e31275b2720dfefa3e41b16835bfc42454478`.
Its arm64 and amd64 entries hold a static musl BusyBox at `/bin/wget` with
mode 0755, and the config sets only `Cmd` `["sh"]` and `PATH`. It needs no
capability, file write or home directory, so it runs as UID 65534 on the
read-only root. The musl resolver reads the bind-mounted `/etc/resolv.conf`,
queries the project gateway over UDP, and accepts the project zone's A
answer and empty AAAA answer. `wget` exits zero only after an HTTP 2xx
response, so a stock nginx server also passes.

Publish the server image for node 2's architecture to a public TLS
registry. For a reproducible workload, compile
[host_http.c](../../crates/canaveral-container/tests/fixtures/host_http.c)
statically on the target architecture. Package it as `/hello` in a
`FROM scratch` image with the OCI entrypoint `["/hello","serve"]`. Push it
and record its immutable `repository@sha256:<digest>` reference in
`SERVER_REF`. Set `ARCH` to node 2's inventory architecture (`aarch64` or
`x86_64`). For example, on a Linux build machine of the same architecture
with Docker Buildx and push access to the public repository `REPO`:

~~~bash
mkdir -p hello-build
cc -std=c17 -O2 -static crates/canaveral-container/tests/fixtures/host_http.c \
  -o hello-build/hello
case "$ARCH" in aarch64) platform=linux/arm64 ;; x86_64) platform=linux/amd64 ;; esac
printf 'FROM scratch\nCOPY hello /hello\nENTRYPOINT ["/hello","serve"]\n' \
  > hello-build/server.Dockerfile
docker buildx build --platform "$platform" --provenance=false --sbom=false \
  --push --tag "$REPO:server-$SERVER" --metadata-file server-image.json \
  --file hello-build/server.Dockerfile hello-build
SERVER_REF="$REPO@$(jq -er '."containerimage.digest"' server-image.json)"
CLIENT_REF=registry-1.docker.io/library/busybox@sha256:f6a95d611e0a8780fabdb2aec43e31275b2720dfefa3e41b16835bfc42454478
~~~

~~~bash
jq -n --arg org "$ORG" --arg project "$PROJECT" \
  --arg server "$SERVER_IMAGE" --arg client "$CLIENT_IMAGE" \
  --arg serverRef "$SERVER_REF" --arg clientRef "$CLIENT_REF" '
  {organisationId:$org, projectId:$project} as $scope |
  [{project:$scope,imageId:$server,reference:$serverRef},
   {project:$scope,imageId:$client,reference:$clientRef}]' > hello-imports.json
~~~

Copy the file to node 1. Set `CONTROL_USER` and `CONTROL_UNIT` to the
running control daemon's user and systemd unit. Apply these settings to its
existing service so it keeps the same cluster identity and addresses.

~~~bash
sudo install -d -m 0755 /etc/canaveral-core
sudo install -o "$CONTROL_USER" -m 0600 hello-imports.json /etc/canaveral-core/hello-imports.json
sudo systemctl edit "$CONTROL_UNIT"
~~~

~~~ini
[Service]
Environment=CANAVERAL_CORE_ORDINARY_RENEWAL=true
Environment=CANAVERAL_CORE_REGISTRY_IMPORTS=/etc/canaveral-core/hello-imports.json
~~~

Run `sudo systemctl restart "$CONTROL_UNIT"`. Create the server, wait for
a committed Ready observation and then create the client.

~~~bash
jq -n --arg arch "$ARCH" --arg image "$SERVER_IMAGE" '
  {schemaVersion:1,name:"hello",workload:{kind:"service",config:{
   architecture:$arch,replicas:1,containers:[{name:"hello",image:{id:$image},
   resources:{cpuMillicores:250,memoryBytes:33554432,diskBytes:8388608,gpuMemoryBytes:0},
   ports:[{name:"http",port:8080}],healthCheck:{port:"http",intervalSeconds:5,
   timeoutSeconds:1,successThreshold:2,failureThreshold:1},
   restartPolicy:"never",volumes:[],secrets:[]}]}}}' > server.json
cnv permanent --organisation "$ORG" --project "$PROJECT" service create "$SERVER" --spec server.json
for attempt in {1..45}; do
  if cnv permanent --organisation "$ORG" --project "$PROJECT" service show "$SERVER" |
    jq -e '.observed[] | select(.state == "ready")'; then
    break
  fi
  sleep 2
done
cnv permanent --organisation "$ORG" --project "$PROJECT" service show "$SERVER" |
  jq -e '.observed[] | select(.state == "ready")' || exit 1

jq --arg image "$CLIENT_IMAGE" --arg url "http://svc-$SERVER.cnv:8080/" '
  .name = "hello-client" | .workload.config.containers[0] |=
  (.name = "fetch" | .image.id = $image | .ports = [] | .healthCheck = null |
   .command = ["/bin/wget"] | .args = ["-q", "-O-", $url])' \
  server.json > client.json
cnv permanent --organisation "$ORG" --project "$PROJECT" service create "$CLIENT" --spec client.json
~~~

The declared `command` replaces the image's empty `Entrypoint` and drops
its `Cmd`, and `args` supplies the arguments, so the client runs
`/bin/wget -q -O- http://svc-<SERVER UUID>.cnv:8080/`. It resolves the
server's project name and exits zero after an HTTP 2xx response. On node 1,
search the control service journal
for `committed remote container exit` with the client service ID and an
exit status of zero. Use `sudo journalctl -u "$CONTROL_UNIT" --since '5 minutes ago'`.
Delete the client after verification. A reported container exit includes
proof that the host cleaned up the whole replica. After retiring the old
permit, control can offer a replacement with bounded backoff for `always`
or for a nonzero exit under `on_failure`. A successful exit under
`on_failure` or any exit under `never` suppresses a replacement at that
generation. Once the old permit is cleaned up, control releases the
host's reservation for that slot, so the slot reads `pending`, its
observed replica stays `stopped` and the host's permanent budget is free.
Only a new generation places it again. The generation changes only when
the spec changes, so submitting the identical spec again does not restart
the replica.

### Container output

`cnv permanent --organisation ORG --project PROJECT service show SERVICE`
requests `?output=last_exit` on the single-service read. A plain GET omits
`replicaOutput` and skips the host relay. When the caller requests output,
each desired replica slot has its ordinal and one of the following states.

| State | Meaning |
| --- | --- |
| `running` | Output captured from the current execution |
| `exited` | Output retained after a confirmed natural exit and full replica cleanup |
| `tail_gone` | The replica has never started, its reservation was released, or its tail is otherwise unavailable |
| `host_unreachable` | Control could not get a reply from the assigned host within the read budget |
| `output_busy` | The control node reached its poll or read capacity. Retry later |

Control can retrieve exit output only while the host retains the replica's
reservation. A failed replica with `on_failure` keeps its reservation during
restart backoff. After any exit with `never` or a successful exit with
`on_failure`, cleanup releases the reservation and the read returns
`tail_gone`, even before the host discards the bytes.

For each available replica, `members` lists captured members by name with
`stdout` and `stderr`. Each stream has `text` and a `truncated` marker.
`service show` prefers the last exit tail. The `service logs SERVICE` CLI
command requests the same service with `?output=running` to prefer the
current execution and prints the output array. If no execution is running, the
host can return its retained exit tail. This is a snapshot read. Treat the
output of both commands as sensitive because it can contain tenant secrets.

Each capture holds the last 4 KiB per stream. It discards the oldest bytes
as new bytes arrive, drops incomplete leading and trailing UTF-8 fragments
and replaces invalid UTF-8. Control escapes terminal controls and invisible
formatting characters. It escapes literal backslashes to distinguish them from
control escapes. If escaping expands the text beyond 4 KiB, it drops older
characters at escape boundaries and sets `truncated`. Each replica
has up to eight members, for 64 KiB of text before JSON encoding. The 32-slot
limit bounds a single response to 2 MiB of text.

The Linux executor drains private FIFOs on a dedicated I/O worker. Capture
uses at most 64 member pairs of 4 KiB rings and an 8 KiB read buffer per stream
per pair. A host running more than 64 members can exhaust capture slots
even below the 32-replica limit. The OS bounds queued FIFO bytes. A writer can wait on a full pipe.
If capture setup fails or all capture slots are in use, the executor reports
`host_executor_output_capture_unavailable` and gives the shim writable
`/dev/null` destinations for both streams. Confirmed stop releases the rings before
destroy. If the asynchronous read fails, the worker switches to nonblocking
discard. It tracks up to 32 running replica slots per host. A 33rd untracked
slot without a retained exit tail reports `tail_gone` and the worker reports
`host_executor_output_replica_limit`. No output bytes are written to files.
The executor stages up to 32 exit snapshots pending cleanup and retains the
most recent exit per slot and reservation revision for up to 32 slots (2 MiB
of retained stream text).
On overflow, it evicts the earliest completed exit. Every 30 seconds it
checks retained slots against committed ownership, generation, replica count
and service state, then drops departed slots. Failed checks are retried.
A worker restart loses all tails.

Output may include tenant secrets (D44). The ordinary service read
authorization applies before any relay and is checked again before returning
bytes. Control requests only the slot on its committed host incarnation.
The executor answers over the existing authenticated enrolment connection.
Control caps each host frame at 512 KiB, waits at most five seconds for each
host and admits four concurrent API reads and up to four queued jobs per host.
It admits 64 concurrent output polls and eight polls per node per five-second
window. Each polling host occupies one slot during a long poll. With more
than 64 hosts on one controller, polls can be refused and reads can return
`output_busy` until a slot opens. Tails are delivered only on the
authorized single-resource API response. They are never cached, logged,
included in errors or written to control state, watches, snapshots or backups.

The host keeps polling its configured control node, with one connection every
three seconds when idle. Output travels through that control node. In an
installation with several control nodes, an API read served elsewhere reports
the host as unavailable. Cross-control routing and idle poll overhead are
part of the multi-control design.

### Exit and restart for a remote replica

Any member's natural exit ends the replica. The host fences the entire
replica, stops the still-running members and proves cleanup before reporting
the exit. Statuses caused by that containment do not count as workload
failures. A health check failure withdraws readiness without stopping members.

For a service with mixed member policies, the replica policy is the
strongest declared policy. Any `always` selects `always`. Otherwise any
`on_failure` selects `on_failure`. All members must declare `never` for the
replica to use `never`.

| Proven natural member exit codes up to the fence | Replica outcome | `always` | `on_failure` | `never` | Still-running members |
| --- | --- | --- | --- | --- | --- |
| At least one exit, all zero | Succeeded | Restart after backoff | Stay stopped | Stay stopped | Fence and stop |
| At least one nonzero exit, with or without zero exits | Failed | Restart after backoff | Restart after backoff | Stay stopped | Fence and stop |
| No proven natural exit | No exit outcome | No exit-policy decision | No exit-policy decision | No exit-policy decision | Contain if authority is lost or on supervisor restart |

Control commits the highest proven natural exit code. This preserves the
actual failure code for a single failure and is deterministic when several
members fail. For equal codes the reported member ordinal is the lowest
matching ordinal, for attribution only. The outcome and restart decision
are independent of observation order and ordinal.

On restart, the supervisor fences surviving cgroups before contacting
containerd. It accepts additional statuses only for members already empty
at that fence, and only if a boot-time sample after containment has the
same boot ID as the saved arm and is strictly earlier than its deadline.
A missing arm, an older execution file, a changed boot, an unavailable
clock or a fence at or after the deadline leaves only exit evidence
already saved under authority. A missing shim status cannot be recovered.
Control rejects new exit reports for a fenced permit. For a retired lease
whose permit still accepts cleanup, a new exit report records absence
without applying exit-based restart policy.

The following INFO lines trace a replacement from control's placement to
the running task. Like the store diagnostics in the cluster contract, they
only name what happened; none changes an outcome. Times are milliseconds
on the logging process's own clock, so compare across processes by
journal timestamp.

| Condition | Process | When | Fields |
|---|---|---|---|
| `host_executor_exit_classified` | host executor | An execution's end is reported. `exited` is a natural exit, which control counts toward the restart back-off. `absent` is a proven stop, for example containment after an executor restart, which it does not count. `refused` means nothing started. | `permit`, `result`, `reported_as_exit`, `recovering`, `natural_exit`, `refusal` |
| `control_restart_backoff_held` | control | The replica's next execution waits out the restart back-off (2^exits s plus the 10 s issuer margin). Logged once per hold. | `service`, `replica`, `generation` |
| `control_restart_backoff_released` | control | That hold ended. | `service`, `replica`, `generation`, `held_ms` |
| `control_restart_policy_held` | control | The replica's restart policy declined another execution at this generation: any exit under `never`, or a successful exit under `on_failure`. This is not a timed wait. Logged once per hold. | `service`, `replica`, `generation` |
| `control_restart_policy_released` | control | A new generation or a changed hold ended that hold. | `service`, `replica`, `generation`, `held_ms` |
| `control_replacement_reserved` | control | Control reserved a host for the replica. A slot that keeps the host's existing reservation, as after a restart back-off or a containment report, has no such line; its start offer says `reservation=kept`. | `service`, `replica`, `node`, `generation` |
| `control_replacement_offered` | control | Control offered the reserved host a permit. `purpose=cleanup` hands the old permit back for its ordered cleanup; `purpose=start` offers the new permit, with `reservation=new` when this controller reserved the host for it and `reservation=kept` otherwise. | `service`, `replica`, `node`, `generation`, `purpose`, `reservation` |
| `placement_dispatch_received` | member | A poll delivered work to start. | `service`, `replica`, `permit`, `since_received_ms` |
| `placement_start_handed_off` | member | The executor took the dispatch. Its `result` is normally `unknown`, because the worker launches after the handoff, so control shows `execution_launch_unconfirmed` until the running report. | `permit`, `result`, `since_received_ms` |
| `host_executor_launch_phase` | host executor | The worker reached a launch phase: `taken` (with `queued_ms`), then `authorized`, `images_pulled`, `images_ready`, `created`, `network_attached` and `task_started`. | `permit`, `phase`, `queued_ms` or `since_taken_ms` |
| `placement_start_confirmed` | member | Control acknowledged the first running report. | `permit`, `sequence`, `since_received_ms` |

A deliberate stop of the host executor should show `absent` with
`reported_as_exit=false` and no `control_restart_backoff_held` for that
replica. An `exited` line from that stop would mean containment was
counted as a crash.

Control's placement reconciler runs one pass every 2 s. After it hands
the old permit back for cleanup it looks at the same slot again in that
pass, at most three times, so the start offer lands in the same pass as
the cleanup offer. Reserving a host and offering its first permit still
take one pass each.
Editing a running service's command, arguments or image withdraws the old
permit's renewal. Control keeps receiving cleanup reports for that permit
and waits for the host to confirm absence before replacing its replica.
The host retains that receipt until control acknowledges it.
The replacement uses a fresh permit and the edited generation's pinned
image and launch settings.

~~~bash
version=$(cnv permanent --organisation "$ORG" --project "$PROJECT" service show "$CLIENT" | jq -er .version)
cnv permanent --organisation "$ORG" --project "$PROJECT" service delete "$CLIENT" --version "$version"
~~~

If a replica stops being ready or leaves the endpoint list, read the host
executor journal on node 2 with
`sudo journalctl -u canaveral-host-executor --since '10 minutes ago'`.
A warning names the cause: `host_executor_lease_expired`,
`host_executor_task_not_running`, `host_executor_attachment_cutoff_reached`,
`host_executor_attachment_renewal_unconfirmed`,
`host_executor_assignment_fenced`, `host_executor_boot_clock_unavailable`
or `host_executor_renewal_refused`. The same condition is in the replica's
`<permit>-receipt.json` in the private queue. A task that exits by itself
logs no warning. A renewal held by another
execution's fence is retried and logs no warning unless the deadline margin
runs out. A refusal with `ordinary_renewal_requires_single_voter` means
control has a second voter or a learner.

The native fixture uses the same enrolment, fixed-roster listener,
digest catalogue, planner, placement handlers and worker. It supplies a
fixture TLS CA and loopback registry, and injects a verified mesh response
in place of WireGuard. A three-node trial must verify the live mesh and
public registry. Its client resolves the ready server from its own
namespace every 250 ms for 45 seconds, longer than every report cadence,
endpoint grant, margin and cache above, while the member loop runs at
production pacing, and only then sends its single request. One failed
lookup or changed address fails the fixture. DNS that never answered, a
connection failure, a response failure, an answer without the address, a
changed address and a resolver that stayed silent each exit with their own
status. Task output is not collected, so a second resolver run from the
client's namespace logs every lookup with its time and response code, and
the executor logs each endpoint read, each local probe result, each
SERVFAIL and each gap in DNS polling. DNS is polled on its own thread from
the published network view, so a project attachment renewal holding the
network controller no longer opens such a gap.
A third resolver runs from the server's namespace for the client's whole life
and cleanup and logs to a file the fixture reads. Every lookup must yield
the same IPv4 address or SERVFAIL. The watcher sleeps 250 ms after each
reply. After the client's committed exit, the fixture requires observations
no more than two watcher periods apart, through at least two seconds after
the execution is pruned. SERVFAIL is expected while the server is
deliberately unready after its one GET.
The client's attach, fence and detach are member-level, so they never
silence the server; before that change, the client's cleanup fence silenced
the whole project for 0.85 to 2 s.

The executor's helper threads (endpoint reads, project DNS, fence-floor
reads, renewals and retirement reads) are plain OS threads with no ambient
Tokio context. Each request enters the shared runtime with its bound
created inside it, which a portable test checks on every hosted platform.
A panic in any of them is logged at error level with the thread's name
(`host_executor_thread_panicked`). Endpoint reads that end while their
publication stands fail the execution (`host_executor_endpoint_reads_stopped`)
rather than leave it resolving SERVFAIL. The DNS thread is restarted at most
once a second (`host_executor_dns_thread_restarted`), since it keeps no state
and every execution depends on it. Polling that starts failing warns once with
`host_executor_dns_unavailable` and once when it recovers, and a gap over
500 ms between polls warns with `host_executor_dns_poll_gap`. A panicked renewal fails the execution;
a panicked fence-floor or retirement read counts as a failed read and is
retried.

The fixture requires a committed exit code of zero from the HTTP client
after it has renewed its lease. The host opens a containerd task wait before
start and retains the returned status if the task disappears from inventory.
It saves a verified natural exit locally before deleting the task. Control
receives that exit after the host proves cleanup. If the shim or daemon
disappears before returning a status and no verified status was saved, the
host can still prove absence but cannot report an exit code.

Deleting a remote service withdraws renewal authority and adds its admitted
executions to the host's fence floor. The host can stop them on its next
successful floor read. If control is unreachable, the lease deadline still
bounds execution.

Control keeps accepting cleanup reports for the exact dispatched permit.
Started and probe reports are acknowledged without a transition, and
`unknown` keeps the run held. A proven `absent` or `exited` receipt records
that the replica stopped. A `refused` receipt can retire a launch that never
produced a runtime observation. Control accepts these terminal receipts
during deletion and retires the matching admission. The reconciler cleans
the run, releases the permit and reservation, and removes the service once
all replicas are unbound.
