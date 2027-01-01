//! Every block that the contents hold: who uses it, and where it is.

use super::packs::Pack;
use super::{Batch, BlockId, HANDFUL, Kept, Name, Place, Run};
use crate::digest::Digest;
use crate::policy::{LEVELS, Level};
use crate::tiers::Id;
use std::collections::{HashMap, HashSet};

#[derive(Default)]
pub(super) struct Block {
    digest: Digest,
    /// Before compression.
    length: u32,
    /// How many times it is held at each level. A content on its way to a level holds its blocks there already.
    uses: [u32; LEVELS],
    pub(super) places: [Option<Place>; LEVELS],
}

#[derive(Default)]
pub struct Table {
    pub(super) blocks: Vec<Block>,
    /// Numbers that serve again.
    free: Vec<BlockId>,
    by_digest: HashMap<Digest, BlockId>,
    pub(super) packs: HashMap<Id, Pack>,
    /// What the packs take, with what is no longer used in them.
    pub(super) bytes: [u64; LEVELS],
}

impl Table {
    /// The block with this digest, added when it is new: the caller then holds it before it lets go of the table.
    pub fn enter(&mut self, digest: Digest, length: u32) -> BlockId {
        if let Some(id) = self.by_digest.get(&digest) {
            return *id;
        }
        let id = self.free.pop().unwrap_or_else(|| {
            self.blocks.push(Block::default());
            (self.blocks.len() - 1) as BlockId
        });
        self.blocks[id as usize] = Block { digest, length, ..Block::default() };
        self.by_digest.insert(digest, id);
        id
    }

    pub fn find(&self, digest: &Digest) -> Option<BlockId> {
        self.by_digest.get(digest).copied()
    }

    pub fn hold(&mut self, level: Level, ids: &[BlockId]) {
        for id in ids {
            self.blocks[*id as usize].uses[level as usize] += 1;
        }
    }

    /// Holds the blocks no more at a level. Those that nobody holds leave it; returns the packs that they leave.
    pub fn release(&mut self, level: Level, ids: &[BlockId]) -> Vec<Id> {
        let mut packs = Vec::new();
        for id in ids {
            let uses = &mut self.blocks[*id as usize].uses[level as usize];
            *uses -= 1;
            if *uses == 0 {
                packs.extend(self.leave(level, *id));
            }
        }
        packs.sort_unstable();
        packs.dedup();
        packs
    }

    /// Forgets the blocks that no content holds, once the contents of the last run are known.
    pub fn release_unused(&mut self) -> Vec<Id> {
        let mut packs = Vec::new();
        for id in 0..self.blocks.len() {
            for level in Level::ALL {
                if self.blocks[id].uses[level as usize] == 0 && self.has(level, id as BlockId) {
                    packs.extend(self.leave(level, id as BlockId));
                }
            }
        }
        packs.sort_unstable();
        packs.dedup();
        packs
    }

    fn leave(&mut self, level: Level, id: BlockId) -> Option<Id> {
        let block = &mut self.blocks[id as usize];
        let place = block.places[level as usize].take();
        if block.uses == [0; LEVELS] && block.places == [None; LEVELS] {
            self.by_digest.remove(&block.digest);
            *block = Block::default();
            self.free.push(id);
        }
        let place = place?;
        self.packs.get_mut(&place.pack)?.dead += u64::from(place.bytes);
        Some(place.pack)
    }

    pub fn has(&self, level: Level, id: BlockId) -> bool {
        self.blocks[id as usize].places[level as usize].is_some()
    }

    pub fn has_all(&self, level: Level, ids: &[BlockId]) -> bool {
        ids.iter().all(|id| self.has(level, *id))
    }

    /// The blocks that a level lacks, in order.
    pub fn lacking(&self, level: Level, ids: &[BlockId]) -> Vec<BlockId> {
        ids.iter().copied().filter(|id| !self.has(level, *id)).collect()
    }

    /// What the blocks that a level lacks could take there at most, with `extra` bytes for each one.
    pub fn lacking_bytes(&self, level: Level, ids: &[BlockId], extra: u64) -> u64 {
        ids.iter().filter(|id| !self.has(level, **id)).map(|id| u64::from(self.blocks[*id as usize].length) + extra).sum()
    }

    /// What a level gains when one content lets go of these blocks: nobody else holds them.
    pub fn own_bytes(&self, level: Level, ids: &[BlockId]) -> u64 {
        let alone = ids.iter().map(|id| &self.blocks[*id as usize]).filter(|block| block.uses[level as usize] == 1);
        alone.filter_map(|block| block.places[level as usize]).map(|place| u64::from(place.bytes)).sum()
    }

    pub fn bytes(&self, level: Level) -> u64 {
        self.bytes[level as usize]
    }

    pub fn names(&self, ids: &[BlockId]) -> impl Iterator<Item = Name> {
        ids.iter().map(|id| self.name(*id))
    }

    /// The digests of the blocks, one after the other.
    pub fn digests(&self, ids: &[BlockId]) -> Vec<u8> {
        ids.iter().flat_map(|id| self.blocks[*id as usize].digest).collect()
    }

    pub fn name(&self, id: BlockId) -> Name {
        let block = &self.blocks[id as usize];
        Name { block: id, digest: block.digest, length: block.length }
    }

    /// The reads that bring the blocks from a level.
    pub fn runs(&self, level: Level, ids: &[BlockId]) -> Vec<Run> {
        let places = ids.iter().filter_map(|id| Some((self.name(*id), self.blocks[*id as usize].places[level as usize]?)));
        Run::gather(level, places.collect(), |pack| self.bucket(pack).into())
    }

