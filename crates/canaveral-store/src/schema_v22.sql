CREATE TABLE renewal_confirmations (
    execution_id BLOB NOT NULL PRIMARY KEY CHECK (length(execution_id) = 16),
    position INTEGER NOT NULL UNIQUE CHECK (position >= 0),
    grant BLOB NOT NULL CHECK (length(grant) <= 16384)
) STRICT;
