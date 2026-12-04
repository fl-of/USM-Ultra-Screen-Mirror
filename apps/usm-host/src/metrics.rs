//! Per-stage timing for the sender pipeline.
//!
//! The original sender reported three frame counters and one average pipeline
//! delay.  That cannot distinguish a stalled capture source from a slow
//! encoder or a bursty stream, and it hides exactly the behaviour this project
//! needs to see: the interval between captured frames, the gaps between their
//! timestamps, and where frames are lost.
//!
//! Everything here is designed for the hot path: a pad probe records one
//! `Instant` and a handful of counters per buffer under a small mutex.  At
//! 60 fps that is negligible compared with encoding a 1366x768 frame.

use std::sync::Mutex;
use std::time::{Duration, Instant};

/// An inter-frame gap longer than this is a source hiccup even at 60 fps.
pub const LARGE_GAP: Duration = Duration::from_millis(50);

/// A cumulative counter plus per-interval timing for one pipeline pad.
pub struct Stage {
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    interval: u64,
    interval_bytes: u64,

    last_arrival: Option<Instant>,
    arrival_sum_us: u64,
    arrival_min_us: u64,
    arrival_max_us: u64,
    arrival_samples: u64,

    last_pts: Option<u64>,
    pts_sum_us: u64,
    pts_min_us: u64,
    pts_max_us: u64,
    pts_samples: u64,
    backwards: u64,
    large_gaps: u64,
}

/// A per-interval view of one stage.
#[derive(Clone, Copy, Debug, Default)]
pub struct Snapshot {
    pub interval: u64,
    pub interval_bytes: u64,
    pub arrival_samples: u64,
    pub arrival_avg_ms: f64,
    pub arrival_min_ms: f64,
    pub arrival_max_ms: f64,
    pub pts_samples: u64,
    pub pts_avg_ms: f64,
    pub pts_min_ms: f64,
    pub pts_max_ms: f64,
    pub backwards: u64,
    pub large_gaps: u64,
}

impl Stage {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
        }
    }

    /// Record one buffer.  `pts` is in nanoseconds on any monotonic clock.
    pub fn record(&self, pts: Option<u64>, bytes: usize) {
        let now = Instant::now();

        let mut inner = self.inner.lock().unwrap();
        inner.interval += 1;
        inner.interval_bytes += bytes as u64;

        if let Some(previous) = inner.last_arrival {
            let us = now.duration_since(previous).as_micros() as u64;
            inner.arrival_sum_us += us;
            inner.arrival_samples += 1;
            if inner.arrival_min_us == 0 || us < inner.arrival_min_us {
                inner.arrival_min_us = us;
            }
            if us > inner.arrival_max_us {
                inner.arrival_max_us = us;
            }
            if us > LARGE_GAP.as_micros() as u64 {
                inner.large_gaps += 1;
            }
        }
        inner.last_arrival = Some(now);

        if let Some(pts) = pts {
            if let Some(previous) = inner.last_pts {
                if pts < previous {
                    inner.backwards += 1;
                } else {
                    let us = (pts - previous) / 1_000;
                    inner.pts_sum_us += us;
                    inner.pts_samples += 1;
                    if inner.pts_min_us == 0 || us < inner.pts_min_us {
                        inner.pts_min_us = us;
                    }
                    if us > inner.pts_max_us {
                        inner.pts_max_us = us;
                    }
                }
            }
            inner.last_pts = Some(pts);
        }
    }

    /// Return the counters for the current interval and reset the interval
    /// timing.  The last arrival/timestamp is kept so the next interval's
    /// first gap is measured across the report boundary.
    pub fn take(&self) -> Snapshot {
        let mut inner = self.inner.lock().unwrap();
        let snapshot = Snapshot {
            interval: inner.interval,
            interval_bytes: inner.interval_bytes,
            arrival_samples: inner.arrival_samples,
            arrival_avg_ms: avg_ms(inner.arrival_sum_us, inner.arrival_samples),
            arrival_min_ms: inner.arrival_min_us as f64 / 1000.0,
            arrival_max_ms: inner.arrival_max_us as f64 / 1000.0,
            pts_samples: inner.pts_samples,
            pts_avg_ms: avg_ms(inner.pts_sum_us, inner.pts_samples),
            pts_min_ms: inner.pts_min_us as f64 / 1000.0,
            pts_max_ms: inner.pts_max_us as f64 / 1000.0,
            backwards: inner.backwards,
            large_gaps: inner.large_gaps,
        };
        inner.interval = 0;
        inner.interval_bytes = 0;
        inner.arrival_sum_us = 0;
        inner.arrival_min_us = 0;
        inner.arrival_max_us = 0;
        inner.arrival_samples = 0;
        inner.pts_sum_us = 0;
        inner.pts_min_us = 0;
        inner.pts_max_us = 0;
        inner.pts_samples = 0;
        inner.backwards = 0;
        inner.large_gaps = 0;
        snapshot
    }
}

