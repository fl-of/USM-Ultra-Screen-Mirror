//! Inspection and repair of the `GstVideoMeta` attached to decoded frames.
//!
//! The MediaTek stateless V4L2 decoder (`v4l2slh264dec` on the MT8189) has a
//! quirk: the capture format is negotiated *before* the driver knows the real
//! picture size, so `VIDIOC_G_FMT` still reports the driver's placeholder
//! format (64x64, `DFT_CFG_WIDTH`/`DFT_CFG_HEIGHT`). GStreamer copies that
//! size into the `GstVideoMeta` of every decoded buffer
//! (`gst_v4l2_codec_pool_acquire_buffer()`), while the caps carry the display
//! size taken from the H.264 SPS (1366x768).
//!
//! The two therefore disagree, and every element that maps the buffer with the
//! caps-derived `GstVideoInfo` fails:
//!
//! ```text
//! GStreamer-Video-CRITICAL: gst_video_frame_map_id: assertion
//!     'info->width <= meta->width' failed
//! ```
//!
//! `videoconvert` reacts by posting "invalid video buffer received", but it
//! still forwards buffers, so the pipeline keeps running at full frame rate
//! while the window stays black.
//!
//! The picture itself is fine. The driver allocates the capture buffer from
//! the *coded* size rounded up to 64 pixels (`VCODEC_DEC_ALIGNED_64`) and
//! fills it in the tiled MediaTek layout, so the strides and offsets must be
//! derived from that padded size, **not** from the visible caps size:
//!
//! ```text
//! 1366x768 visible -> 1408x768 storage -> Y offset 1081344, frame 1622016 B
//!                     (1366x768 storage would give 1056768 / 1585152 B)
//! ```
//!
//! For the tiled MediaTek formats GStreamer's own `GstVideoInfo` implements
//! the hardware layout rules (16 byte tiles, 32 pixel tile rows), so building
//! a `GstVideoInfo` from 64-aligned caps reproduces the driver's strides and
//! offsets exactly. The repaired metadata keeps the visible 1366x768 size and
//! only advertises the padded storage geometry.

use gstreamer as gst;
use gstreamer_video as gst_video;

/// Alignment used by the MediaTek decoder for capture buffers
/// (`VCODEC_DEC_ALIGNED_64` in `vdec_h264_req_if.c`).
const DRIVER_ALIGN: u32 = 64;

fn align_up(value: u32, align: u32) -> u32 {
    value.div_ceil(align) * align
}

/// The memory layout that a set of caps implies.
#[derive(Clone, Debug)]
pub struct FrameLayout {
    pub format: gst_video::VideoFormat,
    /// Visible width, as advertised by the caps.
    pub width: u32,
    /// Visible height, as advertised by the caps.
    pub height: u32,
    /// Width the driver actually stores (visible width rounded up to 64).
    pub storage_width: u32,
    /// Height the driver actually stores (visible height rounded up to 64).
    pub storage_height: u32,
    /// Per plane stride, in GStreamer's representation (tile strides for the
    /// tiled MediaTek formats).
    pub strides: Vec<i32>,
    /// Per plane offset into the buffer.
    pub offsets: Vec<usize>,
    /// Size of one frame, padding included.
    pub size: usize,
}

impl FrameLayout {
    /// Derive the layout from caps, or `None` if they are not raw video.
    ///
    /// For the MediaTek tiled format the strides/offsets come from the
    /// 64-aligned storage size; the width/height kept for the metadata are
    /// always the visible caps size. Other formats use the caps layout as-is.
    pub fn from_caps(caps: &gst::Caps) -> Option<Self> {
        let info = gst_video::VideoInfo::from_caps(caps).ok()?;
        // Only the MediaTek tiled format is affected by the stale capture
        // metadata and needs the driver's 64-pixel padding. Other formats are
        // described exactly by their caps.
        let mediatek = info.format() == gst_video::VideoFormat::Nv1216l32s;
        let storage_width = if mediatek {
            align_up(info.width(), DRIVER_ALIGN)
        } else {
            info.width()
        };
        let storage_height = if mediatek {
            align_up(info.height(), DRIVER_ALIGN)
        } else {
            info.height()
        };
        if storage_width == info.width() && storage_height == info.height() {
            return Some(Self {
                format: info.format(),
                width: info.width(),
                height: info.height(),
                storage_width,
                storage_height,
                strides: info.stride().to_vec(),
                offsets: info.offset().to_vec(),
                size: info.size(),
            });
        }
        let storage_caps = gst::Caps::builder("video/x-raw")
            .field("format", info.format().to_string())
            .field("width", storage_width as i32)
            .field("height", storage_height as i32)
            .build();
        let storage = gst_video::VideoInfo::from_caps(&storage_caps).ok()?;
        Some(Self {
            format: info.format(),
            width: info.width(),
            height: info.height(),
            storage_width,
            storage_height,
            strides: storage.stride().to_vec(),
            offsets: storage.offset().to_vec(),
            size: storage.size(),
        })
    }

