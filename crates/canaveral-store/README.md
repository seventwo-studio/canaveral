# Canaveral store

The phase 0 daemon opens a local SQLite database using `SqliteStore::open`.
The first open saves the installation and node UUIDs. Use `identity()` to
populate the domain's `Initialise` command, which needs the installer-supplied
setup verifier and initial host inventory. On reopen, use `OpenOptions` to
verify any IDs already known to the daemon.

One voter owns the database. The store holds an OS lock on the empty
`-lock` sidecar until SQLite closes. Keep both files on a local filesystem
and leave them in place while open. Give each database one path without
hard-link aliases.
Drain callers before invoking `shutdown()`. The file is created with mode
0600 on Unix. The parent directory must be private to the service.

## Disk format

SQLite's application ID identifies Canaveral and `user_version` selects the
schema. The migration runs inside an exclusive SQLite transaction. Existing
identity is verified before any upgrade. Each new schema version needs its own
migration step, with a matching rewrite for any changed encoding.

| Table | Contents |
| --- | --- |
| `identity` | Installation and node UUIDs as 16-byte blobs |
| `raft_log` | OpenRaft entries encoded as JSON, indexed by log position |
| `raft_state` | JSON vote, last applied log ID and applied voter configuration |
| `records` | JSON-encoded domain keys and rows, including receipts and tombstones. Scoped object rows have an index on encoded collection and UUID bytes |
| `changes` | JSON change records indexed by contiguous cursor |
| `change_bounds` | Exclusive retention floor and latest cursor |

The single connection uses the DELETE rollback journal with
`synchronous=EXTRA` and macOS `fullfsync`. EXTRA includes the directory sync
when unlinking the journal. WAL would allow readers and writers to overlap, but
all work currently runs through one connection. Vote and Raft log writes
commit before reporting durable completion. Each committed entry has its own
state-machine transaction covering all domain rows, receipts, retained changes
and the applied log ID. The node waits for Raft recovery before serving and
uses a quorum-confirmed ReadIndex barrier before opening a read snapshot.

Phase 0 bootstraps one voter and retains the complete log. Snapshot creation,
snapshot installation and log compaction are disabled. The store has no peer
transport or membership change API. Phase 1 must add network transport,
snapshot build and install, log compaction and membership changes.

Run the local write measurement with
`cargo test -p canaveral-store --release --locked measure_durable_proposals -- --ignored --nocapture`.
It measures 10,000 sequential installation edits from proposal through
acknowledgement and reports on-disk size, including the bootstrap state.
