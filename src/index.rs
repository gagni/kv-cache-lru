//! The entries in memory, found by the digest of their first tokens.

use crate::blocks::BlockId;
use crate::digest::Digest;
use crate::policy::{LEVELS, Level};
use crate::tiers::Id;
use std::collections::{BTreeMap, HashMap};
use std::ops::{Index as At, IndexMut, Range, RangeInclusive};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Presence {
    Absent,
    Arriving,
    Present,
}

/// The copies of an entry, by level.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Copies([Presence; LEVELS]);

impl Copies {
    pub const NONE: Copies = Copies([Presence::Absent; LEVELS]);

    pub fn has(&self, level: Level) -> bool {
        self[level] == Presence::Present
    }

    /// The fastest level outside RAM that has the content.
    pub fn lower(&self) -> Option<Level> {
        Level::Ram.below().iter().copied().find(|level| self.has(*level))
    }
}

impl At<Level> for Copies {
    type Output = Presence;

    fn index(&self, level: Level) -> &Presence {
        &self.0[level as usize]
    }
}

impl IndexMut<Level> for Copies {
    fn index_mut(&mut self, level: Level) -> &mut Presence {
        &mut self.0[level as usize]
    }
}

/// Where an engine can start again from; in a run of pages, one of them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Point {
    /// Of a page: where it ends in the content.
    pub position: u64,
    /// Of the tokens before the position; of a page, the one that the engine gave it.
    pub digest: Digest,
    /// Where it is filed: the digest of the tokens before the last multiple of `digest::FILE`. Pages are not filed.
    pub file: Digest,
}

/// A content and what is known of it. Times are in milliseconds since 1970.
#[derive(Clone, Debug)]
pub struct Entry {
    /// Who can read the content: an engine's model, build and settings.
    pub space: String,
    /// Digest of the user, empty when nobody was named.
    pub owner: String,
    /// A start many conversations have in common.
    pub shared: bool,
    pub tokens: u64,
    /// The point that tells which conversation it is: a later state with the same tokens up to there replaces it. 0 for a run
    /// of pages, which is no state: nothing replaces it.
    pub turn: u64,
    /// In the order of their positions.
    pub points: Vec<Point>,
    pub bytes: u64,
    /// The content, in order; held at every level where it is, or on its way to.
    pub blocks: Arc<[BlockId]>,
    /// The pack of RAM that is this content whole, in the file that the engines are given.
    pub whole: Option<Id>,
    /// What reading the tokens again costs the engine.
    pub read_seconds: f64,
    pub created: u64,
    pub used: u64,
    pub score: f64,
    pub kept_until: u64,
    /// The lowest level it can be sent to while it is guaranteed.
    pub home: Level,
    pub copies: Copies,
    /// The level it leaves as soon as it has a copy below, and the bytes this should free there.
    pub leaving: Option<(Level, u64)>,
    /// When a place below is looked for again.
    pub next_try: u64,
    /// Its row is late: used since it was written.
    pub late: bool,
}

impl Entry {
    /// A content that has just come in RAM: its blocks, and the pack that gives it whole. Its owner, its points and its worth
    /// are for the caller to tell.
    pub fn arrived(space: String, bytes: u64, (blocks, whole): (Vec<BlockId>, Option<Id>), now: u64) -> Entry {
        let mut copies = Copies::NONE;
        copies[Level::Ram] = Presence::Present;
        Entry {
            space,
            owner: String::new(),
            shared: false,
            tokens: 0,
            turn: 0,
            points: Vec::new(),
            bytes,
            blocks: blocks.into(),
            whole,
            read_seconds: 0.0,
            created: now,
            used: now,
            score: 0.0,
            kept_until: 0,
            home: Level::Ram,
            copies,
            leaving: None,
            next_try: 0,
            late: false,
        }
    }

    /// Whether it can be sent away: it is neither leaving already nor on its way to RAM.
    pub fn is_settled(&self) -> bool {
        self.leaving.is_none() && self.copies[Level::Ram] != Presence::Arriving
    }

    /// Whether it is a run of pages.
    pub fn is_pages(&self) -> bool {
        self.turn == 0
    }

    /// Where a page is in the content.
    pub fn page(&self, digest: &Digest) -> Option<Range<u64>> {
        let at = self.points.iter().position(|point| point.digest == *digest).filter(|_| self.is_pages())?;
        let start = at.checked_sub(1).map_or(0, |before| self.points[before].position);
        Some(start..self.points[at].position)
    }
}

/// The points of the entries that an engine can share.
#[derive(Default)]
struct Space {
    /// How many points are at each position, file by file.
    files: HashMap<Digest, BTreeMap<u64, u32>>,
    /// The entries that can start again after some tokens, by the digest of those tokens, and those that have a page.
    holders: HashMap<Digest, Vec<Id>>,
}

#[derive(Default)]
pub struct Index {
    entries: HashMap<Id, Entry>,
    spaces: HashMap<String, Space>,
}

impl Index {
    pub fn insert(&mut self, id: Id, entry: Entry) {
        let space = self.spaces.entry(entry.space.clone()).or_default();
        for point in &entry.points {
            if !entry.is_pages() {
                *space.files.entry(point.file).or_default().entry(point.position).or_default() += 1;
            }
            space.holders.entry(point.digest).or_default().push(id);
        }
        self.entries.insert(id, entry);
    }

