//! The S3 level against a real service. Needs `KV_CACHE_LRU_TEST_S3_ENDPOINT`, `KV_CACHE_LRU_TEST_S3_BUCKET` and the access in
//! `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY`: `npm run test:s3`. It works in a folder of its own and empties it.

use kv_cache_lru::config;
use kv_cache_lru::tiers::s3::S3;
use kv_cache_lru::tiers::seal::Seal;
use kv_cache_lru::tiers::{Tier, ram, transfer};
use std::os::unix::fs::FileExt;
use std::time::{Duration, Instant};

const BYTES: u64 = (40 << 20) + 1_234;

#[test]
#[ignore = "needs an S3 service"]
fn a_content_goes_to_the_service_and_back() {
    let given = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"));
    let settings = config::S3 {
        bucket: given("KV_CACHE_LRU_TEST_S3_BUCKET"),
        endpoint: given("KV_CACHE_LRU_TEST_S3_ENDPOINT"),
        region: std::env::var("AWS_REGION").unwrap_or_else(|_| "us-east-1".into()),
        prefix: format!("kv-cache-lru-test-{:016x}", ram::random_id()),
        ..config::S3::default()
    };
    let (s3, seal) = (S3::connect(&settings).unwrap(), Seal::new(Some(&"5a".repeat(32))).unwrap());
    let content = ram::allocate(BYTES).unwrap();
    for at in (0..BYTES).step_by(4096) {
        content.write_all_at(&[(at / 4096) as u8], at).unwrap();
    }
    transfer::store(&s3, &seal, 1, &content, BYTES).unwrap();
    transfer::store(&s3, &seal, 2, &content, 100).unwrap();
    let mut ids = s3.list().unwrap();
    ids.sort();
    assert_eq!(ids, [1, 2]);

    let loaded = ram::allocate(BYTES).unwrap();
    transfer::load(&s3, &seal, 1, &loaded, BYTES).unwrap();
    assert_eq!(ram::checksum(&loaded, BYTES).unwrap(), ram::checksum(&content, BYTES).unwrap());
    assert!(transfer::load(&s3, &seal, 3, &loaded, 100).is_err());

    let speed = transfer::measure(&s3, &seal).unwrap();
    println!("latency {:.0} ms, {:.0} MB/s", speed.latency * 1e3, speed.bytes_per_second / 1e6);
    s3.delete(1);
    s3.delete(2);
    let deadline = Instant::now() + Duration::from_secs(20);
    while !s3.list().unwrap().is_empty() {
        assert!(Instant::now() < deadline, "objects that are not deleted");
        std::thread::sleep(Duration::from_millis(50));
    }
}
