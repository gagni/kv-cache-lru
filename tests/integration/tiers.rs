//! The store over its three levels, with a clock, speeds and limits that the tests choose.

mod blocks;
mod buckets;
mod common;
mod pages;

use common::{Bench, MIB, SPACE, bytes, content, conversation, damage, tokens};
use kv_cache_lru::policy::Level;
use kv_cache_lru::store::{Content, Put, Refusal};
use memmap2::MmapMut;
use std::os::unix::fs::FileExt;
use std::sync::atomic::Ordering;
use std::time::Duration;

const MINUTE: u64 = 60_000;
const HOUR: u64 = 60 * MINUTE;
const DAY: u64 = 24 * HOUR;

#[test]
fn a_prompt_finds_the_state_that_goes_furthest() {
    let bench = Bench::new("");
    let first = bench.keep(&tokens(0..1_000), Put { owner: "someone else".into(), ..Put::default() });
    let second = bench.keep(&tokens(0..2_000), Put { points: vec![500], ..Put::default() });
    // the second state shares 1,500 tokens but cannot start again from there
    let mut prompt = tokens(0..1_500);
    prompt.extend(tokens(9_000..9_100));
    let found = bench.find(&prompt, 0).unwrap();
    assert_eq!((found.id, found.at, found.level), (first, 1_000, Level::Ram));
    let found = bench.find(&tokens(0..600), 0).unwrap();
    assert_eq!((found.id, found.at), (second, 500));
    assert_eq!(bench.find(&tokens(0..3_000), 0).unwrap().at, 2_000);
    // nothing beyond what the engine has, nor for other tokens
    assert!(bench.find(&tokens(0..600), 500).is_none());
    assert!(bench.find(&tokens(1..3_000), 0).is_none());
}

#[test]
fn the_ram_limit_holds_and_the_least_used_leaves_first() {
    let bench = Bench::new("[ram]\nmax = \"4MiB\"");
    let popular = bench.keep(&conversation(0), Put::default());
    for _ in 0..5 {
        bench.find(&conversation(0), 0).unwrap();
    }
    for number in 1..8 {
        bench.advance(MINUTE);
        bench.keep(&conversation(number), Put::default());
        assert!(bench.level(Level::Ram).bytes <= 4 * MIB);
    }
    assert_eq!(bench.find(&conversation(0), 0).unwrap().id, popular);
    assert!((1..5).all(|number| bench.find(&conversation(number), 0).is_none()));
    assert!((5..8).all(|number| bench.find(&conversation(number), 0).is_some()));
}

#[test]
fn what_left_ram_comes_back_from_the_disk_as_it_was() {
    let bench = Bench::new("[ram]\nmax = \"2MiB\"\n[disk]\nmin_free = \"0B\"");
    let ids: Vec<_> = (0..5)
        .map(|number| {
            bench.advance(1_000);
            bench.keep(&conversation(number), Put::default())
        })
        .collect();
    assert_eq!(bench.level(Level::Ram).bytes, 2 * MIB);
    let found = bench.find(&conversation(0), 0).unwrap();
    assert_eq!((found.id, found.level), (ids[0], Level::Disk));
    assert!(found.wait > 0.0);
    bench.assert_content(ids[0], &conversation(0));
    assert_eq!(bench.find(&conversation(0), 0).unwrap().level, Level::Ram);
}

#[test]
fn nobody_changes_a_content_once_it_is_kept() {
    let bench = Bench::new("");
    let content = content(&conversation(0));
    let write = || {
        let (id, file) = bench.store.reserve(2_000, MIB).unwrap();
        file.write_all_at(&content, 0).unwrap();
        (id, file)
    };
    let commit = |id, number| bench.store.commit(id, Put { space: SPACE.into(), ..Put::default() }, &bytes(&conversation(number)));
    let (id, written) = write();
    commit(id, 0).unwrap();
    let Content::Ready(given, _) = bench.store.content(id, Duration::ZERO) else { panic!("not in RAM") };
    for file in [&written, &given] {
        assert!(file.write_all_at(b"x", 0).is_err() && file.set_len(0).is_err());
    }
    // an engine that still maps what it wrote can change that, not what was kept
    let (other, written) = write();
    // SAFETY: nobody else writes in this file while it is mapped
    let mut mapped = unsafe { MmapMut::map_mut(&written) }.unwrap();
    commit(other, 1).unwrap();
    mapped.fill(0);
    assert!(bench.read(id).unwrap() == content && bench.read(other).unwrap() == content);
}

