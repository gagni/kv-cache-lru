//! Contents that have blocks in common, over the three levels: the room they take, their packs, their compression.

use crate::common::{Bench, MIB, conversation, damage, noise, tokens};
use kv_cache_lru::policy::Level;
use kv_cache_lru::store::{Content, Put};
use std::os::unix::fs::MetadataExt;
use std::sync::atomic::Ordering;
use std::time::Duration;

const SIZE: usize = MIB as usize;
const MINUTE: u64 = 60_000;
const DAY: u64 = 24 * 60 * MINUTE;
const DISK: &str = "[disk]\nmin_free = \"0B\"\nidle = \"60d\"";

/// A content that starts like another one and goes on alone.
fn after(start: &[u8], seed: u64, more: usize) -> Vec<u8> {
    [start, &noise(seed, more)].concat()
}

/// Half noise, half zeros.
fn compressible(seed: u64, length: usize) -> Vec<u8> {
    noise(seed, length / 2).chunks(512).flat_map(|noise| [noise, &[0; 512][..noise.len()]].concat()).collect()
}

fn of(owner: u64) -> Put {
    Put { owner: format!("person {owner}"), ..Put::default() }
}

/// Keeps these contents, one for each conversation, and copies them lower one after the other.
fn keep_all(bench: &Bench, contents: &[Vec<u8>]) {
    for (number, content) in (0..).zip(contents) {
        bench.keep_content(&conversation(number), content, of(number));
        bench.advance(10_000);
        bench.tick();
    }
}

#[test]
fn people_on_one_document_take_its_room_once() {
    // RAM has room for two of them
    let bench = Bench::new(&format!("[ram]\nmax = \"2500KiB\"\n{DISK}"));
    let document = noise(1, SIZE);
    let contents: Vec<_> = (0..4).map(|number| after(&document, 10 + number, 100_000)).collect();
    keep_all(&bench, &contents);
    for (level, room) in [(Level::Ram, 2_500 << 10), (Level::Disk, MIB + 4 * 180_000)] {
        let stats = bench.level(level);
        assert_eq!((stats.entries, stats.content_bytes), (4, 4 * (MIB + 100_000)));
        assert!(stats.bytes < room, "{level:?}: {stats:?}");
    }
    // the one who brought the document goes, the others keep it, in RAM and on the disk
    assert_eq!(bench.store.forget("person 0"), 1);
    assert_eq!(bench.assert_found(&conversation(1), &contents[1]), Level::Ram);
    let bench = bench.restart(|| {});
    for number in 1..4 {
        assert_eq!(bench.assert_found(&conversation(number), &contents[number as usize]), Level::Disk);
    }
    (1..4).for_each(|number| assert_eq!(bench.store.forget(&format!("person {number}")), 1));
    bench.quiet();
    assert!(Level::ALL.iter().all(|level| bench.level(*level).bytes == 0));
    assert!(bench.packs().is_empty());
}

#[test]
fn ram_only_takes_contents_apart_for_the_room_it_needs() {
    let bench = Bench::new("[ram]\nmax = \"5200KiB\"");
    // 1.5 MiB each, of which 1 MiB is the same for all
    let contents: Vec<_> = (0..4).map(|number| after(&noise(1, SIZE), 10 + number, SIZE / 2)).collect();
    let keep = |number: u64| {
        bench.advance(1_000);
        bench.keep_content(&conversation(number), &contents[number as usize], of(number))
    };
    let taken = || bench.level(Level::Ram).bytes;
    // whether the engines are given the same file each time, and not one that is made for each of them
    let whole = |id| {
        let [one, other] = [(); 2].map(|()| match bench.store.content(id, Duration::ZERO) {
            Content::Ready(file, _) => file.metadata().unwrap().ino(),
            _ => panic!("not in RAM"),
        });
        one == other
    };
    let mut ids: Vec<_> = (0..3).map(keep).collect();
    assert_eq!(taken(), 9 * MIB / 2);
    assert!(ids.iter().all(|id| whole(*id)));
    // one more: the first one is now there by its own blocks, and the document in the other ones
    ids.push(keep(3));
    assert!((5 * MIB..5_200 << 10).contains(&taken()), "{}", taken());
    assert_eq!([0, 1, 2, 3].map(|number| whole(ids[number])), [false, true, true, true]);
    for (id, content) in ids.iter().zip(&contents) {
        assert!(bench.read(*id).unwrap() == *content);
    }
    // the last ones go: there is room again for the whole of the first one
    for (owner, room) in [("person 3", 9 * MIB / 2), ("person 2", 3 * MIB)] {
        bench.store.forget(owner);
        bench.quiet();
        assert!((room..room + (80 << 10)).contains(&taken()), "{}", taken());
    }
    assert!(whole(ids[0]) && bench.read(ids[0]).unwrap() == contents[0]);
    assert_eq!(taken(), 3 * MIB);
}

