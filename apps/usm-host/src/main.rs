mod metrics;
mod portal;

use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use clap::Parser;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use socket2::{Domain, Protocol, Socket, Type};
use usm_protocol::{Header, Kind, Packetizer, CONTROL_PORT, VIDEO_PORT};

use metrics::{gap_text, interval_text, timing_text, BufferInfo, Latency, Stage, Timing};
use portal::PortalStream;

#[derive(Parser, Debug)]
#[command(name = "usm-host", about = "USM sender: capture, encode, transmit")]
struct Args {
    /// Receiver IP address. Omit to wait for the client's HELLO packet.
    #[arg(long)]
    peer: Option<IpAddr>,

    /// UDP port for discovery and control messages.
    #[arg(long, default_value_t = CONTROL_PORT)]
    control_port: u16,

    /// UDP port the video stream is sent to.
    #[arg(long, default_value_t = VIDEO_PORT)]
    video_port: u16,

    /// Encoder bitrate in kbit/s.
    #[arg(long, default_value_t = 8000)]
    bitrate: u32,

    /// Keyframe interval in frames.
    #[arg(long, default_value_t = 60)]
    gop: u32,

    /// UDP payload bytes per datagram.
    #[arg(long, default_value_t = 1200)]
    payload: usize,

    /// Force an output width (vapostproc scales).
    #[arg(long)]
    width: Option<u32>,

    /// Force an output height (vapostproc scales).
    #[arg(long)]
    height: Option<u32>,

    /// Keep the mouse cursor in the captured stream.
    #[arg(long)]
    cursor: bool,

    /// Accept shared-memory frames instead of DMA-BUF.
    #[arg(long)]
    no_dmabuf: bool,

    /// Seconds between statistics lines.
    #[arg(long, default_value_t = 2)]
    stats_interval: u64,

    /// Advertise this framerate to the encoder (0 keeps the source's 0/1).
    /// VA-API rate control uses it to size each frame's bit budget.
    #[arg(long, default_value_t = 0)]
    encoder_framerate: u32,

    /// Maximum buffers in the capture queue. Bounded; oldest frames are
    /// dropped when the encoder falls behind.
    #[arg(long, default_value_t = 2)]
    queue_buffers: u32,

    /// PipeWire keepalive interval in ms (0 disables). A non-zero value makes
    /// an idle desktop repeat the last captured buffer (same memory and
    /// offset, fresh PTS) instead of leaving a gap. Keep it above the normal
    /// capture interval, or every ordinary gap becomes a duplicate.
    #[arg(long, default_value_t = 0)]
    keepalive_ms: u32,

    /// Development aid: encode a test pattern instead of the desktop.
    #[arg(long)]
    test_source: bool,

    /// Send a pre-encoded H.264 elementary stream from a file instead of
    /// capturing and encoding. Lets the transport and the receiver be tested
    /// on a machine without a portal or a hardware encoder.
    #[arg(long, value_name = "FILE")]
    source_file: Option<PathBuf>,

    /// Development aid: only measure the capture rate, no encoding.
    #[arg(long)]
    capture_only: bool,

    /// Capture-only: keep PipeWire's own buffer timestamps. By default
    /// `pipewiresrc` replaces them with the wall-clock arrival time, which
    /// makes native timestamps invisible.
    #[arg(long)]
    native_timestamps: bool,

    /// Capture-only: print this many raw buffers with PTS, duration, flags and
    /// wall-clock arrival. 0 disables the per-buffer trace.
    #[arg(long, default_value_t = 0)]
    trace_buffers: u64,

    /// Capture-only: ask the portal to cap frame production at this rate by
    /// setting `max-framerate`. 0 leaves the portal's own limit.
    #[arg(long, default_value_t = 0)]
    request_framerate: u32,
}

