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
| Prune cached image | Journal an explicit prune of an owned digest after all journal and engine references are gone. |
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

The controller publishes the start stamp on each container before task
effects. If a replay finds every previously owned object still on the
preceding stamp, it can re-dispatch the same operation. A terminal start
preparation failure can resolve as `Failed` after removal of all staged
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

The OCI root is mounted read-only. The process runs as UID and GID 65534,
regardless of the image's configured user. There is no user namespace, so
65534 is the same host UID for these workloads. Dedicated Linux direct
execution must serve one organisation. Running this adapter directly on a
shared host would share the kernel and that host identity across tenants.

The policy drops all capabilities, sets no-new-privileges and installs a
fixed default-deny seccomp allowlist. x86-64 admits legacy syscall forms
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
The required Linux job pulls an image from a loopback HTTPS registry using a
fixture CA, starts it in containerd, and checks its running state and cleanup.
The job also runs the ordinary image and in-task denial probe and reads back
resource and isolation settings from the kernel. A separate comparison
shows that Go classifies the ambiguous entry as a directory and the
scanner refuses the layer before containerd receives it. This comparison
ends at the scanner and leaves containerd’s unpack behavior untested.

A shared host needs one Linux execution VM per organisation (A4). Every Mac
needs that Linux kernel, including a dedicated Mac. Shared-host isolation,
the Mac execution path and physical recovery require authorized native trials.

## Registry resolution and pull

The lead's reading of the architecture is that the registry is an import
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

For service declarations that rely on image defaults, `PulledImage::process`
projects the verified selected image config into an argument vector and
environment. It appends `Cmd` to `Entrypoint`, requires an absolute
executable and accepts the runtime's fixed working directory `/`. Missing
or unsupported launch defaults leave the projection unavailable. The
runtime sets the user, mounts and other sandbox settings independently.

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

## Enrolled Linux host supervisor

Direct execution uses an enrolled Linux node with the container role and
dedicated tenancy for the service organisation. The control node needs a
replicated single-voter store and ordinary renewal enabled. The executor
requires exactly one control voter today. With a second voter, including
during a joint membership change, the supervisor refuses every launch with
`host_executor_requires_single_control_voter` before it contacts control,
and control answers `unavailable` to a first-placement challenge. This
follows the lead's restrictive reading of A4 and Fencing. A dedicated node
can also hold the VM role. Container executions always use the container
admission binding. Shared nodes need a separate organisation runtime VM.

Run the supervisor as a separate service, outside both the daemon's lifetime
and the workload cgroup. Set `CANAVERAL_HOST_EXECUTOR_QUEUE` on the enrolled
daemon and the supervisor to the same absolute private directory. The daemon
durably queues the exact accepted dispatch. An observation reads receipts and
never pulls or launches. Run the supervisor with the same enrolled state
directory and its own private configuration file.

```sh
canaverald host-executor --state-dir /var/lib/canaveral/node \
  --queue /var/lib/canaveral/host-executor \
  --config /etc/canaveral/host-executor.json
```

| Configuration | Requirement | Condition |
| --- | --- | --- |
| `organisation` and the node's committed tenancy | Match the dedicated organisation | `host_executor_organisation_mismatch` or `host_executor_shared_container_host` |
| `containerdSocket`, `containerdVersion`, `ctr`, `shim`, `runc` | Private socket and exact installed versions and hashes | `host_executor_containerd_unavailable` or `host_executor_container_tool_unverified` |
| `cgroupParent`, `cpuMillis`, `memoryBytes`, `processLimit` | cgroup v2 delegated exclusively to this executor, with freeze and kill, outside the daemon, supervisor and engine cgroups | `host_executor_containerd_unavailable` |
| `runtimeRoot`, `networkRoot`, `registryStaging`, `imageRoot`, `imageCacheBytes`, `imageBytes` | Private local state and a separate bounded containerd cache filesystem | `host_executor_engine_unavailable` or `host_executor_network_journal_unavailable` |
| `range` with `base`, `prefix` and `project_prefix`, plus `ip`, `nft`, `nsenter`, `conntrack` | Reserved RFC1918 range and verified networking tools, in the managed network namespace | `host_executor_network_engine_unavailable` or `host_executor_network_tool_unverified` |
| Network namespaces | Kernel permission to create and bind-mount a network namespace visible to runc | `host_executor_namespace_unavailable` |
| Committed image descriptor | Verified pull from the project's anonymous HTTPS repository and supported launch defaults | `host_executor_committed_image_missing` or `host_executor_image_process_unsupported` |
| Control membership | Exactly one control voter in the verified checkpoint | `host_executor_requires_single_control_voter` |

