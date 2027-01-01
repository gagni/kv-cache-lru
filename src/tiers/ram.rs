//! Contents in RAM: anonymous files, whose descriptors are given to the engines. A content that leaves RAM while an
//! engine reads it stays readable for that engine.

use super::Id;
use ring::rand::{SecureRandom, SystemRandom};
use rustix::fs::{FallocateFlags, MemfdFlags, fallocate, memfd_create};
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use xxhash_rust::xxh3::Xxh3;

/// The memory is taken here and now: a machine without room for it says so instead of stopping an engine later.
pub fn allocate(bytes: u64) -> io::Result<File> {
    let file = File::from(memfd_create("kv-cache-lru", MemfdFlags::CLOEXEC)?);
    fallocate(&file, FallocateFlags::empty(), 0, bytes.max(1))?;
    Ok(file)
}

/// The same content behind a descriptor that cannot write.
pub fn read_only(file: &File) -> io::Result<File> {
    File::open(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

/// A name for a new content.
pub fn random_id() -> Id {
    let mut id = [0; 8];
    // the system's generator does not fail once it is started; 0 would only be drawn again
    let _ = SystemRandom::new().fill(&mut id);
    Id::from_le_bytes(id)
}

pub fn checksum(file: &File, bytes: u64) -> io::Result<u64> {
    let mut hash = Xxh3::new();
    let mut buffer = vec![0; 1 << 20];
    let mut read = 0;
    while read < bytes {
        let length = buffer.len().min((bytes - read) as usize);
        file.read_exact_at(&mut buffer[..length], read)?;
        hash.update(&buffer[..length]);
        read += length as u64;
    }
    Ok(hash.digest())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shared_descriptor_reads_and_does_not_write() {
        let content = allocate(3 << 20).unwrap();
        content.write_all_at(b"tokens", 2 << 20).unwrap();
        let shared = read_only(&content).unwrap();
        let mut read = [0; 6];
        shared.read_exact_at(&mut read, 2 << 20).unwrap();
        assert_eq!(&read, b"tokens");
        assert!(shared.write_all_at(b"x", 0).is_err());
    }

    #[test]
    fn a_changed_byte_changes_the_checksum() {
        let content = allocate(3 << 20).unwrap();
        let before = checksum(&content, 3 << 20).unwrap();
        assert_eq!(before, checksum(&content, 3 << 20).unwrap());
        content.write_all_at(&[1], (3 << 20) - 1).unwrap();
        assert_ne!(before, checksum(&content, 3 << 20).unwrap());
    }
}
