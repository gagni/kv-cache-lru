//! Contents on their way from one level to another. Each level outside RAM has its own threads, so that a slow upload
//! holds back neither the disk nor a load. The lock is never held during a transfer.

use super::room::noted;
use super::{State, Store};
use crate::index::Presence;
use crate::log;
use crate::policy::Level;
use crate::tiers::{Id, Tier, ram, transfer};
use serde_json::json;
use std::io::{self, ErrorKind};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// How long a level is left alone after a failure, in milliseconds.
pub(super) const REST: u64 = 60_000;
/// How long a move waits for room.
const PATIENCE: Duration = Duration::from_secs(60);

pub(super) enum Move {
    Write(Id),
    Load(Id),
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
                Ok(Move::Write(id)) => self.write(id, level),
                Ok(Move::Load(id)) => self.load(id, level),
                Ok(Move::Stop) | Err(_) => return,
            }
        }
    }

    pub(super) fn queue_write(&self, state: &mut State, id: Id, to: Level) {
        let Some(lower) = &self.lower[to as usize] else { return };
        if let Some(entry) = state.index.get_mut(id) {
            entry.copies[to] = Presence::Arriving;
            state.moves += 1;
            let _ = lower.writes.send(Move::Write(id));
        }
    }

    pub(super) fn queue_load(&self, state: &mut State, from: Level, id: Id) {
        if let Some(lower) = &self.lower[from as usize] {
            state.moves += 1;
            let _ = lower.loads.send(Move::Load(id));
        }
    }

    fn write(&self, id: Id, to: Level) {
        let Some(tier) = self.tier(to) else { return };
        let state = self.lock();
        let Some(entry) = state.index.get(id) else { return self.end_move(state) };
        let bytes = entry.bytes;
        let score = if entry.kept_until > (self.clock)() { f64::INFINITY } else { entry.score };
        let (mut state, roomy) = self.make_room(state, to, bytes, score, PATIENCE);
        let Some(entry) = state.index.get_mut(id) else { return self.end_move(state) };
        let (content, from) = (entry.content.clone(), entry.copies.lower());
        if !roomy || (content.is_none() && from.is_none()) {
            entry.copies[to] = Presence::Absent;
            entry.leaving = None;
            return self.end_move(state);
        }
        state.used[to as usize] += bytes;
        drop(state);

        let started = Instant::now();
        let written = match (content, from.and_then(|from| self.tier(from))) {
            (Some(content), _) => transfer::store(tier, &self.seal, id, &content, bytes),
            (None, Some(from)) => transfer::copy(from, tier, &self.seal, id, bytes),
            (None, None) => Err(io::Error::other("no copy to read")),
        };
        let seconds = started.elapsed().as_secs_f64();

        let mut state = self.lock();
        let State { index, meta, .. } = &mut *state;
        match (written, index.get_mut(id)) {
            (Ok(()), Some(entry)) => {
                self.metrics.moves.with_label_values(&[to.name(), "write"]).observe(seconds);
                entry.copies[to] = Presence::Present;
                let left = entry.leaving.filter(|level| *level < to);
                noted(meta.save(id, entry));
                if let Some(level) = left {
                    self.drop_copy(&mut state, id, level, "moved");
                }
            }
            (Ok(()), None) => {
                state.used[to as usize] -= bytes;
                tier.delete(id);
            }
            (Err(error), entry) => {
                if let Some(entry) = entry {
                    entry.copies[to] = Presence::Absent;
                    entry.leaving = None;
                }
                state.used[to as usize] -= bytes;
                self.rest(&mut state, to, "write", &error);
            }
        }
        self.end_move(state);
    }

    fn load(&self, id: Id, from: Level) {
        let Some(tier) = self.tier(from) else { return };
        let state = self.lock();
        let Some(entry) = state.index.get(id) else { return self.end_move(state) };
        let (bytes, checksum) = (entry.bytes, entry.checksum);
        let (mut state, roomy) = self.make_room(state, Level::Ram, bytes, f64::INFINITY, PATIENCE);
        let Some(entry) = state.index.get_mut(id) else { return self.end_move(state) };
        if !roomy {
            entry.copies[Level::Ram] = Presence::Absent;
            return self.end_move(state);
        }
        state.used[0] += bytes;
        drop(state);

        let started = Instant::now();
        let loaded = ram::allocate(bytes).and_then(|content| {
            transfer::load(tier, &self.seal, id, &content, bytes)?;
            if ram::checksum(&content, bytes)? != checksum {
                return Err(io::Error::new(ErrorKind::InvalidData, "a content that changed"));
            }
            Ok(content)
        });
        let seconds = started.elapsed().as_secs_f64();

        let mut state = self.lock();
        match (loaded, state.index.get_mut(id)) {
            (Ok(content), Some(entry)) => {
                entry.copies[Level::Ram] = Presence::Present;
                entry.content = Some(content.into());
                self.metrics.moves.with_label_values(&[from.name(), "load"]).observe(seconds);
                state.speeds[from as usize].learn(bytes, seconds);
            }
            (Ok(_), None) => state.used[0] -= bytes,
            (Err(error), entry) => {
                if let Some(entry) = entry {
                    entry.copies[Level::Ram] = Presence::Absent;
                }
                state.used[0] -= bytes;
                if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::InvalidData | ErrorKind::UnexpectedEof) {
                    self.metrics.failures.with_label_values(&[from.name(), "load"]).inc();
                    log::warn("a lost or damaged content was given up", json!({
                        "tier": from.name(), "error": error.to_string(),
                    }));
                    self.drop_copy(&mut state, id, from, "damaged");
                } else {
                    self.rest(&mut state, from, "load", &error);
                }
            }
        }
        self.end_move(state);
    }

    /// Leaves a level alone for a while: what needs it is refused or read again instead of waiting.
    pub(super) fn rest(&self, state: &mut State, level: Level, way: &str, error: &io::Error) {
        state.closed_until[level as usize] = (self.clock)() + REST;
        self.metrics.failures.with_label_values(&[level.name(), way]).inc();
        log::error("a level failed and is left alone for a minute", json!({
            "tier": level.name(), "way": way, "error": error.to_string(),
        }));
    }

    fn end_move(&self, mut state: std::sync::MutexGuard<State>) {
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
