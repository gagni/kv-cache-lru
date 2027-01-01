//! A daemon in a folder of its own, and what an engine asks it.

// each test only needs a part of it
#![allow(dead_code)]

use kv_cache_lru::client::Client;
use kv_cache_lru::wire::{Fields, Frame};
use std::fs;
use std::net::TcpListener;
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

pub const BYTES: u64 = 9 << 20;

/// What a daemon takes from its environment: nothing of it comes from the one of the tests.
const VARIABLES: [&str; 3] = ["KV_CACHE_LRU_KEY", "KV_CACHE_LRU_S3_URL", "KV_CACHE_LRU_S3_BUCKET"];

pub struct Daemon {
    process: Child,
    pub dir: TempDir,
    pub metrics: String,
}

pub const LEVELS: &str = "[ram]\nmax = \"64MiB\"\n[disk]\nmax = \"1GiB\"\nmin_free = \"0B\"\n";

impl Daemon {
    pub fn start(dir: TempDir) -> Daemon {
        Daemon::with(dir, LEVELS, &[])
    }

    pub fn with(dir: TempDir, more: &str, variables: &[(&str, &str)]) -> Daemon {
        // a port that was free a moment ago
        let metrics = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().to_string();
        let (settings, folder) = (dir.path().join("settings.toml"), dir.path().display());
        let text = format!("dir = \"{folder}/data\"\nsocket = \"{folder}/run/kv.sock\"\nmetrics = \"{metrics}\"\n{more}");
        fs::write(&settings, text).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_kv-cache-lru"));
        for name in VARIABLES {
            command.env_remove(name);
        }
        command.arg("serve").arg(&settings).envs(variables.iter().copied()).stderr(Stdio::null());
        let daemon = Daemon { process: command.spawn().unwrap(), dir, metrics };
        let deadline = Instant::now() + Duration::from_secs(20);
        while Client::connect(&daemon.socket()).and_then(|client| client.call(&Fields::op("stats"), &[])).is_err() {
            assert!(Instant::now() < deadline, "the daemon does not answer");
            std::thread::sleep(Duration::from_millis(20));
        }
        daemon
    }

    pub fn socket(&self) -> PathBuf {
        self.dir.path().join("run/kv.sock")
    }

    pub fn client(&self) -> Client {
        Client::connect(&self.socket()).unwrap()
    }

    pub fn command(&self, words: &[&str]) -> String {
        let output = Command::new(env!("CARGO_BIN_EXE_kv-cache-lru")).args(words).arg(self.socket()).output().unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap()
    }

    pub fn stats(&self) -> serde_json::Value {
        serde_json::from_str(&self.command(&["stats"])).unwrap()
    }

    /// Bytes that the process has in memory.
    pub fn memory(&self) -> u64 {
        let status = fs::read_to_string(format!("/proc/{}/status", self.process.id())).unwrap();
        let line = status.lines().find(|line| line.starts_with("VmRSS")).unwrap();
        line.split_whitespace().nth(1).unwrap().parse::<u64>().unwrap() << 10
    }

    /// Asks it to stop, as Docker does, and gives its folder back.
    pub fn stop(mut self) -> TempDir {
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

pub fn prompt(first: u32) -> Vec<u8> {
    (first..first + 3_000).flat_map(u32::to_le_bytes).collect()
}

pub fn keep(client: &Client, tokens: &[u8], content: &[u8]) -> Frame {
    keep_in(client, "test", tokens, content)
}

pub fn keep_in(client: &Client, space: &str, tokens: &[u8], content: &[u8]) -> Frame {
    let reserve = Fields::op("reserve").with("tokens", tokens.len() / 4).with("bytes", content.len());
    let reserved = client.call(&reserve, &[]).unwrap();
    reserved.file.unwrap().write_all_at(content, 0).unwrap();
    let commit = Fields::op("commit")
        .with("ticket", reserved.fields.text("ticket"))
        .with("space", space)
        .with("owner", "someone")
        .with("read_seconds", 30.0);
    client.call(&commit, tokens).unwrap()
}

pub fn find(client: &Client, tokens: &[u8]) -> Fields {
    find_in(client, "test", tokens)
}

pub fn find_in(client: &Client, space: &str, tokens: &[u8]) -> Fields {
    let ask = Fields::op("find").with("space", space).with("tokens_per_second", 100.0);
    client.call(&ask, tokens).unwrap().fields
}

pub fn assert_filled(client: &Client, found: &Fields, fill: u8) {
    let opened = client.call(&Fields::op("open").with("id", found.text("id")).with("wait_ms", 20_000), &[]).unwrap();
    assert_eq!(opened.fields.text("state"), "ready");
    let mut content = vec![0; BYTES as usize];
    opened.file.unwrap().read_exact_at(&mut content, 0).unwrap();
    assert!(content.iter().all(|byte| *byte == fill));
}
