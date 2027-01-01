//! Encryption of the blocks (AES-256-GCM) before they leave RAM, when a key is given. Each one is bound to its digest: a
//! block cannot be passed off as another.

use crate::digest::Digest;
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, MAX_TAG_LEN, NONCE_LEN, Nonce, UnboundKey};
use ring::rand::{SecureRandom, SystemRandom};
use std::io::{self, ErrorKind};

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

    /// Bytes that a block takes besides its own.
    pub fn extra(&self) -> u64 {
        if self.encrypts() { (NONCE_LEN + MAX_TAG_LEN) as u64 } else { 0 }
    }

    /// Adds a block to a pack; returns the bytes that it takes there.
    pub fn close(&self, digest: &Digest, kept: &[u8], pack: &mut Vec<u8>) -> io::Result<u32> {
        let taken = (kept.len() as u64 + self.extra()) as u32;
        let Some(key) = &self.key else {
            pack.extend_from_slice(kept);
            return Ok(taken);
        };
        let mut nonce = [0; NONCE_LEN];
        self.random.fill(&mut nonce).map_err(|_| io::Error::other("no random numbers"))?;
        pack.extend_from_slice(&nonce);
        let start = pack.len();
        pack.extend_from_slice(kept);
        let tag = key
            .seal_in_place_separate_tag(Nonce::assume_unique_for_key(nonce), Aad::from(*digest), &mut pack[start..])
            .map_err(|_| io::Error::other("the encryption failed"))?;
        pack.extend_from_slice(tag.as_ref());
        Ok(taken)
    }

    /// The block out of its bytes in a pack.
    pub fn open<'a>(&self, digest: &Digest, stored: &'a mut [u8]) -> io::Result<&'a [u8]> {
        let Some(key) = &self.key else { return Ok(stored) };
        let damaged = || io::Error::new(ErrorKind::InvalidData, "a damaged block, or another key");
        let (nonce, text) = stored.split_at_mut_checked(NONCE_LEN).ok_or_else(damaged)?;
        let nonce = Nonce::try_assume_unique_for_key(nonce).map_err(|_| damaged())?;
        Ok(key.open_in_place(nonce, Aad::from(*digest), text).map_err(|_| damaged())?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::digest;

    const KEY: &str = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";

    #[test]
    fn blocks_come_back_as_they_were_in_clear_and_encrypted() {
        let blocks = [&b"one"[..], &[7; 10_000], b"one"];
        for key in [None, Some(KEY)] {
            let (seal, mut pack) = (Seal::new(key).unwrap(), Vec::new());
            let taken = blocks.map(|block| seal.close(&digest::of(block), block, &mut pack).unwrap());
            let mut rest = &mut pack[..];
            for (block, taken) in blocks.into_iter().zip(taken) {
                let (stored, after) = rest.split_at_mut(taken as usize);
                assert_eq!(seal.encrypts(), stored[..3] != block[..3]);
                assert_eq!(seal.open(&digest::of(block), stored).unwrap(), block);
                rest = after;
            }
            assert!(rest.is_empty());
        }
    }

    #[test]
    fn a_block_that_was_changed_or_taken_for_another_is_refused() {
        let (seal, mut pack, digest) = (Seal::new(Some(KEY)).unwrap(), Vec::new(), digest::of(b"block"));
        seal.close(&digest, b"block", &mut pack).unwrap();
        let open = |digest: &Digest, mut stored: Vec<u8>| seal.open(digest, &mut stored).map(<[u8]>::to_vec);
        assert!(open(&digest::of(b"other"), pack.clone()).is_err());
        assert!(open(&digest, pack[..10].to_vec()).is_err());
        let mut changed = pack.clone();
        changed[14] ^= 1;
        assert_eq!(open(&digest, changed).unwrap_err().kind(), ErrorKind::InvalidData);
        assert_eq!(open(&digest, pack).unwrap(), b"block");
    }

    #[test]
    fn a_key_of_another_size_is_refused() {
        for key in ["", "00", &KEY[2..], "zz0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f"] {
            assert!(Seal::new(Some(key)).is_err(), "{key}");
        }
    }
}
