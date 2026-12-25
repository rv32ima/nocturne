#!/usr/bin/env python3
"""Zero-dependency auto-reconnecting Nocturne /ws/raw telemetry archiver.

Streams 50 Hz decimated 24-bit piezo waveforms, 6-zone capacitance, ambient,
thermal, and cover tap events from a Pod 4 running Nocturne into daily-rotated
gzip-compressed NDJSON files (`nocturne-YYYY-MM-DD.jsonl.gz`).

SPDX-License-Identifier: GPL-3.0-only
"""

import argparse
import base64
import datetime
import gzip
import os
import signal
import socket
import struct
import sys
import time
import urllib.parse

STOP = False


def handle_sig(signum, _frame):
    global STOP
    STOP = True


class DailyGzipWriter:
    def __init__(self, out_dir: str):
        self.out_dir = out_dir
        os.makedirs(out_dir, exist_ok=True)
        self.cur_date = None
        self.fh = None
        self.last_flush = time.monotonic()

    def write_line(self, line: str):
        today = datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%d")
        if today != self.cur_date or self.fh is None:
            self.close()
            path = os.path.join(self.out_dir, f"nocturne-{today}.jsonl.gz")
            self.fh = gzip.open(path, "at", encoding="utf-8", compresslevel=6)
            self.cur_date = today
            print(f"[recorder] archiving to {path}", flush=True)
        self.fh.write(line)
        self.fh.write("\n")
        now = time.monotonic()
        if now - self.last_flush >= 5.0:
            self.fh.flush()
            self.last_flush = now

    def close(self):
        if self.fh is not None:
            try:
                self.fh.flush()
                self.fh.close()
            except Exception:
                pass
            self.fh = None


def ws_send_frame(sock: socket.socket, opcode: int, payload: bytes = b""):
    mask = os.urandom(4)
    header = bytearray([0x80 | opcode])
    n = len(payload)
    if n < 126:
        header.append(0x80 | n)
    elif n < 65536:
        header.append(0x80 | 126)
        header.extend(struct.pack("!H", n))
    else:
        header.append(0x80 | 127)
        header.extend(struct.pack("!Q", n))
    header.extend(mask)
    masked = bytes(b ^ mask[i & 3] for i, b in enumerate(payload))
    sock.sendall(bytes(header) + masked)


def stream_once(url: str, writer: DailyGzipWriter):
    u = urllib.parse.urlparse(url)
    host = u.hostname or "eight-pod"
    port = u.port or 3000
    path = u.path or "/ws/raw"
    if u.query:
        path += "?" + u.query

    sock = socket.create_connection((host, port), timeout=10.0)
    sock.settimeout(15.0)
    try:
        key = base64.b64encode(os.urandom(16)).decode("ascii")
        req = (
            f"GET {path} HTTP/1.1\r\n"
            f"Host: {host}:{port}\r\n"
            f"Upgrade: websocket\r\n"
            f"Connection: Upgrade\r\n"
            f"Sec-WebSocket-Key: {key}\r\n"
            f"Sec-WebSocket-Version: 13\r\n\r\n"
        )
        sock.sendall(req.encode("ascii"))

        buf = bytearray()
        while b"\r\n\r\n" not in buf:
            chunk = sock.recv(4096)
            if not chunk:
                raise ConnectionError("EOF during WebSocket handshake")
            buf.extend(chunk)
        head, rest = buf.split(b"\r\n\r\n", 1)
        if b"101" not in head.split(b"\r\n", 1)[0]:
            raise ConnectionError(f"Unexpected handshake: {head.decode('latin1', 'replace')}")
        buf = bytearray(rest)
        print(f"[recorder] connected to {url}", flush=True)

        msgs = 0
        raw_bytes = 0
        last_log = time.monotonic()

        def ensure(n: int):
            while len(buf) < n:
                chunk = sock.recv(8192)
                if not chunk:
                    raise ConnectionError("EOF on stream")
                buf.extend(chunk)

        while not STOP:
            ensure(2)
            b1, b2 = buf[0], buf[1]
            opcode = b1 & 0x0F
            masked = (b2 & 0x80) != 0
            ln = b2 & 0x7F
            off = 2
            if ln == 126:
                ensure(4)
                ln = struct.unpack("!H", buf[2:4])[0]
                off = 4
            elif ln == 127:
                ensure(10)
                ln = struct.unpack("!Q", buf[2:10])[0]
                off = 10
            mask_len = 4 if masked else 0
            ensure(off + mask_len + ln)
            if masked:
                mask = bytes(buf[off : off + 4])
                payload = bytes(
                    buf[off + 4 + i] ^ mask[i & 3] for i in range(ln)
                )
            else:
                payload = bytes(buf[off : off + ln])
            del buf[: off + mask_len + ln]

            if opcode == 0x1:  # text
                text = payload.decode("utf-8", "replace").strip()
                if text:
                    writer.write_line(text)
                    msgs += 1
                    raw_bytes += len(payload)
            elif opcode == 0x9:  # ping
                ws_send_frame(sock, 0xA, payload)
            elif opcode == 0x8:  # close
                return

            now = time.monotonic()
            if now - last_log >= 60.0:
                dt = now - last_log
                print(
                    f"[recorder] {msgs / dt:.1f} msg/s, {raw_bytes / dt / 1024:.2f} KB/s raw",
                    flush=True,
                )
                msgs = 0
                raw_bytes = 0
                last_log = now
    finally:
        sock.close()


def main():
    parser = argparse.ArgumentParser(description="Archive Nocturne /ws/raw NDJSON stream")
    parser.add_argument("--url", default="ws://eight-pod:3000/ws/raw")
    parser.add_argument("--out", default="./nocturne-raw")
    args = parser.parse_args()

    signal.signal(signal.SIGINT, handle_sig)
    signal.signal(signal.SIGTERM, handle_sig)

    writer = DailyGzipWriter(args.out)
    backoff = 2.0
    try:
        while not STOP:
            try:
                stream_once(args.url, writer)
                backoff = 2.0
            except Exception as exc:
                if STOP:
                    break
                print(f"[recorder] disconnected ({exc}); retrying in {backoff:.0f}s", flush=True)
                writer.close()
                time.sleep(backoff)
                backoff = min(30.0, backoff * 1.5)
    finally:
        writer.close()


if __name__ == "__main__":
    main()