#[test]
fn a_file_counts_for_the_size_that_was_reserved() {
    let bench = Bench::new("");
    let commit = |size: u64| {
        let (id, file) = bench.store.reserve(2_000, MIB).unwrap();
        file.write_all_at(&content(&conversation(0)), 0).unwrap();
        file.set_len(size).unwrap();
        bench.store.commit(id, Put { space: SPACE.into(), ..Put::default() }, &bytes(&conversation(0))).map(|_| id)
    };
    assert_eq!(commit(MIB - 1).unwrap_err(), Refusal::Invalid);
    assert_eq!(bench.level(Level::Ram).bytes, 0);
    bench.assert_content(commit(2 * MIB).unwrap(), &conversation(0));
    assert_eq!(bench.level(Level::Ram).bytes, MIB);
}

#[test]
fn a_level_refuses_what_is_short_or_as_fast_to_read_again() {
    let bench = Bench::new("[ram]\nmax = \"1MiB\"\n[disk]\nmin_free = \"0B\"\nmin_tokens = 500");
    bench.keep(&tokens(0..499), Put::default());
    // 1 ms to read again, as much to load: not worth a place at a gain of 2
    bench.keep(&conversation(1), Put { read_seconds: 0.002, ..Put::default() });
    bench.keep(&conversation(2), Put::default());
    bench.keep(&conversation(3), Put::default());
    bench.quiet();
    assert!(bench.find(&tokens(0..600), 0).is_none());
    assert!(bench.find(&conversation(1), 0).is_none());
    assert_eq!(bench.find(&conversation(2), 0).unwrap().level, Level::Disk);
}

#[test]
fn a_slower_place_is_not_used_when_reading_is_faster() {
    let bench = Bench::new("[ram]\nmax = \"1MiB\"\n[disk]\nmin_free = \"0B\"");
    bench.keep(&conversation(0), Put::default());
    bench.keep(&conversation(1), Put::default());
    bench.quiet();
    assert!(bench.find_at_speed(&conversation(0), 1e9).is_none());
    assert!(bench.find_at_speed(&conversation(0), 1e3).is_some());
}

#[test]
fn time_sends_the_unused_down_then_away() {
    let bench = Bench::new("[disk]\nmin_free = \"0B\"\n[s3]\nurl = \"s3:///b\"\nidle = \"10d\"");
    bench.keep(&conversation(0), Put::default());
    let places = || Level::ALL.map(|level| bench.level(level).entries);
    bench.tick();
    assert_eq!(places(), [1, 0, 0]);
    bench.advance(10_000);
    bench.tick();
    assert_eq!(places(), [1, 1, 0], "a copy on disk after write_after");
    bench.advance(HOUR);
    bench.tick();
    assert_eq!(places(), [0, 1, 0], "out of RAM after an hour");
    bench.advance(7 * DAY);
    bench.tick();
    assert_eq!(places(), [0, 0, 1], "on S3 after a week");
    bench.advance(3 * DAY);
    bench.tick();
    assert_eq!(places(), [0, 0, 0], "nowhere after ten days");
    assert!(bench.find(&conversation(0), 0).is_none());
}

#[test]
fn what_is_used_every_day_is_deleted_at_its_maximum_age() {
    let bench = Bench::new("[disk]\nmin_free = \"0B\"");
    bench.keep(&conversation(0), Put::default());
    for _ in 0..29 {
        bench.advance(DAY);
        bench.tick();
        assert!(bench.find(&conversation(0), 0).is_some());
        bench.quiet();
    }
    bench.advance(DAY);
    bench.tick();
    assert!(bench.find(&conversation(0), 0).is_none());
    assert!(Level::ALL.iter().all(|level| bench.level(*level).bytes == 0));
}

#[test]
fn a_full_disk_sends_the_least_used_to_s3() {
    let bench = Bench::new("[ram]\nmax = \"1MiB\"\n[disk]\nmax = \"3100KiB\"\nmin_free = \"0B\"\n[s3]\nurl = \"s3:///b\"");
    for number in 0..8 {
        bench.advance(MINUTE);
        bench.keep(&conversation(number), Put::default());
    }
    bench.quiet();
    assert_eq!((bench.level(Level::Disk).entries, bench.level(Level::S3).entries), (3, 4));
    for number in 0..8 {
        let found = bench.find(&conversation(number), 0).unwrap();
        bench.assert_content(found.id, &conversation(number));
    }
}

