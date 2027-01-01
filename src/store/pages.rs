//! Pages, for the engines that cut every context in equal parts. A page is found by a digest that the engine gives it, of
//! all it stands for: its own tokens and those before. Pages that follow each other come in one content, a run.

use super::room::WayOut;
use super::{Refusal, State, Store};
use crate::digest::{self, Digest};
use crate::index::{Entry, Point, Presence};
use crate::policy::{LEVELS, Level, score_after_use};
use crate::tiers::Id;
use std::fs::File;

/// Pages an engine wants to keep, once their content is written.
#[derive(Clone, Debug, Default)]
pub struct PutPages {
    pub space: String,
    pub owner: String,
    /// The pages of the same context before these, from its first one.
    pub before: Vec<Digest>,
    /// Each page and its bytes, in the order of the content.
    pub pages: Vec<(Digest, u64)>,
    /// What the context holds at the end of these pages, or more.
    pub tokens: u64,
    pub keep: Option<u64>,
    pub read_seconds: f64,
}

/// Pages an engine looks for.
#[derive(Clone, Debug, Default)]
pub struct AskPages {
    pub space: String,
    /// The pages of the same context that it has already.
    pub before: Vec<Digest>,
    /// In the order of the context.
    pub pages: Vec<Digest>,
    pub tokens_per_page: u64,
    pub tokens_per_second: f64,
    pub keep: Option<u64>,
    /// Those that are worth it count as used, and those before.
    pub used: bool,
    /// Those that are worth it and that are not in RAM start to come.
    pub bring: bool,
}

/// Where a page is: a part of a content.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Page {
    pub id: Id,
    pub at: u64,
    pub bytes: u64,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct FoundPages {
    /// In the order they were asked for.
    pub pages: Vec<Option<Page>>,
    /// How many of them, without a hole from the first one on, save the most time.
    pub worth: usize,
    /// The seconds until those are in RAM.
    pub wait: f64,
}

/// What the last use of a context tells of its runs.
struct Use {
    tokens: u64,
    keep: Option<u64>,
    now: u64,
}

impl Store {
    /// A run of `bytes` bytes is about to come, after these pages of its context. None of them is deleted to make its room,
    /// since it would be of no use without them: there is no room for it then.
    pub fn reserve_pages(&self, space: &str, before: &[Digest], bytes: u64) -> Result<(Id, File), Refusal> {
        let now = (self.clock)();
        let state = self.lock();
        let only_here = |entry: &&Entry| {
            entry.copies.has(Level::Ram) && matches!(self.way_out(&state, entry, Level::Ram, now), Some(WayOut::Delete))
        };
        let before = runs(&state, space, before).into_iter().filter_map(|id| state.index.get(id)).filter(only_here);
        let score = before.map(|entry| entry.score).fold(f64::INFINITY, f64::min);
        drop(state);
        self.allot(bytes, score)
    }

    /// The content is written: keeps its pages. Returns until when they are guaranteed (0: they are not).
    pub fn commit_pages(&self, id: Id, put: PutPages) -> Result<u64, Refusal> {
        let mut end = 0_u64;
        let mut point = |(digest, bytes): &(Digest, u64)| {
            end = end.saturating_add(*bytes);
            Point { position: end, digest: *digest, file: Digest::default() }
        };
        let points: Vec<Point> = put.pages.iter().map(&mut point).collect();
        let whole = self.lock().reserved.get(&id).is_some_and(|(_, bytes)| *bytes == end);
        if !whole || put.pages.iter().any(|(_, bytes)| *bytes == 0) {
            self.release(id);
            return Err(Refusal::Invalid);
        }
        let Some((written, bytes)) = self.lock().reserved.remove(&id) else { return Err(Refusal::Invalid) };
        let content = self.take_in(&written, bytes).map_err(|_| Refusal::Invalid)?;

        let now = (self.clock)();
        let score = score_after_use(None, now, self.config.half_life.0);
        let mut state = self.lock();
        let before = runs(&state, &put.space, &put.before);
        self.hold(&mut state, &before, score, &Use { tokens: put.tokens, keep: put.keep, now });
        let entry = Entry {
            owner: digest::owner(&put.owner),
            tokens: put.tokens,
            points,
            read_seconds: put.read_seconds,
            score,
            ..Entry::arrived(put.space, bytes, content, now)
        };
        state.index.insert(id, entry);
        let kept_until = self.guarantee(&mut state, id, put.keep, now);
        if kept_until > now {
            self.copy_lower(&mut state, id, now);
        }
        self.changed.notify_all();
        Ok(kept_until)
    }

