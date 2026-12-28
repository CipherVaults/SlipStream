use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

/// Default rolling window for byte-level transfer speed smoothing.
pub const DEFAULT_SPEED_WINDOW: Duration = Duration::from_secs(5);
const DEFAULT_MAX_SAMPLES: usize = 64;
const MIN_SAMPLE_INTERVAL: Duration = Duration::from_millis(50);
const EMA_TIME_CONSTANT_SECS: f64 = 1.5;

#[derive(Debug, Clone, Copy)]
struct ByteSample {
    total_bytes: u64,
    at: Instant,
}

/// Bounded rolling byte-delta ring buffer with time-aware EMA smoothing.
///
/// Tracks cumulative transferred bytes (fetched download bytes or uploaded bytes)
/// over a bounded rolling time window (default 5 seconds) so torrent telemetry
/// reflects smooth byte throughput instead of spiky verified-piece bursts.
#[derive(Debug, Clone)]
pub struct SpeedSmoother {
    window: Duration,
    max_samples: usize,
    samples: VecDeque<ByteSample>,
    ema_bps: f64,
    ema_initialized: bool,
    last_ema_at: Option<Instant>,
    last_speed_bps: u64,
}

impl Default for SpeedSmoother {
    fn default() -> Self {
        Self::new(DEFAULT_SPEED_WINDOW)
    }
}

impl SpeedSmoother {
    /// Creates a smoother with the given rolling window duration.
    pub fn new(window: Duration) -> Self {
        let window = if window.is_zero() {
            DEFAULT_SPEED_WINDOW
        } else {
            window
        };
        Self {
            window,
            max_samples: DEFAULT_MAX_SAMPLES,
            samples: VecDeque::with_capacity(DEFAULT_MAX_SAMPLES),
            ema_bps: 0.0,
            ema_initialized: false,
            last_ema_at: None,
            last_speed_bps: 0,
        }
    }

    /// Creates a smoother with an explicit rolling window and ring-buffer sample cap.
    pub fn with_capacity(window: Duration, max_samples: usize) -> Self {
        let max_samples = max_samples.max(2);
        let mut smoother = Self::new(window);
        smoother.max_samples = max_samples;
        smoother.samples = VecDeque::with_capacity(max_samples);
        smoother
    }

    /// Clears all buffered samples and resets smoothed throughput to 0 B/s.
    pub fn reset(&mut self) {
        self.samples.clear();
        self.ema_bps = 0.0;
        self.ema_initialized = false;
        self.last_ema_at = None;
        self.last_speed_bps = 0;
    }

    pub fn window(&self) -> Duration {
        self.window
    }

    pub fn sample_count(&self) -> usize {
        self.samples.len()
    }

    pub fn current_bps(&self) -> u64 {
        self.last_speed_bps
    }

    /// Records a cumulative byte counter at `Instant::now()` and returns the
    /// smoothed speed in bytes per second.
    pub fn record(&mut self, total_bytes: u64) -> u64 {
        self.record_at(total_bytes, Instant::now())
    }

    /// Records a cumulative byte counter at an explicit monotonic timestamp and
    /// returns the smoothed speed in bytes per second.
    pub fn record_at(&mut self, total_bytes: u64, at: Instant) -> u64 {
        if let Some(last) = self.samples.back().copied() {
            if at < last.at {
                // Non-monotonic timestamp: ignore without mutating state.
                return self.last_speed_bps;
            }
            if total_bytes < last.total_bytes {
                // Counter reset (e.g., torrent detached/reattached): restart cleanly.
                self.reset();
            } else {
                let dt = at.duration_since(last.at);
                if dt < MIN_SAMPLE_INTERVAL {
                    if total_bytes != last.total_bytes {
                        if let Some(back) = self.samples.back_mut() {
                            back.total_bytes = total_bytes;
                            back.at = at;
                        }
                    } else {
                        return self.last_speed_bps;
                    }
                } else {
                    self.push_bounded(ByteSample { total_bytes, at });
                }
            }
        }

        if self.samples.is_empty() {
            self.push_bounded(ByteSample { total_bytes, at });
            self.last_ema_at = Some(at);
            self.last_speed_bps = 0;
            return 0;
        }

        // Evict samples that have fallen completely behind the rolling window while
        // keeping one boundary anchor so the window spans up to `self.window`.
        while self.samples.len() > 2 {
            let next_oldest = self.samples[1].at;
            if at.duration_since(next_oldest) >= self.window {
                self.samples.pop_front();
            } else {
                break;
            }
        }

        if self.samples.len() < 2 {
            self.last_speed_bps = 0;
            return 0;
        }

        let oldest = self.samples.front().copied().unwrap();
        let newest = self.samples.back().copied().unwrap();
        let span = newest.at.duration_since(oldest.at);
        let span_secs = span.as_secs_f64();
        if span_secs <= 0.0 {
            return self.last_speed_bps;
        }

        let delta_bytes = newest.total_bytes.saturating_sub(oldest.total_bytes);
        let window_rate_bps = if delta_bytes == 0 {
            0.0
        } else {
            delta_bytes as f64 / span_secs
        };

        // If no bytes have moved over the entire rolling window, decay cleanly to 0.
        if delta_bytes == 0 && span >= self.window {
            self.ema_bps = 0.0;
            self.ema_initialized = true;
            self.last_ema_at = Some(at);
            self.last_speed_bps = 0;
            return 0;
        }

        if !self.ema_initialized {
            self.ema_bps = window_rate_bps;
            self.ema_initialized = true;
        } else {
            let ema_dt = self
                .last_ema_at
                .map_or(0.0, |prev| at.saturating_duration_since(prev).as_secs_f64());
            let alpha = (1.0 - (-ema_dt / EMA_TIME_CONSTANT_SECS).exp()).clamp(0.15, 0.85);
            self.ema_bps = alpha * window_rate_bps + (1.0 - alpha) * self.ema_bps;
            if window_rate_bps == 0.0 && self.ema_bps < 1.0 {
                self.ema_bps = 0.0;
            }
        }

        self.last_ema_at = Some(at);
        self.last_speed_bps = self.ema_bps.round().max(0.0) as u64;
        self.last_speed_bps
    }

