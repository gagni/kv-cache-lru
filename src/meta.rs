//! The metadata on disk (SQLite): what the daemon finds again after a restart.

use crate::digest::Digest;
use crate::index::{Copies, Entry, Presence};
use crate::policy::Level;
use crate::tiers::Id;
use rusqlite::{Connection, Row, Transaction, params};
use std::io;
use std::path::Path;

/// In the order of their dates; `user_version` counts those already applied.
const MIGRATIONS: &[&str] = &[include_str!("../migrations/20270101_entries.sql")];

/// Bytes of a point: its position and its digest.
const POINT: usize = 8 + size_of::<Digest>();

pub struct Meta(Connection);

impl Meta {
    pub fn open(path: &Path) -> io::Result<Meta> {
        let mut base = Connection::open(path).map_err(io::Error::other)?;
        migrate(&mut base).map_err(io::Error::other)?;
        Ok(Meta(base))
    }

    pub fn load(&self) -> io::Result<Vec<(Id, Entry)>> {
        let read = || -> rusqlite::Result<Vec<(Id, Entry)>> {
            let mut select = self.0.prepare("SELECT * FROM entries")?;
            select.query_map([], entry)?.collect()
        };
        read().map_err(io::Error::other)
    }

    pub fn save(&self, id: Id, entry: &Entry) -> io::Result<()> {
        save(&self.0, id, entry).map_err(io::Error::other)
    }

    /// Several rows at the cost of one.
    pub fn save_all<'a>(&mut self, entries: impl Iterator<Item = (Id, &'a Entry)>) -> io::Result<()> {
        let write = || {
            let batch: Transaction = self.0.transaction()?;
            for (id, entry) in entries {
                save(&batch, id, entry)?;
            }
            batch.commit()
        };
        write().map_err(io::Error::other)
    }

    pub fn delete(&self, id: Id) -> io::Result<()> {
        let mut delete = self.0.prepare_cached("DELETE FROM entries WHERE id = ?1").map_err(io::Error::other)?;
        delete.execute([id as i64]).map(drop).map_err(io::Error::other)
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

fn save(base: &Connection, id: Id, entry: &Entry) -> rusqlite::Result<()> {
    let points: Vec<u8> = entry
        .points
        .iter()
        .flat_map(|(position, digest)| position.to_le_bytes().into_iter().chain(*digest))
        .collect();
    let mut insert = base.prepare_cached(
        "INSERT OR REPLACE INTO entries (id, space, owner, shared, tokens, turn, points, bytes, checksum, read_seconds,
            created_ms, used_ms, score, kept_until_ms, home, on_disk, on_s3)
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
        entry.checksum as i64,
        entry.read_seconds,
        entry.created as i64,
        entry.used as i64,
        entry.score,
        entry.kept_until as i64,
        entry.home as i64,
        entry.copies.has(Level::Disk),
        entry.copies.has(Level::S3),
    ])?;
    Ok(())
}

fn entry(row: &Row) -> rusqlite::Result<(Id, Entry)> {
    let number = |name| row.get::<_, i64>(name).map(|number| number as u64);
    let points: Vec<u8> = row.get("points")?;
    let points = points.as_chunks::<POINT>().0.iter().map(|point| {
        let (mut position, mut digest) = ([0; 8], Digest::default());
        position.copy_from_slice(&point[..8]);
        digest.copy_from_slice(&point[8..]);
        (u64::from_le_bytes(position), digest)
    });
    let mut copies = Copies::NONE;
    for (level, column) in [(Level::Disk, "on_disk"), (Level::S3, "on_s3")] {
        if row.get(column)? {
            copies[level] = Presence::Present;
        }
    }
    let home = number("home")? as usize;
    let entry = Entry {
        space: row.get("space")?,
        owner: row.get("owner")?,
        shared: row.get("shared")?,
        tokens: number("tokens")?,
        turn: number("turn")?,
        points: points.collect(),
        bytes: number("bytes")?,
        checksum: number("checksum")?,
        read_seconds: row.get("read_seconds")?,
        created: number("created_ms")?,
        used: number("used_ms")?,
        score: row.get("score")?,
        kept_until: number("kept_until_ms")?,
        home: Level::ALL.get(home).copied().unwrap_or(Level::Ram),
        copies,
        content: None,
        leaving: None,
        late: false,
    };
    Ok((number("id")?, entry))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::tests::entry;

    #[test]
    fn rows_are_found_again_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.sqlite");
        let mut kept = entry("model/build", &[(10, 1), (20, 2)]);
        kept.copies[Level::S3] = Presence::Present;
        kept.home = Level::S3;
        let mut meta = Meta::open(&path).unwrap();
        meta.save(u64::MAX, &kept).unwrap();
        meta.save(2, &entry("other", &[(5, 5)])).unwrap();
        meta.delete(2).unwrap();
        kept.used += 1;
        meta.save_all([(u64::MAX, &kept)].into_iter()).unwrap();
        drop(meta);
        let found = Meta::open(&path).unwrap().load().unwrap();
        assert_eq!(format!("{found:?}"), format!("{:?}", [(u64::MAX, kept)]));
    }
}