fn main() -> Result<()> {
    let args = Args::parse();
    gst::init().context("GStreamer initialisation failed")?;

    if args.test_source && args.source_file.is_some() {
        return Err(anyhow!(
            "--test-source and --source-file are mutually exclusive"
        ));
    }

    if !args.capture_only && (args.native_timestamps || args.trace_buffers > 0) {
        eprintln!(
            "usm-host: note: --native-timestamps and --trace-buffers only apply \
             to --capture-only; the streaming pipeline keeps do-timestamp=true"
        );
    }
    if !args.capture_only && args.request_framerate > 0 {
        eprintln!(
            "usm-host: note: --request-framerate only applies to --capture-only; \
             use --encoder-framerate to give the encoder a fixed rate"
        );
    }

    let stream = if args.test_source || args.source_file.is_some() {
        None
    } else {
        require_element(
            "pipewiresrc",
            "the PipeWire source is missing — install 'gst-plugin-pipewire' on the sender",
        )?;
        require_element(
            "vah264enc",
            "the VA-API encoder is missing — install 'gst-plugin-va' on the sender",
        )?;
        let stream = portal::request_screencast(args.cursor)?;
        eprintln!(
            "usm-host: portal stream node={} fd={}",
            stream.node_id, stream.fd
        );
        Some(stream)
    };

    if args.capture_only {
        return capture_probe(stream.as_ref(), &args);
    }

    let session = random_session();
    let (control, _) = make_socket(
        SocketAddr::from((Ipv4Addr::UNSPECIFIED, args.control_port)),
        false,
    )?;
    let (video, video_bufs) = make_socket(
        SocketAddr::from((Ipv4Addr::UNSPECIFIED, args.video_port)),
        false,
    )?;
    eprintln!(
        "usm-host: UDP send buffer {} KiB (requested 4096 KiB; the kernel \
         cap is net.core.wmem_max)",
        video_bufs.send / 1024
    );

    let peer: Arc<Mutex<Option<IpAddr>>> = Arc::new(Mutex::new(args.peer));
    let pinned = args.peer.is_some();
    let key_requested = Arc::new(AtomicBool::new(true));

    spawn_control(
        Arc::clone(&control),
        Arc::clone(&peer),
        Arc::clone(&key_requested),
        session,
        pinned,
    );

    if !pinned {
        eprintln!(
            "usm-host: waiting for usm-client HELLO on udp/{} (120 s)",
            args.control_port
        );
    }

    let parts = build_pipeline(stream.as_ref(), &args, !args.no_dmabuf)?;
    let parts = match start_and_check(&parts.pipeline) {
        Ok(()) => parts,
        Err(err) if !args.no_dmabuf => {
            eprintln!("usm-host: DMA-BUF pipeline failed ({err:#}); retrying with shared memory");
            parts.pipeline.set_state(gst::State::Null)?;
            let fallback = build_pipeline(stream.as_ref(), &args, false)?;
            start_and_check(&fallback.pipeline)?;
            fallback
        }
        Err(err) => return Err(err),
    };
    let appsink = parts.sink.clone();
    let encoder = parts.encoder.clone();

    let counters = Arc::new(SendCounters::default());
    let send_wait = Arc::new(Latency::new());
    let outbox = Arc::new(Outbox::new());
    spawn_sender(
        Arc::clone(&outbox),
        Arc::clone(&video),
        Arc::clone(&peer),
        session,
        args.payload,
        args.video_port,
        Arc::clone(&counters),
        Arc::clone(&send_wait),
    );

    let metrics = Metrics::new(parts.stages.clone(), parts.queue.clone(), video_bufs.send);

    eprintln!(
        "usm-host: streaming {}x{} @ {} kbit/s, GOP {}",
        args.width
            .map(|v| v.to_string())
            .unwrap_or_else(|| "native".into()),
        args.height
            .map(|v| v.to_string())
            .unwrap_or_else(|| "native".into()),
        args.bitrate,
        args.gop
    );
    if encoder.is_none() {
        eprintln!(
            "usm-host: file mode — keyframe requests are ignored, the stream is \
             replayed exactly as recorded"
        );
    }

    let mut caps_printed = false;
    let mut report_at = Instant::now();
    let wait_started = Instant::now();

    // A fresh receiver always needs an IDR before it can decode anything.
    // Start by discarding predictive frames until the encoder produces one.
    let mut waiting_for_key = true;
    let mut waiting_since = Instant::now();

    // File mode has no live source to pace it, and the elementary stream
    // carries no usable timestamps, so replay the access units at a fixed
    // rate. `--encoder-framerate` applies here too; 60 fps is the default.
    let file_mode = args.source_file.is_some();
    let file_fps = if args.encoder_framerate > 0 {
        args.encoder_framerate
    } else {
        60
    };
    let file_started = Instant::now();
    let mut file_frames: u64 = 0;

    loop {
        // A keyframe request can come from the receiver (it saw a gap) or from
        // our own outbox (we dropped an encoded frame). In both cases the
        // reference chain is broken: ask the encoder for an IDR and do not
        // send predictive frames until it arrives.
        if key_requested.swap(false, Ordering::Relaxed) {
            if let Some(encoder) = &encoder {
                force_keyframe(encoder);
                waiting_for_key = true;
                waiting_since = Instant::now();
                if let Some(replaced_key) = outbox.clear() {
                    counters.dropped.fetch_add(1, Ordering::Relaxed);
                    if replaced_key {
                        counters.dropped_key.fetch_add(1, Ordering::Relaxed);
                        key_requested.store(true, Ordering::Relaxed);
                    }
                }
            }
            // In file mode the stream is immutable: we cannot synthesise an
            // IDR, and discarding predictive frames would only freeze the
            // picture until the next natural one. Keep replaying instead.
        }

        if !pinned
            && peer.lock().unwrap().is_none()
            && wait_started.elapsed() > Duration::from_secs(120)
        {
            return Err(anyhow!(
                "no receiver announced itself within 120 s (control port {})",
                args.control_port
            ));
        }

        let pull_started = Instant::now();
        let pulled = appsink.try_pull_sample(gst::ClockTime::from_mseconds(200));
        // How long the application itself blocked waiting for an encoded
        // frame, independent of anything the capture or conversion threads
        // were doing.
        metrics.note_pull(pull_started.elapsed(), pulled.is_some());
        let Some(sample) = pulled else {
            // No frame in 200 ms: report an idle pipeline.
            maybe_report(
                &metrics,
                &mut report_at,
                args.stats_interval,
                &counters,
                &send_wait,
            );
            continue;
        };
        let Some(buffer) = sample.buffer_owned() else {
            continue;
        };
        if file_mode {
            let due = file_started + Duration::from_secs_f64(file_frames as f64 / file_fps as f64);
            let now = Instant::now();
            if due > now {
                std::thread::sleep(due - now);
            }
            file_frames += 1;
        }
        if !caps_printed {
            if let Some(caps) = parts
                .caps_element
                .static_pad(parts.caps_pad)
                .and_then(|pad| pad.current_caps().map(|c| c.to_owned()))
            {
                let what = if parts.stages.post_in.is_some() {
                    "capture"
                } else {
                    "stream"
                };
                eprintln!("usm-host: {what} is {caps}");
            }
            if let Some(encoder) = &parts.encoder {
                if let Some(caps) = encoder
                    .static_pad("sink")
                    .and_then(|pad| pad.current_caps().map(|c| c.to_owned()))
                {
                    eprintln!("usm-host: encoder input is {caps}");
                }
            }
            caps_printed = true;
        }

        let Ok(map) = buffer.map_readable() else {
            continue;
        };
        let data = map.as_slice();
        if data.is_empty() {
            continue;
        }
        let key = is_keyframe(data);

        if waiting_for_key {
            if key {
                waiting_for_key = false;
            } else if waiting_since.elapsed() < Duration::from_secs(1) {
                counters.skipped.fetch_add(1, Ordering::Relaxed);
                continue;
            } else {
                // The encoder ignored the request for too long. Resume rather
                // than freeze the mirror forever.
                eprintln!("usm-host: no IDR after a keyframe request; resuming");
                waiting_for_key = false;
            }
        }

        // How long the frame waited inside the capture + encode pipeline.
        // Only meaningful when the buffer timestamp uses the same clock
        // domain as gst::Clock::get_system_time().
        if let Some(pts) = buffer.pts() {
            let pipeline_now = gst::SystemClock::obtain().time();
            if let Some(delta) = pipeline_now.checked_sub(pts) {
                let age = delta;
                if age < gst::ClockTime::from_seconds(1) {
                    metrics.pipeline_delay.record(age.into());
                }
            }
        }

        metrics
            .pulled
            .record(buffer.pts().map(|pts| pts.nseconds()), data.len());
        drop(map);

        let frame = Frame {
            buffer,
            key,
            pulled_at: Instant::now(),
        };
        if let Some(replaced_key) = outbox.push(frame) {
            counters.dropped.fetch_add(1, Ordering::Relaxed);
            if replaced_key {
                counters.dropped_key.fetch_add(1, Ordering::Relaxed);
            }
            // We removed an already-encoded frame. The next P-frame refers to
            // it, so the receiver must get a new IDR before it can trust the
            // stream again. A replayed file cannot produce one, so only ask
            // when a live encoder is present.
            if encoder.is_some() {
                key_requested.store(true, Ordering::Relaxed);
            }
        }

        maybe_report(
            &metrics,
            &mut report_at,
            args.stats_interval,
            &counters,
            &send_wait,
        );
    }
}

/// An encoded access unit on its way to the network thread.
struct Frame {
    buffer: gst::Buffer,
    key: bool,
    pulled_at: Instant,
}

struct Outbox {
    inner: Mutex<OutboxInner>,
    ready: Condvar,
}

struct OutboxInner {
    frame: Option<Frame>,
    closed: bool,
}

impl Outbox {
    fn new() -> Self {
        Self {
            inner: Mutex::new(OutboxInner {
                frame: None,
                closed: false,
            }),
            ready: Condvar::new(),
        }
    }

    /// Store the newest frame. If one was already waiting, it is returned so
    /// the caller can see that an encoded frame was dropped. A mirror always
    /// wants the newest picture, never a backlog.
    fn push(&self, frame: Frame) -> Option<bool> {
        let mut inner = self.inner.lock().unwrap();
        let replaced = inner.frame.replace(frame).map(|old| old.key);
        drop(inner);
        self.ready.notify_one();
        replaced
    }

    fn pop(&self) -> Option<Frame> {
        let mut inner = self.inner.lock().unwrap();
        loop {
            if let Some(frame) = inner.frame.take() {
                return Some(frame);
            }
            if inner.closed {
                return None;
            }
            inner = self.ready.wait(inner).unwrap();
        }
    }

    /// Drop any frame still waiting to be sent. Returns whether it was a
    /// keyframe.
    fn clear(&self) -> Option<bool> {
        self.inner
            .lock()
            .unwrap()
            .frame
            .take()
            .map(|frame| frame.key)
    }
}

#[derive(Default)]
struct SendCounters {
    // Per-interval counters, swapped to zero at every report.
    frames: AtomicU64,
    packets: AtomicU64,
    bytes: AtomicU64,
    idrs: AtomicU64,
    errors: AtomicU64,
    dropped: AtomicU64,
    dropped_key: AtomicU64,
    no_peer: AtomicU64,
    skipped: AtomicU64,
    // Totals for the cumulative line.
    total_frames: AtomicU64,
    total_bytes: AtomicU64,
    total_idrs: AtomicU64,
}

