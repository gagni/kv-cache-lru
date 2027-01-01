//! Contents on their way from one level to another. Each level outside RAM has its own threads, so that a slow upload
//! holds back neither the disk nor a load. The lock is never held during a transfer. A content holds its blocks at the
//! level where it goes as soon as it is queued: those that are there already stay, and only the others move.

use super::room::noted;
use super::start::measure;
use super::{State, Store};
use crate::blocks::draft::Draft;
use crate::blocks::packs::NewPack;
use crate::blocks::press::Compression;
use crate::blocks::{Batch, BlockId};
use crate::index::Presence;
use crate::lanes;
use crate::log;
use crate::policy::Level;
use crate::tiers::ram::Memory;
use crate::tiers::transfer::{self, Scratch};
use crate::tiers::{Id, Tier, ram};
use serde_json::json;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// How long a level is left alone after a failure, in milliseconds.
pub(super) const REST: u64 = 60_000;
/// How long a move waits for room.
const PATIENCE: Duration = Duration::from_secs(60);

pub(super) enum Move {
    /// An entry and its blocks, held where it goes.
    Write(Id, Arc<[BlockId]>),
    Load(Id, Arc<[BlockId]>),
    Rewrite(Id),
    Stop,
}

/// A level outside RAM and the queues of its threads.
pub(super) struct Lower {
    pub tier: Box<dyn Tier>,
    pub writes: Sender<Move>,
    pub loads: Sender<Move>,
}

impl Store {
    /// A thread of a level: one move after the other.
    pub(super) fn carry(&self, level: Level, queue: &Mutex<Receiver<Move>>) {
        loop {
            let next = queue.lock().unwrap_or_else(PoisonError::into_inner).recv();
            match next {
                Ok(Move::Write(id, blocks)) => self.write(id, &blocks, level),
                Ok(Move::Load(id, blocks)) => self.load(id, &blocks, level),
                Ok(Move::Rewrite(pack)) => self.rewrite(pack, level),
                Ok(Move::Stop) | Err(_) => return,
            }
        }
    }

    pub(super) fn queue_write(&self, state: &mut State, id: Id, to: Level) {
        let Some(lower) = &self.lower[to as usize] else { return };
        if let Some(entry) = state.index.get_mut(id) {
            entry.copies[to] = Presence::Arriving;
            state.table.hold(to, &entry.blocks);
            state.moves += 1;
            let _ = lower.writes.send(Move::Write(id, entry.blocks.clone()));
        }
    }

    pub(super) fn queue_load(&self, state: &mut State, from: Level, id: Id) {
        let Some(lower) = &self.lower[from as usize] else { return };
        if let Some(entry) = state.index.get_mut(id) {
            entry.copies[Level::Ram] = Presence::Arriving;
            state.table.hold(Level::Ram, &entry.blocks);
            state.moves += 1;
            let _ = lower.loads.send(Move::Load(id, entry.blocks.clone()));
        }
    }

    pub(super) fn queue_rewrite(&self, state: &mut State, pack: Id, level: Level) {
        let Some(rewrites) = &self.rewrites[level as usize] else { return };
        state.table.set_moving(pack, true);
        state.moves += 1;
        let _ = rewrites.send(Move::Rewrite(pack));
    }

    /// What the missing blocks of a content can take at a level, at most.
    pub(super) fn need(&self, state: &State, level: Level, blocks: &[BlockId]) -> u64 {
        state.table.lacking_bytes(level, blocks, if level == Level::Ram { 0 } else { self.seal.extra() })
    }

    fn write(&self, id: Id, blocks: &[BlockId], to: Level) {
        let state = self.lock();
        let (need, score) = state.index.get(id).map_or((0, 0.0), |entry| {
            let promised = entry.kept_until > (self.clock)();
            (self.need(&state, to, blocks), if promised { f64::INFINITY } else { entry.score })
        });
        let (mut state, roomy) = self.make_room(state, to, need, score, PATIENCE);
        let (mut written, mut left) = (Ok(()), Vec::new());
        if let Some(entry) = state.index.get(id).filter(|_| roomy && need > 0) {
            let (how, space) = (self.policies[to as usize].compression(entry.bytes), entry.space.clone());
            let batches = state.table.batches(entry.copies.lower(), &state.table.lacking(to, blocks));
            left = state.table.pin(batches.iter().filter_map(Batch::pack));
            state.promised[to as usize] += need;
            drop(state);
            let bucket = self.bucket(to, &space);
            let started = Instant::now();
            let pack = bucket.and_then(|bucket| self.write_pack(to, &bucket, Some(how), &batches));
            let seconds = started.elapsed().as_secs_f64();
            state = self.lock();
            state.promised[to as usize] -= need;
            state.table.unpin(&left);
            written = pack.map(|pack| {
                self.metrics.moves.with_label_values(&[to.name(), "write"]).observe(seconds);
                self.add_pack(&mut state, to, pack);
            });
        }
        let there = written.is_ok() && state.table.has_all(to, blocks);
        let State { index, table, meta, .. } = &mut *state;
        match index.get_mut(id) {
            Some(entry) if there => {
                entry.copies[to] = Presence::Present;
                noted(meta.save(id, entry, &table.digests(blocks)));
                if let Some((level, _)) = entry.leaving.filter(|(level, _)| *level < to) {
                    self.drop_copy(&mut state, id, level, "moved");
                }
            }
            entry => {
                if let Some(entry) = entry {
                    entry.copies[to] = Presence::Absent;
                    entry.leaving = None;
                }
                left.extend(table.release(to, blocks));
            }
        }
        if let Err(error) = &written {
            self.blame(&mut state, to, "write", error);
        }
        self.sweep(&mut state, &left);
        self.end_move(state);
    }

