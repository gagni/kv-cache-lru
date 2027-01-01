//! The daemon as it runs: its settings file, its socket, its metrics, its stop and its restart, and the C++ client.

use kv_cache_lru::client::Client;
use kv_cache_lru::wire::{Fields, Frame};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const BYTES: u64 = 9 << 20;

struct Daemon {
    process: Child,
    dir: TempDir,
    metrics: String,
}

impl Daemon {
    fn start(dir: TempDir) -> Daemon {
        // a port that was free a moment ago
        let metrics = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().to_string();
        let (settings, folder) = (dir.path().join("settings.toml"), dir.path().display());
        let text = format!(
            "dir = \"{folder}/data\"\nsocket = \"{folder}/run/kv.sock\"\nmetrics = \"{metrics}\"
             [ram]\nmax = \"64MiB\"\n[disk]\nmax = \"1GiB\"\nmin_free = \"0B\"\n"
        );
        fs::write(&settings, text).unwrap();
        let process = Command::new(env!("CARGO_BIN_EXE_kv-cache-lru")).arg("serve").arg(&settings).stderr(Stdio::null()).spawn();
        let daemon = Daemon { process: process.unwrap(), dir, metrics };
        let deadline = Instant::now() + Duration::from_secs(20);
        while Client::connect(&daemon.socket()).and_then(|client| client.call(&Fields::op("stats"), &[])).is_err() {
            assert!(Instant::now() < deadline, "the daemon does not answer");
            std::thread::sleep(Duration::from_millis(20));
        }
        daemon
    }

    fn socket(&self) -> PathBuf {
        self.dir.path().join("run/kv.sock")
    }

    fn client(&self) -> Client {
        Client::connect(&self.socket()).unwrap()
    }

    fn command(&self, words: &[&str]) -> String {
        let output = Command::new(env!("CARGO_BIN_EXE_kv-cache-lru")).args(words).arg(self.socket()).output().unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap()
    }

    /// Asks it to stop, as Docker does, and gives its folder back.
    fn stop(mut self) -> TempDir {
        assert!(Command::new("kill").arg(self.process.id().to_string()).status().unwrap().success());
        assert!(self.process.wait().unwrap().success());
        std::mem::replace(&mut self.dir, tempfile::tempdir().unwrap())
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

fn prompt(first: u32) -> Vec<u8> {
    (first..first + 3_000).flat_map(u32::to_le_bytes).collect()
}

fn keep(client: &Client, tokens: &[u8], fill: u8) -> Frame {
    let reserved = client.call(&Fields::op("reserve").with("tokens", tokens.len() / 4).with("bytes", BYTES), &[]).unwrap();
    reserved.file.unwrap().write_all_at(&vec![fill; BYTES as usize], 0).unwrap();
    let commit = Fields::op("commit")
        .with("ticket", reserved.fields.text("ticket"))
        .with("space", "test")
        .with("owner", "someone")
        .with("read_seconds", 30.0);
    client.call(&commit, tokens).unwrap()
}

fn find(client: &Client, tokens: &[u8]) -> Fields {
    let ask = Fields::op("find").with("space", "test").with("tokens_per_second", 100.0);
    client.call(&ask, tokens).unwrap().fields
}

fn assert_filled(client: &Client, found: &Fields, fill: u8) {
    let opened = client.call(&Fields::op("open").with("id", found.text("id")).with("wait_ms", 20_000), &[]).unwrap();
    assert_eq!(opened.fields.text("state"), "ready");
    let mut content = vec![0; BYTES as usize];
    opened.file.unwrap().read_exact_at(&mut content, 0).unwrap();
    assert!(content.iter().all(|byte| *byte == fill));
}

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
    keep(&client, &prompt(0), 7);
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
    let stats: serde_json::Value = serde_json::from_str(&daemon.command(&["stats"])).unwrap();
    assert_eq!((&stats["entries"], &stats["levels"][1]["bytes"]), (&0.into(), &0.into()));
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

#[test]
fn the_cpp_client_keeps_and_finds_and_follows_a_restart() {
    let daemon = Daemon::start(tempfile::tempdir().unwrap());
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("clients/cpp/check.cpp");
    let program = daemon.dir.path().join("check");
    let flags = ["-std=c++17", "-O1", "-Wall", "-Wextra", "-Werror", "-pthread", "-o"];
    assert!(Command::new("c++").args(flags).arg(&program).arg(&source).status().unwrap().success());
    let started = Command::new(&program).arg(daemon.socket()).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn();
    let mut check = started.unwrap();
    let mut said = String::new();
    BufReader::new(check.stdout.as_mut().unwrap()).read_line(&mut said).unwrap();
    assert_eq!(said, "kept\n");
    let _daemon = Daemon::start(daemon.stop());
    check.stdin.as_mut().unwrap().write_all(b"\n").unwrap();
    assert!(check.wait().unwrap().success());
}
