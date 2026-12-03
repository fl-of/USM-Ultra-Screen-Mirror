//! Reproduction and verification tool for the V4L2 decoder metadata mismatch.
//!
//! The MediaTek stateless decoder negotiates its capture format *before* it
//! knows the real picture size, so GStreamer copies the driver's placeholder
//! size (64x64 on the MT8189) into the `GstVideoMeta` of every decoded buffer,
//! while the caps carry the display size taken from the H.264 SPS.
//!
//! ```text
//! GStreamer-Video-CRITICAL: gst_video_frame_map_id: assertion
//!     'info->width <= meta->width' failed
//! ```
//!
//! The picture itself is fine: the driver allocates the capture buffer from
//! the *coded* size, rounded up to 64 pixels (`VCODEC_DEC_ALIGNED_64`), and
//! stores it in the tiled MTK layout. Only the metadata is wrong.
//!
//! This tool pushes a buffer with a deliberately wrong `GstVideoMeta` through
//! `videoconvert` and reports what the downstream elements do with it. With
//! `--file` it can push a real tiled frame and check whether a repaired
//! metadata produces the expected picture.
//!
//! ```text
//! # the broken case: 64x64 metadata, 1366x768 caps, 1408x768 driver buffer
//! cargo run --release --example meta_probe -- \
//!     --meta 64x64 --caps 1366x768 --layout 1408x768
//!
//! # the repaired case: 1366x768 metadata, 1408x768 driver layout
//! cargo run --release --example meta_probe -- \
//!     --file /tmp/driver.bin --caps 1366x768 --layout 1408x768 \
//!     --meta 1366x768 --out-caps 1366x768 --out /tmp/fixed.nv12
//! ```

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;

fn caps_for(format: &str, width: i32, height: i32) -> gst::Caps {
    gst::Caps::builder("video/x-raw")
        .field("format", format)
        .field("width", width)
        .field("height", height)
        .field("framerate", gst::Fraction::new(60, 1))
        .build()
}

#[derive(Debug)]
struct Options {
    format: String,
    caps_width: i32,
    caps_height: i32,
    layout_width: i32,
    layout_height: i32,
    meta_width: i32,
    meta_height: i32,
    file: Option<String>,
    out: Option<String>,
    out_caps: Option<(i32, i32)>,
    wayland: bool,
    frames: u32,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            format: "NV12_16L32S".into(),
            caps_width: 1366,
            caps_height: 768,
            layout_width: 1366,
            layout_height: 768,
            meta_width: 64,
            meta_height: 64,
            file: None,
            out: None,
            out_caps: None,
            wayland: false,
            frames: 3,
        }
    }
}

