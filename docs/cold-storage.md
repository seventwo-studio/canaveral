# Cold storage for stopped machines

Accepted 2026-11-30. Cold storage parks a stopped, persistent machine in an
operator-controlled store. The machine stays in inventory with its owner, name,
template pin, logical disk reservation size and compressed archive size. After
proven local removal, it uses neither the host's working disk for VM storage nor
the corresponding disk reservation. An authorized caller can restore it to the
same host or delete it while parked. Cold storage keeps an authoritative copy for
later use. It provides no backup, replication or recovery from store loss.

Version 1 applies to persistent Linux VMs using the Apple provider, including
account-owned and unowned administrative machines. It excludes leases and
lease members, warm devices, unresolved deletion or power-off, and machines with
an open capture, display or terminal session. Capture, access and launch gates
exclude new work before the host starts a park.

One native trial has run: park, restore, park abort and parked delete of one
Apple Linux desktop against a directory store. See the
[trial record](../coordination/native-acceptance/cold-storage-apple-linux.md).
No S3 server has been used, and no crash recovery, restore abort or abandon
has run on real hardware. Those have fixture coverage only.

## Host configuration and capability

Set the optional `coldStorage` field in the private
[host configuration](running.md#native-controller-and-hosts). Configure one
store per host. The service account owns its configuration, journals and
credentials. The controller handles only the store ID, protocol and operation
metadata. It receives neither credentials nor archive bytes.

```json
{
  "coldStorage": {
    "kind": "directory",
    "storeId": "37d60df9-3019-42e5-84ec-6ba772f5588e",
    "root": "/Volumes/ColdStorage/canaveral"
  }
}
```

```json
{
  "coldStorage": {
    "kind": "s3",
    "storeId": "37d60df9-3019-42e5-84ec-6ba772f5588e",
    "endpoint": "https://objects.example.net",
    "region": "us-east-1",
    "bucket": "canaveral-cold",
    "prefix": "cold",
    "pathStyle": true,
    "credentialsFile": "/etc/canaveral/cold-storage.json",
    "caFile": "/etc/canaveral/object-store-ca.pem"
  }
}
```

Generate a fresh UUID for each store namespace. Setup explicitly creates
`.canaveral-cold-store.json` in the mounted directory root or at the S3 prefix
with the JSON body `{"version":1,"storeId":"<configured UUID>"}`. Operations
never create or repair this marker. Pin a directory store root by device and
inode. Before each operation and before reporting a durable effect or absence,
`lstat` every key component from the root and reject symlinks or changed root
identity. Open the final component without following symlinks. Reject
non-regular objects and objects with multiple links, and verify the marker
at both checks. Node 24 has no `openat`. The service account has exclusive
access to the store, and the remaining check-to-use race is accepted. An unmount,
replacement, marker mismatch or missing marker fails closed. Setup and runtime
must refuse a directory on the working-disk filesystem. Setup and preflight
refuse a filesystem without hard links. A mount must support
durable file and directory synchronization, atomic publication and trustworthy
absence checks. The store is private to the service account. Rotate credentials
in place and retain the same namespace and marker. Drain all pins and journals
before changing the namespace or store ID.

The S3 endpoint is an HTTPS origin. With path-style addressing, use the bucket
as the first path segment. Otherwise use it as a subdomain of the endpoint.
Verify TLS and the actual destination hostname, including with an optional CA
bundle. Never follow redirects with credentials or retry over plaintext. The
credential file is a single-link regular file owned by the service account with
mode `0600`, opened without following symlinks. Its JSON fields are
`accessKeyId`, `secretAccessKey` and optional `sessionToken`. Limit credentials
to the configured bucket and prefix and the operations below. Use an in-house
SigV4 client, without an S3 SDK.

S3 requires read-after-write and read-after-delete consistency for GET, HEAD
and prefix listing, a dedicated writable namespace and an unversioned bucket
with no retained object versions, retention locks or replication within the
deletion contract. Lifecycle expiry and archive-tier rules on the bucket are
unsupported. Restrict members of the namespace to ordinary retrievable objects.
The operator verifies these bucket settings before setup. A round-trip probe
alone does not establish them.
Canaveral computes SHA-256 itself for each object and treats ETags as opaque.
Provider checksum headers are optional. The client uses PUT, GET, HEAD, DELETE
and ListObjectsV2. Every object fits one PUT. Version 1 has no multipart upload.
SigV4 signs the actual payload SHA-256, including for PUT. Never use
`UNSIGNED-PAYLOAD`. The client signs for the configured region and supports
path-style addressing against custom HTTPS endpoints. No S3 server has been
qualified.

Version 1 uses `encryption: "none"`. Use a store the operator runs and
trusts. Anyone who can read the store can read guest secrets, including the VM's
SSH host private key and guest token. Server-side encryption alone does not
change who can read the archives. Client-side encryption with a separately
saved recovery key is required before supporting any third-party or off-site
store.

Run preflight on startup and on a 30-second cadence while configured. Coalesce
triggers so probes start at most once per 30 seconds. A configuration or
credential change invalidates readiness immediately and queues a fresh probe.
Preflight writes a unique probe under
`canaveral-cold/v1/probes/<hostId>/<probe UUID>`, reopens and verifies its bytes
with SHA-256, deletes it and confirms absence in the same store. Record the probe
key before writing and clean it up under that verified store identity. A pass
is current for 60 seconds from completion. Invalidate it on identity or
availability failure. Advertise ready only with a current pass and provider
support. The controller checks that capability on a live, enabled host. The
API offers park only for eligible machines. A future dashboard can use the
same eligibility flag.

## States and fences

The controller keeps an authoritative cold-storage ledger alongside the machine
row. Cold lifecycle states are independent of observed runtime state. Ordinary
host observations cannot advance or roll back a cold lifecycle phase.

| Inventory state | Current phase | Durable transition |
| --- | --- | --- |
| `stopped` | None | A confirmed stopped machine can enter `parking` when admission commits. |
| `parking` | `park-upload` | A verified archive pin commits and the machine becomes `parked` with local removal pending. An owner or administrator can request `park-abort`. |
| `parked`, removal pending | `park-remove` | An owner or administrator can request `park-abort` until the controller accepts the removal receipt. A matching removal receipt releases live disk and completes park. |
| `parking` or `parked`, removal pending | `park-abort` | Complete, owned and stopped local payloads and an upload disposition return the machine to `stopped`. A journaled quarantine intent makes abort too late and resumes `park-remove`. |
| `parked`, removal complete | None | Restore reserves disk and enters `restoring`, or delete enters `deleting`. |
| `restoring` | `restore-publish` | Matching stopped publication commits `stopped` and authorizes archive cleanup. An owner or administrator can request `restore-abort` before local publication. |
| `restoring` | `restore-abort` | Proven removal of staging and absence of publication return the machine to `parked` and release the restore reservation. If publication has begun, finish the original restore. |
| `stopped`, archive cleanup pending | `restore-delete` | Matching archive deletion or authorized archive tombstoning clears the archive charge. The restored machine survives either outcome. Admission waits for fence release. |
| `deleting` | `parked-delete` | Matching archive deletion clears the archive charge and removes the machine from active inventory. |
| Any cold state with permanent host loss, or idle parked or deleting with permanent store loss | `abandon` | An administrator can end the machine and release held reservations with an audited tombstone in place of a host receipt. |
| Deleted or abandoned | None | A tombstone preserves ownership, creation identity and accepted request results. |

Retrying and blocked work keeps its phase and charges. In-flight phases prevent
competing cold actions except the defined exits. They also prevent start,
power-off, ordinary delete, migration, capture and new access. Rename is allowed
for an idle parked machine. The manifest's name and owner describe the machine
at archive creation. Current inventory and authorization use the controller's
name and owner. A host disconnect never changes cold state. A cold fence routes
local work away from ordinary preparation and reconciliation. Omission from the
normal assignment list never grants deletion authority.

## Archive format 1

Use the shared [TypeScript contracts](../coordination/src/cold-storage/contracts.ts).
The manifest is UTF-8 JSON with no BOM or duplicate members. Emit
`JSON.stringify` without indentation or a trailing newline and persist the
exact manifest bytes before its first PUT. The controller pins SHA-256 of those
bytes, not a reserialization. The reader validates the length, SHA-256 and
schema before using the manifest. The manifest contains the parked archive and
store UUIDs, creation time, producing Canaveral version, machine identity with
nullable `ownerId`, immutable `{id, revision, arch}` template pin, disk GiB,
provider assignment fingerprint, encryption mode and sorted file entries. Times
are UTC ISO timestamps with milliseconds. UUIDs and SHA-256 hex use canonical
lowercase spellings. The controller computes `assignmentSha256` using the
Apple provider's `assignmentFingerprint` algorithm over `{id, template, resources}`.
Use the exact pinned definition and resource object delivered in `machines`,
including the template fields outside the short manifest pin.
The host independently recomputes it from its local assignment or, before local
publication, the authorized definition and staged ownership records. A mismatch
blocks non-abort work with `cold_assignment_mismatch`. The archive's informational fields
are excluded from the restore binding check. See
[Apple assignment fingerprints](../coordination/src/providers/apple.ts).

Each entry names a case-preserving relative path with ASCII letters, digits,
dots, underscores, hyphens and slash separators. Reject dot components, case
collisions (including directory components), absolute paths and file/directory
collisions. Files are single-link regular files owned by the service account.
Preserve permission bits `0000` through `0777` excluding group/other write
bits. Never import ownership, symlinks, hard links, extended attributes or
special files. Create private directories with mode `0700` and stage files
privately before applying modes. A file's SHA-256 covers its complete logical
contents, with zeroes in sparse gaps. For each data extent, the entry gives the
logical offset and length, stored length, logical chunk SHA-256
(`logicalSha256`), compressed-byte SHA-256 (`sha256`) and an object ordinal.
Gaps and trailing sparse regions have no object. Writers may omit
all-zero regions, and readers recreate holes with positional writes and a
final truncate. Each object is a single gzip member with no trailing data.
Decoding is bounded by the declared logical length and must produce exactly
that length. File ordering is ascending ASCII path order. Object ordinals are
contiguous eight-character lowercase hex, starting at `00000000`, across all
files in that order. Extents within a file must be ordered and disjoint.

The archive namespace relative to the configured store is
`canaveral-cold/v1/hosts/<hostId>/machines/<machineId>/archives/<archiveId>/`.
`archiveId` is the park request UUID. Put data at `objects/<objectId>` and the
manifest at `manifest.json`. Keys derive from validated identities, never from
manifest paths. Chunk data uses at most 16 MiB logical and 17 MiB encoded per
object. Limits are 4,096 files, 131,072 objects, a 32 MiB manifest and 16 TiB
aggregate logical file bytes. The data extents represented by those objects
are limited to **2 TiB before compression**. Compression framing can make the
stored total larger. Before the first PUT, hold the stop fence and count the
planned chunks and logical extent bytes.
Refuse an oversized layout before upload with `capability_unsupported`.
Node has no `SEEK_DATA`. The version 1 writer scans fixed 16 MiB logical chunks
aligned from offset zero, with a shorter final chunk if needed. A chunk with
any nonzero byte is a data extent. An all-zero chunk is a hole. Readers accept
any ordered, disjoint extent layout within the format limits, including
unaligned offsets and short extents. At admission cap the disk
reservation at `COLD_MAX_DISK_GIB` (15,360 GiB) to leave room for companion files.
The requested disk GiB is the reservation. `logicalBytes` sums logical file
lengths, including holes and companion files, and `archiveBytes` sums encoded
object lengths plus the exact manifest length. Neither measures filesystem
blocks or store billing.

### Apple Linux file mapping

The host adapter maps `storage/` to the owned machine directory under Apple
working storage, `storage/native/` to its uppercase machine UUID subdirectory,
and `assignment/` to the private assignment directory. Keep cold journals
and new fence locks outside all three source directories. Use
`APPLE_LINUX_COLD_FILES` and `classifyColdAppleSourceEntry` in the
[shared contract](../coordination/src/cold-storage/contracts.ts) to inventory
all three directories under the assignment and native stop fences before the
first PUT. Include optional files when present and require those needed by
the machine's pinned configuration.

| Archive directory | Required files | Optional files | Excluded local files |
| --- | --- | --- | --- |
| `storage/` | `canaveral-owner.json` | `apple-prepare.json`, `seed.json`, `cloud-init.iso` | None |
| `storage/native/` | `disk.img`, `machine.json`, `native-prepared`, `efi.bin`, `identity.bin` | `cloud-init.iso`, owned `installer.<ext>` when used by the native definition | `runner.log`, `console.log`, `status.json`, `runner-launch.json`, `runtime.lock`, `shutdown.request`, `power-off.request`, `fenced-stop.json` and `legacy-power-off-<request UUID>.json` |
| `assignment/` | `assignment.json` | `preparation.json`, `ssh-prepared.json`, `access-token.json`, `ssh_host_ed25519_key`, `ssh_host_ed25519_key.pub` | `provider.lock`, `apple-boot-request.json`, `preparation-timing.json`, `known_hosts` |

Use `lstat` without following links. Every listed file, including an excluded
file, must be a single-link regular file. The sole admitted child directory
is the exact uppercase machine UUID under `storage/`. It must be a real,
owned directory. Any other name or type, including an unexpected directory,
symlink, hard-linked file, socket or device, blocks park with
`cold_source_layout_unsupported` before upload. This includes abandoned
`seed-*` scratch directories, deletion journals or locks, lease authorization
and provisioning files, and macOS launch custody. Do not ignore unmatched
entries or recurse into them. Recheck the inventory just before quarantine
and retain the local copy if an unsupported entry has appeared.
On restore the host validates the manifest against the required and optional
lists. Excluded files cannot appear in the archive.

Keep excluded files in place until journaled removal of the local copy. The
runner redirects its output to `runner.log` and keeps a bounded guest serial
tail in `console.log`. Native `status.json` records PID and runtime state.
`runner-launch.json` records the dispatch attempt and `fenced-stop.json`
can prove a legacy stop. Use the records and local locks to establish
exclusion, stopped execution and closed handles before discarding them.
`shutdown.request` and `power-off.request` can remain after a stop. Discard
them only after proving no request is pending and the latest launch is
stopped. A legacy power-off intent can be excluded only if it belongs to a
proven earlier boot or has matching settled `fenced-stop.json` evidence.
Pending or unproven stop operations block parking.

`apple-boot-request.json` is written **before** `runner-launch.json` and native
dispatch. Its presence alone does not mean a boot remains pending. Check its
machine ID and fingerprint and match its `attemptedAt` to the native launch
record. Exclude it only after confirming positive stopped evidence for that
launch. A missing or mismatched launch record or unproven stop leaves a
durable boot intent and blocks park with `cold_operation_uncertain`. Check
`provider.lock` and `runtime.lock` for exclusion through the provider's
locking paths. `preparation-timing.json` is timeout bookkeeping and supplies
no preparation or shutdown proof. `known_hosts` is rebuilt from the retained
SSH host key pin. See [Apple provider custody](../coordination/src/providers/apple.ts),
[native runner files](../VirtualMachines/Apps/VMRunner/Runner.swift),
[native status and lock](../VirtualMachines/Sources/CanaveralMachines/Runtime.swift),
[host preparation](../coordination/src/host.ts) and
[guest SSH pinning](../coordination/src/guest/access.ts).

Validate the file set in the host adapter in addition to generic format
validation. Reuse assignment and storage fingerprints and verify native UUID,
Linux EFI layout, VM resources, guest MAC, disk logical size, template identity,
and credential/seed bindings against the same assignment. Guest access requires
the token and complete host key pair. A missing required file, unsupported
layout or unproven dependency blocks parking before upload. The
owned native installer retains the source extension, as in the
[native machine store](../VirtualMachines/Sources/CanaveralMachines/Machine.swift).
Use `COLD_APPLE_INSTALLER_FILE` for the one-to-eight-character ASCII
alphanumeric extension in both source inventory and restore validation.
The installer path must resolve to the archived installer at the same
destination. For a template-supplied installer outside the owned directory,
retain its original pinned same-host artifact and verify the binding before
restore publication. Refuse an unpinned external boot dependency. Hold its
catalogue reference while parked when applicable.

Preserve [Linux guest access](guest-access.md), including the pinned SSH host
key, guest-side authorized keys and service token. The host's external SSH
client identity stays in host configuration and must still match existing key
access. Never archive it or regenerate credentials to mask a mismatch. Preserve
the preparation token binding when the assignment has one. A restored VM has
no active boot. Its stopped proof comes from the restore journal, ownership
and closed-handle checks on the newly published storage.

### Store interface

`ColdStore` uses relative keys and abortable streams. Store keys use only
lowercase ASCII letters, digits, `.`, `_`, `-` and `/`. The configured
S3 prefix follows the same alphabet. Validate complete keys with
`parseColdStoreKey`. Manifest file paths remain case-preserving.
`put` checks the indicated size and SHA-256 while consuming the stream. It
publishes a complete object or returns an error. Reuse an existing key only
after byte verification. Replacement requires an explicit, journaled delete
under the exclusive uncommitted-upload rule below.

A directory store stages a private temporary file on the same filesystem,
flushes it with the strongest file flush Node exposes, and hard-links that name
to the final name. An existing final name causes the link to fail without
replacement. Preflight refuses filesystems without hard-link support. After
unlinking the temporary name, flush the containing directory with the strongest
flush the platform provides. Check the final single-link file after reopening
and verify the bytes before accepting publication. Node cannot guarantee that
`F_FULLFSYNC` succeeded on macOS because libuv can fall back to ordinary `fsync`.
Journal the temporary/final name pair so recovery can finish unlinking an
exact, proven pair after a crash between linking and unlinking.
The proof is read-back after reopening following the achievable file and
directory flushes. Apply directory flush and confirmed absence after deletion.
An aborted or lost reply can leave an effect. Reconcile it by reading the
journaled key before retrying. The host serializes writers per archive.
Run all directory store filesystem work through a single-flight queue with
a per-operation deadline. A stale mount may hold one filesystem I/O thread.
Return retryable `cold_storage_unavailable` at the deadline and start no
additional filesystem work while the original call is outstanding. A timeout
does not prove an in-progress effect had no result. S3 uses an idle timeout
and an overall cap.

`get` accepts an optional zero-based `{offset, length}` with positive length
and serves exactly the requested span or fails. The returned `bytes` counts
bytes in the returned stream. `head` returns the complete object's stored
length. Both return `null` only for confirmed absence in the verified store.
A `delete` is idempotent inside the verified namespace and resolves only
after absence is confirmed. S3 accepts HTTP 204, or HTTP 404 with `NoSuchKey`
and a fresh marker check. Other responses do not prove absence.
For S3 writes send `If-None-Match: *`. Server support is optional. Serialize
writers per archive, check for existence before writing and verify by read-back.
`list` returns bounded pages of relative keys
under a prefix and an opaque continuation cursor, with `null` for the
final page. The caller follows every page. S3 listing omits `encoding-type`.
The restricted key alphabet needs no URL encoding or XML entities in listed
keys. After removing the configured prefix, validate each listed key. Fail
the entire listing if any key fails or the parser cannot fully parse the
response. An incomplete listing, unknown
store or authorization failure cannot establish absence. The interface does
not infer integrity from HEAD or from an S3 checksum header.

## Controller and host protocol

The existing authenticated `POST /v1/hosts/{host}/heartbeat` carries a top-level
`coldStorage` extension. An updated controller advertises
`{protocolVersion:1,tasks:[],acknowledged:[]}` even before the host opts in.
Only after seeing that version may an updated host send
`{protocolVersion:1,capability,reports}`, where `capability` is
`{protocolVersion:1,storeId,ready}` or `null` if unconfigured. An older
controller without the advertisement never receives the extension. Withholding
it, sending a null or malformed capability, losing liveness or reporting
`ready:false` withdraws capability. An opted-in host can replay persisted
receipts while the store is down. Check fresh assignment authority before
starting effects, the matching store identity before store effects, and provider
support before local effects. Dispatch local-only aborts even when the store is
unavailable. Current authority requires a successful authenticated heartbeat
carrying the directive and a still-fresh host lease, measured from that
heartbeat's monotonic send time as in host sync. A superseding directive, explicit
withdrawal or negotiation loss terminates it immediately. Stop initiating
effects on expiry or withdrawal. Retain the journal and reconcile uncertain
effects after authority returns.

Each directive and report has `machineId`, `hostId`, `requestId`, `generation`,
`archiveId`, `storeId`, `assignmentSha256` and `phase`. The controller allocates a
strictly increasing generation per machine when admitting park, restore or delete.
Abort directives retain the original binding and carry a separate `abortId`, the
abort request UUID, in tasks and reports. The controller persists phase changes
before sending them. The host persists generation, phase and abort identity
before effects, refuses changed bindings, and ignores stale work. Identical
directives resume their journal or replay saved proof. Phase advancement needs
the matching controller directive. The allowed backward transitions are
`park-abort` to `park-remove` and `restore-abort` to `restore-publish`
after the controller accepts the corresponding too-late report. The host
requires retained proof of that outcome and resumes the same operation journal.

The machine assignment array is the fresh authorization snapshot. Omitting a
machine revokes ordinary assignment authority, and duplicate assignment IDs
invalidate the response. Cold effects for an omitted machine need a separate
authenticated cold task. Follow
[host heartbeat and authorization](../coordination/src/host.ts) and
[controller heartbeat delivery](../coordination/src/control/machines.ts).
Emit an ordinary assignment with `desired:"stopped"` and
`coldStorageFence:{generation}` as follows. The fence marker blocks normal
reconciliation even if the cold work batch has no task for this machine.
The host also retains its cold fence offline. Never send a cold-marked assignment
to an unnegotiated host.

| Phase or state | Entry in `machines` |
| --- | --- |
| `park-upload`, `park-remove`, `park-abort` | Present, including while removal is pending and during abort acknowledgement. |
| Idle parked, local removal complete | Absent. The host has no local machine to reconcile. |
| `restore-publish`, `restore-abort` | Present while restoring, even before staging exists. After committed restore abort the machine is parked and the entry is absent. |
| `restore-delete` and restored machine awaiting fence release | Present and fenced. |
| `parked-delete` and deleted or abandoned | Absent. The task, if any, carries the complete binding. |

Tasks carry `machine` and `formatVersion:1` for `park-upload` and an
`archive` pin otherwise. `restore-delete` may also carry `abandonId`.
A `park-abort` task uses `archive:null` before pin commit. Reports use
`state:"complete"` for proof, or `retrying` or `blocked` with a bounded `code`.
A final host report of `state:"released"` confirms the acknowledgement was
consumed and the fence is released. Authenticate the host and match known
binding and proof fields before applying a report. Commit proofs, reservations
and events in one transaction. Unknown additive wire fields are ignored,
including on nested values. Bindings and proofs compare only known fields.
Changes to meaning need a capability or protocol/format version bump. Private
configuration, archive format 1 and mutation request bodies retain strict fields.

Each task, report and acknowledgement array holds at most 64 items. Admit at
most 64 active cold operations per host under the same transaction as admission,
including operations awaiting release. Refuse a new operation over that limit
with `cold_storage_unavailable` before reserving capacity. Aborts and archive-only
abandonment use the active operation's slot. Send every active directive in each
eligible heartbeat and keep within the normal host message bound.
No batch may dispatch two tasks for one machine, including two phases or
generations. Reject all conflicting entries for that machine. Parse known
fields per item and preserve original array indexes. A bad item cannot discard
valid siblings. Only a malformed envelope or unsupported envelope protocol
version refuses the extension. An unsupported archive format inside a task
or report is an item-level `cold_item_invalid`. The host records an unparseable
task locally and takes no action on the wire or in storage.
A malformed acknowledgement does not retire a host report. When the extension
is refused, suspend cold effects and preserve existing fences. Ordinary
heartbeat fields keep their existing validation and semantics.

Acknowledge every valid current report only after committing its accepted
effect, including identical replays. Return `{reportIndex,status:"accepted"}`
or `{reportIndex,status:"rejected",code}`, with the zero-based index of the
**sent report in that heartbeat**, never a detached acknowledgement from another
request. Use `cold_item_invalid` for item validation failures and duplicates,
and `cold_report_stale` for a stale, unbound, conflicting or unneeded report.
When a rejected report belongs to the current phase of an active operation,
mark that operation `blocked` with `cold_operation_uncertain` in the same
transaction. Identify the current operation from the authenticated host and
the report's known binding fields. A stale report cannot block another phase
or generation.
The host applies acknowledgements to its snapshot of the sent batch, drops
rejected messages from the outbound queue and retains local evidence for
inspection. Rejection never clears a fence or authorizes cleanup. A missing
acknowledgement leaves the message queued. A changed replay cannot advance state.

After accepted `restore-delete` or `parked-delete`, the host durably clears its
cold fence **on consumption of the accepted receipt acknowledgement**. Clear
the restore-abort fence at the same point. For park abort `fenceReleased:true`
proves release of the host's exclusive work fence only. Keep the fenced
`machines` entry until the `released` report commits. For all four phases the host
persistently reports `released` with the same binding and any `abortId` until
accepted. Accept release only after a matching completion receipt. The
controller permits no cold work or ordinary lifecycle admission while any
release report for that machine remains outstanding. The administrator's
machine-ending host-loss tombstone is a controller transaction and dispatches
no work. Regular delivery resumes only after release commits. The deleted
machine remains omitted.
Keep the generation high-water mark to reject stale tasks. A lost
acknowledgement causes replay, never premature normal delivery.

### Park

1. The controller checks eligibility, confirmed stopped state, current host
   capability, assignment binding and that conflicting work is closed. It
   commits `parking`, the generation, machine identity and request UUID
   before dispatching `park-upload`. Storage stays reserved.
2. The host journals the intent outside the storage tree and takes the
   exclusive assignment fence followed by the native stop lock. Prove stopped
   execution and closed handles using the
   [cold capture and removal rules](power-and-recovery.md). Keep ordinary
   launch, provisioning and access fenced through restart and handoff. Pin
   the source descriptors and count the planned extents before the first PUT.
   Stream directly into bounded chunk buffers without a second full working-disk
   copy. Journal each chunk's offset, logical digest and key before writing.
   Progress is keyed by the logical digest at that extent. Neither gzip
   headers nor compression level form part of that identity.
3. Before a completion receipt exists, reuse a stored object if it matches the
   journal's stored digest and still decodes to the same logical chunk. If
   missing or if its compressed digest differs, verify the unchanged source
   and exact namespace, remove any uncommitted manifest first, then replace
   the object and journal the new compressed digest. Journal intent before
   deletion or PUT. Once a completion receipt exists, replay it and keep
   its archive immutable. Publish the manifest last with the final digests.
   Read back the manifest and every object, checking the compressed and logical
   chunk and file digests and pinned source identity before recording
   `readBackVerified:true` and the `archive` pin in the completion receipt.
4. The controller commits the pin, archive byte charge, `parkedAt` and
   `localRemoval:"pending"`, acknowledges upload and queues `park-remove`.
   Only the current directive authorizes local erasure. If the host restarted,
   assignment authority expired or was withdrawn, or the store failed since
   read-back, verify the entire pinned archive again before starting removal.
   A completed removal replays its receipt without erasing anything again.
5. Under the assignment fence and native stop lock, recheck pinned source
   identity immediately before quarantine. Compare device, inode, length,
   mtime and ctime for archived files and check both ownership bindings.
   A change blocks removal. Journal quarantine intent before effects. Use
   owned removal to quarantine and erase both the owned machine storage
   directory and the private assignment directory entirely. Keep ownership,
   fence and proof records in the cold journal outside both trees, including
   the assignment fingerprint for subsequent `parked-delete` comparison.
   Report `manifestSha256` and `storageRemoved:true` after proving both
   directories absent. If both unexpectedly disappeared, first reverify
   the entire pinned archive and prove both payloads absent. A matching
   receipt releases disk and marks
   `localRemoval:"complete"` in the same transaction. An ambiguous effect
   retains the charge until resolved by a matching durable proof.

### Restore

1. Check completed local removal, the same host and ready store and the
   controller's parked binding. Reserve working disk under the host and shared
   domain limits in the transaction that admits `restoring` with a new
   generation. If the disk does not fit, refuse with `cold_restore_capacity`
   before accepting the intent. Concurrent requests cannot reserve twice.
2. Before any local write for `restore-publish`, verify the manifest's pinned
   length and digest and compare `machine.machineId`, `archiveId` and
   `storeId` with the controller binding. This is the entire identity
   comparison to the manifest. Name, owner and other manifest metadata do
   not gate restore. Then persist the generation and stage privately on each
   payload's target filesystem.
   Verify encoded digests, logical chunk and file digests and provider
   ownership bindings independently. Recreate sparse files and check actual
   disk headroom before and during staging. Sync completed files and
   directories. No guest starts. Restored files are sparse at chunk granularity
   only, so a restored disk image can occupy more working disk than before it
   was parked (3.19 GiB became 3.75 GiB in the native trial).
   Finer hole recovery would require native hole punching beyond version 1,
   and logical disk reservations keep accounting independent of physical allocation.
3. Journal staged identities, destinations and publication intent. Confirm
   each destination is absent. Any existing entry, including an empty
   directory, blocks for inspection. Publish each root with one same-filesystem
   directory rename, journaled before and after under the same fence. Node has
   no exclusive rename. A directory rename can replace only an empty directory,
   never one holding data, so the remaining check-to-rename race cannot
   destroy data. Recheck native ownership, run-lock exclusion and
   closed handles in the final paths. The `restore-publish` receipt carries
   `manifestSha256`, `storagePublished:true` and `executionStopped:true`. A lost
   reply replays the receipt without replacing a live path.
4. The controller commits `stopped`, with disk still reserved, and acknowledges
   publication before issuing `restore-delete`. Delete the pinned archive by
   the procedure below. A matching receipt clears the archive charge. Ordinary
   delivery resumes after the host confirms fence release.

### Archive deletion

The controller issues `parked-delete` after completed local removal. The host
compares its `assignmentSha256` to the fingerprint saved in the cold journal.
The controller issues `restore-delete` after durable stopped publication.
An authorized archive-only abandon uses the tombstone procedure below.
Otherwise, under the exclusive
archive journal, verify the store identity and freeze the namespace against
writes. List every page of the controller-bound exclusive archive prefix and
journal that sealed key set before deletion. The verified store and exact
namespace suffice even if `manifest.json` is missing, corrupt or unreadable.
Delete listed data first and manifest last. Confirm absence of the journaled
keys and complete an empty prefix listing before persisting the receipt. A lost
delete response is reconciled on the same store using the matching pre-delete
journal. An empty listing alone cannot create a receipt. The controller
accepts matching `archiveDeleted:true` with the pinned `manifestSha256` and
removes a parked deletion from inventory only after that commit.

### Park abort

The owner or an administrator can request `park-abort` for the current park
operation, with any blocked code or none, until the controller accepts the
`park-remove` receipt. The host serializes abort against removal. If its
journal already records quarantine intent, report `blocked` with
`cold_abort_too_late`. The controller marks the abort refused and reissues
`park-remove`. A matching removal receipt that raced the abort can settle
the same refusal and complete park. Otherwise proceed with abort. The host
may never initiate an abort.

The directive supersedes upload and prevents acceptance of a late upload
completion report. Serialize it against the writer and close source handles.
Under the assignment fence and native stop lock, prove the original local
payloads are complete, owned and stopped. For both park and restore abort,
verify ownership through the machine ID, journaled generation and local
ownership records. An `assignmentSha256` mismatch does not block abort.
If any archived file differs from its pinned source identity, report
`uploadDisposition:"tombstoned"` and delete no object under the prefix.
Keep the verified archive bytes for operator recovery. If an unsupported entry
blocked upload, leave it untouched. Delete the exclusive
upload prefix only when the pinned source identity is unchanged or no upload
has started, and prove namespace ownership and absence after deletion.
Otherwise persist a tombstone that permanently
retires the exact prefix and prevents resuming or adopting any object there.
Confirm that an in-flight write settled before claiming deletion. Tombstoning
works without store availability and treats in-flight writes as possible leaks.
Retain the full binding and prove the host issued no further writes. In one
durable journal transition retire the local fence and record a receipt with
`localStorageVerified:true`, `fenceReleased:true`, and
`uploadDisposition:"deleted"` or `"tombstoned"`. The controller returns the
machine to `stopped`, keeps live disk reserved, marks the original park aborted
and clears the archive charge if present. A tombstoned namespace is recorded
as possible leaked storage. Only operator recovery may reclaim it after proving
ownership, writer exclusion and that no live pin refers to it.

### Restore abort

The owner or an administrator can request `restore-abort` for the current
restore before local publication. The controller refuses immediately once it
has committed publication. Before that point, the host serializes abort
against publication. If any final payload was published, report
`cold_abort_too_late`. The controller records the abort as refused and reissues
the original publication phase. A matching publication receipt that raced the
abort can establish the same refusal and advance to stopped. Resolve uncertain
publication from the journal before either outcome.

When nothing was published, remove only staging owned by the original restore.
Persist `stagingRemoved:true`, `nothingPublished:true` and the manifest digest
after proving both staging roots absent and both publication steps untouched.
A matching receipt returns the machine to `parked` and releases the restore
reservation. The archive and its charge stay intact. Retain the fence until
acknowledgement and settle release before accepting another operation.

### Abandon

Only an administrator can abandon a cold-managed machine after confirming a
permanently lost host or store. The request names which was lost and explicitly
confirms the machine UUID. For machine-ending abandon, revoke further cold and ordinary
delivery, retire the generation and archive namespace, mark active requests
abandoned, write the inventory tombstone and release all held reservations and
archive charge in one transaction. Record an event with `hostReceipt:false`, the loss kind, the
possible leaked object prefix and whether local storage or staging may survive.
Retain the archive identity, store ID and known manifest digest on the
tombstone. The acknowledgement of an abandonment request confirms the
controller transaction only. Abandonment accepts data loss and possible leaked
storage. It proves no erasure and never authorizes purging or reusing the
original storage if the host or store reappears. The host stops initiating
effects when authority ends and retains its local fence for operator inspection.
This machine-ending transaction applies to `loss:"host"` in any cold state,
including while a release receipt is outstanding. A host whose lease is fresh
is still live and host-loss abandon returns `conflict`. To abandon a machine on
a still-heartbeating host, stop its daemon or disconnect it from the network,
wait for its lease to expire, then submit `loss:"host"`.
With `loss:"store"` it applies only in idle parked after removal completes
or in deleting, where the archive was the only copy.

With `loss:"store"` in stopped archive cleanup, abandon the archive and keep
the healthy restored machine. Admit the abandon operation as pending and
deliver `restore-delete` with `abandonId`, the abandon request UUID, using
the original restore binding. The host tombstones the exclusive prefix
locally without contacting the store and reports `{manifestSha256,archiveTombstoned:true}`.
Accept that proof only for a matching `restore-delete` task carrying
`abandonId`. A matching `{manifestSha256,archiveDeleted:true}` that races
the request can still settle cleanup without a leak. On a matching receipt,
clear the pin and archive charge and complete the abandon operation. Record
the possibly leaked prefix for tombstoning. The host reports `released` as
usual and the restored disk reservation stays held. A later host-loss abandon
supersedes a pending archive-only abandon, ending it as
`{action:"abandon", phase:"abandon", state:"abandoned"}`.

In parking, parked with removal pending, and restoring, refuse
`loss:"store"` with `conflict`. Use the respective park or restore abort
first. Both aborts can run without the store.

## Failures and recovery

All retries use the original generation, IDs and namespace. Automatic retry
uses bounded exponential backoff from 1 to 60 seconds for availability
failures. A blocked phase requires operator remediation and positive
reconciliation evidence before the same phase can resume. The host re-evaluates
a blocked phase on restart, when its directive changes, and otherwise on a
backoff from 1 to 60 minutes. Retrying a POST
reads its accepted operation, with no reset or second intent. Abort and
administrative abandonment are separate requests. An uncertain effect never
authorizes erasure of the last verified copy.

| Failure | Durable state and retained data | Recovery |
| --- | --- | --- |
| Crash mid-upload | `parking`. Local source and reservation remain. The journal identifies attempted keys and logical chunks. | Reacquire authority and verify source and owned keys before resuming. Use park abort if the source is intact and upload should end. |
| Store unreachable or mount missing | Current phase and last verified copy remain. Reservations are unchanged. | Retry after preflight on the same store. Verify any uncertain effect. Park abort can tombstone a prefix before removal completes. Restore abort can release unneeded staging before publication. An administrator may abandon after permanent loss. |
| Store full, quota exceeded or unsupported layout | `parking` is blocked. The original is intact and any uploaded objects belong to the journal. | Restore quota or request park abort. A layout over the extent cap never starts upload. |
| Digest mismatch on read-back, or unsupported archive version | Keep source and disk charge during park. During restore keep the pin and disk hold and prevent publication. | Recover the intended bytes or use a compatible reader. Request park abort before removal completes or restore abort before publication. Never adopt a new digest under a committed pin. |
| Crash after controller records parked, before local removal | `parked` with local removal pending. The archive is pinned and working disk is still charged. | Park abort can proceed until the host journals quarantine intent. Reconcile removal under the journal. If both local payloads unexpectedly disappeared, reverify the entire pinned archive and prove both payloads absent before reporting removal. |
| Assignment fingerprint mismatch | The phase stays blocked. A mismatched task cannot mutate local storage outside the ownership-proven abort paths. | Recover the exact assignment and retry. The respective abort requires its own intact-source or staging proof. Permanent host or store loss permits administrator abandonment. |
| Crash mid-restore | `restoring`, or `stopped` with cleanup pending if publication committed. Keep the archive and disk charges until the respective receipts. | Resume or reconcile publication under the same generation. Request restore abort before any publication. An occupied destination or unproven provenance requires operator inspection. |
| Working filesystem fills during restore | `restoring` with its archive pin, disk hold and staging journal. | Report `cold_restore_capacity`, then retry when physical headroom returns or request restore abort before publication. |
| Same restore requested twice | Identical UUID returns the existing operation. A new UUID during the existing operation conflicts. | No second reservation, worker or publication. Read the existing request or retry it unchanged. |
| Manifest exists without all objects | Keep any original local storage and the applicable disk charge. A committed pin stays bound. Restore never publishes from an incomplete archive. | Before upload completion, resume from the verified source or abort park before removal completes. After quarantine intent, recover exact pinned bytes before removal. Before restore publication, restore abort is available. An idle parked machine can be deleted by exclusive namespace even if its manifest is unreadable. |
| Crash mid-archive-delete | `deleting` or stopped with restore cleanup pending. The sealed journal and archive charge remain. | Reconcile the sealed key set against the same verified store and replay confirmed absence. An administrator may abandon after permanent host loss, end a deleting machine after permanent store loss, or abandon only the archive after restore publication. |
| Host or store permanently lost | Preserve cold state and all charges until an explicit decision. | Only an administrator can abandon. Host loss can end the machine. Store loss ends an archive-only machine or retires a restored machine’s archive by receipt. Otherwise use the eligible abort. |

## Accounting and orphan upkeep

Use one disk predicate in both ledgers. Charge logical GiB for stopped,
parking and parked with local removal pending, including park abort. Release
on the matching local removal receipt. Charge zero for idle parked with
completed removal and for parked deletion. Charge from restore admission
through restoring, including pending restore abort, and throughout stopped
post-restore cleanup and fence release. Release that restore charge only on
the abort receipt or audited abandonment. Deleted and abandoned machines
charge zero. Ordinary stopped accounting resumes after fence release.

Cold states override the `observed !== "stopped"` CPU and memory hold, including
offline unknown observations. Charge zero CPU and memory throughout the cold
lifecycle. Apply the same override and receipt-backed disk predicate in
[CapacityLedger.used](../coordination/src/capacity.ts),
[physical-domain hostReservations](../coordination/src/physical-domains.ts),
[MachineStore.used](../coordination/src/control/machines.ts) and
[computeReserved](../coordination/src/control/lifecycle.ts). The archive
byte charge starts at pin commit and ends on the archive deletion receipt,
proven park abort or abandonment. Partial uploads and retired leak records
are separate from committed archive usage and can still consume store quota.

Use an operation-scoped journal for park removal. The existing
`machine_deletions` table and `isDeleted()` helpers mean permanent deletion,
so substituting a deletion row at park would both hide the machine and make it
unrestorable. Audit these query groups in the controller implementation.

| Existing readers or writers | Cold-storage requirement |
| --- | --- |
| Capacity, physical domains, machine placement and lifecycle | Use the disk and compute predicates above. Keep permanent tombstone checks for true delete and abandon. |
| [Machine store](../coordination/src/control/machines.ts) list/detail, assignment delivery, reports and migration template scan | Show parked inventory, apply the delivery table, ignore ordinary reports while fenced, and block migration or pin changes while cold. |
| [Lifecycle requests and reports](../coordination/src/control/lifecycle.ts) | Gate stop/start, power-off and ordinary deletion. Keep cold proof processing separate from deletion receipt processing. |
| [Maintenance](../coordination/src/control/maintenance.ts) and [infrastructure](../coordination/src/control/infrastructure.ts) machine and pending-operation queries | Exclude archive-only machines from local stop/restart proof. Preserve in-flight cold work and its storage or staging custody as maintenance blockers. |
| [Image capture](../coordination/src/control/images.ts) and [orphan/upkeep](../coordination/src/control/upkeep.ts) | Forbid capture while cold. Distinguish cold-managed local custody and expected absence from permanent deletion and unowned storage. |
| [Leases](../coordination/src/control/leases.ts), [admin lease views](../coordination/src/control/admin-system.ts), [baselines](../coordination/src/control/baselines.ts), [warm pool](../coordination/src/control/warm-pool.ts) and [video cleanup](../coordination/src/control/video-cleanup.ts) | Keep lease/device cleanup queries scoped to their existing populations. Exclude cold-managed candidates from admission or new work wherever they share machine eligibility. Never use parked state as proof that leased or device cleanup completed. |
| [Deletion event triggers](../coordination/src/events.ts) | Preserve permanent deletion semantics. Emit separate cold transitions, aborts and abandonment with the cold ledger transaction. |

[Orphan inspection and purge](mobile-host-upkeep.md#orphan-storage) must join
the controller's parked binding and the host's current journal. Completed park
removal explains the intentional absence of live storage. Pending removal
protects the original and quarantine. Staging directories are private siblings
of each destination named `.cold-restore-<machineId>-<generation>`. Remove
quarantines and restore staging only through matched operation journals, with
pinned filesystem identities. Inspection can show an unresolved custody entry
without offering purge. An unexplained lookalike or journal mismatch is blocked
for investigation. Apply the same exclusions again under the mutation lock at
purge time.

## Authorization and events

Use ordinary machine visibility and ownership, including `404` for a foreign
assignment or request. An account owner with `machines:write` through a
session or personal API token, or an administrator with equivalent authority,
can park, restore, abort or delete a parked machine they may already stop and
delete. Abandon requires administrator authority regardless of ownership.
Unowned machines are administrative. Application, lease, guest and runner
credentials cannot authorize user actions. Hosts can report only the tasks
bound to their own identity. Parking grants no guest access or additional
visibility.

Persist the operation UUID, target, verb and actor with admission. For every
accepted action and phase or progress transition, write a
`machine.cold_storage` [event](events.md) with the original actor, request,
machine and host IDs. Use `data.actorKind` (`account` or `admin`),
`data.actorId` (account UUID, or `null` for the operator credential),
`data.action`, `data.phase`, `data.state` and optional bounded `data.code`.
Record the event with the transaction and apply machine ownership filtering
even after deletion. Omit credential identifiers, individual object keys, local
file paths and free-text provider output. For a park-abort tombstone or abandon,
include `data.possibleObjectPrefix` relative to the store or `null` if no
namespace may have been used, `data.storeId` and `data.archiveId`. Abandon also
includes `data.loss` (`host` or `store`), `data.hostReceipt` (false for machine-ending
abandon, true for archive-only abandonment backed by a receipt), and
`data.possibleLocalStorage` (false for archive-only abandonment). Receipt and request replays do not
create duplicate events.

## API and CLI

| Method and route | Contract |
| --- | --- |
| `GET /v1/cold-storage` | Authenticated discovery returning `{"protocolVersion":1}`. |
| `POST /v1/machines/{id}/cold-storage/park` | Start park. |
| `POST /v1/machines/{id}/cold-storage/restore` | Restore on the pinned host. |
| `POST /v1/machines/{id}/cold-storage/delete` | Delete the parked archive. |
| `POST /v1/machines/{id}/cold-storage/park-abort` | Abort the named park before removal completes. |
| `POST /v1/machines/{id}/cold-storage/restore-abort` | Abort the named restore before local publication. |
| `POST /v1/machines/{id}/cold-storage/abandon` | Administratively end a machine or retire its archive after permanent host or store loss. |
| `GET /v1/machines/{id}/cold-storage/requests/{requestId}` | Return the authorized operation status, including from a deletion tombstone. |

Park, restore and delete accept exactly `{"id":"<request UUID>"}`. Abort accepts
`{"id":"<new request UUID>","operationId":"<original request UUID>"}`.
Abandon accepts `{"id":"<request UUID>","confirmMachineId":"<route machine UUID>","loss":"host"}`
or the same body with `"loss":"store"`. Accepted and repeated POSTs return
HTTP 200 with `{id,machineId,action,phase,state,code}`, also returned by status
GET. Action is the route verb. Machine-ending abandon completes in one transaction.
Archive-only abandon stays pending until its receipt. Both use `phase:"abandon"`. Aborted originals use `state:"aborted"`, and active
requests superseded by abandonment use `state:"abandoned"`. An abort that
loses the park quarantine or restore publication race returns `state:"refused"` and
`cold_abort_too_late`. Other states are `pending`, `retrying`, `blocked`
and `complete`. Code is present as a stable string for retrying, blocked
and refused states, and `null` otherwise. UUIDs are
unique across cold and existing machine lifecycle intents. A different target
or action under an existing visible UUID returns `conflict`. An unaccepted
request has no operation row and can be retried after the refusal condition
clears. Once accepted, repeat the same UUID after an uncertain response.

Updated machine list and detail responses add
`coldStorage: {state,parked}` only during an active cold lifecycle or while
parked. State follows the table (`parking`, `parked`, `restoring`, `stopped`
or `deleting`). `parked` is the shared `ColdParkedRecord`, or `null` before
pin commit and while stopped awaiting fence release after the pin is cleared.
Keep the parked record visible until archive cleanup completes or park abort
clears the pin.
Preserve the existing `desired` and `observed` runtime vocabulary and use
`coldStorage.state` for the authoritative inventory state when present.
Expose eligible park on `capabilities.park` and suppress guest access and
ordinary lifecycle mutations while fenced. The existing administrative
`/delete` route rejects a cold-fenced assignment with `conflict`.

Use `canaveral park <machine-id> --request-id <uuid>`,
`canaveral restore <machine-id> --request-id <uuid>`,
`canaveral delete-parked <machine-id> --request-id <uuid>`,
`canaveral park-abort <machine-id> --request-id <uuid> --operation-id <uuid>`,
`canaveral restore-abort <machine-id> --request-id <uuid> --operation-id <uuid>`,
`canaveral abandon-parked <machine-id> --request-id <uuid> --confirm-machine-id <machine-id> --loss <host|store>` and
`canaveral cold-storage-request <machine-id> --request-id <uuid>`.
`canaveral machines` and `canaveral machine <machine-id>` show cold state
and sizes alongside existing inventory. Mutations return the operation record
and use the existing CLI error and exit-status convention. The request ID is
required for replay after an interrupted response.

### Stable codes

The [error catalogue](error-codes.md#cold-storage) defines the HTTP status
when refusing admission and the reason codes for accepted operation status.

| Code | HTTP status | Retry guidance |
| --- | --- | --- |
| `capability_unsupported` | 409, receipt | Upgrade both peers or choose an eligible machine. Abort an unsupported upload before removal completes. |
| `conflict` | 409 | Inspect lifecycle or request state. Resolve the conflicting operation first. |
| `cold_storage_unavailable` | 503, receipt | Retry the same ID when the host and verified store are reachable. Automatic retry for accepted work. |
| `cold_storage_full` | 409, receipt | Free space, raise the quota or request park abort before removal completes. |
| `cold_restore_capacity` | 409, receipt | Retry when host/domain capacity or actual filesystem headroom is available. |
| `cold_archive_integrity` | 409, receipt | Recover the exact pinned bytes, request an eligible abort, or delete an idle parked archive. |
| `cold_archive_version_unsupported` | 409, receipt | Use a reader that supports that archive version. |
| `cold_operation_uncertain` | 409, receipt | An effect may have occurred. Inspect the retained journal and recover against the same ID. |
| `cold_assignment_mismatch` | 409, receipt | Verify the current assignment and pinned provider binding before resuming. |
| `cold_source_layout_unsupported` | 409, receipt | Inspect the unrecognized or unsafe source entry. Park abort leaves it in place. |
| `cold_abort_too_late` | 409, receipt | Park quarantine intent was journaled or restore publication began. Finish original work before another operation. |
| `cold_item_invalid` | receipt | Drop the rejected item and inspect its known fields or batch identity. |
| `cold_report_stale` | receipt | Drop the rejected report and retain its durable evidence for inspection. |

Wire failure reports use `retrying` for `cold_storage_unavailable` and for
`cold_restore_capacity` during restore publication. Other host failures are
`blocked`. Logical capacity refusal occurs at admission.
An unsupported positive archive version has its own code. Malformed requests
use `invalid_request`. Malformed or corrupt stored bytes are translated by the
host to `cold_archive_integrity`. Use `outcome:"unknown"` on HTTP uncertainty
responses, consistently with the error catalogue.

## Compatibility and scope

The protocol and archive versions are separate gates, both initially 1.
An updated controller returns `capability_unsupported` for an older host
without negotiation. An older controller has no discovery route and returns
its ordinary `not_found`. The updated CLI maps that discovery response, or an
unsupported discovery version, to `capability_unsupported`. The application and
lease consumer SDK is out of scope for version 1.
The host never acts without controller negotiation and retains its local
fence if the extension disappears. Do not downgrade either component while
it has retained cold state. A legacy daemon cannot interpret cold generation
journals and a legacy controller cannot protect their state or accounting.
Restore or delete every parked machine and settle every cold receipt before
downgrading. On a controller database with the cold ledger, this query must
return no rows:

```sql
SELECT machine, state, phase FROM cold_machines
WHERE (state IS NOT NULL AND state <> 'retired')
   OR phase IS NOT NULL OR awaiting_release <> 0 OR parked IS NOT NULL;
```

Permanent cold deletions and machine-ending abandonments also retain ordinary
deletion tombstones for older controllers. After a downgrade, never purge local
storage that belonged to an abandoned machine. An older controller sees it as
ordinarily deleted and can offer the leftover storage as removable. A version
upgrade must preserve
unresolved state, journals and pins.

Once a format ships, later readers must read every shipped version and test
against a committed complete fixture archive for each version. The reader
tests restore the version 1 archive in `fixtures/cold-storage/v1`. Reading bytes from an earlier
version does not guarantee that the guest still boots.

Version 1 excludes cross-host restore, Android devices, iOS simulators,
macOS and Windows guests, live snapshots, automatic expiry, deduplication,
dashboard actions, third-party and off-site stores, and backup guarantees.
API and CLI are the first control surfaces.
