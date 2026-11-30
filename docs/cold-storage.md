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
exclude new work before the host starts a park. No cold-storage operation in
this contract has run on real hardware. This change specifies the interfaces and
tests their validation only.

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
never create or repair this marker. For a directory store, open the configured
root and the marker without following symlinks, pin the root directory identity
and perform all operations relative to that handle. Reject symlinks in every
key component and reject non-regular objects or objects with multiple links.
Check the marker and root identity at entry and before reporting a durable
effect or absence. An unmount,
replacement, marker mismatch or missing marker fails closed. Setup and runtime
must refuse a directory on the working-disk filesystem. A mount must support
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
Canaveral computes SHA-256 itself for each object. ETags are opaque, including
when S3 requires them for multipart completion. Provider checksum headers are
optional and never supply the integrity proof. Multipart non-final parts are
5 MiB through 5 GiB, the final part may be shorter, and there are at most 10,000
parts. A successful HTTP 200 with an error body for
`CompleteMultipartUpload` is a failure. The client needs PUT, GET, HEAD,
DELETE and ListObjectsV2. A multipart implementation additionally needs
create, upload part, list parts, complete, abort and list multipart uploads for
recovery. The writer journals multipart intent before create and the upload
ID before sending parts. Recover a lost create reply by listing incomplete
uploads under the exclusive archive namespace. Abort unfinished uploads
before confirming namespace cleanup. All version 1 objects also fit in a
single PUT.
No S3 server has been qualified.

Version 1 uses `encryption: "none"`. Use a store the operator runs and
trusts. Anyone who can read the store can read guest secrets, including the VM's
SSH host private key and guest token. Server-side encryption alone does not
change who can read the archives. Client-side encryption with a separately
saved recovery key is required before supporting any third-party or off-site
store.

Run preflight on startup, after configuration or credential changes and at
least every 60 seconds while the store is configured. Preflight writes a unique
probe under `canaveral-cold/v1/probes/<hostId>/<probe UUID>`, reads and verifies
its bytes with SHA-256, deletes it and confirms absence in the same store.
Record the probe key before writing and retry cleanup under that verified store
identity. A passing result is current for at most 60 seconds from completion.
Invalidate it immediately on store identity or availability failure. The host
advertises ready only with a passing current result and a provider with the
park/restore adapter. The controller requires a current capability on a live,
enabled host. The API offers park only for eligible machines, and the dashboard
can consume the eligibility flag once its actions are implemented.

## States and fences

The controller keeps an authoritative cold-storage ledger alongside the machine
row. Cold lifecycle states are independent of observed runtime state. Ordinary
host observations cannot advance or roll back a cold lifecycle phase.

| Inventory state | Current phase | Durable transition |
| --- | --- | --- |
| `stopped` | None | A confirmed stopped machine can enter `parking` when admission commits. |
| `parking` | `park-upload` | A verified archive pin commits and the machine becomes `parked` with local removal pending. A proven abort returns it to `stopped`. |
| `parked`, removal pending | `park-remove` | A matching owned-removal receipt releases the live disk charge and completes park. |
| `parked`, removal complete | None | Restore admission reserves disk and enters `restoring`, or delete enters `deleting`. |
| `restoring` | `restore-publish` | A matching stopped publication receipt commits `stopped` and authorizes archive cleanup. |
| `stopped`, archive cleanup pending | `restore-delete` | A matching archive deletion receipt completes restore and clears the archive charge. |
| `deleting` | `parked-delete` | A matching archive deletion receipt clears the archive charge and removes the machine from active inventory. |
| Deleted | None | A tombstone preserves ownership, creation identity and accepted request results. |

A retrying or blocked operation stays in its current phase and keeps every
charge required by that phase. In-flight phases prevent competing cold actions,
start, power-off, ordinary delete, migration, capture and new access. Normal
stopped lifecycle resumes after restore cleanup. Parked machines remain
parked through host disconnects. They have no ordinary runtime reconciliation
while parked, even when local storage is still present. A cold directive must route
the assignment to the cold worker before ordinary preparation or provider
reconciliation. Omission from a normal assignment list is never deletion authority.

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
lowercase spellings. The host computes the assignment fingerprint using the
existing Apple fingerprint for `{id, template, resources}` and compares it
separately from owner, name and host ID.

