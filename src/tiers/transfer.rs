//! Contents from one level to another, part by part.

use super::seal::{PART, Seal};
use super::{Id, Tier, ram};
use crate::speed::Speed;
use ring::rand::{SecureRandom, SystemRandom};
use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Instant;

/// From RAM to a tier.
pub fn store(to: &dyn Tier, seal: &Seal, id: Id, content: &File, bytes: u64) -> io::Result<()> {
    to.write(id, Seal::parts(bytes), &|part| seal.close(id, part, content, bytes))
}

/// From a tier to another: the parts are the same on both.
pub fn copy(from: &dyn Tier, to: &dyn Tier, seal: &Seal, id: Id, bytes: u64) -> io::Result<()> {
    to.write(id, Seal::parts(bytes), &|part| from.read(id, seal.stored(part, bytes)))
}

/// From a tier to RAM, several parts at once.
pub fn load(from: &dyn Tier, seal: &Seal, id: Id, content: &File, bytes: u64) -> io::Result<()> {
    let (parts, next) = (Seal::parts(bytes), AtomicU64::new(0));
    let lane = || -> io::Result<()> {
        loop {
            let part = next.fetch_add(1, Ordering::Relaxed);
            if part >= parts {
                return Ok(());
            }
            let stored = from.read(id, seal.stored(part, bytes)).inspect_err(|_| next.store(parts, Ordering::Relaxed))?;
            seal.open(id, part, stored, content)?;
        }
    };
    thread::scope(|scope| {
        let others: Vec<_> = (1..from.lanes().min(parts)).map(|_| scope.spawn(lane)).collect();
        let first = lane();
        let results = others.into_iter().map(|other| other.join().unwrap_or_else(|_| Err(io::Error::other("a lane stopped"))));
        results.chain([first]).collect()
    })
}

/// Times the load of a small content and of a large one, written for that and deleted.
pub fn measure(tier: &dyn Tier, seal: &Seal) -> io::Result<Speed> {
    let timed = |bytes: u64| {
        let (content, id) = (ram::allocate(bytes)?, ram::random_id());
        // noise: a storage that compresses or skips zeros would look faster than it is
        let mut noise = vec![0; bytes as usize];
        SystemRandom::new().fill(&mut noise).map_err(|_| io::Error::other("no random numbers"))?;
        content.write_all_at(&noise, 0)?;
        store(tier, seal, id, &content, bytes)?;
        let started = Instant::now();
        let loaded = load(tier, seal, id, &content, bytes);
        let seconds = started.elapsed().as_secs_f64();
        tier.delete(id);
        loaded.map(|()| seconds)
    };
    let small = timed(4096)?;
    Ok(Speed::measured(small, 8 * PART, timed(8 * PART)?))
}
