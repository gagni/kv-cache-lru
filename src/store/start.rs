//! From the settings to a running store, and back to the disk when it stops.

use super::moves::{Lower, Move};
use super::{Clock, State, Store};
use crate::blocks::BlockId;
use crate::blocks::packs::NewPack;
use crate::blocks::table::Table;
use crate::config::Config;
use crate::index::{Index, Presence};
use crate::log;
use crate::meta::Meta;
use crate::metrics::Metrics;
use crate::policy::{LEVELS, Level};
use crate::speed::Speed;
use crate::tiers::disk::Disk;
use crate::tiers::s3::S3;
use crate::tiers::seal::Seal;
use crate::tiers::{Id, Tier, transfer};
use serde_json::json;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::io;
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Loads at once at each level outside RAM.
const LOADERS: usize = 2;

/// The levels outside RAM with the speed of each, for the sections of the settings that are there.
#[derive(Default)]
pub struct Tiers {
    pub disk: Option<(Box<dyn Tier>, Speed)>,
    pub s3: Option<(Box<dyn Tier>, Speed)>,
}

impl Store {
    /// The store of a daemon: its levels opened and measured, its cleaner running. `key` encrypts what leaves RAM.
    pub fn start(config: Config, key: Option<&str>) -> io::Result<Arc<Store>> {
        let refused = |reason: String| io::Error::new(io::ErrorKind::InvalidInput, reason);
        let seal = Seal::new(key).map_err(|reason| refused(format!("KV_CACHE_LRU_KEY: {reason}")))?;
        let meta = Meta::open(&config.dir)?;
        let mut tiers = Tiers::default();
        if let Some(disk) = &config.disk {
            let tier = Disk::open(config.dir.join("contents"), disk.min_free.0)?;
            tiers.disk = Some(opened(Level::Disk, Box::new(tier), &seal)?);
        }
        if let Some(s3) = &config.s3 {
            if s3.encrypt && !seal.encrypts() {
                return Err(refused("s3.encrypt needs KV_CACHE_LRU_KEY, 64 hexadecimal digits".into()));
            }
            let tier = S3::connect(&s3.url, &format!("kv-cache-lru/{}", meta.daemon()?))?;
            tiers.s3 = Some(opened(Level::S3, Box::new(tier), &seal)?);
        }
        let clock = || SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
        let store = Store::open(config, meta, tiers, seal, Arc::new(clock))?;
        let (running, stop) = channel();
        let cleaner = store.clone();
        store.keep_thread(thread::Builder::new().name("cleaner".into()).spawn(move || cleaner.clean(&stop))?);
        *store.cleaner.lock().unwrap_or_else(PoisonError::into_inner) = Some(running);
        Ok(store)
    }

    /// A store over the levels it is given; `tick` is called by whoever opens it.
    pub fn open(config: Config, meta: Meta, tiers: Tiers, seal: Seal, clock: Clock) -> io::Result<Arc<Store>> {
        let mut speeds = [Speed::UNKNOWN; LEVELS];
        let (rewrite, to_rewrite) = channel();
        let (mut lower, mut rewrites) = ([const { None }; LEVELS], [Some(rewrite), None, None]);
        let mut queues = vec![(Level::Ram, 1, to_rewrite)];
        for (level, tier) in [(Level::Disk, tiers.disk), (Level::S3, tiers.s3)] {
            let Some((tier, speed)) = tier else { continue };
            let ((writes, to_write), (loads, to_load), (rewrite, to_rewrite)) = (channel(), channel(), channel());
            speeds[level as usize] = speed;
            lower[level as usize] = Some(Lower { tier, writes, loads });
            rewrites[level as usize] = Some(rewrite);
            queues.extend([(level, 1, to_write), (level, LOADERS, to_load), (level, 1, to_rewrite)]);
        }
        let store = Arc::new(Store {
            policies: config.policies(),
            config,
            lower,
            rewrites,
            seal,
            clock,
            state: Mutex::new(State {
                index: Index::default(),
                table: Table::default(),
                meta,
                promised: [0; LEVELS],
                speeds,
                closed_until: [0; LEVELS],
                reserved: HashMap::new(),
                moves: 0,
            }),
            changed: Condvar::new(),
            threads: Mutex::default(),
            cleaner: Mutex::default(),
            metrics: Metrics::new(),
        });
        store.recover()?;
        for (level, threads, queue) in queues {
            let queue: Arc<Mutex<Receiver<Move>>> = Arc::new(Mutex::new(queue));
            for _ in 0..threads {
                let (store_of_thread, queue) = (store.clone(), queue.clone());
                let thread = thread::Builder::new().name(format!("{} moves", level.name()));
                store.keep_thread(thread.spawn(move || store_of_thread.carry(level, &queue))?);
            }
        }
        Ok(store)
    }

