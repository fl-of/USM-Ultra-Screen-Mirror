//! End-to-end transport test: real UDP sockets, real datagrams, simulated
//! loss, reordering and duplication.

use std::net::{SocketAddr, UdpSocket};
use std::time::Duration;

use socket2::{Domain, Protocol, Socket, Type};

use usm_protocol::{Header, Kind, Packetizer, PushResult, Reassembler};

/// A UDP socket with roomy buffers, so the sender never blocks while the
/// receiver is busy.
fn big_socket() -> UdpSocket {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).unwrap();
    socket.set_recv_buffer_size(4 * 1024 * 1024).unwrap();
    socket.set_send_buffer_size(4 * 1024 * 1024).unwrap();
    let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
    socket.bind(&addr.into()).unwrap();
    socket.into()
}

/// Simple deterministic PRNG so the test is reproducible.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 11
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn frame_bytes(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

#[test]
fn lossy_loopback_delivers_the_intact_frames() {
    let tx = big_socket();
    let rx = big_socket();
    let peer = rx.local_addr().unwrap();
    // Drain continuously instead of letting the receiver's socket buffer
    // overflow: on a default Linux install `net.core.rmem_max` clamps the
    // requested 4 MiB down to ~416 KiB, which is only a few dozen frames.
    rx.set_nonblocking(true).unwrap();

    let mut rng = Rng(0x1234_5678);
    let mut packetizer = Packetizer::new(400);
    let mut reassembler = Reassembler::new();

    let frame_count = 200u32;
    let mut sent_packets = 0u64;
    let mut dropped_packets = 0u64;
    let mut duplicate_datagrams = 0u64;
    let mut lost_frames = 0u64;
    let mut emitted = 0u64;
    let mut received = 0u64;
    let mut complete = 0u64;
    let mut buf = [0u8; 2048];

    fn drain(
        rx: &UdpSocket,
        buf: &mut [u8],
        reassembler: &mut Reassembler,
        received: &mut u64,
        complete: &mut u64,
    ) {
        loop {
            match rx.recv_from(buf) {
                Ok((n, _)) => {
                    *received += 1;
                    if reassembler.push(&buf[..n]) == PushResult::Complete {
                        let meta = reassembler.meta().unwrap();
                        let expected =
                            frame_bytes(1500 + (meta.frame_id as usize % 700), meta.frame_id as u8);
                        assert_eq!(reassembler.frame(), &expected[..], "payload mismatch");
                        assert_eq!(meta.size, expected.len());
                        assert_eq!(meta.keyframe, meta.frame_id % 30 == 0);
                        reassembler.recycle();
                        *complete += 1;
                    }
                }
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    break
                }
                Err(err) => panic!("receive failed: {err}"),
            }
        }
    }

    for frame_id in 0..frame_count {
        let payload = frame_bytes(1500 + (frame_id as usize % 700), frame_id as u8);
        let keyframe = frame_id % 30 == 0;
        let mut datagrams: Vec<Vec<u8>> = Vec::new();
        packetizer.packetize(frame_id, 1, 1234, keyframe, &payload, |d| {
            datagrams.push(d.to_vec())
        });

        // Drop ~2% of the datagrams and duplicate another 1%.
        let mut to_send = Vec::new();
        let mut frame_had_loss = false;
        for d in datagrams {
            sent_packets += 1;
            if rng.below(100) < 2 {
                dropped_packets += 1;
                frame_had_loss = true;
                continue;
            }
            to_send.push(d.clone());
            if rng.below(100) < 1 {
                to_send.push(d);
                duplicate_datagrams += 1;
            }
        }
        if frame_had_loss {
            lost_frames += 1;
        }
        // Shuffle to exercise out-of-order arrival. All fragments still belong
        // to this frame, so the next frame is only sent after they arrived.
        for i in (1..to_send.len()).rev() {
            let j = rng.below(i as u64 + 1) as usize;
            to_send.swap(i, j);
        }
        for d in &to_send {
            tx.send_to(d, peer).unwrap();
            emitted += 1;
        }
        // Loopback delivers synchronously, so this drains the whole frame and
        // keeps the receiver's socket buffer empty between frames.
        drain(
            &rx,
            &mut buf,
            &mut reassembler,
            &mut received,
            &mut complete,
        );
    }

    // A final pass in case a datagram was still in flight; loopback almost
    // always delivers before `send_to` returns.
    std::thread::sleep(Duration::from_millis(20));
    drain(
        &rx,
        &mut buf,
        &mut reassembler,
        &mut received,
        &mut complete,
    );

    assert!(received > 0, "no datagrams received");
    assert_eq!(received, emitted, "loopback lost datagrams");
    // Every frame that lost no packet must arrive intact and complete.
    let expected_complete = frame_count as u64 - lost_frames;
    assert_eq!(
        complete, expected_complete,
        "expected {expected_complete} complete frames, got {complete} \
         ({lost_frames} frames lost a packet, {dropped_packets}/{sent_packets} packets dropped, \
         {} incomplete frames superseded, {} late)",
        reassembler.stats.frames_dropped, reassembler.stats.late_packets
    );
    assert!(duplicate_datagrams > 0, "the test injected no duplicates");
    assert!(
        reassembler.stats.duplicate_packets + reassembler.stats.late_packets >= duplicate_datagrams,
        "duplicates were not detected ({} duplicate + {} late for {duplicate_datagrams} injected)",
        reassembler.stats.duplicate_packets,
        reassembler.stats.late_packets
    );
    println!(
        "sent {sent_packets} packets ({dropped_packets} dropped, {duplicate_datagrams} duplicated), \
         received {received}, complete {complete}, dropped frames {}, duplicates {}",
        reassembler.stats.frames_dropped, reassembler.stats.duplicate_packets
    );
}

