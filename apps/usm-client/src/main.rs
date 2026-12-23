use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use clap::{Parser, ValueEnum};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use signal_hook::consts::{SIGINT, SIGTERM};
use socket2::{Domain, Protocol, Socket, Type};
use usm_protocol::{Header, Kind, PushResult, Reassembler, CONTROL_PORT, VIDEO_PORT};

mod videometa;
use videometa::{FrameLayout, LumaStats, Repair};

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
enum SinkMode {
    /// Try DMA-BUF passthrough, fall back to software conversion.
    Auto,
    /// Force `v4l2slh264dec ! waylandsink` (zero copy).
    Direct,
    /// Force `v4l2slh264dec ! videoconvert ! waylandsink`.
    Convert,
    /// Force the GL path.
    Gl,
    /// Decode with the software decoder and discard the pictures.
    Software,
    /// Decode with the hardware decoder and discard the pictures.
    Fake,
}

impl SinkMode {
    fn as_pipeline(self) -> &'static str {
        match self {
            SinkMode::Auto | SinkMode::Direct => "direct",
            SinkMode::Convert => "convert",
            SinkMode::Gl => "gl",
            SinkMode::Software => "software",
            SinkMode::Fake => "fake",
        }
    }
}

#[derive(Parser, Debug)]
#[command(name = "usm-client", about = "USM receiver: receive, decode, display")]
struct Args {
    /// Local UDP address to listen on for video.
    #[arg(long, default_value = "0.0.0.0:47801")]
    listen: SocketAddr,

    /// Sender control address (ip or ip:port). Omit to broadcast a HELLO.
    #[arg(long, value_parser = parse_host)]
    host: Option<SocketAddr>,

    /// Local UDP port for discovery and control messages.
    #[arg(long, default_value_t = CONTROL_PORT)]
    control_port: u16,

    /// Display pipeline variant.
    #[arg(long, value_enum, default_value_t = SinkMode::Auto)]
    sink: SinkMode,

    /// Make the video window fullscreen.
    #[arg(long, default_value_t = true)]
    fullscreen: bool,

    /// V4L2 decoder device (e.g. /dev/video5). Omit to let GStreamer choose.
    #[arg(long)]
    decoder_device: Option<String>,

    /// Seconds between statistics lines.
    #[arg(long, default_value_t = 2)]
    stats_interval: u64,

    /// Minimum gap between two keyframe requests, in milliseconds.
    #[arg(long, default_value_t = 250)]
    keyframe_interval_ms: u64,

    /// Development aid: reassemble and measure, but do not decode or display.
    #[arg(long)]
    dry_run: bool,
}

/// Per-stage counters. A frame that is decoded is not necessarily converted,
/// and a frame that is converted is not necessarily shown, so each stage gets
/// its own counter; comparing them tells where the picture is lost.
#[derive(Default)]
struct PipelineStats {
    /// Buffers leaving the decoder.
    decoded: AtomicU64,
    /// Buffers leaving `videoconvert` (only present on the convert path).
    converted: AtomicU64,
    /// Buffers arriving at the final sink.
    displayed: AtomicU64,
    /// Keyframe requests sent because a frame was missing.
    keyframe_requests: AtomicU64,
    /// Complete keyframes that arrived from the network.
    keyframes: AtomicU64,
    /// Frames pushed downstream with `DISCONT` after a gap.
    disconts: AtomicU64,
    /// Frames `appsrc` refused (pipeline shutting down or flushing).
    push_failed: AtomicU64,
    /// Decoded buffers whose video metadata had to be repaired.
    repaired: AtomicU64,
    /// Repairs that could not be applied.
    repair_failed: AtomicU64,
    /// Sampled frames that were uniformly black.
    black_frames: AtomicU64,
    /// Most recent luma sample of the decoder output.
    last_luma: Mutex<Option<LumaStats>>,
    /// Most recent luma sample after `videoconvert`.
    last_converted_luma: Mutex<Option<LumaStats>>,
}

impl PipelineStats {
    fn reset_interval(&self) {
        self.decoded.store(0, Ordering::Relaxed);
        self.converted.store(0, Ordering::Relaxed);
        self.displayed.store(0, Ordering::Relaxed);
        self.keyframe_requests.store(0, Ordering::Relaxed);
        self.keyframes.store(0, Ordering::Relaxed);
        self.disconts.store(0, Ordering::Relaxed);
        self.push_failed.store(0, Ordering::Relaxed);
        self.repaired.store(0, Ordering::Relaxed);
        self.repair_failed.store(0, Ordering::Relaxed);
        self.black_frames.store(0, Ordering::Relaxed);
    }
}

struct Receiver {
    pipeline: gst::Pipeline,
    appsrc: gst_app::AppSrc,
    stats: Arc<PipelineStats>,
    has_converter: bool,
    mode: &'static str,
    /// Final sink, used to read its presentation statistics.
    sink: gst::Element,
    stopped: AtomicBool,
}

