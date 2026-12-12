# Verified image cache

This host library stages and verifies immutable image revisions on Linux and
macOS. An image belongs to one project and has a SHA-256 digest, a declared
logical length and a media kind. Equal bytes in two projects occupy separate
files. The cache accepts raw disks, kernels, firmware, install media and
opaque blobs. The container runtime owns OCI layers. Convert any approved
QCOW2 import to raw before supplying it to the cache. Raw transfers skip
all-zero chunks when writing. Physical allocation depends on the filesystem.

| Interface | Contract |
| --- | --- |
| `Cache::create`, `Cache::open` | Initialize an empty private directory or recover a marked directory. Either call can resume interrupted initialization before the first watermark. Open returns a host-only recovery inventory. |
| `fetch(id, revision, op, origin, cancellation)` | Reserve capacity and stream the exact project revision. Concurrent requests for the same revision share the transfer and its result. |
| `pin(id, execution, exposure, op)` | Persist the execution's pin before returning a read-only descriptor. Request path exposure explicitly. |
| `unpin(id, execution, op)` | Release the durable pin. Close every path consumer before calling. The descriptor's shared file lock continues to protect live descriptor copies. |
| `collect(id, op, floors)` | Collect one owned image with no pins or open descriptors. Supply the complete local reference set at a current committed-state position. |
| `scrub(id)`, `inspect()` | Scrub re-reads the digest and quarantines mismatches. Inspect returns host-only inventory without changing state. |
| `retire(project, through)` | Retire the reconciled operation-ID prefix for one project. |
| `forget_project(project)` | Drop an empty decommissioned project's retirement floor under the daemon's permanent replay fence. |

Run the synchronous disk methods on a blocking host task. Use positive
operation IDs from a monotonic sequence within each project. Receipts
preserve successful requests until retirement and reject changed intent.
A fetch receipt reports the completed operation. Obtain a pin before
launch, and use a fresh fetch operation if the copy has been collected,
disappeared or been quarantined. Pin replay returns a descriptor while the
matching execution pin remains recorded. A fresh unpin without a corresponding
pin returns `Missing`. A successful unpin replays by its own operation ID.

Keep retirement floors while a project can route operations to this cache.
Before calling `forget_project`, the daemon must hold a durable project tombstone
and exclusive admission fence. Permanently exclude every old operation ID
from this cache, including delayed requests and IDs above the retired prefix.
Drain in-flight work, remove the project's images and retire its receipts.
Never reuse the project UUID. The cache checks that the project holds no
entries, pins, receipts or pending operations.

Cancellation and the publication claim compete immediately before the cache
sets the Ready checkpoint watermark. It has already flushed the candidate
checkpoint at that point. A cancellation that wins publishes no image. A
cancellation after the claim leaves publication running and waiters receive
its result. Dropping a waiter requests cancellation through the same claim.

## Bounds

| Limit | Shared default | Per-project default |
| --- | ---: | ---: |
| Bytes per fetch | 16 GiB | Applies per fetch |
| Logical bytes in entries and reserved downloads, including quarantine | 64 GiB | 32 GiB |
| Entries including reserved downloads | 1,024 | 512 |
| Concurrent origin transfers | 4 | 2 |
| Deadline for opening and consuming an origin | 30 minutes | Applies per transfer |
| Durable execution pins | 4,096 | 2,048 |
| Receipt cells including pending operation IDs and unpin reservations | 4,096 | 2,048 |
| Retirement floors | 4,096 | One per project |

Both ceilings apply when a pool has a shared and per-project budget. Every
durable pin reserves its own unpin receipt cell. Releasing it converts that
reservation into a receipt even when both pools are full. Inspect reports
per-project logical bytes, entries, transfers, pins, receipts, pending receipt
cells and retirement floors.

The configured ceilings are 4,096 entries, 32 transfers, 24 hours per
transfer and 16,384 each for pins, receipt cells and retirement floors. The
checkpoint is limited to 16 MiB and the root scan to 32,768 names. Capacity
pressure returns a refusal. Collection always requires a caller-supplied floor.
A host should enforce a physical storage budget because logical image bytes
exclude journal, directory and foreign file overhead. The cache holds a
preallocated 16 MiB metadata reserve for recovery, collection and unpinning.

## Recovery

`CNVIMG02` prefixes a bounded, strictly decoded JSON checkpoint. Open refuses
`CNVIMG01` roots. The checkpoint records ownership bindings, download and
publication intents, pins, collection intent, the collection frontier and
per-project receipts. Published names come from project UUID and digest.
Independent UUIDs name owned staging files. Each owned file carries a marker
with the cache root ID, its nonce, device and inode. The root watermark binds
the root and lock identities and pins the SHA-256 of the current checkpoint
plus its staging name. A durable initialization marker binds first creation
to the directory inode before creating the lock file. One cache holds the
root's process lock.