fn avg_ms(sum_us: u64, samples: u64) -> f64 {
    if samples == 0 {
        0.0
    } else {
        sum_us as f64 / samples as f64 / 1000.0
    }
}

/// A min/avg/max accumulator for one latency measurement.
pub struct Latency {
    inner: Mutex<LatencyInner>,
}

#[derive(Default)]
struct LatencyInner {
    sum_us: u64,
    min_us: u64,
    max_us: u64,
    samples: u64,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct LatencySnapshot {
    pub avg_ms: f64,
    pub min_ms: f64,
    pub max_ms: f64,
    pub samples: u64,
}

impl Latency {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(LatencyInner::default()),
        }
    }

    pub fn record(&self, value: Duration) {
        let us = value.as_micros() as u64;
        let mut inner = self.inner.lock().unwrap();
        inner.sum_us += us;
        inner.samples += 1;
        if inner.min_us == 0 || us < inner.min_us {
            inner.min_us = us;
        }
        if us > inner.max_us {
            inner.max_us = us;
        }
    }

    pub fn take(&self) -> LatencySnapshot {
        let mut inner = self.inner.lock().unwrap();
        let snapshot = LatencySnapshot {
            avg_ms: avg_ms(inner.sum_us, inner.samples),
            min_ms: inner.min_us as f64 / 1000.0,
            max_ms: inner.max_us as f64 / 1000.0,
            samples: inner.samples,
        };
        inner.sum_us = 0;
        inner.min_us = 0;
        inner.max_us = 0;
        inner.samples = 0;
        snapshot
    }
}

/// Format `avg/min/max` so a wall of numbers stays readable.
pub fn interval_text(snapshot: &Snapshot) -> String {
    if snapshot.arrival_samples == 0 {
        return "n/a".to_string();
    }
    format!(
        "{:.1}/{:.1}/{:.1} ms",
        snapshot.arrival_avg_ms, snapshot.arrival_min_ms, snapshot.arrival_max_ms
    )
}

/// Format the timestamp gaps seen on a stage.
pub fn gap_text(snapshot: &Snapshot) -> String {
    if snapshot.pts_samples == 0 {
        return "n/a".to_string();
    }
    format!(
        "{:.1}/{:.1}/{:.1} ms",
        snapshot.pts_avg_ms, snapshot.pts_min_ms, snapshot.pts_max_ms
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intervals_and_pts_gaps_are_measured_and_reset() {
        let stage = Stage::new();
        stage.record(Some(1_000_000_000), 10);
        stage.record(Some(1_016_000_000), 20);
        stage.record(Some(1_032_000_000), 30);

        let snapshot = stage.take();
        assert_eq!(snapshot.interval, 3);
        assert_eq!(snapshot.interval_bytes, 60);
        assert_eq!(snapshot.pts_samples, 2);
        assert!((snapshot.pts_avg_ms - 16.0).abs() < 0.01);
        assert_eq!(snapshot.pts_min_ms, 16.0);
        assert_eq!(snapshot.pts_max_ms, 16.0);

        let second = stage.take();
        assert_eq!(second.interval, 0);
    }

    #[test]
    fn backwards_timestamps_are_counted_not_measured() {
        let stage = Stage::new();
        stage.record(Some(2_000_000_000), 1);
        stage.record(Some(1_000_000_000), 1);
        let snapshot = stage.take();
        assert_eq!(snapshot.backwards, 1);
        assert_eq!(snapshot.pts_samples, 0);
    }

    #[test]
    fn latency_reports_min_avg_max() {
        let latency = Latency::new();
        latency.record(Duration::from_millis(10));
        latency.record(Duration::from_millis(30));
        let snapshot = latency.take();
        assert_eq!(snapshot.samples, 2);
        assert_eq!(snapshot.min_ms, 10.0);
        assert_eq!(snapshot.max_ms, 30.0);
        assert_eq!(snapshot.avg_ms, 20.0);
        assert_eq!(latency.take().samples, 0);
    }
}