    pub fn remove(&mut self, id: Id) -> Option<Entry> {
        let entry = self.entries.remove(&id)?;
        if let Some(space) = self.spaces.get_mut(&entry.space) {
            entry.points.iter().for_each(|point| space.remove(id, point, !entry.is_pages()));
            if space.holders.is_empty() {
                self.spaces.remove(&entry.space);
            }
        }
        Some(entry)
    }

    pub fn get(&self, id: Id) -> Option<&Entry> {
        self.entries.get(&id)
    }

    pub fn get_mut(&mut self, id: Id) -> Option<&mut Entry> {
        self.entries.get_mut(&id)
    }

    pub fn iter(&self) -> impl Iterator<Item = (Id, &Entry)> {
        self.entries.iter().map(|(id, entry)| (*id, entry))
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = (Id, &mut Entry)> {
        self.entries.iter_mut().map(|(id, entry)| (*id, entry))
    }

    pub fn ids(&self) -> Vec<Id> {
        self.entries.keys().copied().collect()
    }

    /// The positions some entry of `space` can start again from, in order, for a prompt that has these files.
    pub fn positions(&self, space: &str, files: &[Digest], within: RangeInclusive<u64>) -> Vec<u64> {
        let Some(space) = self.spaces.get(space).filter(|_| !within.is_empty()) else { return Vec::new() };
        let filed = files.iter().filter_map(|file| space.files.get(file));
        filed.flat_map(|positions| positions.range(within.clone()).map(|(position, _)| *position)).collect()
    }

    /// The entries of `space` that can start again after the tokens with this digest, or that have this page.
    pub fn holders(&self, space: &str, digest: &Digest) -> &[Id] {
        self.spaces.get(space).and_then(|space| space.holders.get(digest)).map_or(&[], |ids| ids)
    }
}

impl Space {
    fn remove(&mut self, id: Id, point: &Point, filed: bool) {
        if let Some(positions) = self.files.get_mut(&point.file).filter(|_| filed) {
            match positions.get_mut(&point.position) {
                Some(count) if *count > 1 => *count -= 1,
                _ => drop(positions.remove(&point.position)),
            }
            if positions.is_empty() {
                self.files.remove(&point.file);
            }
        }
        if let Some(ids) = self.holders.get_mut(&point.digest) {
            ids.retain(|other| *other != id);
            if ids.is_empty() {
                self.holders.remove(&point.digest);
            }
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// An entry whose points are all in the file 0, each with a digest of sixteen times the same byte.
    pub fn entry(space: &str, points: &[(u64, u8)]) -> Entry {
        let point = |(position, digest): &(u64, u8)| Point { position: *position, digest: [*digest; 16], file: [0; 16] };
        let points: Vec<_> = points.iter().map(point).collect();
        let tokens = points.last().map_or(0, |point| point.position);
        Entry {
            space: space.into(),
            owner: String::new(),
            shared: false,
            tokens,
            turn: tokens,
            points,
            bytes: 1_000,
            blocks: Arc::default(),
            whole: None,
            read_seconds: 1.5,
            created: 1_800_000_000_000,
            used: 1_800_000_000_001,
            score: 3_000_000.25,
            kept_until: 0,
            home: Level::Disk,
            copies: Copies::NONE,
            leaving: None,
            next_try: 0,
            late: false,
        }
    }

    const FILES: &[Digest] = &[[0; 16]];

    #[test]
    fn entries_are_found_by_what_they_hold_in_their_own_space() {
        let mut index = Index::default();
        index.insert(1, entry("a", &[(10, 1), (20, 2)]));
        index.insert(2, entry("a", &[(10, 1), (30, 3)]));
        index.insert(3, entry("b", &[(10, 1)]));
        assert_eq!(index.positions("a", FILES, 1..=29), [10, 20]);
        assert_eq!(index.holders("a", &[1; 16]), [1, 2]);
        assert_eq!(index.holders("b", &[1; 16]), [3]);
        assert!(index.holders("a", &[9; 16]).is_empty());
        assert!(index.positions("c", FILES, 0..=100).is_empty());
        assert!(index.positions("a", FILES, RangeInclusive::new(11, 10)).is_empty());
        assert!(index.positions("a", &[[1; 16]], 0..=100).is_empty(), "the file of another prompt");
    }

    #[test]
    fn pages_are_found_one_by_one_and_never_as_a_state() {
        let mut index = Index::default();
        let run = Entry { turn: 0, ..entry("a", &[(400, 1), (1_000, 2)]) };
        assert_eq!([1, 2, 3].map(|page| run.page(&[page; 16])), [Some(0..400), Some(400..1_000), None]);
        assert_eq!(entry("a", &[(400, 1)]).page(&[1; 16]), None, "the state after some tokens is no page");
        index.insert(1, run);
        index.insert(2, entry("a", &[(400, 3)]));
        assert_eq!(index.holders("a", &[2; 16]), [1]);
        assert_eq!(index.positions("a", FILES, 0..=2_000), [400]);
        index.remove(1);
        assert_eq!(index.positions("a", FILES, 0..=2_000), [400], "the position of the other one");
        assert!(index.holders("a", &[2; 16]).is_empty());
    }

    #[test]
    fn a_removed_entry_is_found_no_more() {
        let mut index = Index::default();
        index.insert(1, entry("a", &[(10, 1), (20, 2)]));
        index.insert(2, entry("a", &[(10, 1)]));
        assert!(index.remove(1).is_some());
        assert_eq!(index.positions("a", FILES, 0..=100), [10]);
        assert_eq!(index.holders("a", &[1; 16]), [2]);
        index.remove(2);
        assert!(index.spaces.is_empty() && index.remove(2).is_none());
    }
}
