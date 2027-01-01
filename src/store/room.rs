//! What leaves a level, and where it goes: the lowest score first, one level down when that is worth it.

use super::{State, Store};
use crate::index::{Entry, Presence};
use crate::log;
use crate::policy::Level;
use crate::tiers::Id;
use serde_json::json;
use std::sync::{MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// How an entry can leave a level.
pub(super) enum WayOut {
    /// It has another copy.
    Drop,
    /// A copy is on its way to a lower level.
    Follow,
    Move(Level),
    Delete,
}

impl Store {
    /// Waits until `need` more bytes fit at a level, sending away what scores less than `score`. The flag is false when
    /// they do not fit in time.
    pub(super) fn make_room<'a>(
        &'a self,
        mut state: MutexGuard<'a, State>,
        level: Level,
        need: u64,
        score: f64,
        patience: Duration,
    ) -> (MutexGuard<'a, State>, bool) {
        let deadline = Instant::now() + patience;
        loop {
            let over = self.over(&state, level, need);
            if over == 0 {
                return (state, true);
            }
            let leaving = leaving(&state, level);
            if leaving < over {
                if self.send_away(&mut state, level, score) {
                    continue;
                }
                if leaving == 0 {
                    return (state, false);
                }
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return (state, false);
            }
            state = self.changed.wait_timeout(state, left).unwrap_or_else(PoisonError::into_inner).0;
        }
    }

    /// Brings a level back under its limits, those of a smaller setting or of a disk that others fill.
    pub(super) fn shrink(&self, state: &mut State, level: Level) {
        while self.over(state, level, 0) > leaving(state, level) && self.send_away(state, level, f64::INFINITY) {}
    }

    /// Bytes to free at a level before `need` more fit.
    fn over(&self, state: &State, level: Level, need: u64) -> u64 {
        let limit = (state.used[level as usize] + need).saturating_sub(self.policies[level as usize].max);
        // `need` counts at least one byte, so that a full disk shows
        let spare = self.tier(level).map_or(u64::MAX, |tier| tier.spare());
        limit.max(need.max(1).saturating_sub(spare))
    }

    /// Starts the departure of the entry with the lowest score, under `than`, that can leave the level.
    fn send_away(&self, state: &mut State, level: Level, than: f64) -> bool {
        let now = (self.clock)();
        let mut order: Vec<(f64, Id)> = (state.index.iter())
            .filter(|(_, entry)| entry.copies.has(level) && entry.leaving.is_none() && entry.score < than)
            .map(|(id, entry)| (entry.score, id))
            .collect();
        order.sort_unstable_by(|one, other| one.0.total_cmp(&other.0));
        for (_, id) in order {
            let way = state.index.get(id).and_then(|entry| self.way_out(state, entry, level, now));
            if let Some(way) = way {
                self.leave(state, id, level, way, "full");
                return true;
            }
        }
        false
    }

    pub(super) fn way_out(&self, state: &State, entry: &Entry, level: Level, now: u64) -> Option<WayOut> {
        match self.next_home(state, entry, level, now) {
            Some(to) => Some(match entry.copies[to] {
                Presence::Present => WayOut::Drop,
                Presence::Arriving => WayOut::Follow,
                Presence::Absent => WayOut::Move(to),
            }),
            None if entry.kept_until > now => None,
            None if level != Level::Ram && entry.copies[Level::Ram] != Presence::Absent => Some(WayOut::Drop),
            None => Some(WayOut::Delete),
        }
    }

    pub(super) fn leave(&self, state: &mut State, id: Id, level: Level, way: WayOut, why: &str) {
        match way {
            WayOut::Drop => self.drop_copy(state, id, level, why),
            WayOut::Delete => self.delete(state, id, why),
            WayOut::Follow | WayOut::Move(_) => {
                if let Some(entry) = state.index.get_mut(id) {
                    entry.leaving = Some(level);
                }
                if let WayOut::Move(to) = way {
                    self.queue_write(state, id, to);
                }
            }
        }
    }

    /// The fastest level below `from` where the entry is, or that takes it.
    fn next_home(&self, state: &State, entry: &Entry, from: Level, now: u64) -> Option<Level> {
        from.below().iter().copied().find(|level| {
            let takes = || {
                let promised = entry.kept_until > now;
                state.closed_until[*level as usize] <= now
                    && ((promised && *level == entry.home) || self.admits(state, entry, *level))
                    && (promised || self.has_place(state, entry, *level, now))
            };
            entry.copies[*level] != Presence::Absent || takes()
        })
    }

    /// The lowest level whose rules accept the entry; RAM when no other does.
    pub(super) fn deepest_home(&self, state: &State, entry: &Entry) -> Level {
        let lowest = Level::Ram.below().iter().rev().copied().find(|level| self.admits(state, entry, *level));
        lowest.unwrap_or(Level::Ram)
    }

    fn admits(&self, state: &State, entry: &Entry, level: Level) -> bool {
        let load_seconds = state.speeds[level as usize].seconds(entry.bytes);
        self.policies[level as usize].admits(entry.tokens, entry.bytes, entry.read_seconds, load_seconds)
    }

    /// Whether the entry fits at a level, at the cost of lower scores only.
    fn has_place(&self, state: &State, entry: &Entry, level: Level, now: u64) -> bool {
        let over = self.over(state, level, entry.bytes);
        let lower = state.index.iter().filter(|(_, other)| {
            other.copies.has(level) && other.leaving.is_none() && other.score < entry.score && other.kept_until <= now
        });
        over == 0 || lower.map(|(_, other)| other.bytes).sum::<u64>() >= over
    }

    /// Copies what is in RAM to the level where it would go, so that leaving RAM costs nothing.
    pub(super) fn copy_lower(&self, state: &mut State, id: Id, now: u64) {
        let Some(entry) = state.index.get(id).filter(|entry| entry.content.is_some()) else { return };
        if let Some(to) = self.next_home(state, entry, Level::Ram, now)
            && entry.copies[to] == Presence::Absent
        {
            self.queue_write(state, id, to);
        }
    }

    /// Where an entry would come from, and the seconds until it is in RAM.
    pub(super) fn reach(&self, state: &State, entry: &Entry, now: u64) -> Option<(Level, f64)> {
        if entry.copies.has(Level::Ram) {
            return Some((Level::Ram, 0.0));
        }
        let level = entry.copies.lower()?;
        let open = state.closed_until[level as usize] <= now;
        open.then(|| (level, state.speeds[level as usize].seconds(entry.bytes)))
    }

    /// Gives up the copy of a level; the entry goes with its last one.
    pub(super) fn drop_copy(&self, state: &mut State, id: Id, level: Level, why: &str) {
        let Some(entry) = state.index.get_mut(id).filter(|entry| entry.copies.has(level)) else { return };
        entry.copies[level] = Presence::Absent;
        if entry.leaving == Some(level) {
            entry.leaving = None;
        }
        state.used[level as usize] -= entry.bytes;
        self.metrics.departures.with_label_values(&[level.name(), why]).inc();
        match self.tier(level) {
            None => entry.content = None,
            Some(tier) => tier.delete(id),
        }
        let lower = entry.copies.lower().is_some();
        if level != Level::Ram {
            let written = if lower { state.meta.save(id, entry) } else { state.meta.delete(id) };
            noted(written);
        }
        if !lower && !entry.copies.has(Level::Ram) {
            state.index.remove(id);
        }
        self.changed.notify_all();
    }

    /// Deletes an entry everywhere. A copy on its way is given up by its own move, which finds the entry gone.
    pub(super) fn delete(&self, state: &mut State, id: Id, why: &str) {
        let Some(entry) = state.index.remove(id) else { return };
        for level in Level::ALL.into_iter().filter(|level| entry.copies.has(*level)) {
            state.used[level as usize] -= entry.bytes;
            self.metrics.departures.with_label_values(&[level.name(), why]).inc();
            if let Some(tier) = self.tier(level) {
                tier.delete(id);
            }
        }
        if entry.copies.lower().is_some() {
            noted(state.meta.delete(id));
        }
        self.changed.notify_all();
    }
}

/// Bytes that are about to leave a level.
fn leaving(state: &State, level: Level) -> u64 {
    state.index.iter().filter(|(_, entry)| entry.leaving == Some(level)).map(|(_, entry)| entry.bytes).sum()
}

/// A row that could not be written costs an entry at the next start, nothing now.
pub(super) fn noted(written: std::io::Result<()>) {
    if let Err(error) = written {
        log::error("the metadata could not be written", json!({ "error": error.to_string() }));
    }
}