#[allow(clippy::too_many_arguments)]
fn spawn_sender(
    outbox: Arc<Outbox>,
    video: Arc<UdpSocket>,
    peer: Arc<Mutex<Option<IpAddr>>>,
    session: u32,
    payload: usize,
    video_port: u16,
    counters: Arc<SendCounters>,
    send_wait: Arc<Latency>,
) {
    std::thread::Builder::new()
        .name("usm-sender".into())
        .spawn(move || {
            let mut packetizer = Packetizer::new(payload);
            let mut frame_id: u32 = 0;
            while let Some(frame) = outbox.pop() {
                let Some(ip) = *peer.lock().unwrap() else {
                    counters.no_peer.fetch_add(1, Ordering::Relaxed);
                    continue;
                };
                let Ok(map) = frame.buffer.map_readable() else {
                    counters.errors.fetch_add(1, Ordering::Relaxed);
                    continue;
                };
                let data = map.as_slice();
                if data.is_empty() {
                    continue;
                }

                let target = SocketAddr::new(ip, video_port);
                // The timestamp is taken when the frame is actually handed to
                // the socket, so the receiver's transport latency excludes any
                // time the frame spent waiting in our own outbox.
                let send_ts_us = unix_us();
                let mut sent_bytes = 0usize;
                let mut packets = 0u64;
                let mut failures = 0u64;
                packetizer.packetize(frame_id, session, send_ts_us, frame.key, data, |packet| {
                    packets += 1;
                    match video.send_to(packet, target) {
                        Ok(n) => sent_bytes += n,
                        Err(_) => failures += 1,
                    }
                });

                send_wait.record(frame.pulled_at.elapsed());
                frame_id = frame_id.wrapping_add(1);
                counters.frames.fetch_add(1, Ordering::Relaxed);
                counters.total_frames.fetch_add(1, Ordering::Relaxed);
                counters.packets.fetch_add(packets, Ordering::Relaxed);
                counters
                    .bytes
                    .fetch_add(sent_bytes as u64, Ordering::Relaxed);
                counters
                    .total_bytes
                    .fetch_add(sent_bytes as u64, Ordering::Relaxed);
                if frame.key {
                    counters.idrs.fetch_add(1, Ordering::Relaxed);
                    counters.total_idrs.fetch_add(1, Ordering::Relaxed);
                }
                counters.errors.fetch_add(failures, Ordering::Relaxed);
            }
        })
        .ok();
}

/// Instrumentation view of a started pipeline.
struct Metrics {
    stages: Stages,
    pulled: Arc<Stage>,
    pipeline_delay: Arc<Latency>,
    pull_wait: Arc<Latency>,
    pull_empty: AtomicU64,
    queue: Option<gst::Element>,
    sndbuf: usize,
}

impl Metrics {
    fn new(stages: Stages, queue: Option<gst::Element>, sndbuf: usize) -> Self {
        Self {
            stages,
            pulled: Arc::new(Stage::new()),
            pipeline_delay: Arc::new(Latency::new()),
            pull_wait: Arc::new(Latency::new()),
            pull_empty: AtomicU64::new(0),
            queue,
            sndbuf,
        }
    }