#[test]
fn a_guaranteed_context_outlives_any_pressure_until_its_time() {
    let bench = Bench::new(
        "[ram]\nmax = \"2MiB\"\n[disk]\nmax = \"2100KiB\"\nmin_free = \"0B\"\n[s3]\nurl = \"s3:///b\"\nmax = \"3100KiB\"",
    );
    let kept = bench.keep(&conversation(0), Put { keep: Some(2 * HOUR), ..Put::default() });
    let pressure = |from: u64| {
        for number in from..from + 20 {
            bench.advance(MINUTE);
            bench.keep(&conversation(number), Put::default());
            bench.tick();
        }
    };
    pressure(1);
    assert!(bench.find(&conversation(1), 0).is_none());
    let found = bench.find(&conversation(0), 0).unwrap();
    assert_eq!((found.id, found.level), (kept, Level::S3), "no room in RAM nor on disk: it is on S3");
    bench.assert_content(kept, &conversation(0));
    bench.advance(2 * HOUR);
    pressure(100);
    assert!(bench.find(&conversation(0), 0).is_none());
}

#[test]
fn a_guarantee_is_renewed_by_each_use_and_passes_on_with_the_conversation() {
    let bench = Bench::new("[guarantee]\ndefault = \"30m\"");
    bench.keep(&conversation(0), Put::default());
    let guaranteed = || bench.level(Level::Ram).guaranteed;
    bench.advance(20 * MINUTE);
    bench.find(&conversation(0), 0).unwrap();
    bench.advance(20 * MINUTE);
    assert_eq!(guaranteed(), MIB);
    let longer: Vec<u32> = conversation(0).into_iter().chain(tokens(50_000..51_000)).collect();
    bench.keep(&longer, Put { keep: Some(0), ..Put::default() });
    assert_eq!(guaranteed(), MIB, "the longer state has the guarantee of the one it replaces");
    bench.advance(10 * MINUTE);
    bench.tick();
    assert_eq!(guaranteed(), 0);
}

#[test]
fn a_guarantee_that_cannot_hold_is_refused_and_the_context_kept_without() {
    let bench = Bench::new("[ram]\nmax = \"4MiB\"");
    let keep = |number| bench.try_keep(&conversation(number), Put { keep: Some(HOUR), ..Put::default() }).unwrap().1;
    assert!(keep(0) > 0 && keep(1) > 0);
    assert_eq!(keep(2), 0, "half of the RAM is taken by the first two");
    assert_eq!(bench.level(Level::Ram).entries, 3);
    for number in 3..20 {
        bench.advance(1_000);
        bench.keep(&conversation(number), Put::default());
    }
    assert!(bench.find(&conversation(0), 0).is_some() && bench.find(&conversation(1), 0).is_some());
    assert!(bench.find(&conversation(2), 0).is_none());
}

#[test]
fn a_conversation_replaces_its_earlier_states_and_no_one_elses() {
    let bench = Bench::new("");
    let question = tokens(0..1_000);
    let turn = |tokens: &[u32], owner: &str| {
        let put = Put { points: vec![900, 999], turn: Some(999), owner: owner.into(), ..Put::default() };
        bench.keep(tokens, put)
    };
    let answered: Vec<u32> = question.iter().copied().chain(tokens(5_000..5_200)).collect();
    turn(&answered, "one");
    turn(&answered, "two");
    bench.keep(&tokens(0..900), Put { shared: true, ..Put::default() });
    assert_eq!(bench.level(Level::Ram).entries, 3);
    // the next turn holds the question, and the answer without what the model thought
    let next: Vec<u32> = question.iter().copied().chain(tokens(6_000..6_500)).collect();
    let last = bench.keep(&next, Put { owner: "one".into(), ..Put::default() });
    assert_eq!(bench.level(Level::Ram).entries, 3);
    assert_eq!(bench.find(&next, 0).unwrap().id, last);
    assert_eq!(bench.find(&answered, 0).unwrap().at, 1_200, "the other user's");
    // the same common start again: one is enough
    bench.keep(&tokens(0..900), Put { shared: true, owner: "three".into(), ..Put::default() });
    assert_eq!(bench.level(Level::Ram).entries, 3);
}

