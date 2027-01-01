//! The rules, as pure functions: who leaves first, what is worth keeping where, and what is compressed there.

use crate::blocks::press::Compression;

/// Where an entry can be, from the fastest to the largest.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Ram = 0,
    Disk = 1,
    S3 = 2,
}

pub const LEVELS: usize = 3;

impl Level {
    pub const ALL: [Level; LEVELS] = [Level::Ram, Level::Disk, Level::S3];

    pub fn name(self) -> &'static str {
        match self {
            Level::Ram => "ram",
            Level::Disk => "disk",
            Level::S3 => "s3",
        }
    }

    /// The levels slower than this one, the fastest first.
    pub fn below(self) -> &'static [Level] {
        match self {
            Level::Ram => &[Level::Disk, Level::S3],
            Level::Disk => &[Level::S3],
            Level::S3 => &[],
        }
    }
}

/// What a level accepts, and for how long.
#[derive(Clone, Copy, Debug)]
pub struct Policy {
    /// Bytes at most; 0 for a level that is not used.
    pub max: u64,
    /// Milliseconds without use after which a copy leaves the level.
    pub idle: u64,
    /// Shorter contexts are not kept here.
    pub min_tokens: u64,
    /// Coming back from here must be this many times faster than reading the tokens again.
    pub min_gain: f64,
    /// How the blocks of large contents are kept here.
    pub compression: Compression,
    /// Smaller contents, in bytes, are not compressed.
    pub compress_from: u64,
}

impl Policy {
    pub const UNUSED: Policy =
        Policy { max: 0, idle: 0, min_tokens: 0, min_gain: 0.0, compression: Compression::None, compress_from: 0 };

    /// How a content of `bytes` bytes is kept here.
    pub fn compression(&self, bytes: u64) -> Compression {
        if bytes < self.compress_from { Compression::None } else { self.compression }
    }

    /// Whether a context of `tokens` tokens and `bytes` bytes is worth a place here, when the engine needs
    /// `read_seconds` to read it again and this level `load_seconds` to give it back.
    pub fn admits(&self, tokens: u64, bytes: u64, read_seconds: f64, load_seconds: f64) -> bool {
        bytes <= self.max && tokens >= self.min_tokens && load_seconds * self.min_gain <= read_seconds
    }
}

/// The score of an entry after one more use. Every use counts 1 and is worth half after each `half_life`, so the
/// score mixes how recent and how frequent the uses are. It is kept as a logarithm of that sum, dated: scores taken at
/// different times compare as they are, and the lowest one leaves first.
pub fn score_after_use(previous: Option<f64>, now_ms: u64, half_life_ms: u64) -> f64 {
    let now = now_ms as f64 / half_life_ms.max(1) as f64;
    match previous {
        None => now,
        Some(score) => now + (1.0 + (score - now).exp2()).log2(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HALF_LIFE: u64 = 600_000;
    const MINUTE: u64 = 60_000;
    const START: u64 = 1_800_000_000_000;

    fn used(times: &[u64]) -> f64 {
        times.iter().fold(None, |score, time| Some(score_after_use(score, START + time, HALF_LIFE))).unwrap()
    }

    #[test]
    fn the_more_recent_of_two_single_uses_scores_higher() {
        assert!(used(&[5 * MINUTE]) > used(&[4 * MINUTE]));
    }

    #[test]
    fn frequent_uses_outweigh_one_more_recent_use_until_they_fade() {
        let frequent = used(&[0, 0, 0, 0]);
        // 4 uses are worth 1 after two half-lives (20 minutes)
        assert!(frequent > used(&[19 * MINUTE]));
        assert!(frequent < used(&[21 * MINUTE]));
    }

    #[test]
    fn a_score_is_the_dated_sum_of_its_uses() {
        let weight = |score: f64, at: u64| (score - (START + at) as f64 / HALF_LIFE as f64).exp2();
        let score = used(&[0, 10 * MINUTE, 20 * MINUTE]);
        assert!((weight(score, 20 * MINUTE) - 1.75).abs() < 1e-3);
    }

    #[test]
    fn a_level_keeps_what_comes_back_faster_than_it_is_read_again() {
        let s3 = Policy { max: 1 << 40, min_tokens: 2_000, min_gain: 2.0, ..Policy::UNUSED };
        // 30,000 tokens, 8.1 s to read again, 0.2 s to come back
        assert!(s3.admits(30_000, 36 << 20, 8.1, 0.2));
        // fast reading, slow S3: 3.8 s to read again, 5.7 s to come back
        assert!(!s3.admits(71_000, 1 << 30, 3.8, 5.7));
        // a little faster is not enough at a gain of 2
        assert!(!s3.admits(30_000, 36 << 20, 1.0, 0.6));
        assert!(!s3.admits(1_999, 1 << 20, 8.1, 0.2));
        assert!(!Policy::UNUSED.admits(30_000, 36 << 20, 8.1, 0.2));
    }

    #[test]
    fn only_large_contents_are_compressed() {
        let level = Policy { compression: Compression::Zstd(1), compress_from: 1_000, ..Policy::UNUSED };
        assert_eq!([999, 1_000].map(|bytes| level.compression(bytes)), [Compression::None, Compression::Zstd(1)]);
    }
}
