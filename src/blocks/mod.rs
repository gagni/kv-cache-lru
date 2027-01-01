//! Contents as blocks. Each block is kept once at each level, however many contents hold it: people who work on the same
//! document, and the turns of one conversation, share what they have in common. The blocks that came together are in one
//! pack: a file, an object, or in RAM the content as the engine wrote it.

pub mod cut;
pub mod draft;
pub mod packs;
pub mod press;
pub mod table;

use crate::digest::Digest;
use crate::policy::Level;
use crate::tiers::Id;
use crate::tiers::ram::Memory;
use std::ops::{Deref, Range};
use std::sync::Arc;

pub type BlockId = u32;

/// What one read brings at most, and the bytes it reads for nothing rather than stopping there.
const READ: u64 = 4 << 20;
const GAP: u64 = 128 << 10;
/// Blocks of RAM that move together.
const HANDFUL: usize = 64;

/// A block, told outside the table.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Name {
    pub block: BlockId,
    /// Of its bytes, before compression and encryption.
    pub digest: Digest,
    pub length: u32,
}

/// Where a pack has a block.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Place {
    pub pack: Id,
    pub at: u64,
    pub bytes: u32,
}

/// Blocks of one pack that come with one read.
#[derive(Clone, Debug, PartialEq)]
pub struct Run {
    pub level: Level,
    pub bucket: String,
    pub pack: Id,
    pub blocks: Vec<(Name, Place)>,
}

impl Run {
    /// The reads that bring these blocks from a level. `bucket`: that of a pack.
    pub fn gather(level: Level, mut blocks: Vec<(Name, Place)>, bucket: impl Fn(Id) -> String) -> Vec<Run> {
        blocks.sort_unstable_by_key(|(_, place)| *place);
        let mut runs: Vec<Run> = Vec::new();
        for (name, place) in blocks {
            let end = place.at + u64::from(place.bytes);
            let near = |run: &&mut Run| {
                let range = run.range();
                run.pack == place.pack && place.at <= range.end + GAP && end - range.start <= READ
            };
            match runs.last_mut().filter(near) {
                Some(run) => run.blocks.push((name, place)),
                None => runs.push(Run { level, bucket: bucket(place.pack), pack: place.pack, blocks: vec![(name, place)] }),
            }
        }
        runs
    }

    pub fn range(&self) -> Range<u64> {
        let ends = self.blocks.first().zip(self.blocks.last());
        ends.map_or(0..0, |((_, first), (_, last))| first.at..last.at + u64::from(last.bytes))
    }
}

/// A block as RAM keeps it. Its memory stays as long as someone has this.
pub struct Kept {
    memory: Arc<Memory>,
    place: Place,
}

impl Deref for Kept {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.memory[self.place.at as usize..][..self.place.bytes as usize]
    }
}

/// Blocks on their way to a pack.
pub enum Batch {
    /// From RAM.
    Held(Vec<(Name, Kept)>),
    Stored(Run),
}

impl Batch {
    /// The pack that it is read from, outside RAM.
    pub fn pack(&self) -> Option<Id> {
        if let Batch::Stored(run) = self { Some(run.pack) } else { None }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neighbours_come_with_one_read() {
        let block = |pack, at, bytes| (Name { block: 0, digest: [0; 16], length: bytes }, Place { pack, at, bytes });
        let far = 200 + GAP + 1;
        let blocks = vec![block(2, 0, 10), block(1, 100, 100), block(1, far, 5), block(1, 0, 90)];
        let runs = Run::gather(Level::S3, blocks, |pack| format!("bucket {pack}"));
        let ranges: Vec<_> = runs.iter().map(|run| (&*run.bucket, run.pack, run.range(), run.blocks.len())).collect();
        assert_eq!(ranges, [("bucket 1", 1, 0..200, 2), ("bucket 1", 1, far..far + 5, 1), ("bucket 2", 2, 0..10, 1)]);
        let long: Vec<_> = (0..200).map(|number| block(1, number * 40_000, 40_000)).collect();
        let runs = Run::gather(Level::Disk, long, |_| String::new());
        assert_eq!(runs.len(), 2);
        assert!(runs.iter().all(|run| run.range().end - run.range().start <= READ));
    }
}