    /// Record one `appsink` pull. This is the only place the application
    /// itself blocks on the pipeline; the raw PipeWire pull happens on
    /// `pipewiresrc`'s streaming thread.
    fn note_pull(&self, blocked: Duration, got_frame: bool) {
        if got_frame {
            self.pull_wait.record(blocked);
        } else {
            self.pull_empty.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn report(&self, secs: f64, counters: &SendCounters, send_wait: &Latency) {
        let raw = self.stages.raw.take();
        let post_in = self.stages.post_in.as_ref().map(|stage| stage.take());
        let post_out = self.stages.post_out.as_ref().map(|stage| stage.take());
        let enc_in = self.stages.enc_in.as_ref().map(|stage| stage.take());
        let enc_out = self.stages.enc_out.as_ref().map(|stage| stage.take());
        let pulled = self.pulled.take();
        let pipeline_delay = self.pipeline_delay.take();
        let pull_wait = self.pull_wait.take();
        let pull_empty = self.pull_empty.swap(0, Ordering::Relaxed);
        let send_wait = send_wait.take();

        let fps = |interval: u64| interval as f64 / secs;
        let queue_now = self
            .queue
            .as_ref()
            .map(|queue| queue.property::<u32>("current-level-buffers"))
            .unwrap_or(0);
        let queue_max = self
            .queue
            .as_ref()
            .map(|queue| queue.property::<u32>("max-size-buffers"))
            .unwrap_or(0);
        let queue_drops = post_in
            .as_ref()
            .map(|post| raw.interval.saturating_sub(post.interval))
            .unwrap_or(0);

        eprintln!(
            "usm-host: raw {:.1} fps {:.0} KiB/s [dt {} avg/min/max, pts-gap {}, backwards {}, gaps>50ms {}]",
            fps(raw.interval),
            raw.interval_bytes as f64 / 1024.0 / secs,
            interval_text(&raw),
            gap_text(&raw),
            raw.backwards,
            raw.large_gaps
        );

        let stage_fps = |stage: &Option<metrics::Snapshot>| match stage {
            Some(snapshot) => format!("{:.1}", fps(snapshot.interval)),
            None => "n/a".to_string(),
        };
        let stage_dt = |stage: &Option<metrics::Snapshot>| match stage {
            Some(snapshot) => interval_text(snapshot),
            None => "n/a".to_string(),
        };
        eprintln!(
            "usm-host: conv-in {} fps [{}], conv-out {} fps, enc-in {} fps, \
             enc-out {} fps, pulled {:.1} fps [{}], queue {}/{}, queue-drops≈{}",
            stage_fps(&post_in),
            stage_dt(&post_in),
            stage_fps(&post_out),
            stage_fps(&enc_in),
            stage_fps(&enc_out),
            fps(pulled.interval),
            interval_text(&pulled),
            queue_now,
            queue_max,
            queue_drops
        );

        let delay = if pipeline_delay.samples > 0 {
            format!(
                "{:.1}/{:.1}/{:.1} ms",
                pipeline_delay.avg_ms, pipeline_delay.min_ms, pipeline_delay.max_ms
            )
        } else {
            "n/a".to_string()
        };
        let pull_block = if pull_wait.samples > 0 {
            format!(
                "{:.1}/{:.1}/{:.1} ms",
                pull_wait.avg_ms, pull_wait.min_ms, pull_wait.max_ms
            )
        } else {
            "n/a".to_string()
        };
        eprintln!(
            "usm-host: capture->pull {} (avg/min/max), \
             appsink pull-block {} (avg/min/max), idle pulls {}",
            delay, pull_block, pull_empty
        );

        let sent_frames = counters.frames.swap(0, Ordering::Relaxed);
        let sent_packets = counters.packets.swap(0, Ordering::Relaxed);
        let sent_bytes = counters.bytes.swap(0, Ordering::Relaxed);
        let sent_idrs = counters.idrs.swap(0, Ordering::Relaxed);
        let errors = counters.errors.swap(0, Ordering::Relaxed);
        let dropped = counters.dropped.swap(0, Ordering::Relaxed);
        let dropped_key = counters.dropped_key.swap(0, Ordering::Relaxed);
        let no_peer = counters.no_peer.swap(0, Ordering::Relaxed);
        let skipped = counters.skipped.swap(0, Ordering::Relaxed);
        let total_frames = counters.total_frames.load(Ordering::Relaxed);
        let total_bytes = counters.total_bytes.load(Ordering::Relaxed);
        let total_idrs = counters.total_idrs.load(Ordering::Relaxed);
        let packets_per_frame = if sent_frames == 0 {
            0.0
        } else {
            sent_packets as f64 / sent_frames as f64
        };
        let send_wait = if send_wait.samples > 0 {
            format!(
                "{:.2}/{:.2}/{:.2} ms",
                send_wait.avg_ms, send_wait.min_ms, send_wait.max_ms
            )
        } else {
            "n/a".to_string()
        };
        eprintln!(
            "usm-host: sent {:.1} fps {:.2} Mbit/s, {:.1} pkts/frame, \
             total {} frames {} MiB, {}/s IDR (total {}), outbox drops {} (key {}), \
             no-peer {}, skipped {}, send errors {}, pull->send {} (avg/min/max), \
             sndbuf {} KiB",
            fps(sent_frames),
            sent_bytes as f64 * 8.0 / secs / 1e6,
            packets_per_frame,
            total_frames,
            total_bytes / (1024 * 1024),
            sent_idrs,
            total_idrs,
            dropped,
            dropped_key,
            no_peer,
            skipped,
            errors,
            send_wait,
            self.sndbuf / 1024
        );
    }
}

fn maybe_report(
    metrics: &Metrics,
    report_at: &mut Instant,
    interval: u64,
    counters: &SendCounters,
    send_wait: &Latency,
) {
    let secs = report_at.elapsed().as_secs_f64();
    if secs < interval.max(1) as f64 {
        return;
    }
    metrics.report(secs, counters, send_wait);
    *report_at = Instant::now();
}

/// Measure how fast the portal/PipeWire path delivers frames, with no
/// encoding in the way. `--test-source` measures the synthetic reference so
/// the two can be compared directly.
fn capture_probe(stream: Option<&PortalStream>, args: &Args) -> Result<()> {
    if args.source_file.is_some() {
        return Err(anyhow!("--capture-only cannot be used with --source-file"));
    }

    let pipeline = gst::Pipeline::new();
    let src = if args.test_source {
        gst::ElementFactory::make("videotestsrc")
            .property("is-live", true)
            .build()?
    } else {
        let stream = stream.ok_or_else(|| anyhow!("no portal stream"))?;
        let src = gst::ElementFactory::make("pipewiresrc")
            .property("fd", stream.fd)
            .property("path", stream.node_id.to_string())
            .property("do-timestamp", !args.native_timestamps)
            .build()?;
        apply_keepalive(&src, args.keepalive_ms);
        src
    };

    let caps = if args.test_source {
        gst::Caps::builder("video/x-raw")
            .field("width", 1366i32)
            .field("height", 768i32)
            .field("framerate", gst::Fraction::new(60, 1))
            .build()
    } else {
        capture_caps(args.no_dmabuf, args.request_framerate)?
    };
    let capsfilter = gst::ElementFactory::make("capsfilter")
        .property("caps", caps)
        .build()?;
    let queue = gst::ElementFactory::make("queue")
        .property_from_str("leaky", "downstream")
        .property("max-size-buffers", args.queue_buffers.max(1))
        .property("max-size-bytes", 0u32)
        .property("max-size-time", 0u64)
        .build()?;
    let post = gst::ElementFactory::make("vapostproc").build()?;
    let sink = gst::ElementFactory::make("fakesink")
        .property("sync", false)
        .build()?;

    let elements = vec![src.clone(), capsfilter, queue, post.clone(), sink];
    for element in &elements {
        pipeline.add(element)?;
    }
    gst::Element::link_many(&elements)?;

    let raw = Arc::new(Stage::new());
    let post_in = Arc::new(Stage::new());
    let post_out = Arc::new(Stage::new());
    let timing = Arc::new(Timing::new());
    if args.trace_buffers > 0 {
        timing.set_trace(args.trace_buffers);
    }
    attach_stage(&src, "src", Arc::clone(&raw));
    attach_timing(&src, "src", Arc::clone(&timing));
    attach_stage(&post, "sink", Arc::clone(&post_in));
    attach_stage(&post, "src", Arc::clone(&post_out));

    // Report the reason from the bus. Plain `set_state` only yields the
    // generic "Element failed to change its state", which hides whether the
    // request was rejected by caps negotiation or by the portal.
    let mut last = Instant::now();
    start_and_check(&pipeline)?;
    if !args.test_source {
        describe_pipewiresrc(&src);
    }
    eprintln!(
        "usm-host: capture-only probe running (do-timestamp={}, \
         request-framerate={}, dmabuf={}, trace-buffers={})",
        !args.native_timestamps, args.request_framerate, !args.no_dmabuf, args.trace_buffers
    );
    if !args.test_source && !args.native_timestamps {
        eprintln!(
            "usm-host: note: do-timestamp replaces PipeWire's PTS with the \
             arrival time; rerun with --native-timestamps to compare them"
        );
    }
    let mut caps_printed = false;
    loop {
        std::thread::sleep(Duration::from_secs(args.stats_interval.max(1)));
        let secs = last.elapsed().as_secs_f64();
        if !caps_printed {
            print_negotiated_caps(&src, &post);
            caps_printed = true;
        }
        let raw_now = raw.take();
        let post_in_now = post_in.take();
        let post_out_now = post_out.take();
        let timing_now = timing.take();
        eprintln!(
            "usm-host: capture-only raw {:.1} fps [{}], conv-in {:.1} fps [{}], \
             conv-out {:.1} fps, queue-drops≈{}",
            raw_now.interval as f64 / secs,
            interval_text(&raw_now),
            post_in_now.interval as f64 / secs,
            interval_text(&post_in_now),
            post_out_now.interval as f64 / secs,
            raw_now.interval.saturating_sub(post_in_now.interval)
        );
        eprintln!("usm-host: capture-only timing {}", timing_text(&timing_now));
        last = Instant::now();
    }
}

struct Pipeline {
    pipeline: gst::Pipeline,
    sink: gst_app::AppSink,
    /// The encoder, if this pipeline encodes. `None` in `--source-file` mode.
    encoder: Option<gst::Element>,
    /// The capture queue, present for live capture and test patterns.
    queue: Option<gst::Element>,
    stages: Stages,
    /// Element and pad used to report the negotiated input format.
    caps_element: gst::Element,
    caps_pad: &'static str,
}

#[derive(Clone)]
struct Stages {
    raw: Arc<Stage>,
    post_in: Option<Arc<Stage>>,
    post_out: Option<Arc<Stage>>,
    enc_in: Option<Arc<Stage>>,
    enc_out: Option<Arc<Stage>>,
}

fn build_pipeline(stream: Option<&PortalStream>, args: &Args, dmabuf: bool) -> Result<Pipeline> {
    let pipeline = gst::Pipeline::new();

    let sink = gst_app::AppSink::builder()
        // Encoded frames are never dropped here: removing one breaks the
        // H.264 reference chain without the receiver seeing a frame-id gap.
        // Backpressure instead, and let the leaky capture queue drop input
        // frames before the encoder, where a drop is harmless.
        .max_buffers(2)
        .drop(false)
        .sync(false)
        .enable_last_sample(false)
        .build();
    let sink_el = sink.clone().upcast::<gst::Element>();

    // --- file mode: a pre-encoded H.264 elementary stream -------------------
    //
    // No portal, no encoder, no GPU.  The access units have no timestamps, so
    // the main loop paces them at a fixed rate before handing them to the
    // sender thread.
    if let Some(path) = &args.source_file {
        let src = gst::ElementFactory::make("filesrc")
            .property("location", path.to_string_lossy().into_owned())
            .build()?;
        let parse = gst::ElementFactory::make("h264parse").build()?;
        // The receiver's appsrc expects Annex-B access units. Without this
        // filter h264parse is free to negotiate `avc` (length prefixed),
        // which the receiver cannot parse.
        let format = gst::ElementFactory::make("capsfilter")
            .property(
                "caps",
                gst::Caps::builder("video/x-h264")
                    .field("stream-format", "byte-stream")
                    .field("alignment", "au")
                    .build(),
            )
            .build()?;
        let pace = gst::ElementFactory::make("identity")
            .property("sync", false)
            .build()?;

        let elements = vec![src.clone(), parse.clone(), format, pace, sink_el];
        for element in &elements {
            pipeline.add(element)?;
        }
        gst::Element::link_many(&elements)?;

        let raw = Arc::new(Stage::new());
        attach_stage(&parse, "src", Arc::clone(&raw));

        return Ok(Pipeline {
            pipeline,
            sink,
            encoder: None,
            queue: None,
            stages: Stages {
                raw,
                post_in: None,
                post_out: None,
                enc_in: None,
                enc_out: None,
            },
            caps_element: parse,
            caps_pad: "src",
        });
    }

    let src = if args.test_source {
        gst::ElementFactory::make("videotestsrc")
            .property("is-live", true)
            .build()?
    } else {
        let stream = stream.ok_or_else(|| anyhow!("no portal stream"))?;
        let src = gst::ElementFactory::make("pipewiresrc")
            .property("fd", stream.fd)
            .property("path", stream.node_id.to_string())
            .property("do-timestamp", true)
            .build()?;
        apply_keepalive(&src, args.keepalive_ms);
        src
    };

    let queue = gst::ElementFactory::make("queue")
        .property_from_str("leaky", "downstream")
        .property("max-size-buffers", args.queue_buffers.max(1))
        .property("max-size-bytes", 0u32)
        .property("max-size-time", 0u64)
        .build()?;

    let post = gst::ElementFactory::make("vapostproc").build()?;

    let caps = gst::ElementFactory::make("capsfilter")
        .property("caps", post_converter_caps(dmabuf, args.width, args.height))
        .build()?;

    let encoder = gst::ElementFactory::make("vah264enc")
        .property("bitrate", args.bitrate)
        .property("key-int-max", args.gop)
        .property_from_str("rate-control", "cbr")
        .property("target-usage", 7u32)
        .build()?;
    if args.encoder_framerate > 0 {
        attach_encoder_framerate(&encoder, args.encoder_framerate)?;
    }

    let parse = gst::ElementFactory::make("h264parse")
        .property("config-interval", -1i32)
        .build()?;

    let mut elements = vec![src.clone()];
    if args.test_source {
        elements.push(
            gst::ElementFactory::make("capsfilter")
                .property(
                    "caps",
                    gst::Caps::builder("video/x-raw")
                        .field("width", 1366i32)
                        .field("height", 768i32)
                        .field("framerate", gst::Fraction::new(60, 1))
                        .build(),
                )
                .build()?,
        );
    } else if dmabuf {
        elements.push(
            gst::ElementFactory::make("capsfilter")
                .property("caps", gst::Caps::from_str("video/x-raw(memory:DMABuf)")?)
                .build()?,
        );
    } else {
        elements.push(
            gst::ElementFactory::make("capsfilter")
                .property(
                    "caps",
                    gst::Caps::from_str("video/x-raw(memory:SystemMemory)")?,
                )
                .build()?,
        );
    }
    elements.extend([
        queue.clone(),
        post.clone(),
        caps,
        encoder.clone(),
        parse.clone(),
        sink_el,
    ]);

    for element in &elements {
        pipeline.add(element)?;
    }
    gst::Element::link_many(&elements)?;

    let raw = Arc::new(Stage::new());
    let post_in = Arc::new(Stage::new());
    let post_out = Arc::new(Stage::new());
    let enc_in = Arc::new(Stage::new());
    let enc_out = Arc::new(Stage::new());
    attach_stage(&src, "src", Arc::clone(&raw));
    attach_stage(&post, "sink", Arc::clone(&post_in));
    attach_stage(&post, "src", Arc::clone(&post_out));
    attach_stage(&encoder, "sink", Arc::clone(&enc_in));
    attach_stage(&encoder, "src", Arc::clone(&enc_out));

    Ok(Pipeline {
        pipeline,
        sink,
        encoder: Some(encoder),
        queue: Some(queue),
        stages: Stages {
            raw,
            post_in: Some(post_in),
            post_out: Some(post_out),
            enc_in: Some(enc_in),
            enc_out: Some(enc_out),
        },
        caps_element: post,
        caps_pad: "sink",
    })
}

fn apply_keepalive(src: &gst::Element, keepalive_ms: u32) {
    if keepalive_ms == 0 {
        return;
    }
    if src.find_property("keepalive-time").is_some() {
        src.set_property("keepalive-time", keepalive_ms as i32);
        eprintln!("usm-host: PipeWire keepalive {} ms", keepalive_ms);
    } else {
        eprintln!("usm-host: pipewiresrc has no keepalive-time property; ignoring");
    }
}

/// Caps requested from `vapostproc` on the way to the encoder.
///
/// The DMA-BUF path asks for DMA-BUF NV12 (`DMA_DRM` with `drm-format=NV12`)
/// so the converter does not download frames to system memory before the
/// encoder. The shared-memory fallback keeps plain SystemMemory NV12.
///
/// Frame rate is deliberately not a field here. `pipewiresrc` publishes
/// `framerate=0/1` with a `max-framerate` ceiling, and a fixed `framerate`
/// would propagate back through `vapostproc` and make source negotiation
/// empty. `attach_encoder_framerate` advertises the rate at the encoder only.
fn post_converter_caps(dmabuf: bool, width: Option<u32>, height: Option<u32>) -> gst::Caps {
    let mut caps = if dmabuf {
        gst::Caps::builder("video/x-raw")
            .features(["memory:DMABuf"])
            .field("format", "DMA_DRM")
            .field("drm-format", "NV12")
            .build()
    } else {
        gst::Caps::builder("video/x-raw")
            .features(["memory:SystemMemory"])
            .field("format", "NV12")
            .build()
    };
    if let (Some(w), Some(h)) = (width, height) {
        let structure = caps
            .make_mut()
            .structure_mut(0)
            .expect("caps built above always has one structure");
        structure.set("width", w as i32);
        structure.set("height", h as i32);
    }
    caps
}

/// Build an encoder-bound CAPS event with `framerate` set, without touching
/// the upstream caps event. Returns `None` for any other event.
fn rewrite_caps_framerate(event: &gst::Event, framerate: u32) -> Option<gst::Event> {
    let gst::EventView::Caps(caps_event) = event.view() else {
        return None;
    };
    let mut caps = caps_event.caps_owned();
    {
        let caps_ref = caps.make_mut();
        for structure in caps_ref.iter_mut() {
            structure.set("framerate", gst::Fraction::new(framerate as i32, 1));
        }
    }
    Some(
        gst::event::Caps::builder(&caps)
            .seqnum(event.seqnum())
            .running_time_offset(event.running_time_offset())
            .build(),
    )
}

/// Advertise `framerate` to the encoder by rewriting CAPS events on its sink
/// pad. Upstream negotiation stays at the source's own rate (usually `0/1`),
/// so no converter or frame duplication is introduced.
fn attach_encoder_framerate(encoder: &gst::Element, framerate: u32) -> Result<()> {
    let pad = encoder
        .static_pad("sink")
        .ok_or_else(|| anyhow!("encoder has no sink pad"))?;
    pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
        if let Some(rewritten) = info
            .event()
            .and_then(|event| rewrite_caps_framerate(event, framerate))
        {
            if let Some(event) = info.event_mut() {
                *event = rewritten;
            }
        }
        gst::PadProbeReturn::Ok
    });
    Ok(())
}

