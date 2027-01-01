//! The packs in the table: what they hold, what nobody uses in them any more, and what is to be done about it.

use super::table::Table;
use super::{BlockId, Place};
use crate::policy::Level;
use crate::tiers::Id;
use crate::tiers::ram::Memory;
use std::fs::File;
use std::sync::Arc;

/// A pack is written again once this part of it, one in eight, is no longer used.
const WASTE: u64 = 8;

/// A pack that was just made.
#[derive(Default)]
pub struct NewPack {
    pub id: Id,
    /// Where it is on S3, empty at the other levels.
    pub bucket: String,
    /// In order, with the bytes that each one takes.
    pub blocks: Vec<(BlockId, u32)>,
    /// What holds them in RAM.
    pub memory: Option<Arc<Memory>>,
}

pub(super) struct Pack {
    pub level: Level,
    bucket: String,
    blocks: Vec<BlockId>,
    pub bytes: u64,
    /// Bytes of the blocks that nobody holds at this level any more, or that another pack has since.
    pub dead: u64,
    /// Milliseconds since 1970.
    written: u64,
    /// Moves that read it: it is deleted after them, and its room is theirs until then.
    readers: u32,
    /// It waits to be written again, or is being.
    moving: bool,
    /// It has to be written again, however little is dead in it.
    due: bool,
    /// An entry gives it whole: it stays as it is.
    whole: bool,
    pub memory: Option<Arc<Memory>>,
}

/// What a pack deserves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fate {
    Keep,
    Delete(Level),
    /// What is still used moves to a new pack.
    Rewrite(Level),
}

impl Table {
    /// From now on its blocks are here. Returns the packs that had some of them, where these are dead.
    pub fn add_pack(&mut self, level: Level, written: u64, new: NewPack) -> Vec<Id> {
        let NewPack { id, bucket, blocks, memory } = new;
        let bytes = blocks.iter().map(|(_, bytes)| u64::from(*bytes)).sum();
        self.bytes[level as usize] += bytes;
        let ids = blocks.iter().map(|(block, _)| *block).collect();
        let (dead, readers, moving, due, whole) = (0, 0, false, false, false);
        self.packs.insert(id, Pack { level, bucket, blocks: ids, bytes, dead, written, readers, moving, due, whole, memory });
        let (mut end, mut older) = (0, Vec::new());
        for (block, bytes) in blocks {
            let place = Place { pack: id, at: end, bytes };
            end += u64::from(bytes);
            let Some(before) = self.blocks[block as usize].places[level as usize].replace(place) else { continue };
            if let Some(pack) = self.packs.get_mut(&before.pack) {
                pack.dead += u64::from(before.bytes);
                older.push(before.pack);
            }
        }
        older.sort_unstable();
        older.dedup();
        older
    }

    /// Returns its memory: freeing it takes time.
    pub fn remove_pack(&mut self, id: Id) -> Option<Arc<Memory>> {
        let pack = self.packs.remove(&id)?;
        self.bytes[pack.level as usize] -= pack.bytes;
        pack.memory
    }

    pub fn bucket(&self, id: Id) -> &str {
        self.packs.get(&id).map_or("", |pack| &pack.bucket)
    }

    /// The file that gives a content whole, from now on and until `let_go`.
    pub fn give_whole(&mut self, id: Id) {
        self.packs.entry(id).and_modify(|pack| pack.whole = true);
    }

    pub fn let_go(&mut self, id: Id) {
        self.packs.entry(id).and_modify(|pack| pack.whole = false);
    }

    pub fn file(&self, id: Id) -> Option<Arc<File>> {
        match &**self.packs.get(&id)?.memory.as_ref()? {
            Memory::Whole(file, _) => Some(file.clone()),
            Memory::Blocks(_) => None,
        }
    }

    /// What a content takes that is in a file, whole or not.
    pub fn file_bytes(&self, id: Id) -> Option<u64> {
        self.file(id).and_then(|_| self.packs.get(&id)).map(|pack| pack.bytes)
    }

    /// Whether writing a pack again would give back an eighth of it.
    pub fn is_wasteful(&self, id: Id) -> bool {
        self.packs.get(&id).is_some_and(|pack| pack.dead * WASTE >= pack.bytes)
    }