Each entry names a case-preserving relative path with ASCII letters, digits,
dots, underscores, hyphens and slash separators. Reject dot components, case
collisions (including directory components), absolute paths and file/directory
collisions. Files are single-link regular files owned by the service account.
Preserve permission bits `0000` through `0777` excluding group/other write
bits. Never import ownership, symlinks, hard links, extended attributes or
special files. Create private directories with mode `0700` and stage files
privately before applying modes. A file's SHA-256 covers its complete logical
contents, with zeroes in sparse gaps. For each data extent, the entry gives the
logical offset and length, stored length, compressed-byte SHA-256 and an object
ordinal. Gaps and trailing sparse regions have no object. Writers may omit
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
aggregate logical file bytes. Reject a disk reservation above 16 TiB at
admission and enforce the remaining archive limits during streaming before
commit. The requested disk GiB is the reservation. `logicalBytes`
sums logical file lengths, including holes and companion files, and
`archiveBytes` sums compressed object lengths plus the exact manifest length.
Neither field is a measurement of filesystem blocks or store billing.

### Apple Linux file mapping

The host adapter maps `storage/` to the owned machine directory under Apple
working storage, `storage/native/` to its uppercase machine UUID subdirectory,
and `assignment/` to the private assignment directory. The v1 file set uses the
following paths and no others. Optional files are included when present or
required by that machine's pinned configuration.

| Archive directory | Files |
| --- | --- |
| `storage/` | Required `canaveral-owner.json`. Optional `apple-prepare.json`, `seed.json`, `cloud-init.iso`. |
| `storage/native/` | Required `disk.img`, `machine.json`, `native-prepared`, `efi.bin`, `identity.bin`. Optional `cloud-init.iso` and the owned `installer.iso` when used by the native definition. |
| `assignment/` | Required `assignment.json`. Include existing `preparation.json`, `ssh-prepared.json`, `access-token.json`, `ssh_host_ed25519_key` and `ssh_host_ed25519_key.pub` when present. Guest access requires the token and complete host key pair. |

Validate the file set in the host adapter in addition to generic format
validation. Reuse assignment and storage fingerprints and verify native UUID,
Linux EFI layout, VM resources, guest MAC, disk logical size, template identity,
and credential/seed bindings against the same assignment. A required file,
unsupported layout or unproven dependency blocks parking before upload. The
owned native installer path must resolve to the archived installer at the same
destination. For a template-supplied installer outside the owned directory,
retain its original pinned same-host artifact and verify the binding before
restore publication. Refuse an unpinned external boot dependency. Hold its
catalogue reference while parked when applicable.

Preserve [Linux guest access](guest-access.md), including the pinned SSH host
key, guest-side authorized keys and service token. The host's external SSH
client identity stays in host configuration and must still match existing key
access. Never archive it or regenerate credentials to mask a mismatch. Preserve
the preparation token binding when the assignment has one. Recreate
`known_hosts` from the saved pin at reconnect. Exclude runtime lock files,
runner PID/launch and stop observations, pending power requests, daemon
credentials, journals and logs. A restored VM has no active boot. Its stopped
proof comes from the restore journal, ownership and closed-handle checks on
the newly published storage.

### Store interface

`ColdStore` uses relative case-sensitive keys and abortable streams.
`put` checks the indicated size and SHA-256 while consuming the stream. It
publishes an immutable complete object or returns an error. Reuse an existing
key only after byte verification, and refuse a different object at that key.
Directory publication stages in the mounted store, synchronizes the file
and directory, and prevents replacing a competing key. An aborted or lost
reply can leave an effect. The journal must reconcile it with a read before
retry. The single host owner serializes writers per archive and never allows
concurrent writers for that namespace.

