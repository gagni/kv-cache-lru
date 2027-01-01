//! The S3 level against a real service. Needs `KV_CACHE_LRU_TEST_S3_ENDPOINT`, `KV_CACHE_LRU_TEST_S3_BUCKET` and the access in
//! `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY`: `npm run test:s3`. It works in a folder of its own and empties it.

use kv_cache_lru::blocks::{Name, Place, Run};
use kv_cache_lru::policy::Level;
use kv_cache_lru::tiers::s3::S3;
use kv_cache_lru::tiers::seal::Seal;
use kv_cache_lru::tiers::transfer::{self, Lost, Scratch};
use kv_cache_lru::tiers::{Tier, ram};
use kv_cache_lru::{config, digest};
use std::time::{Duration, Instant};

const BLOCK: usize = 16 << 10;

#[test]
#[ignore = "needs an S3 service"]
fn packs_go_to_the_service_and_back() {
    let given = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"));
    let settings = config::S3 {
        bucket: given("KV_CACHE_LRU_TEST_S3_BUCKET"),
        endpoint: given("KV_CACHE_LRU_TEST_S3_ENDPOINT"),
        region: std::env::var("AWS_REGION").unwrap_or_else(|_| "us-east-1".into()),
        prefix: format!("kv-cache-lru-test-{:016x}", ram::random_id()),
        ..config::S3::default()
    };
    let (s3, seal) = (S3::connect(&settings).unwrap(), Seal::new(Some(&"5a".repeat(32))).unwrap());
    // 40 MiB: several parts
    let content: Vec<u8> = (0..40 << 18_u32).flat_map(u32::to_le_bytes).collect();
    let blocks: Vec<&[u8]> = content.chunks(BLOCK).collect();
    let names: Vec<Name> =
        blocks.iter().map(|block| Name { block: 0, digest: digest::of(block), length: BLOCK as u32 }).collect();
    let write = |id, count: usize| {
        transfer::write(&s3, id, count, |_, number, pack| {
            Ok(vec![(0, seal.close(&names[number].digest, blocks[number], pack)?)])
        })
    };
    let written = write(1, blocks.len()).unwrap();
    write(2, 1).unwrap();
    let mut ids = s3.list().unwrap();
    ids.sort();
    assert_eq!(ids, [1, 2]);

    let taken = u64::from(written[0].1);
    let read = |pack| {
        let place = |(at, name): (u64, &Name)| (*name, Place { pack, at: at * taken, bytes: taken as u32 });
        let (mut own, mut loaded) = (Scratch::default(), Vec::new());
        for run in Run::gather(Level::S3, (0..).zip(&names).map(place).collect()) {
            transfer::read(&s3, &seal, &run, (&mut own.bytes, &mut own.expand), |_, _, block| {
                loaded.extend_from_slice(block);
                Ok(())
            })?;
        }
        std::io::Result::Ok(loaded)
    };
    assert!(read(1).unwrap() == content);
    for gone in [2, 3] {
        assert_eq!(Lost::pack(&read(gone).unwrap_err()), Some(gone), "cut, then absent");
    }

    let speed = transfer::measure(Level::S3, &s3, &seal).unwrap();
    println!("latency {:.0} ms, {:.0} MB/s", speed.latency * 1e3, speed.bytes_per_second / 1e6);
    s3.delete(1);
    s3.delete(2);
    let deadline = Instant::now() + Duration::from_secs(20);
    while !s3.list().unwrap().is_empty() {
        assert!(Instant::now() < deadline, "objects that are not deleted");
        std::thread::sleep(Duration::from_millis(50));
    }
}