    pub fn describe(&self) -> String {
        format!(
            "{}x{} (storage {}x{}) {} strides={:?} offsets={:?} frame-size={}",
            self.width,
            self.height,
            self.storage_width,
            self.storage_height,
            self.format,
            self.strides,
            self.offsets,
            self.size
        )
    }

    /// Whether this is the tiled MediaTek format affected by the stale
    /// capture-format metadata bug.
    pub fn is_mediatek_tiled(&self) -> bool {
        self.format == gst_video::VideoFormat::Nv1216l32s
    }
}

/// What a buffer currently claims about its own layout.
#[derive(Clone, Debug)]
pub struct MetaDescription {
    pub format: gst_video::VideoFormat,
    pub width: u32,
    pub height: u32,
    pub n_planes: u32,
    pub strides: Vec<i32>,
    pub offsets: Vec<usize>,
}

impl MetaDescription {
    pub fn describe(&self) -> String {
        format!(
            "{}x{} {} planes={} strides={:?} offsets={:?}",
            self.width, self.height, self.format, self.n_planes, self.strides, self.offsets
        )
    }

    /// Whether this metadata describes `layout` with correct geometry.
    ///
    /// The advertised size must cover the visible picture; the strides and
    /// offsets must match the padded storage layout the driver allocated.
    fn matches(&self, layout: &FrameLayout) -> bool {
        self.format == layout.format
            && self.width >= layout.width
            && self.height >= layout.height
            && self.n_planes as usize >= layout.strides.len()
            && self.offsets.len() >= layout.offsets.len()
            && self.strides[..layout.strides.len()] == layout.strides[..]
            && self.offsets[..layout.offsets.len()] == layout.offsets[..]
    }
}

/// Read the `GstVideoMeta` of a buffer.
pub fn describe_meta(buffer: &gst::Buffer) -> Option<MetaDescription> {
    let meta = buffer.meta::<gst_video::VideoMeta>()?;
    Some(MetaDescription {
        format: meta.format(),
        width: meta.width(),
        height: meta.height(),
        n_planes: meta.n_planes(),
        strides: meta.stride().to_vec(),
        offsets: meta.offset().to_vec(),
    })
}

/// What the repair did to a buffer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Repair {
    /// The metadata already described the frame correctly.
    Unchanged,
    /// The buffer had no metadata at all; a correct one was added.
    Added,
    /// The metadata described the wrong frame (typically the driver's 64x64
    /// placeholder); it was replaced by the layout derived from the caps.
    Replaced { was: (u32, u32) },
    /// The metadata was inconsistent and could not be replaced.
    Failed(String),
}

/// Make the buffer's `GstVideoMeta` agree with `layout`.
///
/// The metadata is only touched when it does not describe the frame the caps
/// promise, which is the case the MediaTek driver produces. Metadata that
/// already carries the padded storage geometry is left alone.
pub fn repair_meta(buffer: &mut gst::Buffer, layout: &FrameLayout) -> Repair {
    let current = match buffer.meta::<gst_video::VideoMeta>() {
        Some(meta) => Some((
            meta.width(),
            meta.height(),
            MetaDescription {
                format: meta.format(),
                width: meta.width(),
                height: meta.height(),
                n_planes: meta.n_planes(),
                strides: meta.stride().to_vec(),
                offsets: meta.offset().to_vec(),
            },
        )),
        None => None,
    };

    // `make_mut()` copies on write only if the buffer is shared. In a pad
    // probe the probe info owns the buffer that continues downstream, so the
    // writable copy is the one the sink will see.
    let buffer = buffer.make_mut();

    match current {
        None => match add_meta(buffer, layout) {
            Ok(()) => Repair::Added,
            Err(err) => Repair::Failed(err),
        },
        Some((_width, _height, description)) if description.matches(layout) => Repair::Unchanged,
        Some((width, height, _)) => {
            // Drop the wrong metadata before adding the corrected one:
            // GstBuffer keeps both otherwise and gst_buffer_get_video_meta()
            // would keep returning the stale one.
            let remove = match buffer.meta_mut::<gst_video::VideoMeta>() {
                Some(meta) => meta.remove().is_err(),
                None => false,
            };
            if remove {
                return Repair::Failed("could not remove the stale video metadata".into());
            }
            match add_meta(buffer, layout) {
                Ok(()) => Repair::Replaced {
                    was: (width, height),
                },
                Err(err) => Repair::Failed(err),
            }
        }
    }
}

