//! A content put together from its blocks, in memory of its own for the engines to read.

use super::press::Expand;
use super::{BlockId, Kept, Name};
use crate::tiers::ram::{self, Memory};
use memmap2::{Advice, MmapOptions, MmapRaw};
use std::fs::File;
use std::io::{self, ErrorKind};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};

/// Several threads write in it at once, which a file does not allow: through a mapping, each in the places of its blocks.
pub struct Draft {
    file: File,
    map: MmapRaw,
    /// Sorted by their blocks.
    places: Vec<Place>,
}

struct Place {
    block: BlockId,
    at: usize,
    length: usize,
    written: AtomicBool,
}

impl Draft {
    /// For a content made of these blocks, in order. Its memory is taken as they are written.
    pub fn new(blocks: impl Iterator<Item = Name>) -> io::Result<Draft> {
        let mut end = 0;
        let place = |name: Name| {
            let (at, length) = (end, name.length as usize);
            end += length;
            Place { block: name.block, at, length, written: AtomicBool::new(false) }
        };
        let mut places: Vec<Place> = blocks.map(place).collect();
        places.sort_unstable_by_key(|place| place.block);
        let file = ram::empty()?;
        file.set_len(end as u64)?;
        Ok(Draft { map: MmapOptions::new().len(end).map_raw(&file)?, file, places })
    }

    /// Writes a block wherever the content has it.
    pub fn write(&self, block: BlockId, bytes: &[u8]) -> io::Result<()> {
        let first = self.places.partition_point(|place| place.block < block);
        for place in self.places[first..].iter().take_while(|place| place.block == block) {
            if place.length == bytes.len() && !place.written.load(Ordering::Relaxed) {
                self.take_memory(place)?;
                if !place.written.swap(true, Ordering::Relaxed) {
                    // SAFETY: the places follow each other up to the length of the mapping, so none goes past its end nor
                    // over another one; `written` gives this one to a single thread, and nobody reads before `seal`.
                    unsafe { ptr::copy_nonoverlapping(bytes.as_ptr(), self.map.as_mut_ptr().add(place.at), bytes.len()) };
                }
            }
        }
        Ok(())
    }

    /// A machine without memory left says so here; writing would then stop the daemon.
    fn take_memory(&self, place: &Place) -> io::Result<()> {
        match self.map.advise_range(Advice::PopulateWrite, place.at, place.length) {
            // Linux before 5.14 only takes it when it is written
            Err(error) if error.kind() == ErrorKind::InvalidInput => Ok(()),
            taken => taken,
        }
    }

    /// Writes blocks that RAM has.
    pub fn take(&self, held: &[(Name, Kept)], expand: &mut Expand) -> io::Result<()> {
        held.iter().try_for_each(|(name, kept)| self.write(name.block, expand.expand(kept, name.length as usize)?))
    }

    /// The content, which nobody can change any more; `None` when a block is missing.
    pub fn seal(self) -> Option<Memory> {
        let complete = self.places.into_iter().all(|place| place.written.into_inner());
        drop(self.map);
        if complete { Memory::whole(&self.file).ok() } else { None }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blocks::cut::tests::noise;
    use crate::{digest, lanes};

    /// 200 blocks, some of them there twice, with the content they make.
    fn content() -> (Vec<(Name, Vec<u8>)>, Vec<u8>) {
        let blocks: Vec<_> = (0..200_u32)
            .map(|number| {
                let (block, length) = (number % 150, 5_000 + number % 150 * 77);
                let bytes = noise(block.into(), length as usize);
                (Name { block, digest: digest::of(&bytes), length }, bytes)
            })
            .collect();
        let whole = blocks.iter().flat_map(|(_, bytes)| bytes.clone()).collect();
        (blocks, whole)
    }

    #[test]
    fn blocks_written_in_any_order_by_several_threads_make_the_content() {
        let (blocks, whole) = content();
        let draft = Draft::new(blocks.iter().map(|(name, _)| *name)).unwrap();
        let write = |_: &mut (), number: usize| draft.write(blocks[149 - number].0.block, &blocks[149 - number].1);
        lanes::map(8, 150, write).unwrap();
        assert!(draft.seal().unwrap()[..] == whole);
    }

    #[test]
    fn a_content_that_lacks_a_block_is_not_given() {
        let (blocks, _) = content();
        let draft = Draft::new(blocks.iter().map(|(name, _)| *name)).unwrap();
        blocks[1..150].iter().for_each(|(name, bytes)| draft.write(name.block, bytes).unwrap());
        draft.write(0, b"another length").unwrap();
        draft.write(1_000, b"not one of them").unwrap();
        assert!(draft.seal().is_none());
    }
}
