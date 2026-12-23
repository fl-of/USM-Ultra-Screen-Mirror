//! USM wire protocol.
//!
//! One UDP datagram carries one fragment of one encoded video frame. The
//! header is deliberately small and fixed-size so the receiver can validate a
//! packet with a single slice read and no allocation.
//!
//! Layout (little-endian, 36 bytes):
//!
//! ```text
//!  0  u16  magic (0x5553)
//!  2  u8   version (1)
//!  3  u8   kind
//!  4  u32  session
//!  8  u32  frame_id
//! 12  u16  fragment index
//! 14  u16  fragment count
//! 16  u32  fragment offset in the frame
//! 20  u16  payload length
//! 22  u8   flags (keyframe, last fragment)
//! 23  u8   reserved
//! 24  u32  total frame size
//! 28  u64  sender timestamp, microseconds since the Unix epoch
//! ```
//!
//! The timestamp is the sender's wall-clock time at the moment the frame was
//! handed to the packetiser. Comparing it with the receiver's arrival time
//! gives the transport latency, provided both clocks are synchronised (NTP
//! over a local LAN is good enough for a few milliseconds).
//!
//! Fragments carry their byte offset explicitly. The receiver therefore never
//! has to assume a payload size, which keeps the two binaries independently
//! configurable.

#![forbid(unsafe_code)]

pub const MAGIC: u16 = 0x5553;
pub const VERSION: u8 = 1;
pub const HEADER_LEN: usize = 36;

/// UDP port used for discovery and control messages (HELLO, keyframe
/// requests). Separate from the video port so that a sender and a receiver
/// can both bind the control port on their own machine.
pub const CONTROL_PORT: u16 = 47800;

/// UDP port the encoded video is sent to.
pub const VIDEO_PORT: u16 = 47801;
/// Safe for a 1500-byte MTU: 1500 - 20 (IPv4) - 8 (UDP) - 36 (header) = 1436.
/// 1200 leaves room for tunnels and keeps per-packet overhead reasonable.
pub const DEFAULT_PAYLOAD: usize = 1200;
/// Hard ceiling on a single encoded frame (an IDR at high bitrate).
pub const MAX_FRAME_SIZE: usize = 8 * 1024 * 1024;

pub const FLAG_KEYFRAME: u8 = 0x01;
pub const FLAG_LAST: u8 = 0x02;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Kind {
    Video = 0,
    Hello = 1,
    HelloAck = 2,
    KeyframeRequest = 3,
    Bye = 4,
}

impl Kind {
    pub fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            0 => Kind::Video,
            1 => Kind::Hello,
            2 => Kind::HelloAck,
            3 => Kind::KeyframeRequest,
            4 => Kind::Bye,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Header {
    pub kind: Kind,
    pub session: u32,
    pub frame_id: u32,
    pub frag_index: u16,
    pub frag_count: u16,
    pub frag_offset: u32,
    pub payload_len: u16,
    pub flags: u8,
    pub frame_size: u32,
    pub timestamp_us: u64,
}

impl Header {
    pub fn control(kind: Kind, session: u32) -> Self {
        Self {
            kind,
            session,
            frame_id: 0,
            frag_index: 0,
            frag_count: 0,
            frag_offset: 0,
            payload_len: 0,
            flags: 0,
            frame_size: 0,
            timestamp_us: 0,
        }
    }

    pub fn is_keyframe(&self) -> bool {
        self.flags & FLAG_KEYFRAME != 0
    }

    pub fn encode(&self) -> [u8; HEADER_LEN] {
        let mut b = [0u8; HEADER_LEN];
        b[0..2].copy_from_slice(&MAGIC.to_le_bytes());
        b[2] = VERSION;
        b[3] = self.kind as u8;
        b[4..8].copy_from_slice(&self.session.to_le_bytes());
        b[8..12].copy_from_slice(&self.frame_id.to_le_bytes());
        b[12..14].copy_from_slice(&self.frag_index.to_le_bytes());
        b[14..16].copy_from_slice(&self.frag_count.to_le_bytes());
        b[16..20].copy_from_slice(&self.frag_offset.to_le_bytes());
        b[20..22].copy_from_slice(&self.payload_len.to_le_bytes());
        b[22] = self.flags;
        b[23] = 0;
        b[24..28].copy_from_slice(&self.frame_size.to_le_bytes());
        b[28..36].copy_from_slice(&self.timestamp_us.to_le_bytes());
        b
    }

