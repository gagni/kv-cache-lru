//! What the daemon shows on `/metrics`, and the small HTTP server behind it.

use crate::log;
use crate::policy::Level;
use crate::store::Stats;
use prometheus::{
    Counter, Encoder, HistogramOpts, HistogramVec, IntCounter, IntCounterVec, IntGaugeVec, Opts, Registry, TextEncoder,
};
use serde_json::json;
use std::io::{self, BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::time::Duration;

const SECONDS: &[f64] = &[0.0001, 0.0003, 0.001, 0.003, 0.01, 0.03, 0.1, 0.3, 1.0, 3.0, 10.0, 30.0];

pub struct Metrics {
    registry: Registry,
    pub requests: HistogramVec,
    pub moves: HistogramVec,
    pub failures: IntCounterVec,
    pub hits: IntCounterVec,
    pub hit_tokens: IntCounterVec,
    pub misses: IntCounter,
    pub saved_seconds: Counter,
    pub departures: IntCounterVec,
    pub refusals: IntCounterVec,
    bytes: IntGaugeVec,
    content_bytes: IntGaugeVec,
    entries: IntGaugeVec,
    limits: IntGaugeVec,
    guaranteed: IntGaugeVec,
}

impl Metrics {
    pub fn new() -> Metrics {
        let registry = Registry::new();
        let options = |name: &str, help: &str| Opts::new(name, help).namespace("kv_cache_lru");
        macro_rules! register {
            ($metric:expr) => {{
                let metric = $metric.expect("a valid metric");
                registry.register(Box::new(metric.clone())).expect("a metric of its own");
                metric
            }};
        }
        let times = |name, help, labels: &[&str]| {
            HistogramVec::new(HistogramOpts::from(options(name, help)).buckets(SECONDS.to_vec()), labels)
        };
        let gauge = |name, help| IntGaugeVec::new(options(name, help), &["level"]);
        let counter = |name, help, labels: &[&str]| IntCounterVec::new(options(name, help), labels);
        let metrics = Metrics {
            requests: register!(times("request_seconds", "Requests of the engines", &["op"])),
            moves: register!(times("move_seconds", "Contents written to a level or loaded from it", &["level", "way"])),
            failures: register!(counter("failures_total", "Contents that could not be written or loaded", &["level", "way"])),
            hits: register!(counter("hits_total", "Prompts whose start was found", &["level"])),
            hit_tokens: register!(counter("hit_tokens_total", "Tokens that were not read again", &["level"])),
            misses: register!(IntCounter::with_opts(options("misses_total", "Prompts of which nothing useful was found"))),
            saved_seconds: register!(Counter::with_opts(options("saved_seconds_total", "Reading avoided, loads deducted"))),
            departures: register!(counter("departures_total", "Copies that left a level", &["level", "why"])),
            refusals: register!(counter("refusals_total", "Contexts or guarantees that were refused", &["what"])),
            bytes: register!(gauge("bytes", "Bytes at each level")),
            content_bytes: register!(gauge("content_bytes", "Bytes of the entries at each level, if none shared anything")),
            entries: register!(gauge("entries", "Entries at each level")),
            limits: register!(gauge("max_bytes", "Limit of each level")),
            guaranteed: register!(gauge("guaranteed_bytes", "Guaranteed bytes, by the lowest level they can be sent to")),
            registry: registry.clone(),
        };
        let _ = registry.register(Box::new(prometheus::process_collector::ProcessCollector::for_self()));
        metrics
    }

    /// The page, with the levels as `stats` tells them.
    pub fn page(&self, stats: &Stats) -> String {
        for (level, state) in Level::ALL.iter().zip(&stats.levels) {
            let set = |gauge: &IntGaugeVec, value: u64| gauge.with_label_values(&[level.name()]).set(value as i64);
            set(&self.bytes, state.bytes);
            set(&self.content_bytes, state.content_bytes);
            set(&self.entries, state.entries);
            set(&self.limits, state.max);
            set(&self.guaranteed, state.guaranteed);
        }
        let mut page = Vec::new();
        let _ = TextEncoder::new().encode(&self.registry.gather(), &mut page);
        String::from_utf8_lossy(&page).into_owned()
    }
}

impl Default for Metrics {
    fn default() -> Self {
        Metrics::new()
    }
}

/// Serves `page` on `/metrics` and `ok` on `/health`, one request a connection.
pub fn serve(listener: TcpListener, page: Arc<dyn Fn() -> String + Send + Sync>) {
    for client in listener.incoming() {
        if let Err(error) = client.and_then(|client| answer(client, &page)) {
            log::warn("a request for the metrics failed", json!({ "error": error.to_string() }));
        }
    }
}

fn answer(client: TcpStream, page: &Arc<dyn Fn() -> String + Send + Sync>) -> io::Result<()> {
    client.set_read_timeout(Some(Duration::from_secs(5)))?;
    client.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut lines = BufReader::new(&client).lines();
    let request = lines.next().transpose()?.unwrap_or_default();
    while lines.next().transpose()?.is_some_and(|line| !line.is_empty()) {}
    let (status, body) = match request.split_whitespace().nth(1) {
        Some("/metrics") => ("200 OK", page()),
        Some("/health") => ("200 OK", "ok".to_string()),
        _ => ("404 Not Found", String::new()),
    };
    write!(
        &client,
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; version=0.0.4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}
