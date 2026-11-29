#!/usr/bin/env python3
"""Minimal USM receiver for protocol testing: counts datagrams and frames."""
import socket
import struct
import sys
import time

MAGIC = 0x5553
HEADER_LEN = 36

def main():
    port = int(sys.argv[1]) if len(sys.argv) > 1 else 47801
    seconds = float(sys.argv[2]) if len(sys.argv) > 2 else 5.0
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    sock.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 8 << 20)
    sock.bind(("0.0.0.0", port))
    sock.settimeout(0.2)

    packets = 0
    bytes_in = 0
    frames = set()
    complete = 0
    parts = {}
    deadline = time.time() + seconds
    while time.time() < deadline:
        try:
            data, _ = sock.recvfrom(4096)
        except socket.timeout:
            continue
        if len(data) < HEADER_LEN:
            continue
        magic, version, kind, session, frame_id = struct.unpack_from("<HBBI I", data, 0)
        if magic != MAGIC:
            continue
        packets += 1
        bytes_in += len(data)
        if kind != 0:
            continue
        idx, count, offset, plen, flags = struct.unpack_from("<HHIHB", data, 12)
        parts.setdefault(frame_id, [set(), count, 0])
        parts[frame_id][0].add(idx)
        parts[frame_id][2] += plen
        frames.add(frame_id)
        if len(parts[frame_id][0]) == parts[frame_id][1]:
            complete += 1

    print(f"packets={packets} bytes={bytes_in} frames_seen={len(frames)} frames_complete={complete}")
    if packets:
        print(f"avg_payload={bytes_in/packets:.1f}B  mbit={bytes_in*8/seconds/1e6:.2f}")

if __name__ == "__main__":
    main()
