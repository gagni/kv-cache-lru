//! Blocks out of the packs of a level, and into a new one.

use super::seal::Seal;
use super::{Id, PART, Tier, ram};
use crate::blocks::press::{Expand, Shrink};
use crate::blocks::{BlockId, Name, Place, Run};
use crate::policy::Level;
use crate::speed::Speed;
use crate::{digest, lanes};
use ring::rand::{SecureRandom, SystemRandom};
use std::fmt;
use std::io::{self, ErrorKind};
use std::time::Instant;

/// Threads that prepare a pack, and the batches they are given at once.
const HANDS: usize = 4;
const ROUND: usize = 16;

/// What a thread that moves blocks keeps from one to the next.
#[derive(Default)]
pub struct Scratch {
    pub bytes: Vec<u8>,
    pub shrink: Shrink,
    pub expand: Expand,
}

/// A pack that is gone, cut or damaged: what it holds has to be given up.
#[derive(Debug)]
pub struct Lost {
    pack: Id,
    why: io::Error,
}

impl Lost {
    /// The pack that an error comes from, if it is one of these.
    pub fn pack(error: &io::Error) -> Option<Id> {
        error.get_ref()?.downcast_ref::<Lost>().map(|lost| lost.pack)
    }
}

impl fmt::Display for Lost {
    fn fmt(&self, text: &mut fmt::Formatter) -> fmt::Result {
        write!(text, "{}: {}", super::name(self.pack), self.why)
    }
}

impl std::error::Error for Lost {}

/// Reads a run. `each` is given every block of it, as its level keeps it and whole, once its digest is checked.
pub fn read(
    from: &dyn Tier,
    seal: &Seal,
    run: &Run,
    (bytes, expand): (&mut Vec<u8>, &mut Expand),
    mut each: impl FnMut(&Name, &[u8], &[u8]) -> io::Result<()>,
) -> io::Result<()> {
    let lost = |why: io::Error| match why.kind() {
        ErrorKind::NotFound | ErrorKind::InvalidData | ErrorKind::UnexpectedEof => {
            io::Error::new(ErrorKind::InvalidData, Lost { pack: run.pack, why })
        }
        _ => why,
    };
    let range = run.range();
    let stored = from.read(&run.bucket, run.pack, range.clone(), bytes).map_err(lost)?;
    for (name, place) in &run.blocks {
        let at = (place.at - range.start) as usize;
        let kept = seal.open(&name.digest, &mut stored[at..at + place.bytes as usize]).map_err(lost)?;
        let block = expand.expand(kept, name.length as usize).map_err(lost)?;
        if digest::of(block) != name.digest {
            return Err(lost(io::Error::new(ErrorKind::InvalidData, "a block that changed")));
        }
        each(name, kept, block)?;
    }
    Ok(())
}

/// Writes a pack. `close` adds the blocks of one of its `batches` to it and says how many bytes each one takes; returns
/// that for the whole pack, in order.
pub fn write(
    to: &dyn Tier,
    bucket: &str,
    id: Id,
    batches: usize,
    close: impl Fn(&mut Scratch, usize, &mut Vec<u8>) -> io::Result<Vec<(BlockId, u32)>> + Sync,
) -> io::Result<Vec<(BlockId, u32)>> {
    let (mut blocks, mut part, mut next) = (Vec::new(), Vec::new(), 0);
    to.write(bucket, id, &mut || {
        while part.len() < PART && next < batches {
            let count = ROUND.min(batches - next);
            let closed = lanes::map(HANDS, count, |scratch, number| {
                let mut bytes = Vec::new();
                Ok((close(scratch, next + number, &mut bytes)?, bytes))
            })?;
            for (of_batch, bytes) in closed {
                blocks.extend(of_batch);
                part.extend_from_slice(&bytes);
            }
            next += count;
        }
        let rest = part.split_off(part.len().min(PART));
        Ok(Some(std::mem::replace(&mut part, rest)).filter(|part| !part.is_empty()))
    })?;
    Ok(blocks)
}

