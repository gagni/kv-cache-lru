//! Packs as files of one folder. They are read past the page cache, which is slower than the disks of a server and is
//! left to the rest of the machine: what is worth keeping in memory is in the RAM level already.

use super::{Id, Parts, Tier, id, name};
use rustix::fs::{Advice, OFlags, fadvise, statvfs};
use std::fs::{self, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::ops::Range;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::PathBuf;

/// What a read past the page cache is made of, in the file and in memory.
const PAGE: usize = 4096;

pub struct Disk {
    dir: PathBuf,
    min_free: u64,
}

impl Disk {
    pub fn open(dir: PathBuf, min_free: u64) -> io::Result<Disk> {
        fs::create_dir_all(&dir)?;
        Ok(Disk { dir, min_free })
    }

    fn path(&self, id: Id) -> PathBuf {
        self.dir.join(name(id))
    }

    fn write_file(&self, path: &PathBuf, parts: &mut Parts) -> io::Result<()> {
        let mut file = OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path)?;
        while let Some(part) = parts()? {
            file.write_all(&part)?;
        }
        file.sync_data()?;
        fadvise(&file, 0, None, Advice::DontNeed)?;
        Ok(())
    }

    /// Reads the pages that hold the range. Returns where the range is in the buffer.
    fn read_pages(&self, id: Id, range: &Range<u64>, buffer: &mut Vec<u8>, flags: OFlags) -> io::Result<Range<usize>> {
        let file = OpenOptions::new().read(true).custom_flags(flags.bits() as i32).open(self.path(id))?;
        let before = range.start as usize % PAGE;
        let (first, needed) = (range.start - before as u64, before + (range.end - range.start) as usize);
        let pages = needed.next_multiple_of(PAGE);
        buffer.resize(buffer.len().max(pages + PAGE), 0);
        let start = buffer.as_ptr().align_offset(PAGE);
        let mut read = 0;
        while read < needed {
            match file.read_at(&mut buffer[start + read..start + pages], first + read as u64)? {
                0 => return Err(ErrorKind::UnexpectedEof.into()),
                more => read += more,
            }
        }
        Ok(start + before..start + needed)
    }
}

impl Tier for Disk {
    fn write(&self, _: &str, id: Id, parts: &mut Parts) -> io::Result<()> {
        let partial = self.path(id).with_extension("partial");
        let written = self.write_file(&partial, parts).and_then(|()| fs::rename(&partial, self.path(id)));
        if written.is_err() {
            let _ = fs::remove_file(&partial);
        }
        written
    }

    fn read<'a>(&self, _: &str, id: Id, range: Range<u64>, buffer: &'a mut Vec<u8>) -> io::Result<&'a mut [u8]> {
        let read = match self.read_pages(id, &range, buffer, OFlags::DIRECT) {
            // some file systems only read through the page cache
            Err(error) if error.kind() == ErrorKind::InvalidInput => self.read_pages(id, &range, buffer, OFlags::empty()),
            read => read,
        };
        Ok(&mut buffer[read?])
    }

    /// A network volume answers faster to several reads at once.
    fn lanes(&self) -> usize {
        8
    }

    fn delete(&self, _: &str, id: Id) {
        let _ = fs::remove_file(self.path(id));
    }

    fn list(&self, _: &str) -> io::Result<Vec<Id>> {
        let mut ids = Vec::new();
        for file in fs::read_dir(&self.dir)? {
            let file = file?;
            match file.file_name().to_str().and_then(id) {
                Some(id) => ids.push(id),
                // a write that a crash interrupted
                None if file.path().extension().is_some_and(|extension| extension == "partial") => {
                    fs::remove_file(file.path())?;
                }
                None => {}
            }
        }
        Ok(ids)
    }

    fn spare(&self) -> u64 {
        let Ok(volume) = statvfs(&self.dir) else { return 0 };
        (volume.f_bavail * volume.f_frsize).saturating_sub(self.min_free)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blocks::cut::tests::noise;
    use crate::tiers::tests::{read, write};

    #[test]
    fn a_blob_is_read_listed_and_deleted_by_its_id() {
        let dir = tempfile::tempdir().unwrap();
        let disk = Disk::open(dir.path().join("blobs"), 0).unwrap();
        write(&disk, "", 1, &[&[0; 10], &[1; 10]], false).unwrap();
        write(&disk, "", 255, &[b"other"], false).unwrap();
        assert_eq!(read(&disk, "", 1, 8..12).unwrap(), [0, 0, 1, 1]);
        let mut ids = disk.list("").unwrap();
        ids.sort();
        assert_eq!(ids, [1, 255]);
        disk.delete("", 1);
        assert_eq!(disk.list("").unwrap(), [255]);
        assert_eq!(read(&disk, "", 1, 0..1).unwrap_err().kind(), ErrorKind::NotFound);
    }

    #[test]
    fn any_range_is_read_through_the_page_cache_or_past_it() {
        let dir = tempfile::tempdir().unwrap();
        let disk = Disk::open(dir.path().into(), 0).unwrap();
        let content = noise(1, 3 * PAGE + 100);
        write(&disk, "", 1, &[&content], false).unwrap();
        let end = content.len() as u64;
        let mut buffer = Vec::new();
        for range in [0..end, 0..1, 4_095..4_097, 4_096..8_192, 5_000..end, end - 1..end] {
            let expected = &content[range.start as usize..range.end as usize];
            assert_eq!(disk.read("", 1, range.clone(), &mut buffer).unwrap(), expected);
            let cached = disk.read_pages(1, &range, &mut buffer, OFlags::empty()).unwrap();
            assert_eq!(&buffer[cached], expected);
        }
        let past = disk.read("", 1, 10..end + 1, &mut buffer);
        assert_eq!(past.unwrap_err().kind(), ErrorKind::UnexpectedEof);
    }

    #[test]
    fn a_write_that_fails_or_was_interrupted_leaves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let disk = Disk::open(dir.path().into(), 0).unwrap();
        assert!(write(&disk, "", 1, &[&[0; 10]], true).is_err());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
        fs::write(dir.path().join("0000000000000002.partial"), b"cut").unwrap();
        fs::write(dir.path().join("readme"), b"not ours").unwrap();
        assert!(disk.list("").unwrap().is_empty());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn the_free_space_floor_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        assert!(Disk::open(dir.path().into(), 0).unwrap().spare() > 0);
        assert_eq!(Disk::open(dir.path().into(), u64::MAX).unwrap().spare(), 0);
    }
}
