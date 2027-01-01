//! A store in a folder of its own, with a bucket in memory and a clock that moves when it is told to.

use kv_cache_lru::config::Config;
use kv_cache_lru::policy::Level;
use kv_cache_lru::speed::Speed;
use kv_cache_lru::store::{Ask, Content, Found, LevelStats, Put, Refusal, Store, Tiers};
use kv_cache_lru::tiers::disk::Disk;
use kv_cache_lru::tiers::s3::S3;
use kv_cache_lru::tiers::seal::Seal;
use kv_cache_lru::tiers::{Id, PartSource, Tier, ram};
use object_store::memory::InMemory;
use std::os::unix::fs::FileExt;
use std::sync::Arc;
use std::io;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use tempfile::TempDir;

/// Size of every content here.
pub const MIB: u64 = 1 << 20;
const SPACE: &str = "model/build";
const KEY: &str = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
const WAIT: Duration = Duration::from_secs(20);

pub struct Bench {
    pub store: Arc<Store>,
    pub dir: TempDir,
    /// The writes to the disk fail while it is set.
    pub disk_fails: Arc<AtomicBool>,
    settings: String,
    bucket: Arc<InMemory>,
    clock: Arc<AtomicU64>,
}

pub fn tokens(range: std::ops::Range<u32>) -> Vec<u32> {
    range.collect()
}

/// 2,000 tokens that no other conversation starts with.
pub fn conversation(number: u64) -> Vec<u32> {
    let start = 100_000 * (number as u32 + 1);
    tokens(start..start + 2_000)
}

pub fn bytes(tokens: &[u32]) -> Vec<u8> {
    tokens.iter().flat_map(|token| token.to_le_bytes()).collect()
}

/// What stands for the state of an engine after these tokens.
fn content(tokens: &[u32]) -> Vec<u8> {
    let mut content = bytes(tokens);
    content.resize(MIB as usize, tokens[0] as u8);
    content
}

impl Bench {
    pub fn new(settings: &str) -> Bench {
        let clock = Arc::new(AtomicU64::new(1_800_000_000_000));
        let (dir, bucket) = (tempfile::tempdir().unwrap(), Arc::new(InMemory::new()));
        let disk_fails = Arc::default();
        let store = open(settings, &dir, &bucket, &clock, &disk_fails);
        Bench { store, dir, disk_fails, settings: settings.into(), bucket, clock }
    }

    /// Stops the store, does `meanwhile`, and opens another one over the same folder and bucket.
    pub fn restart(self, meanwhile: impl FnOnce()) -> Bench {
        self.store.close(WAIT);
        let Bench { store, dir, disk_fails, settings, bucket, clock } = self;
        drop(store);
        meanwhile();
        Bench { store: open(&settings, &dir, &bucket, &clock, &disk_fails), dir, disk_fails, settings, bucket, clock }
    }

    pub fn advance(&self, milliseconds: u64) {
        self.clock.fetch_add(milliseconds, Ordering::Relaxed);
    }

    /// A pass of the cleaner, and the moves it starts.
    pub fn tick(&self) {
        self.store.tick();
        self.quiet();
    }

    pub fn quiet(&self) {
        assert!(self.store.settle(WAIT), "moves that do not end");
    }

    /// Keeps a context that is long to read again, unless `put` says otherwise; returns its id and its guarantee.
    pub fn try_keep(&self, tokens: &[u32], mut put: Put) -> Result<(Id, u64), Refusal> {
        put.space = SPACE.into();
        if put.read_seconds == 0.0 {
            put.read_seconds = 10.0;
        }
        let (id, file) = self.store.reserve(tokens.len() as u64, MIB)?;
        file.write_all_at(&content(tokens), 0).unwrap();
        let kept_until = self.store.commit(id, put, &bytes(tokens))?;
        Ok((id, kept_until))
    }

    pub fn keep(&self, tokens: &[u32], put: Put) -> Id {
        self.try_keep(tokens, put).unwrap().0
    }

    pub fn find(&self, prompt: &[u32], floor: u64) -> Option<Found> {
        let ask = Ask { space: SPACE.into(), floor, limit: u64::MAX, tokens_per_second: 200.0, keep: None };
        self.store.find(&ask, &bytes(prompt))
    }

    pub fn find_at_speed(&self, prompt: &[u32], tokens_per_second: f64) -> Option<Found> {
        let ask = Ask { space: SPACE.into(), limit: u64::MAX, tokens_per_second, ..Ask::default() };
        self.store.find(&ask, &bytes(prompt))
    }

    pub fn assert_content(&self, id: Id, tokens: &[u32]) {
        assert!(self.same_content(id, tokens), "{id:x} is gone");
    }

    /// Under pressure, an entry can leave between the moment it is found and the moment it is read.
    pub fn assert_content_or_gone(&self, id: Id, tokens: &[u32]) {
        self.same_content(id, tokens);
    }

    fn same_content(&self, id: Id, tokens: &[u32]) -> bool {
        match self.store.content(id, WAIT).unwrap() {
            Content::Ready(file, length) => {
                let expected = ram::allocate(MIB).unwrap();
                expected.write_all_at(&content(tokens), 0).unwrap();
                assert_eq!(length, MIB);
                assert_eq!(ram::checksum(&file, length).unwrap(), ram::checksum(&expected, MIB).unwrap());
                true
            }
            Content::Gone => false,
            Content::Coming => panic!("{id:x} does not come"),
        }
    }

    pub fn level(&self, level: Level) -> LevelStats {
        self.store.stats().levels[level as usize].clone()
    }
}

struct Breakable(Disk, Arc<AtomicBool>);

impl Tier for Breakable {
    fn write(&self, id: Id, parts: u64, part: &PartSource) -> io::Result<()> {
        if self.1.load(Ordering::Relaxed) { Err(io::Error::other("out of order")) } else { self.0.write(id, parts, part) }
    }

    fn read(&self, id: Id, range: Range<u64>) -> io::Result<Vec<u8>> {
        self.0.read(id, range)
    }

    fn lanes(&self) -> u64 {
        self.0.lanes()
    }

    fn delete(&self, id: Id) {
        self.0.delete(id);
    }

    fn list(&self) -> io::Result<Vec<Id>> {
        self.0.list()
    }

    fn spare(&self) -> u64 {
        self.0.spare()
    }
}

fn open(
    settings: &str,
    dir: &TempDir,
    bucket: &Arc<InMemory>,
    clock: &Arc<AtomicU64>,
    disk_fails: &Arc<AtomicBool>,
) -> Arc<Store> {
    let mut config = Config::parse(settings).unwrap();
    config.dir = dir.path().into();
    let mut tiers = Tiers::default();
    if let Some(disk) = &config.disk {
        let tier = Disk::open(dir.path().join("contents"), disk.min_free.0).unwrap();
        tiers.disk = Some((Box::new(Breakable(tier, disk_fails.clone())), Speed { latency: 0.001, bytes_per_second: 1e9 }));
    }
    if let Some(s3) = &config.s3 {
        let tier = S3::over(bucket.clone(), &s3.prefix).unwrap();
        tiers.s3 = Some((Box::new(tier), Speed { latency: 0.05, bytes_per_second: 2e8 }));
    }
    let clock = clock.clone();
    let now = Arc::new(move || clock.load(Ordering::Relaxed));
    Store::open(config, tiers, Seal::new(Some(KEY)).unwrap(), now).unwrap()
}
