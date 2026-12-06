# Canaveral store

The daemon calls `SqliteStore::create(path, options)` to bootstrap the first
voter in epoch 1, `SqliteStore::open(path, marker)` to reopen any store, and
`SqliteStore::create_empty_member(path, marker)` to stage a joined node.
Creation needs a private, empty directory. An empty member holds its marker
until it receives replication. Reopen never initializes Raft. Reopen waits
for leadership only when the local node is the sole voter. The store has no
peer transport in this slice.

Persist the `StoreMarker` returned by `marker()` atomically and durably before serving.
It contains installation ID, node ID and epoch. Phase 0 markers without
an epoch decode as epoch 1. Phase 0 callers can still pass `OpenOptions`
to `open`, which expects epoch 1. An existing database with a missing marker
can recover its marker after a successful open. An interrupted create with
no Raft membership stays empty on reopen and needs explicit operator recovery.

The store holds an OS lock on the empty `-lock` sidecar until its SQLite
connections close. Keep the database and sidecars on a local filesystem.
Drain callers before invoking `shutdown()`. The file is created with mode
0600 on Unix.

## Disk format

The SQLite application ID identifies Canaveral. Corrupt databases, newer
schemas and unknown Raft formats are refused. Schema 3 upgrades a Phase 0
schema 2 store in place, keeping epoch 1 and adding snapshot storage. The
log and vote use Openraft's serialization under the exact version pin.
Changing the pin requires a checked migration and a bump to `raft_format`.

| Table | Contents |
| --- | --- |
| `identity` | Installation UUID, node UUID, epoch and Raft format |
| `raft_log` | Encoded Raft entries by log position |
| `raft_state` | Vote, applied log ID, applied membership, published snapshot metadata and purge boundary |
| `snapshot_chunks` | Published logical snapshot file, split into bounded chunks |
| `records` | Typed domain rows, including receipts, tombstones, maintenance watermark and pruning state |
| `changes`, `change_bounds` | Retained change records, floor and latest cursor |

Collection queries match the complete encoded scope and page over UUID bytes.
Change reads order integer cursors. Pruning deletes rows inside apply and
`secure_delete=ON` scrubs deleted content from ordinary table pages.
Older WAL frames may retain prior page images until checkpoint and reuse.

## Snapshots and compaction

Format 1 starts with the ASCII magic `CNVSNP01`. A four-byte big-endian
length precedes each JSON frame. The first frame holds the installation ID,
epoch, last applied log ID, committed membership with its log ID, retained
change floor and latest cursor. Record frames follow in encoded-key order,
then change frames in cursor order. A footer contains the total file size
and CRC-64/ECMA-182 over everything preceding the footer as two eight-byte
big-endian integers. Size is limited to 512 MiB and each frame to 32 MiB.
Files are staged privately and copied in chunks of at most 64 KiB.

A dedicated SQLite read transaction fixes the snapshot view while writes
continue. Publication stores the file and Raft metadata in the same writer
transaction. Install verifies the envelope and membership first, and
transactionally replaces domain state, its applied position, and the published
snapshot. The receiver's node ID, epoch, vote and local files stay intact.
Restoring across epochs is a separate recovery operation.

The log backend checks the durable snapshot covers the requested purge
position. Its transaction records that publication together with the purge
boundary and deletes the covered prefix. Openraft selects the prefix and
can keep covered entries for catch-up. `StartupOptions` configures the
triggers and retention. Defaults are 16,384 applied entries or 64 MiB of
applied log since the last snapshot, retaining up to 1,024 covered entries.
As usual, SQLite can reuse freed pages without shrinking the database file.

The writer uses WAL with `synchronous=FULL`, `fullfsync=ON`, and
`checkpoint_fullfsync=ON`. Apply batches commit before client replies.
Linearizable reads use a separate read-only connection after ReadIndex.
SIGKILL tests exercise process-crash recovery. Power-loss durability follows
the filesystem and SQLite sync settings. A phase 1 experiment measured 253
serial proposals/s with apply at NORMAL and vote and log writes at FULL.
Adopting it requires power-loss recovery and exact receipt replay tests, and
proof that compaction retains everything needed to recover an older durable
applied position.

## Replication handoff

The pinned API uses `VoteRequest<Types>` and `VoteResponse<Types>` for votes
and pre-votes. Append uses `AppendEntriesRequest<Types>` and
`AppendResult<Types>`. The latter carries a local conflict hint and can be
projected to the serializable `StreamAppendResult<Types>`. Stream snapshot
bytes separately from `VoteOf<Types>` and `SnapshotMetaOf<Types>` into a
private file. The storage and `NetSnapshot` data type is `std::fs::File`.
Pass a receive file with no live writers. Validate the completed file with
`snapshot::validate` before calling `install_full_snapshot`, compare the
outer metadata with the validated metadata, and enforce Openraft's
vote and log-position preconditions. Openraft can change a vote or truncate
logs before it dispatches the state-machine install.

Guard incoming pre-vote, vote and every append, including heartbeats, before
dispatch. Guard local election and local quorum acknowledgement as well.
Openraft's automatic elections and former-leader startup campaign need
separate controls when introducing reservation-aware campaigning.
`with_raft_state` exposes both `membership_state.committed()` and
`membership_state.effective()`; the snapshot uses applied committed
membership from SQLite. The membership management package will need
`append_membership` with a last-membership-log-ID precondition.

The ignored release-mode test `measure_snapshot_storage` reproduces the
snapshot size, timings, concurrent write latency and compaction measurements.