`get` accepts an optional zero-based `{offset, length}` with positive length
and serves exactly the requested span or fails. The returned `bytes` counts
bytes in the returned stream. `head` returns the complete object's stored
length. Both return `null` only for confirmed absence in the verified store.
A `delete` is idempotent inside the verified namespace and resolves only
after absence is confirmed. `list` returns bounded pages of relative keys
under a prefix and an opaque continuation cursor, with `null` for the
final page. The caller follows every page. An incomplete listing, unknown
store or authorization failure cannot establish absence. The interface does
not infer integrity from HEAD or from an S3 checksum header.

## Controller and host protocol

The existing authenticated `POST /v1/hosts/{host}/heartbeat` carries a top-level
`coldStorage` extension. An updated controller advertises
`{protocolVersion:1,tasks:[],acknowledged:[]}` even before the host opts in.
Only after seeing that version may an updated host send
`{capability,reports}`, where `capability` is `{protocolVersion:1,storeId,ready}`
or `null` if unconfigured. Withholding the extension, sending `null`, losing
liveness or reporting `ready:false` withdraws capability. An opted-in host
can replay already-persisted receipts while the store is down. A task may
begin effects only when its required store and provider are current. The
controller sends tasks only to a negotiated host. Use the existing machine
assignment payload, with `desired: "stopped"`, alongside park upload,
park removal and restore publication tasks. The presence of the cold task or
a retained cold journal excludes ordinary reconciliation. Omit idle parked
machines and archive-deletion-only tasks from normal runtime assignment
delivery. The host must also retain the cold fence while offline.

Each directive, report and acknowledgement has `machineId`, `hostId`,
`requestId`, `generation`, `archiveId`, `storeId`, `assignmentSha256`
and `phase`. The controller allocates a strictly increasing generation per
machine when it accepts a new operation. It persists each phase before
sending it. The host persists the latest generation and phase before effects
and refuses regressions, changed bindings and work from stale authority. A
repeated directive resumes the same journal or replays its saved proof. Phase
advancement within one generation needs the matching controller directive.
The heartbeat accepts at most 64 items per task, report or acknowledgement list.
Drain larger queues in fair batches. A reconnect is insufficient to adopt a
different assignment, store or archive.

Tasks carry `machine` for `park-upload` and an `archive` pin for subsequent
phases. Reports carry `state` of `complete`, `retrying`, `blocked` or `aborted`.
Completion includes the phase-specific proof in the steps below. Failure carries
a bounded `code` and never carries provider output or paths. Authenticate the
host and match the full binding, current phase and pin before accepting a
report. Accept receipts and update state, accounting and events in the same
controller transaction. Echo a completed or aborted report's binding and phase in
`acknowledged` only after that commit, including on an identical replay of a
previously accepted receipt. Replays with changed proof cannot advance state.
A stale or unrelated report cannot change state or capacity. The host keeps
its completion proof until acknowledgement and preserves generation high-water
marks and any still-required fences after acknowledgement. Report phase changes
and recovery outcomes outside the latency-sensitive heartbeat work.

### Park

1. The controller authenticates the caller and checks eligibility, confirmed
   stopped state, host capability, current assignment and that conflicting
   work is closed. It commits `parking`, the generation, machine identity
   and operation UUID before dispatching `park-upload`. Storage stays reserved.
2. The host journals the intent outside the storage tree, verifies current
   assignment authority and takes an exclusive assignment fence followed by the
   provider/native stop lock. Prove stopped execution and closed disk handles
   using [the cold capture and removal rules](power-and-recovery.md). Keep
   ordinary launch, provisioning and access fenced through the handoff, even
   after releasing the native lock or restarting the daemon. Pin regular file
   descriptors and recheck identity, sizes, mtime and ctime under the fence.
   Stream chunks directly from source, holding bounded chunk buffers, without a
   second full working-disk copy. Journal the keys, byte lengths and digests
   before writes. Publish the manifest last. Read back the manifest and every
   data object from the store and verify the compressed and logical hashes and
   the pinned source identity before recording `readBackVerified:true` and the
   `archive` pin in the completion receipt.