fn start_and_check(pipeline: &gst::Pipeline) -> Result<()> {
    pipeline.set_state(gst::State::Playing)?;
    let bus = pipeline
        .bus()
        .ok_or_else(|| anyhow!("pipeline has no bus"))?;

    // Give the pipeline a moment to fail. `timed_pop_filtered` blocks until
    // an error arrives or the timeout expires.
    let timeout = gst::ClockTime::from_mseconds(1500);
    match bus.timed_pop_filtered(
        Some(timeout),
        &[gst::MessageType::Error, gst::MessageType::Eos],
    ) {
        None => Ok(()),
        Some(msg) => {
            if let gst::MessageView::Error(err) = msg.view() {
                Err(anyhow!(
                    "{} ({})",
                    err.error(),
                    err.debug().unwrap_or_default()
                ))
            } else {
                Err(anyhow!("pipeline stopped before streaming"))
            }
        }
    }
}

/// Count and time the buffers passing one pad of an element.
fn attach_stage(element: &gst::Element, pad_name: &str, stage: Arc<Stage>) {
    let Some(pad) = element.static_pad(pad_name) else {
        return;
    };
    pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
        let (pts, bytes) = match info.buffer() {
            Some(buffer) => (buffer.pts().map(|pts| pts.nseconds()), buffer.size()),
            None => (None, 0),
        };
        stage.record(pts, bytes);
        gst::PadProbeReturn::Ok
    });
}

