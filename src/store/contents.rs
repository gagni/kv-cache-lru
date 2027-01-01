//! Contents in and out of RAM: cut where an engine wrote one, given whole when one is asked for.

use super::{Content, State, Store};
use crate::blocks::cut::{self, STRETCH};
use crate::blocks::draft::Draft;
use crate::blocks::packs::NewPack;
use crate::blocks::{Batch, BlockId, Name};
use crate::digest::Digest;
use crate::index::Presence;
use crate::policy::Level;
use crate::tiers::ram::Memory;
use crate::tiers::transfer::Scratch;
use crate::tiers::{Id, ram};
use crate::{digest, lanes};
use std::fs::File;
use std::io;
use std::sync::{Arc, PoisonError};
use std::time::{Duration, Instant};

/// Threads for one content.
pub(super) const HANDS: usize = 4;
/// Smaller contents have no file of their own: there could be too many, and putting one together takes no time.
const WHOLE: u64 = 1 << 20;
/// Blocks that enter the table at once: the other engines do not wait for all those of a large content.
const TURN: usize = 1_000;

/// The digest of a block that was just cut, and its length.
type Cut = (Digest, u32);

impl Store {
    /// The content of what was found, once it is in RAM; waits for it `patience` at most.
    pub fn content(&self, id: Id, patience: Duration) -> Content {
        let (deadline, mut asked) = (Instant::now() + patience, false);
        let mut state = self.lock();
        loop {
            let Some(entry) = state.index.get(id) else { return Content::Gone };
            let bytes = entry.bytes;
            match entry.copies[Level::Ram] {
                // not brought yet, or others took its place since
                Presence::Absent => match self.reach(&state, entry, (self.clock)()) {
                    Some((level, _)) if !asked => {
                        asked = true;
                        self.queue_load(&mut state, level, id);
                    }
                    _ => return Content::Gone,
                },
                Presence::Present => {
                    if let Some(file) = entry.whole.and_then(|pack| state.table.file(pack)) {
                        return Content::Ready(file, bytes);
                    }
                    let blocks = entry.blocks.clone();
                    let (names, batches) = (state.table.names(&blocks).collect(), state.table.batches(None, &blocks));
                    let stays = self.can_be_whole(&state, bytes);
                    state.promised[0] += if stays { bytes } else { 0 };
                    drop(state);
                    let memory = put_together(names, &batches).ok().flatten().map(Arc::new);
                    if stays {
                        self.keep_whole(id, &blocks, bytes, memory.clone());
                    }
                    return match memory.as_deref() {
                        Some(Memory::Whole(file, _)) => Content::Ready(file.clone(), bytes),
                        _ => Content::Gone,
                    };
                }
                Presence::Arriving => {}
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Content::Coming;
            }
            state = self.changed.wait_timeout(state, left).unwrap_or_else(PoisonError::into_inner).0;
        }
    }

    /// Whether RAM has room for a content in a file of its own, without anything leaving for it.
    pub(super) fn can_be_whole(&self, state: &State, bytes: u64) -> bool {
        bytes >= WHOLE && state.used(Level::Ram) + bytes <= self.policies[0].max
    }

    /// A content that was put together stays so, in the room that was promised, if its entry is still there.
    fn keep_whole(&self, id: Id, blocks: &[BlockId], bytes: u64, memory: Option<Arc<Memory>>) {
        let mut state = self.lock();
        state.promised[0] -= bytes;
        let waits = state.index.get(id).is_some_and(|entry| entry.copies.has(Level::Ram) && entry.whole.is_none());
        if let Some(memory) = memory.filter(|_| waits) {
            let pack = self.take_content(&mut state, blocks, memory);
            if let Some(entry) = state.index.get_mut(id) {
                entry.whole = pack;
            }
        }
    }

    /// A content is in RAM: from now on its blocks, which are held, are there. Returns its pack when it can be given whole.
    pub(super) fn take_content(&self, state: &mut State, blocks: &[BlockId], memory: Arc<Memory>) -> Option<Id> {
        let (id, whole) = (ram::random_id(), matches!(*memory, Memory::Whole(..)));
        let blocks = state.table.names(blocks).map(|name| (name.block, name.length)).collect();
        let pack = NewPack { id, blocks, memory: Some(memory), ..NewPack::default() };
        let older = state.table.add_pack(Level::Ram, (self.clock)(), pack);
        if whole {
            state.table.give_whole(id);
        }
        self.sweep(state, &older);
        whole.then_some(id)
    }

    /// Keeps in RAM a content of `bytes` bytes that an engine wrote, in the room that was reserved for it. Returns its
    /// blocks, held, and its pack when it can be given whole.
    pub(super) fn take_in(&self, written: &File, bytes: u64) -> io::Result<(Vec<BlockId>, Option<Id>)> {
        let taken = self.cut_up(written, bytes);
        let mut blocks = Vec::new();
        for part in taken.iter().flat_map(|(_, cut)| cut.chunks(TURN)) {
            let mut state = self.lock();
            let ids: Vec<BlockId> = part.iter().map(|(digest, length)| state.table.enter(*digest, *length)).collect();
            state.table.hold(Level::Ram, &ids);
            blocks.extend(ids);
        }
        let mut state = self.lock();
        state.promised[0] -= bytes;
        let whole = taken.map(|(memory, _)| self.take_content(&mut state, &blocks, memory));
        self.changed.notify_all();
        Ok((blocks, whole?))
    }

    /// The memory of a content, and its blocks in order.
    fn cut_up(&self, written: &File, bytes: u64) -> io::Result<(Arc<Memory>, Vec<Cut>)> {
        // the engine cannot change a file from here on; where it still could, or made it longer, this is a copy
        let file = if bytes < WHOLE { None } else { Memory::whole(written).ok() };
        let file = file.filter(|memory| memory.len() as u64 == bytes);
        let memory = Arc::new(file.map_or_else(|| Memory::read(written, bytes), Ok)?);
        let stretches: Vec<&[u8]> = memory.chunks(STRETCH as usize).collect();
        let cut = lanes::map(HANDS, stretches.len(), |_: &mut (), number| {
            let blocks = cut::blocks(stretches[number], self.config.block.0 as usize);
            Ok(blocks.map(|block| (digest::of(block), block.len() as u32)).collect::<Vec<_>>())
        })?;
        Ok((memory, cut.concat()))
    }
}

/// A content from its blocks in RAM; `None` when one is missing.
fn put_together(names: Vec<Name>, batches: &[Batch]) -> io::Result<Option<Memory>> {
    let draft = Draft::new(names.into_iter())?;
    lanes::map(HANDS, batches.len(), |own: &mut Scratch, number| match &batches[number] {
        Batch::Held(held) => draft.take(held, &mut own.expand),
        Batch::Stored(_) => Ok(()),
    })?;
    Ok(draft.seal())
}
