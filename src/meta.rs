//! The metadata on disk (SQLite): what the daemon finds again after a restart.

use crate::digest::Digest;
use crate::index::{Copies, Entry, Point, Presence};
use crate::policy::Level;
use crate::tiers::Id;
use rusqlite::{Connection, Row, Transaction, params};
use std::fs::File;
use std::io;
use std::path::Path;
use std::sync::Arc;

/// In the order of their dates; `user_version` counts those already applied.
const MIGRATIONS: &[&str] = &[
    include_str!("../migrations/20270101_entries.sql"),
    include_str!("../migrations/20270101_packs.sql"),
    include_str!("../migrations/20270101_buckets.sql"),
];

const DIGEST: usize = size_of::<Digest>();
/// Bytes of a point: its position, its digest and its file.
const POINT: usize = 8 + 2 * DIGEST;
/// Bytes of a block in the row of its pack: its digest, its length, and what it takes there.
const BLOCK: usize = DIGEST + 4 + 4;

pub struct Meta {
    base: Connection,
    /// Two daemons over one folder would delete each other's contents.
    _lock: File,
}

/// The row of a pack.
#[derive(Clone, Debug, PartialEq)]
pub struct Pack {
    pub id: Id,
    pub level: Level,
    /// On S3; empty on disk.
    pub bucket: String,
    /// Milliseconds since 1970.
    pub written: u64,
    /// The digest of each block, its length, and the bytes it takes in the pack.
    pub blocks: Vec<(Digest, u32, u32)>,
}

impl Meta {
    /// The metadata in a folder, which belongs to one daemon as long as this is there.
    pub fn open(dir: &Path) -> io::Result<Meta> {
        std::fs::create_dir_all(dir)?;
        let lock = File::create(dir.join("lock"))?;
        lock.try_lock().map_err(|_| io::Error::new(io::ErrorKind::AddrInUse, "another daemon uses this folder"))?;
        let mut base = Connection::open(dir.join("index.sqlite")).map_err(io::Error::other)?;
        migrate(&mut base).map_err(io::Error::other)?;
        Ok(Meta { base, _lock: lock })
    }

    /// What tells this daemon from the others, from one start to the next.
    pub fn daemon(&self) -> io::Result<String> {
        self.base.query_row("SELECT id FROM daemon", [], |row| row.get(0)).map_err(io::Error::other)
    }

    /// Every entry, without its blocks, and the digests of those.
    pub fn entries(&self) -> io::Result<Vec<(Id, Entry, Vec<Digest>)>> {
        let read = || -> rusqlite::Result<Vec<_>> {
            self.base.prepare("SELECT * FROM entries")?.query_map([], entry)?.collect()
        };
        read().map_err(io::Error::other)
    }

    /// In the order they were written.
    pub fn packs(&self) -> io::Result<Vec<Pack>> {
        let read = || -> rusqlite::Result<Vec<_>> {
            self.base.prepare("SELECT * FROM packs ORDER BY written_ms")?.query_map([], pack)?.collect()
        };
        read().map_err(io::Error::other)
    }

    /// The whole row of an entry; `blocks`: the digests of its blocks, one after the other.
    pub fn save(&self, id: Id, entry: &Entry, blocks: &[u8]) -> io::Result<()> {
        save(&self.base, id, entry, blocks).map_err(io::Error::other)
    }

    pub fn save_pack(&self, pack: &Pack) -> io::Result<()> {
        let bytes = |(digest, length, bytes): &(Digest, u32, u32)| [&digest[..], &length.to_le_bytes(), &bytes.to_le_bytes()].concat();
        let blocks: Vec<u8> = pack.blocks.iter().flat_map(bytes).collect();
        let row = params![pack.id as i64, pack.level as i64, pack.bucket, pack.written as i64, blocks];
        self.run("INSERT INTO packs (id, level, bucket, written_ms, blocks) VALUES (?1, ?2, ?3, ?4, ?5)", row)
    }

    /// What a use changes in the rows of these entries, at the cost of one.
    pub fn touch<'a>(&mut self, entries: impl Iterator<Item = (Id, &'a Entry)>) -> io::Result<()> {
        let write = || {
            let batch: Transaction = self.base.transaction()?;
            let update = "UPDATE entries SET used_ms = ?2, score = ?3, kept_until_ms = ?4, home = ?5, tokens = ?6 WHERE id = ?1";
            for (id, entry) in entries {
                let (used, kept_until, tokens) = (entry.used as i64, entry.kept_until as i64, entry.tokens as i64);
                let row = params![id as i64, used, entry.score, kept_until, entry.home as i64, tokens];
                batch.prepare_cached(update)?.execute(row)?;
            }
            batch.commit()
        };
        write().map_err(io::Error::other)
    }

    pub fn delete(&self, id: Id) -> io::Result<()> {
        self.run("DELETE FROM entries WHERE id = ?1", params![id as i64])
    }

    pub fn delete_pack(&self, id: Id) -> io::Result<()> {
        self.run("DELETE FROM packs WHERE id = ?1", params![id as i64])
    }

    fn run(&self, statement: &str, values: impl rusqlite::Params) -> io::Result<()> {
        let done = self.base.prepare_cached(statement).and_then(|mut statement| statement.execute(values));
        done.map(drop).map_err(io::Error::other)
    }
}

fn migrate(base: &mut Connection) -> rusqlite::Result<()> {
    base.pragma_update(None, "journal_mode", "WAL")?;
    base.pragma_update(None, "synchronous", "NORMAL")?;
    let applied: u32 = base.pragma_query_value(None, "user_version", |row| row.get(0))?;
    for (number, migration) in (1_u32..).zip(MIGRATIONS).skip(applied as usize) {
        let change = base.transaction()?;
        change.execute_batch(migration)?;
        change.pragma_update(None, "user_version", number)?;
        change.commit()?;
    }
    Ok(())
}

