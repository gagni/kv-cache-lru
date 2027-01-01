//! The daemon and its command line.

use kv_cache_lru::client::Client;
use kv_cache_lru::config::Config;
use kv_cache_lru::store::Store;
use kv_cache_lru::tiers::ram;
use kv_cache_lru::wire::Fields;
use kv_cache_lru::{log, metrics, server};
use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
use serde_json::json;
use signal_hook::consts::{SIGINT, SIGTERM};
use signal_hook::iterator::Signals;
use std::net::TcpListener;
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

const USAGE: &str = "usage: kv-cache-lru serve [SETTINGS]       the daemon (default: /etc/kv-cache-lru.toml)
       kv-cache-lru stats [SOCKET]         the levels, as JSON (default: /run/kv-cache-lru/kv.sock)
       kv-cache-lru forget USER [SOCKET]   deletes every context of a user";

/// Time left to write what is only in RAM: Docker kills a container 10 seconds after it asked it to stop.
const FAREWELL: Duration = Duration::from_secs(8);

type Failure = Box<dyn std::error::Error>;

fn main() -> ExitCode {
    let words: Vec<String> = std::env::args().skip(1).collect();
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    let socket = |at: usize| Path::new(words.get(at).copied().unwrap_or("/run/kv-cache-lru/kv.sock"));
    let done = match words[..] {
        ["serve"] => serve(Path::new("/etc/kv-cache-lru.toml")),
        ["serve", settings] => serve(Path::new(settings)),
        ["stats"] | ["stats", _] => call(socket(1), &Fields::op("stats")),
        ["forget", user] | ["forget", user, _] => call(socket(2), &Fields::op("forget").with("owner", user)),
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            log::error("stopped", json!({ "error": error.to_string() }));
            ExitCode::FAILURE
        }
    }
}

fn serve(settings: &Path) -> Result<(), Failure> {
    let mut signals = Signals::new([SIGTERM, SIGINT])?;
    // each content in RAM is an open file
    let files = getrlimit(Resource::Nofile);
    setrlimit(Resource::Nofile, Rlimit { current: files.maximum, maximum: files.maximum })?;
    ram::stay_out_of_the_heap();
    let config = Config::read(settings)?;
    let listener = server::listen(&config.socket)?;
    let page = (!config.metrics.is_empty()).then(|| TcpListener::bind(&config.metrics)).transpose()?;
    let store = Store::start(config, std::env::var("KV_CACHE_LRU_KEY").ok().as_deref())?;
    if let Some(page) = page {
        let of_metrics = store.clone();
        let text = Arc::new(move || of_metrics.metrics.page(&of_metrics.stats()));
        thread::Builder::new().name("metrics".into()).spawn(move || metrics::serve(page, text))?;
    }
    let of_engines = store.clone();
    thread::Builder::new().name("engines".into()).spawn(move || server::serve(&listener, &of_engines))?;
    log::info("ready", json!({ "stats": store.stats() }));
    signals.forever().next();
    log::info("stopping", json!({ "stats": store.stats() }));
    store.close(FAREWELL);
    Ok(())
}

fn call(socket: &Path, request: &Fields) -> Result<(), Failure> {
    let answer = Client::connect(socket)?.call(request, &[])?;
    match answer.fields.text("forgotten") {
        "" => println!("{}", String::from_utf8_lossy(&answer.body)),
        forgotten => println!("{forgotten} contexts deleted"),
    }
    Ok(())
}
