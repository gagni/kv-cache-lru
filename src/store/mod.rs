//! The entries of every engine and where they are. The requests of the engines end here; `contents.rs` cuts what they
//! bring and gives what they ask for, `room.rs` decides what leaves a level, `moves.rs` carries the contents
//! between levels, `packs.rs` keeps the files of those outside RAM, `cleaner.rs` applies the durations.

mod cleaner;
mod contents;
mod moves;
mod packs;
mod room;
mod start;
mod stats;

pub use start::Tiers;
pub use stats::{LevelStats, Stats};

use crate::blocks::table::Table;
use crate::config::Config;
use crate::digest::{self, Prefixes};
use crate::index::{Copies, Entry, Index, Point, Presence};
use crate::meta::Meta;
use crate::metrics::Metrics;
use crate::policy::{LEVELS, Level, Policy, score_after_use};
use crate::speed::Speed;
use crate::tiers::seal::Seal;
use crate::tiers::{Id, Tier, ram};
use moves::{Lower, Move};
use std::collections::HashMap;
use std::fs::File;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// Milliseconds since 1970; tests bring their own.
pub type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

/// How long an engine that brings a context waits for room in RAM.
const PATIENCE: Duration = Duration::from_secs(2);

pub struct Store {
    config: Config,
    policies: [Policy; LEVELS],
    lower: [Option<Lower>; LEVELS],
    /// The packs to write again at each level. Apart from the other moves: those can wait for the room that these give.
    rewrites: [Option<Sender<Move>>; LEVELS],
    seal: Seal,
    clock: Clock,
    state: Mutex<State>,
    /// Told whenever a move ends.
    changed: Condvar,
    threads: Mutex<Vec<std::thread::JoinHandle<()>>>,
    /// The cleaner runs as long as this sender is there.
    cleaner: Mutex<Option<Sender<()>>>,
    pub metrics: Metrics,
    /// Held as long as the store is: two daemons over one folder would delete each other's contents.
    _lock: File,
}

struct State {
    index: Index,
    table: Table,
    meta: Meta,
    /// Bytes of each level that are given and not taken yet: reservations, and blocks on their way.
    promised: [u64; LEVELS],
    speeds: [Speed; LEVELS],
    /// Until when a level is left alone after a failure.
    closed_until: [u64; LEVELS],
    reserved: HashMap<Id, (File, u64)>,
    /// Contents and packs queued or on their way.
    moves: usize,
}

impl State {
    fn used(&self, level: Level) -> u64 {
        self.table.bytes(level) + self.promised[level as usize]
    }
}

/// A context an engine wants to keep, once its content is written.
#[derive(Clone, Debug, Default)]
pub struct Put {
    pub space: String,
    pub owner: String,
    pub shared: bool,
    /// Positions the engine can start again from.
    pub points: Vec<u64>,
    /// Which of them tells the conversation; the last one by default.
    pub turn: Option<u64>,
    /// Milliseconds the context is sure to stay after its last use; the settings' default otherwise.
    pub keep: Option<u64>,
    pub read_seconds: f64,
}

/// What an engine is about to read.
#[derive(Clone, Debug, Default)]
pub struct Ask {
    pub space: String,
    /// Tokens the engine has already.
    pub floor: u64,
    /// The last position it can start from.
    pub limit: u64,
    pub tokens_per_second: f64,
    pub keep: Option<u64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Found {
    pub id: Id,
    /// Where to start from.
    pub at: u64,
    /// What the whole state holds: `at`, or more.
    pub tokens: u64,
    pub bytes: u64,
    /// The level it comes from, and the seconds until it is in RAM.
    pub level: Level,
    pub wait: f64,
}

#[derive(Debug)]
pub enum Content {
    Ready(Arc<File>, u64),
    Coming,
    Gone,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// Shorter than `ram.min_tokens`.
    TooShort,
    /// Larger than the RAM it is allowed.
    TooLarge,
    /// The RAM is full of what cannot leave, or the levels below are too slow.
    NoRoom,
    /// The reservation is unknown, or the request does not hold together.
    Invalid,
}

impl Store {
    /// A content of `bytes` bytes is about to come: room is made, and its memory given to be written.
    pub fn reserve(&self, tokens: u64, bytes: u64) -> Result<(Id, File), Refusal> {
        let refuse = |refusal: Refusal, what| {
            self.metrics.refusals.with_label_values(&[what]).inc();
            Err(refusal)
        };
        if tokens < self.policies[0].min_tokens {
            return refuse(Refusal::TooShort, "short context");
        }
        if bytes > self.policies[0].max || bytes == 0 {
            return refuse(Refusal::TooLarge, "large context");
        }
        let (mut state, roomy) = self.make_room(self.lock(), Level::Ram, bytes, f64::INFINITY, PATIENCE);
        if !roomy {
            return refuse(Refusal::NoRoom, "no room");
        }
        state.promised[0] += bytes;
        drop(state);
        let allocated = ram::allocate(bytes).and_then(|file| Ok((file.try_clone()?, file)));
        let mut state = self.lock();
        let Ok((shared, file)) = allocated else {
            state.promised[0] -= bytes;
            return refuse(Refusal::NoRoom, "no memory");
        };
        let id = loop {
            let id = ram::random_id();
            if state.index.get(id).is_none() && !state.reserved.contains_key(&id) {
                break id;
            }
        };
        state.reserved.insert(id, (file, bytes));
        Ok((id, shared))
    }

