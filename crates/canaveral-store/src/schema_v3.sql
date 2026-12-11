ALTER TABLE identity ADD COLUMN epoch INTEGER NOT NULL DEFAULT 1 CHECK (epoch > 0);

CREATE TABLE snapshot_chunks (
    position INTEGER PRIMARY KEY CHECK (position >= 0),
    data BLOB NOT NULL
) STRICT;
