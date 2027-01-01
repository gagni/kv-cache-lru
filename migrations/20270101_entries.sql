-- One row for each entry that has a copy outside RAM.
CREATE TABLE entries (
    id INTEGER PRIMARY KEY,          -- in hexadecimal, the name of its file and of its object
    space TEXT NOT NULL,             -- who can read the content: an engine's model, build and settings
    owner TEXT NOT NULL,             -- digest of the user, empty when nobody was named
    shared INTEGER NOT NULL,         -- 1: a start many conversations have in common
    tokens INTEGER NOT NULL,
    turn INTEGER NOT NULL,           -- the point that tells which conversation it is
    points BLOB NOT NULL,            -- positions to start again from: 8 bytes each, then the 16 of the tokens' digest
    bytes INTEGER NOT NULL,
    checksum INTEGER NOT NULL,       -- XXH3 of the content, before encryption
    read_seconds REAL NOT NULL,      -- what reading the tokens again costs the engine
    created_ms INTEGER NOT NULL,     -- these times count from 1970
    used_ms INTEGER NOT NULL,
    score REAL NOT NULL,             -- see policy.rs: the lowest one leaves first
    kept_until_ms INTEGER NOT NULL,  -- guaranteed until then
    home INTEGER NOT NULL,           -- lowest level it can be sent to while guaranteed: 0 RAM, 1 disk, 2 S3
    on_disk INTEGER NOT NULL,
    on_s3 INTEGER NOT NULL
) STRICT;