fn save(base: &Connection, id: Id, entry: &Entry, blocks: &[u8]) -> rusqlite::Result<()> {
    let bytes = |point: &Point| [&point.position.to_le_bytes()[..], &point.digest, &point.file].concat();
    let points: Vec<u8> = entry.points.iter().flat_map(bytes).collect();
    let mut insert = base.prepare_cached(
        "INSERT OR REPLACE INTO entries (id, space, owner, shared, tokens, turn, points, bytes, read_seconds,
            created_ms, used_ms, score, kept_until_ms, home, on_disk, on_s3, blocks)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
    )?;
    insert.execute(params![
        id as i64,
        entry.space,
        entry.owner,
        entry.shared,
        entry.tokens as i64,
        entry.turn as i64,
        points,
        entry.bytes as i64,
        entry.read_seconds,
        entry.created as i64,
        entry.used as i64,
        entry.score,
        entry.kept_until as i64,
        entry.home as i64,
        entry.copies.has(Level::Disk),
        entry.copies.has(Level::S3),
        blocks,
    ])?;
    Ok(())
}

fn entry(row: &Row) -> rusqlite::Result<(Id, Entry, Vec<Digest>)> {
    let number = |name| row.get::<_, i64>(name).map(|number| number as u64);
    let (points, blocks): (Vec<u8>, Vec<u8>) = (row.get("points")?, row.get("blocks")?);
    let point = |bytes: &[u8; POINT]| Point {
        position: u64::from_le_bytes(part(bytes, 0)),
        digest: part(bytes, 8),
        file: part(bytes, 8 + DIGEST),
    };
    let mut copies = Copies::NONE;
    for (level, column) in [(Level::Disk, "on_disk"), (Level::S3, "on_s3")] {
        if row.get(column)? {
            copies[level] = Presence::Present;
        }
    }
    let entry = Entry {
        space: row.get("space")?,
        owner: row.get("owner")?,
        shared: row.get("shared")?,
        tokens: number("tokens")?,
        turn: number("turn")?,
        points: points.as_chunks::<POINT>().0.iter().map(point).collect(),
        bytes: number("bytes")?,
        blocks: Arc::default(),
        whole: None,
        read_seconds: row.get("read_seconds")?,
        created: number("created_ms")?,
        used: number("used_ms")?,
        score: row.get("score")?,
        kept_until: number("kept_until_ms")?,
        home: level(number("home")?),
        copies,
        leaving: None,
        next_try: 0,
        late: false,
    };
    Ok((number("id")?, entry, blocks.as_chunks::<DIGEST>().0.to_vec()))
}

fn pack(row: &Row) -> rusqlite::Result<Pack> {
    let number = |name| row.get::<_, i64>(name).map(|number| number as u64);
    let blocks: Vec<u8> = row.get("blocks")?;
    let block = |bytes: &[u8; BLOCK]| {
        (part(bytes, 0), u32::from_le_bytes(part(bytes, DIGEST)), u32::from_le_bytes(part(bytes, DIGEST + 4)))
    };
    Ok(Pack {
        id: number("id")?,
        level: level(number("level")?),
        bucket: row.get("bucket")?,
        written: number("written_ms")?,
        blocks: blocks.as_chunks::<BLOCK>().0.iter().map(block).collect(),
    })
}

fn level(number: u64) -> Level {
    Level::ALL.get(number as usize).copied().unwrap_or(Level::Ram)
}

/// `N` bytes of a row, from `start` on.
fn part<const N: usize>(bytes: &[u8], start: usize) -> [u8; N] {
    let mut part = [0; N];
    part.copy_from_slice(&bytes[start..start + N]);
    part
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::tests::entry;

    #[test]
    fn rows_are_found_again_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let mut kept = entry("model/build", &[(10, 1), (20, 2)]);
        kept.copies[Level::S3] = Presence::Present;
        kept.home = Level::S3;
        let mut meta = Meta::open(dir.path()).unwrap();
        let daemon = meta.daemon().unwrap();
        assert!(daemon.len() == 16 && Meta::open(dir.path()).is_err(), "it has its folder alone");
        meta.save(u64::MAX, &kept, &[7; 2 * DIGEST]).unwrap();
        meta.save(2, &entry("other", &[(5, 5)]), &[]).unwrap();
        meta.delete(2).unwrap();
        (kept.used, kept.score, kept.kept_until, kept.home, kept.tokens) = (kept.used + 1, 9.5, 11, Level::Disk, 30);
        meta.touch([(u64::MAX, &kept)].into_iter()).unwrap();
        let blocks = vec![([3; 16], 20_000, 9_000), ([4; 16], 1, 2)];
        let pack = |id, written| Pack { id, level: Level::S3, bucket: format!("model-{id}"), written, blocks: blocks.clone() };
        for (id, written) in [(u64::MAX, 7), (1, 9), (2, 8)] {
            meta.save_pack(&pack(id, written)).unwrap();
        }
        meta.delete_pack(2).unwrap();
        drop(meta);
        let meta = Meta::open(dir.path()).unwrap();
        let expected = [(u64::MAX, kept, vec![[7; DIGEST]; 2])];
        assert_eq!(format!("{:?}", meta.entries().unwrap()), format!("{expected:?}"));
        assert_eq!(meta.packs().unwrap(), [pack(u64::MAX, 7), pack(1, 9)]);
        assert_eq!(meta.daemon().unwrap(), daemon);
    }
}
