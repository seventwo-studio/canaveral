# Local volumes

The engine manages a persistent block volume copy in a dedicated local
directory on Linux or macOS. Its private binding uses a raw sparse file.
The exported attachment carries a disk descriptor and, only for a
path-exposed attachment, the canonical path. The Windows build has no local
volume API.

| Interface | Contract |
| --- | --- |
| `LocalVolumes::open`, `recover` | Open an absolute private 0700 directory on a supported local filesystem and return fresh root inventory after recovery. Path ancestors must be owned by root or the engine user and must have group and other write permissions disabled. Both take the caller's committed floors. |
| `provision`, `grow` | Create or grow a sparse copy at a block-aligned size. Grow requires a detached copy. Usage reports logical length and allocated 512-byte blocks in bytes. |
| `attach` | Take the exposure (`Descriptor(Confinement)` or `Path`) as part of the request. The epoch must be greater than the copy's current epoch, which the provision sets, or the attach is refused `Stale`. Commit the new attachment epoch, then record the holder on the data file, before returning the writer capability. Replay returns the receipt without minting another handle. |
| `detach` | Supply the exact attachment on the first attempt. A path exposure also requires the stop attestation for the exact holder. The engine flushes and closes the descriptor, independently locks the file, then durably releases the data file's record before recording detach. A duplicate of the writer descriptor keeps detach unconfirmed. |
| `resolve_detach` | Supply a trusted stop attestation for the recorded volume, copy, generation, epoch and consumer. The engine also requires exclusive access and a successful full flush. |
| `delete` | Record intent and verify detached state, the journal binding and the data file's ownership and fencing record before unlinking. |
| `observe`, `compact` | Observe takes a fresh sample without writing the journal or using the operation ID. It returns `Error::Busy` if an interrupted publication or intent needs recovery. Compact retires the caller's acknowledged operation-ID prefix and keeps the remaining receipts and generation floors. |
| `Attachment::disk`, `path` | The locked regular-file descriptor carries `O_NONBLOCK`. `path` is absent for a descriptor attachment. |
| Outcomes | `Provisioned`, `Attached`, `Detached`, `Grown`, `Resolved` and `Deleted` carry the `CopyFloor` to commit. `Refused`, `Observed` and `Compacted` carry none. A replay returns the same floor. |

Volume, copy, consumer and proof IDs are non-nil UUIDs with a canonical text
form. The caller allocates nonzero generations, attachment epochs and
operation IDs. Allocate operation IDs in an increasing sequence on each root
and only compact a prefix whose replies the caller has reconciled.
A repeated mutation ID returns its recorded outcome. A different mutation with that ID
is refused. IDs at or below the compaction floor stay retired. At receipt
capacity, compact to admit additional operations. Deleted copy identities
retain a generation floor and count toward the volume limit.

## Contract the daemon must meet

The engine can prove only what this host's disk records. A consistent
restore of the whole root from a backup (journal, root watermark and data
file records together) is indistinguishable from the real past here. The
cluster's committed state is the authority, and the daemon passes it in.

1. **Floors from committed state.** Pass `Floors` to `open` and to every
   call. Build them with `Floors::committed` from the `CopyFloor` values
   the engine issued in successful outcomes the cluster committed, and the
   volumes whose deletion it committed. Only an issued floor is ever
   committed: never derive one from a request, from a refusal or from an
   operation the engine has not answered. A request epoch is not a floor;
   a grow at a higher request epoch leaves the copy's epoch where it was,
   and a floor taken from it would refuse the whole root. Use
   `Floors::unplaced()` only for a root the cluster has never placed a copy
   on. Every attach raises the copy's epoch, so each committed attach
   raises its floor above any earlier state of the root. The engine keeps
   the highest floors it has seen for the life of the `LocalVolumes` value.
   - A root that is behind its floors (a floored copy missing or at an older
     generation or epoch, a committed delete not applied, a live copy of a
     deleted volume) fails every call with `Error::JournalBehind` before
     recovery repeats any effect. Hold the whole root; do not reinitialise
     it.
   - A request below a copy floor, or for a deleted volume, is refused
     `Stale`. `observe` is exempt.
