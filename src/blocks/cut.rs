//! Where a content is cut. The edges follow the bytes themselves (FastCDC): what two contents have in common gives the
//! same blocks, even where it comes a little later in one of them.

use fastcdc::v2020::FastCDC;
use std::ops::RangeInclusive;

/// Contents are cut by stretches, several at once: a block never goes past the end of its stretch.
pub const STRETCH: u64 = 4 << 20;

/// What a block can measure on average.
pub const AVERAGES: RangeInclusive<u64> = 4 << 10..=256 << 10;

/// The blocks of a stretch: `average` bytes more or less, between a quarter of that and four times as much.
pub fn blocks(stretch: &[u8], average: usize) -> impl Iterator<Item = &[u8]> {
    // the cutter goes by pairs of bytes: all three sizes have to be even
    let quarter = average.next_multiple_of(8) / 4;
    FastCDC::new(stretch, quarter, 4 * quarter, 16 * quarter).map(|cut| &stretch[cut.offset..cut.offset + cut.length])
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::collections::HashSet;

    /// Bytes without any order, the same for the same seed.
    pub fn noise(seed: u64, length: usize) -> Vec<u8> {
        let mut bytes = vec![0; length];
        blake3::Hasher::new().update(&seed.to_le_bytes()).finalize_xof().fill(&mut bytes);
        bytes
    }

    #[test]
    fn blocks_follow_each_other_within_their_sizes() {
        let content = noise(1, STRETCH as usize);
        for average in [4 << 10, 16 << 10, 50_001, 256 << 10] {
            let cut: Vec<&[u8]> = blocks(&content, average).collect();
            assert_eq!(cut.concat(), content);
            assert!(cut[..cut.len() - 1].iter().all(|block| (average / 4..=average * 4 + 32).contains(&block.len())));
        }
    }

    #[test]
    fn what_comes_later_in_another_content_gives_the_same_blocks() {
        let content = noise(2, 2 << 20);
        let moved = [&noise(3, 1_234), &content[..]].concat();
        let before: HashSet<&[u8]> = blocks(&content, 16 << 10).collect();
        let same = blocks(&moved, 16 << 10).filter(|block| before.contains(block)).count();
        assert!(same * 10 >= before.len() * 9, "{same} of {}", before.len());
    }
}