    /// The bucket for the contents of a space. The first one tells how fast the level is, when nothing did at the start.
    fn bucket(&self, level: Level, space: &str) -> io::Result<String> {
        let Some(tier) = self.tier(level) else { return Ok(String::new()) };
        let bucket = tier.bucket(space)?;
        if !self.lock().speeds[level as usize].is_known() {
            let speed = measure(level, tier, &bucket, &self.seal)?;
            self.lock().speeds[level as usize] = speed;
        }
        Ok(bucket)
    }

    fn load(&self, id: Id, blocks: &[BlockId], from: Level) {
        let state = self.lock();
        let need = state.index.get(id).map_or(0, |_| self.need(&state, Level::Ram, blocks));
        let (mut state, roomy) = self.make_room(state, Level::Ram, need, f64::INFINITY, PATIENCE);
        let (mut loaded, mut left, mut whole) = (Ok(()), Vec::new(), None);
        if let Some(bytes) = state.index.get(id).filter(|_| roomy && need > 0).map(|entry| entry.bytes) {
            let batches = state.table.batches(Some(from), blocks);
            left = state.table.pin(batches.iter().filter_map(Batch::pack));
            // in a file of its own, unless RAM only has room for what it lacks
            let can = self.can_be_whole(&state, bytes);
            let draft = if can { Draft::new(state.table.names(blocks)).ok() } else { None };
            let promised = AtomicU64::new(if draft.is_some() { bytes } else { need });
            state.promised[0] += promised.load(Ordering::Relaxed);
            drop(state);
            let started = Instant::now();
            loaded = self.bring(from, &batches, self.policies[0].compression(bytes), draft.as_ref(), &promised);
            let memory = draft.and_then(Draft::seal);
            let seconds = started.elapsed().as_secs_f64();
            state = self.lock();
            state.promised[0] -= promised.into_inner();
            state.table.unpin(&left);
            whole = memory.and_then(|memory| self.take_content(&mut state, blocks, Arc::new(memory)));
            if loaded.is_ok() {
                self.metrics.moves.with_label_values(&[from.name(), "load"]).observe(seconds);
                state.speeds[from as usize].learn(need, seconds);
            }
        }
        let there = loaded.is_ok() && state.table.has_all(Level::Ram, blocks);
        let State { index, table, .. } = &mut *state;
        match index.get_mut(id) {
            Some(entry) if there => {
                entry.copies[Level::Ram] = Presence::Present;
                entry.whole = whole;
            }
            entry => {
                if let Some(entry) = entry {
                    entry.copies[Level::Ram] = Presence::Absent;
                }
                whole.into_iter().for_each(|pack| table.let_go(pack));
                left.extend(table.release(Level::Ram, blocks));
            }
        }
        if let Err(error) = &loaded {
            self.blame(&mut state, from, "load", error);
        }
        self.sweep(&mut state, &left);
        self.end_move(state);
    }

    /// Reads several runs at once: in the draft of a content, with what RAM has of it; or as packs of RAM, each of which
    /// takes its part of what was promised.
    fn bring(
        &self,
        from: Level,
        batches: &[Batch],
        how: Compression,
        draft: Option<&Draft>,
        promised: &AtomicU64,
    ) -> io::Result<()> {
        let Some(tier) = self.tier(from) else { return Ok(()) };
        let before = self.policies[from as usize].compression;
        lanes::map(tier.lanes(), batches.len(), |own, number| {
            let Scratch { bytes, shrink, expand } = own;
            let run = match &batches[number] {
                Batch::Stored(run) => run,
                Batch::Held(held) => return draft.map_or(Ok(()), |draft| draft.take(held, expand)),
            };
            if let Some(draft) = draft {
                return transfer::read(tier, &self.seal, run, (bytes, expand), |name, _, block| draft.write(name.block, block));
            }
            let length = run.blocks.iter().map(|(name, _)| u64::from(name.length)).sum();
            let (mut blocks, mut memory) = (Vec::new(), Vec::with_capacity(length as usize));
            transfer::read(tier, &self.seal, run, (bytes, expand), |name, kept, block| {
                let kept = shrink.again(kept, block, before, how);
                memory.extend_from_slice(kept);
                blocks.push((name.block, kept.len() as u32));
                Ok(())
            })?;
            let memory = Some(Arc::new(Memory::blocks(memory)));
            let pack = NewPack { id: ram::random_id(), blocks, memory, ..NewPack::default() };
            let mut state = self.lock();
            self.add_pack(&mut state, Level::Ram, pack);
            state.promised[0] -= length;
            promised.fetch_sub(length, Ordering::Relaxed);
            Ok(())
        })?;
        Ok(())
    }

    /// Leaves a level alone for a while: what needs it is refused or read again instead of waiting.
    pub(super) fn rest(&self, state: &mut State, level: Level, way: &str, error: &io::Error) {
        state.closed_until[level as usize] = (self.clock)() + REST;
        self.metrics.failures.with_label_values(&[level.name(), way]).inc();
        log::error("a level failed and is left alone for a minute", json!({
            "tier": level.name(), "way": way, "error": error.to_string(),
        }));
    }

    pub(super) fn end_move(&self, mut state: MutexGuard<State>) {
        state.moves -= 1;
        drop(state);
        self.changed.notify_all();
    }

    /// Waits until nothing is on its way, `patience` at most.
    pub fn settle(&self, patience: Duration) -> bool {
        let state = self.lock();
        let settled = self.changed.wait_timeout_while(state, patience, |state| state.moves > 0);
        !settled.unwrap_or_else(PoisonError::into_inner).1.timed_out()
    }
}
