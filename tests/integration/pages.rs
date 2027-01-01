//! Pages of engines that cut every context in equal parts: found one by one, kept by runs.

use crate::common::{Bench, MIB, SPACE, content, conversation, noise, tokens};
use kv_cache_lru::digest::{self, Digest};
use kv_cache_lru::policy::Level;
use kv_cache_lru::store::{AskPages, FoundPages, Page, Put, PutPages, Refusal};
use std::ops::Range;
use std::os::unix::fs::FileExt;

const MINUTE: u64 = 60_000;
/// Of a page, in tokens and in bytes: a run of four takes 1 MiB.
const TOKENS: u64 = 64;
const PAGE: u64 = MIB / 4;

/// The digests of some pages of a conversation, as its engine would give them.
fn pages(conversation: u64, range: Range<u64>) -> Vec<Digest> {
    range.map(|page| digest::of(format!("{conversation} {page}").as_bytes())).collect()
}

fn written(digest: &Digest) -> Vec<u8> {
    noise(u64::from_le_bytes(digest[..8].try_into().unwrap()), PAGE as usize)
}

trait Engine {
    fn try_keep_pages(&self, conversation: u64, range: Range<u64>, put: PutPages) -> Result<u64, Refusal>;
    fn keep_pages(&self, conversation: u64, range: Range<u64>);
    fn find_pages(&self, conversation: u64, range: Range<u64>, tokens_per_second: f64) -> FoundPages;
    fn there(&self, conversation: u64, range: Range<u64>) -> Vec<bool>;
    fn assert_read(&self, conversation: u64, range: Range<u64>);
}

impl Engine for Bench {
    /// Keeps a run of pages that follows those before it in its conversation.
    fn try_keep_pages(&self, conversation: u64, range: Range<u64>, put: PutPages) -> Result<u64, Refusal> {
        let digests = pages(conversation, range.clone());
        let content: Vec<u8> = digests.iter().flat_map(written).collect();
        let before = pages(conversation, 0..range.start);
        let (id, file) = self.store.reserve_pages(SPACE, &before, content.len() as u64)?;
        file.write_all_at(&content, 0).unwrap();
        self.store.commit_pages(id, PutPages {
            space: SPACE.into(),
            before,
            pages: digests.iter().map(|digest| (*digest, PAGE)).collect(),
            tokens: range.end * TOKENS,
            read_seconds: 1.0,
            ..put
        })
    }

    fn keep_pages(&self, conversation: u64, range: Range<u64>) {
        self.try_keep_pages(conversation, range, PutPages::default()).unwrap();
    }

    /// As an engine does before it reads the prompt from the page `range.start` on.
    fn find_pages(&self, conversation: u64, range: Range<u64>, tokens_per_second: f64) -> FoundPages {
        self.store.find_pages(&AskPages {
            space: SPACE.into(),
            before: pages(conversation, 0..range.start),
            pages: pages(conversation, range),
            tokens_per_page: TOKENS,
            tokens_per_second,
            used: true,
            bring: true,
            ..AskPages::default()
        })
    }

    /// Looks without using anything.
    fn there(&self, conversation: u64, range: Range<u64>) -> Vec<bool> {
        let ask = AskPages { space: SPACE.into(), pages: pages(conversation, range), ..AskPages::default() };
        self.store.find_pages(&ask).pages.iter().map(Option::is_some).collect()
    }

    fn assert_read(&self, conversation: u64, range: Range<u64>) {
        let found = self.find_pages(conversation, range.clone(), 200.0);
        assert_eq!(found.worth as u64, range.end - range.start);
        for (digest, page) in pages(conversation, range).iter().zip(&found.pages) {
            let Page { id, at, bytes } = page.unwrap();
            let content = self.read(id).expect("it is gone");
            assert!(content[at as usize..(at + bytes) as usize] == written(digest), "another page");
        }
    }
}

