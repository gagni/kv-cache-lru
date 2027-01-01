//! The state of the levels, for people and for the metrics.

use super::Store;
use crate::policy::{LEVELS, Level};
use serde::Serialize;

#[derive(Clone, Debug, Serialize)]
pub struct LevelStats {
    pub level: &'static str,
    pub max: u64,
    pub bytes: u64,
    pub entries: u64,
    /// What the entries would take, each one on its own: blocks are shared between them, and may be compressed.
    pub content_bytes: u64,
    /// Bytes guaranteed that can be sent to this level at the lowest.
    pub guaranteed: u64,
    /// What a load is expected to cost: nothing for the RAM.
    pub latency_seconds: f64,
    pub bytes_per_second: Option<f64>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Stats {
    pub entries: usize,
    pub levels: [LevelStats; LEVELS],
}

impl Store {
    pub fn stats(&self) -> Stats {
        let now = (self.clock)();
        let state = self.lock();
        let levels = Level::ALL.map(|level| {
            let at = level as usize;
            let speed = state.speeds[at];
            let here: Vec<u64> =
                state.index.iter().filter(|(_, entry)| entry.copies.has(level)).map(|(_, entry)| entry.bytes).collect();
            LevelStats {
                level: level.name(),
                max: self.policies[at].max,
                bytes: state.used(level),
                entries: here.len() as u64,
                content_bytes: here.iter().sum(),
                guaranteed: (state.index.iter())
                    .filter(|(_, entry)| entry.kept_until > now && entry.home == level)
                    .map(|(_, entry)| entry.bytes)
                    .sum(),
                latency_seconds: speed.latency,
                bytes_per_second: Some(speed.bytes_per_second).filter(|speed| speed.is_finite()),
            }
        });
        Stats { entries: state.index.iter().count(), levels }
    }
}
