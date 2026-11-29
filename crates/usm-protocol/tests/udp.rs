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
    rx.set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();

    let mut rng = Rng(0x1234_5678);
    let mut packetizer = Packetizer::new(400);
    let mut reassembler = Reassembler::new();

    let frame_count = 200u32;
    let mut sent_packets = 0u64;
    let mut dropped_packets = 0u64;

    for frame_id in 0..frame_count {
        let payload = frame_bytes(1500 + (frame_id as usize % 700), frame_id as u8);
        let keyframe = frame_id % 30 == 0;
        let mut datagrams: Vec<Vec<u8>> = Vec::new();
        packetizer.packetize(frame_id, 1, 1234, keyframe, &payload, |d| {
            datagrams.push(d.to_vec())
        });

        // Drop ~1.5% of the datagrams and duplicate another 1%.
        let mut to_send = Vec::new();
        for d in datagrams {
            sent_packets += 1;
            if rng.below(100) < 2 {
                dropped_packets += 1;
                continue;
            }
            to_send.push(d.clone());
            if rng.below(100) < 1 {
                to_send.push(d);
            }
        }
        // Shuffle to exercise out-of-order arrival.
        for i in (1..to_send.len()).rev() {
            let j = rng.below(i as u64 + 1) as usize;
            to_send.swap(i, j);
        }
        for d in &to_send {
            tx.send_to(d, peer).unwrap();
        }
    }

    let mut received = 0u64;
    let mut complete = 0u64;
    let mut buf = [0u8; 2048];
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        match rx.recv_from(&mut buf) {
            Ok((n, _)) => {
                received += 1;
                if reassembler.push(&buf[..n]) == PushResult::Complete {
                    complete += 1;
                    let meta = reassembler.meta().unwrap();
                    let expected =
                        frame_bytes(1500 + (meta.frame_id as usize % 700), meta.frame_id as u8);
                    assert_eq!(reassembler.frame(), &expected[..], "payload mismatch");
                    assert_eq!(meta.keyframe, meta.frame_id % 30 == 0);
                    reassembler.recycle();
                }
            }
            Err(_) => break,
        }
    }

    assert!(received > 0, "no datagrams received");
    // Every frame that lost no packet must arrive intact.
    let intact = frame_count as u64 - reassembler.stats.frames_dropped;
    assert!(
        complete >= intact - 2,
        "expected ~{intact} complete frames, got {complete} (dropped {}, late {})",
        reassembler.stats.frames_dropped,
        reassembler.stats.late_packets
    );
    assert!(
        reassembler.stats.duplicate_packets > 0,
        "duplicates were not detected"
    );
    println!(
        "sent {sent_packets} packets ({dropped_packets} dropped), received {received}, \
         complete {complete}, dropped frames {}, duplicates {}",
        reassembler.stats.frames_dropped, reassembler.stats.duplicate_packets
    );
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
