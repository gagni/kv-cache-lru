//! The packs of each level. A write makes one with the blocks that its level lacks. When too much of it is no longer used,
//! what still is moves to a new one; when nothing is, it is deleted.

use super::contents::HANDS;
use super::room::noted;
use super::{State, Store};
use crate::blocks::packs::{Fate, NewPack};
use crate::blocks::press::Compression;
use crate::blocks::{Batch, BlockId, Kept, Name};
use crate::meta::Pack;
use crate::policy::Level;
use crate::tiers::transfer::{self, Lost, Scratch};
use crate::tiers::ram::Memory;
use crate::tiers::{Id, ram};
use crate::{index, lanes, log};
use serde_json::json;
use std::io;
use std::sync::Arc;
use std::time::Instant;

/// Batches in one pack of RAM: a system only lets a process have so many of them, each with pages of its own.
const GATHERED: usize = 4;

impl Store {
    /// Writes blocks as a new pack in a bucket of a level outside RAM, compressed as it asks (`None`: as they are kept
    /// where they come from).
    pub(super) fn write_pack(&self, to: Level, bucket: &str, how: Option<Compression>, batches: &[Batch]) -> io::Result<NewPack> {
        let absent = || io::Error::other("a level that is not used");
        let (tier, id) = (self.tier(to).ok_or_else(absent)?, ram::random_id());
        let close = |own: &mut Scratch, number: usize, pack: &mut Vec<u8>| {
            let Scratch { bytes, shrink, expand } = own;
            let mut blocks = Vec::new();
            match &batches[number] {
                Batch::Held(held) => {
                    for (name, kept) in held {
                        let block = expand.expand(kept, name.length as usize)?;
                        let kept = how.map_or(&kept[..], |how| shrink.again(kept, block, self.policies[0].compression, how));
                        blocks.push((name.block, self.seal.close(&name.digest, kept, pack)?));
                    }
                }
                Batch::Stored(run) => {
                    let (from, before) = (self.tier(run.level).ok_or_else(absent)?, self.policies[run.level as usize].compression);
                    transfer::read(from, &self.seal, run, (bytes, expand), |name, kept, block| {
                        let kept = how.map_or(kept, |how| shrink.again(kept, block, before, how));
                        blocks.push((name.block, self.seal.close(&name.digest, kept, pack)?));
                        Ok(())
                    })?;
                }
            }
            Ok(blocks)
        };
        let blocks = transfer::write(tier, bucket, id, batches.len(), close)?;
        Ok(NewPack { id, bucket: bucket.into(), blocks, memory: None })
    }

    /// Blocks of RAM out of the packs that hold them, in new ones: compressed, or as they are (`None`).
    fn gather(&self, how: Option<Compression>, batches: &[Batch]) -> io::Result<Vec<NewPack>> {
        let packs: Vec<&[Batch]> = batches.chunks(GATHERED).collect();
        lanes::map(HANDS, packs.len(), |own: &mut Scratch, number| {
            let held = || packs[number].iter().flat_map(|batch| if let Batch::Held(held) = batch { &held[..] } else { &[] });
            let mut memory = Vec::with_capacity(held().map(|(_, kept)| kept.len()).sum());
            let close = |(name, kept): &(Name, Kept)| {
                let kept = how.map_or(&kept[..], |how| own.shrink.shrink(kept, how));
                memory.extend_from_slice(kept);
                (name.block, kept.len() as u32)
            };
            let blocks = held().map(close).collect();
            Ok(NewPack { id: ram::random_id(), blocks, memory: Some(Arc::new(Memory::blocks(memory))), ..NewPack::default() })
        })
    }

    /// Takes a pack that was made, in the table and, outside RAM, in the metadata.
    pub(super) fn add_pack(&self, state: &mut State, level: Level, pack: NewPack) {
        let written = (self.clock)();
        if level != Level::Ram {
            let row = |(block, bytes): &(BlockId, u32)| {
                let name = state.table.name(*block);
                (name.digest, name.length, *bytes)
            };
            let blocks = pack.blocks.iter().map(row).collect();
            noted(state.meta.save_pack(&Pack { id: pack.id, level, bucket: pack.bucket.clone(), written, blocks }));
        }
        let older = state.table.add_pack(level, written, pack);
        self.sweep(state, &older);
    }