fn parse_pair(text: &str) -> Result<(i32, i32), String> {
    let (w, h) = text
        .split_once('x')
        .ok_or_else(|| format!("'{text}' is not WIDTHxHEIGHT"))?;
    Ok((
        w.parse::<i32>().map_err(|e| e.to_string())?,
        h.parse::<i32>().map_err(|e| e.to_string())?,
    ))
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    gst::init()?;

    let args: Vec<String> = std::env::args().collect();
    let mut opts = Options::default();
    let mut i = 1;
    while i < args.len() {
        let arg = args[i].as_str();
        let value = || -> Result<String, Box<dyn std::error::Error>> {
            Ok(args
                .get(i + 1)
                .cloned()
                .ok_or_else(|| format!("{arg} needs a value"))?)
        };
        match arg {
            "--format" => opts.format = value()?,
            "--caps" => {
                let (w, h) = parse_pair(&value()?)?;
                opts.caps_width = w;
                opts.caps_height = h;
            }
            "--layout" => {
                let (w, h) = parse_pair(&value()?)?;
                opts.layout_width = w;
                opts.layout_height = h;
            }
            "--meta" => {
                let (w, h) = parse_pair(&value()?)?;
                opts.meta_width = w;
                opts.meta_height = h;
            }
            "--file" => opts.file = Some(value()?),
            "--out" => opts.out = Some(value()?),
            "--out-caps" => {
                let (w, h) = parse_pair(&value()?)?;
                opts.out_caps = Some((w, h));
            }
            "--wayland" => opts.wayland = true,
            "--frames" => opts.frames = value()?.parse()?,
            other => return Err(format!("unknown argument {other}").into()),
        }
        i += 2;
    }

    let pipeline = gst::Pipeline::new();
    let appsrc = gst_app::AppSrc::builder()
        .is_live(true)
        .format(gst::Format::Time)
        .build();
    appsrc.set_caps(Some(&caps_for(
        &opts.format,
        opts.caps_width,
        opts.caps_height,
    )));

    let convert = gst::ElementFactory::make("videoconvert").build()?;
    let mut elements = vec![appsrc.clone().upcast::<gst::Element>(), convert.clone()];
    if let Some((w, h)) = opts.out_caps {
        elements.push(
            gst::ElementFactory::make("capsfilter")
                .property("caps", caps_for("NV12", w, h))
                .build()?,
        );
    }
    let sink: gst::Element = if opts.wayland {
        elements.push(
            gst::ElementFactory::make("waylandsink")
                .property("sync", false)
                .property("fullscreen", false)
                .build()?,
        );
        elements.last().unwrap().clone()
    } else if let Some(path) = &opts.out {
        elements.push(
            gst::ElementFactory::make("filesink")
                .property("location", path)
                .build()?,
        );
        elements.last().unwrap().clone()
    } else {
        elements.push(
            gst::ElementFactory::make("fakesink")
                .property("sync", false)
                .build()?,
        );
        elements.last().unwrap().clone()
    };
    pipeline.add_many(elements.clone())?;
    gst::Element::link_many(elements.clone())?;

    let sink_buffers = std::sync::Arc::new(AtomicU64::new(0));
    let counter = sink_buffers.clone();
    sink.static_pad("sink")
        .unwrap()
        .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            counter.fetch_add(1, Ordering::Relaxed);
            gst::PadProbeReturn::Ok
        });

    // Report what every stage sees: the negotiated caps and the metadata.
    for element in elements.iter() {
        let label = element.name().to_string();
        for direction in ["sink", "src"] {
            let Some(pad) = element.static_pad(direction) else {
                continue;
            };
            let label = format!("{label}/{direction}");
            pad.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
                let Some(buffer) = info.buffer() else {
                    return gst::PadProbeReturn::Ok;
                };
                let caps = pad.current_caps().map(|c| c.to_string());
                let meta = buffer.meta::<gst_video::VideoMeta>().map(|m| {
                    format!(
                        "{}x{} planes={} strides={:?} offsets={:?}",
                        m.width(),
                        m.height(),
                        m.n_planes(),
                        m.stride(),
                        m.offset()
                    )
                });
                println!(
                    "[{label}] caps={:?} meta={:?} size={}",
                    caps,
                    meta,
                    buffer.size()
                );
                gst::PadProbeReturn::Ok
            });
        }
    }

    // The strides and offsets describe where the planes live in the buffer.
    // They come from the *driver's* frame size, not from the visible size.
    let layout_caps = caps_for(&opts.format, opts.layout_width, opts.layout_height);
    let layout = gst_video::VideoInfo::from_caps(&layout_caps)?;
    println!(
        "layout: {}x{} strides={:?} offsets={:?} frame-size={}",
        opts.layout_width,
        opts.layout_height,
        layout.stride(),
        layout.offset(),
        layout.size()
    );

    // The metadata claims a (wrong) picture size.
    let meta_caps = caps_for(&opts.format, opts.meta_width, opts.meta_height);
    let meta_info = gst_video::VideoInfo::from_caps(&meta_caps)?;
    println!(
        "meta:   {}x{} strides={:?} offsets={:?}",
        opts.meta_width,
        opts.meta_height,
        meta_info.stride(),
        meta_info.offset()
    );

    let payload = match &opts.file {
        Some(path) => std::fs::read(path)?,
        None => Vec::new(),
    };
    let buffer_size = if payload.is_empty() {
        layout.size().max(meta_info.size())
    } else {
        payload.len()
    };
    println!("buffer size: {buffer_size}");

    pipeline.set_state(gst::State::Playing)?;

    for n in 0..opts.frames {
        let mut buffer = gst::Buffer::with_size(buffer_size)?;
        {
            let mut map = buffer.get_mut().unwrap().map_writable()?;
            if payload.is_empty() {
                // Fill with a visible gradient so black output is meaningful.
                for (i, byte) in map.iter_mut().enumerate() {
                    *byte = ((i / 977) % 256) as u8;
                }
            } else {
                map.copy_from_slice(&payload);
            }
        }
        {
            let buffer = buffer.get_mut().unwrap();
            gst_video::VideoMeta::add_full(
                buffer,
                gst_video::VideoFrameFlags::empty(),
                layout.format(),
                opts.meta_width as u32,
                opts.meta_height as u32,
                layout.offset(),
                layout.stride(),
            )?;
            buffer.set_pts(gst::ClockTime::from_nseconds(n as u64 * 16_666_667));
        }
        if let Err(err) = appsrc.push_buffer(buffer) {
            println!("push failed: {err}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    std::thread::sleep(Duration::from_millis(500));

    let bus = pipeline.bus().unwrap();
    while let Some(msg) = bus.pop() {
        match msg.view() {
            gst::MessageView::Error(err) => {
                println!(
                    "BUS ERROR: {} ({})",
                    err.error(),
                    err.debug().unwrap_or_default()
                )
            }
            gst::MessageView::Warning(warn) => {
                println!("BUS WARNING: {:?}", warn.message())
            }
            gst::MessageView::Element(msg) => {
                println!("BUS ELEMENT: {msg:?}");
            }
            _ => {}
        }
    }

    println!(
        "buffers that reached the sink: {}",
        sink_buffers.load(Ordering::Relaxed)
    );
    pipeline.set_state(gst::State::Null)?;
    Ok(())
}
