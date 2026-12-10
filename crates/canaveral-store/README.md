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
can recover its marker after a successful open. `open` returns
`BootstrapPending` if first-voter creation stopped after the identity commit
and before membership applied. Retry `create` with the original options to
resume the bootstrap and reuse the stored IDs. An empty database file left
before the identity commit still requires explicit recovery.

The store holds an OS lock on the empty `-lock` sidecar until its SQLite
connections close. Keep the database and sidecars on a local filesystem.
Drain callers before invoking `shutdown()`. The file is created with mode
0600 on Unix.

## Disk format

The SQLite application ID identifies Canaveral. The store uses SQLite schema 10
and Raft format 7. Stores from earlier unreleased builds are rejected at open.
Recreate the store in a fresh state directory. New stores still initialize
the epoch, snapshot storage, bootstrap flag and snapshot size fields added
in schema 3 and 4, and schemas 6, 7, 8 and 9 still record Raft formats 3, 4, 5
and 6 before schema 10 moves it to format 7.

| Table | Contents |
| --- | --- |
| `identity` | Installation UUID, node UUID, epoch, Raft format and bootstrap flag |
| `raft_log` | Encoded Raft entries by log position |
| `raft_state` | Vote, applied log ID, applied membership, published snapshot metadata and size, and purge boundary |
| `snapshot_chunks` | Published logical snapshot file, split into bounded chunks |
| `records` | Typed domain rows, including receipts, tombstones, maintenance watermark and pruning state |
| `changes`, `change_bounds` | Retained change records, floor and latest cursor |

The log and vote use Openraft's serialization under the exact version pin.
Changing that pin requires a checked migration of the persisted values and a
bump to `raft_format`. Schema 2 introduced that field. The foundation and
cluster prototypes both used Raft format 2 with different persisted values.
Raft format 3 identifies the combined format, which carries first-owner setup
state, recorded outcomes and changes, and cluster commands and records.
Raft format 4 adds placement holds, assignment commands, the scheduler
receipt queue, node tenancy and workload metadata on assignment records.
Raft format 5 stores failover provenance on each reservation and applies
the limit of 1,024 ordinary reservations per node, from which failover claims
are exempt, so an assignment that format 4 accepted can be rejected; its
rejection code is new in outcome version 1. Raft format 6 adds ephemeral
requests, leases, quotas, policies, the fair queue indexes and the
replicated logical clock. Raft format 7 adds lease-key records, bound to
the request generation, and one-time key claim receipts. Voter data carries the node ID and an optional
address list.

Exact record lookups and pruning use the complete encoded key. Collection
queries match the complete encoded scope and page over UUID bytes. Retained
changes page over integer cursors.

Pruning deletes the row inside the apply transaction. SQLite
`secure_delete=ON` scrubs deleted content from ordinary table pages.
Older WAL frames may retain prior page images until checkpoint and reuse.

## Snapshots and compaction

New snapshots start with `CNVSNP05`. Format 3 added the failover
provenance of each reservation, format 4 carries the ephemeral queue,
leases and replicated clock of Raft format 6, and format 5 carries the lease
keys of Raft format 7; the store refuses format 4 and earlier images rather
than installing them. Each JSON frame has an eight-byte
big-endian length. The header holds the installation ID, epoch, last applied
log ID, committed membership with its log ID, retained change floor, latest
cursor and number of record frames. Records follow in encoded-key order and
changes in cursor order. The footer holds the total file length and the
CRC-64/ECMA-182 of the preceding bytes as eight-byte big-endian integers.
The store requires format 4 and its record count, and refuses an image whose
capacity ledger holds more than 1,024 ordinary reservations, counted by
stored provenance, or a reservation marked as a failover claim that is not
permanent and non-preemptible, or that borrows without being one. Files are staged privately
and copied in chunks of at most 64 KiB.

Local builds stream to disk without the receiver's size limits. Receivers
default to 512 MiB per file and 32 MiB per frame. `health()` reports the
latest published size, configured total install limit and whether the
published size has reached 80% of that limit. Before growing past either
ceiling, raise it with `set_snapshot_limits` on every receiving store and
provision the disk and memory needed to receive and decode the image.
Limits are held in memory. The daemon applies its configured
`snapshot_total_bytes` and `snapshot_frame_bytes` on every start.

A dedicated SQLite read transaction fixes the snapshot view while writes
continue. Publication stores the file and Raft metadata in the same writer
transaction. Install validates the header, checksum and whole body before
opening its write transaction. It then replaces domain state, its applied
position and the published snapshot atomically. The receiver's node ID,
epoch, vote and local files stay intact.
Restoring across epochs is a separate recovery operation.

The stored snapshot can roughly double the database size because it copies
the domain state. Each `get_current_snapshot` call reconstructs a private
file from SQLite chunks and rechecks its checksum. Reusing an open file
descriptor would share its seek position across transfers. Serving without
the copy would need a way to give each transfer an independent reader and
keep the corresponding published image alive.

The log backend checks the durable snapshot covers the requested purge
position. Its transaction records the purge boundary and deletes the covered
prefix. Openraft selects the prefix and
can keep covered entries for catch-up. `StartupOptions` configures the
triggers and retention. Defaults are 16,384 applied entries or 64 MiB of
applied log since the last snapshot, retaining up to 1,024 covered entries.
As usual, SQLite can reuse freed pages without shrinking the database file.
The byte monitor uses a read connection and retries after a failed probe.
Optional snapshot builds run outside Openraft's worker. After an I/O failure
they retry with exponential backoff from 5 seconds to 2 minutes. Store health
reports consecutive build failures and the last durable snapshot index. Both
are available via the daemon's local status. Shutdown signals the builder to
stop at frame or copy-chunk boundaries. Openraft's forced startup builder
still reports I/O errors to Raft.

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
The replication code lives inside `canaveral-store`; its validator is
crate-private. Pass a receive file with no live writers. Validate the completed file with
`snapshot::validate(file, marker, limits)` before calling
`install_full_snapshot`. Use the receiver's configured limits and screen the
total byte count during the transfer. Compare outer metadata with the
validated header and enforce Openraft's vote and log-position preconditions.
Openraft can change a vote or truncate logs before it dispatches install.
Keep append durable before its flush callback so the applied watermark
cannot get ahead of durable log or snapshot coverage. Openraft's startup
log-hole recovery can otherwise ask to purge beyond the snapshot, which
this store refuses.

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