3. The controller commits the pin, archive byte charge, `parkedAt` and
   `localRemoval:"pending"`. It then acknowledges upload and issues
   `park-remove`. A successful PUT, completed host upload or lost controller
   reply alone cannot authorize local erasure. If the read-back and removal
   happen across a restart, authority gap or store fault, read and verify
   the entire pinned archive again before starting removal. A previously
   completed removal replays its receipt without erasing anything again.
4. Under the assignment fence, use the existing journaled owned removal and
   native stop/ownership proofs to quarantine and erase local VM storage.
   Use an operation-scoped receipt outside the tree, distinct from permanent
   administrative deletion. Remove the archived private guest-binding payload
   from the local assignment directory by owned, journaled cleanup. Retain the
   minimal ownership/fence and operation proofs outside that payload. A
   completed `park-remove` report includes `manifestSha256` and
   `storageRemoved:true` only after verifying owned removal of both payloads.
   The controller matches the receipt, releases disk and marks
   `localRemoval:"complete"` in one transaction. If an effect is ambiguous,
   retain the charge until a matching durable recovery proof resolves it.

### Restore

1. The controller checks that local removal completed, the same host reports
   the same ready store, and the parked pin and assignment still match. In
   one transaction it reserves working disk under the host and shared-domain
   limits and enters `restoring` with a new generation. It returns
   `cold_restore_capacity` before accepting the intent if the disk does not
   fit. Two simultaneous restore requests cannot reserve twice.
2. On `restore-publish` the host persists the generation, creates private
   staging on the target filesystem of each payload root, verifies the pinned
   manifest, restores sparse files from verified content and verifies the
   complete logical bytes, ownership and provider bindings. Check actual disk
   headroom for chunks and companion metadata before and during staging. Sync
   completed files and directories. No guest starts.
3. Journal the staged directory identities, destination and publish intent
   before renaming. Publish storage without replacement. Publish the verified
   assignment payload under the same fence. The two roots may be on different
   filesystems, so each publication needs a recoverable identity-bound step,
   with ordinary reconciliation blocked until both are durably published.
   Recheck native ownership, run-lock exclusion and closed handles in the final
   paths. The `restore-publish` receipt carries `manifestSha256`,
   `storagePublished:true` and `executionStopped:true`. A lost reply replays
   that receipt and cannot replace a live path.
4. The controller commits `stopped`, with disk still reserved, and acknowledges
   publication before issuing `restore-delete`. Delete the pinned archive by
   the procedure below. The receipt carries `manifestSha256` and
   `archiveDeleted:true`. Its acceptance clears the archive charge and
   completes restore. The next normal lifecycle action uses the restored
   assignment, its original identity and existing access policy.

### Archive deletion

For explicit parked deletion the controller commits `deleting` and issues
`parked-delete` only after completed local removal. A restore issues
`restore-delete` only after durable stopped publication. Under the exclusive
archive journal the host authenticates the store, verifies the complete
binding and freezes the namespace against writes. Journal the sealed exact key
set before starting deletion. Use the pinned manifest's keys and a complete
prefix listing, reconcile every journaled key and abort any owned unfinished
multipart uploads. Delete data first and manifest last. A corrupt or missing
manifest on explicit parked deletion requires positive independent evidence
from the verified namespace and retained write journal before deleting. Never
follow keys from an unverified manifest. Confirm absence of the journaled keys
and complete an empty prefix listing before persisting the deletion receipt.
A lost delete response is reconciled by proving absence on the same store
after a matching pre-delete journal. Missing storage or an empty listing alone
cannot create a receipt. The controller removes a parked machine from active
inventory only after accepting the matching `archiveDeleted:true` receipt
with its `manifestSha256`.

For a definitively unsupported layout or format limit during `park-upload`,
the host may terminate the operation with `state:"aborted"`,
`code:"capability_unsupported"`, `localStorageVerified:true` and
`uncommittedArchiveAbsent:true`. Hold the source fence and verify intact
owned local storage. Abort multipart uploads and prove absence of all
journaled objects and the prefix in the same store. Do this only before any
upload completion receipt has been persisted or sent, while current controller
authority still places the operation in `park-upload`. The abort and cleanup
intent must be journaled before deleting any object so restart cannot complete
the upload concurrently. A matching abort receipt returns the controller to
`stopped` with live disk still reserved. The host can clear its park fence on
acknowledgement. Ambiguous cleanup remains blocked. Never age out a namespace
or let ordinary orphan cleanup inspect the store as working disk.

