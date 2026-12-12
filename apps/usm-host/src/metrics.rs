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

/// One raw buffer as seen by the pad probe.
///
/// The probe captures the wall-clock arrival separately from the buffer's own
/// timestamps. With `pipewiresrc do-timestamp=true` the PTS is replaced with
/// that same arrival time, which hides whether PipeWire produced the frame
/// regularly; with `do-timestamp=false` the PTS is PipeWire's native timestamp
/// and the two can be compared.
#[derive(Clone, Debug, Default)]
pub struct BufferInfo {
    pub pts: Option<u64>,
    pub dts: Option<u64>,
    pub duration: Option<u64>,
    pub flags: u32,
    pub offset: Option<u64>,
    pub offset_end: Option<u64>,
    pub size: usize,
    pub n_memory: usize,
    /// The allocator `mem_type` of every memory in the buffer, e.g. `dmabuf`
    /// or `fd`. This is not the caps feature (`memory:DMABuf`): caps are
    /// negotiated before any buffer arrives, so only the allocator name tells
    /// what the source actually delivered.
    pub memory_types: Vec<&'static str>,
}

/// Detailed timing for the raw capture pad.
///
/// `Stage` already records arrival intervals and PTS gaps, but it cannot say
/// whether the timestamp clock and the wall clock advance together. If the
/// source timestamps every 16.7 ms while the buffers arrive in bursts, the
/// drift between the two grows and then snaps back: the source is fine and
/// the dequeue is bursty. If both are irregular, PipeWire itself is producing
/// irregular frames.
pub struct Timing {
    inner: Mutex<TimingInner>,
}

#[derive(Default)]
struct TimingInner {
    start: Option<Instant>,
    trace_remaining: u64,

    count: u64,

    first_arrival: Option<Instant>,
    first_pts: Option<u64>,

    last_arrival: Option<Instant>,
    last_pts: Option<u64>,
    last_offset: Option<u64>,

    arrival_sum_us: u64,
    arrival_min_us: u64,
    arrival_max_us: u64,
    arrival_samples: u64,
    tight_arrivals: u64,

    pts_sum_us: u64,
    pts_min_us: u64,
    pts_max_us: u64,
    pts_samples: u64,
    pts_equal: u64,
    backwards: u64,
    no_pts: u64,

    drift_min_us: i64,
    drift_max_us: i64,
    drift_samples: u64,

    dur_sum_us: u64,
    dur_min_us: u64,
    dur_max_us: u64,
    dur_samples: u64,
    dur_none: u64,
    dur_zero: u64,

    flags_nonzero: u64,
    offset_changes: u64,

    /// Buffers whose offset differs from the previous one: new capture content.
    new_frames: u64,
    /// Buffers repeating the previous offset: keepalive/copy, not new content.
    repeated: u64,
    /// Buffers with no offset, where new and repeated cannot be told apart.
    no_offset: u64,

    /// Arrival gaps between genuinely new frames.
    unique_sum_us: u64,
    unique_min_us: u64,
    unique_max_us: u64,
    unique_samples: u64,

    /// Time from the last new frame to each repeated buffer.
    repeat_sum_us: u64,
    repeat_min_us: u64,
    repeat_max_us: u64,
    repeat_samples: u64,

    last_new: Option<Instant>,

    dmabuf: u64,
    /// Allocator `mem_type` names seen this interval, with a frame count each.
    memory_types: Vec<(&'static str, u64)>,
    multi_memory: u64,
}

/// A per-interval view of the raw capture timing.
#[derive(Clone, Debug, Default)]
pub struct TimingSnapshot {
    pub count: u64,

    pub arrival_samples: u64,
    pub arrival_avg_ms: f64,
    pub arrival_min_ms: f64,
    pub arrival_max_ms: f64,
    pub tight_arrivals: u64,

    pub pts_samples: u64,
    pub pts_avg_ms: f64,
    pub pts_min_ms: f64,
    pub pts_max_ms: f64,
    pub pts_equal: u64,
    pub backwards: u64,
    pub no_pts: u64,