2. **Stop proofs.** `StopAttestation` names a proof ID and the exact
   stopped identity. The daemon authenticates it and guarantees that the
   execution can neither keep nor reopen a writer. The engine checks its
   scope and records it. The journal keeps only the latest attestation per
   copy, by design: earlier ones stay in their receipts until compaction,
   and the lasting record of stop proofs belongs to the cluster.
3. **Exposure and confinement.** A descriptor names its file:
   `F_GETPATH` on macOS and `/proc/self/fd` on Linux let any holder reopen
   it without the engine's lock, and such a writer is invisible to detach.
   `Exposure::Descriptor` is therefore a declaration that the consumer
   cannot reopen the file, with its reason:
   - `Confinement::OtherUser`: the consumer runs as a different,
     unprivileged UID. The root is 0700 and the file 0600, so that user can
     neither traverse to the path nor open the `/proc` link. It must not
     share the engine's UID or hold `CAP_DAC_OVERRIDE` or root.
   - `Confinement::Sandbox`: the consumer runs as the engine's UID in a
     sandbox that denies every path into the root, including
     `/proc/self/fd` on Linux.

   The lock then proves that no writer remains and a plain detach is
   enough; an optional stop attestation is checked and recorded. Every
   other consumer, including any that opens the file by name (Firecracker
   and the Apple helper), attaches with `Path`. Detach without the holder's
   stop attestation is then refused `InvalidProof` and the copy stays held.
   The engine cannot verify the declaration; the daemon is accountable for
   it. The engine records it in the journal and the data file and never
   returns the path of a descriptor attachment.
4. **One writer across hosts.** The engine fences writers on this host only.
   Two copies of one volume ID that accept writers at once, on one host or
   several, is placement's responsibility. Neither `Ready` nor a successful
   attach says anything about other copies.
5. **Spawning.** Engine descriptors are close-on-exec, but a fork holds
   duplicates until it executes. Transaction and probe locks are released
   explicitly and are unaffected. A fork that overlaps `detach` can still
   hold the attachment's descriptor for a moment and make detach report
   `Busy`. That detach has already closed the original attachment handle.
   Once the consumer and any inherited writer descriptors are gone, call
   `resolve_detach` with a fresh operation ID and a trusted stop attestation
   for that holder. Resolution still requires the exclusive lock.

## Recovery

The version 3 `CNVOL03` journal is a checksummed JSON checkpoint with a
bounded receipt table, ownership bindings, the attachment exposure,
generation floors, the last holder, the latest resolution attestation and at
most one pending intent. Three extended attributes keep state outside it:

| Attribute | On | JSON content |
| --- | --- | --- |
| `user.canaveral.root-v2` | the private root | Root ID, the pinned lock file's device and inode, the SHA-256 of the newest checkpoint and the name of its staging file. |
| `user.canaveral.volume-v3` | each data file | The binding nonce, the copy identity and generation, the last holder and the attachment exposure with its confinement. |
| `user.canaveral.stage-v2` | staging files, their promoted volume files, and the headroom file | Root ID and the file's own device and inode. |

A publication writes and flushes a staging file, flushes the directory,
pins the new checkpoint's digest in the root watermark and flushes again,
renames the staging file over the journal and flushes the directory. Only
then does the engine perform the effect. Linux uses `fsync` for file and
directory flushes. macOS uses `F_FULLFSYNC`.
If a flush fails, the operation returns the I/O error. The engine never
retries a flush to complete a failed publication. If the running engine
already updated the watermark, it verifies the surviving checkpoint and
writes a fresh staging file before acting on it.

Recovery accepts only the journal whose digest the watermark pins. It
completes a pinned publication from its staging file. It refuses an older
or missing journal with `JournalBehind` and never starts an initialised root
empty: a root with neither journal nor watermark whose directory still
holds a data file with a volume record is refused `JournalBehind` and left
as it is. A root with a journal but no watermark is refused with `Journal`.
If writing a new staging file's marker fails, the engine removes that file
by name only while the name still resolves to the inode it created, so
failed publications cannot fill the directory.
It removes staging files whose marker names this root and their own inode,
and reports every other name as unowned. Debris from an interrupted first
initialisation has no pinned root ID and stays unowned.

The data file's record is written and flushed before an attach hands out a
descriptor and is cleared only by a confirmed detach or resolution. When the
journal and the record disagree, recovery takes the more restrictive one: an
interrupted attach or detach writes the hold back to the record, and any
other disagreement is `JournalBehind`, which holds the copy.
A detach that encounters a data flush error closes its handle and returns
the I/O error. The copy stays held, and a later resolution requires explicit
stop proof. A successful subsequent flush cannot establish whether the
failed writeback lost guest data.