## Failures and recovery

All retries use the original generation, IDs and namespace. Automatic retry
uses bounded exponential backoff from 1 to 60 seconds for availability
failures. A blocked phase requires operator remediation and positive
reconciliation evidence before the same phase can resume. Retrying a POST
reads its accepted operation, with no reset or second intent. There is no
cancel route or forced capacity release. The last verified copy is never
removed based on an uncertain effect.

| Failure | Durable state and retained data | Recovery |
| --- | --- | --- |
| Crash mid-upload | `parking`. Local source and reservation remain. The journal identifies attempted keys and incomplete multipart uploads. | Reacquire authority and source fence, verify unchanged source and existing keys, and resume under the same IDs. A changed source, conflicting key or unknown ownership requires operator inspection. |
| Store unreachable or mount missing | Current phase and last verified copy remain. Reservations are unchanged. | Retry after successful preflight on the same store. Verify any effect with a lost reply. A changed store or an unresolvable operation needs an operator. |
| Store full or quota exceeded | `parking` is blocked, the original is intact and staged objects belong to the journal. | Operator restores capacity on the same store, then the host resumes after rechecking the journal. |
| Digest mismatch on read-back | Before park commit, keep source and disk charge. During restore, keep the archive pin and disk hold and never publish mismatched staging. | Block automatically. Inspect the store and source where available. Resume only after proving the intended bytes. Never adopt a new digest under the same pin. |
| Crash after controller records parked, before local removal | `parked` with local removal pending. The archive is pinned and working disk is still charged. | Reconcile the controller directive and the removal journal. Reverify archive before beginning local erasure. Finish proven quarantine/removal or replay its receipt. Unexplained disappearance or uncertain identity requires an operator. |
| Crash mid-restore | `restoring`, or `stopped` with cleanup pending if publication committed. Keep archive and restored disk charge until the respective receipts. | Reuse verified staging or clean it only with exact journaled ownership and resume the same generation. Recover each publication step by its recorded identity. An occupied destination or unknown provenance blocks for operator inspection. |
| Working filesystem fills during restore | `restoring` with its archive pin, disk hold and staging journal. | Report `cold_restore_capacity` and retry under the same generation as physical headroom becomes available. |
| Same restore requested twice | Identical UUID returns the existing operation. A new UUID during the existing operation conflicts. | No second reservation, worker or publication. Read the existing request or retry it unchanged. |
| Manifest exists without all objects | Before park commit the original disk remains. After commit the pin remains, and a pending park removal cannot start from this archive. Restore never publishes from an incomplete archive. | Treat it as integrity failure after confirmed absence. An interrupted writer may finish known missing objects only from a reverified source under the same uncommitted journal. A committed incomplete archive needs operator recovery of the pinned bytes. |
| Crash mid-archive-delete | `deleting` or stopped with restore cleanup pending. The sealed journal and archive charge remain. | Reconcile the pre-delete key set against the same verified store, retry known deletions and replay completed proof. Unexplained absence without journal ownership requires an operator. |

## Accounting and orphan upkeep

Count live disk under the same logical GiB placement rules as before park.
Update both the per-host and shared physical-domain reservation queries from
the same cold ledger. Current capacity queries count all nondeleted persistent
rows. Merely marking a machine parked would still charge its disk, and using
the existing permanent deletion row to free it would hide the machine and
block restoration. Reuse the owned-removal primitive with an operation-scoped
journal. Keep the parked machine outside ordinary reconciliation and use a
receipt-backed disk predicate in both ledgers. Cold states do not reserve CPU
or memory. Keep the cold-store byte charge from archive-pin commit to deletion
receipt, separately from all host and domain disk limits. Partial uploads have
no committed archive charge and can still use store quota. A restore holds
both charges until archive cleanup.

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
can park, restore or delete a parked machine they may already stop and delete.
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
even after deletion. Omit credential identifiers, manifest keys, file
paths and free-text provider output. Receipt and request replays do not create
duplicate transition events.