/// Times the load of a small content and of a large one, written for that and deleted.
pub fn measure(level: Level, tier: &dyn Tier, bucket: &str, seal: &Seal) -> io::Result<Speed> {
    const LARGE: usize = 8 * PART;
    let timed = |length: usize| {
        // noise: a storage that compresses or skips zeros would look faster than it is
        let mut noise = vec![0; length];
        SystemRandom::new().fill(&mut noise).map_err(|_| io::Error::other("no random numbers"))?;
        let blocks: Vec<&[u8]> = noise.chunks(16 << 10).collect();
        let names: Vec<Name> =
            blocks.iter().map(|block| Name { block: 0, digest: digest::of(block), length: block.len() as u32 }).collect();
        let id = ram::random_id();
        let written = write(tier, bucket, id, blocks.len(), |_, number, pack| {
            Ok(vec![(0, seal.close(&names[number].digest, blocks[number], pack)?)])
        })?;
        let mut end = 0;
        let places = names.into_iter().zip(written).map(|(name, (_, bytes))| {
            end += u64::from(bytes);
            (name, Place { pack: id, at: end - u64::from(bytes), bytes })
        });
        let runs = Run::gather(level, places.collect(), |_| bucket.into());
        let started = Instant::now();
        let loaded = lanes::map(tier.lanes(), runs.len(), |own: &mut Scratch, number| {
            read(tier, seal, &runs[number], (&mut own.bytes, &mut own.expand), |_, _, _| Ok(()))
        });
        let seconds = started.elapsed().as_secs_f64();
        tier.delete(bucket, id);
        loaded.map(|_| seconds)
    };
    let small = timed(4096)?;
    Ok(Speed::measured(small, LARGE as u64, timed(LARGE)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blocks::cut::tests::noise;
    use crate::tiers::disk::Disk;
    use crate::tiers::{Parts, tests};
    use std::ops::Range;
    use std::sync::Mutex;

    /// Notes the lengths of the parts that it is given.
    struct Lengths<'a>(&'a Mutex<Vec<usize>>);

    impl Tier for Lengths<'_> {
        fn write(&self, _: &str, _: Id, parts: &mut Parts) -> io::Result<()> {
            while let Some(part) = parts()? {
                self.0.lock().unwrap().push(part.len());
            }
            Ok(())
        }
        fn read<'a>(&self, _: &str, _: Id, _: Range<u64>, _: &'a mut Vec<u8>) -> io::Result<&'a mut [u8]> {
            Err(ErrorKind::NotFound.into())
        }
        fn lanes(&self) -> usize {
            1
        }
        fn delete(&self, _: &str, _: Id) {}
        fn list(&self, _: &str) -> io::Result<Vec<Id>> {
            Ok(Vec::new())
        }
        fn spare(&self) -> u64 {
            u64::MAX
        }
    }

    #[test]
    fn a_pack_goes_out_by_whole_parts() {
        let lengths = Mutex::new(Vec::new());
        let blocks = write(&Lengths(&lengths), "", 1, 50, |_, number, pack| {
            pack.resize(1_000_000, number as u8);
            Ok(vec![(number as BlockId, 1_000_000)])
        });
        assert!(blocks.unwrap().iter().enumerate().all(|(number, (block, _))| *block == number as u32));
        let lengths = lengths.into_inner().unwrap();
        assert!(lengths[..lengths.len() - 1].iter().all(|length| *length == PART));
        assert_eq!(lengths.iter().sum::<usize>(), 50_000_000);
    }

    #[test]
    fn what_was_written_is_read_checked_and_blamed_on_its_pack() {
        let (dir, seal) = (tempfile::tempdir().unwrap(), Seal::new(None).unwrap());
        let disk = Disk::open(dir.path().into(), 0).unwrap();
        let content = noise(1, PART + 3_000_000);
        let blocks: Vec<&[u8]> = content.chunks(100_000).collect();
        let written = write(&disk, "", 7, blocks.len(), |_, number, pack| {
            Ok(vec![(number as BlockId, seal.close(&[0; 16], blocks[number], pack)?)])
        });
        let written = written.unwrap();
        assert!(written.iter().zip(&blocks).enumerate().all(|(number, (taken, block))| *taken == (number as u32, block.len() as u32)));
        assert_eq!(tests::read(&disk, "", 7, 0..content.len() as u64).unwrap(), content);

        let name = |block: &[u8]| Name { block: 0, digest: digest::of(block), length: block.len() as u32 };
        let run = |name: Name, pack: Id| {
            let blocks = vec![(name, Place { pack, at: 100_000, bytes: 100_000 })];
            Run { level: Level::Disk, bucket: String::new(), pack, blocks }
        };
        let reads = |run: &Run| {
            let mut scratch = Scratch::default();
            read(&disk, &seal, run, (&mut scratch.bytes, &mut scratch.expand), |_, kept, block| {
                assert!(kept == blocks[1] && block == blocks[1]);
                Ok(())
            })
        };
        reads(&run(name(blocks[1]), 7)).unwrap();
        for wrong in [run(name(blocks[2]), 7), run(name(blocks[1]), 8)] {
            assert_eq!(Lost::pack(&reads(&wrong).unwrap_err()), Some(wrong.pack));
        }
        assert_eq!(Lost::pack(&io::Error::other("busy")), None);
    }

    #[test]
    fn a_level_is_measured_and_left_as_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let disk = Disk::open(dir.path().into(), 0).unwrap();
        let speed = measure(Level::Disk, &disk, "", &Seal::new(Some(&"5a".repeat(32))).unwrap()).unwrap();
        assert!(speed.latency > 0.0 && speed.bytes_per_second > 1e6);
        assert!(disk.list("").unwrap().is_empty());
    }
}
