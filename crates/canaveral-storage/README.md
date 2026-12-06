# Local volumes

The engine manages a persistent block volume copy in a dedicated local
directory on Linux or macOS. Its private binding uses a raw sparse file.
The exported attachment carries a disk descriptor and, only for a
path-exposed attachment, the canonical path. The Windows build has no local
volume API.

| Interface | Contract |
| --- | --- |
| `LocalVolumes::open`, `recover` | Open an absolute private 0700 directory on a supported local filesystem and return fresh root inventory after recovery. Both take the caller's committed floors. |
| `provision`, `grow` | Create or grow a sparse copy at a block-aligned size. Grow requires a detached copy. Usage reports logical length and allocated 512-byte blocks in bytes. |
| `attach` | Take the exposure (`DescriptorOnly` or `Path`) as part of the request. Commit the new attachment epoch, then record the holder on the data file, before returning the writer capability. Replay returns the receipt without minting another handle. |
| `detach` | Supply the exact attachment on the first attempt. A path exposure also requires the stop attestation for the exact holder. The engine flushes and closes the descriptor, independently locks the file, then durably releases the data file's record before recording detach. A duplicate of the writer descriptor keeps detach unconfirmed. |
| `resolve_detach` | Supply a trusted stop attestation for the recorded volume, copy, generation, epoch and consumer. The engine also requires exclusive access and a successful full flush. |
| `delete` | Record intent and verify detached state, the journal binding and the data file's ownership and fencing record before unlinking. |
| `observe`, `compact` | Observe returns a journaled sample. Compact retires the caller's acknowledged operation-ID prefix and keeps the remaining receipts and generation floors. |
| `Attachment::disk`, `path` | The locked descriptor while the attachment lives. `path` is absent for a descriptor-only attachment. |

Volume, copy, consumer and proof IDs are non-nil UUIDs with a canonical text
form. The caller allocates nonzero generations, attachment epochs and
operation IDs. Allocate operation IDs in an increasing sequence on each root
and only compact a prefix whose replies the caller has reconciled.
A repeated ID returns its recorded outcome. A different request with that ID
is refused. IDs at or below the compaction floor stay retired. At receipt
capacity, compact to admit additional operations. Deleted copy identities
retain a generation floor and count toward the volume limit.

## Contract the daemon must meet

The engine can prove only what this host's disk records. A consistent
restore of the whole root from a backup (journal, root watermark and data
file records together) is indistinguishable from the real past here. The
cluster's committed state is the authority, and the daemon passes it in.

1. **Floors from committed state.** Pass `Floors` to `open` and to every
   call. For each copy placed on this root, `copies` holds the generation
   and attachment epoch of the last engine outcome the cluster committed,
   and `deleted` once the cluster committed that generation's `Deleted`
   outcome. `deleted_volumes` lists volumes whose deletion is committed.
   Floors never name an operation the engine has not answered: commit the
   outcome first, then raise the floor. The engine keeps the highest floors
   it has seen for the life of the `LocalVolumes` value.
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
3. **Exposure mode.** Choose `DescriptorOnly` when the consumer receives
   only the locked descriptor or duplicates of it; the lock then proves that
   no writer remains and a plain detach is enough. Choose `Path` when a
   writer opens the file by name (Firecracker and the Apple helper). Such a
   writer holds no lock, so detach without the holder's stop attestation is
   refused `InvalidProof` and the copy stays held. The engine never returns
   the path of a descriptor-only attachment.
4. **One writer across hosts.** The engine fences writers on this host only.
   Two copies of one volume ID that accept writers at once, on one host or
   several, is placement's responsibility. Neither `Ready` nor a successful
   attach says anything about other copies.
5. **Spawning.** Engine descriptors are close-on-exec, but a fork holds
   duplicates until it executes. Transaction and probe locks are released
   explicitly and are unaffected. A fork that overlaps `detach` can still
   hold the attachment's descriptor for a moment and make detach report
   `Busy`; retry with a new operation ID.

## Recovery

The version 2 `CNVOL02` journal is a checksummed JSON checkpoint with a
bounded receipt table, ownership bindings, the attachment exposure,
generation floors, the last holder, the latest resolution attestation and at
most one pending intent. Three extended attributes keep state outside it:

| Attribute | On | JSON content |
| --- | --- | --- |
| `user.canaveral.root-v2` | the private root | Root ID, the pinned lock file's device and inode, the SHA-256 of the newest checkpoint and the name of its staging file. |
| `user.canaveral.volume-v2` | each data file | The binding nonce, the copy identity and generation, the last holder and the attachment exposure. |
| `user.canaveral.stage-v2` | each staging file | Root ID and the staging file's own device and inode. |

A publication writes and flushes a staging file, flushes the directory,
pins the new checkpoint's digest in the root watermark and flushes again,
renames the staging file over the journal and flushes the directory. Only
then does the engine perform the effect. Linux uses `fsync` for file and
directory flushes. macOS uses `F_FULLFSYNC`.

Recovery accepts only the journal whose digest the watermark pins. It
completes a pinned publication from its staging file. It refuses an older
or missing journal with `JournalBehind` and never starts an initialised root
empty; a root with a journal but no watermark is refused with `Journal`.
It removes staging files whose marker names this root and their own inode,
and reports every other name as unowned. Debris from an interrupted first
initialisation has no pinned root ID and stays unowned.

The data file's record is written and flushed before an attach hands out a
descriptor and is cleared only by a confirmed detach or resolution. When the
journal and the record disagree, recovery takes the more restrictive one: an
interrupted attach or detach writes the hold back to the record, and any
other disagreement is `JournalBehind`, which holds the copy.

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

A durable provision binding can finish sizing on recovery. A pre-binding
file is unowned. Interrupted grow and delete roll forward only with the
durable intent and ownership checks. If an attach intent survives, recovery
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

- The transaction lock file is pinned by device and inode in the root
  watermark and looked up again after locking. If it is removed or replaced,
  every call fails with `PrivateRoot` until an operator repairs the root.
- Delete verifies a descriptor and then unlinks by name. A same-UID process
  can swap the name in between. The engine then finds its inode still linked,
  refuses with `Ownership` and records nothing; the substituted entry it
  unlinked is lost.

## Host adapters

For QEMU, attach `DescriptorOnly` and pass the locked open file description
through the inherited fd set as a writable block device. For Firecracker,
attach with `Path`, expose the verified file inside the jail at the drive
path, and detach with the supervisor's stop proof once the VM and its drive
are closed. The Apple helper needs a separate disk attachment request with a
validated URL and identity for the same locked file; attach with `Path`, keep
the lease across helper reconnect and detach with the stop proof after the
framework has closed the disk. VM cleanup must exclude paths owned by the
volume engine. Encryption would need a format-private binding for a verified
block mapping and its key lifecycle, held under the same attachment lease.
