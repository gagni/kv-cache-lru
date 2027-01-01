//! S3 as the daemon uses it, against the real service whose address is in `KV_CACHE_LRU_TEST_S3_URL`: `npm run test:s3`. Its
//! key has to be allowed to make buckets and to delete them: these tests make their own, and delete them.

#[path = "common/daemon.rs"]
mod common;

use common::{BYTES, Daemon, assert_filled, find_in, keep_in, prompt};
use kv_cache_lru::blocks::{Name, Place, Run};
use kv_cache_lru::digest;
use kv_cache_lru::policy::Level;
use kv_cache_lru::tiers::s3::S3;
use kv_cache_lru::tiers::s3::address::{Address, Keys};
use kv_cache_lru::tiers::s3::service::Service;
use kv_cache_lru::tiers::seal::Seal;
use kv_cache_lru::tiers::transfer::{self, Lost, Scratch};
use kv_cache_lru::tiers::{self, Tier, ram};
use std::io;
use std::time::{Duration, Instant};
use tokio::runtime::{Builder, Runtime};

const BLOCK: usize = 16 << 10;

/// The address of the service, without the bucket that it may name.
fn service() -> String {
    let url = std::env::var("KV_CACHE_LRU_TEST_S3_URL").expect("KV_CACHE_LRU_TEST_S3_URL is not set");
    let (place, parameters) = url.split_once('?').unwrap_or((&url, ""));
    format!("s3://{}/?{parameters}", place.trim_start_matches("s3://").split('/').next().unwrap())
}

fn address() -> Address {
    service().try_into().unwrap()
}

/// The bucket of a model that nobody else has. It goes with the test, and so does what is in it.
struct Bucket {
    name: String,
    service: Service,
    runtime: Runtime,
}

impl Bucket {
    fn new() -> Bucket {
        let runtime = Builder::new_current_thread().enable_all().build().unwrap();
        let name = format!("kv-cache-lru-test-{}", tiers::name(ram::random_id()));
        Bucket { name, service: Service::new(&address()).unwrap(), runtime }
    }

    fn space(&self) -> String {
        format!("{}/build", self.name)
    }

    fn ask(&self, method: &str, what: &str) -> io::Result<(u16, String)> {
        self.runtime.block_on(self.service.ask(method, &format!("{}{what}", self.name), String::new()))
    }

    /// The names of its objects, `None` when it does not exist.
    fn objects(&self) -> Option<Vec<String>> {
        let (status, listed) = self.ask("GET", "?list-type=2").ok()?;
        let name = |part: &str| part.split_once("</Key>").map(|(name, _)| name.to_string());
        (status == 200).then(|| listed.split("<Key>").filter_map(name).collect())
    }