#[test]
fn the_next_turn_only_writes_what_is_new() {
    let bench = Bench::new(DISK);
    let first = noise(1, 3 * SIZE);
    keep_all(&bench, std::slice::from_ref(&first));
    let before = bench.packs();
    // like an engine's rows: most of them stay, the last ones change
    let content = after(&first[..first.len() - 200_000], 2, 400_000);
    let prompt = [conversation(0), tokens(1..500)].concat();
    bench.keep_content(&prompt, &content, of(0));
    bench.quiet();
    let packs = bench.packs();
    assert_eq!((before.len(), packs.len(), bench.level(Level::Disk).entries), (1, 2, 1));
    let new = packs.iter().find(|pack| !before.contains(pack)).unwrap();
    assert!(new.1 < 600_000, "{}", new.1);
    assert_eq!(bench.assert_found(&prompt, &content), Level::Ram);
    assert_eq!(bench.restart(|| {}).assert_found(&prompt, &content), Level::Disk);
}

#[test]
fn a_pack_that_is_little_used_is_written_again() {
    for settings in [DISK, "[s3]\nurl = \"s3:///b\""] {
        let (bench, level) = (Bench::new(settings), if settings == DISK { Level::Disk } else { Level::S3 });
        let first = noise(1, 3 * SIZE);
        keep_all(&bench, std::slice::from_ref(&first));
        let content = after(&first[..SIZE], 2, 100_000);
        let prompt = [conversation(0), tokens(1..500)].concat();
        bench.keep_content(&prompt, &content, of(0));
        bench.quiet();
        let taken = bench.level(level).bytes;
        assert!((content.len() as u64..content.len() as u64 + 50_000).contains(&taken), "{level:?}: {taken}");
        assert_eq!(bench.restart(|| {}).assert_found(&prompt, &content), level);
    }
}

#[test]
fn nothing_of_a_forgotten_user_stays_in_the_packs() {
    let bench = Bench::new(DISK);
    let document = noise(1, 3 * SIZE);
    let contents = [after(&document, 2, 50_000), after(&document, 3, 50_000)];
    keep_all(&bench, &contents);
    let before = bench.packs();
    assert_eq!(bench.store.forget("person 0"), 1);
    bench.quiet();
    let packs = bench.packs();
    let first = before.iter().max_by_key(|(_, bytes)| bytes).unwrap();
    assert!(packs.iter().all(|(path, _)| *path != first.0), "the pack with the document and what was theirs alone");
    let taken: u64 = packs.iter().map(|(_, bytes)| bytes).sum();
    assert_eq!(taken, bench.level(Level::Disk).bytes);
    assert!(taken < contents[1].len() as u64 + 10_000, "{taken}");
    assert_eq!(bench.restart(|| {}).assert_found(&conversation(1), &contents[1]), Level::Disk);
}

#[test]
fn no_pack_outlives_the_age_at_which_contents_go() {
    let bench = Bench::new(DISK);
    let document = noise(1, SIZE);
    keep_all(&bench, &[after(&document, 2, 50_000)]);
    let first = bench.packs();
    bench.advance(29 * DAY);
    let content = after(&document, 3, 50_000);
    bench.keep_content(&conversation(1), &content, of(1));
    bench.advance(10_000);
    bench.tick();
    assert_eq!(bench.packs().len(), 2);
    bench.advance(DAY);
    bench.tick();
    assert!(bench.packs().iter().all(|pack| !first.contains(pack)));
    assert!(bench.find(&conversation(0), 0).is_none());
    assert_eq!(bench.restart(|| {}).assert_found(&conversation(1), &content), Level::Disk);
}

#[test]
fn a_lost_or_damaged_pack_takes_along_those_who_need_it_and_no_one_else() {
    let document = noise(1, 2 * SIZE);
    let contents = [after(&document, 2, 50_000), after(&document, 3, 50_000), noise(4, SIZE)];
    for lost in [true, false] {
        let bench = Bench::new(DISK);
        keep_all(&bench, &contents);
        let (path, _) = bench.packs().into_iter().max_by_key(|(_, bytes)| *bytes).unwrap();
        let bench = bench.restart(|| {
            if lost { std::fs::remove_file(&path).unwrap() } else { damage(&path, 1_000_000) }
        });
        for number in 0..2 {
            let found = bench.find(&conversation(number), 0);
            assert!(found.is_none_or(|found| !lost && bench.read(found.id).is_none()), "person {number}, lost: {lost}");
            bench.quiet();
        }
        assert_eq!(bench.assert_found(&conversation(2), &contents[2]), Level::Disk);
        assert!(!path.exists());
        assert_eq!((bench.level(Level::Disk).entries, bench.packs().len()), (1, 1));
    }
}