    pub fn decode(buf: &[u8]) -> Option<Self> {
        if buf.len() < HEADER_LEN {
            return None;
        }
        let magic = u16::from_le_bytes([buf[0], buf[1]]);
        if magic != MAGIC || buf[2] != VERSION {
            return None;
        }
        let kind = Kind::from_u8(buf[3])?;
        Some(Self {
            kind,
            session: u32::from_le_bytes(buf[4..8].try_into().ok()?),
            frame_id: u32::from_le_bytes(buf[8..12].try_into().ok()?),
            frag_index: u16::from_le_bytes(buf[12..14].try_into().ok()?),
            frag_count: u16::from_le_bytes(buf[14..16].try_into().ok()?),
            frag_offset: u32::from_le_bytes(buf[16..20].try_into().ok()?),
            payload_len: u16::from_le_bytes(buf[20..22].try_into().ok()?),
            flags: buf[22],
            frame_size: u32::from_le_bytes(buf[24..28].try_into().ok()?),
            timestamp_us: u64::from_le_bytes(buf[28..36].try_into().ok()?),
        })
    }
}

/// Splits an encoded frame into datagrams, reusing one scratch buffer.
pub struct Packetizer {
    payload: usize,
    scratch: Vec<u8>,
}

impl Packetizer {
    pub fn new(payload: usize) -> Self {
        assert!(payload > 0 && payload <= 65_000);
        Self {
            payload,
            scratch: Vec::with_capacity(HEADER_LEN + payload),
        }
    }

    pub fn payload_size(&self) -> usize {
        self.payload
    }

    pub fn fragment_count(&self, frame_len: usize) -> usize {
        frame_len.div_ceil(self.payload).max(1)
    }

    /// Calls `emit` once per datagram. No allocation after the first frame.
    pub fn packetize<F: FnMut(&[u8])>(
        &mut self,
        frame_id: u32,
        session: u32,
        timestamp_us: u64,
        keyframe: bool,
        frame: &[u8],
        mut emit: F,
    ) -> usize {
        let count = self.fragment_count(frame.len());
        debug_assert!(count <= u16::MAX as usize);
        let count16 = count as u16;
        self.scratch.resize(HEADER_LEN + self.payload, 0);

        for (index, chunk) in frame.chunks(self.payload).enumerate() {
            let last = index + 1 == count;
            let header = Header {
                kind: Kind::Video,
                session,
                frame_id,
                frag_index: index as u16,
                frag_count: count16,
                frag_offset: (index * self.payload) as u32,
                payload_len: chunk.len() as u16,
                flags: (if keyframe { FLAG_KEYFRAME } else { 0 })
                    | (if last { FLAG_LAST } else { 0 }),
                frame_size: frame.len() as u32,
                timestamp_us,
            };
            self.scratch[..HEADER_LEN].copy_from_slice(&header.encode());
            self.scratch[HEADER_LEN..HEADER_LEN + chunk.len()].copy_from_slice(chunk);
            emit(&self.scratch[..HEADER_LEN + chunk.len()]);
        }
        count
    }
}

#[derive(Default, Clone, Copy, Debug)]
pub struct Stats {
    pub packets: u64,
    pub bytes: u64,
    pub frames: u64,
    pub frames_dropped: u64,
    pub late_packets: u64,
    pub duplicate_packets: u64,
    pub malformed_packets: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PushResult {
    /// Fragment stored, frame still incomplete.
    Incomplete,
    /// The frame is complete; call [`Reassembler::frame`] then
    /// [`Reassembler::recycle`].
    Complete,
    /// Belongs to an older frame that has already been superseded.
    Late,
    /// A control message, not a video fragment.
    Control(Header),
    /// The datagram was rejected.
    Malformed,
}

#[derive(Clone, Copy, Debug)]
pub struct FrameMeta {
    pub session: u32,
    pub frame_id: u32,
    pub timestamp_us: u64,
    pub keyframe: bool,
    pub size: usize,
}

/// Reassembles one frame at a time. A newer frame always supersedes an
/// incomplete older one: for a mirror, the newest picture wins.
pub struct Reassembler {
    cur_session: u32,
    have_session: bool,
    cur_id: u32,
    last_id: u32,
    have_last: bool,
    cur_count: u16,
    cur_size: u32,
    cur_ts: u64,
    cur_key: bool,
    received: u16,
    bits: Vec<u64>,
    data: Vec<u8>,
    spare: Vec<u8>,
    complete: bool,
    pub stats: Stats,
}

impl Default for Reassembler {
    fn default() -> Self {
        Self::new()
    }
}

impl Reassembler {
    pub fn new() -> Self {
        Self {
            cur_session: 0,
            have_session: false,
            cur_id: 0,
            last_id: 0,
            have_last: false,
            cur_count: 0,
            cur_size: 0,
            cur_ts: 0,
            cur_key: false,
            received: 0,
            bits: Vec::new(),
            data: Vec::new(),
            spare: Vec::new(),
            complete: false,
            stats: Stats::default(),
        }
    }