    /// The engine gave up before it had written the content.
    pub fn release(&self, id: Id) {
        let mut state = self.lock();
        if let Some((_, bytes)) = state.reserved.remove(&id) {
            state.promised[0] -= bytes;
            self.changed.notify_all();
        }
    }

    /// The content is written: keeps it as the state after `tokens`. Returns until when it is guaranteed (0: it is not).
    pub fn commit(&self, id: Id, put: Put, tokens: &[u8]) -> Result<u64, Refusal> {
        let length = (tokens.len() / digest::TOKEN_BYTES) as u64;
        let Some(points) = points(&put, length) else {
            self.release(id);
            return Err(Refusal::Invalid);
        };
        let Some((written, bytes)) = self.lock().reserved.remove(&id) else { return Err(Refusal::Invalid) };
        let (blocks, whole) = self.take_in(&written, bytes).map_err(|_| Refusal::Invalid)?;
        let prefixes = Prefixes::new(tokens);
        let files = prefixes.files();
        let point = |position| Point { position, digest: prefixes.at(position), file: files[(position / digest::FILE) as usize] };

        let now = (self.clock)();
        let mut entry = Entry {
            // a start many have in common belongs to nobody
            owner: if put.shared { String::new() } else { digest::owner(&put.owner) },
            shared: put.shared,
            tokens: length,
            turn: put.turn.unwrap_or(length),
            points: points.into_iter().map(point).collect(),
            bytes,
            blocks: blocks.into(),
            whole,
            read_seconds: put.read_seconds,
            created: now,
            used: now,
            score: 0.0,
            kept_until: 0,
            home: Level::Ram,
            copies: Copies::NONE,
            leaving: None,
            next_try: 0,
            late: false,
            space: put.space,
        };
        entry.copies[Level::Ram] = Presence::Present;
        let mut state = self.lock();
        // the earlier states of this conversation, or the same common start: their uses and their guarantee pass on
        let (mut earlier, mut before, mut lower) = (Vec::new(), None, false);
        for position in state.index.positions(&entry.space, &files, 1..=length) {
            for other in state.index.holders(&entry.space, &prefixes.at(position)) {
                let Some(old) = state.index.get(*other) else { continue };
                let same_kind = old.shared == entry.shared && (!entry.shared || old.tokens == entry.tokens);
                if old.turn == position && old.owner == entry.owner && same_kind {
                    before = Some(old.score.max(before.unwrap_or(f64::MIN)));
                    entry.kept_until = entry.kept_until.max(old.kept_until);
                    entry.home = entry.home.max(old.home);
                    lower |= Level::Ram.below().iter().any(|level| old.copies[*level] != Presence::Absent);
                    earlier.push(*other);
                }
            }
        }
        entry.score = score_after_use(before, now, self.config.half_life.0);
        if entry.kept_until <= now {
            entry.kept_until = 0;
        }
        state.index.insert(id, entry);
        if lower {
            // before they go: it only has to bring what they do not have there
            self.copy_lower(&mut state, id, now);
        }
        for old in earlier {
            self.delete(&mut state, old, "replaced");
        }
        let kept_until = self.guarantee(&mut state, id, put.keep, now);
        if kept_until > now {
            self.copy_lower(&mut state, id, now);
        }
        self.changed.notify_all();
        Ok(kept_until)
    }

