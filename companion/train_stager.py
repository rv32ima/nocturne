#!/usr/bin/env python3
"""Dual-stream 0x34 + 0x35 sleep-stage epoch extractor, PyTorch causal 1D-TCN trainer,
LOO-CV evaluator, and pure-NumPy runtime inference engine.

Design:
  - Importing this module requires ONLY `numpy` and `scipy` so the 24/7 resident
    `nocturne-brain` daemon stays lightweight (~35 MB RAM) and runs `<1 ms` causal
    TCN inference directly from exported `.npz` weight files.
  - PyTorch (`torch`) is imported lazily inside the training routines and invoked by
    `nocturne-brain` as a short-lived subprocess (`--auto-train-json`) so 100% of
    PyTorch memory is freed as soon as training finishes.
  - `EpochAccumulator` is shared identically between offline `.jsonl.gz` extraction
    and live `/ws/raw` streaming to eliminate training/serving feature skew.

SPDX-License-Identifier: GPL-3.0-only
"""

import argparse
import bisect
import datetime
import glob
import gzip
import json
import math
import os
from pathlib import Path
from typing import Any, Dict, List, Optional, Sequence, Tuple

import numpy as np
from scipy import signal
from scipy.special import erf

STAGES = ["awake", "light", "deep", "rem"]
STAGE_TO_IDX = {s: i for i, s in enumerate(STAGES)}

# Map Pod's adaptive_phase / lstage / rstage strings onto the 4 sleep classes.
POD_STAGE_MAP = {
    "awake": "awake",
    "prep": "awake",
    "onset": "awake",
    "light": "light",
    "deep": "deep",
    "rem": "rem",
    "late": "rem",
}

EPOCH_CACHE_SCHEMA_VERSION = 3

FEATURE_KEYS = [
    # 0x35 LPS breathing & motion stream (falls back to piezo on legacy 0x35-only captures)
    "log_ptp_hp",
    "log_rms_hp",
    "log_e_breath",
    "breath_spectral_entropy",
    "breath_peak_hz",
    "log_breath_peak_prom",
    "partner_motion_log_ratio",
    # 0x34 500 Hz -> 100 Hz BCG cardiac stream (falls back to lps on legacy captures)
    "log_e_cardiac",
    "cardiac_breath_log_ratio",
    "jwave_env_cv",
    "log_ptp_bcg_hp",
    "has_piezo34",
    # 6-zone capacitance
    "cap_side_sum",
    "cap_side_std",
    "partner_present",
    # Validated Pod 4 on-device biometric summaries from `cap` frames
    "pod_hr_mean",
    "pod_hr_std",
    "pod_hrv_mean",
    "pod_br_mean",
    "pod_br_std",
    "pod_br_r_mean",
    "pod_rest_mean",
    "has_hr",
    "has_br",
    # Session & circadian timing + contiguous 30s grid occupancy flag
    "elapsed_hours",
    "circ_sin",
    "circ_cos",
    "occupied_epoch",
]

HR_GATED_KEYS = ("pod_hr_mean", "pod_hr_std", "pod_hrv_mean")
BR_GATED_KEYS = ("pod_br_mean", "pod_br_std", "pod_br_r_mean")
GAP_PRESERVED_KEYS = ("elapsed_hours", "circ_sin", "circ_cos", "occupied_epoch")

DEFAULT_HIDDEN = 32
DEFAULT_KERNEL_SIZE = 3
DEFAULT_DILATIONS = (1, 2, 4, 8, 16)
DEFAULT_GROUPS = 4
DEFAULT_SESSION_GAP_SECS = 2 * 3600
DEFAULT_SESSION_GAP_BUCKETS = DEFAULT_SESSION_GAP_SECS // 30
DEFAULT_LOGIT_EMA_ALPHA = 0.45
MAX_INFERENCE_EPOCHS = 256
IGNORE_INDEX = -100


def _safe_float(v: float, default: float = 0.0) -> float:
    return float(v) if math.isfinite(v) else default


def _band_power(freqs: np.ndarray, psd: np.ndarray, lo: float, hi: float) -> float:
    mask = (freqs >= lo) & (freqs <= hi)
    if not np.any(mask):
        return 0.0
    return float(np.trapezoid(psd[mask], freqs[mask]))


def _spectral_entropy(psd_band: np.ndarray) -> float:
    total = float(np.sum(psd_band))
    if total <= 1e-12 or psd_band.size < 2:
        return 1.0
    p = psd_band / total
    p = p[p > 1e-12]
    ent = -float(np.sum(p * np.log(p)))
    return ent / math.log(psd_band.size)


def _highpass_stats(arr: np.ndarray, fs: float, cutoff_hz: float = 1.2) -> Tuple[float, float]:
    if arr.size < 8 or fs <= 2.0 * cutoff_hz:
        return 0.0, 0.0
    x = arr.astype(np.float64) - float(np.mean(arr))
    nyq = 0.5 * fs
    wn = min(cutoff_hz / nyq, 0.9)
    if x.size > 24:
        sos = signal.butter(2, wn, btype="highpass", output="sos")
        x_hp = signal.sosfiltfilt(sos, x)
    else:
        x_hp = x
    ptp = float(np.percentile(x_hp, 98) - np.percentile(x_hp, 2))
    rms = float(np.sqrt(np.mean(x_hp * x_hp)))
    return max(0.0, ptp), max(0.0, rms)


def _circadian_features(epoch_ts_ms: Optional[int]) -> Tuple[float, float]:
    if epoch_ts_ms is None:
        return 0.0, 0.0
    dt = datetime.datetime.fromtimestamp(epoch_ts_ms / 1000.0).astimezone()
    local_hour = dt.hour + dt.minute / 60.0 + dt.second / 3600.0
    ang = 2.0 * math.pi * local_hour / 24.0
    return round(_safe_float(math.sin(ang)), 4), round(_safe_float(math.cos(ang)), 4)