    pub fn frame(&self) -> &[u8] {
        &self.data[..self.cur_size as usize]
    }

    pub fn meta(&self) -> Option<FrameMeta> {
        (self.complete && self.cur_count != 0).then_some(FrameMeta {
            session: self.cur_session,
            frame_id: self.cur_id,
            timestamp_us: self.cur_ts,
            keyframe: self.cur_key,
            size: self.cur_size as usize,
        })
    }

    /// Release the completed frame's buffer so the next frame can reuse it.
    pub fn recycle(&mut self) {
        if self.complete {
            std::mem::swap(&mut self.data, &mut self.spare);
            self.complete = false;
            self.cur_count = 0;
            self.cur_size = 0;
            self.received = 0;
        }
    }

    fn start_frame(&mut self, h: &Header) {
        let size = h.frame_size as usize;
        if self.spare.capacity() < size {
            self.spare.reserve(size.saturating_sub(self.spare.len()));
        }
        std::mem::swap(&mut self.data, &mut self.spare);
        self.data.clear();
        self.data.resize(size, 0);

        let words = (h.frag_count as usize).div_ceil(64);
        self.bits.clear();
        self.bits.resize(words, 0);

        self.cur_id = h.frame_id;
        self.last_id = h.frame_id;
        self.have_last = true;
        self.cur_count = h.frag_count;
        self.cur_size = h.frame_size;
        self.cur_ts = h.timestamp_us;
        self.cur_key = h.is_keyframe();
        self.received = 0;
        self.complete = false;
    }

    pub fn push(&mut self, datagram: &[u8]) -> PushResult {
        let Some(h) = Header::decode(datagram) else {
            self.stats.malformed_packets += 1;
            return PushResult::Malformed;
        };
        if h.kind != Kind::Video {
            return PushResult::Control(h);
        }

        let payload_len = h.payload_len as usize;
        if h.frag_count == 0
            || h.frag_index >= h.frag_count
            || h.frame_size == 0
            || h.frame_size as usize > MAX_FRAME_SIZE
            || h.frag_offset as u64 + payload_len as u64 > h.frame_size as u64
            || payload_len == 0
            || HEADER_LEN + payload_len > datagram.len()
        {
            self.stats.malformed_packets += 1;
            return PushResult::Malformed;
        }

        self.stats.packets += 1;
        self.stats.bytes += payload_len as u64;

        // A new sender process picks a new random session and restarts
        // frame_id at zero. Without resetting the sequence state here, every
        // frame from the restarted sender would look older than the previous
        // run's last frame and be rejected as late.
        if !self.have_session || h.session != self.cur_session {
            if self.have_session && self.cur_count != 0 && !self.complete {
                self.stats.frames_dropped += 1;
            }
            self.cur_session = h.session;
            self.have_session = true;
            self.have_last = false;
            self.cur_id = 0;
            self.last_id = 0;
            self.cur_count = 0;
            self.cur_size = 0;
            self.received = 0;
            self.complete = false;
        }

        if self.cur_count == 0 {
            if self.have_last && !is_newer(h.frame_id, self.last_id) {
                self.stats.late_packets += 1;
                return PushResult::Late;
            }
            self.start_frame(&h);
        } else if h.frame_id != self.cur_id {
            if is_newer(h.frame_id, self.cur_id) {
                if !self.complete {
                    self.stats.frames_dropped += 1;
                }
                self.start_frame(&h);
            } else {
                self.stats.late_packets += 1;
                return PushResult::Late;
            }
        }

        let word = h.frag_index as usize / 64;
        let bit = 1u64 << (h.frag_index % 64);
        if self.bits[word] & bit != 0 {
            self.stats.duplicate_packets += 1;
            return PushResult::Incomplete;
        }
        if self.complete {
            return PushResult::Incomplete;
        }
        self.bits[word] |= bit;

        let off = h.frag_offset as usize;
        self.data[off..off + payload_len]
            .copy_from_slice(&datagram[HEADER_LEN..HEADER_LEN + payload_len]);
        self.received += 1;

        if self.received == self.cur_count {
            self.complete = true;
            self.stats.frames += 1;
            PushResult::Complete
        } else {
            PushResult::Incomplete
        }
    }
}

/// Wrap-safe comparison: is `a` newer than `b`?
fn is_newer(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) > 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packets(frame_id: u32, data: &[u8], key: bool) -> Vec<Vec<u8>> {
        packets_with_session(frame_id, 7, data, key)
    }

