//! Contents as files of one folder. The page cache is left to the rest of the machine: what is worth keeping in memory
//! is in the RAM level already.

use super::{Id, PartSource, Tier, id, name};
use rustix::fs::{Advice, fadvise, statvfs};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::ops::Range;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::PathBuf;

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

    fn write_file(&self, path: &PathBuf, parts: u64, part: &PartSource) -> io::Result<()> {
        let mut file = OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path)?;
        for index in 0..parts {
            file.write_all(&part(index)?)?;
        }
        file.sync_data()?;
        fadvise(&file, 0, None, Advice::DontNeed)?;
        Ok(())
    }
}

impl Tier for Disk {
    fn write(&self, id: Id, parts: u64, part: &PartSource) -> io::Result<()> {
        let partial = self.path(id).with_extension("partial");
        let written = self.write_file(&partial, parts, part).and_then(|()| fs::rename(&partial, self.path(id)));
        if written.is_err() {
            let _ = fs::remove_file(&partial);
        }
        written
    }

    fn read(&self, id: Id, range: Range<u64>) -> io::Result<Vec<u8>> {
        let file = File::open(self.path(id))?;
        let mut bytes = vec![0; (range.end - range.start) as usize];
        file.read_exact_at(&mut bytes, range.start)?;
        fadvise(&file, range.start, std::num::NonZeroU64::new(range.end - range.start), Advice::DontNeed)?;
        Ok(bytes)
    }

    /// A network volume answers faster to several reads at once.
    fn lanes(&self) -> u64 {
        8
    }

    fn delete(&self, id: Id) {
        let _ = fs::remove_file(self.path(id));
    }

    fn list(&self) -> io::Result<Vec<Id>> {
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

    #[test]
    fn a_blob_is_read_listed_and_deleted_by_its_id() {
        let dir = tempfile::tempdir().unwrap();
        let disk = Disk::open(dir.path().join("blobs"), 0).unwrap();
        disk.write(1, 2, &|part| Ok(vec![part as u8; 10])).unwrap();
        disk.write(255, 1, &|_| Ok(b"other".to_vec())).unwrap();
        assert_eq!(disk.read(1, 8..12).unwrap(), [0, 0, 1, 1]);
        let mut ids = disk.list().unwrap();
        ids.sort();
        assert_eq!(ids, [1, 255]);
        disk.delete(1);
        assert_eq!(disk.list().unwrap(), [255]);
        assert_eq!(disk.read(1, 0..1).unwrap_err().kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn a_write_that_fails_or_was_interrupted_leaves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let disk = Disk::open(dir.path().into(), 0).unwrap();
        let failing = |part| if part == 0 { Ok(vec![0; 10]) } else { Err(io::Error::other("lost")) };
        assert!(disk.write(1, 2, &failing).is_err());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
        fs::write(dir.path().join("0000000000000002.partial"), b"cut").unwrap();
        fs::write(dir.path().join("readme"), b"not ours").unwrap();
        assert!(disk.list().unwrap().is_empty());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn the_free_space_floor_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        assert!(Disk::open(dir.path().into(), 0).unwrap().spare() > 0);
        assert_eq!(Disk::open(dir.path().into(), u64::MAX).unwrap().spare(), 0);
    }
}