#[test]
fn pages_are_found_up_to_the_first_one_that_is_missing() {
    let bench = Bench::new("");
    bench.keep_pages(0, 0..4);
    bench.keep_pages(0, 4..6);
    bench.assert_read(0, 0..6);
    bench.assert_read(0, 3..5);
    let found = bench.find_pages(0, 2..9, 200.0);
    assert_eq!((found.worth, found.wait), (4, 0.0));
    assert!(found.pages[..4].iter().all(Option::is_some) && found.pages[4..].iter().all(Option::is_none));
    // after a hole, a page is there and of no use
    bench.keep_pages(0, 8..9);
    let found = bench.find_pages(0, 2..9, 200.0);
    assert_eq!((found.worth, found.pages[6].map(|page| (page.at, page.bytes))), (4, Some((0, PAGE))));
    assert_eq!(bench.find_pages(1, 0..4, 200.0), FoundPages { pages: vec![None; 4], ..FoundPages::default() });
    assert!(bench.find(&conversation(0), 0).is_none(), "pages are not a state to start from");
}

#[test]
fn the_end_of_a_context_leaves_before_its_start() {
    let bench = Bench::new("[ram]\nmax = \"4MiB\"");
    for run in 0..4 {
        bench.keep_pages(0, run * 4..run * 4 + 4);
    }
    bench.keep_pages(1, 0..4);
    assert_eq!(bench.there(0, 0..16), [[true; 12].as_slice(), &[false; 4]].concat());
    // used once more, it stays when the next ones come: the one that was used once goes
    bench.advance(MINUTE);
    assert_eq!(bench.find_pages(0, 0..16, 200.0).worth, 12);
    bench.keep_pages(2, 0..4);
    assert_eq!((bench.there(0, 0..12), bench.there(1, 0..4)), (vec![true; 12], vec![false; 4]));
    // a run does not take the place of the one before it
    assert_eq!(bench.try_keep_pages(2, 4..8, PutPages::default()).unwrap_err(), Refusal::NoRoom);
    assert_eq!((bench.there(0, 0..12), bench.there(2, 0..4)), (vec![true; 12], vec![true; 4]));
    // later, those uses count for less than a new one
    bench.advance(20 * MINUTE);
    bench.keep_pages(3, 0..4);
    bench.keep_pages(3, 4..8);
    assert_eq!(bench.there(0, 0..12), [[true; 8].as_slice(), &[false; 4]].concat());
    assert_eq!((bench.there(2, 0..4), bench.there(3, 0..8)), (vec![false; 4], vec![true; 8]));
}

#[test]
fn a_start_that_many_contexts_use_stays_when_their_ends_go() {
    let bench = Bench::new("[ram]\nmax = \"3MiB\"");
    bench.keep_pages(0, 0..4);
    for number in 1..9 {
        bench.advance(MINUTE);
        // what each of them has in common with the first one comes before its own pages
        let (id, file) = bench.store.reserve_pages(SPACE, &pages(0, 0..4), MIB).unwrap();
        file.write_all_at(&content(&conversation(number)), 0).unwrap();
        let own = pages(number, 4..8).into_iter().map(|digest| (digest, PAGE)).collect();
        let put = PutPages { space: SPACE.into(), before: pages(0, 0..4), pages: own, tokens: 512, ..PutPages::default() };
        bench.store.commit_pages(id, put).unwrap();
    }
    assert_eq!(bench.there(0, 0..4), [true; 4]);
    assert_eq!([6, 7, 8].map(|number| bench.there(number, 4..5)[0]), [false, true, true]);
}