    /// Each of these blocks once: from RAM those that are there, from the packs of a level the others.
    pub fn batches(&self, from: Option<Level>, ids: &[BlockId]) -> Vec<Batch> {
        let mut seen = HashSet::new();
        let once = ids.iter().filter(|id| seen.insert(**id));
        let (held, stored): (Vec<BlockId>, Vec<BlockId>) = once.partition(|id| self.has(Level::Ram, **id));
        let kept = |id: &BlockId| {
            let place = self.blocks[*id as usize].places[0]?;
            Some((self.name(*id), Kept { memory: self.packs.get(&place.pack)?.memory.clone()?, place }))
        };
        let held = held.chunks(HANDFUL).map(|ids| Batch::Held(ids.iter().filter_map(kept).collect()));
        let runs = from.map_or(Vec::new(), |from| self.runs(from, &stored));
        held.chain(runs.into_iter().map(Batch::Stored)).collect()
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::blocks::packs::tests::pack;
    use crate::blocks::packs::{Fate, NewPack};
    use crate::digest;
    use crate::tiers::ram::Memory;
    use std::sync::Arc;

    impl Table {
        /// Counts everything again.
        pub fn check(&self) {
            assert_eq!(self.blocks.iter().filter(|block| block.length > 0).count(), self.by_digest.len());
            assert_eq!(self.blocks.len(), self.by_digest.len() + self.free.len());
            for level in Level::ALL {
                let packs = self.packs.values().filter(|pack| pack.level == level);
                assert_eq!(self.bytes[level as usize], packs.map(|pack| pack.bytes).sum::<u64>());
            }
            for (id, pack) in &self.packs {
                let places = self.blocks.iter().filter_map(|block| block.places[pack.level as usize]).filter(|place| place.pack == *id);
                assert_eq!(pack.bytes - pack.dead, places.map(|place| u64::from(place.bytes)).sum::<u64>());
            }
        }
    }

    fn block(table: &mut Table, number: u32) -> BlockId {
        table.enter(digest::of(&number.to_le_bytes()), 100 + number)
    }

    /// What RAM keeps of these blocks, in a pack.
    fn held(table: &Table, id: Id, blocks: &[BlockId]) -> NewPack {
        let blocks: Vec<_> = blocks.iter().map(|block| (*block, table.name(*block).length)).collect();
        let memory = Memory::Blocks(vec![0; blocks.iter().map(|(_, bytes)| *bytes as usize).sum()]);
        NewPack { id, blocks, memory: Some(Arc::new(memory)), ..NewPack::default() }
    }

    #[test]
    fn a_block_is_there_once_until_the_last_one_lets_go() {
        let mut table = Table::default();
        let (one, other) = ([1, 2].map(|number| block(&mut table, number)), [2, 3].map(|number| block(&mut table, number)));
        for (id, blocks) in [(1, &one), (2, &other)] {
            table.hold(Level::Ram, blocks);
            let lacking = table.lacking(Level::Ram, blocks);
            let pack = held(&table, id, &lacking);
            table.add_pack(Level::Ram, 1, pack);
        }
        assert_eq!(table.bytes(Level::Ram), 101 + 102 + 103);
        assert_eq!(table.own_bytes(Level::Ram, &other), 103);
        let batches = table.batches(None, &[one[0], other[0], other[1], one[0]]);
        let [Batch::Held(blocks)] = &batches[..] else { panic!("they are in RAM") };
        assert_eq!(blocks.iter().map(|(_, kept)| kept.len()).collect::<Vec<_>>(), [101, 102, 103], "each one once");
        assert_eq!(table.release(Level::Ram, &one), [1]);
        assert!(table.has_all(Level::Ram, &other) && table.find(&digest::of(&1_u32.to_le_bytes())).is_none());
        assert_eq!(table.release(Level::Ram, &other), [1, 2]);
        table.check();
    }

    #[test]
    fn the_counts_hold_whatever_comes_and_goes() {
        let mut table = Table::default();
        let mut contents: Vec<(Level, Vec<BlockId>)> = Vec::new();
        let (mut random, mut names) = (7_u64, 1_000_000_u64..);
        let mut draw = |under: u64| {
            random = random.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (random >> 33) % under
        };
        for turn in 1..3_000_u64 {
            let changed = if contents.len() > 20 {
                let (level, blocks) = contents.swap_remove(draw(21) as usize);
                table.release(level, &blocks)
            } else {
                let (level, first) = (Level::ALL[draw(3) as usize], draw(300) as u32);
                let blocks: Vec<_> = (0..1 + draw(40) as u32).map(|more| block(&mut table, first + more)).collect();
                table.hold(level, &blocks);
                // all of them, as in a content that is whole, or those that are not there
                let new = if draw(2) == 0 { blocks.clone() } else { table.lacking(level, &blocks) };
                let older = table.add_pack(level, turn, pack(turn, &new, 90));
                assert!(table.has_all(level, &blocks));
                contents.push((level, blocks));
                older
            };
            for id in changed {
                match table.fate(id, 0) {
                    Fate::Keep => {}
                    Fate::Delete(_) => drop(table.remove_pack(id)),
                    Fate::Rewrite(level) => {
                        let blocks = table.alive(id);
                        table.hold(level, &blocks);
                        assert_eq!(table.add_pack(level, turn, pack(names.next().unwrap(), &blocks, 80 + draw(20) as u32)), [id]);
                        assert!(table.release(level, &blocks).is_empty());
                        assert_eq!(table.fate(id, 0), Fate::Delete(level));
                        table.remove_pack(id);
                    }
                }
            }
            if turn % 50 == 0 {
                table.check();
            }
        }
    }
}