    /// Finds again what the last run left: the packs whose file is there, and the entries that have all their blocks.
    fn recover(&self) -> io::Result<()> {
        let mut state = self.lock();
        let packs = state.meta.packs()?;
        let mut places: BTreeSet<(Level, &str)> = packs.iter().map(|pack| (pack.level, &*pack.bucket)).collect();
        // the buckets with a name too: a daemon that lost its metadata may have left packs there
        places.extend(Level::Ram.below().iter().filter_map(|level| Some((*level, self.tier(*level)?.named()?))));
        for (level, bucket) in places {
            let ours = packs.iter().filter(|pack| pack.level == level && pack.bucket == bucket);
            let listed = match self.tier(level).map(|tier| (tier, tier.list(bucket))) {
                None => Some(HashSet::new()),
                Some((tier, Ok(ids))) => {
                    let known: HashSet<Id> = ours.clone().map(|pack| pack.id).collect();
                    ids.iter().filter(|id| !known.contains(id)).for_each(|id| tier.delete(bucket, *id));
                    Some(HashSet::from_iter(ids))
                }
                // what it has is not known: it is believed until it answers
                Some((_, Err(error))) => {
                    self.rest(&mut state, level, "list", &error);
                    None
                }
            };
            for pack in ours {
                if listed.as_ref().is_some_and(|listed| !listed.contains(&pack.id)) {
                    state.meta.delete_pack(pack.id)?;
                    continue;
                }
                let blocks = pack.blocks.iter().map(|(digest, length, bytes)| (state.table.enter(*digest, *length), *bytes));
                let pack_again = NewPack { id: pack.id, bucket: bucket.into(), blocks: blocks.collect(), memory: None };
                state.table.add_pack(level, pack.written, pack_again);
            }
        }
        for (id, mut entry, digests) in state.meta.entries()? {
            let blocks: Option<Arc<[BlockId]>> = digests.iter().map(|digest| state.table.find(digest)).collect();
            entry.blocks = blocks.unwrap_or_default();
            for level in Level::Ram.below() {
                if entry.blocks.is_empty() || !state.table.has_all(*level, &entry.blocks) {
                    entry.copies[*level] = Presence::Absent;
                }
                if entry.copies.has(*level) {
                    state.table.hold(*level, &entry.blocks);
                }
            }
            if entry.copies.lower().is_some() {
                state.index.insert(id, entry);
            } else {
                state.meta.delete(id)?;
            }
        }
        let packs = state.table.release_unused();
        self.sweep(&mut state, &packs);
        Ok(())
    }

    /// Copies lower what is only in RAM, `patience` at most, then stops the threads.
    pub fn close(&self, patience: Duration) {
        drop(self.cleaner.lock().unwrap_or_else(PoisonError::into_inner).take());
        let deadline = Instant::now() + patience;
        // again for those that found their level full once the others were there: they go one level lower
        let settled = loop {
            let settled = self.settle(deadline.saturating_duration_since(Instant::now()));
            if !settled || !self.copy_all_lower() {
                break settled;
            }
        };
        self.save_late(&mut self.lock());
        for lower in self.lower.iter().flatten() {
            let _ = lower.writes.send(Move::Stop);
            (0..LOADERS).for_each(|_| drop(lower.loads.send(Move::Stop)));
        }
        self.rewrites.iter().flatten().for_each(|queue| drop(queue.send(Move::Stop)));
        if !settled {
            log::warn("stopped before every content was written", json!({ "moves": self.lock().moves }));
            return;
        }
        for thread in self.threads.lock().unwrap_or_else(PoisonError::into_inner).drain(..) {
            let _ = thread.join();
        }
    }

    /// Whether some content in RAM had no other copy and is now on its way.
    fn copy_all_lower(&self) -> bool {
        let now = (self.clock)();
        let mut state = self.lock();
        for id in state.index.ids() {
            if state.index.get(id).is_some_and(|entry| entry.copies.lower().is_none()) {
                self.copy_lower(&mut state, id, now);
            }
        }
        state.moves > 0
    }

    fn keep_thread(&self, thread: thread::JoinHandle<()>) {
        self.threads.lock().unwrap_or_else(PoisonError::into_inner).push(thread);
    }
}

/// A level and its speed, measured now when its bucket is known: otherwise, its first content tells it.
fn opened(level: Level, tier: Box<dyn Tier>, seal: &Seal) -> io::Result<(Box<dyn Tier>, Speed)> {
    let named = tier.named().is_some();
    let speed = if named { measure(level, &*tier, &tier.bucket("")?, seal)? } else { Speed::UNKNOWN };
    Ok((tier, speed))
}

pub(super) fn measure(level: Level, tier: &dyn Tier, bucket: &str, seal: &Seal) -> io::Result<Speed> {
    let speed = transfer::measure(level, tier, bucket, seal)?;
    log::info("a level was measured", json!({
        "tier": level.name(),
        "latency_ms": (speed.latency * 1e3 * 10.0).round() / 10.0,
        "mb_per_second": (speed.bytes_per_second / 1e6).round(),
    }));
    Ok(speed)
}