    /// Where these pages are, and how many of them are worth loading.
    pub fn find_pages(&self, ask: &AskPages) -> FoundPages {
        let now = (self.clock)();
        let mut state = self.lock();
        let places: Vec<_> = ask.pages.iter().map(|digest| self.place(&state, &ask.space, digest, now)).collect();

        // a content comes whole, and those of a level one after the other
        let (mut comes, mut waits, mut wait) = (Vec::<(Id, Level)>::new(), [0.0; LEVELS], 0.0);
        let (mut found, mut most, mut needed) = (FoundPages::default(), 0.0, 0);
        for (number, (level, page)) in places.iter().map_while(|place| *place).enumerate() {
            if !comes.iter().rev().any(|(id, _)| *id == page.id) {
                comes.push((page.id, level));
                if level != Level::Ram {
                    let (speed, bytes) = (state.speeds[level as usize], state.index.get(page.id).map_or(0, |entry| entry.bytes));
                    let first = waits[level as usize] == 0.0;
                    waits[level as usize] += if first { speed.seconds(bytes) } else { bytes as f64 / speed.bytes_per_second };
                    wait = waits.iter().sum();
                }
            }
            let saved = ((number + 1) as u64 * ask.tokens_per_page) as f64 / ask.tokens_per_second.max(1e-9) - wait;
            if saved > most {
                (most, needed) = (saved, comes.len());
                (found.worth, found.wait) = (number + 1, wait);
            }
        }
        comes.truncate(needed);
        found.pages = places.iter().map(|place| place.map(|(_, page)| page)).collect();

        if ask.used {
            self.count(ask, &places[..found.worth], most);
            let mut chain = runs(&state, &ask.space, &ask.before);
            for (id, _) in &comes {
                if let Some(entry) = state.index.get_mut(*id) {
                    entry.score = score_after_use(Some(entry.score), now, self.config.half_life.0);
                }
                chain.push(*id);
            }
            let tokens = (ask.before.len() + found.worth) as u64 * ask.tokens_per_page;
            self.hold(&mut state, &chain, f64::MIN, &Use { tokens, keep: ask.keep, now });
        }
        if ask.bring {
            self.bring_runs(&mut state, &comes);
        }
        found
    }

    /// The fastest level that gives a page, and where it is there.
    fn place(&self, state: &State, space: &str, digest: &Digest, now: u64) -> Option<(Level, Page)> {
        let place = |id: &Id| {
            let entry = state.index.get(*id)?;
            let range = entry.page(digest)?;
            let (level, _) = self.reach(state, entry, now)?;
            Some((level, Page { id: *id, at: range.start, bytes: range.end - range.start }))
        };
        state.index.holders(space, digest).iter().filter_map(place).min_by_key(|(level, _)| *level)
    }

    /// Holds runs of one context, in order, as long as they are of use. Each one leaves after the next one, which is of no use
    /// without it, and the last one after a score of `after`. What the context holds decides where they are kept, however
    /// short they are.
    fn hold(&self, state: &mut State, runs: &[Id], mut after: f64, last: &Use) {
        for id in runs.iter().rev() {
            let Some(entry) = state.index.get_mut(*id) else { continue };
            entry.score = entry.score.max(after + 1.0 / self.config.half_life.0.max(1) as f64);
            after = entry.score;
            entry.used = last.now;
            entry.late = true;
            if entry.tokens < last.tokens {
                entry.tokens = last.tokens;
                entry.next_try = 0;
            }
            self.guarantee(state, *id, last.keep, last.now);
        }
    }

    /// Starts to bring runs to RAM, in order, as many as it can hold at once with those of the others. The next ones come when
    /// they are asked for, or opened.
    fn bring_runs(&self, state: &mut State, runs: &[(Id, Level)]) {
        let mut room = self.policies[0].max / 2;
        for (id, level) in runs {
            let Some(entry) = state.index.get_mut(*id) else { continue };
            entry.leaving = None;
            if entry.copies[Level::Ram] == Presence::Absent {
                let Some(left) = room.checked_sub(entry.bytes) else { return };
                room = left;
                self.queue_load(state, *level, *id);
            }
        }
    }

    fn count(&self, ask: &AskPages, places: &[Option<(Level, Page)>], saved: f64) {
        let Some(slowest) = places.iter().flatten().map(|(level, _)| *level).max() else { return self.metrics.misses.inc() };
        self.metrics.hits.with_label_values(&[slowest.name()]).inc();
        for (level, _) in places.iter().flatten() {
            self.metrics.hit_tokens.with_label_values(&[level.name()]).inc_by(ask.tokens_per_page);
        }
        if ask.tokens_per_second > 0.0 {
            self.metrics.saved_seconds.inc_by(saved);
        }
    }
}

/// The runs that hold these pages, each once, in the order of the pages.
fn runs(state: &State, space: &str, pages: &[Digest]) -> Vec<Id> {
    let mut runs = Vec::new();
    for id in pages.iter().filter_map(|digest| state.index.holders(space, digest).first()) {
        if !runs.iter().rev().any(|run| run == id) {
            runs.push(*id);
        }
    }
    runs
}