    fn push_bounded(&mut self, sample: ByteSample) {
        if self.samples.len() >= self.max_samples {
            self.samples.pop_front();
        }
        self.samples.push_back(sample);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracks_steady_byte_throughput_accurately() {
        let mut smoother = SpeedSmoother::new(Duration::from_secs(5));
        let start = Instant::now();
        let rate_bps = 1_000_000u64; // 1 MB/s

        assert_eq!(smoother.record_at(0, start), 0);
        let mut reported = 0;
        for step in 1..=10 {
            let at = start + Duration::from_millis(step * 500);
            let bytes = (rate_bps * step) / 2;
            reported = smoother.record_at(bytes, at);
        }
        let diff = reported.abs_diff(rate_bps);
        assert!(
            diff <= 5_000,
            "expected steady speed near {rate_bps} B/s, got {reported} B/s"
        );
    }

    #[test]
    fn damps_spiky_piece_bursts_over_rolling_window() {
        let mut smoother = SpeedSmoother::new(Duration::from_secs(5));
        let start = Instant::now();
        // Baseline steady 500 KB/s for 4 seconds.
        for step in 0..=8 {
            let at = start + Duration::from_millis(step * 500);
            smoother.record_at(step * 250_000, at);
        }
        let steady = smoother.current_bps();
        // Sudden 4 MB burst in 200ms (20 MB/s instantaneous raw spike).
        let burst_at = start + Duration::from_millis(4_200);
        let after_burst = smoother.record_at(2_000_000 + 4_000_000, burst_at);
        // Must rise smoothly, staying far below the raw 20 MB/s instantaneous spike.
        assert!(after_burst > steady);
        assert!(
            after_burst < 2_500_000,
            "burst should be smoothed across 5s window, got {after_burst} B/s"
        );
    }

    #[test]
    fn decays_to_zero_when_stalled_and_resets_on_counter_drop() {
        let mut smoother = SpeedSmoother::new(Duration::from_secs(5));
        let start = Instant::now();
        smoother.record_at(0, start);
        let active = smoother.record_at(500_000, start + Duration::from_secs(1));
        assert!(active > 400_000);

        // No more bytes for > 5 seconds.
        let stalled = smoother.record_at(500_000, start + Duration::from_secs(7));
        assert_eq!(stalled, 0);

        // Restart traffic, then simulate counter reset (e.g., detach/reattach).
        let resumed = smoother.record_at(1_500_000, start + Duration::from_secs(8));
        assert!(resumed > 0);
        let after_reset = smoother.record_at(100, start + Duration::from_secs(9));
        assert_eq!(after_reset, 0);
        assert_eq!(smoother.sample_count(), 1);
    }

    #[test]
    fn enforces_ring_buffer_capacity_bound() {
        let mut smoother = SpeedSmoother::with_capacity(Duration::from_secs(60), 8);
        let start = Instant::now();
        for i in 0..100u64 {
            smoother.record_at(i * 10_000, start + Duration::from_millis(i * 100));
            assert!(smoother.sample_count() <= 8);
        }
    }
}