impl Receiver {
    fn build(mode: &'static str, args: &Args) -> Result<Self> {
        let pipeline = gst::Pipeline::new();

        let appsrc = gst_app::AppSrc::builder()
            .is_live(true)
            .format(gst::Format::Time)
            .stream_type(gst_app::AppStreamType::Stream)
            .max_bytes(8 * 1024 * 1024)
            .block(false)
            .leaky_type(gst_app::AppLeakyType::Downstream)
            .build();
        appsrc.set_caps(Some(
            &gst::Caps::builder("video/x-h264")
                .field("stream-format", "byte-stream")
                .field("alignment", "au")
                .build(),
        ));

        let parse = gst::ElementFactory::make("h264parse").build()?;
        let decoder = if mode == "software" {
            gst::ElementFactory::make("openh264dec").build()?
        } else {
            gst::ElementFactory::make("v4l2slh264dec").build()?
        };
        if let Some(device) = &args.decoder_device {
            if decoder.find_property("device").is_some() {
                decoder.set_property("device", device);
            } else {
                eprintln!(
                    "usm-client: v4l2slh264dec has no 'device' property; \
                     ignoring --decoder-device"
                );
            }
        }

        let mut elements: Vec<gst::Element> = vec![appsrc.clone().upcast(), parse, decoder];

        match mode {
            "direct" => {
                elements.push(
                    gst::ElementFactory::make("waylandsink")
                        .property("sync", false)
                        .property("qos", false)
                        .property("fullscreen", args.fullscreen)
                        .build()?,
                );
            }
            "convert" => {
                elements.push(gst::ElementFactory::make("videoconvert").build()?);
                elements.push(
                    gst::ElementFactory::make("waylandsink")
                        .property("sync", false)
                        .property("qos", false)
                        .property("fullscreen", args.fullscreen)
                        .build()?,
                );
            }
            "gl" => {
                elements.push(gst::ElementFactory::make("glupload").build()?);
                elements.push(gst::ElementFactory::make("glcolorconvert").build()?);
                elements.push(
                    gst::ElementFactory::make("glimagesink")
                        .property("sync", false)
                        .build()?,
                );
            }
            // Decode only, no display: lets the receive path be validated on
            // a machine without a usable MM21 sink.
            "software" | "fake" => {
                elements.push(
                    gst::ElementFactory::make("fakesink")
                        .property("sync", false)
                        .build()?,
                );
            }
            other => return Err(anyhow!("unknown sink mode {other}")),
        }

        for element in &elements {
            pipeline.add(element)?;
        }
        gst::Element::link_many(&elements)?;

        let sink = elements.last().unwrap().clone();
        let stats = Arc::new(PipelineStats::default());

        // The decoder's src pad is where the stale GstVideoMeta first appears.
        // Inspect and repair it before videoconvert/waylandsink maps the buffer.
        if let Some(pad) = elements[2].static_pad("src") {
            attach_decoder_probe(&pad, Arc::clone(&stats));
        }

        let has_converter = mode == "convert";
        if has_converter {
            if let Some(pad) = elements[3].static_pad("src") {
                let counter = Arc::clone(&stats);
                pad.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
                    let count = counter.converted.fetch_add(1, Ordering::Relaxed) + 1;
                    if count % 30 == 1 {
                        if let Some(buffer) = info.buffer() {
                            let layout =
                                pad.current_caps().as_ref().and_then(FrameLayout::from_caps);
                            if let Some(luma) = videometa::luma_stats(buffer, layout.as_ref(), 4096)
                            {
                                *counter.last_converted_luma.lock().unwrap() = Some(luma);
                            }
                        }
                    }
                    gst::PadProbeReturn::Ok
                });
            }
        }

        if let Some(pad) = sink.static_pad("sink") {
            let counter = Arc::clone(&stats);
            pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                counter.displayed.fetch_add(1, Ordering::Relaxed);
                gst::PadProbeReturn::Ok
            });
        }

        Ok(Self {
            pipeline,
            appsrc,
            stats,
            has_converter,
            mode,
            sink,
            stopped: AtomicBool::new(false),
        })
    }

    fn start(&self) -> Result<()> {
        self.pipeline.set_state(gst::State::Playing)?;
        Ok(())
    }

    /// Transition the pipeline to NULL and wait for the transition to finish.
    /// Idempotent: explicit fallback teardown and `Drop` may both call it.
    fn stop(&self) {
        if self.stopped.swap(true, Ordering::AcqRel) {
            return;
        }
        if let Err(err) = self.pipeline.set_state(gst::State::Null) {
            eprintln!("usm-client: could not stop pipeline: {err}");
        }
        let (result, current, pending) = self.pipeline.state(Some(gst::ClockTime::from_seconds(5)));
        if current != gst::State::Null || result.is_err() {
            eprintln!(
                "usm-client: pipeline did not reach NULL \
                 (state {current:?}, pending {pending:?}, result {result:?})"
            );
        }
    }

    /// Return a pipeline error message, if one is waiting on the bus.
    fn poll_error(&self) -> Option<PipelineError> {
        let bus = self.pipeline.bus()?;
        let msg = bus.pop_filtered(&[gst::MessageType::Error])?;
        classify_bus_message(&msg)
    }

    /// `waylandsink` reports what it actually rendered and dropped. A pad
    /// probe only proves that a buffer reached the element, not that the
    /// compositor presented it.
    fn sink_rendered(&self) -> Option<(u64, u64)> {
        self.sink.find_property("stats")?;
        let stats = self.sink.property::<gst::Structure>("stats");
        let rendered = stats.get::<u64>("rendered").ok()?;
        let dropped = stats.get::<u64>("dropped").ok()?;
        Some((rendered, dropped))
    }

    /// Bytes currently queued inside `appsrc`. A non-zero long-lived value
    /// means the decoder is falling behind.
    fn appsrc_level(&self) -> u64 {
        if self.appsrc.find_property("current-level-bytes").is_some() {
            self.appsrc.property::<u64>("current-level-bytes")
        } else {
            0
        }
    }

    /// Number of encoded frames currently queued inside `appsrc`.
    fn appsrc_buffers(&self) -> u64 {
        if self.appsrc.find_property("current-level-buffers").is_some() {
            self.appsrc.property::<u64>("current-level-buffers")
        } else {
            0
        }
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        self.stop();
    }
}