    /// Does what these packs deserve: nothing, a deletion, or a new pack for what is still used.
    pub(super) fn sweep(&self, state: &mut State, ids: &[Id]) {
        let now = (self.clock)();
        let oldest = (now + 1).saturating_sub(self.config.max_age.0);
        let mut memory = Vec::new();
        for id in ids {
            match state.table.fate(*id, oldest) {
                Fate::Delete(level) => {
                    if let Some(tier) = self.tier(level) {
                        noted(state.meta.delete_pack(*id));
                        tier.delete(state.table.bucket(*id), *id);
                    }
                    memory.extend(state.table.remove_pack(*id));
                }
                Fate::Rewrite(level) if state.closed_until[level as usize] <= now => self.queue_rewrite(state, *id, level),
                _ => {}
            }
        }
        ram::close(memory);
    }

    /// Moves what is still used in a pack to a new one. For that time the level holds it twice.
    pub(super) fn rewrite(&self, id: Id, level: Level) {
        let mut state = self.lock();
        let blocks = state.table.alive(id);
        state.table.hold(level, &blocks);
        let batches = match level {
            Level::Ram => state.table.batches(None, &blocks),
            _ => state.table.runs(level, &blocks).into_iter().map(Batch::Stored).collect(),
        };
        // its room is the one that the new packs take
        let pinned = state.table.pin(std::iter::once(id));
        if !batches.is_empty() {
            // in the file of a content, nothing is compressed yet
            let how = state.table.file_bytes(id).map(|bytes| self.policies[0].compression(bytes));
            let bucket = state.table.bucket(id).to_string();
            drop(state);
            let started = Instant::now();
            let written = match level {
                Level::Ram => self.gather(how, &batches),
                _ => self.write_pack(level, &bucket, None, &batches).map(|pack| vec![pack]),
            };
            state = self.lock();
            match written {
                Ok(packs) => {
                    let seconds = started.elapsed().as_secs_f64();
                    self.metrics.moves.with_label_values(&[level.name(), "rewrite"]).observe(seconds);
                    for pack in packs {
                        // a content that came to RAM meanwhile can have brought them all
                        if level != Level::Ram || pack.blocks.iter().any(|(block, _)| state.table.is_from(level, *block, id)) {
                            self.add_pack(&mut state, level, pack);
                        }
                    }
                }
                Err(error) => self.blame(&mut state, level, "rewrite", &error),
            }
        }
        state.table.unpin(&pinned);
        state.table.set_moving(id, false);
        let mut left = state.table.release(level, &blocks);
        if state.table.is_due(id) {
            state.table.purge(&left);
        }
        left.push(id);
        self.sweep(&mut state, &left);
        self.end_move(state);
    }

    /// A move failed: gives up the pack that could not be read, or leaves the level alone for a while.
    pub(super) fn blame(&self, state: &mut State, level: Level, way: &str, error: &io::Error) {
        let Some(pack) = Lost::pack(error) else { return self.rest(state, level, way, error) };
        // another move may have given it up already
        let Some(level) = state.table.lose(pack) else { return };
        self.metrics.failures.with_label_values(&[level.name(), way]).inc();
        log::warn("a lost or damaged pack was given up", json!({ "tier": level.name(), "error": error.to_string() }));
        let State { index, table, .. } = &*state;
        let needs = |entry: &index::Entry| entry.copies.has(level) && !table.has_all(level, &entry.blocks);
        let broken: Vec<Id> = index.iter().filter(|(_, entry)| needs(entry)).map(|(id, _)| id).collect();
        for id in broken {
            self.drop_copy(state, id, level, "damaged");
        }
        self.sweep(state, &[pack]);
    }
}
