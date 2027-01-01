//! The daemon as it runs: its settings file, its socket, its metrics, its stop and its restart, and its clients.

#[path = "common/daemon.rs"]
mod common;

use common::{BYTES, Daemon, LEVELS, assert_filled, find, keep, prompt};
use kv_cache_lru::wire::Fields;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn page(address: &str, path: &str) -> String {
    let mut server = TcpStream::connect(address).unwrap();
    write!(server, "GET {path} HTTP/1.1\r\nHost: {address}\r\n\r\n").unwrap();
    let mut page = String::new();
    server.read_to_string(&mut page).unwrap();
    page
}

#[test]
fn a_context_outlives_the_daemon_and_goes_when_its_user_asks() {
    let daemon = Daemon::start(tempfile::tempdir().unwrap());
    let client = daemon.client();
    keep(&client, &prompt(0), &[7; BYTES as usize]);
    assert_eq!(find(&client, &prompt(0)).text("level"), "ram");
    let dir = daemon.stop();

    let daemon = Daemon::start(dir);
    let client = daemon.client();
    let found = find(&client, &prompt(0));
    assert_eq!((found.text("level"), found.text("at")), ("disk", "3000"));
    assert_filled(&client, &found, 7);
    assert_eq!(find(&client, &prompt(1)).text("id"), "");

    let metrics = page(&daemon.metrics, "/metrics");
    for line in ["kv_cache_lru_hits_total{level=\"disk\"} 1", "kv_cache_lru_misses_total 1", "kv_cache_lru_entries{level=\"ram\"} 1"] {
        assert!(metrics.lines().any(|other| other == line), "{line} is not in\n{metrics}");
    }
    assert!(metrics.contains("process_resident_memory_bytes") && metrics.contains("kv_cache_lru_request_seconds_bucket"));
    assert!(page(&daemon.metrics, "/health").ends_with("ok"));
    assert!(page(&daemon.metrics, "/other").starts_with("HTTP/1.1 404"));

    assert_eq!(daemon.command(&["forget", "someone"]), "1 contexts deleted\n");
    assert_eq!(find(&client, &prompt(0)).text("id"), "");
    let stats = daemon.stats();
    assert_eq!((&stats["entries"], &stats["levels"][1]["bytes"]), (&0.into(), &0.into()));
}

#[test]
fn a_stop_waits_for_the_copies_only_as_long_as_it_may() {
    let daemon = Daemon::with(tempfile::tempdir().unwrap(), &format!("farewell = \"0s\"\n{LEVELS}"), &[]);
    keep(&daemon.client(), &prompt(0), &[7; BYTES as usize]);
    let daemon = Daemon::start(daemon.stop());
    assert_eq!(find(&daemon.client(), &prompt(0)).text("id"), "");
}

#[test]
fn an_engine_that_goes_gives_its_reservations_back() {
    let daemon = Daemon::start(tempfile::tempdir().unwrap());
    let reserve = Fields::op("reserve").with("tokens", 3_000).with("bytes", 60 << 20);
    let gone = daemon.client();
    gone.call(&reserve, &[]).unwrap();
    let client = daemon.client();
    assert_eq!(client.call(&reserve, &[]).unwrap_err().to_string(), "no room");
    drop(gone);
    let deadline = Instant::now() + Duration::from_secs(20);
    while client.call(&reserve, &[]).is_err() {
        assert!(Instant::now() < deadline, "the room is not given back");
    }
    for wrong in [Fields::op("unknown"), Fields::op("commit").with("ticket", "00000000000000ff"), Fields::op("open")] {
        assert_eq!(client.call(&wrong, &[]).unwrap_err().to_string(), "invalid request");
    }
}

/// Numbers without any order, of which zstd saves a part when `mask` leaves some bits out.
fn numbers(seed: u64, bytes: usize, mask: u64) -> Vec<u8> {
    let mut state = seed * 2 + 1;
    let words = (0..bytes / 8).flat_map(|_| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state & mask).to_le_bytes()
    });
    words.collect()
}

#[test]
fn the_memory_of_the_daemon_is_what_ram_is_allowed() {
    let settings = "compression = \"zstd\"\ncompress_from = \"0B\"\n[ram]\nmax = \"64MiB\"\n";
    let daemon = Daemon::with(tempfile::tempdir().unwrap(), settings, &[]);
    let client = daemon.client();
    let before = daemon.memory();
    // of every size, each one with a part that others have too: packs that come and go whole, in part, and compressed
    let documents: Vec<_> = (0..3).map(|number| numbers(100 + number, 500_000, u64::MAX)).collect();
    for number in 0..70_u64 {
        let mask = if number % 3 == 0 { u64::MAX } else { u64::MAX >> (number % 23) };
        let own = numbers(1_000 + number, 600_000 + number as usize * 37 % 97 * 30_000, mask);
        keep(&client, &prompt(10_000 * number as u32), &[&documents[number as usize % 3][..], &own].concat());
    }
    // a pack that is written again is there twice for a moment
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let stats = daemon.stats();
        let (taken, bytes) = (daemon.memory() - before, stats["levels"][0]["bytes"].as_u64().unwrap());
        if bytes > 50 << 20 && taken < bytes * 11 / 10 {
            return;
        }
        assert!(Instant::now() < deadline, "{taken} bytes for {bytes}");
        std::thread::sleep(Duration::from_millis(300));
    }
}

#[test]
fn a_folder_has_one_daemon() {
    let daemon = Daemon::start(tempfile::tempdir().unwrap());
    let settings = fs::read_to_string(daemon.dir.path().join("settings.toml")).unwrap();
    let other = daemon.dir.path().join("other.toml");
    fs::write(&other, settings.replace("run/kv.sock", "run/other.sock").replace(&daemon.metrics, "127.0.0.1:0")).unwrap();
    let second = Command::new(env!("CARGO_BIN_EXE_kv-cache-lru")).arg("serve").arg(&other).output().unwrap();
    assert!(!second.status.success());
    assert!(String::from_utf8_lossy(&second.stderr).contains("another daemon"));
}

/// Runs the program that checks a client, and restarts the daemon in the middle.
fn check_client(daemon: Daemon, program: &mut Command) {
    let started = program.arg(daemon.socket()).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn();
    let mut check = started.unwrap();
    let mut said = String::new();
    BufReader::new(check.stdout.as_mut().unwrap()).read_line(&mut said).unwrap();
    assert_eq!(said, "kept\n");
    let _daemon = Daemon::start(daemon.stop());
    check.stdin.as_mut().unwrap().write_all(b"\n").unwrap();
    assert!(check.wait().unwrap().success());
}

#[test]
fn the_cpp_client_keeps_and_finds_and_follows_a_restart() {
    let daemon = Daemon::start(tempfile::tempdir().unwrap());
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("clients/cpp/check.cpp");
    let program = daemon.dir.path().join("check");
    let flags = ["-std=c++17", "-O1", "-Wall", "-Wextra", "-Werror", "-pthread", "-o"];
    assert!(Command::new("c++").args(flags).arg(&program).arg(&source).status().unwrap().success());
    check_client(daemon, &mut Command::new(&program));
}

#[test]
fn the_python_client_keeps_and_finds_pages_and_follows_a_restart() {
    let program = Path::new(env!("CARGO_MANIFEST_DIR")).join("clients/python/check.py");
    check_client(Daemon::start(tempfile::tempdir().unwrap()), Command::new("python3").arg("-B").arg(program));
}
