//! The buckets of S3: one for each model, unless the address names one.

use crate::common::{Bench, content, conversation};
use kv_cache_lru::policy::Level;
use kv_cache_lru::store::Put;

/// No disk: S3 is the only place under RAM, which contents leave after a minute.
const EACH: &str = "[ram]\nidle = \"1m\"\n[s3]\nurl = \"s3://KEY:SECRET@\"";
const ONE: &str = "[ram]\nidle = \"1m\"\n[s3]\nurl = \"s3://KEY:SECRET@/models\"";
const MINUTE: u64 = 60_000;

/// Keeps a context of this space for a user of the same name, and sends it to S3.
fn send(bench: &Bench, number: u64, space: &str) {
    bench.keep(&conversation(number), Put { space: space.into(), owner: space.into(), ..Put::default() });
    bench.advance(MINUTE);
    bench.tick();
    bench.tick();
}

/// The level that a context comes back from, once its bytes are checked.
fn level(bench: &Bench, number: u64, space: &str) -> Option<Level> {
    let found = bench.find_in(space, &conversation(number), 0)?;
    assert!(bench.read(found.id).expect("it is gone") == content(&conversation(number)), "another content");
    Some(found.level)
}

fn named(buckets: &[(&str, usize)]) -> Vec<(String, usize)> {
    buckets.iter().map(|(name, objects)| (name.to_string(), *objects)).collect()
}

#[test]
fn each_model_has_its_bucket_from_its_first_content_on() {
    let bench = Bench::new(EACH);
    assert_eq!((bench.buckets(), bench.level(Level::S3).bytes_per_second), (vec![], None));
    send(&bench, 0, "Model-4.1/one build");
    assert!(bench.level(Level::S3).bytes_per_second.is_some(), "the first bucket tells how fast S3 is");
    send(&bench, 1, "Model-4.1/another build");
    send(&bench, 2, "other/build");
    assert_eq!(bench.buckets(), named(&[("model-4-1", 2), ("other", 1)]));

    let bench = bench.restart(|| {});
    assert_eq!(level(&bench, 0, "Model-4.1/one build"), Some(Level::S3));
    assert_eq!(level(&bench, 2, "other/build"), Some(Level::S3));
    assert_eq!(level(&bench, 2, "Model-4.1/one build"), None, "a context of another space");
    assert_eq!(bench.store.forget("other/build"), 1);
    while bench.buckets() != named(&[("model-4-1", 2), ("other", 0)]) {
        std::thread::yield_now();
    }
}

#[test]
fn a_bucket_that_has_a_name_is_for_every_model() {
    let bench = Bench::new(ONE);
    send(&bench, 0, "one/build");
    send(&bench, 1, "taken/build");
    assert_eq!(bench.buckets(), named(&[("models", 2)]));
    let bench = bench.restart(|| {});
    assert_eq!([level(&bench, 0, "one/build"), level(&bench, 1, "taken/build")], [Some(Level::S3); 2]);
}

#[test]
fn a_bucket_that_was_deleted_only_takes_its_own_contents_away() {
    let bench = Bench::new(EACH);
    send(&bench, 0, "one/build");
    send(&bench, 1, "two/build");
    let cloud = bench.cloud.clone();
    let bench = bench.restart(|| drop(cloud.0.lock().unwrap().remove("one")));
    assert_eq!([level(&bench, 0, "one/build"), level(&bench, 1, "two/build")], [None, Some(Level::S3)]);
    send(&bench, 2, "one/build");
    assert_eq!(bench.buckets(), named(&[("one", 1), ("two", 1)]));
}

#[test]
fn a_bucket_of_someone_else_gets_nothing() {
    let bench = Bench::new(EACH);
    bench.keep(&conversation(0), Put { space: "taken/build".into(), ..Put::default() });
    bench.advance(MINUTE / 2);
    bench.tick();
    assert_eq!(level(&bench, 0, "taken/build"), Some(Level::Ram));
    assert_eq!((bench.buckets(), bench.level(Level::S3).entries), (vec![], 0));
}