    fn packets_with_session(frame_id: u32, session: u32, data: &[u8], key: bool) -> Vec<Vec<u8>> {
        let mut p = Packetizer::new(64);
        let mut out = Vec::new();
        p.packetize(frame_id, session, 1234, key, data, |d| out.push(d.to_vec()));
        out
    }

    #[test]
    fn header_roundtrip() {
        let h = Header {
            kind: Kind::Video,
            session: 9,
            frame_id: 42,
            frag_index: 3,
            frag_count: 9,
            frag_offset: 192,
            payload_len: 64,
            flags: FLAG_KEYFRAME | FLAG_LAST,
            frame_size: 512,
            timestamp_us: 999_888,
        };
        assert_eq!(Header::decode(&h.encode()), Some(h));
    }

    #[test]
    fn rejects_bad_magic() {
        let mut b = Header::control(Kind::Hello, 1).encode();
        b[0] ^= 0xff;
        assert!(Header::decode(&b).is_none());
    }

    #[test]
    fn in_order_reassembly() {
        let data: Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8).collect();
        let mut r = Reassembler::new();
        let pkts = packets(1, &data, true);
        let mut done = false;
        for (i, p) in pkts.iter().enumerate() {
            let res = r.push(p);
            if i + 1 == pkts.len() {
                assert_eq!(res, PushResult::Complete);
                done = true;
            } else {
                assert_eq!(res, PushResult::Incomplete);
            }
        }
        assert!(done);
        assert_eq!(r.frame(), &data[..]);
        assert!(r.meta().unwrap().keyframe);
        r.recycle();
        assert!(r.meta().is_none());
    }

    #[test]
    fn out_of_order_and_duplicate() {
        let data: Vec<u8> = (0..500u32).map(|i| i as u8).collect();
        let mut r = Reassembler::new();
        let mut pkts = packets(2, &data, false);
        pkts.reverse();
        let mut dup = pkts[0].clone();
        dup[HEADER_LEN] ^= 0xff; // would corrupt if applied twice
        pkts.push(dup);
        let mut completed = false;
        for p in &pkts {
            if r.push(p) == PushResult::Complete {
                completed = true;
            }
        }
        assert!(completed);
        assert_eq!(r.frame(), &data[..]);
        assert_eq!(r.stats.duplicate_packets, 1);
    }

    #[test]
    fn newer_frame_supersedes_incomplete() {
        let a: Vec<u8> = vec![1; 300];
        let b: Vec<u8> = vec![2; 300];
        let mut r = Reassembler::new();
        let pa = packets(10, &a, false);
        let pb = packets(11, &b, true);
        assert_eq!(r.push(&pa[0]), PushResult::Incomplete);
        // Finish frame 11 while frame 10 is incomplete.
        let mut last = PushResult::Incomplete;
        for p in &pb {
            last = r.push(p);
        }
        assert_eq!(last, PushResult::Complete);
        assert_eq!(r.frame(), &b[..]);
        assert_eq!(r.stats.frames_dropped, 1);
    }

