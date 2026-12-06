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
| `Cache::create`, `Cache::open` | Initialize an empty private directory or recover an initialized directory. Open returns a host-only recovery inventory. One cache holds the root's process lock. |
| `fetch(id, revision, op, origin, cancellation)` | Reserve capacity and stream the exact project revision. Concurrent requests for the same revision share the transfer and its result. |
| `pin(id, execution, exposure, op)` | Persist the execution's pin before returning a read-only descriptor. Request path exposure explicitly. |
| `unpin(id, execution, op)` | Release the durable pin. Close every path consumer before calling. The descriptor's shared file lock continues to protect live descriptor copies. |
| `collect(id, op, floors)` | Collect one owned image with no pins or open descriptors. Supply the complete local reference set at a current committed-state position. |
| `scrub(id)`, `inspect()` | Scrub re-reads the digest and quarantines mismatches. Inspect returns host-only inventory without changing state. |
| `retire(project, through)` | Retire the reconciled operation-ID prefix for one project. |

Run the synchronous disk methods on a blocking host task. Use positive
operation IDs from a monotonic sequence within each project.
Receipts preserve successful requests until retirement and reject changed
intent. A fetch receipt reports the completed operation. Obtain a pin
before launch, and use a fresh fetch operation if the copy has been collected
or disappeared. Pin replay returns a descriptor only while the matching
execution pin remains recorded. A failed transfer can be retried. Cancellation
or dropping a waiter cancels the shared download before the durable publication
decision. After that decision the remaining waiters receive its outcome.

## Bounds

| Limit | Default |
| --- | ---: |
| Bytes per fetch | 16 GiB |
| Logical bytes in entries and reserved downloads, including quarantine | 64 GiB |
| Entries including reserved downloads | 1,024 |
| Concurrent origin transfers | 4 |
| Deadline for opening and consuming an origin | 30 minutes |
| Durable execution pins | 4,096 |
| Receipt cells, including pending operation IDs and per-project retirement floors | 4,096 |

The configured ceilings are 4,096 entries, 32 transfers, 24 hours per
transfer and 16,384 each for pins and receipt cells. The checkpoint is limited
to 16 MiB and the root scan to 32,768 names. Capacity pressure returns a
refusal. It never schedules collection. A host should also enforce a
physical storage budget for the filesystem because logical image bytes
exclude journal, directory and foreign file overhead.

## Recovery

`CNVIMG01` prefixes a bounded JSON checkpoint. The checkpoint records
ownership bindings, download and publication intents, pins, collection
intent, the collection frontier and per-project receipts. Published names
come from project UUID and digest. Independent UUIDs name owned staging
files. Each owned file carries a marker with the cache root ID, its nonce,
device and inode. The root watermark binds the root and lock identities and
pins the SHA-256 of the current checkpoint plus its staging name.

Each checkpoint write flushes the staged file and directory, updates and
flushes the watermark, renames the checkpoint and flushes the directory.
Linux uses fsync. macOS uses F_FULLFSYNC. A verified blob receives a
durable publication intent before the no-replace rename. On recovery a
pinned checkpoint can complete from its owned staging file. An older or
missing checkpoint without its pinned staging file produces `JournalBehind`.

An unfinished download is discarded. Recovery completes a durable verified
publication from its bound file after rechecking the bytes. A pending
collection with an absent name records completion. With a present name it
requires a new call with current floors before unlinking. Journal pins survive
restart even if no descriptor was delivered. The first pin after a restart
checks the content again.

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
future or stream is dropped. The cache checks declared size and SHA-256 before
publication and bounds the transfer even if the source stalls. The catalogue
and queue resolver must authenticate the project, authorize the source,
resolve an immutable revision and check driver and architecture compatibility.
Raw bytes supply no source or platform attestation. Collection floors come
from current committed state and include live execution references. Serialize
reference removal and additions with collection admission through the daemon.

Use a 0700 root owned by the service account and a local filesystem with
ownership, extended attributes and advisory locks. Linux accepts ext2/3/4,
XFS and Btrfs. macOS accepts APFS and HFS+ mounts that enforce ownership.
The cache checks directory and file identities using no-follow,
descriptor-relative operations. It refuses hard links and macOS extended
ACLs and checks ancestor control for path exposure. The service UID and
administrators control the root. Processes running with those privileges
are outside this boundary. Host inventory and aggregate quotas belong to
the daemon. Serve tenant requests through project authorization.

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
