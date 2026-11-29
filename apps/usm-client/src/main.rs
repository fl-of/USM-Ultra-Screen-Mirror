use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use clap::{Parser, ValueEnum};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use socket2::{Domain, Protocol, Socket, Type};
use usm_protocol::{Header, Kind, PushResult, Reassembler, CONTROL_PORT, VIDEO_PORT};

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

struct Receiver {
    pipeline: gst::Pipeline,
    appsrc: gst_app::AppSrc,
    rendered: Arc<AtomicU64>,
    mode: &'static str,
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

        let sink = elements.last().unwrap();
        let rendered = Arc::new(AtomicU64::new(0));
        if let Some(pad) = sink.static_pad("sink") {
            let counter = Arc::clone(&rendered);
            pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                counter.fetch_add(1, Ordering::Relaxed);
                gst::PadProbeReturn::Ok
            });
        }

        Ok(Self {
            pipeline,
            appsrc,
            rendered,
            mode,
        })
    }

    fn start(&self) -> Result<()> {
        self.pipeline.set_state(gst::State::Playing)?;
        Ok(())
    }

    fn stop(&self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }

    /// Return a pipeline error message, if one is waiting on the bus.
    fn poll_error(&self) -> Option<String> {
        let bus = self.pipeline.bus()?;
        match bus.pop_filtered(&[gst::MessageType::Error]) {
            Some(msg) => match msg.view() {
                gst::MessageView::Error(err) => Some(format!(
                    "{} ({})",
                    err.error(),
                    err.debug().unwrap_or_default()
                )),
                _ => None,
            },
            None => None,
        }
    }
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
    let video = make_socket(args.listen, false)?;
    let control = make_socket(
        SocketAddr::from((Ipv4Addr::UNSPECIFIED, args.control_port)),
        true,
    )?;

    let have_video = Arc::new(AtomicBool::new(false));
    let host_addr: Arc<Mutex<Option<SocketAddr>>> = Arc::new(Mutex::new(None));

    spawn_hello(
        Arc::clone(&control),
        args.host,
        args.control_port,
        Arc::clone(&have_video),
    );
    spawn_control(
        Arc::clone(&control),
        Arc::clone(&host_addr),
    );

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

    loop {
        // A sink that cannot handle the decoder's output format only fails
        // once real data arrives, so the fallback has to happen here.
        if let Some(message) = receiver.as_ref().and_then(|r| r.poll_error()) {
            eprintln!("usm-client: pipeline error: {message}");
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
                }
                None => return Err(anyhow!("pipeline failed: {message}")),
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
                            }
                        }

                        if let Some(receiver) = receiver.as_ref() {
                            push_frame(
                                &receiver.appsrc,
                                reassembler.frame(),
                                gap,
                                started.elapsed(),
                            );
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
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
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
                    ", transport {:.1} ms (min {:.1}, max {:.1})",
                    latency_sum / latency_samples as f64,
                    latency_min.unwrap_or(0.0),
                    latency_max
                )
            } else {
                String::new()
            };
            eprintln!(
                "usm-client: {:.1} fps pushed, {:.1} fps rendered, {:.2} Mbit/s, \
                 lost-frames {}, late {}, dup {}, bad {}{}",
                report_frames as f64 / secs,
                receiver
                    .as_ref()
                    .map(|r| r.rendered.load(Ordering::Relaxed) as f64 / secs)
                    .unwrap_or(0.0),
                report_bytes as f64 * 8.0 / secs / 1e6,
                s.frames_dropped,
                s.late_packets,
                s.duplicate_packets,
                s.malformed_packets,
                latency
            );
            if let Some(receiver) = receiver.as_ref() {
                receiver.rendered.store(0, Ordering::Relaxed);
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

fn require_element(name: &str, hint: &str) -> Result<()> {    if gst::ElementFactory::find(name).is_some() {
        Ok(())
    } else {
        Err(anyhow!("GStreamer element '{name}' not found — {hint}"))
    }
}

fn make_socket(addr: SocketAddr, broadcast: bool) -> Result<Arc<UdpSocket>> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    socket.set_recv_buffer_size(8 * 1024 * 1024)?;
    socket.set_send_buffer_size(1024 * 1024)?;
    if broadcast {
        socket.set_broadcast(true)?;
    }
    socket.bind(&addr.into())?;
    socket.set_read_timeout(Some(Duration::from_millis(200)))?;
    Ok(Arc::new(socket.into()))
}

/// Broadcast a HELLO once a second until video starts flowing, so the sender
/// learns where to send the stream.
fn spawn_hello(
    socket: Arc<UdpSocket>,
    host: Option<SocketAddr>,
    control_port: u16,
    have_video: Arc<AtomicBool>,
) {
    std::thread::Builder::new()
        .name("usm-hello".into())
        .spawn(move || {
            let target = host.unwrap_or_else(|| {
                SocketAddr::from((Ipv4Addr::BROADCAST, control_port))
            });
            let packet = Header::control(Kind::Hello, 0).encode();
            loop {
                if !have_video.load(Ordering::Relaxed)
                    && socket.send_to(&packet, target).is_err()
                {
                    eprintln!("usm-client: could not send HELLO to {target}: no route?");
                }
                std::thread::sleep(Duration::from_secs(1));
            }
        })
        .ok();
}

/// Watch the control socket for the sender's HELLO-ACK. Its source address
/// is the sender, and is the address keyframe requests have to go to.
fn spawn_control(socket: Arc<UdpSocket>, host_addr: Arc<Mutex<Option<SocketAddr>>>) {
    std::thread::Builder::new()
        .name("usm-control".into())
        .spawn(move || {
            let mut buf = [0u8; 512];
            loop {
                let Ok((n, from)) = socket.recv_from(&mut buf) else {
                    continue;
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
                }            }
        })
        .ok();
}

fn request_keyframe(socket: &UdpSocket, target: SocketAddr) {
    let packet = Header::control(Kind::KeyframeRequest, 0).encode();
    let _ = socket.send_to(&packet, target);
}

/// Microseconds since the Unix epoch.
fn unix_us() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}

/// Push one complete frame into the decoder. Failures are reported but do not
/// stop the receiver: the next frame may well succeed.
fn push_frame(
    appsrc: &gst_app::AppSrc,
    data: &[u8],
    discont: bool,
    elapsed: Duration,
) {
    let Ok(mut buffer) = gst::Buffer::with_size(data.len()) else {
        return;
    };
    {
        let Some(buf) = buffer.get_mut() else {
            return;
        };
        let Ok(mut map) = buf.map_writable() else {
            return;
        };
        map.copy_from_slice(data);
    }
    {
        let Some(buf) = buffer.get_mut() else {
            return;
        };
        buf.set_pts(Some(gst::ClockTime::from_useconds(
            elapsed.as_micros() as u64,
        )));
        if discont {
            buf.set_flags(gst::BufferFlags::DISCONT);
        }
    }
    if let Err(err) = appsrc.push_buffer(buffer) {
        eprintln!("usm-client: could not push frame: {err}");
    }
}

/// The default video port, exported for the documentation and tests.
#[allow(dead_code)]
const DEFAULT_VIDEO_PORT: u16 = VIDEO_PORT;