Each checkpoint write flushes the staged file and directory, updates and
flushes the watermark, renames the checkpoint and flushes the directory.
Linux uses fsync. macOS uses F_FULLFSYNC. A verified blob receives a
durable publication intent before the no-replace rename. On recovery a
pinned checkpoint can complete from its owned staging file. An older or
missing checkpoint without its pinned staging file produces `JournalBehind`.

Recovery rechecks a bound Ready file before completing publication. It
reclaims provably abandoned staging files before writing the recovery
checkpoint. Reserve restoration can also reclaim an unmarked private file
at the root's reserved staging name. Recovery, collection and unpinning can
release the metadata reserve and retry a failed allocation or write once. Flush failures are
returned without retry. The cache restores the reserve when space permits.
If recovery finishes and the reserve cannot be reallocated, the cache opens
in degraded mode. A required recovery checkpoint that cannot allocate
space returns `DiskFull` from open. A new fetch makes one attempt to restore
the reserve and returns `DiskFull` if space is still unavailable. Collection
and unpinning can still proceed and attempt to restore the reserve. `DiskFull`
reports known space exhaustion. `RecoveryRequired` fences an open root when an intent
remains unresolved or a checkpoint outcome is uncertain. Drop the cache and
call `open` to reconcile it before resuming work.

A pending collection with an absent name records completion and its receipt.
With a present name it requires a new call with current floors before unlinking.
Journal pins survive restart even if the caller received no descriptor. The
first pin after restart checks the content. Reverification holds a shared file
lock and rechecks the binding and file stamp before recording the result.

Scrub records the quarantine destination, then withdraws the published path
with an ownership-checked no-replace rename. Inspect reports the execution IDs
holding the image. Existing descriptors retain access to their inode. The
daemon must stop or reconcile those executions before releasing their pins.
A fresh fetch can repair a referenced quarantined image after all pins and
descriptors are released. It removes the owned quarantined file under an
exclusive lock and keeps a quarantine record until verified publication
completes. An unexpected file at the quarantine destination is preserved.
The root holds for recovery while that name blocks the intended rename.

| Observation | Recovery decision |
| --- | --- |
| Verified | Owned bytes checked in this process and the file metadata still matches. |
| Unverified | Owned file is present and awaits a digest check. |
| Staging | An owned temporary file was observed. Open reclaims it if it did not complete publication. |
| Missing | A recorded image's name is absent. A fresh fetch can replace a missing unpinned copy. |
| Unowned | The cache cannot prove ownership. It reports the name without adopting or deleting it. |
| Quarantined | A digest or length check failed. The cache retains accounting and pins and refuses use. |

A restore that rolls back the entire filesystem, including the root
watermark, can be internally consistent. The daemon must reconcile committed
references and running executions before collecting against a restored root.

## Host contract and trust

The node-local origin implements `Origin::open(ImageId, Revision)`. It
receives the project on every request and must release its work when the
future or stream is dropped. It must return EOF immediately after the declared
size. The one-byte oversize probe shares the transfer deadline. The cache
checks the streamed bytes and hashes the flushed staged file before
publication. The catalogue and queue resolver must authenticate the project,
authorize the source, resolve an immutable revision and check driver and
architecture compatibility. Raw bytes supply no source or platform
attestation. Collection floors come from current committed state and include
live execution references. Serialize reference removal and additions with
collection admission through the daemon.

Use a 0700 root owned by the service account and a local filesystem with
ownership, extended attributes and advisory locks. Linux accepts ext2/3/4,
XFS and Btrfs. macOS accepts APFS and HFS+ mounts that enforce ownership.
The cache checks directory and file identities using no-follow,
descriptor-relative operations. It refuses hard links and macOS extended
ACLs and checks ancestor control on create, open and path exposure. The
service UID and administrators control the root. Processes running with
those privileges are outside this boundary. Host inventory and aggregate
quotas belong to the daemon. Serve tenant requests through project authorization.

Keep a pin while a VM driver uses an image. Give the driver the descriptor
or request path exposure for a read-only consumer that opens by name. A
volume engine can take a verified pinned raw input, copy or reflink the
bytes into its own sparse staging file, size it under its volume budget, and
publish it under its own durable binding. The destination must be
independently writable. A hard link would let writes change the cached
image. Local encryption at rest belongs below the file-descriptor seam.

The fixture feature `testing` provides in-memory and directory origins.
`testing-http` adds a loopback-only HTTP fixture using Tokio. The cache is
rebuildable from its origin. Origin durability and distribution belong to
the deployment's storage layer.
