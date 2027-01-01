//! How fast a level gives its content back: measured at the start, then corrected by every load.

/// Loads from this size on tell the bandwidth, the smaller ones the latency.
const LARGE: u64 = 4 << 20;
/// Weight of a new measure against what is known.
const WEIGHT: f64 = 0.3;

#[derive(Clone, Copy, Debug)]
pub struct Speed {
    pub latency: f64,
    pub bytes_per_second: f64,
}

impl Speed {
    /// From one small load and one large one, in seconds.
    pub fn measured(small_seconds: f64, large_bytes: u64, large_seconds: f64) -> Speed {
        let transfer = (large_seconds - small_seconds).max(large_seconds * 0.1).max(1e-6);
        Speed { latency: small_seconds, bytes_per_second: large_bytes as f64 / transfer }
    }

    pub fn seconds(&self, bytes: u64) -> f64 {
        self.latency + bytes as f64 / self.bytes_per_second
    }

    pub fn learn(&mut self, bytes: u64, seconds: f64) {
        if bytes < LARGE {
            self.latency += WEIGHT * (seconds - self.latency);
            return;
        }
        let transfer = (seconds - self.latency).max(seconds * 0.1).max(1e-6);
        self.bytes_per_second += WEIGHT * (bytes as f64 / transfer - self.bytes_per_second);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_load_is_a_latency_and_a_transfer() {
        let speed = Speed::measured(0.05, 100_000_000, 0.55);
        assert!((speed.bytes_per_second - 200e6).abs() < 1.0);
        assert!((speed.seconds(200_000_000) - 1.05).abs() < 1e-9);
    }

    #[test]
    fn loads_move_it_towards_what_they_show() {
        let mut speed = Speed { latency: 0.05, bytes_per_second: 1e9 };
        for _ in 0..30 {
            speed.learn(100_000_000, 1.05);
        }
        assert!((speed.bytes_per_second - 100e6).abs() < 1e6);
        for _ in 0..30 {
            speed.learn(1_000, 0.2);
        }
        assert!((speed.latency - 0.2).abs() < 1e-3);
    }
}
