//! The memory of the RAM level. A content of some size is a file without a name that the engines are given: what they
//! read never changes, whatever happens to the content later.

use super::Id;
use memmap2::{Mmap, MmapOptions};
use ring::rand::{SecureRandom, SystemRandom};
use rustix::fs::{FallocateFlags, MemfdFlags, SealFlags, fallocate, fcntl_add_seals, memfd_create};
use std::fs::File;
use std::io;
use std::ops::Deref;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::sync::Arc;
use std::thread;

/// What a pack of RAM is made of. It never changes once it is there.
pub enum Memory {
    /// A content, in the file that the engines are given.
    Whole(Arc<File>, Mmap),
    Blocks(Vec<u8>),
}

impl Memory {
    /// The content of a file, that nobody can change from now on. Refused while someone could still write in it.
    pub fn whole(file: &File) -> io::Result<Memory> {
        fcntl_add_seals(file, SealFlags::WRITE | SealFlags::GROW | SealFlags::SHRINK | SealFlags::SEAL)?;
        let file = File::open(format!("/proc/self/fd/{}", file.as_raw_fd()))?;
        // SAFETY: what is mapped cannot change: the seals above refuse every write, and a shorter file
        let map = unsafe { MmapOptions::new().map(&file)? };
        Ok(Memory::Whole(Arc::new(file), map))
    }

    /// Blocks one after the other, without the room that they did not take.
    pub fn blocks(mut bytes: Vec<u8>) -> Memory {
        bytes.shrink_to_fit();
        Memory::Blocks(bytes)
    }

    /// A copy of the first bytes of a file.
    pub fn read(file: &File, bytes: u64) -> io::Result<Memory> {
        let mut copy = vec![0; bytes as usize];
        file.read_exact_at(&mut copy, 0)?;
        Ok(Memory::Blocks(copy))
    }
}

impl Deref for Memory {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            Memory::Whole(_, map) => map,
            Memory::Blocks(bytes) => bytes,
        }
    }
}

/// Has each pack take pages of its own, which the system gets back when it goes: in the heap, packs of every size leave
/// holes that take half as much again. For the whole process, once, when it starts.
pub fn stay_out_of_the_heap() {
    // SAFETY: this only tells malloc from which size on it asks the system for the memory
    #[cfg(target_env = "gnu")]
    unsafe {
        libc::mallopt(libc::M_MMAP_THRESHOLD, 128 << 10);
    }
}

/// Memory that grows as it is written.
pub fn empty() -> io::Result<File> {
    Ok(File::from(memfd_create("kv-cache-lru", MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING)?))
}

/// The memory is taken here and now: a machine without room for it says so instead of stopping an engine later.
pub fn allocate(bytes: u64) -> io::Result<File> {
    let file = empty()?;
    fallocate(&file, FallocateFlags::empty(), 0, bytes.max(1))?;
    Ok(file)
}

/// Lets go of memory on a thread of its own: that of a large content takes milliseconds.
pub fn close(memory: Vec<Arc<Memory>>) {
    if !memory.is_empty() {
        let _ = thread::Builder::new().name("close".into()).spawn(move || drop(memory));
    }
}

/// A name for a new content or a new pack.
pub fn random_id() -> Id {
    let mut id = [0; 8];
    // the system's generator does not fail once it is started; 0 would only be drawn again
    let _ = SystemRandom::new().fill(&mut id);
    Id::from_le_bytes(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_whole_is_read_and_never_written_again() {
        let content = allocate(3 << 20).unwrap();
        content.write_all_at(b"tokens", 2 << 20).unwrap();
        let memory = Memory::whole(&content).unwrap();
        assert_eq!((memory.len(), &memory[2 << 20..][..6]), (3 << 20, &b"tokens"[..]));
        let Memory::Whole(shared, _) = &memory else { panic!("not a file") };
        for file in [shared, &content] {
            assert!(file.write_all_at(b"x", 0).is_err() && file.set_len(1).is_err());
        }
    }

    #[test]
    fn a_file_that_someone_can_still_write_in_is_copied() {
        let content = allocate(10).unwrap();
        content.write_all_at(b"0123456789", 0).unwrap();
        let mapped = MmapOptions::new().len(10).map_raw(&content).unwrap();
        assert!(Memory::whole(&content).is_err());
        assert_eq!(&Memory::read(&content, 10).unwrap()[..], b"0123456789");
        assert!(Memory::read(&content, 11).is_err());
        drop(mapped);
        assert!(Memory::whole(&content).is_ok());
    }
}