/// `waylandsink` reports a closed output window as a pipeline error. For the
/// receiver that is an intentional user action, not a streaming failure.
const WINDOW_CLOSED_ERROR: &str = "Output window was closed";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PipelineErrorKind {
    WindowClosed,
    Fatal,
}

#[derive(Debug)]
struct PipelineError {
    kind: PipelineErrorKind,
    message: String,
}

fn is_window_closed_message(message: &str) -> bool {
    message.trim() == WINDOW_CLOSED_ERROR
}

fn classify_bus_message(msg: &gst::Message) -> Option<PipelineError> {
    let gst::MessageView::Error(err) = msg.view() else {
        return None;
    };
    let text = err.error().message().to_string();
    let kind = if is_window_closed_message(&text) {
        PipelineErrorKind::WindowClosed
    } else {
        PipelineErrorKind::Fatal
    };
    let message = match err.debug() {
        Some(debug) if !debug.is_empty() => format!("{text} ({debug})"),
        _ => text,
    };
    Some(PipelineError { kind, message })
}

/// Accumulate inter-arrival or processing durations for one report interval.
#[derive(Default)]
struct Timing {
    last: Option<Instant>,
    sum_us: u64,
    min_us: u64,
    max_us: u64,
    samples: u64,
}

impl Timing {
    fn tick(&mut self, now: Instant) {
        if let Some(last) = self.last {
            self.add(now.duration_since(last));
        }
        self.last = Some(now);
    }

    fn add(&mut self, value: Duration) {
        let us = value.as_micros() as u64;
        self.sum_us += us;
        self.samples += 1;
        if self.min_us == 0 || us < self.min_us {
            self.min_us = us;
        }
        if us > self.max_us {
            self.max_us = us;
        }
    }

    /// Return `avg/min/max` in milliseconds and reset the interval counters.
    fn take(&mut self) -> Option<(f64, f64, f64)> {
        if self.samples == 0 {
            return None;
        }
        let avg = self.sum_us as f64 / self.samples as f64 / 1000.0;
        let out = Some((
            avg,
            self.min_us as f64 / 1000.0,
            self.max_us as f64 / 1000.0,
        ));
        self.sum_us = 0;
        self.min_us = 0;
        self.max_us = 0;
        self.samples = 0;
        out
    }
}

/// Inspect every decoded buffer: repair broken `GstVideoMeta`, count decoded
/// frames, and sample the luma plane so a black picture is visible in the logs.
fn attach_decoder_probe(pad: &gst::Pad, stats: Arc<PipelineStats>) {
    let cache: Mutex<Option<(String, Option<FrameLayout>)>> = Mutex::new(None);
    let logged_repair = AtomicBool::new(false);
    let logged_failure = AtomicBool::new(false);
    let logged_black = AtomicBool::new(false);
    let logged_luma = AtomicBool::new(false);

    pad.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
        let caps = pad.current_caps();
        let caps_string = caps
            .as_ref()
            .map(|caps| caps.to_string())
            .unwrap_or_default();
        let (layout, changed) = {
            let mut cache = cache.lock().unwrap();
            let changed = cache
                .as_ref()
                .map(|(cached, _)| cached != &caps_string)
                .unwrap_or(true);
            if changed {
                let layout = caps.as_ref().and_then(FrameLayout::from_caps);
                match &layout {
                    Some(layout) => {
                        eprintln!(
                            "usm-client: decoder output {caps_string}\n           layout: {}",
                            layout.describe()
                        );
                    }
                    None => {
                        eprintln!("usm-client: decoder output {caps_string} (no raw video layout)")
                    }
                }
                *cache = Some((caps_string, layout.clone()));
            }
            (
                cache.as_ref().and_then(|(_, layout)| layout.clone()),
                changed,
            )
        };

        let Some(buffer) = info.buffer_mut() else {
            return gst::PadProbeReturn::Ok;
        };
        if changed {
            if let Some(meta) = videometa::describe_meta(buffer) {
                eprintln!("           metadata: {}", meta.describe());
            }
        }
        let decoded = stats.decoded.fetch_add(1, Ordering::Relaxed) + 1;

        if let Some(layout) = layout.as_ref() {
            if layout.is_mediatek_tiled() {
                match videometa::repair_meta(buffer, layout) {
                    Repair::Unchanged => {}
                    Repair::Added => {
                        stats.repaired.fetch_add(1, Ordering::Relaxed);
                        if !logged_repair.swap(true, Ordering::Relaxed) {
                            eprintln!(
                                "usm-client: added missing video metadata: {}",
                                layout.describe()
                            );
                        }
                    }
                    Repair::Replaced { was } => {
                        stats.repaired.fetch_add(1, Ordering::Relaxed);
                        if !logged_repair.swap(true, Ordering::Relaxed) {
                            eprintln!(
                                "usm-client: repaired decoder metadata: was {}x{}, now {}x{} \
                                 with the driver's padded layout {}",
                                was.0,
                                was.1,
                                layout.width,
                                layout.height,
                                layout.describe()
                            );
                        }
                    }
                    Repair::Failed(err) => {
                        stats.repair_failed.fetch_add(1, Ordering::Relaxed);
                        if !logged_failure.swap(true, Ordering::Relaxed) {
                            eprintln!(
                                "usm-client: could not repair decoder metadata: {err} \
                                 (the picture will stay black)"
                            );
                        }
                    }
                }
            }
        }

        // Sampling every 30th frame (twice a second at 60 fps) is enough to
        // tell a real picture from a black or never-decoded one.
        if decoded % 30 == 1 {
            match videometa::luma_stats(buffer, layout.as_ref(), 4096) {
                Some(luma) => {
                    if luma.is_black() {
                        stats.black_frames.fetch_add(1, Ordering::Relaxed);
                        if !logged_black.swap(true, Ordering::Relaxed) {
                            eprintln!(
                                "usm-client: decoded luma is uniformly zero — \
                                 the decoder is producing black pictures"
                            );
                        }
                    }
                    *stats.last_luma.lock().unwrap() = Some(luma);
                }
                None => {
                    if !logged_luma.swap(true, Ordering::Relaxed) {
                        eprintln!(
                            "usm-client: could not sample decoded luma \
                             (no video metadata or the buffer cannot be mapped)"
                        );
                    }
                }
            }
        }

        gst::PadProbeReturn::Ok
    });
}