#[test]
fn what_is_loaded_ends_where_reading_is_faster() {
    let bench = Bench::new("[ram]\nmax = \"2MiB\"\n[disk]\nmin_free = \"0B\"\nmin_tokens = 0");
    for run in 0..3 {
        bench.keep_pages(0, run * 4..run * 4 + 4);
    }
    bench.quiet();
    let look = |tokens_per_second| {
        let (pages, tokens_per_page) = (pages(0, 0..12), TOKENS);
        bench.store.find_pages(&AskPages { space: SPACE.into(), pages, tokens_per_page, tokens_per_second, ..AskPages::default() })
    };
    // the second run left RAM for the third one: 2 ms to come back, for the 512 tokens from there on
    assert_eq!((look(1e5).worth, look(1e6).worth), (12, 4));
    assert!(look(1e5).wait > 0.0 && look(1e6).wait == 0.0);
    assert_eq!(look(0.0).worth, 12, "an engine that does not say how fast it reads takes all");
    bench.assert_read(0, 0..12);
}

#[test]
fn short_runs_go_where_their_whole_context_goes() {
    let bench = Bench::new("[disk]\nmin_free = \"0B\"\nmin_tokens = 512");
    let on_disk = || {
        bench.tick();
        bench.level(Level::Disk).entries
    };
    bench.keep_pages(0, 0..4);
    bench.keep_pages(1, 0..4);
    bench.advance(20_000);
    assert_eq!(on_disk(), 0, "256 tokens");
    bench.keep_pages(0, 4..8);
    assert_eq!(on_disk(), 1, "the start is now that of 512 tokens");
    bench.advance(10_000);
    assert_eq!(on_disk(), 2);
}

#[test]
fn pages_outlive_the_daemon_with_what_their_context_holds() {
    let bench = Bench::new("[disk]\nmin_free = \"0B\"\nmin_tokens = 0\n[s3]\nurl = \"s3:///b\"\nmin_tokens = 512");
    bench.keep_pages(0, 0..4);
    bench.advance(20_000);
    bench.tick();
    // a use tells that the context is longer, after the run was written
    bench.keep_pages(0, 4..8);
    assert_eq!(bench.find_pages(0, 0..8, 200.0).worth, 8);
    let bench = bench.restart(|| {});
    assert_eq!(bench.level(Level::Ram).entries, 0);
    bench.assert_read(0, 0..8);
    bench.advance(8 * 24 * 60 * MINUTE);
    bench.tick();
    bench.tick();
    assert_eq!(bench.level(Level::S3).entries, 2, "both can go there");
    bench.assert_read(0, 0..8);
}

#[test]
fn pages_are_guaranteed_and_forgotten_as_contexts_are() {
    let bench = Bench::new("[ram]\nmax = \"4MiB\"\nmin_tokens = 2000");
    let theirs = PutPages { owner: "one".into(), keep: Some(MINUTE), ..PutPages::default() };
    assert!(bench.try_keep_pages(0, 0..4, theirs).unwrap() > 0, "a page is not refused for what it holds alone");
    for number in 1..9 {
        bench.advance(1_000);
        bench.keep_pages(number, 0..4);
    }
    assert_eq!(bench.there(0, 0..4), [true; 4]);
    assert_eq!(bench.store.forget("one"), 1);
    assert_eq!(bench.there(0, 0..4), [false; 4]);
}

#[test]
fn a_run_that_is_not_what_was_reserved_is_refused() {
    let bench = Bench::new("[ram]\nmax = \"2MiB\"");
    for sizes in [vec![PAGE; 3], vec![PAGE; 5], vec![PAGE, 0, 3 * PAGE], Vec::new()] {
        let (id, _) = bench.store.reserve_pages(SPACE, &[], MIB).unwrap();
        let put = PutPages { space: SPACE.into(), pages: pages(0, 0..9).into_iter().zip(sizes).collect(), ..PutPages::default() };
        assert_eq!(bench.store.commit_pages(id, put).unwrap_err(), Refusal::Invalid);
    }
    assert_eq!(bench.level(Level::Ram).bytes, 0, "the room is given back");
    // states and pages live side by side
    bench.keep(&tokens(0..1_000), Put::default());
    bench.keep_pages(0, 0..4);
    bench.assert_found(&tokens(0..1_000), &content(&tokens(0..1_000)));
    bench.assert_read(0, 0..4);
}