## API and CLI

| Method and route | Contract |
| --- | --- |
| `GET /v1/cold-storage` | Authenticated discovery returning `{"protocolVersion":1}`. |
| `POST /v1/machines/{id}/cold-storage/park` | Start park. |
| `POST /v1/machines/{id}/cold-storage/restore` | Restore on the pinned host. |
| `POST /v1/machines/{id}/cold-storage/delete` | Delete the parked archive. |
| `GET /v1/machines/{id}/cold-storage/requests/{requestId}` | Return the authorized operation status, including from a deletion tombstone. |

POST accepts exactly `{"id":"<request UUID>"}`. Accepted and repeated POSTs
return HTTP 200 with `{id,machineId,action,phase,state,code}`, also returned
by the status GET. Action is `park`, `restore` or `delete`. State is
`pending`, `retrying`, `blocked`, `complete` or `aborted`. Code is `null`
for the pending and complete states and a stable receipt code otherwise. UUIDs are
unique across cold and existing machine lifecycle intents. A different target
or action under an existing visible UUID returns `conflict`. An unaccepted
request has no operation row and can be retried after the refusal condition
clears. Once accepted, repeat the same UUID after an uncertain response.

Updated machine list and detail responses add
`coldStorage: {state,parked}` only during an active cold lifecycle or while
parked. State follows the table (`parking`, `parked`, `restoring`, `stopped`
or `deleting`). `parked` is the shared `ColdParkedRecord` or `null` before
pin commit. Keep the parked record visible until archive cleanup completes.
Preserve the existing `desired` and `observed` runtime vocabulary and use
`coldStorage.state` for the authoritative inventory state when present.
Expose eligible park on `capabilities.park` and suppress guest access and
ordinary lifecycle mutations while fenced. The existing administrative
`/delete` route rejects a cold-fenced assignment with `conflict`.

Use `canaveral park <machine-id> --request-id <uuid>`,
`canaveral restore <machine-id> --request-id <uuid>`,
`canaveral delete-parked <machine-id> --request-id <uuid>` and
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
| `capability_unsupported` | 409 | Upgrade both peers or choose an eligible machine. |
| `conflict` | 409 | Inspect lifecycle or request state. Resolve the conflicting operation first. |
| `cold_storage_unavailable` | 503 | Retry the same ID when the host and verified store are reachable. Automatic retry for accepted work. |
| `cold_storage_full` | 409 | Free store space or raise its quota. Resume the same accepted work. |
| `cold_restore_capacity` | 409 | Retry the same ID later when host and domain working-disk capacity is available. |
| `cold_archive_integrity` | 409 | Inspect and recover the exact pinned bytes. |
| `cold_archive_version_unsupported` | 409 | Use a reader that supports that archive version. |
| `cold_operation_uncertain` | 409 | An effect may have occurred. Inspect the retained journal and recover against the same ID. |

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
its ordinary `not_found`. Updated CLI and SDK clients map that discovery
response, or an unsupported discovery version, to `capability_unsupported`.
The host never acts without controller negotiation and retains its local
fence if the extension disappears. Do not downgrade either component while
it has retained cold state. A legacy daemon cannot interpret cold generation
journals and a legacy controller cannot protect their state or accounting.
Restore or delete retained archives and settle every cold receipt before
downgrading. A version upgrade must preserve unresolved state, journals and
pins.

Once a format ships, later readers must read every shipped version and test
against a committed complete fixture archive for each version. The current
contract fixture exercises manifest validation. Reading bytes from an earlier
version does not guarantee that the guest still boots.

Version 1 excludes cross-host restore, Android devices, iOS simulators,
macOS and Windows guests, live snapshots, automatic expiry, deduplication,
dashboard actions, third-party and off-site stores, and backup guarantees.
API and CLI are the first control surfaces.
