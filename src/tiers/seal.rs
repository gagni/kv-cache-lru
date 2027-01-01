//! How a content is cut into parts, and how each part is encrypted (AES-256-GCM) before it leaves RAM when a key is
//! given. A part is bound to its entry and to its place: parts cannot be swapped.

use super::Id;
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use ring::rand::{SecureRandom, SystemRandom};
use std::fs::File;
use std::io::{self, ErrorKind};
use std::ops::Range;
use std::os::unix::fs::FileExt;

/// Bytes of content in a part, the last one excepted. S3 takes no part under 5 MiB.
pub const PART: u64 = 8 << 20;

pub struct Seal {
    key: Option<LessSafeKey>,
    random: SystemRandom,
}

impl Seal {
    /// `key`: 64 hexadecimal digits, or none to leave the contents in clear.
    pub fn new(key: Option<&str>) -> Result<Seal, String> {
        let key = key.map(|text| {
            let bytes: Option<Vec<u8>> = (0..text.len())
                .step_by(2)
                .map(|at| text.get(at..at + 2).and_then(|pair| u8::from_str_radix(pair, 16).ok()))
                .collect();
            let key = bytes.and_then(|bytes| UnboundKey::new(&AES_256_GCM, &bytes).ok());
            key.map(LessSafeKey::new).ok_or("the key must be 64 hexadecimal digits")
        });
        Ok(Seal { key: key.transpose()?, random: SystemRandom::new() })
    }

    pub fn encrypts(&self) -> bool {
        self.key.is_some()
    }

    pub fn parts(bytes: u64) -> u64 {
        bytes.div_ceil(PART)
    }

    /// Where a part is in the stored blob of a content of `bytes` bytes.
    pub fn stored(&self, part: u64, bytes: u64) -> Range<u64> {
        let extra = self.key.as_ref().map_or(0, |key| (NONCE_LEN + key.algorithm().tag_len()) as u64);
        let plain = plain(part, bytes);
        let start = plain.start + part * extra;
        start..start + (plain.end - plain.start) + extra
    }

    /// The part as it is stored, from the content in RAM.
    pub fn close(&self, id: Id, part: u64, content: &File, bytes: u64) -> io::Result<Vec<u8>> {
        let plain = plain(part, bytes);
        let length = (plain.end - plain.start) as usize;
        let Some(key) = &self.key else {
            let mut stored = vec![0; length];
            content.read_exact_at(&mut stored, plain.start)?;
            return Ok(stored);
        };
        let mut stored = Vec::with_capacity(NONCE_LEN + length + key.algorithm().tag_len());
        stored.resize(NONCE_LEN + length, 0);
        let (nonce, text) = stored.split_at_mut(NONCE_LEN);
        self.random.fill(nonce).map_err(|_| io::Error::other("no random numbers"))?;
        content.read_exact_at(text, plain.start)?;
        let nonce = Nonce::try_assume_unique_for_key(nonce).map_err(|_| io::Error::other("nonce"))?;
        let tag = key
            .seal_in_place_separate_tag(nonce, place(id, part), text)
            .map_err(|_| io::Error::other("the encryption failed"))?;
        stored.extend_from_slice(tag.as_ref());
        Ok(stored)
    }

    /// Puts a stored part back in its place of the content in RAM.
    pub fn open(&self, id: Id, part: u64, mut stored: Vec<u8>, content: &File) -> io::Result<()> {
        let damaged = || io::Error::new(ErrorKind::InvalidData, "a damaged part, or another key");
        let text = match &self.key {
            None => &stored[..],
            Some(key) => {
                let (nonce, text) = stored.split_at_mut_checked(NONCE_LEN).ok_or_else(damaged)?;
                let nonce = Nonce::try_assume_unique_for_key(nonce).map_err(|_| damaged())?;
                key.open_in_place(nonce, place(id, part), text).map_err(|_| damaged())?
            }
        };
        content.write_all_at(text, part * PART)
    }
}

fn plain(part: u64, bytes: u64) -> Range<u64> {
    part * PART..((part + 1) * PART).min(bytes)
}

fn place(id: Id, part: u64) -> Aad<[u8; 16]> {
    let mut place = [0; 16];
    place[..8].copy_from_slice(&id.to_le_bytes());
    place[8..].copy_from_slice(&part.to_le_bytes());
    Aad::from(place)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tiers::ram;

    const KEY: &str = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
    const BYTES: u64 = 2 * PART + 1_000;

    fn content() -> File {
        let content = ram::allocate(BYTES).unwrap();
        for at in (0..BYTES).step_by(4096) {
            content.write_all_at(&at.to_le_bytes()[..1.max((BYTES - at).min(8) as usize)], at).unwrap();
        }
        content
    }

    #[test]
    fn parts_come_back_as_they_were_in_clear_and_encrypted() {
        for key in [None, Some(KEY)] {
            let seal = Seal::new(key).unwrap();
            let (from, into) = (content(), ram::allocate(BYTES).unwrap());
            let mut stored = Vec::new();
            for part in 0..Seal::parts(BYTES) {
                let closed = seal.close(7, part, &from, BYTES).unwrap();
                assert_eq!(seal.stored(part, BYTES), stored.len() as u64..(stored.len() + closed.len()) as u64);
                stored.extend(closed);
            }
            for part in (0..Seal::parts(BYTES)).rev() {
                let range = seal.stored(part, BYTES);
                let closed = stored[range.start as usize..range.end as usize].to_vec();
                seal.open(7, part, closed, &into).unwrap();
            }
            assert_eq!(ram::checksum(&from, BYTES).unwrap(), ram::checksum(&into, BYTES).unwrap());
        }
    }

    #[test]
    fn a_part_that_was_changed_moved_or_taken_from_another_entry_is_refused() {
        let seal = Seal::new(Some(KEY)).unwrap();
        let (from, into) = (content(), ram::allocate(BYTES).unwrap());
        let closed = seal.close(7, 1, &from, BYTES).unwrap();
        assert!(seal.open(7, 0, closed.clone(), &into).is_err());
        assert!(seal.open(8, 1, closed.clone(), &into).is_err());
        let mut changed = closed.clone();
        changed[5_000] ^= 1;
        assert!(seal.open(7, 1, changed, &into).is_err());
        assert!(seal.open(7, 1, closed[..10].to_vec(), &into).is_err());
        seal.open(7, 1, closed, &into).unwrap();
    }

    #[test]
    fn a_key_of_another_size_is_refused() {
        for key in ["", "00", &KEY[2..], "zz0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f"] {
            assert!(Seal::new(Some(key)).is_err(), "{key}");
        }
    }
}
