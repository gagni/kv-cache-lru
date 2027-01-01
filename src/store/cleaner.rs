//! What time does to the entries: too old, unused for too long, no longer guaranteed, ready to be copied lower.

use super::room::noted;
use super::{State, Store};
use crate::policy::Level;
use crate::tiers::Id;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

impl Store {
    /// The cleaner's thread: a pass every second, until the sender is gone.
    pub(super) fn clean(&self, stop: &Receiver<()>) {
        while stop.recv_timeout(Duration::from_secs(1)) == Err(RecvTimeoutError::Timeout) {
            self.tick();
        }
    }

    pub fn tick(&self) {
        let now = (self.clock)();
        let mut state = self.lock();
        for id in state.index.ids() {
            self.age(&mut state, id, now);
        }
        for level in Level::ALL.into_iter().rev() {
            self.shrink(&mut state, level);
        }
        // the packs that grew too old, and those that could not be written again the last time
        let packs = state.table.restless((now + 1).saturating_sub(self.config.max_age.0));
        self.sweep(&mut state, &packs);
        self.save_late(&mut state);
    }

    fn age(&self, state: &mut State, id: Id, now: u64) {
        let Some(entry) = state.index.get_mut(id) else { return };
        if now >= entry.created + self.config.max_age.0 {
            return self.delete(state, id, "old");
        }
        if entry.kept_until != 0 && entry.kept_until <= now {
            entry.kept_until = 0;
            entry.late = true;
        }
        for level in Level::ALL {
            let Some(entry) = state.index.get(id) else { return };
            let unused = now >= entry.used + self.policies[level as usize].idle;
            if unused && entry.copies.has(level) && entry.is_settled()
                && let Some(way) = self.way_out(state, entry, level, now)
            {
                self.leave(state, id, level, way, "idle");
            }
        }
        if state.index.get(id).is_some_and(|entry| {
            entry.leaving.is_none() && now >= entry.next_try.max(entry.created + self.config.write_after.0)
        }) {
            self.copy_lower(state, id, now);
        }
    }

    /// Writes the rows of the entries used since the last pass.
    pub(super) fn save_late(&self, state: &mut State) {
        let State { index, meta, .. } = state;
        let late = |entry: &crate::index::Entry| entry.late && entry.copies.lower().is_some();
        if index.iter().any(|(_, entry)| late(entry)) {
            noted(meta.touch(index.iter().filter(|(_, entry)| late(entry))));
        }
        for (_, entry) in index.iter_mut() {
            entry.late = false;
        }
    }
}