    #[test]
    fn late_packet_is_ignored() {
        let a = vec![3u8; 200];
        let mut r = Reassembler::new();
        for p in packets(20, &a, false) {
            r.push(&p);
        }
        r.recycle();
        let late = packets(19, &a, false);
        assert_eq!(r.push(&late[0]), PushResult::Late);
        assert_eq!(r.stats.late_packets, 1);
    }

    #[test]
    fn malformed_fragment_is_rejected() {
        let mut r = Reassembler::new();
        let mut p = packets(1, &[0u8; 100], false)[0].clone();
        // Claim more payload than the datagram holds.
        p[20..22].copy_from_slice(&(u16::MAX).to_le_bytes());
        assert_eq!(r.push(&p), PushResult::Malformed);
        assert_eq!(r.stats.malformed_packets, 1);
    }

    #[test]
    fn zero_length_or_empty_frames_are_rejected() {
        let mut r = Reassembler::new();
        let mut empty_frame = packets(1, &[0u8; 100], false)[0].clone();
        // frame_size = 0 (bytes 24..28), payload_len = 0 (bytes 20..22).
        empty_frame[20..22].copy_from_slice(&0u16.to_le_bytes());
        empty_frame[24..28].copy_from_slice(&0u32.to_le_bytes());
        empty_frame.truncate(HEADER_LEN);
        assert_eq!(r.push(&empty_frame), PushResult::Malformed);

        let mut zero_payload = packets(2, &[0u8; 100], false)[0].clone();
        zero_payload[20..22].copy_from_slice(&0u16.to_le_bytes());
        assert_eq!(r.push(&zero_payload), PushResult::Malformed);

        let mut huge_offset = packets(3, &[0u8; 100], false)[0].clone();
        huge_offset[16..20].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(r.push(&huge_offset), PushResult::Malformed);
        assert_eq!(r.stats.malformed_packets, 3);
    }

    #[test]
    fn new_session_resets_frame_sequence() {
        let old: Vec<u8> = (0..500u32).map(|i| i as u8).collect();
        let new: Vec<u8> = (0..500u32).map(|i| (i as u8).wrapping_add(7)).collect();
        let mut r = Reassembler::new();
        for p in packets_with_session(100, 1, &old, true) {
            r.push(&p);
        }
        assert_eq!(r.meta().unwrap().frame_id, 100);
        r.recycle();

        // The restarted sender starts at frame_id 0 with a new session.
        let mut completed = false;
        for p in packets_with_session(0, 2, &new, true) {
            if r.push(&p) == PushResult::Complete {
                completed = true;
            }
        }
        assert!(completed);
        let meta = r.meta().unwrap();
        assert_eq!(meta.session, 2);
        assert_eq!(meta.frame_id, 0);
        assert_eq!(r.frame(), &new[..]);
        assert_eq!(r.stats.late_packets, 0);
    }

    #[test]
    fn session_change_drops_incomplete_frame() {
        let old: Vec<u8> = vec![1; 300];
        let new: Vec<u8> = vec![2; 300];
        let mut r = Reassembler::new();
        let old_packets = packets_with_session(10, 7, &old, false);
        assert_eq!(r.push(&old_packets[0]), PushResult::Incomplete);

        let new_packets = packets_with_session(0, 8, &new, true);
        let mut last = PushResult::Incomplete;
        for p in &new_packets {
            last = r.push(p);
        }
        assert_eq!(last, PushResult::Complete);
        assert_eq!(r.frame(), &new[..]);
        assert_eq!(r.stats.frames_dropped, 1);
    }

    #[test]
    fn control_message_is_not_video() {
        let mut r = Reassembler::new();
        let h = Header::control(Kind::Hello, 5);
        assert!(matches!(r.push(&h.encode()), PushResult::Control(k) if k.session == 5));
    }

    #[test]
    fn frame_id_wraparound() {
        assert!(is_newer(1, u32::MAX));
        assert!(!is_newer(u32::MAX, 1));
        assert!(is_newer(100, 99));
        assert!(!is_newer(99, 100));
    }
}
