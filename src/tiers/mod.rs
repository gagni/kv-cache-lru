//! The places outside RAM. Each one keeps blobs by id, made of parts that are written in order and read in any order.

pub mod disk;
pub mod ram;
pub mod s3;
pub mod seal;
pub mod transfer;

use std::io;
use std::ops::Range;

/// Name of an entry and of its blobs.
pub type Id = u64;

pub type PartSource<'a> = dyn Fn(u64) -> io::Result<Vec<u8>> + 'a;

pub trait Tier: Send + Sync {
    /// Stores the blob made of `part(0)` to `part(parts - 1)`. Nothing is left behind after an error.
    fn write(&self, id: Id, parts: u64, part: &PartSource) -> io::Result<()>;

    fn read(&self, id: Id, range: Range<u64>) -> io::Result<Vec<u8>>;

    /// How many reads at once make a load faster.
    fn lanes(&self) -> u64;

    /// Returns at once; a blob that could not be deleted is found again at the next start.
    fn delete(&self, id: Id);

    fn list(&self) -> io::Result<Vec<Id>>;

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
