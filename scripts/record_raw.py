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
import glob
import gzip
import json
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


FLUSH_INTERVAL_SECS = 60.0
FLUSH_RAW_BYTES = 262144
TAIL_SCAN_BYTES = 512 * 1024


def _last_data_ts_in_text(text: str) -> int:
    best = 0
    for line in reversed(text.splitlines()):
        line = line.strip()
        if not line:
            continue
        try:
            obj = json.loads(line)
        except ValueError:
            continue
        if isinstance(obj, dict) and obj.get("t") != "hello":
            ts = obj.get("ts")
            if isinstance(ts, int) and ts > best:
                best = ts
                break
    return best


def _recover_last_ts_from_file(path: str) -> int:
    try:
        size = os.path.getsize(path)
    except OSError:
        return 0
    if size == 0:
        return 0

    # Fast path: scan backward in the last 512 KiB for the newest self-contained
    # RFC 1952 gzip member (written by DailyGzipWriter).
    try:
        with open(path, "rb") as fh:
            start = max(0, size - TAIL_SCAN_BYTES)
            fh.seek(start)
            tail = fh.read()
        pos = len(tail)
        while True:
            pos = tail.rfind(b"\x1f\x8b\x08", 0, pos)
            if pos < 0:
                break
            try:
                raw = gzip.decompress(tail[pos:])
            except (OSError, EOFError, gzip.BadGzipFile):
                continue
            ts = _last_data_ts_in_text(raw.decode("utf-8", "replace"))
            if ts > 0:
                return ts
    except OSError:
        return 0

    # Fallback: legacy single-member file larger than TAIL_SCAN_BYTES.
    best = 0
    try:
        with gzip.open(path, "rt", encoding="utf-8", errors="replace") as gfh:
            for line in gfh:
                line = line.strip()
                if not line:
                    continue
                try:
                    obj = json.loads(line)
                except ValueError:
                    continue
                if isinstance(obj, dict) and obj.get("t") != "hello":
                    ts = obj.get("ts")
                    if isinstance(ts, int) and ts > best:
                        best = ts
    except (OSError, EOFError, gzip.BadGzipFile):
        pass
    return best


def recover_last_ts(out_dir: str) -> int:
    """Recover the newest recorded event `ts` (epoch ms) from archived `.jsonl.gz` files."""
    files = sorted(glob.glob(os.path.join(out_dir, "nocturne-*.jsonl.gz")), reverse=True)
    for path in files:
        ts = _recover_last_ts_from_file(path)
        if ts > 0:
            return ts
    return 0


def build_ws_url_with_since(url: str, since_ts: int) -> str:
    if since_ts <= 0:
        return url
    parts = urllib.parse.urlsplit(url)
    params = [(k, v) for k, v in urllib.parse.parse_qsl(parts.query) if k != "since_ts"]
    params.append(("since_ts", str(since_ts)))
    return urllib.parse.urlunsplit(
        (parts.scheme, parts.netloc, parts.path, urllib.parse.urlencode(params), parts.fragment)
    )


class DailyGzipWriter:
    """Appends self-contained RFC 1952 gzip members to daily `.jsonl.gz` files.

    Flushing complete gzip frames every ~60s (or 256 KiB raw) ensures files can be read
    mid-night with `gzip -dc` / Python `gzip.open()` without `unexpected end of file`
    errors and bounds data loss on sudden power loss to at most one buffered frame.
    """

    def __init__(
        self,
        out_dir: str,
        flush_interval: float = FLUSH_INTERVAL_SECS,
        flush_bytes: int = FLUSH_RAW_BYTES,
    ):
        self.out_dir = out_dir
        self.flush_interval = flush_interval
        self.flush_bytes = flush_bytes
        os.makedirs(out_dir, exist_ok=True)
        self.cur_date = None
        self.fh = None
        self.buf = bytearray()
        self.last_flush = time.monotonic()

    def write_line(self, line: str):
        today = datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%d")
        if today != self.cur_date or self.fh is None:
            self.close()
            path = os.path.join(self.out_dir, f"nocturne-{today}.jsonl.gz")
            self.fh = open(path, "ab")
            self.cur_date = today
            self.last_flush = time.monotonic()
            print(f"[recorder] archiving to {path}", flush=True)
        self.buf.extend(line.encode("utf-8"))
        self.buf.append(0x0A)
        now = time.monotonic()
        if len(self.buf) >= self.flush_bytes or (now - self.last_flush) >= self.flush_interval:
            self.flush_member()

    def flush_member(self):
        if self.fh is None or not self.buf:
            return
        member = gzip.compress(bytes(self.buf), compresslevel=6)
        self.fh.write(member)
        self.fh.flush()
        self.buf.clear()
        self.last_flush = time.monotonic()

    def close(self):
        if self.fh is not None:
            try:
                self.flush_member()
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


def stream_once(url: str, writer: DailyGzipWriter, state: dict):
    since_ts = int(state.get("last_ts", 0) or 0)
    connect_url = build_ws_url_with_since(url, since_ts)
    u = urllib.parse.urlparse(connect_url)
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
        print(f"[recorder] connected to {connect_url}", flush=True)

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
                    try:
                        obj = json.loads(text)
                    except ValueError:
                        obj = None
                    if isinstance(obj, dict):
                        ev_type = obj.get("t")
                        if ev_type == "hello":
                            oldest = obj.get("spool_oldest_ts")
                            newest = obj.get("spool_newest_ts")
                            if since_ts > 0 and isinstance(oldest, int) and oldest > since_ts:
                                gap_s = (oldest - since_ts) / 1000.0
                                print(
                                    f"[recorder] spool oldest_ts={oldest} is {gap_s:.1f}s newer than cursor; "
                                    f"replaying remaining spool up to {newest}",
                                    flush=True,
                                )
                        else:
                            ev_ts = obj.get("ts")
                            if isinstance(ev_ts, int) and ev_ts > state["last_ts"]:
                                state["last_ts"] = ev_ts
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
    state = {"last_ts": recover_last_ts(args.out)}
    if state["last_ts"] > 0:
        print(
            f"[recorder] recovered last_ts={state['last_ts']} from archive; resuming via ?since_ts",
            flush=True,
        )
    backoff = 2.0
    try:
        while not STOP:
            try:
                stream_once(args.url, writer, state)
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