    /// Whether RAM is taking a content out of its file: how much room this gives is only known at the end.
    pub fn is_gathering(&self) -> bool {
        self.packs.iter().any(|(id, pack)| pack.moving && self.file(*id).is_some())
    }

    /// `oldest`: a pack written before then is written again, so that no file outlives the age at which contents go.
    pub fn fate(&self, id: Id, oldest: u64) -> Fate {
        match self.packs.get(&id) {
            Some(pack) if pack.dead == pack.bytes && pack.readers == 0 && !pack.whole => Fate::Delete(pack.level),
            Some(pack) if pack.dead == pack.bytes || pack.moving || pack.whole => Fate::Keep,
            Some(pack) if pack.dead * WASTE >= pack.bytes || pack.due || pack.written < oldest => Fate::Rewrite(pack.level),
            _ => Fate::Keep,
        }
    }

    /// The packs that have something to wait for.
    pub fn restless(&self, oldest: u64) -> Vec<Id> {
        self.packs.keys().copied().filter(|id| self.fate(*id, oldest) != Fate::Keep).collect()
    }

    /// Bytes that a level gets back soon: its packs on their way to a new one or to nothing.
    pub fn freeing(&self, level: Level) -> u64 {
        let leaves = |pack: &&Pack| pack.level == level && !pack.whole && (pack.moving || pack.dead == pack.bytes);
        self.packs.values().filter(leaves).map(|pack| pack.dead).sum()
    }

    /// Has what is dead in these packs go, however little it is.
    pub fn purge(&mut self, ids: &[Id]) {
        for id in ids {
            self.packs.entry(*id).and_modify(|pack| pack.due = pack.dead > 0);
        }
    }

    /// Has a pack written again, even if nothing is dead in it.
    pub fn set_due(&mut self, id: Id) {
        self.packs.entry(id).and_modify(|pack| pack.due = true);
    }

    pub fn is_due(&self, id: Id) -> bool {
        self.packs.get(&id).is_some_and(|pack| pack.due)
    }

    pub fn set_moving(&mut self, id: Id, moving: bool) {
        self.packs.entry(id).and_modify(|pack| pack.moving = moving);
    }

    /// The blocks that are still used in a pack.
    pub fn alive(&self, id: Id) -> Vec<BlockId> {
        let Some(pack) = self.packs.get(&id) else { return Vec::new() };
        pack.blocks.iter().copied().filter(|block| self.is_from(pack.level, *block, id)).collect()
    }

    /// Whether a level has a block in this pack, and not in a later one.
    pub fn is_from(&self, level: Level, block: BlockId, pack: Id) -> bool {
        self.blocks[block as usize].places[level as usize].is_some_and(|place| place.pack == pack)
    }

    /// A pack is lost: its blocks are no longer at its level, which is returned.
    pub fn lose(&mut self, id: Id) -> Option<Level> {
        let alive = self.alive(id);
        let pack = self.packs.get_mut(&id)?;
        pack.dead = pack.bytes;
        for block in alive {
            self.blocks[block as usize].places[pack.level as usize] = None;
        }
        Some(pack.level)
    }

    /// These packs stay until `unpin`.
    pub fn pin(&mut self, ids: impl Iterator<Item = Id>) -> Vec<Id> {
        let mut ids: Vec<Id> = ids.collect();
        ids.dedup();
        for id in &ids {
            self.packs.entry(*id).and_modify(|pack| pack.readers += 1);
        }
        ids
    }

