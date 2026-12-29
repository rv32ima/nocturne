#!/usr/bin/env python3
"""Detect the chorus / main melodic hook of a song and trim it into a clean Nocturne alarm clip.

Uses ffmpeg + numpy to compute a 12-bin pitch-class chroma self-similarity matrix + RMS energy
profile, picks the most repetitive high-energy window, snaps its start to a clean beat/phrase
onset, applies EBU R128 loudness normalization + a gentle 2s tail fade-out (leaving fade-in to
Nocturne's daemon), and optionally uploads straight to the Pod 4 via PUT /api/audio/tracks/{name}.

SPDX-License-Identifier: GPL-3.0-only
"""

from __future__ import annotations

import argparse
import json
import math
import pathlib
import subprocess
import sys
import urllib.error
import urllib.parse
import urllib.request

import numpy as np

ANALYSIS_SR = 8000


def fmt_mmss(secs: float) -> str:
    s = max(0.0, secs)
    m = int(s // 60)
    rem = s - m * 60
    return f"{m}:{rem:04.1f}"


def parse_timestamp(raw: str) -> float:
    parts = raw.strip().split(":")
    if len(parts) == 1:
        return float(parts[0])
    if len(parts) == 2:
        return int(parts[0]) * 60.0 + float(parts[1])
    if len(parts) == 3:
        return int(parts[0]) * 3600.0 + int(parts[1]) * 60.0 + float(parts[2])
    raise ValueError(f"invalid timestamp: {raw}")


def decode_mono_pcm(path: pathlib.Path, sr: int = ANALYSIS_SR) -> np.ndarray:
    cmd = [
        "ffmpeg",
        "-hide_banner",
        "-loglevel",
        "error",
        "-i",
        str(path),
        "-ac",
        "1",
        "-ar",
        str(sr),
        "-f",
        "f32le",
        "pipe:1",
    ]
    res = subprocess.run(cmd, check=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    return np.frombuffer(res.stdout, dtype=np.float32)


def compute_chroma_and_rms(samples: np.ndarray, sr: int = ANALYSIS_SR) -> tuple[np.ndarray, np.ndarray, np.ndarray]:
    """Return (chroma [T, 12], rms_1s [T], rms_100ms [T*10])."""
    n_secs = len(samples) // sr
    if n_secs < 2:
        return np.zeros((1, 12), dtype=np.float32), np.zeros(1, dtype=np.float32), np.zeros(1, dtype=np.float32)

    trimmed = samples[: n_secs * sr].reshape(n_secs, sr)
    rms_1s = np.sqrt(np.mean(trimmed * trimmed, axis=1) + 1e-12)

    step_100ms = sr // 10
    n_100ms = len(samples) // step_100ms
    frames_100ms = samples[: n_100ms * step_100ms].reshape(n_100ms, step_100ms)
    rms_100ms = np.sqrt(np.mean(frames_100ms * frames_100ms, axis=1) + 1e-12)

    window = np.hanning(sr).astype(np.float32)
    freqs = np.fft.rfftfreq(sr, d=1.0 / sr)
    valid_mask = (freqs >= 65.0) & (freqs <= 2000.0)
    valid_freqs = freqs[valid_mask]
    # Fold frequencies into 12 semitone pitch classes (A4 = 440 Hz -> class 9)
    pitch_classes = (np.round(12.0 * np.log2(valid_freqs / 440.0)).astype(int) + 9) % 12

    chroma = np.zeros((n_secs, 12), dtype=np.float32)
    for t in range(n_secs):
        mag = np.abs(np.fft.rfft(trimmed[t] * window))[valid_mask]
        power = mag * mag
        for pc in range(12):
            chroma[t, pc] = np.sum(power[pitch_classes == pc])

    # Log-compress + L2-normalize each 1s chroma vector
    chroma = np.log1p(chroma * 100.0)
    norms = np.linalg.norm(chroma, axis=1, keepdims=True) + 1e-8
    chroma = chroma / norms
    return chroma, rms_1s, rms_100ms


def snap_to_onset(start_sec: float, rms_100ms: np.ndarray, radius_secs: float = 2.0) -> float:
    """Snap candidate start time to the sharpest upward energy jump within +-radius_secs."""
    if len(rms_100ms) < 10:
        return max(0.0, start_sec)
    center = int(round(start_sec * 10))
    lo = max(1, center - int(radius_secs * 10))
    hi = min(len(rms_100ms) - 2, center + int(radius_secs * 10))
    if lo >= hi:
        return max(0.0, start_sec)

    # Positive first difference (energy jump into a bar/phrase) biased slightly toward center
    best_idx = center
    best_score = -1e9
    for idx in range(lo, hi + 1):
        before = float(np.mean(rms_100ms[max(0, idx - 3) : idx]))
        after = float(np.mean(rms_100ms[idx : min(len(rms_100ms), idx + 4)]))
        jump = after - before
        prox = 1.0 - 0.15 * abs(idx - center) / max(1, hi - lo)
        score = jump * prox
        if score > best_score:
            best_score = score
            best_idx = idx
    return best_idx / 10.0


def detect_chorus_candidates(
    samples: np.ndarray,
    clip_secs: int,
    sr: int = ANALYSIS_SR,
) -> list[tuple[float, float, float, float]]:
    """Return top non-overlapping candidates as (start_sec, total_score, rep_score, energy_score)."""
    total_secs = len(samples) / sr
    if total_secs <= clip_secs + 2.0:
        return [(0.0, 1.0, 0.0, 1.0)]

    chroma, rms_1s, rms_100ms = compute_chroma_and_rms(samples, sr)
    n = len(rms_1s)
    w = min(clip_secs, n)
    intro_skip = 10 if n > clip_secs + 25 else 0
    outro_skip = 8 if n > clip_secs + 25 else 0
    max_start = max(intro_skip, n - w - outro_skip)
    if max_start <= intro_skip:
        return [(0.0, 1.0, 0.0, 1.0)]

    # Cosine self-similarity matrix (N x N)
    sim = chroma @ chroma.T

    # Check repetition over a core hook window (min(w, 25s)) so choruses shorter than clip_secs still score high
    hook_w = min(w, 25)
    min_sep = max(20, hook_w)

    starts = list(range(intro_skip, max_start + 1))
    rep_scores = np.zeros(len(starts), dtype=np.float64)
    eng_scores = np.zeros(len(starts), dtype=np.float64)

    for idx, t in enumerate(starts):
        eng_scores[idx] = float(np.mean(rms_1s[t : t + w]))
        best_rep = 0.0
        for k in range(0, n - hook_w + 1):
            if abs(k - t) < min_sep:
                continue
            # Mean diagonal cosine similarity over hook_w seconds
            diag = float(np.mean(sim[np.arange(t, t + hook_w), np.arange(k, k + hook_w)]))
            if diag > best_rep:
                best_rep = diag
        rep_scores[idx] = best_rep

    def norm01(arr: np.ndarray) -> np.ndarray:
        lo, hi = float(np.min(arr)), float(np.max(arr))
        if hi - lo < 1e-8:
            return np.full_like(arr, 0.5)
        return (arr - lo) / (hi - lo)

    has_rep = float(np.max(rep_scores)) > 0.05
    rep_n = norm01(rep_scores) if has_rep else np.zeros_like(rep_scores)
    eng_n = norm01(eng_scores)
    combined = (0.62 * rep_n + 0.38 * eng_n) if has_rep else eng_n

    # Greedily pick top 3 well-separated candidates (>= 25s apart)
    order = np.argsort(-combined)
    picked: list[tuple[float, float, float, float]] = []
    for oi in order:
        t_cand = float(starts[int(oi)])
        if any(abs(t_cand - prev[0]) < 25.0 for prev in picked):
            continue
        snapped = snap_to_onset(t_cand, rms_100ms, radius_secs=2.0)
        snapped = min(snapped, max(0.0, total_secs - clip_secs))
        picked.append((snapped, float(combined[oi]), float(rep_scores[oi]), float(eng_n[oi])))
        if len(picked) >= 3:
            break
    return picked


def trim_and_encode(
    src: pathlib.Path,
    dst: pathlib.Path,
    start_sec: float,
    dur_sec: float,
    fmt: str,
    normalize: bool,
) -> None:
    filters = []
    if normalize:
        filters.append("loudnorm=I=-14:TP=-1.5:LRA=11")
    fade_out_start = max(0.0, dur_sec - 2.0)
    filters.append(f"afade=t=out:st={fade_out_start:.2f}:d=2.0")

    cmd = [
        "ffmpeg",
        "-y",
        "-hide_banner",
        "-loglevel",
        "error",
        "-ss",
        f"{start_sec:.2f}",
        "-i",
        str(src),
        "-t",
        f"{dur_sec:.2f}",
        "-vn",
        "-af",
        ",".join(filters),
    ]
    if fmt == "opus":
        cmd += ["-c:a", "libopus", "-b:a", "192k"]
    elif fmt == "flac":
        cmd += ["-c:a", "flac", "-compression_level", "8"]
    elif fmt == "mp3":
        cmd += ["-c:a", "libmp3lame", "-b:a", "256k"]
    elif fmt == "wav":
        cmd += ["-c:a", "pcm_s16le"]
    else:
        raise ValueError(f"unsupported output format: {fmt}")

    cmd.append(str(dst))
    subprocess.run(cmd, check=True)


def upload_to_pod(pod_url: str, path: pathlib.Path) -> None:
    base = pod_url.rstrip("/")
    url = f"{base}/api/audio/tracks/{urllib.parse.quote(path.name)}"
    data = path.read_bytes()
    req = urllib.request.Request(url, data=data, method="PUT")
    req.add_header("Content-Type", "application/octet-stream")
    try:
        with urllib.request.urlopen(req, timeout=30) as resp:
            body = json.loads(resp.read().decode("utf-8"))
            print(f"  uploaded -> {url} ({len(data) / 1024:.0f} KiB, {len(body.get('tracks', []))} total tracks on pod)")
    except urllib.error.URLError as e:
        print(f"  upload failed ({url}): {e}", file=sys.stderr)
        sys.exit(1)


def main() -> None:
    p = argparse.ArgumentParser(
        description="Auto-detect the chorus/hook of a song and trim it into a Nocturne alarm track."
    )
    p.add_argument("inputs", nargs="+", type=pathlib.Path, help="Input audio file(s) (.flac, .mp3, .wav, .m4a, ...)")
    p.add_argument("-d", "--duration", type=int, default=60, help="Clip duration in seconds (default: 60)")
    p.add_argument("-s", "--start", type=str, default=None, help="Manual start time override (seconds or MM:SS)")
    p.add_argument(
        "-f",
        "--format",
        choices=["opus", "flac", "mp3", "wav"],
        default="opus",
        help="Output audio format (default: opus @ 192k — ~1.4 MiB/min, transparent quality)",
    )
    p.add_argument("-o", "--out-dir", type=pathlib.Path, default=None, help="Output directory (default: alongside input)")
    p.add_argument("--no-normalize", action="store_true", help="Skip EBU R128 loudness normalization")
    p.add_argument("--dry-run", action="store_true", help="Only print detected chorus candidates without writing files")
    p.add_argument(
        "--upload",
        type=str,
        default=None,
        help="Upload trimmed track(s) straight to Nocturne (e.g. http://eight-pod:3000 or https://nocturne.tail09d5b.ts.net)",
    )
    args = p.parse_args()

    for src in args.inputs:
        if not src.is_file():
            print(f"error: not found: {src}", file=sys.stderr)
            sys.exit(1)

        print(f"[{src.name}] analyzing...")
        samples = decode_mono_pcm(src)
        total_secs = len(samples) / ANALYSIS_SR
        clip_dur = min(float(args.duration), total_secs)

        if args.start is not None:
            start_sec = max(0.0, min(parse_timestamp(args.start), max(0.0, total_secs - 1.0)))
            print(f"  manual start: {fmt_mmss(start_sec)} -> {fmt_mmss(min(total_secs, start_sec + clip_dur))} (track {fmt_mmss(total_secs)})")
        else:
            cands = detect_chorus_candidates(samples, int(round(clip_dur)))
            start_sec = cands[0][0]
            print(f"  track length: {fmt_mmss(total_secs)} | top chorus candidates:")
            for rank, (st, score, rep, eng) in enumerate(cands, 1):
                tag = " <- selected" if rank == 1 else ""
                print(
                    f"    #{rank}  {fmt_mmss(st)} – {fmt_mmss(min(total_secs, st + clip_dur))}  "
                    f"(score {score:.2f} | repeat {rep:.2f} | energy {eng:.2f}){tag}"
                )

        if args.dry_run:
            continue

        out_dir = args.out_dir if args.out_dir is not None else src.parent
        out_dir.mkdir(parents=True, exist_ok=True)
        dst = out_dir / f"{src.stem}-alarm.{args.format}"
        trim_and_encode(src, dst, start_sec, clip_dur, args.format, normalize=not args.no_normalize)
        size_kb = dst.stat().st_size / 1024.0
        print(f"  wrote {dst} ({size_kb:.0f} KiB)")

        if args.upload:
            upload_to_pod(args.upload, dst)


if __name__ == "__main__":
    main()