/// Attach the layout to a buffer as its `GstVideoMeta`.
fn add_meta(buffer: &mut gst::BufferRef, layout: &FrameLayout) -> Result<(), String> {
    if buffer.size() < layout.size {
        return Err(format!(
            "decoded buffer is {} bytes, the frame needs {} bytes",
            buffer.size(),
            layout.size
        ));
    }
    gst_video::VideoMeta::add_full(
        buffer,
        gst_video::VideoFrameFlags::empty(),
        layout.format,
        layout.width,
        layout.height,
        &layout.offsets,
        &layout.strides,
    )
    .map(|_| ())
    .map_err(|err| format!("could not attach the video metadata: {err}"))
}

/// Luma statistics of a frame, used to tell a real picture from a black one.
#[derive(Clone, Copy, Debug, Default)]
pub struct LumaStats {
    pub mean: f64,
    pub min: u8,
    pub max: u8,
    pub samples: u64,
}

impl LumaStats {
    /// A frame whose luma is uniformly zero carries no picture at all.
    pub fn is_black(&self) -> bool {
        self.samples > 0 && self.max == 0
    }
}

/// Sample the luma plane of a decoded buffer.
///
/// The plane is sampled at a fixed byte interval instead of row by row so the
/// same code works for linear and tiled layouts; the cost stays negligible
/// compared to a 60 fps stream. Plane 0 always starts at offset 0 for the
/// formats we care about, and plane 1 starts exactly where the luma plane
/// ends, so that boundary gives the size of the luma data.
pub fn luma_stats(
    buffer: &gst::Buffer,
    fallback: Option<&FrameLayout>,
    step: usize,
) -> Option<LumaStats> {
    let (start, end) = match buffer.meta::<gst_video::VideoMeta>() {
        Some(meta) => {
            let start = *meta.offset().first()?;
            let end = match meta.offset().get(1) {
                Some(offset) if *offset > start => *offset,
                _ => buffer.size(),
            };
            (start, end)
        }
        None => {
            let layout = fallback?;
            if buffer.size() < layout.size {
                return None;
            }
            (
                *layout.offsets.first()?,
                layout.offsets.get(1).copied().unwrap_or(layout.size),
            )
        }
    };
    if end <= start {
        return None;
    }
    let map = buffer.map_readable().ok()?;
    let plane = map.as_slice().get(start..end)?;

    let mut sum: u64 = 0;
    let mut min = u8::MAX;
    let mut max = 0u8;
    let mut samples: u64 = 0;
    let mut index = 0;
    let step = step.max(1);
    while index < plane.len() {
        let value = plane[index];
        sum += value as u64;
        min = min.min(value);
        max = max.max(value);
        samples += 1;
        index += step;
    }
    if samples == 0 {
        return None;
    }
    Some(LumaStats {
        mean: sum as f64 / samples as f64,
        min,
        max,
        samples,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw_caps(width: u32, height: u32) -> gst::Caps {
        gst::Caps::builder("video/x-raw")
            .field("format", "NV12_16L32S")
            .field("width", width as i32)
            .field("height", height as i32)
            .field("framerate", gst::Fraction::new(60, 1))
            .build()
    }

    #[test]
    fn mediatek_layout_uses_the_driver_64_aligned_storage() {
        gst::init().unwrap();
        let layout = FrameLayout::from_caps(&raw_caps(1366, 768)).unwrap();
        // Visible size stays 1366x768, storage is padded exactly like the
        // driver's VCODEC_DEC_ALIGNED_64 capture buffer.
        assert_eq!((layout.width, layout.height), (1366, 768));
        assert_eq!((layout.storage_width, layout.storage_height), (1408, 768));
        assert_eq!(layout.strides, vec![1572952, 1572952]);
        assert_eq!(layout.offsets, vec![0, 1081344]);
        assert_eq!(layout.size, 1622016);
    }

    #[test]
    fn a_stale_driver_meta_is_replaced_but_a_good_one_is_kept() {
        gst::init().unwrap();
        let layout = FrameLayout::from_caps(&raw_caps(1366, 768)).unwrap();

        // The buffer the driver really hands out.
        let mut buffer = gst::Buffer::with_size(layout.size).unwrap();
        let stale = gst_video::VideoMeta::add_full(
            buffer.get_mut().unwrap(),
            gst_video::VideoFrameFlags::empty(),
            gst_video::VideoFormat::Nv1216l32s,
            64,
            64,
            &[0, 65536],
            &[131076, 131076],
        )
        .unwrap();
        drop(stale);

        assert_eq!(
            repair_meta(&mut buffer, &layout),
            Repair::Replaced { was: (64, 64) }
        );
        let meta = buffer.meta::<gst_video::VideoMeta>().unwrap();
        assert_eq!((meta.width(), meta.height()), (1366, 768));
        assert_eq!(meta.stride(), layout.strides.as_slice());
        assert_eq!(meta.offset(), layout.offsets.as_slice());
        drop(meta);

        assert_eq!(repair_meta(&mut buffer, &layout), Repair::Unchanged);
    }
}