    pub fn unpin(&mut self, ids: &[Id]) {
        for id in ids {
            self.packs.entry(*id).and_modify(|pack| pack.readers -= 1);
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::digest;
    use crate::tiers::ram;
    use std::os::unix::fs::FileExt;

    /// A pack of blocks that take these bytes, outside RAM.
    pub fn pack(id: Id, blocks: &[BlockId], bytes: u32) -> NewPack {
        NewPack { id, blocks: blocks.iter().map(|block| (*block, bytes)).collect(), ..NewPack::default() }
    }

    /// A table with one pack of ten blocks of 100 bytes on disk.
    fn table() -> (Table, Vec<BlockId>) {
        let mut table = Table::default();
        let blocks: Vec<BlockId> = (0..10_u8).map(|number| table.enter(digest::of(&[number]), 200)).collect();
        table.hold(Level::Disk, &blocks);
        assert!(table.add_pack(Level::Disk, 5, pack(1, &blocks, 100)).is_empty());
        (table, blocks)
    }

    #[test]
    fn a_pack_is_written_again_when_an_eighth_is_dead_and_deleted_when_all_is() {
        let (mut table, blocks) = table();
        assert_eq!(table.release(Level::Disk, &blocks[..1]), [1]);
        assert_eq!(table.fate(1, 0), Fate::Keep);
        assert_eq!(table.fate(1, 6), Fate::Rewrite(Level::Disk), "too old");
        table.release(Level::Disk, &blocks[1..2]);
        assert_eq!(table.fate(1, 0), Fate::Rewrite(Level::Disk));
        table.set_moving(1, true);
        assert_eq!((table.fate(1, 0), table.freeing(Level::Disk)), (Fate::Keep, 200));
        assert_eq!(table.alive(1), blocks[2..]);
        table.release(Level::Disk, &blocks[2..]);
        assert_eq!(table.fate(1, 0), Fate::Delete(Level::Disk));
        assert_eq!(table.bytes(Level::Disk), 1_000, "until the file is gone");
        table.remove_pack(1);
        assert_eq!(table.bytes(Level::Disk), 0);
    }

    #[test]
    fn a_purge_does_not_wait_for_an_eighth() {
        let (mut table, blocks) = table();
        table.purge(&[1]);
        assert_eq!(table.fate(1, 0), Fate::Keep, "nothing is dead");
        let packs = table.release(Level::Disk, &blocks[..1]);
        table.purge(&packs);
        assert_eq!(table.fate(1, 0), Fate::Rewrite(Level::Disk));
        assert_eq!(table.restless(0), [1]);
    }

    #[test]
    fn a_pack_stays_for_those_who_read_it() {
        let (mut table, blocks) = table();
        let pinned = table.pin([1, 1].into_iter());
        table.release(Level::Disk, &blocks);
        assert_eq!((table.fate(1, 0), table.freeing(Level::Disk)), (Fate::Keep, 1_000));
        table.unpin(&pinned);
        assert_eq!(table.fate(1, 0), Fate::Delete(Level::Disk));
    }

    #[test]
    fn the_blocks_of_a_lost_pack_are_lacking_again() {
        let (mut table, blocks) = table();
        assert_eq!(table.add_pack(Level::Disk, 6, pack(2, &blocks[..1], 50)), [1]);
        assert_eq!(table.lose(1), Some(Level::Disk));
        assert_eq!(table.lacking(Level::Disk, &blocks), blocks[1..]);
        assert_eq!(table.fate(1, 0), Fate::Delete(Level::Disk));
        assert_eq!(table.fate(2, 0), Fate::Keep);
        assert_eq!(table.lose(3), None);
        table.check();
    }

    #[test]
    fn a_content_kept_whole_stays_as_it_is_until_it_is_let_go() {
        let mut table = Table::default();
        let file = ram::allocate(300).unwrap();
        file.write_all_at(&[7; 300], 0).unwrap();
        let memory = Arc::new(Memory::whole(&file).unwrap());
        let (one, other) = (table.enter(digest::of(b"one"), 100), table.enter(digest::of(b"other"), 100));
        table.hold(Level::Ram, &[one, other, one]);
        let blocks = [one, other, one].map(|block| (block, 100)).to_vec();
        let content = NewPack { id: 1, blocks, memory: Some(memory), ..NewPack::default() };
        assert_eq!(table.add_pack(Level::Ram, 1, content), [1], "a block twice");
        table.give_whole(1);
        assert!(table.file(1).is_some() && table.is_wasteful(1));
        assert_eq!((table.fate(1, 0), table.freeing(Level::Ram)), (Fate::Keep, 0));
        table.let_go(1);
        assert_eq!(table.fate(1, 0), Fate::Rewrite(Level::Ram));
        table.release(Level::Ram, &[one, other, one]);
        assert_eq!(table.fate(1, 0), Fate::Delete(Level::Ram));
        assert!(table.remove_pack(1).is_some());
        table.check();
    }
}
