CREATE TABLE loss_positions (
    position INTEGER PRIMARY KEY,
    evidence BLOB NOT NULL,
    confirmation INTEGER NOT NULL DEFAULT 0 CHECK (confirmation IN (0, 1)),
    timing BLOB,
    commit_evidence BLOB
) STRICT;

CREATE TABLE loss_pins (
    position INTEGER NOT NULL,
    digest BLOB NOT NULL,
    evidence BLOB NOT NULL,
    PRIMARY KEY (position, digest)
) STRICT;

CREATE TABLE renewal_confirmations (
    execution_id BLOB NOT NULL PRIMARY KEY CHECK (length(execution_id) = 16),
    position INTEGER NOT NULL UNIQUE CHECK (position >= 0),
    grant BLOB NOT NULL CHECK (length(grant) <= 16384)
) STRICT;