fn main() -> Result<()> {
    let args = Args::parse();
    gst::init().context("GStreamer initialisation failed")?;

    if !args.dry_run && args.sink != SinkMode::Software {
        require_element(
            "v4l2slh264dec",
            "the stateless V4L2 H.264 decoder is missing — install 'gst-plugins-bad' \
             (it provides the v4l2codecs plugin) on the Chromebook",
        )?;
    }
    if let Some(device) = &args.decoder_device {
        if !std::path::Path::new(device).exists() {
            eprintln!("usm-client: warning: decoder device {device} does not exist");
        }
    }

    // Video and control use separate sockets: the sender binds the control
    // port for discovery, the receiver binds the video port for the stream.
    let (video, video_bufs) = make_socket(args.listen, false)?;
    let (control, _control_bufs) = make_socket(
        SocketAddr::from((Ipv4Addr::UNSPECIFIED, args.control_port)),
        true,
    )?;
    eprintln!(
        "usm-client: UDP recv buffer {} KiB (requested 8192 KiB; the kernel \
         cap is net.core.rmem_max)",
        video_bufs.recv / 1024
    );

    let have_video = Arc::new(AtomicBool::new(false));
    let host_addr: Arc<Mutex<Option<SocketAddr>>> = Arc::new(Mutex::new(None));
    let shutdown = Arc::new(AtomicBool::new(false));
    for signal in [SIGINT, SIGTERM] {
        signal_hook::flag::register(signal, Arc::clone(&shutdown))
            .with_context(|| format!("could not install handler for signal {signal}"))?;
    }

    let mut workers = Workers::spawn(
        Arc::clone(&control),
        args.host,
        args.control_port,
        Arc::clone(&have_video),
        Arc::clone(&host_addr),
        Arc::clone(&shutdown),
    )?;

    let mut receiver = if args.dry_run {
        None
    } else {
        let receiver = Receiver::build(args.sink.as_pipeline(), &args)?;
        receiver.start()?;
        eprintln!(
            "usm-client: sink mode '{}', listening for video on {}",
            receiver.mode, args.listen
        );
        Some(receiver)
    };

    let mut reassembler = Reassembler::new();
    let mut datagram = vec![0u8; 2048];
    let mut last_pushed: Option<u32> = None;
    let mut last_video = Instant::now();
    let mut last_keyframe_request = Instant::now() - Duration::from_secs(10);
    let mut report_at = Instant::now();
    let mut report_frames: u64 = 0;
    let mut report_bytes: u64 = 0;
    let started = Instant::now();
    let mut latency_min: Option<f64> = None;
    let mut latency_max = 0.0f64;
    let mut latency_sum = 0.0f64;
    let mut latency_samples: u64 = 0;
    // Inter-arrival time of complete frames and time spent inside
    // `appsrc.push_buffer`, both reset at each report.
    let mut frame_timing = Timing::default();
    let mut push_timing = Timing::default();
    // `waylandsink` reports cumulative rendered/dropped counts; keep the
    // previous totals to turn them into per-interval rates.
    let mut last_rendered: u64 = 0;
    let mut last_sink_dropped: u64 = 0;

    loop {
        if shutdown.load(Ordering::Relaxed) {
            eprintln!("usm-client: shutting down");
            break;
        }

        // A sink that cannot handle the decoder's output format only fails
        // once real data arrives, so the fallback has to happen here.
        if let Some(error) = receiver.as_ref().and_then(|r| r.poll_error()) {
            match error.kind {
                PipelineErrorKind::WindowClosed => {
                    eprintln!("usm-client: display window closed, shutting down");
                    break;
                }
                PipelineErrorKind::Fatal => {
                    eprintln!("usm-client: pipeline error: {}", error.message);
                    let fallback = if receiver.as_ref().map(|r| r.mode) == Some("direct") {
                        Some("convert")
                    } else {
                        None
                    };
                    match fallback {
                        Some(mode) => {
                            eprintln!("usm-client: retrying with the '{mode}' display path");
                            if let Some(old) = receiver.as_ref() {
                                old.stop();
                            }
                            let next = Receiver::build(mode, &args)?;
                            next.start()?;
                            receiver = Some(next);
                            last_pushed = None;
                            // A new sink starts its own cumulative counters.
                            last_rendered = 0;
                            last_sink_dropped = 0;
                        }
                        None => {
                            if let Some(host) = *host_addr.lock().unwrap() {
                                send_bye(&control, host);
                            }
                            return Err(anyhow!("pipeline failed: {}", error.message));
                        }
                    }
                }
            }
        }

        match video.recv_from(&mut datagram) {
            Ok((n, from)) => {
                // The video packets reveal the sender even if its HELLO-ACK
                // was missed (blocked broadcast, firewall). The control port
                // is assumed to be the default until the ACK corrects it.
                {
                    let mut slot = host_addr.lock().unwrap();
                    if slot.is_none() {
                        *slot = Some(SocketAddr::new(from.ip(), CONTROL_PORT));
                    }
                }
                match reassembler.push(&datagram[..n]) {
                    PushResult::Complete => {
                        let meta = reassembler.meta().unwrap();
                        frame_timing.tick(Instant::now());
                        let gap = last_pushed
                            .map(|id| id.wrapping_add(1) != meta.frame_id)
                            .unwrap_or(false);

                        if gap
                            && last_keyframe_request.elapsed()
                                > Duration::from_millis(args.keyframe_interval_ms)
                        {
                            if let Some(host) = *host_addr.lock().unwrap() {
                                request_keyframe(&control, host);
                                last_keyframe_request = Instant::now();
                                if let Some(receiver) = receiver.as_ref() {
                                    receiver
                                        .stats
                                        .keyframe_requests
                                        .fetch_add(1, Ordering::Relaxed);
                                }
                            }
                        }

                        if let Some(receiver) = receiver.as_ref() {
                            if meta.keyframe {
                                receiver.stats.keyframes.fetch_add(1, Ordering::Relaxed);
                            }
                            let push_start = Instant::now();
                            let pushed = push_frame(
                                &receiver.appsrc,
                                reassembler.frame(),
                                gap,
                                started.elapsed(),
                            );
                            push_timing.add(push_start.elapsed());
                            if gap {
                                receiver.stats.disconts.fetch_add(1, Ordering::Relaxed);
                            }
                            if !pushed {
                                receiver.stats.push_failed.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        last_pushed = Some(meta.frame_id);
                        reassembler.recycle();

                        report_frames += 1;
                        report_bytes += meta.size as u64;
                        have_video.store(true, Ordering::Relaxed);
                        last_video = Instant::now();

                        // Transport latency: sender wall clock -> arrival.
                        // Only meaningful when both clocks are synchronised.
                        let now = unix_us();
                        if meta.timestamp_us > 0 && now > meta.timestamp_us {
                            let ms = (now - meta.timestamp_us) as f64 / 1000.0;
                            if ms < 10_000.0 {
                                if latency_min.is_none() || ms < latency_min.unwrap() {
                                    latency_min = Some(ms);
                                }
                                if ms > latency_max {
                                    latency_max = ms;
                                }
                                latency_sum += ms;
                                latency_samples += 1;
                            }
                        }
                    }
                    PushResult::Control(h) => {
                        if h.kind == Kind::HelloAck {
                            eprintln!("usm-client: sender acknowledged HELLO");
                        }
                    }
                    PushResult::Malformed | PushResult::Late => {}
                    PushResult::Incomplete => {
                        last_video = Instant::now();
                    }
                }
            }
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) => {}
            Err(err) => return Err(err.into()),
        }

        if last_video.elapsed() > Duration::from_secs(3) {
            have_video.store(false, Ordering::Relaxed);
        }

        if report_at.elapsed() >= Duration::from_secs(args.stats_interval.max(1)) {
            let secs = report_at.elapsed().as_secs_f64();
            let s = &reassembler.stats;
            let latency = if latency_samples > 0 {
                format!(
                    "transport {:.1} ms (min {:.1}, max {:.1})",
                    latency_sum / latency_samples as f64,
                    latency_min.unwrap_or(0.0),
                    latency_max
                )
            } else {
                "transport n/a".to_string()
            };
            let frame_gap = match frame_timing.take() {
                Some((avg, min, max)) => format!("frame gap {avg:.1}/{min:.1}/{max:.1} ms"),
                None => "frame gap n/a".to_string(),
            };
            let push_time = match push_timing.take() {
                Some((avg, min, max)) => format!("push {avg:.2}/{min:.2}/{max:.2} ms"),
                None => "push n/a".to_string(),
            };

            let sink_counts = receiver
                .as_ref()
                .and_then(|receiver| receiver.sink_rendered());
            let (
                decoded,
                converted,
                displayed,
                kf_requests,
                keyframes,
                disconts,
                push_failed,
                repaired,
                failed,
                black,
                luma,
                converted_luma,
                queue_bytes,
                queue_buffers,
                rendered_delta,
                sink_dropped_delta,
            ) = receiver
                .as_ref()
                .map(|receiver| {
                    let rendered_delta =
                        sink_counts.map(|(rendered, _)| rendered.saturating_sub(last_rendered));
                    let sink_dropped_delta =
                        sink_counts.map(|(_, dropped)| dropped.saturating_sub(last_sink_dropped));
                    (
                        receiver.stats.decoded.load(Ordering::Relaxed),
                        receiver
                            .has_converter
                            .then(|| receiver.stats.converted.load(Ordering::Relaxed)),
                        receiver.stats.displayed.load(Ordering::Relaxed),
                        receiver.stats.keyframe_requests.load(Ordering::Relaxed),
                        receiver.stats.keyframes.load(Ordering::Relaxed),
                        receiver.stats.disconts.load(Ordering::Relaxed),
                        receiver.stats.push_failed.load(Ordering::Relaxed),
                        receiver.stats.repaired.load(Ordering::Relaxed),
                        receiver.stats.repair_failed.load(Ordering::Relaxed),
                        receiver.stats.black_frames.load(Ordering::Relaxed),
                        *receiver.stats.last_luma.lock().unwrap(),
                        *receiver.stats.last_converted_luma.lock().unwrap(),
                        receiver.appsrc_level(),
                        receiver.appsrc_buffers(),
                        rendered_delta,
                        sink_dropped_delta,
                    )
                })
                .unwrap_or((
                    0, None, 0, 0, 0, 0, 0, 0, 0, 0, None, None, 0, 0, None, None,
                ));

            if let Some((rendered, dropped)) = sink_counts {
                // Keep the cumulative totals for the next interval.
                last_rendered = rendered;
                last_sink_dropped = dropped;
            }

            let have_converted = converted.unwrap_or(0) > 0;
            let converted = match converted {
                Some(count) => format!("{:.1} conv", count as f64 / secs),
                None => "conv n/a".to_string(),
            };
            let rendered = match rendered_delta {
                Some(count) => format!("{:.1} rendered", count as f64 / secs),
                None => "rendered n/a".to_string(),
            };
            let sink_dropped = match sink_dropped_delta {
                Some(count) => format!("{:.1} sink-dropped", count as f64 / secs),
                None => "sink-dropped n/a".to_string(),
            };
            let meta = if repaired > 0 || failed > 0 {
                format!(", meta repairs {repaired}, failures {failed}")
            } else {
                String::new()
            };
            let luma = match luma {
                Some(luma) if decoded > 0 => format!(
                    ", decoded luma {:.1}/255 (min {}, max {}){}",
                    luma.mean,
                    luma.min,
                    luma.max,
                    if luma.is_black() { " (BLACK)" } else { "" }
                ),
                _ => String::new(),
            };
            let converted_luma = match converted_luma {
                Some(luma) if have_converted => format!(
                    ", converted luma {:.1}/255 (max {}){}",
                    luma.mean,
                    luma.max,
                    if luma.is_black() { " (BLACK)" } else { "" }
                ),
                _ => String::new(),
            };
            let black = if black > 0 {
                format!(", black samples {black}")
            } else {
                String::new()
            };

            eprintln!(
                "usm-client: {:.1} fps in {:.2} Mbit/s, {:.1} dec, {}, {:.1} submitted, \
                 {}, {}, kf {}/{} req, lost {}, late {}, dup {}, bad {}, disc {}, push-fail {}",
                report_frames as f64 / secs,
                report_bytes as f64 * 8.0 / secs / 1e6,
                decoded as f64 / secs,
                converted,
                displayed as f64 / secs,
                rendered,
                sink_dropped,
                keyframes,
                kf_requests,
                s.frames_dropped,
                s.late_packets,
                s.duplicate_packets,
                s.malformed_packets,
                disconts,
                push_failed
            );
            eprintln!(
                "usm-client: {}, {}, appsrc {} bufs {:.1} KiB, {}{}{}{}{}",
                frame_gap,
                push_time,
                queue_buffers,
                queue_bytes as f64 / 1024.0,
                latency,
                meta,
                luma,
                converted_luma,
                black
            );
            if let Some(receiver) = receiver.as_ref() {
                receiver.stats.reset_interval();
            }
            report_at = Instant::now();
            report_frames = 0;
            report_bytes = 0;
            latency_min = None;
            latency_max = 0.0;
            latency_sum = 0.0;
            latency_samples = 0;
        }
    }

    if let Some(receiver) = receiver.as_ref() {
        receiver.stop();
    }
    drop(receiver);
    workers.stop_and_join();
    if let Some(host) = *host_addr.lock().unwrap() {
        send_bye(&control, host);
    }
    Ok(())
}

/// Accepts `ip` or `ip:port`; a missing port means the default control port.
fn parse_host(text: &str) -> Result<SocketAddr, String> {
    if let Ok(addr) = text.parse::<SocketAddr>() {
        return Ok(if addr.port() == 0 {
            SocketAddr::new(addr.ip(), CONTROL_PORT)
        } else {
            addr
        });
    }
    let ip: std::net::IpAddr = text
        .parse()
        .map_err(|_| format!("'{text}' is not an IP address or ip:port"))?;
    Ok(SocketAddr::new(ip, CONTROL_PORT))
}

fn require_element(name: &str, hint: &str) -> Result<()> {
    if gst::ElementFactory::find(name).is_some() {
        Ok(())
    } else {
        Err(anyhow!("GStreamer element '{name}' not found — {hint}"))
    }
}

fn make_socket(addr: SocketAddr, broadcast: bool) -> Result<(Arc<UdpSocket>, SocketBuffers)> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    socket.set_recv_buffer_size(8 * 1024 * 1024)?;
    socket.set_send_buffer_size(1024 * 1024)?;
    if broadcast {
        socket.set_broadcast(true)?;
    }
    socket.bind(&addr.into())?;
    socket.set_read_timeout(Some(Duration::from_millis(200)))?;
    let buffers = SocketBuffers {
        recv: socket.recv_buffer_size().unwrap_or(0),
        send: socket.send_buffer_size().unwrap_or(0),
    };
    Ok((Arc::new(socket.into()), buffers))
}

