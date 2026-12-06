# Local volumes

The engine manages a persistent block volume copy in a dedicated local
directory on Linux or macOS. Its private binding uses a raw sparse file.
The exported attachment carries only a disk descriptor and its canonical
path. The Windows build has no local volume API.

| Interface | Contract |
| --- | --- |
| `LocalVolumes::open`, `recover` | Open an absolute private 0700 directory and return fresh root inventory after recovery. |
| `provision`, `grow` | Create or grow a sparse copy at a block-aligned size. Grow requires a detached copy. Usage reports logical length and allocated 512-byte blocks in bytes. |
| `attach` | Commit a new attachment epoch before returning the writer capability. Replay returns the receipt without minting another handle. |
| `detach` | Supply the exact attachment on the first attempt. The engine flushes and closes it, then independently locks and flushes the file before recording detach. A duplicate of the writer descriptor keeps detach unconfirmed. |
| `resolve_detach` | Supply a trusted stop attestation for the recorded volume, copy, generation, epoch and consumer. The engine also requires exclusive access and a successful full flush. |
| `delete` | Record intent and verify detached state, the journal binding and the on-disk ownership marker before unlinking. |
| `observe`, `compact` | Observe returns a journaled sample. Compact retires the caller's acknowledged operation-ID prefix and keeps the remaining receipts and generation floors. |

Volume, copy, consumer and proof IDs are non-nil UUIDs with a canonical text
form. The caller allocates nonzero generations, attachment epochs and
operation IDs. Allocate operation IDs in an increasing sequence on each root
and only compact a prefix whose replies the caller has reconciled.
A repeated ID returns its recorded outcome. A different request with that ID
is refused. IDs at or below the compaction floor stay retired. At receipt
capacity, compact to admit additional operations. Deleted copy identities
retain a generation floor and count toward the volume limit.

## Recovery

The version 1 `CNVOL01` journal is a checksummed JSON checkpoint with a
bounded receipt table, ownership bindings, generation floors, the last holder,
the last resolution attestation and at most one pending intent. Every publication flushes its staging file,
renames it over the journal and flushes the directory. Linux uses `fsync`
for file flushes. macOS uses `F_FULLFSYNC`. The current checkpoint replaces
the preceding checkpoint. Abandoned staging files are unowned inventory.
The engine fails policy checks against the configured size, receipt, volume
and directory limits. Operators can remove independently verified staging
debris to restore headroom if repeated interrupted publications fill a root.

| Observation | Recovery decision |
| --- | --- |
| Ready | Ownership matches and the journal confirms detach. |
| AttachedLive | A conflicting lock is present. The journal's holder, when known, is reported. |
| AttachedUncertain | The journal records a holder and the lock is free. Keep the copy fenced. |
| Missing | A current binding has no data file. |
| OwnershipMismatch | File type, owner, mode, ACL, link count, device, inode, durable marker or expected length differs. |
| Unowned | The directory entry has no current binding. Report it without adopting or deleting it. |
| Deleted | The durable delete completed and the generation floor remains. |

A durable provision binding can finish sizing on recovery. A pre-binding
file is unowned. Interrupted grow and delete roll forward only with the
durable intent and ownership checks. If an attach intent survives, recovery
treats the holder as recorded even when the descriptor was never delivered.
Interrupted detach and resolution retain the holder. A stopped execution
needs an explicit attestation with a proof ID and its exact recorded identity.
The caller is responsible for authenticating that proof and ensuring the
execution cannot retain or reopen a writer. Absence of a process or lock
alone leaves the copy held.

Use a filesystem that supports local advisory locks, extended attributes and
durable directory renames. The private root is owned and controlled by the
engine's service identity. Processes with the same UID and administrators can
tamper with private state. Keep the journal and volume directory together.
On Linux, owner-only mode masks POSIX ACL grants to other users. On macOS
the engine rejects extended ACLs through a descriptor-relative Darwin check.

## Host adapters

For QEMU, pass the locked open file description through the inherited fd set
and add a writable block device for it. For Firecracker, expose the verified
file inside the jail at the drive path while a supervisor retains the lease
until stop and drive closure are proven. The Apple helper needs a separate
disk attachment request with a validated URL and identity for the same
locked file. Its owner must hold the lease across helper reconnect and
confirm framework disk closure before detach. VM cleanup must exclude paths
owned by the volume engine. Encryption would need a format-private binding
for a verified block mapping and its key lifecycle, held under the same
attachment lease.