    fn wait_until_empty(&self) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while self.objects() != Some(Vec::new()) {
            assert!(Instant::now() < deadline, "objects that are not deleted");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Bucket {
    fn drop(&mut self) {
        for object in self.objects().unwrap_or_default() {
            let _ = self.ask("DELETE", &format!("/{object}"));
        }
        let _ = self.ask("DELETE", "");
    }
}

#[test]
#[ignore = "needs an S3 service"]
fn packs_go_to_the_service_and_back() {
    let model = Bucket::new();
    let (s3, seal) = (S3::connect(&address(), "here").unwrap(), Seal::new(Some(&"5a".repeat(32))).unwrap());
    let bucket = s3.bucket(&model.space()).unwrap();
    assert_eq!((&bucket, model.objects()), (&model.name, Some(Vec::new())));
    // 40 MiB: several parts
    let content: Vec<u8> = (0..40 << 18_u32).flat_map(u32::to_le_bytes).collect();
    let blocks: Vec<&[u8]> = content.chunks(BLOCK).collect();
    let names: Vec<Name> =
        blocks.iter().map(|block| Name { block: 0, digest: digest::of(block), length: BLOCK as u32 }).collect();
    let write = |id, count: usize| {
        transfer::write(&s3, &bucket, id, count, |_, number, pack| {
            Ok(vec![(0, seal.close(&names[number].digest, blocks[number], pack)?)])
        })
    };
    let written = write(1, blocks.len()).unwrap();
    write(2, 1).unwrap();
    let mut ids = s3.list(&bucket).unwrap();
    ids.sort();
    assert_eq!(ids, [1, 2]);
    assert!(model.objects().unwrap().contains(&"here/0000000000000001".into()));

    let taken = u64::from(written[0].1);
    let read = |pack| {
        let place = |(at, name): (u64, &Name)| (*name, Place { pack, at: at * taken, bytes: taken as u32 });
        let (mut own, mut loaded) = (Scratch::default(), Vec::new());
        for run in Run::gather(Level::S3, (0..).zip(&names).map(place).collect(), |_| bucket.clone()) {
            transfer::read(&s3, &seal, &run, (&mut own.bytes, &mut own.expand), |_, _, block| {
                loaded.extend_from_slice(block);
                Ok(())
            })?;
        }
        io::Result::Ok(loaded)
    };
    assert!(read(1).unwrap() == content);
    for gone in [2, 3] {
        assert_eq!(Lost::pack(&read(gone).unwrap_err()), Some(gone), "cut, then absent");
    }

    let speed = transfer::measure(Level::S3, &s3, &bucket, &seal).unwrap();
    println!("latency {:.0} ms, {:.0} MB/s", speed.latency * 1e3, speed.bytes_per_second / 1e6);
    s3.delete(&bucket, 1);
    s3.delete(&bucket, 2);
    model.wait_until_empty();
}

#[test]
#[ignore = "needs an S3 service"]
fn a_bucket_is_made_when_it_is_missing_and_found_when_it_is_there() {
    let model = Bucket::new();
    let named = Address { bucket: model.name.clone(), ..address() };
    assert!(S3::connect(&named, "here").unwrap().list(&model.name).unwrap().is_empty(), "no bucket, nothing in it");
    assert_eq!(model.objects(), None);
    for what in ["made", "found"] {
        assert_eq!(S3::connect(&named, "here").unwrap().bucket("").unwrap(), model.name, "{what}");
    }
    assert_eq!(S3::connect(&address(), "here").unwrap().bucket(&model.space()).unwrap(), model.name, "ours already");

    // deleted under a daemon that uses it
    let s3 = S3::connect(&named, "here").unwrap();
    s3.bucket("").unwrap();
    model.ask("DELETE", "").unwrap();
    let write = || {
        let mut parts = vec![vec![7; 10]];
        s3.write(&model.name, 1, &mut || Ok(parts.pop()))
    };
    // refused, except by the services that make the bucket again by themselves
    let _ = write();
    s3.bucket("").unwrap();
    write().unwrap();
    assert_eq!(s3.list(&model.name).unwrap(), [1]);

    let keys = address().keys.expect("the address has no key");
    for address in [named, address()] {
        let wrong = Address { keys: Some(Keys { secret: "wrong".into(), ..keys.clone() }), ..address };
        let refused = S3::connect(&wrong, "here").unwrap().bucket(&model.space()).unwrap_err().to_string();
        assert!(refused.contains("403") && !refused.contains("wrong"), "{refused}");
    }
}

#[test]
#[ignore = "needs an S3 service"]
fn a_daemon_that_is_given_the_address_alone_keeps_each_model_in_its_bucket() {
    let models = [Bucket::new(), Bucket::new()];
    let (service, key) = (service(), "5a".repeat(32));
    let variables = [("KV_CACHE_LRU_S3_URL", &*service), ("KV_CACHE_LRU_KEY", &key)];
    let start = |dir| Daemon::with(dir, "write_after = \"0s\"\n[ram]\nmax = \"64MiB\"\n", &variables);
    let daemon = start(tempfile::tempdir().unwrap());
    for (number, model) in (1..).zip(&models) {
        keep_in(&daemon.client(), &model.space(), &prompt(10_000 * number), &vec![number as u8; BYTES as usize]);
    }
    let deadline = Instant::now() + Duration::from_secs(60);
    while daemon.stats()["levels"][2]["entries"] != 2 {
        assert!(Instant::now() < deadline, "{}", daemon.stats());
        std::thread::sleep(Duration::from_millis(50));
    }

    let daemon = start(daemon.stop());
    for (number, model) in (1..).zip(&models) {
        let client = daemon.client();
        let found = find_in(&client, &model.space(), &prompt(10_000 * number));
        assert_eq!((found.text("level"), found.text("at")), ("s3", "3000"));
        assert_filled(&client, &found, number as u8);
        let objects = model.objects().unwrap();
        assert!(objects.len() == 1 && objects[0].starts_with("kv-cache-lru/"), "{objects:?}");
    }
    assert_eq!(daemon.command(&["forget", "someone"]), "2 contexts deleted\n");
    models.iter().for_each(Bucket::wait_until_empty);
}