struct SocketBuffers {
    recv: usize,
    #[allow(dead_code)]
    send: usize,
}

/// Owns the discovery and control threads, and stops and joins them before
/// the receiver exits (including on early error returns).
struct Workers {
    stop: Arc<AtomicBool>,
    handles: Vec<JoinHandle<()>>,
}

impl Workers {
    fn spawn(
        socket: Arc<UdpSocket>,
        host: Option<SocketAddr>,
        control_port: u16,
        have_video: Arc<AtomicBool>,
        host_addr: Arc<Mutex<Option<SocketAddr>>>,
        stop: Arc<AtomicBool>,
    ) -> Result<Self> {
        let mut workers = Self {
            stop: Arc::clone(&stop),
            handles: Vec::new(),
        };
        workers.handles.push(spawn_hello(
            Arc::clone(&socket),
            host,
            control_port,
            have_video,
            Arc::clone(&stop),
        )?);
        workers
            .handles
            .push(spawn_control(socket, host_addr, stop)?);
        Ok(workers)
    }

    fn stop_and_join(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for handle in self.handles.drain(..) {
            if handle.join().is_err() {
                eprintln!("usm-client: worker thread panicked");
            }
        }
    }
}

impl Drop for Workers {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

/// Broadcast a HELLO once a second until video starts flowing, so the sender
/// learns where to send the stream.
fn spawn_hello(
    socket: Arc<UdpSocket>,
    host: Option<SocketAddr>,
    control_port: u16,
    have_video: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
) -> Result<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("usm-hello".into())
        .spawn(move || {
            let target =
                host.unwrap_or_else(|| SocketAddr::from((Ipv4Addr::BROADCAST, control_port)));
            let packet = Header::control(Kind::Hello, 0).encode();
            loop {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                if !have_video.load(Ordering::Relaxed) && socket.send_to(&packet, target).is_err() {
                    eprintln!("usm-client: could not send HELLO to {target}: no route?");
                }
                // Sleep in short slices so Ctrl+C/shutdown does not wait a
                // full second for this thread to notice the stop flag.
                let deadline = Instant::now() + Duration::from_secs(1);
                while !stop.load(Ordering::Relaxed) {
                    let now = Instant::now();
                    if now >= deadline {
                        break;
                    }
                    std::thread::sleep((deadline - now).min(Duration::from_millis(50)));
                }
            }
        })
        .context("could not spawn HELLO thread")
}