#[test]
fn each_level_compresses_as_it_is_told() {
    for choices in [["none", "zstd", "none"], ["zstd", "none", "zstd:3"], ["zstd", "zstd", "zstd"], ["zstd:9", "zstd", "none"]] {
        let [ram, disk, s3] = choices;
        let bench = Bench::new(&format!(
            "compress_from = \"0B\"\n[ram]\nmax = \"3500KiB\"\ncompression = \"{ram}\"
             [disk]\ncompression = \"{disk}\"\nmin_free = \"0B\"\nidle = \"1h\"
             [s3]\nurl = \"s3:///b\"\ncompression = \"{s3}\""
        ));
        let content = compressible(1, 2 * SIZE);
        let check = |bench: &Bench, level: Level| {
            let (taken, whole) = (bench.level(level).bytes, content.len() as u64);
            let expected = if choices[level as usize] == "none" { whole..whole * 21 / 20 } else { whole * 2 / 5..whole * 3 / 5 };
            assert!(expected.contains(&taken), "{choices:?}, {level:?}: {taken}");
        };
        // RAM compresses for the room it needs, or sends the content to the disk when it may not
        let squeeze = |bench: &Bench| {
            bench.keep_content(&conversation(1), &noise(9, 2 * SIZE), of(1));
            bench.quiet();
            bench.store.forget("person 1");
            if ram == "none" { assert_eq!(bench.level(Level::Ram).bytes, 0) } else { check(bench, Level::Ram) }
        };
        bench.keep_content(&conversation(0), &content, of(0));
        assert_eq!(bench.level(Level::Ram).bytes, content.len() as u64, "as the engine wrote it");
        squeeze(&bench);
        bench.advance(10_000);
        bench.tick();
        check(&bench, Level::Disk);
        assert_eq!(bench.assert_found(&conversation(0), &content), if ram == "none" { Level::Disk } else { Level::Ram });
        let bench = bench.restart(|| {});
        assert_eq!(bench.assert_found(&conversation(0), &content), Level::Disk);
        squeeze(&bench);
        bench.advance(61 * MINUTE);
        bench.tick();
        assert_eq!(Level::ALL.map(|level| bench.level(level).entries), [0, 0, 1]);
        check(&bench, Level::S3);
        assert_eq!(bench.assert_found(&conversation(0), &content), Level::S3);
    }
}

#[test]
fn contents_under_the_threshold_are_not_compressed() {
    let bench = Bench::new(&format!("compression = \"zstd\"\ncompress_from = \"2MiB\"\n[ram]\nmax = \"4MiB\"\n{DISK}"));
    let (small, large) = (compressible(1, 2 * SIZE - 1024), compressible(2, 2 * SIZE));
    keep_all(&bench, &[small.clone(), large.clone()]);
    let (ram, disk) = (bench.level(Level::Ram).bytes, bench.level(Level::Disk).bytes);
    assert_eq!(ram, small.len() as u64 + 2 * MIB);
    assert!((small.len() as u64 + 2 * MIB * 2 / 5..small.len() as u64 + 2 * MIB * 3 / 5).contains(&disk), "{disk}");
    // RAM needs room: the large one gives it
    bench.keep_content(&conversation(2), &noise(3, SIZE / 2), of(2));
    bench.quiet();
    assert!(bench.level(Level::Ram).bytes - MIB / 2 - (small.len() as u64) < 2 * MIB * 3 / 5);
    assert_eq!(bench.assert_found(&conversation(0), &small), Level::Ram);
    assert_eq!(bench.assert_found(&conversation(1), &large), Level::Ram);
}

#[test]
fn a_content_on_its_way_to_ram_keeps_its_copy_on_the_disk() {
    let bench = Bench::new("[ram]\nmax = \"3MiB\"\n[disk]\nmax = \"3100KiB\"\nmin_free = \"0B\"");
    let keep = |number| {
        bench.advance(MINUTE);
        bench.keep(&conversation(number), Put::default());
    };
    (0..4).for_each(keep);
    bench.quiet();
    bench.disk.reads_wait.store(true, Ordering::Relaxed);
    let found = bench.find(&conversation(0), 0).unwrap();
    assert_eq!(found.level, Level::Disk);
    // the disk now has to let others in: this one is not the one that leaves, though used the least recently
    (4..8).for_each(keep);
    std::thread::sleep(Duration::from_millis(50));
    bench.disk.reads_wait.store(false, Ordering::Relaxed);
    bench.assert_content(found.id, &conversation(0));
}

