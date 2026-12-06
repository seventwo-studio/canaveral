CREATE TABLE identity (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    installation_id BLOB NOT NULL CHECK (length(installation_id) = 16),
    node_id BLOB NOT NULL CHECK (length(node_id) = 16)
) STRICT;

CREATE TABLE raft_log (
    position INTEGER PRIMARY KEY CHECK (position >= 0),
    entry BLOB NOT NULL
) STRICT;

CREATE TABLE raft_state (
    key TEXT PRIMARY KEY,
    data BLOB NOT NULL
) STRICT, WITHOUT ROWID;

CREATE TABLE records (
    key BLOB PRIMARY KEY,
    data BLOB NOT NULL,
    collection BLOB,
    object_id BLOB,
    CHECK (
        (collection IS NULL AND object_id IS NULL) OR
        (collection IS NOT NULL AND object_id IS NOT NULL AND length(object_id) = 16)
    )
) STRICT, WITHOUT ROWID;

CREATE UNIQUE INDEX collection_objects
    ON records (collection, object_id) WHERE collection IS NOT NULL;

CREATE TABLE changes (
    cursor INTEGER PRIMARY KEY CHECK (cursor > 0),
    data BLOB NOT NULL
) STRICT;

CREATE TABLE change_bounds (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    floor INTEGER NOT NULL CHECK (floor >= 0),
    latest INTEGER NOT NULL CHECK (latest >= floor)
) STRICT;

INSERT INTO change_bounds VALUES (1, 0, 0);