/// Watch the control socket for the sender's HELLO-ACK. Its source address
/// is the sender, and is the address keyframe requests have to go to.
fn spawn_control(
    socket: Arc<UdpSocket>,
    host_addr: Arc<Mutex<Option<SocketAddr>>>,
    stop: Arc<AtomicBool>,
) -> Result<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("usm-control".into())
        .spawn(move || {
            let mut buf = [0u8; 512];
            loop {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let (n, from) = match socket.recv_from(&mut buf) {
                    Ok(value) => value,
                    Err(err)
                        if matches!(
                            err.kind(),
                            std::io::ErrorKind::WouldBlock
                                | std::io::ErrorKind::TimedOut
                                | std::io::ErrorKind::Interrupted
                        ) =>
                    {
                        continue
                    }
                    Err(err) => {
                        eprintln!("usm-client: control socket receive failed: {err}");
                        break;
                    }
                };
                let Some(h) = Header::decode(&buf[..n]) else {
                    continue;
                };
                if h.kind == Kind::HelloAck {
                    let mut slot = host_addr.lock().unwrap();
                    if *slot != Some(from) {
                        eprintln!("usm-client: sender at {from} acknowledged HELLO");
                    }
                    *slot = Some(from);
                }
            }
        })
        .context("could not spawn control thread")
}

