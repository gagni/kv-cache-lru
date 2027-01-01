//! The entries in memory, found by the digest of their first tokens.

use crate::digest::Digest;
use crate::policy::{LEVELS, Level};
use crate::tiers::Id;
use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::ops::{Index as At, IndexMut, RangeInclusive};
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
    /// The point that tells which conversation it is: a later state with the same tokens up to there replaces it.
    pub turn: u64,
    /// Positions an engine can start again from, in order, with the digest of the tokens before each.
    pub points: Vec<(u64, Digest)>,
    pub bytes: u64,
    pub checksum: u64,
    /// What reading the tokens again costs the engine.
    pub read_seconds: f64,
    pub created: u64,
    pub used: u64,
    pub score: f64,
    pub kept_until: u64,
    /// The lowest level it can be sent to while it is guaranteed.
    pub home: Level,
    pub copies: Copies,
    /// The copy in RAM.
    pub content: Option<Arc<File>>,
    /// The level it leaves as soon as it has a copy below.
    pub leaving: Option<Level>,
    /// Its row is late: used since it was written.
    pub late: bool,
}

/// The entries that hold some tokens, by the digest of those tokens.
type Holders = HashMap<Digest, Vec<Id>>;

#[derive(Default)]
pub struct Index {
    entries: HashMap<Id, Entry>,
    spaces: HashMap<String, BTreeMap<u64, Holders>>,
}

impl Index {
    pub fn insert(&mut self, id: Id, entry: Entry) {
        let space = self.spaces.entry(entry.space.clone()).or_default();
        for (position, digest) in &entry.points {
            space.entry(*position).or_default().entry(*digest).or_default().push(id);
        }
        self.entries.insert(id, entry);
    }

    pub fn remove(&mut self, id: Id) -> Option<Entry> {
        let entry = self.entries.remove(&id)?;
        if let Some(space) = self.spaces.get_mut(&entry.space) {
            for (position, digest) in &entry.points {
                let Some(holders) = space.get_mut(position) else { continue };
                if let Some(ids) = holders.get_mut(digest) {
                    ids.retain(|other| *other != id);
                }
                holders.retain(|_, ids| !ids.is_empty());
                if holders.is_empty() {
                    space.remove(position);
                }
            }
            if space.is_empty() {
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

    /// The positions some entry of `space` can start again from, in order.
    pub fn positions(&self, space: &str, within: RangeInclusive<u64>) -> Vec<u64> {
        if within.is_empty() {
            return Vec::new();
        }
        self.spaces.get(space).map_or(Vec::new(), |space| space.range(within).map(|(position, _)| *position).collect())
    }

    /// The entries of `space` whose first `position` tokens have this digest, and that can start again from there.
    pub fn holders(&self, space: &str, position: u64, digest: &Digest) -> &[Id] {
        let holders = self.spaces.get(space).and_then(|space| space.get(&position)?.get(digest));
        holders.map_or(&[], |ids| ids)
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn entry(space: &str, points: &[(u64, u8)]) -> Entry {
        let points: Vec<_> = points.iter().map(|(position, digest)| (*position, [*digest; 16])).collect();
        let tokens = points.last().map_or(0, |(position, _)| *position);
        Entry {
            space: space.into(),
            owner: String::new(),
            shared: false,
            tokens,
            turn: tokens,
            points,
            bytes: 1_000,
            checksum: u64::MAX,
            read_seconds: 1.5,
            created: 1_800_000_000_000,
            used: 1_800_000_000_001,
            score: 3_000_000.25,
            kept_until: 0,
            home: Level::Disk,
            copies: Copies::NONE,
            content: None,
            leaving: None,
            late: false,
        }
    }

    #[test]
    fn entries_are_found_by_what_they_hold_in_their_own_space() {
        let mut index = Index::default();
        index.insert(1, entry("a", &[(10, 1), (20, 2)]));
        index.insert(2, entry("a", &[(10, 1), (30, 3)]));
        index.insert(3, entry("b", &[(10, 1)]));
        assert_eq!(index.positions("a", 1..=29), [10, 20]);
        assert_eq!(index.holders("a", 10, &[1; 16]), [1, 2]);
        assert_eq!(index.holders("b", 10, &[1; 16]), [3]);
        assert!(index.holders("a", 10, &[2; 16]).is_empty());
        assert!(index.positions("c", 0..=100).is_empty());
        assert!(index.positions("a", RangeInclusive::new(11, 10)).is_empty());
    }

    #[test]
    fn a_removed_entry_is_found_no_more() {
        let mut index = Index::default();
        index.insert(1, entry("a", &[(10, 1), (20, 2)]));
        index.insert(2, entry("a", &[(10, 1)]));
        assert!(index.remove(1).is_some());
        assert_eq!(index.positions("a", 0..=100), [10]);
        assert_eq!(index.holders("a", 10, &[1; 16]), [2]);
        index.remove(2);
        assert!(index.spaces.is_empty() && index.remove(2).is_none());
    }
}