    /// The stored state that saves the most time for this prompt, if any. Outside RAM, it starts to come back.
    pub fn find(&self, ask: &Ask, tokens: &[u8]) -> Option<Found> {
        let limit = ask.limit.min((tokens.len() / digest::TOKEN_BYTES) as u64);
        let prefixes = Prefixes::new(tokens);
        let positions = self.lock().index.positions(&ask.space, &prefixes.files(), ask.floor + 1..=limit);
        let digests: Vec<_> = positions.iter().map(|position| prefixes.at(*position)).collect();
        let now = (self.clock)();
        let mut state = self.lock();
        let mut best: Option<(f64, Found)> = None;
        for (position, digest) in positions.iter().zip(&digests) {
            for id in state.index.holders(&ask.space, digest) {
                let Some(entry) = state.index.get(*id) else { continue };
                let Some((level, wait)) = self.reach(&state, entry, now) else { continue };
                let saved = (position - ask.floor) as f64 / ask.tokens_per_second.max(1e-9) - wait;
                if saved > best.as_ref().map_or(0.0, |(most, _)| *most) {
                    best = Some((saved, Found { id: *id, at: *position, tokens: entry.tokens, bytes: entry.bytes, level, wait }));
                }
            }
        }
        let Some((_, mut found)) = best else {
            self.metrics.misses.inc();
            return None;
        };
        if let Some(entry) = state.index.get(found.id).filter(|_| found.level != Level::Ram) {
            // blocks of others that are in RAM do not have to come
            found.wait = state.speeds[found.level as usize].seconds(self.need(&state, Level::Ram, &entry.blocks));
        }
        let saved = (found.at - ask.floor) as f64 / ask.tokens_per_second.max(1e-9) - found.wait;
        self.metrics.hits.with_label_values(&[found.level.name()]).inc();
        self.metrics.hit_tokens.with_label_values(&[found.level.name()]).inc_by(found.at - ask.floor);
        self.metrics.saved_seconds.inc_by(saved);
        if let Some(entry) = state.index.get_mut(found.id) {
            entry.used = now;
            entry.score = score_after_use(Some(entry.score), now, self.config.half_life.0);
            entry.late = true;
            entry.leaving = None;
            if entry.copies[Level::Ram] == Presence::Absent {
                self.queue_load(&mut state, found.level, found.id);
            }
        }
        self.guarantee(&mut state, found.id, ask.keep, now);
        Some(found)
    }

    /// Deletes every context of a user, guaranteed or not.
    pub fn forget(&self, owner: &str) -> usize {
        let owner = digest::owner(owner);
        let mut state = self.lock();
        let theirs: Vec<Id> =
            state.index.iter().filter(|(_, entry)| !owner.is_empty() && entry.owner == owner).map(|(id, _)| id).collect();
        for id in &theirs {
            self.delete(&mut state, *id, room::ASKED);
        }
        theirs.len()
    }

    /// Guarantees an entry for `keep` from now on, when its level can hold that promise. Returns until when it is.
    fn guarantee(&self, state: &mut State, id: Id, keep: Option<u64>, now: u64) -> u64 {
        let Some(entry) = state.index.get(id) else { return 0 };
        let keep = keep.unwrap_or(self.config.guarantee.default.0).min(self.config.guarantee.longest.0);
        let until = now + keep;
        if keep == 0 || entry.kept_until >= until {
            return entry.kept_until;
        }
        if entry.kept_until <= now {
            let home = self.deepest_home(state, entry);
            let taken: u64 = (state.index.iter())
                .filter(|(other, entry)| *other != id && entry.kept_until > now && entry.home == home)
                .map(|(_, entry)| entry.bytes)
                .sum();
            let most = self.policies[home as usize].max as f64 * self.config.guarantee.share;
            if (taken + entry.bytes) as f64 > most {
                self.metrics.refusals.with_label_values(&["guarantee"]).inc();
                return 0;
            }
            if let Some(entry) = state.index.get_mut(id) {
                entry.home = home;
            }
        }
        if let Some(entry) = state.index.get_mut(id) {
            entry.kept_until = until;
            entry.late = true;
        }
        until
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn tier(&self, level: Level) -> Option<&dyn Tier> {
        self.lower[level as usize].as_ref().map(|lower| &*lower.tier)
    }
}

/// The positions to start again from, in order, the end included; `None` when one is past the end.
fn points(put: &Put, tokens: u64) -> Option<Vec<u64>> {
    let mut points = put.points.clone();
    points.extend([tokens, put.turn.unwrap_or(tokens)]);
    points.sort_unstable();
    points.dedup();
    (points[0] > 0 && points[points.len() - 1] == tokens).then_some(points)
}