fn request_keyframe(socket: &UdpSocket, target: SocketAddr) {
    let packet = Header::control(Kind::KeyframeRequest, 0).encode();
    let _ = socket.send_to(&packet, target);
}

fn send_bye(socket: &UdpSocket, target: SocketAddr) {
    let packet = Header::control(Kind::Bye, 0).encode();
    let _ = socket.send_to(&packet, target);
}

/// Microseconds since the Unix epoch.
fn unix_us() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}

/// Push one complete frame into the decoder. Returns `false` if `appsrc`
/// rejected it. Failures are reported but do not stop the receiver: the next
/// frame may well succeed.
fn push_frame(appsrc: &gst_app::AppSrc, data: &[u8], discont: bool, elapsed: Duration) -> bool {
    let Ok(mut buffer) = gst::Buffer::with_size(data.len()) else {
        return false;
    };
    {
        let Some(buf) = buffer.get_mut() else {
            return false;
        };
        let Ok(mut map) = buf.map_writable() else {
            return false;
        };
        map.copy_from_slice(data);
    }
    {
        let Some(buf) = buffer.get_mut() else {
            return false;
        };
        buf.set_pts(Some(gst::ClockTime::from_useconds(
            elapsed.as_micros() as u64
        )));
        if discont {
            buf.set_flags(gst::BufferFlags::DISCONT);
        }
    }
    match appsrc.push_buffer(buffer) {
        Ok(_) => true,
        Err(err) => {
            eprintln!("usm-client: could not push frame: {err}");
            false
        }
    }
}

/// The default video port, exported for the documentation and tests.
#[allow(dead_code)]
const DEFAULT_VIDEO_PORT: u16 = VIDEO_PORT;

#[cfg(test)]
mod pipeline_tests {
    use super::*;
    use gstreamer_video as gst_video;

