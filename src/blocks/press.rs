//! Compression of the blocks, each one alone, as each level asks for it.

use serde::Deserialize;
use std::io::{self, ErrorKind};
use zstd::bulk::{Compressor, Decompressor};

/// How a level keeps its blocks: `none`, `zstd` (the fastest), or `zstd:1` to `zstd:19`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub enum Compression {
    #[default]
    None,
    Zstd(i32),
}

impl TryFrom<String> for Compression {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        let level = match text.split_once(':') {
            None if text == "none" => return Ok(Compression::None),
            None if text == "zstd" => Some(1),
            Some(("zstd", level)) => level.parse().ok().filter(|level| (1..=19).contains(level)),
            _ => None,
        };
        level.map(Compression::Zstd).ok_or_else(|| format!("{text:?} is not \"none\", \"zstd\", or \"zstd:1\" to \"zstd:19\""))
    }
}

/// Makes blocks smaller; its memory serves from one to the next.
#[derive(Default)]
pub struct Shrink {
    zstd: Option<(i32, Compressor<'static>)>,
    small: Vec<u8>,
}

impl Shrink {
    /// The block as a level keeps it. It stays whole unless a sixteenth of it is saved, so that it is not expanded for
    /// nothing; its length tells which one it is.
    pub fn shrink<'a>(&'a mut self, block: &'a [u8], how: Compression) -> &'a [u8] {
        let Compression::Zstd(level) = how else { return block };
        if self.zstd.as_ref().is_none_or(|(ready, _)| *ready != level) {
            self.zstd = Compressor::new(level).ok().map(|zstd| (level, zstd));
        }
        let most = block.len() - block.len().div_ceil(16);
        self.small.resize(self.small.len().max(most), 0);
        let Some((_, zstd)) = &mut self.zstd else { return block };
        // refused by zstd when it does not fit in `most` bytes
        match zstd.compress_to_buffer(block, &mut self.small[..most]) {
            Ok(length) => &self.small[..length],
            Err(_) => block,
        }
    }

    /// A block for a level that compresses `to`, from one that compresses `from` and keeps it as `kept`: what is
    /// compressed the same way already goes on as it is.
    pub fn again<'a>(&'a mut self, kept: &'a [u8], block: &'a [u8], from: Compression, to: Compression) -> &'a [u8] {
        let same = from == to && to != Compression::None && kept.len() < block.len();
        if same { kept } else { self.shrink(block, to) }
    }
}

/// Gives the blocks back; its memory serves from one to the next.
#[derive(Default)]
pub struct Expand {
    zstd: Option<Decompressor<'static>>,
    whole: Vec<u8>,
}

impl Expand {
    /// The block of `length` bytes that a level keeps as `kept`.
    pub fn expand<'a>(&'a mut self, kept: &'a [u8], length: usize) -> io::Result<&'a [u8]> {
        if kept.len() >= length {
            return Ok(kept);
        }
        let zstd = match &mut self.zstd {
            Some(zstd) => zstd,
            none => none.insert(Decompressor::new()?),
        };
        self.whole.resize(self.whole.len().max(length), 0);
        let written = zstd.decompress_to_buffer(kept, &mut self.whole[..length]);
        Ok(&self.whole[..written.map_err(|error| io::Error::new(ErrorKind::InvalidData, error))?])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blocks::cut::tests::noise;

    fn compression(text: &str) -> Result<Compression, String> {
        text.to_string().try_into()
    }

    #[test]
    fn reads_what_the_settings_say() {
        assert_eq!(compression("none"), Ok(Compression::None));
        assert_eq!(compression("zstd"), Ok(Compression::Zstd(1)));
        assert_eq!(compression("zstd:19"), Ok(Compression::Zstd(19)));
        for wrong in ["", "gzip", "zstd:0", "zstd:20", "zstd:fast", "none:1"] {
            assert!(compression(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn a_block_comes_back_and_is_only_compressed_when_that_saves_something() {
        let (mut shrink, mut expand) = (Shrink::default(), Expand::default());
        // a tenth of zeros, then a thirtieth: one is worth it, the other is not
        let with_zeros = |zeros: usize| [noise(1, 30_000 - zeros), vec![0; zeros]].concat();
        for (block, smaller) in [(vec![7; 30_000], true), (with_zeros(3_000), true), (with_zeros(1_000), false), (vec![1], false)] {
            for how in [Compression::Zstd(1), Compression::Zstd(9)] {
                let kept = shrink.shrink(&block, how).to_vec();
                assert_eq!(kept.len() < block.len(), smaller);
                assert_eq!(expand.expand(&kept, block.len()).unwrap(), block);
            }
            assert_eq!(shrink.shrink(&block, Compression::None), block);
        }
    }

    #[test]
    fn a_block_follows_the_choice_of_the_level_it_goes_to() {
        let (none, fast, small) = (Compression::None, Compression::Zstd(1), Compression::Zstd(19));
        let (mut shrink, block) = (Shrink::default(), vec![7; 30_000]);
        // told apart by its length: no level gives this one
        let kept = [1; 5];
        assert_eq!(shrink.again(&kept, &block, fast, fast), kept);
        assert_eq!(shrink.again(&kept, &block, fast, none), block);
        assert_eq!(shrink.again(&kept, &block, none, none), block, "compressed by a former setting");
        for (kept, from, to) in [(&kept[..], fast, small), (&block, fast, fast), (&block, none, fast)] {
            let again = shrink.again(kept, &block, from, to);
            assert!(again.len() > 5 && again.len() < 1_000, "{from:?} {to:?}");
        }
    }

    #[test]
    fn a_damaged_block_is_an_error_of_its_data() {
        let kept = Shrink::default().shrink(&[7; 30_000], Compression::Zstd(1)).to_vec();
        let error = Expand::default().expand(&kept[1..], 30_000).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
    }
}
