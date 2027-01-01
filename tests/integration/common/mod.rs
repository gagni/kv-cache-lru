//! A store in a folder of its own, with a bucket in memory and a clock that moves when it is told to.

use kv_cache_lru::config::Config;
use kv_cache_lru::policy::Level;
use kv_cache_lru::speed::Speed;
use kv_cache_lru::store::{Ask, Content, Found, LevelStats, Put, Refusal, Store, Tiers};
use kv_cache_lru::tiers::disk::Disk;
use kv_cache_lru::tiers::s3::S3;
use kv_cache_lru::tiers::seal::Seal;
use kv_cache_lru::tiers::{Id, Parts, Tier};
use object_store::memory::InMemory;
use std::io;
use std::ops::Range;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use tempfile::TempDir;

/// Size of a content, unless a test makes its own. Encrypted, its blocks take a little more.
pub const MIB: u64 = 1 << 20;
pub const SPACE: &str = "model/build";
const KEY: &str = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
const WAIT: Duration = Duration::from_secs(20);

pub struct Bench {
    pub store: Arc<Store>,
    pub dir: TempDir,
    pub disk: Arc<Faults>,
    settings: String,
    bucket: Arc<InMemory>,
    clock: Arc<AtomicU64>,
}

/// What goes wrong on the disk, while it is set.
#[derive(Default)]
pub struct Faults {
    pub writes_fail: AtomicBool,
    pub reads_wait: AtomicBool,
}