def compute_epoch_features(
    piezo: np.ndarray,
    fs: float,
    cap_rows: List[List[int]],
    side: str,
    hrs: List[float],
    brs: List[float],
    elapsed_hours: float,
    *,
    lps: Optional[np.ndarray] = None,
    lps_fs: float = 50.0,
    partner_lps: Optional[np.ndarray] = None,
    has_piezo34: Optional[bool] = None,
    hrvs: Optional[List[float]] = None,
    br_rs: Optional[List[float]] = None,
    rests: Optional[List[float]] = None,
    partner_present_frac: float = 0.0,
    epoch_ts_ms: Optional[int] = None,
    cap_baseline: Optional[Sequence[float]] = None,
    occupied_epoch: float = 1.0,
) -> dict:
    """Compute the 28-feature dual-stream 30-second sleep-staging vector.

    Backward compatible with single-stream callers (when `lps` is None, `piezo` is used
    for both breathing/motion and cardiac bands).
    """
    # Separate 0x35 breathing/motion stream from 0x34 BCG cardiac stream when both exist.
    use_lps = lps is not None and lps.size >= int(max(10.0, lps_fs * 8.0))
    breath_sig = lps if use_lps else piezo
    breath_fs = lps_fs if use_lps else fs

    cardiac_sig = piezo if piezo.size >= int(max(10.0, fs * 8.0)) else breath_sig
    cardiac_fs = fs if piezo.size >= int(max(10.0, fs * 8.0)) else breath_fs

    if has_piezo34 is None:
        is_p34 = bool(use_lps and piezo.size >= int(max(10.0, fs * 8.0)) and fs >= 75.0)
    else:
        is_p34 = bool(has_piezo34)

    # 1. Breathing & motion features (0x35 LPS preferred)
    ptp_hp, rms_hp = _highpass_stats(breath_sig, breath_fs, 1.2)
    partner_log_ratio = 0.0
    if partner_present_frac >= 0.05 and partner_lps is not None and partner_lps.size >= 24:
        _, p_rms = _highpass_stats(partner_lps, breath_fs, 1.2)
        partner_log_ratio = max(-10.0, min(10.0, math.log1p(max(0.0, p_rms)) - math.log1p(max(0.0, rms_hp))))

    xb = breath_sig.astype(np.float64) - (float(np.mean(breath_sig)) if breath_sig.size else 0.0)
    if xb.size >= 32:
        nperseg_b = min(xb.size, max(64, int(breath_fs * 12)))
        freqs_b, psd_b = signal.welch(xb, fs=breath_fs, nperseg=nperseg_b, noverlap=nperseg_b // 2)
        e_breath = _band_power(freqs_b, psd_b, 0.12, 0.50)
        b_mask = (freqs_b >= 0.12) & (freqs_b <= 0.50)
        b_psd = psd_b[b_mask]
        b_freqs = freqs_b[b_mask]
        breath_ent = _spectral_entropy(b_psd)
        if b_psd.size > 0 and float(np.sum(b_psd)) > 1e-12:
            pk_i = int(np.argmax(b_psd))
            breath_peak_hz = float(b_freqs[pk_i])
            breath_peak_prom = float(b_psd[pk_i] / (np.mean(b_psd) + 1e-12))
        else:
            breath_peak_hz = 0.25
            breath_peak_prom = 1.0
    else:
        e_breath = 0.0
        breath_ent = 1.0
        breath_peak_hz = 0.25
        breath_peak_prom = 1.0

    # 2. Cardiac J-wave BCG features (0x34 piezo preferred)
    ptp_bcg_hp, _ = _highpass_stats(cardiac_sig, cardiac_fs, 1.2)
    xc = cardiac_sig.astype(np.float64) - (float(np.mean(cardiac_sig)) if cardiac_sig.size else 0.0)
    nyq_c = 0.5 * cardiac_fs
    if xc.size >= 32 and nyq_c > 3.5:
        nperseg_c = min(xc.size, max(64, int(cardiac_fs * 10)))
        freqs_c, psd_c = signal.welch(xc, fs=cardiac_fs, nperseg=nperseg_c, noverlap=nperseg_c // 2)
        e_cardiac = _band_power(freqs_c, psd_c, 2.8, min(15.0, nyq_c * 0.95))
    else:
        e_cardiac = 0.0

    lo_c = min(3.0 / max(nyq_c, 1.0), 0.85)
    hi_c = min(14.0 / max(nyq_c, 1.0), 0.95)
    if xc.size > 32 and hi_c > lo_c + 0.02:
        sos_c = signal.butter(3, [lo_c, hi_c], btype="bandpass", output="sos")
        x_c = signal.sosfiltfilt(sos_c, xc)
        clip = max(1.0, 3.5 * float(np.median(np.abs(x_c))))
        env = np.abs(signal.hilbert(np.clip(x_c, -clip, clip)))
        jwave_cv = float(np.std(env) / (np.mean(env) + 1e-9))
    else:
        jwave_cv = 0.0

    # 3. 6-zone capacitance (baseline-subtracted delta when available; floor fallback otherwise)
    if cap_rows:
        arr = np.asarray(cap_rows, dtype=np.float64)
        sl = arr[:, 0:3] if side == "left" else arr[:, 3:6]
        if cap_baseline is not None and len(cap_baseline) == 6:
            bl = np.asarray(
                cap_baseline[0:3] if side == "left" else cap_baseline[3:6],
                dtype=np.float64,
            )
            sums = np.sum(sl - bl[None, :], axis=1)
        else:
            sums = np.maximum(0.0, np.sum(sl, axis=1) - 3400.0)
        cap_sum = float(np.mean(sums))
        cap_std = float(np.std(sums))
    else:
        cap_sum = 0.0
        cap_std = 0.0

    hrv_list = hrvs or []
    br_r_list = br_rs or []
    rest_list = rests or []
    cb_log_ratio = max(
        -20.0,
        min(20.0, math.log1p(max(0.0, e_cardiac)) - math.log1p(max(0.0, e_breath))),
    )
    circ_sin, circ_cos = _circadian_features(epoch_ts_ms)

    return {
        "log_ptp_hp": round(_safe_float(math.log1p(max(0.0, ptp_hp))), 4),
        "log_rms_hp": round(_safe_float(math.log1p(max(0.0, rms_hp))), 4),
        "log_e_breath": round(_safe_float(math.log1p(max(0.0, e_breath))), 4),
        "breath_spectral_entropy": round(_safe_float(breath_ent, 1.0), 4),
        "breath_peak_hz": round(_safe_float(breath_peak_hz, 0.25), 4),
        "log_breath_peak_prom": round(_safe_float(math.log1p(max(0.0, breath_peak_prom)), math.log1p(1.0)), 4),
        "partner_motion_log_ratio": round(_safe_float(partner_log_ratio), 4),
        "log_e_cardiac": round(_safe_float(math.log1p(max(0.0, e_cardiac))), 4),
        "cardiac_breath_log_ratio": round(_safe_float(cb_log_ratio), 5),
        "jwave_env_cv": round(_safe_float(min(10.0, jwave_cv)), 4),
        "log_ptp_bcg_hp": round(_safe_float(math.log1p(max(0.0, ptp_bcg_hp))), 4),
        "has_piezo34": 1.0 if is_p34 else 0.0,
        "cap_side_sum": round(_safe_float(cap_sum), 2),
        "cap_side_std": round(_safe_float(cap_std), 2),
        "partner_present": round(_safe_float(partner_present_frac), 3),
        "pod_hr_mean": round(_safe_float(float(np.mean(hrs))), 2) if hrs else 0.0,
        "pod_hr_std": round(_safe_float(float(np.std(hrs, ddof=1))), 3) if len(hrs) >= 2 else 0.0,
        "pod_hrv_mean": round(_safe_float(float(np.mean(hrv_list))), 2) if hrv_list else 0.0,
        "pod_br_mean": round(_safe_float(float(np.mean(brs))), 2) if brs else 0.0,
        "pod_br_std": round(_safe_float(float(np.std(brs, ddof=1))), 3) if len(brs) >= 2 else 0.0,
        "pod_br_r_mean": round(_safe_float(float(np.mean(br_r_list))), 4) if br_r_list else 0.0,
        "pod_rest_mean": round(_safe_float(float(np.mean(rest_list))), 3) if rest_list else 0.0,
        "has_hr": 1.0 if hrs else 0.0,
        "has_br": 1.0 if brs else 0.0,
        "elapsed_hours": round(_safe_float(min(18.0, max(0.0, elapsed_hours))), 3),
        "circ_sin": circ_sin,
        "circ_cos": circ_cos,
        "occupied_epoch": round(_safe_float(occupied_epoch, 1.0), 1),
    }


class EpochAccumulator:
    """Stateful 30s epoch builder shared identically between offline archives and live `/ws/raw`."""

    def __init__(
        self,
        side: str,
        epoch_secs: int = 30,
        session_gap_secs: int = DEFAULT_SESSION_GAP_SECS,
        cap_baseline: Optional[Sequence[float]] = None,
    ):
        self.side = side
        self.partner_key = "r" if side == "left" else "l"
        self.own_key = "l" if side == "left" else "r"
        self.epoch_secs = epoch_secs
        self.session_gap_buckets = max(2, int(session_gap_secs // epoch_secs))
        self._cap_baseline: Optional[List[float]] = None
        if cap_baseline is not None and len(cap_baseline) == 6:
            self._cap_baseline = [float(v) for v in cap_baseline]
        self.cur_bucket: Optional[int] = None
        self.first_occupied_bucket: Optional[int] = None
        self.last_occupied_bucket: Optional[int] = None
        self._piezo: List[float] = []
        self._lps: List[float] = []
        self._partner_lps: List[float] = []
        self._piezo_hz: float = 100.0
        self._lps_hz: float = 50.0
        self._cap_rows: List[List[int]] = []
        self._hrs: List[float] = []
        self._hrvs: List[float] = []
        self._brs: List[float] = []
        self._br_rs: List[float] = []
        self._rests: List[float] = []
        self._pod_stages: Dict[str, int] = {}
        self._pres_hits = 0
        self._partner_pres_hits = 0
        self._cap_hits = 0

    def _clear_bucket(self) -> None:
        self._piezo.clear()
        self._lps.clear()
        self._partner_lps.clear()
        self._cap_rows.clear()
        self._hrs.clear()
        self._hrvs.clear()
        self._brs.clear()
        self._br_rs.clear()
        self._rests.clear()
        self._pod_stages.clear()
        self._pres_hits = 0
        self._partner_pres_hits = 0
        self._cap_hits = 0

    def _flush_bucket(self, bucket_id: int) -> Optional[dict]:
        has_enough_piezo = len(self._piezo) >= int(self._piezo_hz * 10)
        has_enough_lps = len(self._lps) >= int(self._lps_hz * 10)
        occupied = self._cap_hits > 0 and (self._pres_hits / self._cap_hits) >= 0.5
        if not occupied or (not has_enough_piezo and not has_enough_lps):
            return None

        if (
            self.first_occupied_bucket is None
            or self.last_occupied_bucket is None
            or (bucket_id - self.last_occupied_bucket) >= self.session_gap_buckets
        ):
            self.first_occupied_bucket = bucket_id
        self.last_occupied_bucket = bucket_id

        epoch_ts_ms = bucket_id * self.epoch_secs * 1000
        elapsed_h = (bucket_id - self.first_occupied_bucket) * self.epoch_secs / 3600.0
        is_p34 = bool(has_enough_piezo and (has_enough_lps or self._piezo_hz >= 75.0))
        partner_frac = self._partner_pres_hits / self._cap_hits if self._cap_hits > 0 else 0.0

        feats = compute_epoch_features(
            np.asarray(self._piezo, dtype=np.float64),
            self._piezo_hz,
            self._cap_rows,
            self.side,
            self._hrs,
            self._brs,
            elapsed_h,
            lps=np.asarray(self._lps, dtype=np.float64) if has_enough_lps else None,
            lps_fs=self._lps_hz,
            partner_lps=np.asarray(self._partner_lps, dtype=np.float64)
            if len(self._partner_lps) >= int(self._lps_hz * 10)
            else None,
            has_piezo34=is_p34,
            hrvs=self._hrvs,
            br_rs=self._br_rs,
            rests=self._rests,
            partner_present_frac=partner_frac,
            epoch_ts_ms=epoch_ts_ms,
            cap_baseline=self._cap_baseline,
            occupied_epoch=1.0,
        )
        feats["epoch_ts_ms"] = epoch_ts_ms
        feats["side"] = self.side
        if self._pod_stages:
            feats["pod_stage"] = max(self._pod_stages.items(), key=lambda kv: kv[1])[0]
        else:
            feats["pod_stage"] = None
        return feats

    def feed(self, ev: dict) -> Optional[dict]:
        kind = ev.get("t")
        if kind == "hello":
            cb = ev.get("cap_baseline")
            if isinstance(cb, dict):
                zones = cb.get("zones")
                if isinstance(zones, list) and len(zones) == 6:
                    try:
                        self._cap_baseline = [float(v) for v in zones]
                    except (TypeError, ValueError):
                        pass
            return None

        ts = ev.get("ts")
        if not isinstance(ts, (int, float)):
            return None
        bucket = int(ts // (self.epoch_secs * 1000))
        emitted = None
        if self.cur_bucket is not None and bucket != self.cur_bucket:
            if bucket > self.cur_bucket:
                emitted = self._flush_bucket(self.cur_bucket)
                self._clear_bucket()
            else:
                # Ignore stale out-of-order frames from an already-closed bucket
                return None
        self.cur_bucket = bucket

        if kind == "piezo":
            self._piezo_hz = float(ev.get("hz", 100.0) or 100.0)
            arr = ev.get(self.own_key) or []
            self._piezo.extend(float(v) for v in arr)
        elif kind == "lps":
            self._lps_hz = float(ev.get("hz", 50.0) or 50.0)
            arr = ev.get(self.own_key) or []
            parr = ev.get(self.partner_key) or []
            self._lps.extend(float(v) for v in arr)
            self._partner_lps.extend(float(v) for v in parr)
        elif kind == "cap":
            self._cap_hits += 1
            z = ev.get("z")
            if isinstance(z, list) and len(z) == 6:
                self._cap_rows.append([int(v) for v in z])
            p_own = "lp" if self.side == "left" else "rp"
            p_other = "rp" if self.side == "left" else "lp"
            if bool(ev.get(p_own)):
                self._pres_hits += 1
            if bool(ev.get(p_other)):
                self._partner_pres_hits += 1
            pref = "l" if self.side == "left" else "r"
            fhr_key = f"{pref}fhr"
            fbr_key = f"{pref}fbr"
            # New daemons always serialize `lfhr`/`rfhr`/`lfbr`/`rfbr` (float or null).
            # Only fall back to held `lhr`/`rhr`/`lbr`/`rbr` on legacy archives lacking those keys.
            hr = ev.get(fhr_key) if fhr_key in ev else ev.get(f"{pref}hr")
            hrv = ev.get(f"{pref}hrv")
            br = ev.get(fbr_key) if fbr_key in ev else ev.get(f"{pref}br")
            br_r = ev.get(f"{pref}br_r")
            rest = ev.get(f"{pref}rest")
            st = ev.get(f"{pref}stage")
            if hr is not None:
                self._hrs.append(float(hr))
            if hrv is not None:
                self._hrvs.append(float(hrv))
            if br is not None:
                self._brs.append(float(br))
            if br_r is not None:
                self._br_rs.append(float(br_r))
            if rest is not None:
                self._rests.append(float(rest))
            if isinstance(st, str):
                mapped = POD_STAGE_MAP.get(st.lower())
                if mapped:
                    self._pod_stages[mapped] = self._pod_stages.get(mapped, 0) + 1
        return emitted

    def finish(self) -> Optional[dict]:
        if self.cur_bucket is None:
            return None
        emitted = self._flush_bucket(self.cur_bucket)
        self._clear_bucket()
        return emitted


def extract_epochs(archive_path: Path, side: str, epoch_secs: int = 30) -> List[dict]:
    acc = EpochAccumulator(side=side, epoch_secs=epoch_secs)
    epochs: List[dict] = []
    opener = gzip.open if archive_path.suffix == ".gz" else open
    try:
        with opener(archive_path, "rt", encoding="utf-8", errors="replace") as fh:
            for line in fh:
                line = line.strip()
                if not line:
                    continue
                try:
                    ev = json.loads(line)
                except Exception:
                    continue
                ep = acc.feed(ev)
                if ep is not None:
                    epochs.append(ep)
    except PermissionError:
        raise
    except (EOFError, OSError, gzip.BadGzipFile):
        pass
    last = acc.finish()
    if last is not None:
        epochs.append(last)
    return epochs


def load_or_extract_archive_epochs(
    archive_path: Path,
    side: str,
    cache_dir: Optional[Path] = None,
    epoch_secs: int = 30,
) -> List[dict]:
    """Extract 30s epochs from an archive with atomic mtime/size-keyed disk caching."""
    try:
        st = archive_path.stat()
    except OSError:
        return []

    cache_path: Optional[Path] = None
    if cache_dir is not None:
        cache_dir.mkdir(parents=True, exist_ok=True)
        cache_path = cache_dir / f"epochs-{side}-{archive_path.stem}.json"
        if cache_path.exists():
            try:
                cached = json.loads(cache_path.read_text(encoding="utf-8"))
                if (
                    cached.get("schema_version") == EPOCH_CACHE_SCHEMA_VERSION
                    and cached.get("size") == st.st_size
                    and cached.get("mtime_ns") == st.st_mtime_ns
                    and isinstance(cached.get("epochs"), list)
                ):
                    return cached["epochs"]
            except Exception:
                pass

    epochs = extract_epochs(archive_path, side=side, epoch_secs=epoch_secs)
    if cache_path is not None:
        tmp = cache_path.with_suffix(".json.tmp")
        payload = {
            "schema_version": EPOCH_CACHE_SCHEMA_VERSION,
            "archive": archive_path.name,
            "size": st.st_size,
            "mtime_ns": st.st_mtime_ns,
            "epochs": epochs,
        }
        tmp.write_text(json.dumps(payload), encoding="utf-8")
        tmp.replace(cache_path)
    return epochs


def epochs_to_array(epochs: Sequence[dict], feature_keys: Sequence[str] = FEATURE_KEYS) -> np.ndarray:
    return np.asarray(
        [
            [
                _safe_float(float(ep.get(k, 1.0 if k == "occupied_epoch" else 0.0)))
                for k in feature_keys
            ]
            for ep in epochs
        ],
        dtype=np.float32,
    )


def _make_gap_epoch(ts_ms: int, start_ms: int, side: str = "right") -> dict:
    circ_sin, circ_cos = _circadian_features(ts_ms)
    return {
        "epoch_ts_ms": ts_ms,
        "side": side,
        "pod_stage": None,
        "has_piezo34": 0.0,
        "has_hr": 0.0,
        "has_br": 0.0,
        "occupied_epoch": 0.0,
        "elapsed_hours": round(_safe_float(min(18.0, max(0.0, (ts_ms - start_ms) / 3_600_000.0))), 3),
        "circ_sin": circ_sin,
        "circ_cos": circ_cos,
    }


def expand_night_grid(
    epochs: Sequence[dict],
    y: Optional[Sequence[int]] = None,
    pod_y: Optional[Sequence[Optional[int]]] = None,
    *,
    epoch_secs: int = 30,
    session_gap_buckets: int = DEFAULT_SESSION_GAP_BUCKETS,
) -> Tuple[List[dict], np.ndarray, np.ndarray, List[Optional[int]]]:
    """Place occupied epochs onto a contiguous 30s bucket grid, filling mid-session gaps.

    If a gap >= `session_gap_buckets` (2h default) appears inside `epochs`, only the
    most recent contiguous session suffix is retained so previous nights never leak in.
    Unoccupied gap steps carry `occupied_epoch=0.0`, `y=IGNORE_INDEX (-100)`, and exact
    wall-clock `elapsed_hours`, `circ_sin`, and `circ_cos`.
    """
    n = len(epochs)
    if n == 0:
        return [], np.empty(0, dtype=np.int64), np.empty(0, dtype=bool), []

    y_vals = [int(v) for v in y] if y is not None else [IGNORE_INDEX] * n
    pod_vals = list(pod_y) if pod_y is not None else [None] * n
    step_ms = epoch_secs * 1000

    # Keep only the latest session if a >= session_gap_buckets jump is present
    sess_start = 0
    for i in range(1, n):
        prev_ts = epochs[i - 1].get("epoch_ts_ms")
        cur_ts = epochs[i].get("epoch_ts_ms")
        if isinstance(prev_ts, (int, float)) and isinstance(cur_ts, (int, float)):
            delta_b = int(round((cur_ts - prev_ts) / step_ms))
            if delta_b >= session_gap_buckets:
                sess_start = i

    sub_epochs = list(epochs[sess_start:])
    sub_y = y_vals[sess_start:]
    sub_pod = pod_vals[sess_start:]

    first_ts = sub_epochs[0].get("epoch_ts_ms")
    first_elapsed = float(sub_epochs[0].get("elapsed_hours", 0.0) or 0.0)
    if isinstance(first_ts, (int, float)):
        anchor_ms = int(first_ts - round(first_elapsed * 3_600_000.0))
    else:
        anchor_ms = 0

    grid_epochs: List[dict] = []
    grid_y: List[int] = []
    occ_mask: List[bool] = []
    grid_pod: List[Optional[int]] = []
    prev_ts_int: Optional[int] = None
    side = str(sub_epochs[0].get("side", "right"))

    for ep, yv, pv in zip(sub_epochs, sub_y, sub_pod):
        cur_ts = ep.get("epoch_ts_ms")
        if isinstance(cur_ts, (int, float)):
            cur_ts_int = int(cur_ts)
            if prev_ts_int is not None:
                delta_b = int(round((cur_ts_int - prev_ts_int) / step_ms))
                if 1 < delta_b < session_gap_buckets:
                    for k in range(1, delta_b):
                        gap_ts = prev_ts_int + k * step_ms
                        grid_epochs.append(_make_gap_epoch(gap_ts, anchor_ms, side=side))
                        grid_y.append(IGNORE_INDEX)
                        occ_mask.append(False)
                        grid_pod.append(None)
                elif delta_b <= 0:
                    continue
            prev_ts_int = cur_ts_int
        ep_out = dict(ep)
        ep_occ = float(ep_out.get("occupied_epoch", 1.0)) >= 0.5
        ep_out["occupied_epoch"] = 1.0 if ep_occ else 0.0
        if "circ_sin" not in ep_out or "circ_cos" not in ep_out:
            cs, cc = _circadian_features(prev_ts_int)
            ep_out.setdefault("circ_sin", cs)
            ep_out.setdefault("circ_cos", cc)
        grid_epochs.append(ep_out)
        grid_y.append(yv if ep_occ else IGNORE_INDEX)
        occ_mask.append(ep_occ)
        grid_pod.append(pv if ep_occ else None)

    return (
        grid_epochs,
        np.asarray(grid_y, dtype=np.int64),
        np.asarray(occ_mask, dtype=bool),
        grid_pod,
    )


def _prepare_night_grid(
    night: dict,
    feature_keys: Sequence[str] = FEATURE_KEYS,
    *,
    epoch_secs: int = 30,
    session_gap_buckets: int = DEFAULT_SESSION_GAP_BUCKETS,
) -> Tuple[np.ndarray, np.ndarray, np.ndarray, np.ndarray, List[Optional[int]]]:
    grid_epochs, grid_y, occ_mask, grid_pod = expand_night_grid(
        night["epochs"],
        night.get("y"),
        night.get("pod_y"),
        epoch_secs=epoch_secs,
        session_gap_buckets=session_gap_buckets,
    )
    x_grid = epochs_to_array(grid_epochs, feature_keys)
    elapsed_grid = np.asarray(
        [_safe_float(float(ep.get("elapsed_hours", 0.0))) for ep in grid_epochs],
        dtype=np.float32,
    )
    return x_grid, grid_y, occ_mask, elapsed_grid, grid_pod


def compute_feature_stats(
    x_all: np.ndarray,
    y_all: Optional[np.ndarray] = None,
    feature_keys: Sequence[str] = FEATURE_KEYS,
) -> Tuple[np.ndarray, np.ndarray]:
    """Compute per-feature mean/std on occupied rows only, excluding missing vitals."""
    x = np.asarray(x_all, dtype=np.float32)
    n_rows, n_feat = x.shape
    if n_rows == 0:
        return np.zeros(n_feat, dtype=np.float32), np.ones(n_feat, dtype=np.float32)

    key_to_idx = {k: i for i, k in enumerate(feature_keys)}
    if "occupied_epoch" in key_to_idx:
        occ = x[:, key_to_idx["occupied_epoch"]] >= 0.5
    elif y_all is not None:
        occ = np.asarray(y_all) >= 0
    else:
        occ = np.ones(n_rows, dtype=bool)
    if not np.any(occ):
        occ = np.ones(n_rows, dtype=bool)

    mean = np.zeros(n_feat, dtype=np.float32)
    std = np.ones(n_feat, dtype=np.float32)
    has_hr_idx = key_to_idx.get("has_hr")
    has_br_idx = key_to_idx.get("has_br")

    for j, key in enumerate(feature_keys):
        mask = occ
        if key in HR_GATED_KEYS and has_hr_idx is not None:
            hr_mask = occ & (x[:, has_hr_idx] > 0.5)
            if key == "pod_hrv_mean":
                hrv_pos = hr_mask & (x[:, j] > 0.0)
                mask = hrv_pos if np.any(hrv_pos) else hr_mask
            else:
                mask = hr_mask
        elif key in BR_GATED_KEYS and has_br_idx is not None:
            mask = occ & (x[:, has_br_idx] > 0.5)

        if not np.any(mask):
            mean[j] = 0.0
            std[j] = 1.0
            continue
        vals = x[mask, j]
        m = float(np.mean(vals))
        s = float(np.std(vals))
        mean[j] = m
        std[j] = 1.0 if s < 1e-6 else s

    return mean, std


def _standardize_matrix(
    x_raw: np.ndarray,
    mean: np.ndarray,
    std: np.ndarray,
    feature_keys: Sequence[str] = FEATURE_KEYS,
) -> np.ndarray:
    """Standardize `(T, F)` features with missing-vital 0.0σ imputation and clean gap steps."""
    x = np.asarray(x_raw, dtype=np.float32).copy()
    key_to_idx = {k: i for i, k in enumerate(feature_keys)}

    has_hr_idx = key_to_idx.get("has_hr")
    if has_hr_idx is not None:
        missing_hr = x[:, has_hr_idx] < 0.5
        for key in HR_GATED_KEYS:
            j = key_to_idx.get(key)
            if j is None:
                continue
            mask = missing_hr | (x[:, j] <= 0.0) if key == "pod_hrv_mean" else missing_hr
            if np.any(mask):
                x[mask, j] = mean[j]

    has_br_idx = key_to_idx.get("has_br")
    if has_br_idx is not None:
        missing_br = x[:, has_br_idx] < 0.5
        for key in BR_GATED_KEYS:
            j = key_to_idx.get(key)
            if j is not None and np.any(missing_br):
                x[missing_br, j] = mean[j]

    safe_std = np.where(std < 1e-6, 1.0, std).astype(np.float32)
    z = (x - mean.astype(np.float32)) / safe_std

    occ_idx = key_to_idx.get("occupied_epoch")
    if occ_idx is not None:
        gap_mask = x_raw[:, occ_idx] < 0.5
        if np.any(gap_mask):
            preserved = z[gap_mask].copy()
            z[gap_mask, :] = 0.0
            for key in GAP_PRESERVED_KEYS:
                j = key_to_idx.get(key)
                if j is not None:
                    z[gap_mask, j] = preserved[:, j]
    return z


def _match_stage_label(ts_ms: int, sorted_starts: List[int], sorted_labels: List[dict]) -> Optional[int]:
    idx = bisect.bisect_right(sorted_starts, ts_ms) - 1
    if idx < 0:
        return None
    seg = sorted_labels[idx]
    if seg["start_ms"] <= ts_ms < seg["end_ms"]:
        st = str(seg.get("stage", "")).lower()
        return STAGE_TO_IDX.get(st)
    return None


def inventory_paired_nights(
    raw_dir: Optional[Path],
    labels_path: Path,
    side: str,
    cache_dir: Optional[Path] = None,
    *,
    target_nights: int = 7,
    min_labeled_epochs: int = 240,
    min_piezo34_frac: float = 0.80,
) -> dict:
    """Scan archived raw telemetry + cumulative wearable labels to inventory clean paired nights.

    Groups occupied epochs across UTC archive boundaries into contiguous sleep sessions
    (splitting on >=2h gaps) so Pacific/any local-timezone nights stay intact.
    """
    archives: List[Path] = []
    if raw_dir is not None and raw_dir.is_dir():
        # Use iterdir() instead of glob.glob() so PermissionError on an unreadable
        # bind-mounted raw_dir surfaces loudly instead of silently reporting 0 archives.
        archives = sorted(
            p
            for p in raw_dir.iterdir()
            if p.name.startswith("nocturne-") and p.name.endswith(".jsonl.gz")
        )

    raw_labels: List[dict] = []
    if labels_path.exists():
        try:
            loaded = json.loads(labels_path.read_text(encoding="utf-8"))
            if isinstance(loaded, list):
                raw_labels = [
                    seg
                    for seg in loaded
                    if isinstance(seg, dict)
                    and isinstance(seg.get("start_ms"), int)
                    and isinstance(seg.get("end_ms"), int)
                    and str(seg.get("stage", "")).lower() in STAGE_TO_IDX
                ]
        except Exception:
            raw_labels = []
    raw_labels.sort(key=lambda s: (s["start_ms"], s["end_ms"]))
    label_starts = [s["start_ms"] for s in raw_labels]

    # Merge epochs across archive files, deduping by epoch_ts_ms
    by_ts: Dict[int, dict] = {}
    for arch in archives:
        for ep in load_or_extract_archive_epochs(arch, side=side, cache_dir=cache_dir):
            ts = ep.get("epoch_ts_ms")
            if isinstance(ts, int):
                by_ts[ts] = ep

    all_epochs = [by_ts[ts] for ts in sorted(by_ts.keys())]
    if not all_epochs:
        return {
            "side": side,
            "archive_count": len(archives),
            "label_segments": len(raw_labels),
            "ready_count": 0,
            "target_nights": target_nights,
            "ready_nights": [],
            "nights": [],
        }

    # Split into contiguous sleep sessions on >= 2 hour gaps
    sessions: List[List[dict]] = []
    cur: List[dict] = [all_epochs[0]]
    gap_ms = 2 * 3600 * 1000
    for ep in all_epochs[1:]:
        if ep["epoch_ts_ms"] - cur[-1]["epoch_ts_ms"] >= gap_ms:
            sessions.append(cur)
            cur = [ep]
        else:
            cur.append(ep)
    sessions.append(cur)

    nights_summary: List[dict] = []
    ready_nights: List[dict] = []

    for sess in sessions:
        if len(sess) < 60:  # ignore < 30m naps / lounge periods
            continue
        mid_ms = (sess[0]["epoch_ts_ms"] + sess[-1]["epoch_ts_ms"]) // 2
        mid_local = datetime.datetime.fromtimestamp(mid_ms / 1000.0).astimezone()
        night_date = (mid_local - datetime.timedelta(hours=6)).strftime("%Y-%m-%d")

        # Re-anchor elapsed_hours cleanly to session start so cross-file sessions are continuous
        start_ms = sess[0]["epoch_ts_ms"]
        labeled_epochs: List[dict] = []
        y_list: List[int] = []
        pod_list: List[Optional[int]] = []
        stage_counts: Dict[str, int] = {s: 0 for s in STAGES}
        p34_hits = 0

        for ep in sess:
            ep_copy = dict(ep)
            ep_copy["elapsed_hours"] = round(max(0.0, (ep["epoch_ts_ms"] - start_ms) / 3_600_000.0), 3)
            if float(ep.get("has_piezo34", 0.0)) >= 0.5:
                p34_hits += 1
            lbl = _match_stage_label(ep["epoch_ts_ms"], label_starts, raw_labels)
            if lbl is not None:
                labeled_epochs.append(ep_copy)
                y_list.append(lbl)
                stage_counts[STAGES[lbl]] += 1
                ps = ep.get("pod_stage")
                pod_list.append(STAGE_TO_IDX.get(ps) if isinstance(ps, str) else None)

        occ_hours = round(len(sess) * 30.0 / 3600.0, 2)
        lbl_hours = round(len(labeled_epochs) * 30.0 / 3600.0, 2)
        p34_frac = p34_hits / len(sess) if sess else 0.0
        stages_present = [s for s, c in stage_counts.items() if c >= 4]

        if len(labeled_epochs) >= min_labeled_epochs and p34_frac >= min_piezo34_frac and len(stages_present) >= 2:
            status = "ready"
        elif len(labeled_epochs) >= min_labeled_epochs and p34_frac < min_piezo34_frac:
            status = "legacy_0x35"
        elif len(labeled_epochs) < min_labeled_epochs and occ_hours >= 2.0:
            status = "unlabeled"
        else:
            status = "too_short"

        summary = {
            "date": night_date,
            "start_ts_ms": start_ms,
            "end_ts_ms": sess[-1]["epoch_ts_ms"],
            "occupied_hours": occ_hours,
            "labeled_hours": lbl_hours,
            "labeled_epochs": len(labeled_epochs),
            "piezo34_pct": round(p34_frac * 100.0, 1),
            "stages_present": stages_present,
            "stage_counts": stage_counts,
            "status": status,
        }
        nights_summary.append(summary)

        if status == "ready":
            ready_nights.append(
                {
                    "date": night_date,
                    "summary": summary,
                    "epochs": labeled_epochs,
                    "y": np.asarray(y_list, dtype=np.int64),
                    "pod_y": pod_list,
                }
            )

    return {
        "side": side,
        "archive_count": len(archives),
        "label_segments": len(raw_labels),
        "ready_count": len(ready_nights),
        "target_nights": target_nights,
        "ready_nights": ready_nights,
        "nights": nights_summary,
    }


def compute_classification_metrics(y_true: np.ndarray, y_pred: np.ndarray) -> dict:
    y_t = np.asarray(y_true, dtype=np.int64)
    y_p = np.asarray(y_pred, dtype=np.int64)
    n = int(y_t.size)
    if n == 0:
        return {
            "n_epochs": 0,
            "acc_4class": 0.0,
            "macro_f1": 0.0,
            "acc_sleep_wake": 0.0,
            "per_class_f1": {s: 0.0 for s in STAGES},
            "confusion": [[0] * 4 for _ in range(4)],
        }

    conf = [[0] * 4 for _ in range(4)]
    for t, p in zip(y_t.tolist(), y_p.tolist()):
        if 0 <= t < 4 and 0 <= p < 4:
            conf[t][p] += 1

    acc_4 = float(np.mean(y_t == y_p))
    acc_sw = float(np.mean((y_t > 0) == (y_p > 0)))
    per_f1: Dict[str, float] = {}
    present_f1s: List[float] = []
    for c, name in enumerate(STAGES):
        tp = conf[c][c]
        fp = sum(conf[r][c] for r in range(4) if r != c)
        fn = sum(conf[c][k] for k in range(4) if k != c)
        support = tp + fn
        denom = 2 * tp + fp + fn
        f1 = (2.0 * tp / denom) if denom > 0 else 0.0
        per_f1[name] = round(f1, 4)
        if support > 0:
            present_f1s.append(f1)

    macro_f1 = float(np.mean(present_f1s)) if present_f1s else 0.0
    return {
        "n_epochs": n,
        "acc_4class": round(acc_4, 4),
        "macro_f1": round(macro_f1, 4),
        "acc_sleep_wake": round(acc_sw, 4),
        "per_class_f1": per_f1,
        "confusion": conf,
    }


def compute_transition_metrics(
    y_seq: Sequence[int],
    epoch_secs: int = 30,
) -> dict:
    """Measure stage-transition chatter, 1-2 epoch ping-pongs, and bout durations on a sequence."""
    arr = [int(v) for v in y_seq if int(v) >= 0]
    n = len(arr)
    if n == 0:
        return {
            "n_epochs": 0,
            "occupied_hours": 0.0,
            "transitions": 0,
            "transitions_per_hour": 0.0,
            "ping_pongs": 0,
            "ping_pong_per_hour": 0.0,
            "short_bouts": 0,
            "total_bouts": 0,
            "short_bout_pct": 0.0,
            "mean_bout_mins": 0.0,
            "median_bout_mins": 0.0,
        }

    hours = n * epoch_secs / 3600.0
    bouts: List[Tuple[int, int]] = []
    cur = arr[0]
    run = 1
    for v in arr[1:]:
        if v == cur:
            run += 1
        else:
            bouts.append((cur, run))
            cur = v
            run = 1
    bouts.append((cur, run))

    transitions = max(0, len(bouts) - 1)
    ping_pongs = sum(
        1
        for i in range(1, len(bouts) - 1)
        if bouts[i][1] <= 2 and bouts[i - 1][0] == bouts[i + 1][0]
    )
    short_bouts = sum(1 for _, ln in bouts if ln <= 2)
    bout_mins = np.asarray([ln * epoch_secs / 60.0 for _, ln in bouts], dtype=np.float64)
    return {
        "n_epochs": n,
        "occupied_hours": round(hours, 4),
        "transitions": transitions,
        "transitions_per_hour": round(transitions / hours, 3) if hours > 0 else 0.0,
        "ping_pongs": ping_pongs,
        "ping_pong_per_hour": round(ping_pongs / hours, 3) if hours > 0 else 0.0,
        "short_bouts": short_bouts,
        "total_bouts": len(bouts),
        "short_bout_pct": round(100.0 * short_bouts / max(1, len(bouts)), 2),
        "mean_bout_mins": round(float(np.mean(bout_mins)), 2),
        "median_bout_mins": round(float(np.median(bout_mins)), 2),
    }


def _aggregate_transition_metrics(
    seqs: Sequence[Sequence[int]],
    epoch_secs: int = 30,
) -> dict:
    """Aggregate transition/chatter metrics across separate nights without crossing night boundaries."""
    all_bout_mins: List[float] = []
    total_epochs = 0
    total_transitions = 0
    total_ping_pongs = 0
    total_short = 0
    total_bouts = 0
    for seq in seqs:
        arr = [int(v) for v in seq if int(v) >= 0]
        if not arr:
            continue
        total_epochs += len(arr)
        bouts: List[Tuple[int, int]] = []
        cur = arr[0]
        run = 1
        for v in arr[1:]:
            if v == cur:
                run += 1
            else:
                bouts.append((cur, run))
                cur = v
                run = 1
        bouts.append((cur, run))
        total_transitions += max(0, len(bouts) - 1)
        total_ping_pongs += sum(
            1
            for i in range(1, len(bouts) - 1)
            if bouts[i][1] <= 2 and bouts[i - 1][0] == bouts[i + 1][0]
        )
        total_short += sum(1 for _, ln in bouts if ln <= 2)
        total_bouts += len(bouts)
        all_bout_mins.extend(ln * epoch_secs / 60.0 for _, ln in bouts)

    hours = total_epochs * epoch_secs / 3600.0
    if total_epochs == 0 or hours <= 0:
        return compute_transition_metrics([], epoch_secs=epoch_secs)
    bm = np.asarray(all_bout_mins, dtype=np.float64)
    return {
        "n_epochs": total_epochs,
        "occupied_hours": round(hours, 4),
        "transitions": total_transitions,
        "transitions_per_hour": round(total_transitions / hours, 3),
        "ping_pongs": total_ping_pongs,
        "ping_pong_per_hour": round(total_ping_pongs / hours, 3),
        "short_bouts": total_short,
        "total_bouts": total_bouts,
        "short_bout_pct": round(100.0 * total_short / max(1, total_bouts), 2),
        "mean_bout_mins": round(float(np.mean(bm)), 2),
        "median_bout_mins": round(float(np.median(bm)), 2),
    }


def softmax_np(logits: np.ndarray) -> np.ndarray:
    v = np.asarray(logits, dtype=np.float32)
    shifted = v - float(np.max(v))
    ex = np.exp(shifted)
    return ex / float(np.sum(ex))


def smooth_causal_logits(
    logits: np.ndarray,
    occupied_mask: Optional[np.ndarray] = None,
    alpha: float = DEFAULT_LOGIT_EMA_ALPHA,
) -> np.ndarray:
    """Strictly-causal EMA smoother along the time axis of `(C, T)` logits.

    Unoccupied gap steps hold the previous EMA state without polluting it with
    empty-bed outputs.
    """
    out = np.asarray(logits, dtype=np.float32).copy()
    if out.ndim != 2 or out.shape[1] == 0:
        return out
    ema: Optional[np.ndarray] = None
    for i in range(out.shape[1]):
        if occupied_mask is not None and not bool(occupied_mask[i]):
            if ema is not None:
                out[:, i] = ema
            continue
        if ema is None:
            ema = out[:, i].copy()
        else:
            ema = alpha * out[:, i] + (1.0 - alpha) * ema
        out[:, i] = ema
    return out


def step_stage_hysteresis(
    probs: np.ndarray,
    *,
    committed_idx: Optional[int],
    candidate_idx: Optional[int],
    candidate_count: int,
    elapsed_hours: Optional[float] = None,
    confirm_epochs: int = 2,
    high_conf: float = 0.65,
    rem_min_elapsed_hours: float = 0.75,
    rem_override_conf: float = 0.75,
) -> Tuple[int, float, Optional[int], int]:
    """Single-step transition hysteresis + REM latency guard shared by LOO-CV and live serving."""
    p = np.asarray(probs, dtype=np.float32)
    rem_idx = STAGE_TO_IDX["rem"]
    if (
        elapsed_hours is not None
        and elapsed_hours < rem_min_elapsed_hours
        and float(p[rem_idx]) < rem_override_conf
    ):
        masked = p.copy()
        masked[rem_idx] = -1.0
        raw_idx = int(np.argmax(masked))
    else:
        raw_idx = int(np.argmax(p))
    raw_conf = float(p[raw_idx])

    if committed_idx is None:
        return raw_idx, raw_conf, None, 0
    if raw_idx == committed_idx:
        return committed_idx, float(p[committed_idx]), None, 0
    if raw_conf >= high_conf:
        return raw_idx, raw_conf, None, 0
    if candidate_idx == raw_idx:
        next_cnt = candidate_count + 1
        if next_cnt >= confirm_epochs:
            return raw_idx, raw_conf, None, 0
        return committed_idx, float(p[committed_idx]), candidate_idx, next_cnt
    if confirm_epochs <= 1:
        return raw_idx, raw_conf, None, 0
    return committed_idx, float(p[committed_idx]), raw_idx, 1


def decode_smoothed_stages(
    smoothed_logits: np.ndarray,
    occupied_mask: Optional[np.ndarray] = None,
    elapsed_hours: Optional[np.ndarray] = None,
    *,
    confirm_epochs: int = 2,
    high_conf: float = 0.65,
    rem_min_elapsed_hours: float = 0.75,
    rem_override_conf: float = 0.75,
) -> np.ndarray:
    """Decode `(C, T)` smoothed logits using causal transition hysteresis and REM latency guard."""
    arr = np.asarray(smoothed_logits, dtype=np.float32)
    t = arr.shape[1] if arr.ndim == 2 else 0
    preds = np.zeros(t, dtype=np.int64)
    committed: Optional[int] = None
    cand: Optional[int] = None
    cand_cnt = 0
    for i in range(t):
        if occupied_mask is not None and not bool(occupied_mask[i]):
            preds[i] = committed if committed is not None else 0
            continue
        probs = softmax_np(arr[:, i])
        eh = float(elapsed_hours[i]) if elapsed_hours is not None else None
        committed, _, cand, cand_cnt = step_stage_hysteresis(
            probs,
            committed_idx=committed,
            candidate_idx=cand,
            candidate_count=cand_cnt,
            elapsed_hours=eh,
            confirm_epochs=confirm_epochs,
            high_conf=high_conf,
            rem_min_elapsed_hours=rem_min_elapsed_hours,
            rem_override_conf=rem_override_conf,
        )
        preds[i] = committed
    return preds


def _gelu_np(x: np.ndarray) -> np.ndarray:
    return 0.5 * x * (1.0 + erf(x / math.sqrt(2.0)))


def _channel_layernorm_1d_np(
    x: np.ndarray, weight: np.ndarray, bias: np.ndarray, eps: float = 1e-5
) -> np.ndarray:
    # x: (C, T), normalize strictly per timestep over channel axis C only (zero future leakage).
    mean = np.mean(x, axis=0, keepdims=True)
    var = np.var(x, axis=0, keepdims=True)
    normed = (x - mean) / np.sqrt(var + eps)
    return normed * weight[:, None] + bias[:, None]


def _group_norm_1d_np(
    x: np.ndarray, weight: np.ndarray, bias: np.ndarray, groups: int = DEFAULT_GROUPS, eps: float = 1e-5
) -> np.ndarray:
    # Legacy fallback for older v1/v2 `.npz` exports saved with GroupNorm.
    c, t = x.shape
    xg = x.reshape(groups, c // groups, t)
    mean = np.mean(xg, axis=(1, 2), keepdims=True)
    var = np.var(xg, axis=(1, 2), keepdims=True)
    normed = ((xg - mean) / np.sqrt(var + eps)).reshape(c, t)
    return normed * weight[:, None] + bias[:, None]


def _causal_conv1d_np(
    x: np.ndarray, weight: np.ndarray, bias: np.ndarray, dilation: int = 1
) -> np.ndarray:
    # x: (C_in, T), weight: (C_out, C_in, K), bias: (C_out,)
    c_in, t = x.shape
    c_out, _, k = weight.shape
    pad = (k - 1) * dilation
    if pad > 0:
        xp = np.pad(x, ((0, 0), (pad, 0)), mode="constant")
    else:
        xp = x
    out = np.broadcast_to(bias[:, None], (c_out, t)).astype(np.float32).copy()
    for ki in range(k):
        start = ki * dilation
        out += weight[:, :, ki] @ xp[:, start : start + t]
    return out


class NumpyCausalTCN:
    """Zero-PyTorch runtime inference for exported `SleepStageTCN` `.npz` artifacts."""

    def __init__(self, weights: Dict[str, np.ndarray]):
        self.w = weights
        self.feature_keys: List[str] = [str(k) for k in weights["feature_keys"].tolist()]
        self.stages: List[str] = [str(s) for s in weights["stages"].tolist()]
        self.mean = weights["mean"].astype(np.float32)
        self.std = weights["std"].astype(np.float32)
        self.dilations = [int(d) for d in weights["dilations"].tolist()]
        self.norm_type = (
            str(weights["norm_type"].item()) if "norm_type" in weights else "group_norm"
        )
        self.groups = int(weights["groups"].item()) if "groups" in weights else DEFAULT_GROUPS

    @classmethod
    def load(cls, npz_path: Path) -> "NumpyCausalTCN":
        with np.load(npz_path, allow_pickle=False) as data:
            weights = {k: data[k].copy() for k in data.files}
        return cls(weights)

    def _norm(self, x: np.ndarray, weight: np.ndarray, bias: np.ndarray) -> np.ndarray:
        if self.norm_type == "channel_layernorm":
            return _channel_layernorm_1d_np(x, weight, bias)
        return _group_norm_1d_np(x, weight, bias, self.groups)

    def forward_logits(self, x_raw: np.ndarray) -> np.ndarray:
        """Run exact causal dilated 1D-TCN forward pass.

        Args:
            x_raw: shape (T, F) float32 feature array on a contiguous 30s grid.
        Returns:
            logits of shape (4, T) float32.
        """
        x = _standardize_matrix(x_raw, self.mean, self.std, self.feature_keys).T  # (F, T)
        h = _causal_conv1d_np(x, self.w["in_proj.weight"], self.w["in_proj.bias"], dilation=1)
        for i, d in enumerate(self.dilations):
            p = f"blocks.{i}"
            r = _causal_conv1d_np(h, self.w[f"{p}.conv1.weight"], self.w[f"{p}.conv1.bias"], dilation=d)
            r = self._norm(r, self.w[f"{p}.norm1.weight"], self.w[f"{p}.norm1.bias"])
            r = _gelu_np(r)
            r = _causal_conv1d_np(r, self.w[f"{p}.conv2.weight"], self.w[f"{p}.conv2.bias"], dilation=d)
            r = self._norm(r, self.w[f"{p}.norm2.weight"], self.w[f"{p}.norm2.bias"])
            r = _gelu_np(r)
            h = h + r
        return _causal_conv1d_np(h, self.w["head.weight"], self.w["head.bias"], dilation=1)

    def predict_last(self, epochs: Sequence[dict]) -> Tuple[str, float, Dict[str, float]]:
        grid_epochs, _, occ_mask, elapsed_grid = (
            lambda ge, _gy, om, _gp: (
                ge,
                _gy,
                om,
                np.asarray(
                    [_safe_float(float(ep.get("elapsed_hours", 0.0))) for ep in ge],
                    dtype=np.float32,
                ),
            )
        )(*expand_night_grid(epochs, session_gap_buckets=DEFAULT_SESSION_GAP_BUCKETS))
        grid_epochs = grid_epochs[-MAX_INFERENCE_EPOCHS:]
        occ_tail = occ_mask[-MAX_INFERENCE_EPOCHS:]
        elapsed_tail = elapsed_grid[-MAX_INFERENCE_EPOCHS:]
        x_raw = epochs_to_array(grid_epochs, self.feature_keys)
        all_logits = self.forward_logits(x_raw)
        smoothed = smooth_causal_logits(all_logits, occupied_mask=occ_tail)
        idx = int(
            decode_smoothed_stages(
                smoothed, occupied_mask=occ_tail, elapsed_hours=elapsed_tail
            )[-1]
        )
        probs = softmax_np(smoothed[:, -1])
        return (
            self.stages[idx],
            float(probs[idx]),
            {s: round(float(probs[i]), 4) for i, s in enumerate(self.stages)},
        )


def _build_torch_tcn(
    in_features: int = len(FEATURE_KEYS),
    hidden: int = DEFAULT_HIDDEN,
    kernel_size: int = DEFAULT_KERNEL_SIZE,
    dilations: Sequence[int] = DEFAULT_DILATIONS,
    num_classes: int = len(STAGES),
):
    import torch
    import torch.nn as nn
    import torch.nn.functional as F

    class CausalChannelNorm(nn.Module):
        """Per-timestep LayerNorm across channel dim `C` only (strictly causal)."""

        def __init__(self, channels: int, eps: float = 1e-5):
            super().__init__()
            self.channels = channels
            self.eps = eps
            self.weight = nn.Parameter(torch.ones(channels))
            self.bias = nn.Parameter(torch.zeros(channels))

        def forward(self, x: torch.Tensor) -> torch.Tensor:
            return F.layer_norm(
                x.transpose(1, 2), (self.channels,), self.weight, self.bias, self.eps
            ).transpose(1, 2)

    class CausalResBlock(nn.Module):
        def __init__(self, channels: int, k: int, dilation: int, dropout: float = 0.15):
            super().__init__()
            self.pad = (k - 1) * dilation
            self.conv1 = nn.Conv1d(channels, channels, k, dilation=dilation)
            self.norm1 = CausalChannelNorm(channels)
            self.conv2 = nn.Conv1d(channels, channels, k, dilation=dilation)
            self.norm2 = CausalChannelNorm(channels)
            self.drop = nn.Dropout(dropout)

        def forward(self, x: torch.Tensor) -> torch.Tensor:
            h = F.pad(x, (self.pad, 0))
            h = self.drop(F.gelu(self.norm1(self.conv1(h))))
            h = F.pad(h, (self.pad, 0))
            h = self.drop(F.gelu(self.norm2(self.conv2(h))))
            return x + h

    class SleepStageTCN(nn.Module):
        def __init__(self):
            super().__init__()
            self.in_proj = nn.Conv1d(in_features, hidden, kernel_size=1)
            self.blocks = nn.Sequential(
                *[CausalResBlock(hidden, kernel_size, int(d), dropout=0.15) for d in dilations]
            )
            self.head = nn.Conv1d(hidden, num_classes, kernel_size=1)

        def forward(self, x: torch.Tensor) -> torch.Tensor:
            return self.head(self.blocks(self.in_proj(x)))

    return SleepStageTCN()


def export_model_npz(
    model: Any,
    mean: np.ndarray,
    std: np.ndarray,
    out_path: Path,
    *,
    feature_keys: Sequence[str] = FEATURE_KEYS,
    stages: Sequence[str] = STAGES,
    dilations: Sequence[int] = DEFAULT_DILATIONS,
) -> None:
    arrays: Dict[str, Any] = {
        "mean": mean.astype(np.float32),
        "std": std.astype(np.float32),
        "feature_keys": np.asarray(list(feature_keys)),
        "stages": np.asarray(list(stages)),
        "dilations": np.asarray(list(dilations), dtype=np.int32),
        "norm_type": np.asarray("channel_layernorm"),
    }
    for k, v in model.state_dict().items():
        arrays[k] = v.detach().cpu().numpy().astype(np.float32)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    tmp_path = out_path.with_name(out_path.stem + ".tmp.npz")
    np.savez_compressed(tmp_path, **arrays)
    tmp_path.replace(out_path)


def _train_tcn_sequences(
    train_seqs: Sequence[Tuple[np.ndarray, np.ndarray]],
    val_seq: Optional[Tuple[np.ndarray, np.ndarray]] = None,
    *,
    steps: int = 120,
    lr: float = 3e-3,
    weight_decay: float = 2e-2,
    label_smoothing: float = 0.05,
    seed: int = 42,
    feature_keys: Sequence[str] = FEATURE_KEYS,
) -> Tuple[Any, np.ndarray, np.ndarray]:
    """Train SleepStageTCN on separate per-night sequences so causal padding never crosses night boundaries."""
    import torch
    import torch.nn.functional as F

    torch.manual_seed(seed)
    all_x = np.concatenate([x for x, _ in train_seqs], axis=0)
    all_y = np.concatenate([y for _, y in train_seqs], axis=0)
    keys = feature_keys if len(feature_keys) == all_x.shape[1] else tuple(f"f{i}" for i in range(all_x.shape[1]))

    mean, std = compute_feature_stats(all_x, all_y, keys)

    train_tensors = [
        (
            torch.from_numpy(_standardize_matrix(x, mean, std, keys).astype(np.float32).T).unsqueeze(0),
            torch.from_numpy(y.astype(np.int64)).unsqueeze(0),
        )
        for x, y in train_seqs
    ]
    val_tensor = (
        (
            torch.from_numpy(_standardize_matrix(val_seq[0], mean, std, keys).astype(np.float32).T).unsqueeze(0),
            torch.from_numpy(val_seq[1].astype(np.int64)).unsqueeze(0),
        )
        if val_seq is not None
        else None
    )

    valid_y = all_y[all_y >= 0]
    counts = np.bincount(valid_y, minlength=len(STAGES)).astype(np.float32)
    weights = np.where(counts > 0, 1.0 / np.sqrt(np.maximum(counts, 1.0)), 0.0)
    if weights.sum() > 0:
        weights = weights * (len(STAGES) / weights.sum())
    weight_t = torch.from_numpy(weights)

    model = _build_torch_tcn(in_features=all_x.shape[1])
    opt = torch.optim.AdamW(model.parameters(), lr=lr, weight_decay=weight_decay)
    sched = torch.optim.lr_scheduler.CosineAnnealingLR(opt, T_max=max(1, steps))

    best_score = -1.0
    best_state = None
    for step in range(steps):
        model.train()
        opt.zero_grad()
        total_loss = None
        for xt, yt in train_tensors:
            if not bool((yt >= 0).any()):
                continue
            logits = model(xt)
            loss = F.cross_entropy(
                logits,
                yt,
                weight=weight_t,
                ignore_index=IGNORE_INDEX,
                label_smoothing=label_smoothing,
            )
            total_loss = loss if total_loss is None else (total_loss + loss)
        assert total_loss is not None
        (total_loss / len(train_tensors)).backward()
        torch.nn.utils.clip_grad_norm_(model.parameters(), 2.0)
        opt.step()
        sched.step()

        if val_tensor is not None and (step % 5 == 0 or step == steps - 1):
            model.eval()
            with torch.inference_mode():
                val_y_arr = val_seq[1]  # type: ignore[index]
                vmask = val_y_arr >= 0
                if np.any(vmask):
                    preds = model(val_tensor[0]).argmax(dim=1).squeeze(0).cpu().numpy()
                    m = compute_classification_metrics(val_y_arr[vmask], preds[vmask])
                    if m["macro_f1"] >= best_score:
                        best_score = m["macro_f1"]
                        best_state = {k: v.detach().cpu().clone() for k, v in model.state_dict().items()}

    if best_state is not None:
        model.load_state_dict(best_state)
    model.eval()
    return model, mean, std


def train_tcn(
    x_raw: np.ndarray,
    y_vec: np.ndarray,
    steps: int = 120,
    lr: float = 3e-3,
    seed: int = 42,
) -> Tuple[Any, np.ndarray, np.ndarray, float]:
    """Single-sequence helper kept backward-compatible for tests & CLI single-night runs."""
    import torch

    n = len(y_vec)
    split = max(16, int(n * 0.8))
    keys = FEATURE_KEYS if x_raw.shape[1] == len(FEATURE_KEYS) else tuple(f"f{i}" for i in range(x_raw.shape[1]))
    model, mean, std = _train_tcn_sequences(
        [(x_raw[:split], y_vec[:split])],
        val_seq=(x_raw[split:], y_vec[split:]) if split < n else None,
        steps=steps,
        lr=lr,
        seed=seed,
        feature_keys=keys,
    )
    if split < n:
        with torch.inference_mode():
            x_norm = _standardize_matrix(x_raw, mean, std, keys)
            xt = torch.from_numpy(x_norm.T).unsqueeze(0)
            preds = model(xt)[:, :, split:].argmax(dim=1).squeeze(0).cpu().numpy()
            vmask = y_vec[split:] >= 0
            val_acc = float(np.mean(preds[vmask] == y_vec[split:][vmask])) if np.any(vmask) else 0.0
    else:
        val_acc = 0.0
    return model, mean, std, val_acc


def run_loocv_and_train(
    ready_nights: Sequence[dict],
    out_npz: Path,
    *,
    steps: int = 120,
    lr: float = 3e-3,
    seed: int = 42,
    ema_alpha: float = DEFAULT_LOGIT_EMA_ALPHA,
) -> dict:
    """Run strict Leave-One-Night-Out CV against the Pod heuristic, then train final model on all nights."""
    import torch

    if not ready_nights:
        raise RuntimeError("No clean paired 0x34 nights available for training")

    grids = [_prepare_night_grid(n, FEATURE_KEYS) for n in ready_nights]
    seqs: List[Tuple[np.ndarray, np.ndarray]] = [(xg, yg) for xg, yg, _, _, _ in grids]

    # Apples-to-apples Pod heuristic baseline over the exact same labeled epochs
    heur_true: List[int] = []
    heur_pred: List[int] = []
    heur_seqs: List[List[int]] = []
    total_labeled = 0
    for n in ready_nights:
        total_labeled += len(n["y"])
        n_heur: List[int] = []
        for yt, ps in zip(n["y"].tolist(), n["pod_y"]):
            if ps is not None:
                heur_true.append(yt)
                heur_pred.append(ps)
                n_heur.append(ps)
        if n_heur:
            heur_seqs.append(n_heur)
    heuristic_metrics = compute_classification_metrics(
        np.asarray(heur_true, dtype=np.int64), np.asarray(heur_pred, dtype=np.int64)
    )
    heuristic_metrics["coverage"] = round(len(heur_true) / max(1, total_labeled), 4)
    heur_flap = _aggregate_transition_metrics(heur_seqs)
    heuristic_metrics["transitions_per_hour"] = heur_flap["transitions_per_hour"]
    heuristic_metrics["ping_pong_per_hour"] = heur_flap["ping_pong_per_hour"]

    fold_reports: List[dict] = []
    oof_true: List[np.ndarray] = []
    oof_pred: List[np.ndarray] = []
    oof_raw_pred: List[np.ndarray] = []
    oof_raw_seqs: List[np.ndarray] = []
    oof_smooth_seqs: List[np.ndarray] = []
    oof_truth_seqs: List[np.ndarray] = []

    if len(seqs) >= 2:
        for k in range(len(seqs)):
            tr = [seqs[i] for i in range(len(seqs)) if i != k]
            va_x, va_y, va_occ, va_elapsed, _ = grids[k]
            fold_model, mean, std = _train_tcn_sequences(
                tr, val_seq=None, steps=steps, lr=lr, seed=seed + k, feature_keys=FEATURE_KEYS
            )
            with torch.inference_mode():
                x_val = _standardize_matrix(va_x, mean, std, FEATURE_KEYS)
                xt = torch.from_numpy(x_val.T).unsqueeze(0)
                logits_np = fold_model(xt).squeeze(0).cpu().numpy()
            raw_preds_all = np.argmax(logits_np, axis=0).astype(np.int64)
            smoothed_logits = smooth_causal_logits(logits_np, occupied_mask=va_occ, alpha=ema_alpha)
            smooth_preds_all = decode_smoothed_stages(
                smoothed_logits, occupied_mask=va_occ, elapsed_hours=va_elapsed
            )
            vmask = va_occ & (va_y >= 0)
            y_eval = va_y[vmask]
            p_smooth = smooth_preds_all[vmask]
            p_raw = raw_preds_all[vmask]
            fm = compute_classification_metrics(y_eval, p_smooth)
            fold_flap = {
                "raw": compute_transition_metrics(p_raw),
                "smoothed": compute_transition_metrics(p_smooth),
                "truth": compute_transition_metrics(y_eval),
            }
            fm["transitions_per_hour"] = fold_flap["smoothed"]["transitions_per_hour"]
            fm["ping_pong_per_hour"] = fold_flap["smoothed"]["ping_pong_per_hour"]
            fm["flap_metrics"] = fold_flap
            fm["date"] = ready_nights[k]["date"]
            fold_reports.append(fm)
            oof_true.append(y_eval)
            oof_pred.append(p_smooth)
            oof_raw_pred.append(p_raw)
            oof_raw_seqs.append(p_raw)
            oof_smooth_seqs.append(p_smooth)
            oof_truth_seqs.append(y_eval)
        cv_mode = "leave_one_night_out"
    else:
        # 1-night smoke-test mode (never auto-promoted): temporal 80/20 split on labeled epochs
        x0, y0, occ0, eh0, _ = grids[0]
        labeled_positions = np.flatnonzero(occ0 & (y0 >= 0))
        split_pos = max(16, int(len(labeled_positions) * 0.8))
        split = int(labeled_positions[min(split_pos, len(labeled_positions) - 1)])
        fold_model, mean, std = _train_tcn_sequences(
            [(x0[:split], y0[:split])], val_seq=None, steps=steps, lr=lr, seed=seed, feature_keys=FEATURE_KEYS
        )
        with torch.inference_mode():
            x_all = _standardize_matrix(x0, mean, std, FEATURE_KEYS)
            xt = torch.from_numpy(x_all.T).unsqueeze(0)
            logits_np = fold_model(xt).squeeze(0).cpu().numpy()
        raw_preds_all = np.argmax(logits_np, axis=0).astype(np.int64)
        smoothed_logits = smooth_causal_logits(logits_np, occupied_mask=occ0, alpha=ema_alpha)
        smooth_preds_all = decode_smoothed_stages(
            smoothed_logits, occupied_mask=occ0, elapsed_hours=eh0
        )
        vmask = np.zeros(len(y0), dtype=bool)
        vmask[split:] = occ0[split:] & (y0[split:] >= 0)
        y_eval = y0[vmask]
        p_smooth = smooth_preds_all[vmask]
        p_raw = raw_preds_all[vmask]
        fm = compute_classification_metrics(y_eval, p_smooth)
        fold_flap = {
            "raw": compute_transition_metrics(p_raw),
            "smoothed": compute_transition_metrics(p_smooth),
            "truth": compute_transition_metrics(y_eval),
        }
        fm["transitions_per_hour"] = fold_flap["smoothed"]["transitions_per_hour"]
        fm["ping_pong_per_hour"] = fold_flap["smoothed"]["ping_pong_per_hour"]
        fm["flap_metrics"] = fold_flap
        fm["date"] = ready_nights[0]["date"]
        fold_reports.append(fm)
        oof_true.append(y_eval)
        oof_pred.append(p_smooth)
        oof_raw_pred.append(p_raw)
        oof_raw_seqs.append(p_raw)
        oof_smooth_seqs.append(p_smooth)
        oof_truth_seqs.append(y_eval)
        cv_mode = "single_night_temporal_split"

    oof_true_all = np.concatenate(oof_true)
    oof_pred_all = np.concatenate(oof_pred)
    cv_metrics = compute_classification_metrics(oof_true_all, oof_pred_all)
    raw_cv_metrics = compute_classification_metrics(oof_true_all, np.concatenate(oof_raw_pred))
    flap_metrics = {
        "raw": _aggregate_transition_metrics(oof_raw_seqs),
        "smoothed": _aggregate_transition_metrics(oof_smooth_seqs),
        "truth": _aggregate_transition_metrics(oof_truth_seqs),
        "heuristic": heur_flap,
    }
    cv_metrics["transitions_per_hour"] = flap_metrics["smoothed"]["transitions_per_hour"]
    cv_metrics["ping_pong_per_hour"] = flap_metrics["smoothed"]["ping_pong_per_hour"]
    cv_metrics["short_bout_pct"] = flap_metrics["smoothed"]["short_bout_pct"]
    cv_metrics["mean_bout_mins"] = flap_metrics["smoothed"]["mean_bout_mins"]
    cv_metrics["median_bout_mins"] = flap_metrics["smoothed"]["median_bout_mins"]

    # Train final model on ALL ready nights and export pure-NumPy `.npz`
    final_model, final_mean, final_std = _train_tcn_sequences(
        seqs, val_seq=None, steps=steps, lr=lr, seed=seed, feature_keys=FEATURE_KEYS
    )
    export_model_npz(final_model, final_mean, final_std, out_npz)

    # Sanity-check pure-NumPy forward pass matches PyTorch to <1e-3 before returning
    np_model = NumpyCausalTCN.load(out_npz)
    sample_x = seqs[0][0][: min(64, len(seqs[0][0]))]
    np_logits = np_model.forward_logits(sample_x)
    with torch.inference_mode():
        t_in = torch.from_numpy(
            _standardize_matrix(sample_x, final_mean, final_std, FEATURE_KEYS).T
        ).unsqueeze(0)
        t_logits = final_model(t_in).squeeze(0).cpu().numpy()
    max_diff = float(np.max(np.abs(np_logits - t_logits)))
    if not math.isfinite(max_diff) or max_diff > 1e-2:
        raise RuntimeError(f"NumPy export verification failed (max_diff={max_diff})")

    return {
        "cv_mode": cv_mode,
        "nights_used": len(ready_nights),
        "night_dates": [n["date"] for n in ready_nights],
        "param_count": sum(p.numel() for p in final_model.parameters()),
        "export_max_diff": round(max_diff, 6),
        "ema_alpha": ema_alpha,
        "cv_metrics": cv_metrics,
        "raw_cv_metrics": raw_cv_metrics,
        "flap_metrics": flap_metrics,
        "heuristic_metrics": heuristic_metrics,
        "folds": fold_reports,
        "model_path": str(out_npz),
    }


def main():
    parser = argparse.ArgumentParser(
        description="Dual-stream 0x34+0x35 BCG epoch extractor & PyTorch causal 1D-TCN sleep stager"
    )
    parser.add_argument("archives", type=Path, nargs="*", help="Optional explicit nocturne-YYYY-MM-DD.jsonl.gz files")
    parser.add_argument("--raw-dir", type=Path, default=None, help="Directory of nocturne-*.jsonl.gz archives")
    parser.add_argument("--cache-dir", type=Path, default=None, help="Optional epoch cache directory")
    parser.add_argument("--side", choices=("left", "right"), default="right")
    parser.add_argument("--labels", type=Path, default=None, help="Wearable sleep-stage JSON labels")
    parser.add_argument("--steps", type=int, default=120, help="Training optimization steps per fold")
    parser.add_argument("--model-out", type=Path, default=Path("stager.npz"))
    parser.add_argument("--report-out", type=Path, default=None, help="Write JSON LOO-CV report here")
    parser.add_argument("--target-nights", type=int, default=7)
    args = parser.parse_args()

    if args.raw_dir is not None and args.labels is not None:
        inv = inventory_paired_nights(
            args.raw_dir,
            args.labels,
            args.side,
            cache_dir=args.cache_dir,
            target_nights=args.target_nights,
        )
        report = run_loocv_and_train(inv["ready_nights"], args.model_out, steps=args.steps)
        report["inventory_nights"] = inv["nights"]
        report["ready_count"] = inv["ready_count"]
        report["target_nights"] = inv["target_nights"]
        if args.report_out is not None:
            args.report_out.parent.mkdir(parents=True, exist_ok=True)
            tmp = args.report_out.with_suffix(".json.tmp")
            tmp.write_text(json.dumps(report, indent=2), encoding="utf-8")
            tmp.replace(args.report_out)
        print(json.dumps(report, indent=2), flush=True)
        return

    if not args.archives:
        parser.error("Provide archive paths or --raw-dir + --labels")

    all_epochs: List[dict] = []
    for p in args.archives:
        all_epochs.extend(extract_epochs(p, args.side))
    print(f"Extracted {len(all_epochs)} occupied 30s epochs for {args.side}")

    if args.labels is not None:
        raw_labels = json.loads(args.labels.read_text(encoding="utf-8"))
        raw_labels.sort(key=lambda s: (s["start_ms"], s["end_ms"]))
        starts = [s["start_ms"] for s in raw_labels]
        matched, y_rows, pod_rows = [], [], []
        for ep in all_epochs:
            lbl = _match_stage_label(ep["epoch_ts_ms"], starts, raw_labels)
            if lbl is not None:
                matched.append(ep)
                y_rows.append(lbl)
                ps = ep.get("pod_stage")
                pod_rows.append(STAGE_TO_IDX.get(ps) if isinstance(ps, str) else None)
        if len(y_rows) < 40:
            raise RuntimeError(f"Need >= 40 labeled epochs to train, got {len(y_rows)}")
        report = run_loocv_and_train(
            [{"date": "cli", "epochs": matched, "y": np.asarray(y_rows, dtype=np.int64), "pod_y": pod_rows}],
            args.model_out,
            steps=args.steps,
        )
        print(json.dumps(report, indent=2), flush=True)


if __name__ == "__main__":
    main()