/// Record the full timing metadata of each raw buffer instead of only its PTS.
/// Attached to the same pad as `attach_stage`; the extra work is a few integer
/// reads per frame.
fn attach_timing(element: &gst::Element, pad_name: &str, timing: Arc<Timing>) {
    let Some(pad) = element.static_pad(pad_name) else {
        return;
    };
    pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
        if let Some(buffer) = info.buffer() {
            let n_memory = buffer.n_memory();
            // `memory:DMABuf` is the caps feature name. The allocator's
            // `mem_type` is the authoritative answer for the buffers that
            // actually arrive: `dmabuf` for the DMA-BUF allocator, `fd` for
            // MemFd/SHM memory.
            let memory_types = (0..n_memory)
                .filter_map(|index| {
                    buffer
                        .peek_memory(index)
                        .allocator()
                        .map(|allocator| &**allocator.memory_type())
                })
                .collect::<Vec<_>>();
            let time = |value: Option<gst::ClockTime>| value.map(|value| value.nseconds());
            let offset = buffer.offset();
            let offset_end = buffer.offset_end();
            timing.record(BufferInfo {
                pts: time(buffer.pts()),
                dts: time(buffer.dts()),
                duration: time(buffer.duration()),
                flags: buffer.flags().bits(),
                offset: (offset != gst::format::Buffers::OFFSET_NONE).then_some(offset),
                offset_end: (offset_end != gst::format::Buffers::OFFSET_NONE).then_some(offset_end),
                size: buffer.size(),
                n_memory,
                memory_types,
            });
        }
        gst::PadProbeReturn::Ok
    });
}

/// Build the caps filter used by the capture-only probe.
///
/// The memory feature selects the zero-copy path. Frame rate is requested as
/// `max-framerate`, not `framerate`: a screencast portal publishes
/// `framerate=0/1` (variable rate) and its rate limit as
/// `max-framerate=(fraction)[1/1, N/1]`. Constraining `framerate` to a fixed
/// value can never intersect that and the source fails to negotiate; the
/// portal reads `max-framerate` back and paces its copies to it.
fn capture_caps(no_dmabuf: bool, request_framerate: u32) -> Result<gst::Caps> {
    let memory = if no_dmabuf {
        "memory:SystemMemory"
    } else {
        "memory:DMABuf"
    };
    let mut text = format!("video/x-raw({memory})");
    if request_framerate > 0 {
        text.push_str(&format!(", max-framerate={}/1", request_framerate));
    }
    gst::Caps::from_str(&text).context("invalid capture caps")
}

/// Print the PipeWire source's own configuration. `stream-properties` is where
/// the portal's framerate request would appear, if the compositor published
/// one.
fn describe_pipewiresrc(src: &gst::Element) {
    for property in [
        "path",
        "do-timestamp",
        "keepalive-time",
        "resend-last",
        "stream-properties",
    ] {
        if src.find_property(property).is_some() {
            eprintln!(
                "usm-host: pipewiresrc {property} = {:?}",
                src.property_value(property)
            );
        }
    }
}

/// Print what the pipeline actually negotiated, including the source's
/// `framerate` and `max-framerate` fields.
fn print_negotiated_caps(src: &gst::Element, post: &gst::Element) {
    for (label, element, pad_name) in [
        ("src", src, "src"),
        ("conv-in", post, "sink"),
        ("conv-out", post, "src"),
    ] {
        if let Some(caps) = element
            .static_pad(pad_name)
            .and_then(|pad| pad.current_caps().map(|caps| caps.to_owned()))
        {
            eprintln!("usm-host: capture {label} caps {caps}");
        }
    }
}

/// Ask the encoder to emit an IDR at the next frame.
///
/// A downstream force-key-unit event is delivered to the element that owns
/// the sink pad, which is exactly what `GstBaseEncoder` (and therefore
/// `vah264enc`) listens for. The upstream variant would be rejected by the
/// pad with "sending custom-upstream event in wrong direction".
///
/// `send_event` takes the sink pad's stream lock, which the encoder's
/// streaming thread can hold while blocked on a full `appsink` (backpressure).
/// Dispatch from GStreamer's async helper so the main loop stays free to pull
/// encoded frames and unblock it instead of deadlocking the event against the
/// pull it is waiting for.
fn force_keyframe(encoder: &gst::Element) {
    encoder.call_async(|encoder| {
        let event = gstreamer_video::DownstreamForceKeyUnitEvent::builder()
            .all_headers(true)
            .count(1)
            .build();
        if !encoder.send_event(event) {
            eprintln!("usm-host: encoder ignored the keyframe request");
        }
    });
}

fn require_element(name: &str, hint: &str) -> Result<()> {
    if gst::ElementFactory::find(name).is_some() {
        Ok(())
    } else {
        Err(anyhow!("GStreamer element '{name}' not found — {hint}"))
    }
}

struct SocketBuffers {
    send: usize,
}

fn make_socket(addr: SocketAddr, _broadcast: bool) -> Result<(Arc<UdpSocket>, SocketBuffers)> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    socket.set_recv_buffer_size(4 * 1024 * 1024)?;
    socket.set_send_buffer_size(4 * 1024 * 1024)?;
    socket.bind(&addr.into())?;
    socket.set_read_timeout(Some(Duration::from_millis(500)))?;
    let buffers = SocketBuffers {
        send: socket.send_buffer_size().unwrap_or(0),
    };
    Ok((Arc::new(socket.into()), buffers))
}

/// Owns the control socket for the whole run: discovery, keyframe requests
/// and goodbye.
fn spawn_control(
    socket: Arc<UdpSocket>,
    peer: Arc<Mutex<Option<IpAddr>>>,
    key_requested: Arc<AtomicBool>,
    session: u32,
    pinned: bool,
) {
    std::thread::Builder::new()
        .name("usm-control".into())
        .spawn(move || {
            let mut buf = [0u8; 512];
            loop {
                let (n, from) = match socket.recv_from(&mut buf) {
                    Ok(v) => v,
                    Err(err)
                        if matches!(
                            err.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) =>
                    {
                        continue
                    }
                    Err(_) => {
                        std::thread::sleep(Duration::from_millis(100));
                        continue;
                    }
                };
                let Some(h) = Header::decode(&buf[..n]) else {
                    continue;
                };
                match h.kind {
                    Kind::Hello => {
                        if !pinned {
                            let mut slot = peer.lock().unwrap();
                            if *slot != Some(from.ip()) {
                                eprintln!("usm-host: peer is {}", from.ip());
                                // A new receiver needs an IDR before it can
                                // decode anything.
                                key_requested.store(true, Ordering::Relaxed);
                            }
                            *slot = Some(from.ip());
                        }
                        let ack = Header::control(Kind::HelloAck, session).encode();
                        let _ = socket.send_to(&ack, from);
                    }
                    Kind::KeyframeRequest => {
                        eprintln!("usm-host: keyframe requested by {}", from.ip());
                        key_requested.store(true, Ordering::Relaxed);
                    }
                    Kind::Bye if !pinned => {
                        *peer.lock().unwrap() = None;
                    }
                    _ => {}
                }
            }
        })
        .ok();
}

