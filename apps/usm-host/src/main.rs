mod portal;

use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use clap::Parser;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use socket2::{Domain, Protocol, Socket, Type};
use usm_protocol::{Header, Kind, Packetizer, CONTROL_PORT, VIDEO_PORT};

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
}

fn main() -> Result<()> {
    let args = Args::parse();
    gst::init().context("GStreamer initialisation failed")?;

    if args.test_source && args.source_file.is_some() {
        return Err(anyhow!(
            "--test-source and --source-file are mutually exclusive"
        ));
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
    let control = make_socket(SocketAddr::from((Ipv4Addr::UNSPECIFIED, args.control_port)))?;
    let video = make_socket(SocketAddr::from((Ipv4Addr::UNSPECIFIED, args.video_port)))?;

    let peer: Arc<Mutex<Option<IpAddr>>> = Arc::new(Mutex::new(args.peer));
    let pinned = args.peer.is_some();
    let key_requested = Arc::new(AtomicBool::new(false));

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
    // The capture counters only make sense for a real capture pipeline.
    let captured = parts.post.as_ref().and_then(|p| attach_counter(p, "sink"));
    let raw_frames = if parts.post.is_some() {
        attach_counter(&parts.src, "src")
    } else {
        None
    };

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

    let mut packetizer = Packetizer::new(args.payload);
    let mut frame_id: u32 = 0;
    let mut frames: u64 = 0;
    let mut bytes: u64 = 0;
    let mut report_at = Instant::now();
    let mut report_frames: u64 = 0;
    let mut report_bytes: u64 = 0;
    let mut report_idrs: u64 = 0;
    let mut report_delay = 0.0f64;
    let mut report_delay_samples: u64 = 0;
    let wait_started = Instant::now();
    let mut caps_printed = false;

    loop {
        if key_requested.swap(false, Ordering::Relaxed) {
            if let Some(encoder) = &encoder {
                force_keyframe(encoder);
            }
        }

        let Some(sample) = appsink.try_pull_sample(gst::ClockTime::from_mseconds(200)) else {
            // No frame in 200 ms: report an idle pipeline and check the
            // peer timeout.
            report_stats(
                &mut report_frames,
                &mut report_bytes,
                &mut report_idrs,
                &mut report_delay,
                &mut report_delay_samples,
                &mut report_at,
                args.stats_interval,
                &captured,
                &raw_frames,
                frames,
                bytes,
            );
            if peer.lock().unwrap().is_none() && wait_started.elapsed() > Duration::from_secs(120) {
                return Err(anyhow!(
                    "no receiver announced itself within 120 s (control port {})",
                    args.control_port
                ));
            }
            continue;
        };
        let Some(buffer) = sample.buffer() else {
            continue;
        };
        if !caps_printed {
            if let Some(caps) = parts
                .caps_element
                .static_pad(parts.caps_pad)
                .and_then(|pad| pad.current_caps().map(|c| c.to_owned()))
            {
                let what = if parts.post.is_some() {
                    "capture"
                } else {
                    "stream"
                };
                eprintln!("usm-host: {what} is {caps}");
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

        // Wall-clock time of the moment the frame is queued for the wire.
        // The receiver subtracts it from its arrival time to get the
        // transport latency, which is only meaningful with synchronised
        // clocks.
        let send_ts_us = unix_us();

        // How long the frame waited inside the capture + encode pipeline.
        // Only meaningful when the buffer timestamp uses the same clock
        // domain as gst::Clock::get_system_time().
        if let Some(pts) = buffer.pts() {
            let pipeline_now = gst::SystemClock::obtain().time();
            if let Some(delta) = pipeline_now.checked_sub(pts) {
                let ms = delta.useconds() as f64 / 1000.0;
                if (0.0..1000.0).contains(&ms) {
                    report_delay += ms;
                    report_delay_samples += 1;
                }
            }
        }

        let key = is_keyframe(data);
        let mut sent = 0usize;
        if let Some(ip) = *peer.lock().unwrap() {
            let target = SocketAddr::new(ip, args.video_port);
            packetizer.packetize(frame_id, session, send_ts_us, key, data, |packet| {
                if video.send_to(packet, target).is_ok() {
                    sent += packet.len();
                }
            });
            frame_id = frame_id.wrapping_add(1);
        }

        frames += 1;
        report_frames += 1;
        bytes += sent as u64;
        report_bytes += sent as u64;
        if key {
            report_idrs += 1;
        }

        report_stats(
            &mut report_frames,
            &mut report_bytes,
            &mut report_idrs,
            &mut report_delay,
            &mut report_delay_samples,
            &mut report_at,
            args.stats_interval,
            &captured,
            &raw_frames,
            frames,
            bytes,
        );
    }
}

/// Print one statistics line and reset the per-interval counters.
#[allow(clippy::too_many_arguments)]
fn report_stats(
    report_frames: &mut u64,
    report_bytes: &mut u64,
    report_idrs: &mut u64,
    report_delay: &mut f64,
    report_delay_samples: &mut u64,
    report_at: &mut Instant,
    interval: u64,
    captured: &Option<Arc<AtomicU64>>,
    raw_frames: &Option<Arc<AtomicU64>>,
    frames: u64,
    bytes: u64,
) {
    if report_at.elapsed() < Duration::from_secs(interval.max(1)) {
        return;
    }
    let secs = report_at.elapsed().as_secs_f64();
    let capture_fps = captured
        .as_ref()
        .map(|c| c.swap(0, Ordering::Relaxed) as f64 / secs)
        .unwrap_or(0.0);
    let raw_fps = raw_frames
        .as_ref()
        .map(|c| c.swap(0, Ordering::Relaxed) as f64 / secs)
        .unwrap_or(0.0);
    let delay = if *report_delay_samples > 0 {
        format!(
            ", pipeline {:.1} ms",
            *report_delay / *report_delay_samples as f64
        )
    } else {
        String::new()
    };
    eprintln!(
        "usm-host: {:.1} fps encoded ({:.1} fps captured, {:.1} fps raw), \
         {:.2} Mbit/s, {} frames, {} MiB sent, {} IDR{}",
        *report_frames as f64 / secs,
        capture_fps,
        raw_fps,
        *report_bytes as f64 * 8.0 / secs / 1e6,
        frames,
        bytes / (1024 * 1024),
        *report_idrs,
        delay
    );
    *report_at = Instant::now();
    *report_frames = 0;
    *report_bytes = 0;
    *report_idrs = 0;
    *report_delay = 0.0;
    *report_delay_samples = 0;
}

/// Measure how fast the portal/PipeWire path delivers frames, with no
/// encoding in the way.
fn capture_probe(stream: Option<&PortalStream>, _args: &Args) -> Result<()> {
    let stream = stream.ok_or_else(|| anyhow!("no portal stream"))?;
    let pipeline = gst::Pipeline::new();
    let src = gst::ElementFactory::make("pipewiresrc")
        .property("fd", stream.fd)
        .property("path", stream.node_id.to_string())
        .property("do-timestamp", true)
        .build()?;
    let caps = gst::ElementFactory::make("capsfilter")
        .property("caps", gst::Caps::from_str("video/x-raw(memory:DMABuf)")?)
        .build()?;
    let queue = gst::ElementFactory::make("queue")
        .property_from_str("leaky", "downstream")
        .property("max-size-buffers", 2u32)
        .build()?;
    let post = gst::ElementFactory::make("vapostproc").build()?;
    let sink = gst::ElementFactory::make("fakesink").build()?;
    pipeline.add_many([&src, &caps, &queue, &post, &sink])?;
    gst::Element::link_many([&src, &caps, &queue, &post, &sink])?;
    let counter = attach_counter(&src, "src");
    pipeline.set_state(gst::State::Playing)?;
    eprintln!("usm-host: capture-only probe running");
    let mut last = Instant::now();
    loop {
        std::thread::sleep(Duration::from_secs(2));
        let fps = counter
            .as_ref()
            .map(|c| c.swap(0, Ordering::Relaxed) as f64 / last.elapsed().as_secs_f64())
            .unwrap_or(0.0);
        eprintln!("usm-host: capture-only {fps:.1} fps");
        last = Instant::now();
    }
}

fn require_element(name: &str, hint: &str) -> Result<()> {
    if gst::ElementFactory::find(name).is_some() {
        Ok(())
    } else {
        Err(anyhow!("GStreamer element '{name}' not found — {hint}"))
    }
}

fn make_socket(addr: SocketAddr) -> Result<Arc<UdpSocket>> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    socket.set_recv_buffer_size(4 * 1024 * 1024)?;
    socket.set_send_buffer_size(4 * 1024 * 1024)?;
    socket.bind(&addr.into())?;
    socket.set_read_timeout(Some(Duration::from_millis(500)))?;
    Ok(Arc::new(socket.into()))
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
struct Pipeline {
    pipeline: gst::Pipeline,
    sink: gst_app::AppSink,
    /// The encoder, if this pipeline encodes. `None` in `--source-file` mode.
    encoder: Option<gst::Element>,
    /// The capture post-processor, if this pipeline captures.
    post: Option<gst::Element>,
    src: gst::Element,
    /// Element and pad used to report the negotiated input format.
    caps_element: gst::Element,
    caps_pad: &'static str,
}

fn build_pipeline(stream: Option<&PortalStream>, args: &Args, dmabuf: bool) -> Result<Pipeline> {
    let pipeline = gst::Pipeline::new();

    // A file replay must be complete, so the queue never drops a buffer.
    // A live capture wants the newest frame, so it drops instead of lagging.
    let file_mode = args.source_file.is_some();
    let sink = gst_app::AppSink::builder()
        .max_buffers(if file_mode { 8 } else { 2 })
        .drop(!file_mode)
        .sync(false)
        .enable_last_sample(false)
        .build();
    let sink_el = sink.clone().upcast::<gst::Element>();

    // --- file mode: a pre-encoded H.264 elementary stream -------------------
    //
    // No portal, no encoder, no GPU. `h264parse` timestamps the access
    // units, and `identity sync=true` replays them at the rate they were
    // recorded, so the receiver sees a realistic 60 fps stream.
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
            .property("sync", true)
            .build()?;

        let elements = vec![src.clone(), parse.clone(), format, pace, sink_el];
        for element in &elements {
            pipeline.add(element)?;
        }
        gst::Element::link_many(&elements)?;

        return Ok(Pipeline {
            pipeline,
            sink,
            encoder: None,
            post: None,
            src,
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
        gst::ElementFactory::make("pipewiresrc")
            .property("fd", stream.fd)
            .property("path", stream.node_id.to_string())
            .property("do-timestamp", true)
            .build()?
    };

    let queue = gst::ElementFactory::make("queue")
        .property_from_str("leaky", "downstream")
        .property("max-size-buffers", 2u32)
        .property("max-size-bytes", 0u32)
        .property("max-size-time", 0u64)
        .build()?;

    let post = gst::ElementFactory::make("vapostproc").build()?;

    let mut out_caps = gst::Caps::builder("video/x-raw").field("format", "NV12");
    if let (Some(w), Some(h)) = (args.width, args.height) {
        out_caps = out_caps.field("width", w as i32).field("height", h as i32);
    }
    let caps = gst::ElementFactory::make("capsfilter")
        .property("caps", out_caps.build())
        .build()?;

    let encoder = gst::ElementFactory::make("vah264enc")
        .property("bitrate", args.bitrate)
        .property("key-int-max", args.gop)
        .property_from_str("rate-control", "cbr")
        .property("target-usage", 7u32)
        .build()?;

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
    elements.extend([queue, post.clone(), caps, encoder.clone(), parse, sink_el]);

    for element in &elements {
        pipeline.add(element)?;
    }
    gst::Element::link_many(&elements)?;

    Ok(Pipeline {
        pipeline,
        sink,
        encoder: Some(encoder),
        post: Some(post.clone()),
        src,
        caps_element: post,
        caps_pad: "sink",
    })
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

/// Count the frames passing one pad of an element.
fn attach_counter(element: &gst::Element, pad_name: &str) -> Option<Arc<AtomicU64>> {
    let counter = Arc::new(AtomicU64::new(0));
    let pad = element.static_pad(pad_name)?;
    let c = Arc::clone(&counter);
    pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
        c.fetch_add(1, Ordering::Relaxed);
        gst::PadProbeReturn::Ok
    });
    Some(counter)
}

/// Ask the encoder to emit an IDR at the next frame.
///
/// A downstream force-key-unit event is delivered to the element that owns
/// the sink pad, which is exactly what `GstBaseEncoder` (and therefore
/// `vah264enc`) listens for. The upstream variant would be rejected by the
/// pad with "sending custom-upstream event in wrong direction".
fn force_keyframe(encoder: &gst::Element) {
    let event = gstreamer_video::DownstreamForceKeyUnitEvent::builder()
        .all_headers(true)
        .count(1)
        .build();
    if !encoder.send_event(event) {
        eprintln!("usm-host: encoder ignored the keyframe request");
    }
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