#[test]
fn restarted_sender_with_new_session_is_accepted() {
    let tx = big_socket();
    let rx = big_socket();
    let peer = rx.local_addr().unwrap();
    rx.set_nonblocking(true).unwrap();

    let mut packetizer = Packetizer::new(300);
    let mut reassembler = Reassembler::new();
    let mut buf = [0u8; 2048];

    let mut send_frame = |session: u32, frame_id: u32| {
        let data = frame_bytes(900, (frame_id % 251) as u8);
        let mut datagrams = Vec::new();
        packetizer.packetize(frame_id, session, 1234, true, &data, |d| {
            datagrams.push(d.to_vec())
        });
        for d in &datagrams {
            tx.send_to(d, peer).unwrap();
        }
        let mut complete = false;
        loop {
            match rx.recv_from(&mut buf) {
                Ok((n, _)) => {
                    if reassembler.push(&buf[..n]) == PushResult::Complete {
                        assert_eq!(reassembler.frame(), &data[..]);
                        assert_eq!(reassembler.meta().unwrap().session, session);
                        assert_eq!(reassembler.meta().unwrap().frame_id, frame_id);
                        reassembler.recycle();
                        complete = true;
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(err) => panic!("receive failed: {err}"),
            }
        }
        assert!(
            complete,
            "frame {frame_id} from session {session} did not complete"
        );
    };

    send_frame(1, 90);
    // A restarted sender picks a new session and starts again at frame 0.
    send_frame(2, 0);
    assert_eq!(reassembler.stats.late_packets, 0);
}

#[test]
fn hello_and_keyframe_request_round_trip() {
    let tx = big_socket();
    let rx = big_socket();
    let peer = rx.local_addr().unwrap();

    let hello = Header::control(Kind::Hello, 42).encode();
    tx.send_to(&hello, peer).unwrap();
    let mut buf = [0u8; 128];
    let (n, _) = rx.recv_from(&mut buf).unwrap();
    let header = Header::decode(&buf[..n]).unwrap();
    assert_eq!(header.kind, Kind::Hello);
    assert_eq!(header.session, 42);

    let ack = Header::control(Kind::HelloAck, 42).encode();
    tx.send_to(&ack, peer).unwrap();
    let (n, _) = rx.recv_from(&mut buf).unwrap();
    assert_eq!(Header::decode(&buf[..n]).unwrap().kind, Kind::HelloAck);

    let request = Header::control(Kind::KeyframeRequest, 42).encode();
    tx.send_to(&request, peer).unwrap();
    let (n, _) = rx.recv_from(&mut buf).unwrap();
    assert_eq!(
        Header::decode(&buf[..n]).unwrap().kind,
        Kind::KeyframeRequest
    );
}