fn is_keyframe(data: &[u8]) -> bool {
    let mut i = 0;
    while i + 3 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            let nal = data[i + 3] & 0x1f;
            if nal == 5 || nal == 7 {
                return true;
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    false
}

fn random_session() -> u32 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    nanos ^ (std::process::id() << 16) ^ 0x5553_0000
}

/// Microseconds since the Unix epoch.
fn unix_us() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_caps_carry_memory_and_optional_framerate() {
        gst::init().unwrap();

        let caps = capture_caps(false, 0).unwrap();
        assert_eq!(caps.to_string(), "video/x-raw(memory:DMABuf)");
        assert!(caps.features(0).unwrap().contains("memory:DMABuf"));

        // SystemMemory is the default feature, so GStreamer prints it as a
        // plain `video/x-raw`.
        let caps = capture_caps(true, 0).unwrap();
        assert_eq!(caps.to_string(), "video/x-raw");
        assert!(caps.features(0).unwrap().contains("memory:SystemMemory"));

        // The portal publishes `framerate=0/1`; a fixed `framerate` here can
        // never intersect it. The rate limit belongs in `max-framerate`.
        let caps = capture_caps(false, 60).unwrap();
        let text = caps.to_string();
        assert!(text.contains("memory:DMABuf"), "{text}");
        assert!(text.contains("max-framerate=(fraction)60/1"), "{text}");
        let structure = caps.structure(0).unwrap();
        assert_eq!(
            structure.get::<gst::Fraction>("max-framerate").unwrap(),
            gst::Fraction::new(60, 1)
        );
        assert!(structure.get::<gst::Fraction>("framerate").is_err());
    }

    #[test]
    fn portal_variable_framerate_intersects_max_framerate_only() {
        gst::init().unwrap();

        // What xdg-desktop-portal-hyprland publishes for a screencast: a
        // variable `framerate`, and the rate limit as a `max-framerate` range.
        let portal = gst::Caps::from_str(
            "video/x-raw(memory:DMABuf), framerate=(fraction)0/1, \
             max-framerate=(fraction)[1/1, 120/1]",
        )
        .unwrap();

        let intersection = portal.intersect(&capture_caps(false, 60).unwrap());
        assert!(!intersection.is_empty());
        assert_eq!(
            intersection
                .structure(0)
                .unwrap()
                .get::<gst::Fraction>("max-framerate")
                .unwrap(),
            gst::Fraction::new(60, 1)
        );

        // The old shape: asking for a fixed framerate cannot intersect 0/1.
        let old_request =
            gst::Caps::from_str("video/x-raw(memory:DMABuf), framerate=(fraction)60/1").unwrap();
        assert!(portal.intersect(&old_request).is_empty());
    }

    #[test]
    fn post_converter_caps_preserve_memory_and_never_fix_framerate() {
        gst::init().unwrap();

        for (dmabuf, expected_feature, text_checks) in [
            (
                true,
                "memory:DMABuf",
                vec!["format=(string)DMA_DRM", "drm-format=(string)NV12"],
            ),
            (false, "memory:SystemMemory", vec!["format=(string)NV12"]),
        ] {
            let caps = post_converter_caps(dmabuf, None, None);
            let text = caps.to_string();
            assert!(
                caps.features(0).unwrap().contains(expected_feature),
                "{text}"
            );
            for expected in text_checks {
                assert!(text.contains(expected), "{text}");
            }
            let structure = caps.structure(0).unwrap();
            assert!(
                structure.get::<gst::Fraction>("framerate").is_err(),
                "{text}"
            );
            assert!(
                structure.get::<gst::Fraction>("max-framerate").is_err(),
                "{text}"
            );

            let sized = post_converter_caps(dmabuf, Some(1280), Some(720));
            let structure = sized.structure(0).unwrap();
            assert_eq!(structure.get::<i32>("width").unwrap(), 1280);
            assert_eq!(structure.get::<i32>("height").unwrap(), 720);
            assert!(structure.get::<gst::Fraction>("framerate").is_err());
        }
    }

    #[test]
    fn encoder_caps_rewrite_keeps_upstream_caps_untouched() {
        gst::init().unwrap();

        for (caps_text, feature) in [
            (
                "video/x-raw(memory:DMABuf), format=(string)DMA_DRM, \
                 drm-format=(string)NV12, width=(int)1366, height=(int)768, \
                 framerate=(fraction)0/1, max-framerate=(fraction)60/1",
                "memory:DMABuf",
            ),
            (
                "video/x-raw(memory:SystemMemory), format=(string)NV12, \
                 width=(int)1366, height=(int)768, framerate=(fraction)0/1, \
                 max-framerate=(fraction)60/1",
                "memory:SystemMemory",
            ),
        ] {
            let original = gst::Caps::from_str(caps_text).unwrap();
            let event = gst::event::Caps::new(&original);

            let rewritten = rewrite_caps_framerate(&event, 60).expect("CAPS event is rewritten");
            let rewritten_caps = match rewritten.view() {
                gst::EventView::Caps(caps) => caps.caps_owned(),
                _ => panic!("rewritten event is not a CAPS event"),
            };
            assert_eq!(rewritten.seqnum(), event.seqnum());
            assert_eq!(
                rewritten_caps
                    .structure(0)
                    .unwrap()
                    .get::<gst::Fraction>("framerate")
                    .unwrap(),
                gst::Fraction::new(60, 1)
            );
            assert!(rewritten_caps.features(0).unwrap().contains(feature));
            assert!(rewritten_caps
                .structure(0)
                .unwrap()
                .value("max-framerate")
                .is_ok());

            // The upstream caps event must keep PipeWire's variable rate.
            assert_eq!(
                original
                    .structure(0)
                    .unwrap()
                    .get::<gst::Fraction>("framerate")
                    .unwrap(),
                gst::Fraction::new(0, 1)
            );
        }

        let non_caps = gst::event::Eos::new();
        assert!(rewrite_caps_framerate(&non_caps, 60).is_none());
    }

    fn wait_for_caps(pad: &gst::Pad, timeout: Duration) -> gst::Caps {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(caps) = pad.current_caps() {
                return caps.to_owned();
            }
            if Instant::now() >= deadline {
                panic!("timed out waiting for caps on pad {}", pad.name());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn bus_error(pipeline: &gst::Pipeline) -> Option<String> {
        let bus = pipeline.bus()?;
        while let Some(message) = bus.pop() {
            if let gst::MessageView::Error(error) = message.view() {
                return Some(format!(
                    "{} ({})",
                    error.error(),
                    error.debug().unwrap_or_default()
                ));
            }
        }
        None
    }

    #[test]
    fn synthetic_build_pipeline_negotiates_both_memories_and_rates() {
        gst::init().unwrap();
        if ["vapostproc", "vah264enc", "h264parse"]
            .iter()
            .any(|name| gst::ElementFactory::find(name).is_none())
        {
            eprintln!("skipping synthetic pipeline test: VA-API encoder elements are missing");
            return;
        }

        for dmabuf in [true, false] {
            for encoder_framerate in [0u32, 60] {
                let extra: Vec<&str> = if dmabuf {
                    Vec::new()
                } else {
                    vec!["--no-dmabuf"]
                };
                let mut argv = vec!["usm-host".to_string(), "--test-source".to_string()];
                argv.extend(extra.iter().map(|arg| (*arg).to_string()));
                if encoder_framerate > 0 {
                    argv.push("--encoder-framerate".to_string());
                    argv.push(encoder_framerate.to_string());
                }
                let args = Args::parse_from(argv);
                let parts = build_pipeline(None, &args, dmabuf).unwrap();
                let encoder = parts.encoder.as_ref().unwrap();
                let sink_pad = encoder.static_pad("sink").unwrap();

                parts.pipeline.set_state(gst::State::Playing).unwrap();
                let caps = wait_for_caps(&sink_pad, Duration::from_secs(3));
                if let Some(error) = bus_error(&parts.pipeline) {
                    panic!("dmabuf={dmabuf} encoder_framerate={encoder_framerate}: {error}");
                }

                let text = caps.to_string();
                let structure = caps.structure(0).unwrap();
                // --test-source is fixed at 60 fps; a requested encoder rate
                // must still be advertised at the encoder input.
                assert_eq!(
                    structure.get::<gst::Fraction>("framerate").unwrap(),
                    gst::Fraction::new(60, 1),
                    "{text}"
                );
                if dmabuf {
                    assert!(
                        caps.features(0).unwrap().contains("memory:DMABuf"),
                        "{text}"
                    );
                    assert!(text.contains("format=(string)DMA_DRM"), "{text}");
                    assert!(text.contains("drm-format=(string)NV12"), "{text}");
                } else {
                    assert!(
                        caps.features(0).unwrap().contains("memory:SystemMemory"),
                        "{text}"
                    );
                    assert!(text.contains("format=(string)NV12"), "{text}");
                    assert!(!text.contains("DMA_DRM"), "{text}");
                }

                parts.pipeline.set_state(gst::State::Null).unwrap();
            }
        }
    }

    #[test]
    fn variable_rate_source_negotiates_and_keeps_zero_framerates_upstream() {
        use gst::prelude::*;

        gst::init().unwrap();
        if ["vapostproc", "vah264enc", "h264parse"]
            .iter()
            .any(|name| gst::ElementFactory::find(name).is_none())
        {
            eprintln!("skipping synthetic pipeline test: VA-API encoder elements are missing");
            return;
        }

        for dmabuf in [true, false] {
            for encoder_framerate in [0u32, 60] {
                let pipeline = gst::Pipeline::new();
                let make = |name: &str| gst::ElementFactory::make(name).build().unwrap();
                let src = gst::ElementFactory::make("videotestsrc")
                    .property("num-buffers", 5i32)
                    .property("is-live", false)
                    .build()
                    .unwrap();
                // Mirror the portal's caps: variable framerate and a max rate.
                let source_filter = gst::ElementFactory::make("capsfilter")
                    .property(
                        "caps",
                        gst::Caps::from_str(
                            "video/x-raw, format=(string)BGRA, width=(int)1366, \
                             height=(int)768, framerate=(fraction)0/1, \
                             max-framerate=(fraction)[1/1, 60/1]",
                        )
                        .unwrap(),
                    )
                    .build()
                    .unwrap();
                let queue = gst::ElementFactory::make("queue")
                    .property_from_str("leaky", "downstream")
                    .property("max-size-buffers", 2u32)
                    .property("max-size-bytes", 0u32)
                    .property("max-size-time", 0u64)
                    .build()
                    .unwrap();
                let post = make("vapostproc");
                let post_caps_filter = gst::ElementFactory::make("capsfilter")
                    .property("caps", post_converter_caps(dmabuf, None, None))
                    .build()
                    .unwrap();
                let encoder = gst::ElementFactory::make("vah264enc")
                    .property("bitrate", 8000u32)
                    .property("key-int-max", 60u32)
                    .property_from_str("rate-control", "cbr")
                    .property("target-usage", 7u32)
                    .build()
                    .unwrap();
                if encoder_framerate > 0 {
                    attach_encoder_framerate(&encoder, encoder_framerate).unwrap();
                }
                let parse = make("h264parse");
                let sink = gst::ElementFactory::make("fakesink")
                    .property("sync", false)
                    .build()
                    .unwrap();
                let elements = vec![
                    src,
                    source_filter.clone(),
                    queue,
                    post.clone(),
                    post_caps_filter,
                    encoder.clone(),
                    parse,
                    sink,
                ];
                for element in &elements {
                    pipeline.add(element).unwrap();
                }
                gst::Element::link_many(&elements).unwrap();

                pipeline.set_state(gst::State::Playing).unwrap();
                let bus = pipeline.bus().unwrap();
                let message = bus
                    .timed_pop_filtered(
                        Some(gst::ClockTime::from_seconds(5)),
                        &[gst::MessageType::Error, gst::MessageType::Eos],
                    )
                    .expect("synthetic pipeline finished before timeout");
                if let gst::MessageView::Error(error) = message.view() {
                    panic!(
                        "dmabuf={dmabuf} encoder_framerate={encoder_framerate}: {} ({})",
                        error.error(),
                        error.debug().unwrap_or_default()
                    );
                }

                let source_caps = source_filter
                    .static_pad("src")
                    .unwrap()
                    .current_caps()
                    .expect("source caps negotiated")
                    .to_owned();
                let converted_caps = post
                    .static_pad("src")
                    .unwrap()
                    .current_caps()
                    .expect("converted caps negotiated")
                    .to_owned();
                let encoder_caps = encoder
                    .static_pad("sink")
                    .unwrap()
                    .current_caps()
                    .expect("encoder input caps negotiated")
                    .to_owned();

                let source_structure = source_caps.structure(0).unwrap();
                assert_eq!(
                    source_structure.get::<gst::Fraction>("framerate").unwrap(),
                    gst::Fraction::new(0, 1),
                    "{source_caps}"
                );
                assert!(
                    source_structure.value("max-framerate").is_ok(),
                    "{source_caps}"
                );

                let converted_text = converted_caps.to_string();
                assert_eq!(
                    converted_caps
                        .structure(0)
                        .unwrap()
                        .get::<gst::Fraction>("framerate")
                        .unwrap(),
                    gst::Fraction::new(0, 1),
                    "{converted_text}"
                );
                if dmabuf {
                    assert!(
                        converted_caps
                            .features(0)
                            .unwrap()
                            .contains("memory:DMABuf"),
                        "{converted_text}"
                    );
                    assert!(converted_text.contains("format=(string)DMA_DRM"));
                    assert!(converted_text.contains("drm-format=(string)NV12"));
                } else {
                    assert!(
                        converted_caps
                            .features(0)
                            .unwrap()
                            .contains("memory:SystemMemory"),
                        "{converted_text}"
                    );
                    assert!(converted_text.contains("format=(string)NV12"));
                }

                let encoder_text = encoder_caps.to_string();
                let expected = if encoder_framerate > 0 {
                    encoder_framerate
                } else {
                    0
                };
                assert_eq!(
                    encoder_caps
                        .structure(0)
                        .unwrap()
                        .get::<gst::Fraction>("framerate")
                        .unwrap(),
                    gst::Fraction::new(expected as i32, 1),
                    "{encoder_text}"
                );
                assert!(
                    encoder_caps.features(0).unwrap().contains(if dmabuf {
                        "memory:DMABuf"
                    } else {
                        "memory:SystemMemory"
                    }),
                    "{encoder_text}"
                );

                pipeline.set_state(gst::State::Null).unwrap();
            }
        }
    }
}
