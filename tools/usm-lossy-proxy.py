#!/usr/bin/env python3
"""Lossy UDP relay for testing USM's frame-drop and keyframe-recovery path.

Listens on <listen>, forwards to <target>, and drops a configurable share of
the datagrams. Also reorders a few packets to exercise the reassembler.

    usm-lossy-proxy.py --listen 127.0.0.1:47802 --target 127.0.0.1:47803 \
        --loss 0.02 --reorder 0.01
"""
import argparse
import random
import socket
import sys
import time


def parse_addr(text):
    host, _, port = text.rpartition(":")
    return (host or "127.0.0.1", int(port))


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--listen", default="127.0.0.1:47802")
    ap.add_argument("--target", default="127.0.0.1:47803")
    ap.add_argument("--loss", type=float, default=0.02,
                    help="share of datagrams to drop (0..1)")
    ap.add_argument("--reorder", type=float, default=0.01,
                    help="share of datagrams to delay by one slot")
    ap.add_argument("--seed", type=int, default=1)
    ap.add_argument("--seconds", type=float, default=0.0,
                    help="stop after this many seconds (0 = run forever)")
    args = ap.parse_args()

    listen = parse_addr(args.listen)
    target = parse_addr(args.target)

    rng = random.Random(args.seed)
    rx = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    rx.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    rx.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 8 << 20)
    rx.bind(listen)

    tx = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    tx.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, 8 << 20)

    print(f"relay {args.listen} -> {args.target} "
          f"(loss {args.loss:.1%}, reorder {args.reorder:.1%})", flush=True)

    start = time.time()
    received = dropped = delayed = sent = 0
    pending = None

    while True:
        if args.seconds and time.time() - start > args.seconds:
            break
        rx.settimeout(0.2)
        try:
            data, _ = rx.recvfrom(4096)
        except socket.timeout:
            if pending is not None:
                tx.sendto(pending[0], args.target)
                sent += 1
                pending = None
            continue

        received += 1
        if rng.random() < args.loss:
            dropped += 1
            continue
        if rng.random() < args.reorder and pending is None:
            pending = (data, time.time() + 0.004)
            delayed += 1
            continue
        tx.sendto(data, target)
        sent += 1
        if pending is not None:
            tx.sendto(pending[0], target)
            sent += 1
            pending = None

    if pending is not None:
        tx.sendto(pending[0], target)
        sent += 1
    print(f"received {received}, dropped {dropped}, delayed {delayed}, sent {sent}",
          flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