    pub drift_samples: u64,
    pub drift_min_ms: f64,
    pub drift_max_ms: f64,

    pub dur_samples: u64,
    pub dur_avg_ms: f64,
    pub dur_min_ms: f64,
    pub dur_max_ms: f64,
    pub dur_none: u64,
    pub dur_zero: u64,

    pub flags_nonzero: u64,
    pub offset_changes: u64,
    /// Buffers carrying a new offset this interval.
    pub new_frames: u64,
    /// Buffers repeating the previous offset this interval.
    pub repeated: u64,
    /// Buffers without an offset, so uniqueness could not be measured.
    pub no_offset: u64,
    pub unique_samples: u64,
    pub unique_avg_ms: f64,
    pub unique_min_ms: f64,
    pub unique_max_ms: f64,
    pub repeat_samples: u64,
    pub repeat_avg_ms: f64,
    pub repeat_min_ms: f64,
    pub repeat_max_ms: f64,
    pub dmabuf: u64,
    /// Allocator `mem_type` names seen this interval, with a frame count each.
    pub memory_types: Vec<(&'static str, u64)>,
    pub multi_memory: u64,
}

impl Timing {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(TimingInner::default()),
        }
    }

    /// Print the next `n` buffers with their full timing metadata.
    pub fn set_trace(&self, n: u64) {
        self.inner.lock().unwrap().trace_remaining = n;
    }