Every tool entry has a `path` and a hexadecimal `sha256`. The current native
adapter needs root-owned trusted paths, namespace mount administration and
network administration. The worker writes a stub resolver configuration for
the project gateway on port 53. It uses no external workload egress.

A dedicated host may have both VM and container roles. Container admission
still requires the dedicated tenancy and an exact committed container
permit. A VM role supplies no alternative authority for that permit.

The control service commits the container admission and an issuer obligation
before answering the first challenge. The worker checks the signed horizon
against the verified roster and the original suspend-counting send time.
The supervisor persists that authority before pulling or preparing tasks.
Linux releases an attached replica only after the cgroup watchdog is armed.
The watchdog freezes and kills the owned cgroup without a containerd RPC.
Cleanup requires physical and journal evidence. When an interrupted start
can be proven unreleased from its prepared inventory and cgroup state, the
executor reports a refusal. A start that may have run stays held for its
slot after cleanup until control reports a committed fence.

An enrolled host supervises up to eight executions concurrently. Each uses
its own binding and watchdog. The container and network journals serialize
native mutations. A signed renewal first advances the watchdog, then
replaces the exact attachment's kernel deadline after checking its previous
live deadline and committed fence floor. Fencing one execution holds the
shared project network until that execution's cleanup applies the fence
locally. Another execution whose extension is refused as held or stale keeps
its installed deadline and retries while that deadline has at least four
seconds left. Any other unconfirmed extension, or one without that margin,
ends the execution and is fenced. The worker rewrites the `Started` receipt
before each control call so it stays current for the call's bound, never past
the lease or the installed attachment deadline.
When a running execution loses its authority, the worker logs a warning and
records the condition in its local receipt: `host_executor_lease_expired`,
`host_executor_attachment_cutoff_reached`,
`host_executor_attachment_renewal_unconfirmed`,
`host_executor_assignment_fenced` or `host_executor_boot_clock_unavailable`.
Cleanup keeps that condition. Control still observes `unknown`. A renewal
the supervisor refuses logs `host_executor_renewal_refused`.
If the supervisor refuses to record a renewal request, the worker logs
`host_executor_renewal_recording_failed` and records that condition and the
cumulative count in `<permit>-renewal-status.json` in the private queue.
Successful request recording clears the condition and preserves the count.
The existing certified cutoff still applies while recording fails.
Finished queue files are pruned after control confirms a fence for their
exact execution. Malformed queue rows are flagged and skipped.
A full execution set reports `host_executor_execution_capacity`. Known
pre-launch refusals retain a condition in the local receipt and use
`executor_refused` in the control report. Control resolves the exact
unobserved run as absent and releases its permit before offering a fresh one.
An ambiguous launch stays unknown.

The host runs the declared named-port TCP probes from a disposable trusted
thread in the replica's pinned network namespace. A failed probe withdraws
readiness through the committed report path. The project resolver publishes
addresses only while both the exact attachment and committed endpoint
evidence are current. Its stub listens at the project gateway on UDP port 53.

The kernel continues to enforce the installed network deadline while the
supervisor is dead. Its in-process cgroup watchdog dies with it. Restart the
supervisor independently of the daemon. Restart freezes and kills surviving
replica cgroups and checks that they are frozen and empty before it opens
containerd. The sweep uses the
executor's exclusively delegated cgroup subtree, so malformed queue files
and an unavailable engine cannot prevent it from requesting containment.
Workload processes can continue until the supervisor restarts and the
kernel confirms containment. The full host crash-cut matrix is pending.
