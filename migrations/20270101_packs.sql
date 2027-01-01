-- Contents are kept by blocks from here on. Those written whole before are dropped: the engines read their tokens again.
DROP TABLE entries;

-- One row for each entry that has a copy outside RAM.
CREATE TABLE entries (
    id INTEGER PRIMARY KEY,
    space TEXT NOT NULL,             -- who can read the content: an engine's model, build and settings
    owner TEXT NOT NULL,             -- digest of the user, empty when nobody was named
    shared INTEGER NOT NULL,         -- 1: a start many conversations have in common
    tokens INTEGER NOT NULL,
    turn INTEGER NOT NULL,           -- the point that tells which conversation it is
    points BLOB NOT NULL,            -- where to start again from: position (8 bytes), digest of the tokens (16), file (16)
    bytes INTEGER NOT NULL,
    read_seconds REAL NOT NULL,      -- what reading the tokens again costs the engine
    created_ms INTEGER NOT NULL,     -- these times count from 1970
    used_ms INTEGER NOT NULL,
    score REAL NOT NULL,             -- see policy.rs: the lowest one leaves first
    kept_until_ms INTEGER NOT NULL,  -- guaranteed until then
    home INTEGER NOT NULL,           -- lowest level it can be sent to while guaranteed: 0 RAM, 1 disk, 2 S3
    on_disk INTEGER NOT NULL,
    on_s3 INTEGER NOT NULL,
    blocks BLOB NOT NULL             -- the content, in order: the digest of each block (16 bytes)
) STRICT;

-- One row for each file on disk and each object on S3.
CREATE TABLE packs (
    id INTEGER PRIMARY KEY,          -- in hexadecimal, the name of the file or of the object
    level INTEGER NOT NULL,          -- 1 disk, 2 S3
    written_ms INTEGER NOT NULL,
    blocks BLOB NOT NULL             -- in order: digest (16 bytes), length (4), bytes in the pack once compressed and encrypted (4)
) STRICT;