| Observation | Recovery decision |
| --- | --- |
| Ready | Ownership and the data file's record match, and the journal confirms detach. |
| AttachedLive | A conflicting lock is present. The journal's holder, when known, is reported. |
| AttachedUncertain | The journal records a holder and the lock is free. Keep the copy fenced. |
| JournalBehind | The data file's record disagrees with the journal. Hold the copy and refuse every change until an operator repairs it. |
| Missing | A current binding has no data file. |
| OwnershipMismatch | File type, owner, mode, ACL, link count, device, inode, ownership record or expected length differs. |
| Unowned | The directory entry has no current binding. Report it without adopting or deleting it. |
| Deleted | The durable delete completed and the generation floor remains. |

A provision intent records a nonce before the file is created. The engine
marks and flushes the file under a staging name before publishing it under
the copy's name. Recovery can finish sizing a private file whose volume
record matches the intent, including its nonce. Recovery leaves files it
cannot verify as unowned. Interrupted grow and delete roll forward only with
the durable intent and ownership checks. If an attach intent survives, recovery
treats the holder as recorded even when the descriptor was never delivered.
Interrupted detach and resolution retain the holder. A stopped execution
needs an explicit attestation with a proof ID and its exact recorded identity.
Absence of a process or lock alone leaves the copy held.

The engine refuses a provision that would leave the root without room to
scan, so the directory limit cannot make a root unrecoverable through the
engine's own entries.

## Filesystem and threat model

The root must be on a local filesystem with advisory locks per open file
description, user extended attributes and durable directory renames. Linux
accepts ext2/3/4, XFS and Btrfs and refuses everything else, including NFS,
SMB, FUSE, 9p, FAT, exFAT, tmpfs and overlay mounts. macOS accepts local APFS
and HFS+ mounts that enforce ownership. A failed `fstatfs` refuses the root.

The private root is owned and controlled by the engine's service identity.
Processes with the same UID and administrators can tamper with private state;
the checks below detect mistakes and most substitutions, not a hostile
same-UID process. Keep the journal and volume directory together. On Linux,
owner-only mode masks POSIX ACL grants to other users. On macOS the engine
rejects extended ACLs through a descriptor-relative Darwin check.

- Volume lengths are sparse and can overcommit the filesystem. Placement
  and disk budgets are the daemon's responsibility. The engine preallocates
  a private headroom file sized for a maximum checkpoint plus filesystem
  metadata. On ENOSPC, detach, resolution, delete, compaction and recovery
  can release it to retry a failed allocation or write. The engine replenishes the
  reserve when space permits and requires it before admitting new provision,
  grow or attach effects. Concurrent writers, quotas and snapshots can still
  prevent the freed space from being available.
- The transaction lock file is pinned by device and inode in the root
  watermark and looked up again after locking. If it is removed or replaced,
  every call fails with `PrivateRoot` until an operator repairs the root.
- Delete verifies a descriptor and then unlinks by name. A same-UID process
  can swap the name in between. The engine then finds its inode still linked,
  refuses with `Ownership` and records nothing; the substituted entry it
  unlinked is lost.

## Host adapters

For QEMU, the daemon runs QEMU as a dedicated unprivileged user (attach
`Descriptor(Confinement::OtherUser)`) or inside a sandbox that denies the
root and `/proc/self/fd` (attach `Descriptor(Confinement::Sandbox)`), and
passes the locked open file description through the inherited fd set as a
writable block device. QEMU must not receive the path. When the daemon can
guarantee neither, it attaches with `Path` and detaches with a stop proof
once QEMU has exited. For Firecracker,
attach with `Path` and bind-mount the verified file inside the jail at the
drive path. A hard link violates the engine's single-link ownership check.
Detach with the supervisor's stop proof once the VM and its drive
are closed. The Apple helper needs a separate disk attachment request with a
validated URL and identity for the same locked file; attach with `Path`, keep
the lease across helper reconnect and detach with the stop proof after the
framework has closed the disk. VM cleanup must exclude paths owned by the
volume engine. Encryption would need a format-private binding for a verified
block mapping and its key lifecycle, held under the same attachment lease.