    /// Feed `videoconvert` a frame whose metadata claims 64x64, exactly like
    /// the MT8189 decoder does, and check that the src-pad probe repairs it
    /// before the converter maps the buffer.
    #[test]
    fn decoder_probe_repairs_a_stale_meta_and_forwards_pixels() {
        gst::init().unwrap();

        let pipeline = gst::Pipeline::new();
        let appsrc = gst_app::AppSrc::builder()
            .is_live(true)
            .format(gst::Format::Time)
            .build();
        let caps = gst::Caps::builder("video/x-raw")
            .field("format", "NV12_16L32S")
            .field("width", 1366i32)
            .field("height", 768i32)
            .field("framerate", gst::Fraction::new(60, 1))
            .build();
        appsrc.set_caps(Some(&caps));
        let convert = gst::ElementFactory::make("videoconvert").build().unwrap();
        let sink = gst::ElementFactory::make("fakesink")
            .property("sync", false)
            .build()
            .unwrap();

        let elements: Vec<gst::Element> = vec![appsrc.clone().upcast(), convert, sink.clone()];
        pipeline.add_many(&elements).unwrap();
        gst::Element::link_many(&elements).unwrap();

        let stats = Arc::new(PipelineStats::default());
        attach_decoder_probe(&appsrc.static_pad("src").unwrap(), Arc::clone(&stats));
        let counter = Arc::clone(&stats);
        sink.static_pad("sink")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                counter.displayed.fetch_add(1, Ordering::Relaxed);
                gst::PadProbeReturn::Ok
            });

        pipeline.set_state(gst::State::Playing).unwrap();

        let layout = FrameLayout::from_caps(&caps).unwrap();
        let mut buffer = gst::Buffer::with_size(layout.size).unwrap();
        {
            let mut map = buffer.get_mut().unwrap().map_writable().unwrap();
            for (index, byte) in map.iter_mut().enumerate() {
                *byte = ((index / 977) % 256) as u8;
            }
        }
        {
            let buffer = buffer.get_mut().unwrap();
            gst_video::VideoMeta::add_full(
                buffer,
                gst_video::VideoFrameFlags::empty(),
                gst_video::VideoFormat::Nv1216l32s,
                64,
                64,
                &[0, 65536],
                &[131076, 131076],
            )
            .unwrap();
        }
        appsrc.push_buffer(buffer).unwrap();
        std::thread::sleep(Duration::from_millis(500));

        assert_eq!(stats.decoded.load(Ordering::Relaxed), 1);
        assert_eq!(stats.repaired.load(Ordering::Relaxed), 1);
        assert_eq!(stats.repair_failed.load(Ordering::Relaxed), 0);
        assert_eq!(stats.displayed.load(Ordering::Relaxed), 1);
        let luma = (*stats.last_luma.lock().unwrap()).expect("luma sample");
        assert!(luma.max > 0, "the repaired frame must not be black");

        pipeline.set_state(gst::State::Null).unwrap();
    }

    #[test]
    fn window_close_is_classified_as_normal_exit_but_other_errors_are_fatal() {
        gst::init().unwrap();

        let closed = gst::message::Error::new(gst::CoreError::StateChange, WINDOW_CLOSED_ERROR);
        let err = classify_bus_message(&closed).expect("error message classified");
        assert_eq!(err.kind, PipelineErrorKind::WindowClosed);
        assert_eq!(err.message, WINDOW_CLOSED_ERROR);

        let fatal = gst::message::Error::new(gst::CoreError::StateChange, "decoder failed");
        let err = classify_bus_message(&fatal).expect("error message classified");
        assert_eq!(err.kind, PipelineErrorKind::Fatal);
        assert!(err.message.contains("decoder failed"));
    }

    #[test]
    fn receiver_stop_reaches_null_once_and_is_idempotent() {
        gst::init().unwrap();

        let pipeline = gst::Pipeline::new();
        let appsrc = gst_app::AppSrc::builder().build();
        let src = gst::ElementFactory::make("videotestsrc")
            .property("is-live", false)
            .build()
            .unwrap();
        let sink = gst::ElementFactory::make("fakesink")
            .property("sync", false)
            .build()
            .unwrap();
        pipeline.add_many([src.clone(), sink.clone()]).unwrap();
        gst::Element::link_many([src, sink.clone()]).unwrap();

        let receiver = Receiver {
            pipeline,
            appsrc,
            stats: Arc::new(PipelineStats::default()),
            has_converter: false,
            mode: "test",
            sink,
            stopped: AtomicBool::new(false),
        };
        receiver.start().unwrap();
        let (result, current, _) = receiver
            .pipeline
            .state(Some(gst::ClockTime::from_seconds(1)));
        assert!(result.is_ok(), "pipeline failed to start: {result:?}");
        assert_eq!(current, gst::State::Playing);

        receiver.stop();
        assert_eq!(receiver.pipeline.current_state(), gst::State::Null);
        assert!(receiver.stopped.load(Ordering::Acquire));
        receiver.stop();
        assert_eq!(receiver.pipeline.current_state(), gst::State::Null);
    }

    #[test]
    fn receiver_polls_window_close_error_from_bus() {
        gst::init().unwrap();

        let pipeline = gst::Pipeline::new();
        let appsrc = gst_app::AppSrc::builder().build();
        let sink = gst::ElementFactory::make("fakesink")
            .property("sync", false)
            .build()
            .unwrap();
        pipeline
            .add_many([appsrc.clone().upcast::<gst::Element>(), sink.clone()])
            .unwrap();
        gst::Element::link_many([appsrc.clone().upcast(), sink.clone()]).unwrap();

        let receiver = Receiver {
            pipeline: pipeline.clone(),
            appsrc,
            stats: Arc::new(PipelineStats::default()),
            has_converter: false,
            mode: "test",
            sink,
            stopped: AtomicBool::new(false),
        };

        let bus = pipeline.bus().unwrap();
        bus.post(gst::message::Error::new(
            gst::CoreError::StateChange,
            WINDOW_CLOSED_ERROR,
        ))
        .unwrap();
        let error = receiver.poll_error().expect("window close error");
        assert_eq!(error.kind, PipelineErrorKind::WindowClosed);
    }

    #[test]
    fn worker_threads_stop_and_join_promptly() {
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let (socket, _) = make_socket(addr, false).unwrap();
        let have_video = Arc::new(AtomicBool::new(true));
        let host_addr = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));
        let workers = Workers::spawn(
            socket,
            Some("127.0.0.1:9".parse().unwrap()),
            9,
            have_video,
            host_addr,
            Arc::clone(&stop),
        )
        .unwrap();
        std::thread::sleep(Duration::from_millis(50));

        let started = Instant::now();
        drop(workers);
        assert!(stop.load(Ordering::Relaxed));
        assert!(
            started.elapsed() < Duration::from_millis(700),
            "worker shutdown took {:?}",
            started.elapsed()
        );
    }
}