#[test]
fn a_restart_finds_the_contents_again_and_cleans_what_has_no_owner() {
    let settings = "[ram]\nmax = \"8MiB\"\n[disk]\nmax = \"2100KiB\"\nmin_free = \"0B\"\n[s3]\nurl = \"s3:///b\"";
    let bench = Bench::new(settings);
    for number in 0..5 {
        bench.advance(MINUTE);
        bench.keep(&conversation(number), Put::default());
    }
    let contents = bench.dir.path().join("contents");
    let bench = bench.restart(|| {
        let names: Vec<_> = std::fs::read_dir(&contents).unwrap().map(|file| file.unwrap().path()).collect();
        assert_eq!(names.len(), 2);
        std::fs::remove_file(&names[0]).unwrap();
        std::fs::write(contents.join("00000000000000ff"), b"no row").unwrap();
    });
    let found = (0..5).filter_map(|number| Some((number, bench.find(&conversation(number), 0)?)));
    let found: Vec<_> = found.collect();
    assert_eq!(found.len(), 4, "all but the one whose file was lost");
    for (number, found) in &found {
        bench.assert_content(found.id, &conversation(*number));
    }
    assert!(!contents.join("00000000000000ff").exists());
}

#[test]
fn a_damaged_content_is_given_up() {
    let bench = Bench::new("[disk]\nmin_free = \"0B\"");
    let id = bench.keep(&conversation(0), Put::default());
    let bench = bench.restart(|| {});
    let path = bench.packs()[0].0.clone();
    damage(&path, 1_000);
    assert!(bench.find(&conversation(0), 0).is_some());
    assert!(matches!(bench.store.content(id, Duration::from_secs(5)), Content::Gone));
    assert!(bench.find(&conversation(0), 0).is_none());
    assert!(!path.exists());
}

#[test]
fn a_level_that_fails_is_left_alone_for_a_minute() {
    let bench = Bench::new("[ram]\nmax = \"1MiB\"\n[disk]\nmin_free = \"0B\"");
    bench.disk.writes_fail.store(true, Ordering::Relaxed);
    bench.keep(&conversation(0), Put::default());
    bench.keep(&conversation(1), Put::default());
    assert!(bench.find(&conversation(0), 0).is_none(), "the disk failed: gone");
    bench.disk.writes_fail.store(false, Ordering::Relaxed);
    bench.keep(&conversation(2), Put::default());
    assert!(bench.find(&conversation(1), 0).is_none(), "the disk is not tried again yet");
    bench.advance(MINUTE);
    bench.keep(&conversation(3), Put::default());
    assert_eq!(bench.find(&conversation(2), 0).unwrap().level, Level::Disk);
}

#[test]
fn a_user_is_forgotten_everywhere() {
    let bench = Bench::new("[ram]\nmax = \"2MiB\"\n[disk]\nmax = \"1100KiB\"\nmin_free = \"0B\"\n[s3]\nurl = \"s3:///b\"");
    for number in 0..6 {
        let owner = if number % 2 == 0 { "one" } else { "two" };
        bench.keep(&conversation(number), Put { owner: owner.into(), keep: Some(HOUR), ..Put::default() });
    }
    bench.quiet();
    assert_eq!(bench.store.forget(""), 0);
    assert_eq!(bench.store.forget("one"), 3);
    assert!((0..6).all(|number| bench.find(&conversation(number), 0).is_some() == (number % 2 == 1)));
}

#[test]
fn an_engine_keeps_reading_a_content_that_was_deleted() {
    let bench = Bench::new("");
    let id = bench.keep(&conversation(0), Put { owner: "one".into(), ..Put::default() });
    let Content::Ready(content, _) = bench.store.content(id, Duration::ZERO) else { panic!("not in RAM") };
    let read = |from: &std::fs::File| {
        let mut bytes = vec![0; MIB as usize];
        from.read_exact_at(&mut bytes, 0).unwrap();
        bytes
    };
    let before = read(&content);
    bench.store.forget("one");
    bench.keep(&conversation(1), Put::default());
    assert!(read(&content) == before);
}

#[test]
fn a_reservation_counts_until_it_is_given_back() {
    let bench = Bench::new("[ram]\nmax = \"2MiB\"\nmin_tokens = 10");
    let (first, _) = bench.store.reserve(1_000, MIB).unwrap();
    let (second, _) = bench.store.reserve(1_000, MIB).unwrap();
    assert_eq!(bench.store.reserve(1_000, MIB).unwrap_err(), Refusal::NoRoom);
    bench.store.release(first);
    bench.store.release(second);
    assert_eq!(bench.store.reserve(1_000, 2 * MIB + 1).unwrap_err(), Refusal::TooLarge);
    assert_eq!(bench.store.reserve(9, MIB).unwrap_err(), Refusal::TooShort);
    let (third, _) = bench.store.reserve(1_000, 2 * MIB).unwrap();
    let past_the_end = Put { points: vec![11], ..Put::default() };
    assert_eq!(bench.store.commit(third, past_the_end, &bytes(&tokens(0..10))).unwrap_err(), Refusal::Invalid);
    assert_eq!(bench.level(Level::Ram).bytes, 0);
}