    pub fn record(&self, info: BufferInfo) {
        let now = Instant::now();
        let mut inner = self.inner.lock().unwrap();

        if inner.start.is_none() {
            inner.start = Some(now);
        }
        inner.count += 1;
        if info.memory_types.contains(&"dmabuf") {
            inner.dmabuf += 1;
        }
        for name in &info.memory_types {
            match inner.memory_types.iter_mut().find(|(seen, _)| seen == name) {
                Some((_, count)) => *count += 1,
                None => inner.memory_types.push((*name, 1)),
            }
        }
        if info.n_memory > 1 {
            inner.multi_memory += 1;
        }
        if info.flags != 0 {
            inner.flags_nonzero += 1;
        }

        let arrival_gap_us = inner
            .last_arrival
            .map(|previous| now.duration_since(previous).as_micros() as u64);
        if let Some(us) = arrival_gap_us {
            inner.arrival_sum_us += us;
            inner.arrival_samples += 1;
            if inner.arrival_min_us == 0 || us < inner.arrival_min_us {
                inner.arrival_min_us = us;
            }
            if us > inner.arrival_max_us {
                inner.arrival_max_us = us;
            }
            if us < 5_000 {
                inner.tight_arrivals += 1;
            }
        }
        inner.last_arrival = Some(now);

        let mut pts_gap_us = None;
        let mut drift_us = None;
        match info.pts {
            None => inner.no_pts += 1,
            Some(pts) => {
                if inner.first_pts.is_none() {
                    inner.first_pts = Some(pts);
                    inner.first_arrival = Some(now);
                }
                if let Some(previous) = inner.last_pts {
                    if pts < previous {
                        inner.backwards += 1;
                    } else if pts == previous {
                        inner.pts_equal += 1;
                    } else {
                        let us = (pts - previous) / 1_000;
                        pts_gap_us = Some(us);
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

                if let (Some(first_pts), Some(first_arrival)) =
                    (inner.first_pts, inner.first_arrival)
                {
                    // PTS is nanoseconds, the wall delta is microseconds.
                    let pts_delta_us = ((pts as i128 - first_pts as i128) / 1_000) as i64;
                    let wall_delta_us = now.duration_since(first_arrival).as_micros() as i64;
                    let drift = pts_delta_us - wall_delta_us;
                    drift_us = Some(drift);
                    if inner.drift_samples == 0 {
                        inner.drift_min_us = drift;
                        inner.drift_max_us = drift;
                    } else {
                        if drift < inner.drift_min_us {
                            inner.drift_min_us = drift;
                        }
                        if drift > inner.drift_max_us {
                            inner.drift_max_us = drift;
                        }
                    }
                    inner.drift_samples += 1;
                }
            }
        }

        match info.duration {
            None => inner.dur_none += 1,
            Some(0) => inner.dur_zero += 1,
            Some(duration) => {
                let us = duration / 1_000;
                inner.dur_sum_us += us;
                inner.dur_samples += 1;
                if inner.dur_min_us == 0 || us < inner.dur_min_us {
                    inner.dur_min_us = us;
                }
                if us > inner.dur_max_us {
                    inner.dur_max_us = us;
                }
            }
        }

        // A new PipeWire buffer carries the producer's monotonically
        // increasing spa_meta_header.seq as its offset; keepalive and copies
        // repeat the last buffer, including its offset. That makes the offset
        // the reliable way to separate new screen content from repeats.
        let mut since_new_us = None;
        let frame = match info.offset {
            None => {
                inner.no_offset += 1;
                "unknown"
            }
            Some(offset) if inner.last_offset == Some(offset) => {
                inner.repeated += 1;
                if let Some(last_new) = inner.last_new {
                    let us = now.duration_since(last_new).as_micros() as u64;
                    since_new_us = Some(us);
                    inner.repeat_sum_us += us;
                    inner.repeat_samples += 1;
                    if inner.repeat_min_us == 0 || us < inner.repeat_min_us {
                        inner.repeat_min_us = us;
                    }
                    if us > inner.repeat_max_us {
                        inner.repeat_max_us = us;
                    }
                }
                "repeat"
            }
            Some(offset) => {
                inner.new_frames += 1;
                if let Some(last_new) = inner.last_new {
                    let us = now.duration_since(last_new).as_micros() as u64;
                    inner.unique_sum_us += us;
                    inner.unique_samples += 1;
                    if inner.unique_min_us == 0 || us < inner.unique_min_us {
                        inner.unique_min_us = us;
                    }
                    if us > inner.unique_max_us {
                        inner.unique_max_us = us;
                    }
                }
                if let Some(previous) = inner.last_offset {
                    if offset != previous.wrapping_add(1) {
                        inner.offset_changes += 1;
                    }
                }
                inner.last_new = Some(now);
                inner.last_offset = Some(offset);
                "new"
            }
        };

        let trace_line = if inner.trace_remaining > 0 {
            inner.trace_remaining -= 1;
            let elapsed = inner
                .start
                .map(|start| now.duration_since(start).as_secs_f64())
                .unwrap_or(0.0);
            let fmt_ms = |value: Option<u64>| match value {
                Some(value) => format!("+{:.3}ms", value as f64 / 1000.0),
                None => "-".to_string(),
            };
            let fmt_pts = |value: Option<u64>| match value {
                Some(value) => format!("{:.3}ms", value as f64 / 1_000_000.0),
                None => "none".to_string(),
            };
            let fmt_count = |value: Option<u64>| match value {
                Some(value) => value.to_string(),
                None => "-".to_string(),
            };
            Some(format!(
                "usm-host: raw-buf #{:06} t={:.6}s arr_dt={} pts_dt={} drift={} \
                 pts={} dts={} dur={} flags=0x{:x} off={} off_end={} mem={} \
                 mem-types=[{}] frame={} since-new={} size={}",
                inner.count,
                elapsed,
                fmt_ms(arrival_gap_us),
                fmt_ms(pts_gap_us),
                match drift_us {
                    Some(us) => format!("{:+.3}ms", us as f64 / 1000.0),
                    None => "-".to_string(),
                },
                fmt_pts(info.pts),
                fmt_pts(info.dts),
                fmt_pts(info.duration),
                info.flags,
                fmt_count(info.offset),
                fmt_count(info.offset_end),
                info.n_memory,
                info.memory_types.join(","),
                frame,
                fmt_ms(since_new_us),
                info.size,
            ))
        } else {
            None
        };

        drop(inner);
        if let Some(line) = trace_line {
            eprintln!("{line}");
        }
    }

    pub fn take(&self) -> TimingSnapshot {
        let mut inner = self.inner.lock().unwrap();
        let snapshot = TimingSnapshot {
            count: inner.count,
            arrival_samples: inner.arrival_samples,
            arrival_avg_ms: avg_ms(inner.arrival_sum_us, inner.arrival_samples),
            arrival_min_ms: inner.arrival_min_us as f64 / 1000.0,
            arrival_max_ms: inner.arrival_max_us as f64 / 1000.0,
            tight_arrivals: inner.tight_arrivals,
            pts_samples: inner.pts_samples,
            pts_avg_ms: avg_ms(inner.pts_sum_us, inner.pts_samples),
            pts_min_ms: inner.pts_min_us as f64 / 1000.0,
            pts_max_ms: inner.pts_max_us as f64 / 1000.0,
            pts_equal: inner.pts_equal,
            backwards: inner.backwards,
            no_pts: inner.no_pts,
            drift_samples: inner.drift_samples,
            drift_min_ms: inner.drift_min_us as f64 / 1000.0,
            drift_max_ms: inner.drift_max_us as f64 / 1000.0,
            dur_samples: inner.dur_samples,
            dur_avg_ms: avg_ms(inner.dur_sum_us, inner.dur_samples),
            dur_min_ms: inner.dur_min_us as f64 / 1000.0,
            dur_max_ms: inner.dur_max_us as f64 / 1000.0,
            dur_none: inner.dur_none,
            dur_zero: inner.dur_zero,
            flags_nonzero: inner.flags_nonzero,
            offset_changes: inner.offset_changes,
            new_frames: inner.new_frames,
            repeated: inner.repeated,
            no_offset: inner.no_offset,
            unique_samples: inner.unique_samples,
            unique_avg_ms: avg_ms(inner.unique_sum_us, inner.unique_samples),
            unique_min_ms: inner.unique_min_us as f64 / 1000.0,
            unique_max_ms: inner.unique_max_us as f64 / 1000.0,
            repeat_samples: inner.repeat_samples,
            repeat_avg_ms: avg_ms(inner.repeat_sum_us, inner.repeat_samples),
            repeat_min_ms: inner.repeat_min_us as f64 / 1000.0,
            repeat_max_ms: inner.repeat_max_us as f64 / 1000.0,
            dmabuf: inner.dmabuf,
            memory_types: inner.memory_types.clone(),
            multi_memory: inner.multi_memory,
        };

        // Keep the first/last sample anchors so drift and inter-arrival times
        // stay continuous across a report boundary.
        inner.count = 0;
        inner.arrival_sum_us = 0;
        inner.arrival_min_us = 0;
        inner.arrival_max_us = 0;
        inner.arrival_samples = 0;
        inner.tight_arrivals = 0;
        inner.pts_sum_us = 0;
        inner.pts_min_us = 0;
        inner.pts_max_us = 0;
        inner.pts_samples = 0;
        inner.pts_equal = 0;
        inner.backwards = 0;
        inner.no_pts = 0;
        inner.drift_min_us = 0;
        inner.drift_max_us = 0;
        inner.drift_samples = 0;
        inner.dur_sum_us = 0;
        inner.dur_min_us = 0;
        inner.dur_max_us = 0;
        inner.dur_samples = 0;
        inner.dur_none = 0;
        inner.dur_zero = 0;
        inner.flags_nonzero = 0;
        inner.offset_changes = 0;
        inner.new_frames = 0;
        inner.repeated = 0;
        inner.no_offset = 0;
        inner.unique_sum_us = 0;
        inner.unique_min_us = 0;
        inner.unique_max_us = 0;
        inner.unique_samples = 0;
        inner.repeat_sum_us = 0;
        inner.repeat_min_us = 0;
        inner.repeat_max_us = 0;
        inner.repeat_samples = 0;
        inner.dmabuf = 0;
        inner.memory_types.clear();
        inner.multi_memory = 0;
        snapshot
    }
}

/// Format one raw capture timing interval.
pub fn timing_text(snapshot: &TimingSnapshot) -> String {
    let drift = if snapshot.drift_samples == 0 {
        "n/a".to_string()
    } else {
        format!(
            "{:+.1}..{:+.1} ms span {:.1}",
            snapshot.drift_min_ms,
            snapshot.drift_max_ms,
            snapshot.drift_max_ms - snapshot.drift_min_ms
        )
    };
    let arrival = if snapshot.arrival_samples == 0 {
        "n/a".to_string()
    } else {
        format!(
            "{:.1}/{:.1}/{:.1} ms, <5ms {}",
            snapshot.arrival_avg_ms,
            snapshot.arrival_min_ms,
            snapshot.arrival_max_ms,
            snapshot.tight_arrivals
        )
    };
    let pts = if snapshot.pts_samples == 0 {
        "n/a".to_string()
    } else {
        format!(
            "{:.1}/{:.1}/{:.1} ms",
            snapshot.pts_avg_ms, snapshot.pts_min_ms, snapshot.pts_max_ms
        )
    };
    let duration = if snapshot.dur_samples == 0 {
        "n/a".to_string()
    } else {
        format!(
            "{:.1}/{:.1}/{:.1} ms",
            snapshot.dur_avg_ms, snapshot.dur_min_ms, snapshot.dur_max_ms
        )
    };
    let memory = if snapshot.memory_types.is_empty() {
        "n/a".to_string()
    } else {
        snapshot
            .memory_types
            .iter()
            .map(|(name, count)| format!("{name}={count}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let unique = if snapshot.unique_samples == 0 {
        "n/a".to_string()
    } else {
        format!(
            "{:.1}/{:.1}/{:.1} ms ({:.1} fps)",
            snapshot.unique_avg_ms,
            snapshot.unique_min_ms,
            snapshot.unique_max_ms,
            if snapshot.unique_avg_ms > 0.0 {
                1000.0 / snapshot.unique_avg_ms
            } else {
                0.0
            }
        )
    };
    let repeat = if snapshot.repeat_samples == 0 {
        "n/a".to_string()
    } else {
        format!(
            "{:.1}/{:.1}/{:.1} ms",
            snapshot.repeat_avg_ms, snapshot.repeat_min_ms, snapshot.repeat_max_ms
        )
    };
    format!(
        "n={} arr {} | pts {} (eq {}, back {}, none {}) | drift {} | dur {} \
         (none {}, zero {}) | flags {}, off-jumps {}, dmabuf {}/{}, memory {}, \
         multi-mem {} | new {}/{} (repeat {}, unknown {}), unique-gap {}, \
         repeat-at {}",
        snapshot.count,
        arrival,
        pts,
        snapshot.pts_equal,
        snapshot.backwards,
        snapshot.no_pts,
        drift,
        duration,
        snapshot.dur_none,
        snapshot.dur_zero,
        snapshot.flags_nonzero,
        snapshot.offset_changes,
        snapshot.dmabuf,
        snapshot.count,
        memory,
        snapshot.multi_memory,
        snapshot.new_frames,
        snapshot.count,
        snapshot.repeated,
        snapshot.no_offset,
        unique,
        repeat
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

    fn buffer(pts: Option<u64>, duration: Option<u64>) -> BufferInfo {
        BufferInfo {
            pts,
            dts: pts,
            duration,
            flags: 0,
            offset: None,
            offset_end: None,
            size: 10,
            n_memory: 1,
            memory_types: vec!["dmabuf"],
        }
    }

    #[test]
    fn timing_records_timestamp_gaps_durations_and_memory() {
        let timing = Timing::new();
        timing.record(buffer(Some(1_000_000_000), Some(16_666_667)));
        timing.record(buffer(Some(1_016_666_667), Some(16_666_667)));
        timing.record(buffer(Some(1_033_333_334), Some(16_666_667)));

        let snapshot = timing.take();
        assert_eq!(snapshot.count, 3);
        assert_eq!(snapshot.arrival_samples, 2);
        assert_eq!(snapshot.pts_samples, 2);
        assert!((snapshot.pts_avg_ms - 16.666).abs() < 0.01);
        assert_eq!(snapshot.dur_samples, 3);
        assert!((snapshot.dur_avg_ms - 16.666).abs() < 0.01);
        assert_eq!(snapshot.dmabuf, 3);
        assert_eq!(snapshot.memory_types, vec![("dmabuf", 3)]);
        assert_eq!(snapshot.no_pts, 0);

        let second = timing.take();
        assert_eq!(second.count, 0);
        assert_eq!(second.drift_samples, 0);
        assert!(second.memory_types.is_empty());
    }

    #[test]
    fn system_memory_is_not_reported_as_dmabuf() {
        let timing = Timing::new();
        let mut info = buffer(Some(1_000_000_000), Some(16_666_667));
        // A `dmabuf` filter can still be matched by a stream that delivers
        // MemFd/SHM buffers; the allocator name is what the probe saw.
        info.memory_types = vec!["fd"];
        timing.record(info);

        let snapshot = timing.take();
        assert_eq!(snapshot.dmabuf, 0);
        assert_eq!(snapshot.memory_types, vec![("fd", 1)]);
        assert!(timing_text(&snapshot).contains("dmabuf 0/1"));
        assert!(timing_text(&snapshot).contains("memory fd=1"));
    }

    #[test]
    fn repeated_offsets_are_not_new_frames() {
        let timing = Timing::new();
        for offset in [Some(0), Some(0), Some(1), Some(1), Some(1), Some(2)] {
            let mut info = buffer(Some(1_000_000_000), Some(8_333_333));
            info.offset = offset;
            timing.record(info);
        }

        let snapshot = timing.take();
        assert_eq!(snapshot.count, 6);
        assert_eq!(snapshot.new_frames, 3);
        assert_eq!(snapshot.repeated, 3);
        assert_eq!(snapshot.no_offset, 0);
        assert_eq!(snapshot.unique_samples, 2);
        assert_eq!(snapshot.repeat_samples, 3);
        let text = timing_text(&snapshot);
        assert!(text.contains("new 3/6 (repeat 3"), "{text}");
        assert!(text.contains("unique-gap"), "{text}");
    }

    #[test]
    fn advancing_offsets_are_new_even_with_zero_flags() {
        let timing = Timing::new();
        // Buffer flags are not a reliable repeat signal: some sources deliver
        // fresh buffers with flags=0, while a keepalive copy also clears them.
        for offset in [Some(0), Some(1), Some(2)] {
            let mut info = buffer(Some(1_000_000_000), Some(16_666_667));
            info.offset = offset;
            info.flags = 0;
            timing.record(info);
        }

        let snapshot = timing.take();
        assert_eq!(snapshot.new_frames, 3);
        assert_eq!(snapshot.repeated, 0);
    }

    #[test]
    fn timing_counts_missing_and_repeated_timestamps() {
        let timing = Timing::new();
        timing.record(buffer(None, None));
        timing.record(buffer(None, Some(0)));
        timing.record(buffer(Some(5_000_000_000), Some(16_666_667)));
        // A keepalive resend can repeat the previous timestamp.
        timing.record(buffer(Some(5_000_000_000), Some(16_666_667)));

        let snapshot = timing.take();
        assert_eq!(snapshot.no_pts, 2);
        assert_eq!(snapshot.pts_equal, 1);
        assert_eq!(snapshot.pts_samples, 0);
        assert_eq!(snapshot.dur_none, 1);
        assert_eq!(snapshot.dur_zero, 1);
    }
}
