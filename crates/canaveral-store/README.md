# Canaveral store

The phase 0 daemon calls `SqliteStore::create(path, options)` to provision a
database and `SqliteStore::open(path, options)` to reopen one. Creation refuses
an existing database or leftover SQLite sidecars. Creation generates absent
IDs. On open, supplied IDs must match the persisted ones. Use `identity()` to
populate the domain's
`Initialise` command with the installer-supplied setup verifier and initial
host inventory.

The daemon can persist an identity marker atomically and durably after
successful creation and before serving. Once that marker or other established
identity exists, call `open` with those IDs. A missing or empty database is an
error. If creation was
interrupted before writing the marker and a database already exists, recover
the marker from a successful open. Use `create` only during first-time
provisioning with no existing database or recorded identity.

One voter owns the database. The store holds an OS lock on the empty
`-lock` sidecar until both SQLite connections close. Keep the database and
sidecars together on a local filesystem without hard-link aliases. Drain
callers before invoking `shutdown()`. The file is created with mode 0600 on
Unix. The parent directory must be private to the service.

## Disk format

SQLite's application ID identifies Canaveral and `user_version` selects the
schema. A newer schema is refused with its own error. On open, SQLite
`quick_check` checks the database before Raft starts. Schema migration runs
inside an exclusive SQLite transaction.

The core uses SQLite schema 10, state format 10 and Raft format 7.
It rejects earlier prototype stores at open. Use a fresh state directory.

| Table | Contents |
| --- | --- |
| `identity` | Installation and node UUIDs as 16-byte blobs, plus the separate `raft_format` version |
| `raft_log` | Openraft entries encoded as JSON, indexed by log position |
| `raft_state` | JSON vote, last applied log ID and applied voter configuration |
| `records` | JSON-encoded domain keys and rows, including receipts and tombstones. Scoped object rows have an index on encoded collection and UUID bytes |
| `changes` | JSON change records indexed by contiguous cursor |
| `change_bounds` | Exclusive retention floor and latest cursor |

The log and vote use Openraft's serialization under the exact version pin.
Changing that pin requires a checked migration of the persisted values and a
bump to `raft_format`. Schema 2 introduced that field. The foundation and
cluster prototypes both used Raft format 2 with different persisted values.
Raft format 3 combined first-owner setup and cluster node state. Raft format 4
adds placement holds, assignment commands and the scheduler receipt queue.
Raft format 5 adds node tenancy and workload metadata to assignment records.
Raft format 6 combines scheduler state and enrolment identity and recovery.
Raft format 7 adds the ephemeral queue, quotas, lease state and project grant.
The store refuses earlier formats before applying their logs.
Voter data carries the node ID and an optional address list.

Exact record lookups and pruning use the complete encoded key. Collection
queries match the complete encoded scope and page over UUID bytes. Retained
changes page over integer cursors.

Pruning deletes the row inside the apply transaction. SQLite
`secure_delete=ON` scrubs deleted content from ordinary table pages.
Tombstones continue to reserve resource IDs. Older WAL frames may contain prior
page images until checkpoint and WAL reuse. The retained Raft log still
contains original prepared commands, including any verifiers they carried.

## Durability

The writer uses WAL with `synchronous=FULL`, `fullfsync=ON` and
`checkpoint_fullfsync=ON`. Vote and log writes commit before reporting durable
completion. The state machine commits one transaction per Raft apply batch.
The transaction covers domain rows, receipts, retained changes and the last
applied log ID. Client acknowledgements follow that commit. The separate
read-only connection opens snapshots after the Raft ReadIndex barrier.

The test suite checks the effective pragmas and verifies process-crash
recovery with SIGKILL. Power-loss durability rests on SQLite's sync settings
and the underlying filesystem, and is outside the process-crash tests.

Phase 0 bootstraps one voter and retains the complete log. Snapshot creation,
snapshot installation and log compaction are disabled. Phase 1 must add peer
transport, snapshot build and install, log compaction and membership changes.

A review experiment measured about 253 serial proposals/s with WAL apply
transactions at NORMAL and vote and log writes at FULL. This is a phase 1
option. If power loss discards a state-machine transaction, the domain changes
and last-applied position roll back together. The retained committed log can
replay them before reads resume. Before adopting it, prove recovery from power
loss and exact receipt replay with an older applied checkpoint. Compaction
must never remove the log needed to replay from the last durable state or
snapshot.

The ignored release-mode tests `measure_durable_proposals` and
`measure_quick_check` reproduce the concurrency and integrity-check timings.
The throughput run acknowledges 192 independent organisation creations on
a fresh database at each of 1, 8 and 32 concurrent proposals.