#[test]
fn what_an_older_version_kept_is_dropped() {
    let bench = Bench::new(DISK);
    let path = bench.dir.path().join("index.sqlite");
    let old = bench.dir.path().join("contents/00000000000000ff");
    let bench = bench.restart(|| {
        ["", "-wal", "-shm"].iter().for_each(|end| drop(std::fs::remove_file(format!("{}{end}", path.display()))));
        let base = rusqlite::Connection::open(&path).unwrap();
        base.execute_batch(include_str!("../../migrations/20270101_entries.sql")).unwrap();
        let row = "INSERT INTO entries VALUES (255, 'model/build', '', 0, 9, 9, x'', 4, 1, 9.5, 1, 1, 1.5, 0, 1, 1, 0)";
        base.execute_batch(&format!("{row}; PRAGMA user_version = 1")).unwrap();
        std::fs::write(&old, b"whole").unwrap();
    });
    assert!(!old.exists());
    assert_eq!(bench.store.stats().entries, 0);
    let id = bench.keep(&conversation(0), Put::default());
    let bench = bench.restart(|| {});
    assert_eq!(bench.find(&conversation(0), 0).unwrap().id, id);
    bench.assert_content(id, &conversation(0));
}

#[test]
fn every_conversation_on_a_document_is_found_by_its_own_words() {
    let bench = Bench::new("");
    let prompt = |number: u32| [tokens(0..5_000), tokens(10_000 * (number + 1)..10_000 * (number + 1) + 50 + number)].concat();
    let ids: Vec<_> = (0..200).map(|number| bench.keep_content(&prompt(number), &noise(number.into(), 5_000), Put::default())).collect();
    for (number, id) in (0..).zip(&ids) {
        let found = bench.find(&[prompt(number), tokens(0..100)].concat(), 0).unwrap();
        assert_eq!((found.id, found.at), (*id, 5_050 + u64::from(number)));
    }
    assert!(bench.find(&tokens(0..5_000), 0).is_none(), "none of them starts again from the document alone");
}

#[test]
fn engines_at_once_get_the_right_contents_within_the_limits() {
    let bench = Bench::new(
        "compress_from = \"0B\"\n[ram]\nmax = \"4MiB\"\ncompression = \"zstd\"\n[disk]\nmax = \"6MiB\"\nmin_free = \"0B\"
         [s3]\nurl = \"s3:///b\"\nmax = \"8MiB\"\ncompression = \"zstd:3\"",
    );
    // three documents, 23 conversations on them, and the turns of each: 100 tokens and other bytes at the end
    let documents: Vec<_> = (0..3).map(|number| [noise(number, SIZE / 2), compressible(number, SIZE / 4)].concat()).collect();
    // RAM has a file for those over 1 MiB, the half of them
    let more = |number: u64| if number.is_multiple_of(2) { 200_000 } else { 300_000 };
    let content = |number: u64, turn: u64| after(&documents[number as usize % 3], 100 * number + turn, more(number));
    let prompt = |number: u64, turn: u32| [conversation(number), tokens(1..1 + 100 * turn)].concat();
    let put = |number: u64| Put { keep: Some(number % 3 * 1_000), turn: Some(2_000), points: vec![2_000], ..of(number) };
    std::thread::scope(|scope| {
        for engine in 0..6_u64 {
            let bench = &bench;
            scope.spawn(move || {
                for step in 0..60_u64 {
                    let (number, turn) = ((engine * 7 + step * 5) % 23, (step / 7 % 4) as u32);
                    let found = bench.find(&prompt(number, turn), 0);
                    if let Some(found) = &found {
                        bench.assert_content_or_gone(found.id, &content(number, (found.tokens - 2_000) / 100));
                    }
                    if found.is_none_or(|found| found.at < 2_000 + 100 * u64::from(turn)) {
                        let _ = bench.try_keep_content(&prompt(number, turn), &content(number, turn.into()), put(number));
                    }
                    bench.advance(100);
                    if step % 10 == engine {
                        bench.store.tick();
                    } else if step % 10 == 9 {
                        bench.store.forget(&format!("person {}", (number + 11) % 23));
                    }
                    assert!(bench.level(Level::Ram).bytes <= 4 * MIB);
                    // a pack that is written again is there twice for a moment
                    for (level, max) in [(Level::Disk, 6), (Level::S3, 8)] {
                        assert!(bench.level(level).bytes <= (max + 2) * MIB, "{level:?}");
                    }
                }
            });
        }
    });
    bench.quiet();
    bench.tick();
    assert!(bench.level(Level::Disk).bytes <= 6 * MIB && bench.level(Level::S3).bytes <= 8 * MIB);
    for number in 0..23 {
        bench.store.forget(&format!("person {number}"));
    }
    bench.quiet();
    for level in Level::ALL {
        assert_eq!((bench.level(level).entries, bench.level(level).bytes), (0, 0), "{level:?}");
    }
    assert!(bench.packs().is_empty());
}
