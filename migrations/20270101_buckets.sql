-- Each pack on S3 tells its bucket from here on, when only the settings did. Those written before are dropped: the engines
-- read their tokens again.
DELETE FROM packs WHERE level = 2;
ALTER TABLE packs ADD COLUMN bucket TEXT NOT NULL DEFAULT '';  -- empty on disk

-- This daemon, in one row.
CREATE TABLE daemon (
    id TEXT NOT NULL                 -- random: names its folder in the buckets, which it can share with others
) STRICT;
INSERT INTO daemon VALUES (lower(hex(randomblob(8))));
