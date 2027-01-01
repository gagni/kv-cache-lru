//! The places outside RAM. Each one keeps blobs by id, written in order, once, and read anywhere.

pub mod disk;
pub mod ram;
pub mod s3;
pub mod seal;
pub mod transfer;

use std::io;
use std::ops::Range;

/// Name of an entry or of a pack.
pub type Id = u64;

/// Bytes of a part, the last one of a blob excepted. S3 takes no part under 5 MiB.
pub const PART: usize = 8 << 20;

/// Gives the parts of a blob in order, then `None`.
pub type Parts<'a> = dyn FnMut() -> io::Result<Option<Vec<u8>>> + 'a;

/// A level outside RAM. Its blobs are in buckets; a disk is one bucket, without a name.
pub trait Tier: Send + Sync {
    /// The bucket of every space, when there is only one.
    fn named(&self) -> Option<&str> {
        Some("")
    }

    /// The bucket for the contents of a space, made when it has to be.
    fn bucket(&self, _space: &str) -> io::Result<String> {
        Ok(String::new())
    }

    /// Stores a blob. Nothing is left behind after an error.
    fn write(&self, bucket: &str, id: Id, parts: &mut Parts) -> io::Result<()>;

    /// Returns the range, read in `buffer`, whose memory serves from one read to the next.
    fn read<'a>(&self, bucket: &str, id: Id, range: Range<u64>, buffer: &'a mut Vec<u8>) -> io::Result<&'a mut [u8]>;

    /// How many reads at once make a load faster.
    fn lanes(&self) -> usize;

    /// Returns at once; a blob that could not be deleted is found again at the next start.
    fn delete(&self, bucket: &str, id: Id);

    /// Nothing when there is no such bucket.
    fn list(&self, bucket: &str) -> io::Result<Vec<Id>>;

    /// Bytes that can still be written, whatever the limit of the level.
    fn spare(&self) -> u64;
}

/// Name of a blob, and back.
pub fn name(id: Id) -> String {
    format!("{id:016x}")
}

pub fn id(name: &str) -> Option<Id> {
    if name.len() == 16 { Id::from_str_radix(name, 16).ok() } else { None }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A blob of these parts, which fails after them when it is told to.
    pub fn write(tier: &dyn Tier, bucket: &str, id: Id, parts: &[&[u8]], fails: bool) -> io::Result<()> {
        let mut parts = parts.iter();
        tier.write(bucket, id, &mut || match parts.next() {
            Some(part) => Ok(Some(part.to_vec())),
            None if fails => Err(io::Error::other("lost")),
            None => Ok(None),
        })
    }

    pub fn read(tier: &dyn Tier, bucket: &str, id: Id, range: Range<u64>) -> io::Result<Vec<u8>> {
        tier.read(bucket, id, range, &mut Vec::new()).map(|bytes| bytes.to_vec())
    }
}
