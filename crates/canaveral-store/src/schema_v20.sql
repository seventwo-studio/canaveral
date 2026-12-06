CREATE TABLE loss_positions (
    position INTEGER PRIMARY KEY,
    evidence BLOB NOT NULL
) STRICT;

CREATE TABLE loss_pins (
    position INTEGER NOT NULL,
    digest BLOB NOT NULL,
    evidence BLOB NOT NULL,
    PRIMARY KEY (position, digest)
) STRICT;