pub fn tokens(range: Range<u32>) -> Vec<u32> {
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

/// Bytes without any order, the same for the same seed.
pub fn noise(seed: u64, length: usize) -> Vec<u8> {
    let mut state = seed;
    let words = (0..length.div_ceil(8)).flat_map(|_| {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mixed = (state ^ state >> 30).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        let mixed = (mixed ^ mixed >> 27).wrapping_mul(0x94d0_49bb_1331_11eb);
        (mixed ^ mixed >> 31).to_le_bytes()
    });
    words.take(length).collect()
}

/// What stands for the state of an engine after these tokens: nothing in common with any other.
pub fn content(tokens: &[u32]) -> Vec<u8> {
    let seed = tokens.iter().fold(tokens.len() as u64, |seed, token| seed.wrapping_mul(1_000_003).wrapping_add(u64::from(*token)));
    noise(seed, MIB as usize)
}

/// Changes one byte of a file.
pub fn damage(path: &Path, at: u64) {
    let file = std::fs::OpenOptions::new().read(true).write(true).open(path).unwrap();
    let mut byte = [0];
    file.read_exact_at(&mut byte, at).unwrap();
    file.write_all_at(&[!byte[0]], at).unwrap();
}

impl Bench {
    pub fn new(settings: &str) -> Bench {
        let clock = Arc::new(AtomicU64::new(1_800_000_000_000));
        let (dir, bucket, disk) = (tempfile::tempdir().unwrap(), Arc::new(InMemory::new()), Arc::default());
        let store = open(settings, &dir, &bucket, &clock, &disk);
        Bench { store, dir, disk, settings: settings.into(), bucket, clock }
    }

    /// Stops the store, does `meanwhile`, and opens another one over the same folder and bucket.
    pub fn restart(self, meanwhile: impl FnOnce()) -> Bench {
        self.store.close(WAIT);
        let Bench { store, dir, disk, settings, bucket, clock } = self;
        drop(store);
        meanwhile();
        Bench { store: open(&settings, &dir, &bucket, &clock, &disk), dir, disk, settings, bucket, clock }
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
    pub fn try_keep(&self, tokens: &[u32], put: Put) -> Result<(Id, u64), Refusal> {
        self.try_keep_content(tokens, &content(tokens), put)
    }

    pub fn try_keep_content(&self, tokens: &[u32], content: &[u8], mut put: Put) -> Result<(Id, u64), Refusal> {
        put.space = SPACE.into();
        if put.read_seconds == 0.0 {
            put.read_seconds = 10.0;
        }
        let (id, file) = self.store.reserve(tokens.len() as u64, content.len() as u64)?;
        file.write_all_at(content, 0).unwrap();
        let kept_until = self.store.commit(id, put, &bytes(tokens))?;
        Ok((id, kept_until))
    }

    pub fn keep(&self, tokens: &[u32], put: Put) -> Id {
        self.try_keep(tokens, put).unwrap().0
    }

    pub fn keep_content(&self, tokens: &[u32], content: &[u8], put: Put) -> Id {
        self.try_keep_content(tokens, content, put).unwrap().0
    }

    pub fn find(&self, prompt: &[u32], floor: u64) -> Option<Found> {
        let ask = Ask { space: SPACE.into(), floor, limit: u64::MAX, tokens_per_second: 200.0, keep: None };
        self.store.find(&ask, &bytes(prompt))
    }

    pub fn find_at_speed(&self, prompt: &[u32], tokens_per_second: f64) -> Option<Found> {
        let ask = Ask { space: SPACE.into(), limit: u64::MAX, tokens_per_second, ..Ask::default() };
        self.store.find(&ask, &bytes(prompt))
    }

    /// Finds the state of a whole prompt and compares what an engine reads with what was kept; returns its level.
    pub fn assert_found(&self, prompt: &[u32], content: &[u8]) -> Level {
        let found = self.find(prompt, 0).expect("nothing was found");
        assert_eq!(found.at, prompt.len() as u64);
        assert!(self.read(found.id).expect("it is gone") == content, "another content");
        found.level
    }

    pub fn assert_content(&self, id: Id, tokens: &[u32]) {
        assert!(self.read(id).expect("it is gone") == content(tokens), "another content");
    }

    /// Under pressure, an entry can leave between the moment it is found and the moment it is read.
    pub fn assert_content_or_gone(&self, id: Id, content: &[u8]) {
        assert!(self.read(id).is_none_or(|read| read == content), "another content");
    }

    /// What an engine gets; `None` when the entry is gone.
    pub fn read(&self, id: Id) -> Option<Vec<u8>> {
        match self.store.content(id, WAIT) {
            Content::Ready(file, length) => {
                assert_eq!(file.metadata().unwrap().len(), length);
                let mut content = vec![0; length as usize];
                file.read_exact_at(&mut content, 0).unwrap();
                Some(content)
            }
            Content::Gone => None,
            Content::Coming => panic!("{id:x} does not come"),
        }
    }

    pub fn level(&self, level: Level) -> LevelStats {
        self.store.stats().levels[level as usize].clone()
    }

    /// The files of the disk, with their sizes.
    pub fn packs(&self) -> Vec<(PathBuf, u64)> {
        let files = std::fs::read_dir(self.dir.path().join("contents")).unwrap().map(Result::unwrap);
        let mut files: Vec<_> = files.map(|file| (file.path(), file.metadata().unwrap().len())).collect();
        files.sort();
        files
    }
}

struct Breakable(Disk, Arc<Faults>);

impl Tier for Breakable {
    fn write(&self, id: Id, parts: &mut Parts) -> io::Result<()> {
        if self.1.writes_fail.load(Ordering::Relaxed) { Err(io::Error::other("out of order")) } else { self.0.write(id, parts) }
    }

    fn read<'a>(&self, id: Id, range: Range<u64>, buffer: &'a mut Vec<u8>) -> io::Result<&'a mut [u8]> {
        while self.1.reads_wait.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(1));
        }
        self.0.read(id, range, buffer)
    }

    fn lanes(&self) -> usize {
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
    faults: &Arc<Faults>,
) -> Arc<Store> {
    let mut config = Config::parse(settings).unwrap();
    config.dir = dir.path().into();
    let mut tiers = Tiers::default();
    if let Some(disk) = &config.disk {
        let tier = Disk::open(dir.path().join("contents"), disk.min_free.0).unwrap();
        tiers.disk = Some((Box::new(Breakable(tier, faults.clone())), Speed { latency: 0.001, bytes_per_second: 1e9 }));
    }
    if let Some(s3) = &config.s3 {
        let tier = S3::over(bucket.clone(), &s3.prefix).unwrap();
        tiers.s3 = Some((Box::new(tier), Speed { latency: 0.05, bytes_per_second: 2e8 }));
    }
    let clock = clock.clone();
    let now = Arc::new(move || clock.load(Ordering::Relaxed));
    Store::open(config, tiers, Seal::new(Some(KEY)).unwrap(), now).unwrap()
}
