#!/usr/bin/env python3
"""Nocturne Phase 4 Companion ML Brain (self-refining bedtime & thermal preference model).

Runs off-device (e.g. on peer2peer via NixOS) with zero third-party dependencies:
  - Streams live /ws/raw sensor + feedback events from eight-pod over Tailscale
  - Learns per-side personalized thermal preferences online via Bayesian Ridge regression
    with pessimistic uncertainty shrinkage and seasonal forgetting (from cover taps, UI
    adjustments, and calm/restless sleep windows)
  - Learns separate weekday vs weekend bedtime distributions (EWMA) from bed_entry_at
  - Pushes TTL-bounded nudges to POST /api/side/{side}/adaptive/nudge (Pod stays authoritative)
  - Persists human-readable learned weights & bedtime stats to JSON

SPDX-License-Identifier: GPL-3.0-only
"""

import argparse
import base64
from collections import deque
import datetime
import hashlib
import html
import http.server
import json
import math
import os
import secrets
import signal
import socket
import struct
import subprocess
import sys
import threading
import time
import urllib.parse
import urllib.request
from pathlib import Path
from typing import Any, Callable, Dict, List, Optional, Tuple

import numpy as np
from scipy import linalg as sla

# Allow importing sibling modules regardless of cwd / Nix store wrapper path
_COMPANION_DIR = str(Path(__file__).resolve().parent)
if _COMPANION_DIR not in sys.path:
    sys.path.insert(0, _COMPANION_DIR)
try:
    import fetch_google_health as ghealth
except Exception as _ghealth_err:
    print(f"[brain] WARNING: failed to import fetch_google_health: {_ghealth_err}", flush=True)
    ghealth = None  # type: ignore[assignment]
try:
    import train_stager as stager_lib
except Exception as _stager_err:
    print(f"[brain] WARNING: failed to import train_stager: {_stager_err}", flush=True)
    stager_lib = None  # type: ignore[assignment]

STOP = False

FEATURE_NAMES = [
    "bias",
    "awake",
    "deep",
    "rem",
    "room_warm",
    "room_humid",
    "sleep_progress",
    "circ_sin",
    "circ_cos",
    "day_strain",
    "late_workout",
]
DIM = len(FEATURE_NAMES)
PRIOR_PREC = 4.0  # prior std = 0.5 F per feature -> calm zero-offset rest-day night #1
# Conservative physiological prior: 0 F on rest days, gentle cooling bias (-0.5 to -1.0 F shrunk)
# after moderate/heavy or late workouts; overridden immediately by explicit cover-tap/UI feedback.
PRIOR_MEAN = np.array(
    [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, -0.8, -0.8],
    dtype=np.float64,
)
SEASONAL_GAMMA = 0.97  # gentle nightly forgetting so preferences track seasons
MAX_LEARNED_OFFSET_F = 3.0
SHRINKAGE_K = 1.5
NUDGE_TTL_SECS = 900  # 15 min TTL; Pod automatically falls back if brain stops


def handle_sig(_signum, _frame):
    global STOP
    STOP = True


def clamp(v: float, lo: float, hi: float) -> float:
    return lo if v < lo else hi if v > hi else v


def build_features(
    stage: Optional[str],
    ambient_f: Optional[float],
    humidity_pct: Optional[float],
    elapsed_hours: float,
    local_hour: float,
    day_strain: float = 0.0,
    late_workout: float = 0.0,
) -> np.ndarray:
    st = (stage or "light").lower()
    room_w = clamp(((ambient_f if ambient_f is not None else 70.0) - 70.0) / 10.0, -1.5, 1.5)
    room_h = clamp(((humidity_pct if humidity_pct is not None else 45.0) - 45.0) / 25.0, -1.5, 1.5)
    prog = clamp(elapsed_hours / 8.0, 0.0, 1.2) - 0.5
    ang = 2.0 * math.pi * (local_hour % 24.0) / 24.0
    strain = clamp(day_strain, 0.0, 1.5)
    late_w = clamp(late_workout, 0.0, 1.0)
    return np.array(
        [
            1.0,
            1.0 if st in ("awake", "prep", "onset") else 0.0,
            1.0 if st == "deep" else 0.0,
            1.0 if st in ("rem", "late") else 0.0,
            room_w,
            room_h,
            prog,
            math.sin(ang),
            math.cos(ang),
            strain,
            late_w,
        ],
        dtype=np.float64,
    )


class BayesianThermalLearner:
    """Online Bayesian Ridge regression using LAPACK Cholesky (scipy.linalg) with shrinkage."""

    def __init__(self, prior_prec: float = PRIOR_PREC):
        self.prior_prec = prior_prec
        self.lam = np.eye(DIM, dtype=np.float64) * prior_prec
        self.eta = PRIOR_MEAN.copy() * prior_prec
        self.n_explicit = 0
        self.n_implicit = 0
        self.n_nights = 0

    def update(self, x: np.ndarray, target_offset_f: float, weight: float, explicit: bool = True):
        xv = np.asarray(x, dtype=np.float64)
        y = clamp(target_offset_f, -4.0, 4.0)
        w = clamp(weight, 0.01, 10.0)
        self.lam += w * np.outer(xv, xv)
        self.eta += w * y * xv
        if explicit:
            self.n_explicit += 1
        else:
            self.n_implicit += 1

    def decay_night(self, gamma: float = SEASONAL_GAMMA):
        """Apply gentle seasonal forgetting toward prior so the model adapts over months."""
        g = clamp(gamma, 0.80, 0.999)
        self.lam = g * self.lam + (1.0 - g) * (np.eye(DIM, dtype=np.float64) * self.prior_prec)
        self.eta = g * self.eta + (1.0 - g) * (PRIOR_MEAN * self.prior_prec)
        self.n_nights += 1

    def shift_schedule_baseline(self, delta_base_f: float) -> None:
        """Re-center learned bias when the user edits their scheduled baseline temperatures.

        Because the learner predicts offsets *relative* to the user's schedule, raising the
        schedule by `delta_base_f` shifts the posterior mean of `bias` (index 0) by
        `-delta_base_f` (clamped so it never overshoots past zero in the opposite direction
        beyond a reasonable bound) while preserving all learned relative sensitivities
        (stage, room warmth/humidity, circadian, workout strain).
        """
        if abs(delta_base_f) < 0.25:
            return
        mu = self.weights()
        target_bias = clamp(float(mu[0]) - delta_base_f, -MAX_LEARNED_OFFSET_F, MAX_LEARNED_OFFSET_F)
        d = np.zeros(DIM, dtype=np.float64)
        d[0] = target_bias - float(mu[0])
        self.eta = self.eta + self.lam @ d

    def _cho(self):
        return sla.cho_factor(self.lam, lower=True, check_finite=False)

    def weights(self) -> np.ndarray:
        return sla.cho_solve(self._cho(), self.eta, check_finite=False)

    def predict(self, x: np.ndarray) -> Tuple[float, float, float, float]:
        """Returns (shrunk_offset_f, raw_mean_f, epistemic_std_f, confidence_0_1)."""
        xv = np.asarray(x, dtype=np.float64)
        cf = self._cho()
        mu = sla.cho_solve(cf, self.eta, check_finite=False)
        mean = float(xv @ mu)
        v = sla.cho_solve(cf, xv, check_finite=False)
        std = math.sqrt(max(1e-9, float(xv @ v)))
        shrunk = clamp(mean / (1.0 + SHRINKAGE_K * std), -MAX_LEARNED_OFFSET_F, MAX_LEARNED_OFFSET_F)
        stepped = round(shrunk * 2.0) / 2.0
        conf = clamp(1.0 / (1.0 + 2.0 * std), 0.0, 1.0)
        return stepped, mean, std, conf

    def human_summary(self) -> Dict[str, float]:
        mu = self.weights()
        return {name: round(float(val), 3) for name, val in zip(FEATURE_NAMES, mu)}

    def to_dict(self) -> dict:
        return {
            "prior_prec": self.prior_prec,
            "lam": self.lam.tolist(),
            "eta": self.eta.tolist(),
            "n_explicit": self.n_explicit,
            "n_implicit": self.n_implicit,
            "n_nights": self.n_nights,
            "weights_readable": self.human_summary(),
        }

    @classmethod
    def from_dict(cls, d: dict) -> "BayesianThermalLearner":
        obj = cls(prior_prec=float(d.get("prior_prec", PRIOR_PREC)))
        lam = d.get("lam")
        eta = d.get("eta")
        if isinstance(lam, list) and isinstance(eta, list):
            if len(lam) == DIM and len(eta) == DIM:
                obj.lam = np.asarray(lam, dtype=np.float64)
                obj.eta = np.asarray(eta, dtype=np.float64)
            elif 0 < len(lam) < DIM and len(eta) == len(lam):
                # Backward-compatible migration (e.g. 9-feature -> 11-feature w/ workout context)
                k = len(lam)
                obj.lam[:k, :k] = np.asarray(lam, dtype=np.float64)
                obj.eta[:k] = np.asarray(eta, dtype=np.float64)
        obj.n_explicit = int(d.get("n_explicit", 0))
        obj.n_implicit = int(d.get("n_implicit", 0))
        obj.n_nights = int(d.get("n_nights", 0))
        return obj


def night_minutes_from_local(dt: datetime.datetime) -> float:
    """Overnight minutes since 20:00 local (20:00 -> 0, 00:00 -> 240, 04:00 -> 480)."""
    mins = dt.hour * 60.0 + dt.minute + dt.second / 60.0
    return mins - 20.0 * 60.0 if mins >= 12.0 * 60.0 else mins + 4.0 * 60.0


def night_minutes_to_hhmm(nm: float) -> str:
    total = int(round((20 * 60 + nm) % (24 * 60)))
    return f"{total // 60:02d}:{total % 60:02d}"


class BedtimePredictor:
    """Learns weekday (Sun-Thu night) vs weekend (Fri-Sat night) bedtime distributions."""

    def __init__(self, alpha: float = 0.25):
        self.alpha = alpha
        self.buckets: Dict[str, dict] = {
            "weekday": {"mean_nm": None, "var_nm": 900.0, "n": 0},
            "weekend": {"mean_nm": None, "var_nm": 900.0, "n": 0},
        }

    @staticmethod
    def bucket_for(local_dt: datetime.datetime) -> str:
        # Late-night entries after midnight (00:00..05:59) belong to the previous evening's night.
        evening = local_dt - datetime.timedelta(days=1) if local_dt.hour < 6 else local_dt
        # Python weekday(): Mon=0..Fri=4, Sat=5, Sun=6 -> Fri & Sat nights are weekend.
        return "weekend" if evening.weekday() in (4, 5) else "weekday"

    def observe(self, local_dt: datetime.datetime):
        nm = night_minutes_from_local(local_dt)
        if not (-60.0 <= nm <= 600.0):  # ignore daytime naps (06:00..19:00)
            return
        b = self.buckets[self.bucket_for(local_dt)]
        if b["mean_nm"] is None:
            b["mean_nm"] = nm
            b["var_nm"] = 900.0
            b["n"] = 1
        else:
            diff = nm - b["mean_nm"]
            b["mean_nm"] += self.alpha * diff
            b["var_nm"] = (1.0 - self.alpha) * b["var_nm"] + self.alpha * (diff * diff)
            b["n"] += 1

    def predict(self, bucket: str) -> Optional[dict]:
        b = self.buckets.get(bucket)
        if not b or b["mean_nm"] is None:
            return None
        std_min = math.sqrt(max(1.0, b["var_nm"]))
        return {
            "bedtime_hhmm": night_minutes_to_hhmm(b["mean_nm"]),
            "recommended_prep_hhmm": night_minutes_to_hhmm(b["mean_nm"] - 30.0),
            "std_minutes": round(std_min, 1),
            "nights": b["n"],
        }

    def to_dict(self) -> dict:
        return {
            "alpha": self.alpha,
            "buckets": self.buckets,
            "predictions": {k: self.predict(k) for k in ("weekday", "weekend")},
        }

    @classmethod
    def from_dict(cls, d: dict) -> "BedtimePredictor":
        obj = cls(alpha=float(d.get("alpha", 0.25)))
        if isinstance(d.get("buckets"), dict):
            for k in ("weekday", "weekend"):
                if k in d["buckets"]:
                    obj.buckets[k] = dict(d["buckets"][k])
        return obj


class SideBrain:
    def __init__(self, side: str, state_path: Path):
        self.side = side
        self.state_path = state_path
        self.thermal = BayesianThermalLearner()
        self.bedtime = BedtimePredictor()
        self.schedule_anchor: Optional[Dict[str, float]] = None
        self.present = False
        self.bed_entry_ts: Optional[float] = None
        self.empty_since_ts: Optional[float] = None
        self.last_stage: Optional[str] = None
        self.last_pushed_stage: Optional[str] = None
        self.last_pushed_offset: float = 0.0
        self.last_push_ts: float = 0.0
        self.calm_since_ts: Optional[float] = None
        self.restless_since_ts: Optional[float] = None
        self.load()

    def load(self):
        if not self.state_path.exists():
            return
        try:
            d = json.loads(self.state_path.read_text(encoding="utf-8"))
            if "thermal" in d:
                self.thermal = BayesianThermalLearner.from_dict(d["thermal"])
            if "bedtime" in d:
                self.bedtime = BedtimePredictor.from_dict(d["bedtime"])
            sa = d.get("schedule_anchor")
            if isinstance(sa, dict) and all(k in sa for k in ("entry_f", "deep_f", "late_f")):
                self.schedule_anchor = {
                    "entry_f": float(sa["entry_f"]),
                    "deep_f": float(sa["deep_f"]),
                    "late_f": float(sa["late_f"]),
                }
        except Exception as exc:
            print(f"[brain:{self.side}] failed loading state ({exc}); starting fresh", flush=True)

    def save_atomic(self):
        self.state_path.parent.mkdir(parents=True, exist_ok=True)
        payload = {
            "side": self.side,
            "updated_at": datetime.datetime.now(datetime.timezone.utc).isoformat(),
            "thermal": self.thermal.to_dict(),
            "bedtime": self.bedtime.to_dict(),
            "schedule_anchor": self.schedule_anchor,
        }
        tmp = self.state_path.with_suffix(".json.tmp")
        tmp.write_text(json.dumps(payload, indent=2), encoding="utf-8")
        tmp.replace(self.state_path)

    def sync_schedule_anchor(self, entry_f: float, deep_f: float, late_f: float) -> float:
        """Detect scheduled adaptive-temp edits and re-center learned thermal bias accordingly."""
        cur = {
            "entry_f": round(float(entry_f), 2),
            "deep_f": round(float(deep_f), 2),
            "late_f": round(float(late_f), 2),
        }
        if self.schedule_anchor is None:
            self.schedule_anchor = cur
            self.save_atomic()
            return 0.0
        old_mean = (
            self.schedule_anchor["entry_f"]
            + self.schedule_anchor["deep_f"]
            + self.schedule_anchor["late_f"]
        ) / 3.0
        new_mean = (cur["entry_f"] + cur["deep_f"] + cur["late_f"]) / 3.0
        delta = new_mean - old_mean
        if abs(delta) >= 0.5:
            old_bias = float(self.thermal.weights()[0])
            self.thermal.shift_schedule_baseline(delta)
            new_bias = float(self.thermal.weights()[0])
            self.schedule_anchor = cur
            self.save_atomic()
            print(
                f"[brain:{self.side}] schedule baseline shifted {delta:+.1f}F "
                f"(entry={cur['entry_f']:.0f} deep={cur['deep_f']:.0f} late={cur['late_f']:.0f}); "
                f"re-centered bias {old_bias:+.2f} -> {new_bias:+.2f}F",
                flush=True,
            )
            return delta
        if cur != self.schedule_anchor:
            self.schedule_anchor = cur
            self.save_atomic()
        return 0.0

    def current_context(
        self,
        now_local: datetime.datetime,
        stage: Optional[str],
        ambient_f: Optional[float],
        humidity_pct: Optional[float],
        activity: Optional[Dict[str, Any]] = None,
    ) -> np.ndarray:
        elapsed_h = 0.0
        if self.bed_entry_ts is not None:
            elapsed_h = max(0.0, (time.time() - self.bed_entry_ts) / 3600.0)
        local_h = now_local.hour + now_local.minute / 60.0
        strain = float((activity or {}).get("day_strain", 0.0))
        late_w = float((activity or {}).get("late_workout", 0.0))
        return build_features(
            stage or self.last_stage,
            ambient_f,
            humidity_pct,
            elapsed_h,
            local_h,
            day_strain=strain,
            late_workout=late_w,
        )

    def on_presence(self, present: bool, now_ts: float, now_local: datetime.datetime):
        if present and not self.present:
            if self.bed_entry_ts is None:
                self.bed_entry_ts = now_ts
                self.bedtime.observe(now_local)
                self.save_atomic()
            self.empty_since_ts = None
        elif not present and self.present:
            self.empty_since_ts = now_ts
        self.present = present

        # Session finished after 20 min empty bed following >= 45 min session -> apply nightly decay
        if (
            not self.present
            and self.bed_entry_ts is not None
            and self.empty_since_ts is not None
            and (now_ts - self.empty_since_ts) >= 20 * 60
        ):
            if (self.empty_since_ts - self.bed_entry_ts) >= 45 * 60:
                self.thermal.decay_night()
                self.save_atomic()
            self.bed_entry_ts = None
            self.empty_since_ts = None
            self.calm_since_ts = None
            self.restless_since_ts = None
            self.last_pushed_stage = None

    def on_explicit_feedback(
        self,
        delta_f: float,
        stage: Optional[str],
        ambient_f: Optional[float],
        humidity_pct: Optional[float],
        now_local: datetime.datetime,
        activity: Optional[Dict[str, Any]] = None,
    ):
        if abs(delta_f) < 0.25:
            return
        x = self.current_context(now_local, stage, ambient_f, humidity_pct, activity=activity)
        desired = clamp(self.last_pushed_offset + delta_f, -4.0, 4.0)
        self.thermal.update(x, desired, weight=2.0, explicit=True)
        self.calm_since_ts = None
        self.save_atomic()
        print(
            f"[brain:{self.side}] explicit feedback delta={delta_f:+.1f}F stage={stage} -> desired={desired:+.1f}F (n={self.thermal.n_explicit})",
            flush=True,
        )

    def on_implicit_tick(
        self,
        now_ts: float,
        now_local: datetime.datetime,
        stage: Optional[str],
        restlessness_5m: Optional[float],
        ambient_f: Optional[float],
        humidity_pct: Optional[float],
        current_target_f: float,
        activity: Optional[Dict[str, Any]] = None,
    ):
        if not self.present or restlessness_5m is None:
            self.calm_since_ts = None
            self.restless_since_ts = None
            return
        if restlessness_5m < 10.0:
            self.restless_since_ts = None
            if self.calm_since_ts is None:
                self.calm_since_ts = now_ts
            elif now_ts - self.calm_since_ts >= 30 * 60:
                x = self.current_context(now_local, stage, ambient_f, humidity_pct, activity=activity)
                self.thermal.update(x, self.last_pushed_offset, weight=0.15, explicit=False)
                self.calm_since_ts = now_ts
                self.save_atomic()
        elif restlessness_5m >= 35.0:
            self.calm_since_ts = None
            if self.restless_since_ts is None:
                self.restless_since_ts = now_ts
            elif now_ts - self.restless_since_ts >= 20 * 60:
                pivot_f = (
                    float(self.schedule_anchor["entry_f"])
                    if self.schedule_anchor is not None
                    else 74.0
                )
                if abs(pivot_f - current_target_f) >= 0.5:
                    nudge = 0.5 if current_target_f < pivot_f else -0.5
                    x = self.current_context(now_local, stage, ambient_f, humidity_pct, activity=activity)
                    self.thermal.update(x, self.last_pushed_offset + nudge, weight=0.20, explicit=False)
                    self.save_atomic()
                self.restless_since_ts = now_ts
        else:
            self.calm_since_ts = None
            self.restless_since_ts = None

    def compute_nudge(
        self,
        now_local: datetime.datetime,
        stage: Optional[str],
        ambient_f: Optional[float],
        humidity_pct: Optional[float],
        activity: Optional[Dict[str, Any]] = None,
    ) -> Tuple[float, float, str]:
        x = self.current_context(now_local, stage, ambient_f, humidity_pct, activity=activity)
        offset_f, _mean, _std, conf = self.thermal.predict(x)
        n_obs = self.thermal.n_explicit + self.thermal.n_implicit
        act = activity or {}
        strain = float(act.get("day_strain", 0.0))
        workout_mins = float(act.get("total_workout_mins_24h", 0.0))
        workout_type = act.get("latest_workout_type") or "workout"
        if abs(offset_f) < 0.25:
            reason = f"learned baseline ({self.thermal.n_nights}n)"
        else:
            sign = "+" if offset_f > 0 else "−"
            st = (stage or self.last_stage or "sleep").lower()
            if strain >= 0.35 and workout_mins >= 10.0:
                w_list = act.get("workouts") or []
                types = {str(w.get("type") or "").strip() for w in w_list if w.get("type")}
                if len(types) > 1:
                    tag = f"{len(w_list)} workouts {int(round(workout_mins))}m"
                else:
                    tag = f"{workout_type} {int(round(workout_mins))}m"
                prefix = "post-workout" if n_obs == 0 else "learned"
                reason = f"{prefix} {sign}{abs(offset_f):.1f}° ({st} · {tag})"
            elif strain >= 0.35:
                azm = int(round(float(act.get("active_zone_mins_24h", 0.0))))
                prefix = "active day" if n_obs == 0 else "learned"
                reason = f"{prefix} {sign}{abs(offset_f):.1f}° ({st} · {azm} AZM)"
            else:
                reason = f"learned {sign}{abs(offset_f):.1f}° ({st}, {n_obs} obs)"
        return offset_f, conf, reason


def merge_sleep_labels(existing: List[dict], incoming: List[dict]) -> List[dict]:
    """Merge & deduplicate wearable sleep-stage segments cumulatively across days."""
    seen = {}
    for seg in list(existing) + list(incoming):
        if not isinstance(seg, dict):
            continue
        start_ms = seg.get("start_ms")
        end_ms = seg.get("end_ms")
        stage = seg.get("stage")
        if not isinstance(start_ms, int) or not isinstance(end_ms, int) or not isinstance(stage, str):
            continue
        key = (start_ms, end_ms, stage.lower())
        seen[key] = {"start_ms": start_ms, "end_ms": end_ms, "stage": stage.lower()}
    return [seen[k] for k in sorted(seen.keys())]


def merge_hr_series(existing: List[dict], incoming: List[dict], max_age_days: int = 14) -> List[dict]:
    """Merge wearable HR samples cumulatively, keeping the most recent `max_age_days`."""
    cutoff_ms = int((time.time() - max_age_days * 86400) * 1000)
    by_ts: Dict[int, dict] = {}
    for row in list(existing) + list(incoming):
        if not isinstance(row, dict):
            continue
        ts = row.get("ts_ms")
        if isinstance(ts, int) and ts >= cutoff_ms:
            by_ts[ts] = row
    return [by_ts[ts] for ts in sorted(by_ts.keys())]


class GoogleHealthSync:
    """Headless background Google Health v4 poller (activity/workouts + cumulative sleep/HR archives)."""

    def __init__(
        self,
        data_dir: Path,
        token_path: Path,
        side: str = "right",
        activity_interval_secs: float = 1800.0,
        sleep_interval_secs: float = 21600.0,
        on_labels_updated: Optional[Callable[[], None]] = None,
    ):
        self.data_dir = data_dir
        self.token_path = token_path
        self.side = side
        self.activity_interval_secs = max(300.0, activity_interval_secs)
        self.sleep_interval_secs = max(1800.0, sleep_interval_secs)
        self.on_labels_updated = on_labels_updated
        self._lock = threading.Lock()
        self._activity: Optional[Dict[str, Any]] = None
        self._last_sync_at: Optional[str] = None
        self._last_error: Optional[str] = None
        self._last_sleep_sync = 0.0
        self._last_sleep_segments = 0
        self._last_hr_samples = 0
        self._syncing = False
        self._warned_missing = False
        self._load_cached_activity()
        self._load_cached_counts()

    def _load_cached_counts(self) -> None:
        lp = self.data_dir / f"health-labels-{self.side}.json"
        if lp.exists():
            try:
                d = json.loads(lp.read_text(encoding="utf-8"))
                if isinstance(d, list):
                    self._last_sleep_segments = len(d)
            except Exception:
                pass
        hp = self.data_dir / f"health-hr-{self.side}.json"
        if hp.exists():
            try:
                d = json.loads(hp.read_text(encoding="utf-8"))
                if isinstance(d, list):
                    self._last_hr_samples = len(d)
            except Exception:
                pass

    def status_dict(self) -> Dict[str, Any]:
        with self._lock:
            act = dict(self._activity) if self._activity else None
            last_sync = self._last_sync_at
            last_err = self._last_error
            sleep_segs = self._last_sleep_segments
            hr_n = self._last_hr_samples
            syncing = self._syncing
        has_token = self.token_path.exists()
        scopes = ""
        if has_token:
            try:
                tok = json.loads(self.token_path.read_text(encoding="utf-8"))
                scopes = str(tok.get("scope", ""))
            except Exception:
                pass
        return {
            "side": self.side,
            "connected": has_token and last_err is None,
            "has_token": has_token,
            "syncing": syncing,
            "scopes": scopes,
            "last_sync_at": last_sync,
            "last_error": last_err,
            "sleep_segments": sleep_segs,
            "hr_samples": hr_n,
            "activity": act,
        }

    def _activity_cache_path(self) -> Path:
        return self.data_dir / f"health-activity-{self.side}.json"

    def _write_atomic(self, path: Path, obj: Any) -> None:
        path.parent.mkdir(parents=True, exist_ok=True)
        tmp = path.with_suffix(".json.tmp")
        tmp.write_text(json.dumps(obj, indent=2), encoding="utf-8")
        tmp.replace(path)

    def _load_cached_activity(self) -> None:
        p = self._activity_cache_path()
        if not p.exists():
            return
        try:
            d = json.loads(p.read_text(encoding="utf-8"))
            if isinstance(d, dict):
                self._activity = d
        except Exception:
            pass

    def activity_for(self, side: str) -> Optional[Dict[str, Any]]:
        if side != self.side:
            return None
        with self._lock:
            act = dict(self._activity) if self._activity else None
        if not act:
            return None
        # Expire stale activity cache after 12h so yesterday's workout doesn't stick forever
        upd = act.get("updated_at")
        if isinstance(upd, str):
            try:
                ts = datetime.datetime.fromisoformat(upd.replace("Z", "+00:00"))
                age_h = (datetime.datetime.now(datetime.timezone.utc) - ts).total_seconds() / 3600.0
                if age_h > 12.0:
                    return None
            except Exception:
                pass
        return act

    def poll_once(self) -> None:
        if ghealth is None:
            return
        if not self.token_path.exists():
            if not self._warned_missing:
                self._warned_missing = True
                print(
                    f"[health] no token at {self.token_path}; background activity/sleep sync idle until provisioned",
                    flush=True,
                )
            return
        self._warned_missing = False
        try:
            access = ghealth.get_access_token(None, None, self.token_path)
            now = datetime.datetime.now(datetime.timezone.utc)
            act = ghealth.fetch_activity_summary(access, now_utc=now, lookback_hours=24)
            with self._lock:
                self._activity = act
                self._last_sync_at = now.isoformat()
                self._last_error = None
            self._write_atomic(self._activity_cache_path(), act)
            print(
                f"[health:{self.side}] activity synced: strain={act['day_strain']:.2f} "
                f"late={act['late_workout']:.2f} workouts={len(act['workouts'])} "
                f"({act['total_workout_mins_24h']}m, AZM={act['active_zone_mins_24h']}, steps={act['steps_24h']})",
                flush=True,
            )

            now_ts = time.time()
            if now_ts - self._last_sleep_sync >= self.sleep_interval_secs:
                labels_path = self.data_dir / f"health-labels-{self.side}.json"
                hr_path = self.data_dir / f"health-hr-{self.side}.json"
                existing_labels: List[dict] = []
                if labels_path.exists():
                    try:
                        loaded = json.loads(labels_path.read_text(encoding="utf-8"))
                        if isinstance(loaded, list):
                            existing_labels = loaded
                    except Exception:
                        pass
                existing_hr: List[dict] = []
                if hr_path.exists():
                    try:
                        loaded = json.loads(hr_path.read_text(encoding="utf-8"))
                        if isinstance(loaded, list):
                            existing_hr = loaded
                    except Exception:
                        pass

                # Backfill 14 days when history is short; otherwise 3 days to pick up late edits.
                lookback_days = 14 if len(existing_labels) < 150 else 3
                start_iso = (now - datetime.timedelta(days=lookback_days)).strftime("%Y-%m-%dT%H:%M:%SZ")
                sleep_pts = ghealth.fetch_datapoints(access, "sleep", start_iso)
                hr_pts = ghealth.fetch_datapoints(access, "heart-rate", start_iso)
                incoming_labels = ghealth.extract_stage_labels(sleep_pts)
                incoming_hr = ghealth.extract_hr_series(hr_pts)
                merged_labels = merge_sleep_labels(existing_labels, incoming_labels)
                merged_hr = merge_hr_series(existing_hr, incoming_hr)
                if merged_labels:
                    self._write_atomic(labels_path, merged_labels)
                if merged_hr:
                    self._write_atomic(hr_path, merged_hr)
                with self._lock:
                    self._last_sleep_segments = len(merged_labels)
                    self._last_hr_samples = len(merged_hr)
                self._last_sleep_sync = now_ts
                print(
                    f"[health:{self.side}] sleep/HR synced ({lookback_days}d): "
                    f"+{len(incoming_labels)} -> {len(merged_labels)} cumulative stage segments, "
                    f"{len(merged_hr)} HR samples",
                    flush=True,
                )
                if self.on_labels_updated is not None and incoming_labels:
                    try:
                        self.on_labels_updated()
                    except Exception:
                        pass
        except Exception as exc:
            with self._lock:
                self._last_error = str(exc)
            print(f"[health:{self.side}] poll warning: {exc}", flush=True)

    def start(self) -> threading.Thread:
        def _worker() -> None:
            while not STOP:
                self.poll_once()
                # Sleep in short slices so SIGTERM exits promptly
                deadline = time.time() + self.activity_interval_secs
                while not STOP and time.time() < deadline:
                    time.sleep(min(2.0, max(0.1, deadline - time.time())))

        t = threading.Thread(target=_worker, name="google-health-sync", daemon=True)
        t.start()
        return t


def evaluate_promotion_gate(
    report: dict,
    active_model: Optional[dict],
    target_nights: int = 7,
    min_macro_f1: float = 0.45,
    min_sleep_wake_acc: float = 0.78,
    min_improvement: float = 0.005,
    max_transitions_per_hour: float = 12.0,
) -> Tuple[bool, str]:
    """Decide whether a freshly trained candidate TCN may be promoted to live inference."""
    nights_used = int(report.get("nights_used", 0))
    if nights_used < target_nights:
        return False, f"enrollment incomplete ({nights_used}/{target_nights} nights)"

    cv = report.get("cv_metrics") or {}
    heur = report.get("heuristic_metrics") or {}
    cand_f1 = float(cv.get("macro_f1", 0.0))
    cand_sw = float(cv.get("acc_sleep_wake", 0.0))
    cand_tph = cv.get("transitions_per_hour")

    if cand_f1 < min_macro_f1:
        return False, f"held-out macro-F1 {cand_f1:.3f} below floor {min_macro_f1:.2f}"
    if cand_sw < min_sleep_wake_acc:
        return False, f"held-out sleep/wake {cand_sw:.3f} below floor {min_sleep_wake_acc:.2f}"
    if cand_tph is not None and float(cand_tph) > max_transitions_per_hour:
        return (
            False,
            f"held-out transition rate {float(cand_tph):.1f}/hr exceeds chatter ceiling {max_transitions_per_hour:.1f}/hr",
        )

    if active_model is not None:
        active_f1 = float((active_model.get("cv_metrics") or {}).get("macro_f1", 0.0))
        if cand_f1 < active_f1 + min_improvement:
            return (
                False,
                f"macro-F1 {cand_f1:.3f} did not improve over active {active_f1:.3f} (+{min_improvement:.3f} required)",
            )
        return True, f"improved macro-F1 {active_f1:.3f} -> {cand_f1:.3f} over {nights_used} nights"

    heur_cov = float(heur.get("coverage", 0.0))
    heur_f1 = float(heur.get("macro_f1", 0.0))
    if heur_cov >= 0.50 and cand_f1 < heur_f1 + min_improvement:
        return (
            False,
            f"macro-F1 {cand_f1:.3f} did not beat Pod heuristic {heur_f1:.3f}",
        )
    return True, f"beat baseline on {nights_used}-night LOO-CV (macro-F1 {cand_f1:.3f}, sleep/wake {cand_sw:.1%})"


class StagerManager:
    """Auto-enrollment, subprocess PyTorch training, gated promotion, and live pure-NumPy TCN inference."""

    def __init__(
        self,
        data_dir: Path,
        raw_dir: Optional[Path],
        side: str = "right",
        trainer_bin: Optional[str] = None,
        target_nights: int = 7,
        retrain_interval_days: float = 7.0,
        scan_interval_secs: float = 21600.0,
        job_lock: Optional[threading.Lock] = None,
        on_updated: Optional[Callable[[], None]] = None,
    ):
        self.data_dir = data_dir
        self.raw_dir = raw_dir
        self.side = side
        self.trainer_bin = trainer_bin
        self.target_nights = max(2, int(target_nights))
        self.retrain_interval_days = max(1.0, float(retrain_interval_days))
        self.scan_interval_secs = max(900.0, float(scan_interval_secs))
        self.on_updated = on_updated

        self.state_path = data_dir / f"stager-state-{side}.json"
        self.cache_dir = data_dir / "stager-cache"
        self.models_dir = data_dir / "stager-models" / side
        self.labels_path = data_dir / f"health-labels-{side}.json"

        self._lock = threading.Lock()
        self._job_lock = job_lock if job_lock is not None else threading.Lock()
        self.enabled: bool = True
        self.auto_train: bool = True
        self.active_model: Optional[dict] = None
        self.previous_model: Optional[dict] = None
        self.last_run: Optional[dict] = None
        self.inventory: Optional[dict] = None
        self.last_scan_at: Optional[str] = None
        self.last_error: Optional[str] = None
        self._scanning: bool = False
        self._training: bool = False

        self._active_tcn: Optional[Any] = None
        self._acc = (
            stager_lib.EpochAccumulator(
                side=side, session_gap_secs=stager_lib.DEFAULT_SESSION_GAP_SECS
            )
            if stager_lib is not None
            else None
        )
        self._ring: deque = deque(maxlen=256)
        self._last_ring_ts_ms: Optional[int] = None
        self._ema_logits: Optional[np.ndarray] = None
        self._committed_stage: Optional[str] = None
        self._candidate_stage: Optional[str] = None
        self._candidate_count: int = 0
        self._flap_history: deque = deque(maxlen=120)
        self._session_raw_flips: int = 0
        self._session_committed_transitions: int = 0
        self._last_raw_stage: Optional[int] = None
        self._last_committed_idx: Optional[int] = None
        self._live_pred: Optional[dict] = None

        self._load_state()
        self._reload_active_model()

    def _reset_stream_state_locked(self, *, clear_ring: bool = False) -> None:
        if clear_ring:
            self._ring.clear()
            self._last_ring_ts_ms = None
        self._ema_logits = None
        self._committed_stage = None
        self._candidate_stage = None
        self._candidate_count = 0
        self._flap_history.clear()
        self._session_raw_flips = 0
        self._session_committed_transitions = 0
        self._last_raw_stage = None
        self._last_committed_idx = None
        self._live_pred = None

    def _chatter_summary_locked(self) -> Dict[str, Any]:
        n = len(self._flap_history)
        if n == 0 or stager_lib is None:
            return {
                "window_epochs": 0,
                "window_minutes": 0.0,
                "raw_flips_1h": 0,
                "committed_transitions_1h": 0,
                "raw_transitions_per_hour": 0.0,
                "committed_transitions_per_hour": 0.0,
                "raw_ping_pongs_1h": 0,
                "committed_ping_pongs_1h": 0,
                "session_raw_flips": self._session_raw_flips,
                "session_committed_transitions": self._session_committed_transitions,
                "mean_entropy_1h": 0.0,
                "mean_raw_conf_1h": 0.0,
            }
        raw_seq = [row[1] for row in self._flap_history]
        comm_seq = [row[2] for row in self._flap_history]
        raw_m = stager_lib.compute_transition_metrics(raw_seq)
        comm_m = stager_lib.compute_transition_metrics(comm_seq)
        mean_ent = sum(row[3] for row in self._flap_history) / n
        mean_conf = sum(row[4] for row in self._flap_history) / n
        return {
            "window_epochs": n,
            "window_minutes": round(n * 0.5, 1),
            "raw_flips_1h": raw_m["transitions"],
            "committed_transitions_1h": comm_m["transitions"],
            "raw_transitions_per_hour": raw_m["transitions_per_hour"],
            "committed_transitions_per_hour": comm_m["transitions_per_hour"],
            "raw_ping_pongs_1h": raw_m["ping_pongs"],
            "committed_ping_pongs_1h": comm_m["ping_pongs"],
            "session_raw_flips": self._session_raw_flips,
            "session_committed_transitions": self._session_committed_transitions,
            "mean_entropy_1h": round(mean_ent, 3),
            "mean_raw_conf_1h": round(mean_conf, 3),
        }

    def _load_state(self) -> None:
        if not self.state_path.exists():
            return
        try:
            d = json.loads(self.state_path.read_text(encoding="utf-8"))
            self.enabled = bool(d.get("enabled", True))
            self.auto_train = bool(d.get("auto_train", True))
            self.active_model = d.get("active_model")
            self.previous_model = d.get("previous_model")
            self.last_run = d.get("last_run")
            self.inventory = d.get("inventory")
            self.last_scan_at = d.get("last_scan_at")
            self.last_error = d.get("last_error")
        except Exception as exc:
            print(f"[stager:{self.side}] failed loading state ({exc}); starting fresh", flush=True)

    def _save_state_atomic(self) -> None:
        self.state_path.parent.mkdir(parents=True, exist_ok=True)
        with self._lock:
            payload = {
                "side": self.side,
                "enabled": self.enabled,
                "auto_train": self.auto_train,
                "target_nights": self.target_nights,
                "active_model": self.active_model,
                "previous_model": self.previous_model,
                "last_run": self.last_run,
                "inventory": self.inventory,
                "last_scan_at": self.last_scan_at,
                "last_error": self.last_error,
            }
        tmp = self.state_path.with_suffix(".json.tmp")
        tmp.write_text(json.dumps(payload, indent=2), encoding="utf-8")
        tmp.replace(self.state_path)

    def _reload_active_model(self) -> None:
        if stager_lib is None:
            return
        with self._lock:
            active = dict(self.active_model) if self.active_model else None
            enabled = self.enabled
        if not enabled or not active or not active.get("path"):
            with self._lock:
                self._active_tcn = None
                self._reset_stream_state_locked(clear_ring=False)
            return
        p = Path(active["path"])
        if not p.exists():
            with self._lock:
                self._active_tcn = None
                self._reset_stream_state_locked(clear_ring=False)
                self.last_error = f"active model file missing: {p.name}"
            return
        try:
            tcn = stager_lib.NumpyCausalTCN.load(p)
            with self._lock:
                self._active_tcn = tcn
                self._reset_stream_state_locked(clear_ring=False)
                self.last_error = None
            print(f"[stager:{self.side}] loaded pure-NumPy TCN {p.name}", flush=True)
        except Exception as exc:
            with self._lock:
                self._active_tcn = None
                self._reset_stream_state_locked(clear_ring=False)
                self.last_error = f"model load failed: {exc}"
            print(f"[stager:{self.side}] failed loading {p}: {exc}", flush=True)

    def feed_raw_event(self, ev: dict) -> Optional[dict]:
        """Feed live `/ws/raw` event into the contiguous 30s grid ring and run <1 ms causal TCN inference."""
        if self._acc is None or stager_lib is None:
            return None
        kind = ev.get("t")
        if kind not in ("piezo", "lps", "cap", "hello"):
            return None
        ep = self._acc.feed(ev)
        if ep is None:
            return None
        ts_ms = int(ep["epoch_ts_ms"])
        session_gap_ms = stager_lib.DEFAULT_SESSION_GAP_SECS * 1000
        with self._lock:
            if self._last_ring_ts_ms is not None and (ts_ms - self._last_ring_ts_ms) >= session_gap_ms:
                self._reset_stream_state_locked(clear_ring=True)
            self._ring.append(ep)
            self._last_ring_ts_ms = ts_ms
            tcn = self._active_tcn if self.enabled else None
            window = list(self._ring) if tcn is not None else None
        if tcn is not None and window:
            try:
                grid_epochs, _, _, _ = stager_lib.expand_night_grid(
                    window, session_gap_buckets=stager_lib.DEFAULT_SESSION_GAP_BUCKETS
                )
                grid_epochs = grid_epochs[-stager_lib.MAX_INFERENCE_EPOCHS :]
                x_raw = stager_lib.epochs_to_array(grid_epochs, tcn.feature_keys)
                raw_logits = tcn.forward_logits(x_raw)[:, -1].astype(np.float32)
                raw_probs = stager_lib.softmax_np(raw_logits)
                raw_idx = int(np.argmax(raw_probs))
                raw_conf = float(raw_probs[raw_idx])
                n_cls = max(2, len(raw_probs))
                norm_entropy = float(
                    -np.sum(raw_probs * np.log(np.maximum(raw_probs, 1e-12))) / math.log(n_cls)
                )

                alpha = stager_lib.DEFAULT_LOGIT_EMA_ALPHA
                with self._lock:
                    if self._ema_logits is None or self._ema_logits.shape != raw_logits.shape:
                        ema = raw_logits.copy()
                    else:
                        ema = alpha * raw_logits + (1.0 - alpha) * self._ema_logits
                    probs = stager_lib.softmax_np(ema)
                    committed_prev = (
                        stager_lib.STAGE_TO_IDX.get(self._committed_stage)
                        if self._committed_stage is not None
                        else None
                    )
                    cand_prev = (
                        stager_lib.STAGE_TO_IDX.get(self._candidate_stage)
                        if self._candidate_stage is not None
                        else None
                    )
                    stage_idx, stage_conf, cand_idx, cand_cnt = stager_lib.step_stage_hysteresis(
                        probs,
                        committed_idx=committed_prev,
                        candidate_idx=cand_prev,
                        candidate_count=self._candidate_count,
                        elapsed_hours=float(ep.get("elapsed_hours", 0.0)),
                        confirm_epochs=2,
                        high_conf=0.65,
                        rem_min_elapsed_hours=0.75,
                        rem_override_conf=0.75,
                    )
                    self._ema_logits = ema
                    self._committed_stage = tcn.stages[stage_idx]
                    self._candidate_stage = tcn.stages[cand_idx] if cand_idx is not None else None
                    self._candidate_count = cand_cnt

                    if self._last_raw_stage is not None and raw_idx != self._last_raw_stage:
                        self._session_raw_flips += 1
                    self._last_raw_stage = raw_idx
                    if self._last_committed_idx is not None and stage_idx != self._last_committed_idx:
                        self._session_committed_transitions += 1
                    self._last_committed_idx = stage_idx

                    self._flap_history.append((ts_ms, raw_idx, stage_idx, norm_entropy, raw_conf))
                    chatter = self._chatter_summary_locked()
                    pred = {
                        "stage": tcn.stages[stage_idx],
                        "confidence": round(stage_conf, 3),
                        "raw_stage": tcn.stages[raw_idx],
                        "raw_confidence": round(raw_conf, 3),
                        "entropy": round(norm_entropy, 3),
                        "probs": {s: round(float(probs[i]), 4) for i, s in enumerate(tcn.stages)},
                        "chatter": chatter,
                        "epoch_ts_ms": ts_ms,
                        "updated_at_ts": time.time(),
                    }
                    self._live_pred = pred
                return pred
            except Exception as exc:
                print(f"[stager:{self.side}] live inference warning: {exc}", flush=True)
        return None

    def live_stage_override(self, now_ts: float, max_age_secs: float = 120.0) -> Optional[Tuple[str, float]]:
        with self._lock:
            if not self.enabled or self._active_tcn is None or self._live_pred is None:
                return None
            pred = dict(self._live_pred)
        if (now_ts - float(pred.get("updated_at_ts", 0.0))) > max_age_secs:
            return None
        conf = float(pred.get("confidence", 0.0))
        if conf < 0.50:
            return None
        return str(pred["stage"]), conf

    def scan_inventory(self) -> Optional[dict]:
        if stager_lib is None or self.raw_dir is None:
            return None
        with self._job_lock:
            with self._lock:
                self._scanning = True
            try:
                inv = stager_lib.inventory_paired_nights(
                    self.raw_dir,
                    self.labels_path,
                    self.side,
                    cache_dir=self.cache_dir,
                    target_nights=self.target_nights,
                )
                summary = {
                    "side": self.side,
                    "archive_count": inv["archive_count"],
                    "label_segments": inv["label_segments"],
                    "ready_count": inv["ready_count"],
                    "target_nights": inv["target_nights"],
                    "nights": inv["nights"],
                }
                with self._lock:
                    self.inventory = summary
                    self.last_scan_at = datetime.datetime.now(datetime.timezone.utc).isoformat()
                    self.last_error = None
                self._save_state_atomic()
                print(
                    f"[stager:{self.side}] enrollment scan: {summary['ready_count']}/{self.target_nights} "
                    f"clean 0x34 nights ready ({len(summary['nights'])} sessions across {summary['archive_count']} archives)",
                    flush=True,
                )
                return summary
            except Exception as exc:
                with self._lock:
                    self.last_error = f"scan failed: {exc}"
                print(f"[stager:{self.side}] scan warning: {exc}", flush=True)
                return None
            finally:
                with self._lock:
                    self._scanning = False
                if self.on_updated is not None:
                    try:
                        self.on_updated()
                    except Exception:
                        pass

    def should_auto_train(self, inv: dict) -> bool:
        with self._lock:
            if not self.auto_train:
                return False
            last_run = dict(self.last_run) if self.last_run else None
        ready = int(inv.get("ready_count", 0))
        if ready < self.target_nights:
            return False
        if last_run is None:
            return True
        if ready > int(last_run.get("nights_used", 0)):
            return True
        ran_at = last_run.get("trained_at")
        if isinstance(ran_at, str):
            try:
                dt = datetime.datetime.fromisoformat(ran_at.replace("Z", "+00:00"))
                age_days = (datetime.datetime.now(datetime.timezone.utc) - dt).total_seconds() / 86400.0
                if age_days >= self.retrain_interval_days:
                    return True
            except Exception:
                pass
        return False

    def _trainer_command(self, model_out: Path, report_out: Path) -> List[str]:
        if self.trainer_bin:
            base = [self.trainer_bin]
        else:
            base = [sys.executable, str(Path(__file__).resolve().parent / "train_stager.py")]
        return base + [
            "--raw-dir",
            str(self.raw_dir),
            "--cache-dir",
            str(self.cache_dir),
            "--side",
            self.side,
            "--labels",
            str(self.labels_path),
            "--model-out",
            str(model_out),
            "--report-out",
            str(report_out),
            "--target-nights",
            str(self.target_nights),
        ]

    def run_training_job(self, force: bool = False) -> Optional[dict]:
        """Invoke PyTorch `train_stager.py` in a short-lived subprocess and gate promotion."""
        if stager_lib is None or self.raw_dir is None:
            return None
        inv = self.scan_inventory()
        if inv is None:
            return None
        ready = int(inv.get("ready_count", 0))
        if ready == 0:
            with self._lock:
                self.last_error = "no paired high-res sleep nights available yet"
            self._save_state_atomic()
            return None
        if not force and not self.should_auto_train(inv):
            return None

        with self._job_lock:
            with self._lock:
                self._training = True
                self.last_error = None
            if self.on_updated is not None:
                try:
                    self.on_updated()
                except Exception:
                    pass
            ts_tag = datetime.datetime.now(datetime.timezone.utc).strftime("%Y%m%dT%H%M%SZ")
            self.models_dir.mkdir(parents=True, exist_ok=True)
            cand_npz = self.models_dir / f"tcn-{ts_tag}.npz"
            report_path = self.models_dir / f"report-{ts_tag}.json"
            try:
                cmd = self._trainer_command(cand_npz, report_path)
                print(f"[stager:{self.side}] launching background training ({ready} clean nights)...", flush=True)
                proc = subprocess.run(
                    cmd,
                    capture_output=True,
                    text=True,
                    timeout=900,
                    check=False,
                )
                if proc.returncode != 0:
                    err_tail = (proc.stderr or proc.stdout or "").strip().splitlines()[-3:]
                    raise RuntimeError(f"trainer exited {proc.returncode}: {' | '.join(err_tail)}")
                report = json.loads(report_path.read_text(encoding="utf-8"))
                with self._lock:
                    cur_active = dict(self.active_model) if self.active_model else None
                promoted, reason = evaluate_promotion_gate(
                    report, cur_active, target_nights=self.target_nights
                )
                run_record = {
                    "trained_at": datetime.datetime.now(datetime.timezone.utc).isoformat(),
                    "cv_mode": report.get("cv_mode"),
                    "nights_used": report.get("nights_used", ready),
                    "night_dates": report.get("night_dates", []),
                    "param_count": report.get("param_count"),
                    "export_max_diff": report.get("export_max_diff"),
                    "cv_metrics": report.get("cv_metrics"),
                    "heuristic_metrics": report.get("heuristic_metrics"),
                    "promoted": promoted,
                    "reason": reason,
                    "path": str(cand_npz) if promoted else None,
                }
                with self._lock:
                    self.last_run = run_record
                    if promoted:
                        if self.active_model is not None:
                            self.previous_model = self.active_model
                        self.active_model = dict(run_record)
                if not promoted and cand_npz.exists():
                    try:
                        cand_npz.unlink()
                    except OSError:
                        pass
                try:
                    report_path.unlink()
                except OSError:
                    pass
                self._save_state_atomic()
                if promoted:
                    self._reload_active_model()
                print(
                    f"[stager:{self.side}] training finished: promoted={promoted} ({reason})",
                    flush=True,
                )
                return run_record
            except Exception as exc:
                with self._lock:
                    self.last_error = f"training failed: {exc}"
                if cand_npz.exists():
                    try:
                        cand_npz.unlink()
                    except OSError:
                        pass
                self._save_state_atomic()
                print(f"[stager:{self.side}] training error: {exc}", flush=True)
                return None
            finally:
                with self._lock:
                    self._training = False
                if self.on_updated is not None:
                    try:
                        self.on_updated()
                    except Exception:
                        pass

    def toggle_enabled(self) -> bool:
        with self._lock:
            self.enabled = not self.enabled
            enabled = self.enabled
        self._save_state_atomic()
        self._reload_active_model()
        return enabled

    def rollback(self) -> bool:
        with self._lock:
            if not self.previous_model:
                return False
            self.active_model, self.previous_model = self.previous_model, self.active_model
            self.enabled = True
        self._save_state_atomic()
        self._reload_active_model()
        return True

    def trigger_scan_async(self, allow_auto_train: bool = True) -> None:
        with self._lock:
            self._scanning = True

        def _go() -> None:
            try:
                inv = self.scan_inventory()
                if allow_auto_train and inv is not None and self.should_auto_train(inv):
                    self.run_training_job(force=False)
            finally:
                with self._lock:
                    self._scanning = False
                if self.on_updated is not None:
                    try:
                        self.on_updated()
                    except Exception:
                        pass

        threading.Thread(target=_go, name="stager-scan", daemon=True).start()

    def trigger_train_async(self) -> None:
        with self._lock:
            self._training = True
            self.last_error = None

        def _go() -> None:
            try:
                self.run_training_job(force=True)
            finally:
                with self._lock:
                    self._training = False
                if self.on_updated is not None:
                    try:
                        self.on_updated()
                    except Exception:
                        pass

        threading.Thread(target=_go, name="stager-train", daemon=True).start()

    def start(self) -> threading.Thread:
        def _worker() -> None:
            # Let initial WS + Google Health sync settle for 10s before scanning archives
            for _ in range(10):
                if STOP:
                    return
                time.sleep(1.0)
            while not STOP:
                inv = self.scan_inventory()
                if inv is not None and self.should_auto_train(inv):
                    self.run_training_job(force=False)
                deadline = time.time() + self.scan_interval_secs
                while not STOP and time.time() < deadline:
                    time.sleep(min(2.0, max(0.1, deadline - time.time())))

        t = threading.Thread(target=_worker, name="stager-manager", daemon=True)
        t.start()
        return t

    def status_dict(self) -> Dict[str, Any]:
        with self._lock:
            return {
                "side": self.side,
                "raw_dir_configured": self.raw_dir is not None,
                "raw_dir_available": bool(
                    self.raw_dir is not None
                    and self.raw_dir.is_dir()
                    and os.access(self.raw_dir, os.R_OK | os.X_OK)
                ),
                "enabled": self.enabled,
                "auto_train": self.auto_train,
                "target_nights": self.target_nights,
                "scanning": self._scanning,
                "training": self._training,
                "model_loaded": self._active_tcn is not None,
                "last_scan_at": self.last_scan_at,
                "last_error": self.last_error,
                "inventory": dict(self.inventory) if self.inventory else None,
                "active_model": dict(self.active_model) if self.active_model else None,
                "previous_model": dict(self.previous_model) if self.previous_model else None,
                "last_run": dict(self.last_run) if self.last_run else None,
                "live_prediction": dict(self._live_pred) if self._live_pred else None,
                "chatter": self._chatter_summary_locked(),
            }


def http_json(url: str, method: str = "GET", body: Optional[dict] = None) -> dict:
    data = json.dumps(body).encode("utf-8") if body is not None else None
    headers = {"Content-Type": "application/json"} if data is not None else {}
    req = urllib.request.Request(url, data=data, headers=headers, method=method)
    with urllib.request.urlopen(req, timeout=8.0) as resp:
        raw = resp.read()
        return json.loads(raw.decode("utf-8")) if raw else {}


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


def _load_oauth_client_env(token_path: Path) -> Tuple[Optional[str], Optional[str]]:
    cid = os.environ.get("GOOGLE_HEALTH_CLIENT_ID")
    csec = os.environ.get("GOOGLE_HEALTH_CLIENT_SECRET")
    if cid and csec:
        return cid.strip(), csec.strip()
    if token_path.exists():
        try:
            tok = json.loads(token_path.read_text(encoding="utf-8"))
            if tok.get("client_id") and tok.get("client_secret"):
                return str(tok["client_id"]).strip(), str(tok["client_secret"]).strip()
        except Exception:
            pass
    return None, None


def _render_stager_card(stager: Optional[StagerManager]) -> str:
    if stager is None:
        return ""
    st = stager.status_dict()
    inv = st.get("inventory") or {}
    ready = int(inv.get("ready_count", 0))
    target = int(st.get("target_nights", 7))
    pct = min(100, int(round(100.0 * ready / max(1, target))))
    active = st.get("active_model")
    prev = st.get("previous_model")
    last_run = st.get("last_run")
    live = st.get("live_prediction")

    if st.get("training"):
        badge_text = "Training (LOO-CV)..."
        badge_color = "#60a5fa"
    elif st.get("scanning"):
        badge_text = "Scanning archives..."
        badge_color = "#60a5fa"
    elif active and st.get("enabled") and st.get("model_loaded"):
        badge_text = f"Active · {active.get('nights_used', 0)}-night TCN"
        badge_color = "#4ade80"
    elif active and not st.get("enabled"):
        badge_text = "Paused (Pod heuristic active)"
        badge_color = "#fbbf24"
    elif ready >= target:
        badge_text = f"Ready ({ready}/{target} nights)"
        badge_color = "#4ade80"
    else:
        badge_text = f"Enrolling ({ready}/{target} nights)"
        badge_color = "#9ca3af"

    err_html = (
        f"<div class='sub' style='color:#f87171;margin-top:6px'>{html.escape(str(st['last_error']))}</div>"
        if st.get("last_error")
        else ""
    )

    metrics_html = ""
    shown_run = active or last_run
    if shown_run and shown_run.get("cv_metrics"):
        cv = shown_run["cv_metrics"]
        hm = shown_run.get("heuristic_metrics") or {}
        tag = "Active LOO-CV" if active else ("Last run (not promoted)" if not shown_run.get("promoted") else "Last run")
        metrics_html = (
            f"<div class='sub' style='margin-top:10px'>{html.escape(tag)}: "
            f"macro-F1 <b>{cv.get('macro_f1', 0.0):.3f}</b> (Pod: {hm.get('macro_f1', 0.0):.3f}) · "
            f"4-class <b>{cv.get('acc_4class', 0.0) * 100:.1f}%</b> · "
            f"sleep/wake <b>{cv.get('acc_sleep_wake', 0.0) * 100:.1f}%</b></div>"
        )
        if shown_run.get("reason"):
            metrics_html += f"<div class='sub' style='margin-top:3px'>Gate: {html.escape(str(shown_run['reason']))}</div>"

    live_html = ""
    if live and active and st.get("enabled"):
        live_html = (
            f"<div class='sub' style='margin-top:6px;color:#86efac'>Live TCN: "
            f"<b>{html.escape(str(live.get('stage')))}</b> ({float(live.get('confidence', 0.0)) * 100:.0f}% conf)</div>"
        )
        ch = st.get("chatter") or {}
        if int(ch.get("window_epochs", 0)) > 0:
            live_html += (
                f"<div class='sub' style='margin-top:3px'>Chatter ({ch.get('window_minutes', 0)}m): "
                f"raw {ch.get('raw_flips_1h', 0)} &rarr; smoothed {ch.get('committed_transitions_1h', 0)} transitions "
                f"({ch.get('committed_ping_pongs_1h', 0)} ping-pongs) · entropy {float(ch.get('mean_entropy_1h', 0.0)):.2f}</div>"
            )

    status_labels = {
        "ready": ("ready", "#4ade80"),
        "legacy_0x35": ("low-res", "#fbbf24"),
        "unlabeled": ("no watch labels", "#64748b"),
        "too_short": ("too short", "#64748b"),
    }
    nights_html = ""
    for n in (inv.get("nights") or [])[-8:]:
        ns = str(n.get("status", ""))
        nlabel, nc = status_labels.get(ns, (ns, "#64748b"))
        nights_html += (
            f"<div style='display:flex;justify-content:space-between;font-size:12px;color:#cbd5e1;margin-top:4px'>"
            f"<span>{html.escape(str(n.get('date')))} · {n.get('labeled_hours', 0)}h labeled · "
            f"{n.get('piezo34_pct', 0)}% BCG</span>"
            f"<span style='color:{nc};font-family:monospace'>{html.escape(nlabel)}</span></div>"
        )
    if not nights_html:
        if not st.get("raw_dir_available"):
            nights_html = "<div class='sub' style='margin-top:8px'>Waiting for read-only archive path (--raw-dir)</div>"
        else:
            nights_html = "<div class='sub' style='margin-top:8px'>No paired sleep sessions scanned yet</div>"

    side = str(st["side"])
    toggle_btn = ""
    if active:
        toggle_label = "Pause Model" if st.get("enabled") else "Resume Model"
        toggle_btn = f"<form method='post' action='/api/side/{side}/stager/toggle' style='margin:0'><button class='btn ghost' type='submit'>{toggle_label}</button></form>"
    rollback_btn = ""
    if prev:
        rollback_btn = f"<form method='post' action='/api/side/{side}/stager/rollback' style='margin:0'><button class='btn ghost' type='submit'>Rollback</button></form>"

    train_label = "Train Now" if ready >= target else f"Dry-Run Train ({ready}/{target})"
    train_disabled = " disabled style='opacity:0.45;cursor:not-allowed'" if (ready == 0 or st.get("training")) else ""

    return f"""<div class="card">
  <div class="lbl">SLEEP-STAGE CLASSIFIER ({html.escape(side.upper())} SIDE · 1D-TCN)</div>
  <div class="val" style="color:{badge_color}">{html.escape(badge_text)}</div>
  <div style="height:6px;background:#161a22;border-radius:999px;overflow:hidden;margin-top:10px">
    <div style="height:100%;width:{pct}%;background:{'#4ade80' if ready >= target else '#3b82f6'}"></div>
  </div>
  <div class="sub" style="margin-top:6px">Auto-promotes once &ge; {target} nights with cardiac BCG data beat the Pod heuristic on held-out LOO-CV · Last scan: {html.escape(str(st.get('last_scan_at') or 'pending'))}</div>
  {live_html}
  {metrics_html}
  {err_html}
  <div style="margin-top:10px;border-top:1px solid #161922;padding-top:8px">{nights_html}</div>
  <div class="row">
    <form method="post" action="/api/side/{side}/stager/scan" style="margin:0"><button class="btn ghost" type="submit">Rescan Nights</button></form>
    <form method="post" action="/api/side/{side}/stager/train" style="margin:0"><button class="btn primary" type="submit"{train_disabled}>{html.escape(train_label)}</button></form>
    {toggle_btn}
    {rollback_btn}
  </div>
</div>"""


def _render_health_card(hs: Dict[str, Any]) -> str:
    side = str(hs["side"])
    act = hs.get("activity") or {}
    status_color = "#4ade80" if hs["connected"] else ("#f87171" if hs["last_error"] else "#9ca3af")
    status_text = (
        "Connected"
        if hs["connected"]
        else (f"Error: {hs['last_error']}" if hs["last_error"] else "Not connected")
    )
    workouts_html = ""
    for w in act.get("workouts") or []:
        workouts_html += (
            f"<div style='color:#cbd5e1;font-size:13px'>• {html.escape(str(w.get('type')))} — "
            f"{w.get('duration_mins')}m · {w.get('azm')} AZM · {w.get('kcal')} kcal</div>"
        )
    if not workouts_html:
        workouts_html = "<div style='color:#64748b;font-size:13px'>No structured workouts in last 24h</div>"
    return f"""<div class="card">
  <div class="lbl">GOOGLE HEALTH ({html.escape(side.upper())} SIDE)</div>
  <div class="val" style="color:{status_color}">{html.escape(status_text)}</div>
  <div class="sub" style="margin-top:4px">Last sync: {html.escape(str(hs['last_sync_at'] or 'never'))} · Sleep segments: {hs['sleep_segments']} · HR samples: {hs['hr_samples']}</div>
  <div class="sub" style="margin-top:8px">24h Strain: <b>{act.get('day_strain', 0.0)}</b> · Late workout: <b>{act.get('late_workout', 0.0)}</b> · AZM: <b>{act.get('active_zone_mins_24h', 0)}</b> · Steps: <b>{act.get('steps_24h', 0)}</b></div>
  <div style="margin-top:8px">{workouts_html}</div>
  <div class="row">
    <a class="btn primary" href="/auth/start?side={side}">{'Re-authorize Google Health' if hs['has_token'] else 'Connect Google Health'}</a>
    <form method="post" action="/api/side/{side}/health/sync" style="margin:0"><button class="btn ghost" type="submit">Sync Now</button></form>
  </div>
</div>"""


def resolve_token_path(
    data_dir: Path,
    side: str,
    legacy_token_path: Optional[Path] = None,
    legacy_side: str = "right",
) -> Path:
    """Resolve per-side Google Health OAuth token path with seamless legacy migration."""
    per_side = data_dir / f"google_health_token-{side}.json"
    if per_side.exists():
        return per_side
    if side == legacy_side:
        legacy = legacy_token_path or (data_dir / "google_health_token.json")
        if legacy.exists():
            return legacy
    return per_side


def build_brain_status_payload(
    public_url: str,
    brains: Dict[str, SideBrain],
    health_syncs: Dict[str, GoogleHealthSync],
    stagers: Dict[str, StagerManager],
    default_side: str = "right",
) -> Dict[str, Any]:
    def_health = health_syncs.get(default_side)
    def_stager = stagers.get(default_side)
    return {
        "public_url": public_url.rstrip("/") if public_url else "",
        "updated_at": datetime.datetime.now(datetime.timezone.utc).isoformat(),
        "default_side": default_side,
        "health": def_health.status_dict() if def_health is not None else None,
        "stager": def_stager.status_dict() if def_stager is not None else None,
        "sides": {
            s: {
                "present": b.present,
                "last_stage": b.last_stage,
                "last_pushed_offset": b.last_pushed_offset,
                "n_explicit": b.thermal.n_explicit,
                "n_implicit": b.thermal.n_implicit,
                "n_nights": b.thermal.n_nights,
                "weights": b.thermal.human_summary(),
                "bedtime": b.bedtime.to_dict()["predictions"],
                "health": health_syncs[s].status_dict() if s in health_syncs else None,
                "stager": stagers[s].status_dict() if s in stagers else None,
            }
            for s, b in brains.items()
        },
    }


def _parse_side_action_path(path: str, qs: Dict[str, List[str]], default_side: str) -> Tuple[str, str]:
    """Parse `/api/side/{side}/{action...}` or legacy `/{action...}?side=...`."""
    parts = [p for p in path.split("/") if p]
    if len(parts) >= 4 and parts[0] == "api" and parts[1] == "side" and parts[2] in ("left", "right"):
        return parts[2], "/" + "/".join(parts[3:])
    q_side = (qs.get("side") or [default_side])[0]
    side = q_side if q_side in ("left", "right") else default_side
    return side, path


def _prom_escape_label(val: Any) -> str:
    return str(val).replace("\\", "\\\\").replace("\n", "\\n").replace('"', '\\"')


def _prom_fmt_labels(labels: Dict[str, Any]) -> str:
    if not labels:
        return ""
    parts = [f'{k}="{_prom_escape_label(v)}"' for k, v in labels.items()]
    return "{" + ",".join(parts) + "}"


def _prom_num(val: Any) -> Optional[float]:
    if val is None or isinstance(val, bool):
        return None
    try:
        f = float(val)
    except (TypeError, ValueError):
        return None
    return f if math.isfinite(f) else None


def _parse_iso_ts(val: Any) -> Optional[float]:
    if not isinstance(val, str) or not val.strip():
        return None
    try:
        dt = datetime.datetime.fromisoformat(val.replace("Z", "+00:00"))
        if dt.tzinfo is None:
            dt = dt.replace(tzinfo=datetime.timezone.utc)
        return dt.timestamp()
    except Exception:
        return None


class BrainRuntimeMetrics:
    """Thread-safe runtime counters and Pod WS connection gauges for `/metrics`."""

    def __init__(self, started_at: Optional[float] = None):
        self._lock = threading.Lock()
        self.started_at = time.time() if started_at is None else float(started_at)
        self.pod_ws_connected = False
        self.pod_last_event_ts = 0.0
        self.pod_last_state_poll_ts = 0.0
        self.pod_state_poll_ok = False
        self.pod_reconnects_total = 0
        self.nudges_pushed_total: Dict[str, int] = {"left": 0, "right": 0}

    def set_ws_connected(self, connected: bool) -> None:
        with self._lock:
            self.pod_ws_connected = bool(connected)

    def note_ws_event(self, ts: float) -> None:
        with self._lock:
            self.pod_last_event_ts = float(ts)

    def note_ws_reconnect(self) -> None:
        with self._lock:
            self.pod_ws_connected = False
            self.pod_reconnects_total += 1

    def note_state_poll(self, ok: bool, ts: float) -> None:
        with self._lock:
            self.pod_state_poll_ok = bool(ok)
            if ok:
                self.pod_last_state_poll_ts = float(ts)

    def note_nudge_pushed(self, side: str) -> None:
        with self._lock:
            self.nudges_pushed_total[side] = self.nudges_pushed_total.get(side, 0) + 1

    def snapshot(self) -> Dict[str, Any]:
        with self._lock:
            return {
                "started_at": self.started_at,
                "pod_ws_connected": self.pod_ws_connected,
                "pod_last_event_ts": self.pod_last_event_ts,
                "pod_last_state_poll_ts": self.pod_last_state_poll_ts,
                "pod_state_poll_ok": self.pod_state_poll_ok,
                "pod_reconnects_total": self.pod_reconnects_total,
                "nudges_pushed_total": dict(self.nudges_pushed_total),
            }


def render_prometheus_metrics(
    brains: Dict[str, SideBrain],
    health_syncs: Dict[str, GoogleHealthSync],
    stagers: Dict[str, StagerManager],
    runtime_metrics: Optional[BrainRuntimeMetrics] = None,
    raw_dir: Optional[Path] = None,
    now_ts: Optional[float] = None,
) -> str:
    """Render zero-dependency Prometheus text exposition format for `nocturne-brain`."""
    now = time.time() if now_ts is None else float(now_ts)
    lines: List[str] = []

    def emit(
        name: str,
        help_text: str,
        mtype: str,
        samples: List[Tuple[Dict[str, Any], float]],
    ) -> None:
        valid = [(lbls, float(v)) for lbls, v in samples if math.isfinite(float(v))]
        if not valid:
            return
        lines.append(f"# HELP {name} {help_text}")
        lines.append(f"# TYPE {name} {mtype}")
        for lbls, val in valid:
            lines.append(f"{name}{_prom_fmt_labels(lbls)} {val:g}")

    rt = runtime_metrics.snapshot() if runtime_metrics is not None else None
    if rt is not None:
        emit(
            "nocturne_brain_uptime_seconds",
            "Companion brain process uptime in seconds.",
            "gauge",
            [({}, max(0.0, now - float(rt["started_at"])))],
        )
        emit(
            "nocturne_brain_pod_ws_connected",
            "Whether companion brain is connected to the Pod /ws/raw stream (1=connected, 0=disconnected).",
            "gauge",
            [({}, 1.0 if rt["pod_ws_connected"] else 0.0)],
        )
        if rt["pod_last_event_ts"] > 0.0:
            emit(
                "nocturne_brain_pod_last_event_timestamp_seconds",
                "Unix timestamp of the last raw WebSocket event received from the Pod.",
                "gauge",
                [({}, float(rt["pod_last_event_ts"]))],
            )
        if rt["pod_last_state_poll_ts"] > 0.0:
            emit(
                "nocturne_brain_pod_last_state_poll_timestamp_seconds",
                "Unix timestamp of the last successful /api/state poll against the Pod.",
                "gauge",
                [({}, float(rt["pod_last_state_poll_ts"]))],
            )
        emit(
            "nocturne_brain_pod_state_poll_ok",
            "Whether the most recent /api/state poll against the Pod succeeded (1=ok, 0=error).",
            "gauge",
            [({}, 1.0 if rt["pod_state_poll_ok"] else 0.0)],
        )
        emit(
            "nocturne_brain_pod_reconnects_total",
            "Total Pod /ws/raw reconnect attempts since process start.",
            "counter",
            [({}, float(rt["pod_reconnects_total"]))],
        )
        emit(
            "nocturne_brain_nudges_pushed_total",
            "Total adaptive thermal nudges pushed to the Pod per side since process start.",
            "counter",
            [({"side": s}, float(cnt)) for s, cnt in sorted(rt["nudges_pushed_total"].items())],
        )

    # Recorder archive health (brain bind-mounts /run/nocturne-recorder read-only)
    eff_raw_dir = raw_dir
    if eff_raw_dir is None:
        for stg in stagers.values():
            if stg.raw_dir is not None:
                eff_raw_dir = stg.raw_dir
                break
    if eff_raw_dir is not None and eff_raw_dir.is_dir():
        arch_files = 0
        arch_bytes = 0
        latest_mtime = 0.0
        try:
            for p in eff_raw_dir.glob("nocturne-*.jsonl.gz"):
                try:
                    st = p.stat()
                except OSError:
                    continue
                arch_files += 1
                arch_bytes += st.st_size
                if st.st_mtime > latest_mtime:
                    latest_mtime = st.st_mtime
        except OSError:
            pass
        emit(
            "nocturne_recorder_archive_files",
            "Number of daily gzipped raw telemetry archives present in raw_dir.",
            "gauge",
            [({}, float(arch_files))],
        )
        emit(
            "nocturne_recorder_archive_bytes",
            "Total bytes of gzipped raw telemetry archives in raw_dir.",
            "gauge",
            [({}, float(arch_bytes))],
        )
        if latest_mtime > 0.0:
            emit(
                "nocturne_recorder_latest_archive_mtime_timestamp_seconds",
                "Modification timestamp of the newest gzipped raw telemetry archive.",
                "gauge",
                [({}, latest_mtime)],
            )

    sides = sorted(brains.keys())
    emit(
        "nocturne_brain_side_present",
        "Whether companion brain currently sees a sleeper present on this side.",
        "gauge",
        [({"side": s}, 1.0 if brains[s].present else 0.0) for s in sides],
    )
    emit(
        "nocturne_brain_side_pushed_offset_fahrenheit",
        "Last adaptive temperature nudge offset pushed by companion brain in Fahrenheit.",
        "gauge",
        [({"side": s}, float(brains[s].last_pushed_offset)) for s in sides],
    )
    emit(
        "nocturne_brain_side_nights",
        "Number of sleep nights observed by the per-side Bayesian thermal learner.",
        "gauge",
        [({"side": s}, float(brains[s].thermal.n_nights)) for s in sides],
    )
    emit(
        "nocturne_brain_side_explicit_feedback",
        "Number of explicit user temperature adjustments learned by this side's thermal model.",
        "gauge",
        [({"side": s}, float(brains[s].thermal.n_explicit)) for s in sides],
    )
    emit(
        "nocturne_brain_side_implicit_observations",
        "Number of implicit comfort/restlessness observations learned by this side's thermal model.",
        "gauge",
        [({"side": s}, float(brains[s].thermal.n_implicit)) for s in sides],
    )
    weight_samples: List[Tuple[Dict[str, Any], float]] = []
    for s in sides:
        for feat, val in brains[s].thermal.human_summary().items():
            f = _prom_num(val)
            if f is not None:
                weight_samples.append(({"side": s, "feature": feat}, f))
    emit(
        "nocturne_brain_side_thermal_weight",
        "Bayesian Ridge thermal learner posterior weight per side and feature.",
        "gauge",
        weight_samples,
    )

    # Google Health per-side sync status & 24h activity metrics
    hs_statuses = {s: health_syncs[s].status_dict() for s in sorted(health_syncs.keys())}
    if hs_statuses:
        emit(
            "nocturne_brain_health_has_token",
            "Whether a Google Health OAuth token file is configured for this side.",
            "gauge",
            [({"side": s}, 1.0 if st.get("has_token") else 0.0) for s, st in hs_statuses.items()],
        )
        emit(
            "nocturne_brain_health_connected",
            "Whether Google Health OAuth is connected without errors for this side.",
            "gauge",
            [({"side": s}, 1.0 if st.get("connected") else 0.0) for s, st in hs_statuses.items()],
        )
        emit(
            "nocturne_brain_health_syncing",
            "Whether a Google Health sync is currently in progress for this side.",
            "gauge",
            [({"side": s}, 1.0 if st.get("syncing") else 0.0) for s, st in hs_statuses.items()],
        )
        emit(
            "nocturne_brain_health_error",
            "Whether the last Google Health sync recorded an error for this side (1=error, 0=ok).",
            "gauge",
            [({"side": s}, 1.0 if st.get("last_error") else 0.0) for s, st in hs_statuses.items()],
        )
        last_sync_samples = []
        for s, st in hs_statuses.items():
            ts = _parse_iso_ts(st.get("last_sync_at"))
            if ts is not None:
                last_sync_samples.append(({"side": s}, ts))
        emit(
            "nocturne_brain_health_last_sync_timestamp_seconds",
            "Unix timestamp of the last successful Google Health sync per side.",
            "gauge",
            last_sync_samples,
        )
        emit(
            "nocturne_brain_health_sleep_segments",
            "Cumulative wearable sleep stage segments archived for this side.",
            "gauge",
            [({"side": s}, float(st.get("sleep_segments") or 0)) for s, st in hs_statuses.items()],
        )
        emit(
            "nocturne_brain_health_hr_samples",
            "Recent wearable heart-rate samples cached for this side.",
            "gauge",
            [({"side": s}, float(st.get("hr_samples") or 0)) for s, st in hs_statuses.items()],
        )
        for key, mname, mhelp in (
            ("day_strain", "nocturne_brain_health_day_strain", "Normalized 24h daytime workout strain score."),
            ("late_workout", "nocturne_brain_health_late_workout", "Late-evening workout intensity indicator."),
            (
                "active_zone_mins_24h",
                "nocturne_brain_health_active_zone_minutes_24h",
                "Google Health Active Zone Minutes over the last 24h.",
            ),
            ("steps_24h", "nocturne_brain_health_steps_24h", "Google Health step count over the last 24h."),
            (
                "total_workout_mins_24h",
                "nocturne_brain_health_workout_minutes_24h",
                "Deduplicated workout duration in minutes over the last 24h.",
            ),
        ):
            act_samples = []
            for s, st in hs_statuses.items():
                act = st.get("activity") or {}
                v = _prom_num(act.get(key))
                if v is not None:
                    act_samples.append(({"side": s}, v))
            emit(mname, mhelp, "gauge", act_samples)

    # Personalized 1D-TCN sleep-stage pipeline metrics
    stg_statuses = {s: stagers[s].status_dict() for s in sorted(stagers.keys())}
    if stg_statuses:
        emit(
            "nocturne_brain_stager_enabled",
            "Whether personalized 1D-TCN sleep staging is enabled for this side.",
            "gauge",
            [({"side": s}, 1.0 if st.get("enabled") else 0.0) for s, st in stg_statuses.items()],
        )
        emit(
            "nocturne_brain_stager_model_loaded",
            "Whether a promoted .npz 1D-TCN model is actively loaded for live inference.",
            "gauge",
            [({"side": s}, 1.0 if st.get("model_loaded") else 0.0) for s, st in stg_statuses.items()],
        )
        emit(
            "nocturne_brain_stager_scanning",
            "Whether an archive enrollment scan is currently running for this side.",
            "gauge",
            [({"side": s}, 1.0 if st.get("scanning") else 0.0) for s, st in stg_statuses.items()],
        )
        emit(
            "nocturne_brain_stager_training",
            "Whether a PyTorch 1D-TCN training subprocess is currently running for this side.",
            "gauge",
            [({"side": s}, 1.0 if st.get("training") else 0.0) for s, st in stg_statuses.items()],
        )
        emit(
            "nocturne_brain_stager_error",
            "Whether the stager recorded an error on its last scan or training run.",
            "gauge",
            [({"side": s}, 1.0 if st.get("last_error") else 0.0) for s, st in stg_statuses.items()],
        )
        emit(
            "nocturne_brain_stager_target_nights",
            "Minimum clean paired 0x34 nights required before auto-promotion.",
            "gauge",
            [({"side": s}, float(st.get("target_nights") or 0)) for s, st in stg_statuses.items()],
        )
        ready_samples = []
        arch_cnt_samples = []
        active_f1_samples = []
        active_sw_samples = []
        active_nights_samples = []
        last_run_f1_samples = []
        heur_f1_samples = []
        live_conf_samples = []
        live_ent_samples = []
        live_prob_samples = []
        chatter_trans_samples = []
        chatter_raw_samples = []
        for s, st in stg_statuses.items():
            inv = st.get("inventory") or {}
            if inv:
                v_ready = _prom_num(inv.get("ready_count"))
                if v_ready is not None:
                    ready_samples.append(({"side": s}, v_ready))
                v_arch = _prom_num(inv.get("archive_count"))
                if v_arch is not None:
                    arch_cnt_samples.append(({"side": s}, v_arch))
            am = st.get("active_model") or {}
            if am:
                v_n = _prom_num(am.get("nights_used"))
                if v_n is not None:
                    active_nights_samples.append(({"side": s}, v_n))
                cvm = am.get("cv_metrics") or {}
                v_f1 = _prom_num(cvm.get("macro_f1"))
                if v_f1 is not None:
                    active_f1_samples.append(({"side": s}, v_f1))
                v_sw = _prom_num(cvm.get("acc_sleep_wake"))
                if v_sw is not None:
                    active_sw_samples.append(({"side": s}, v_sw))
            lr = st.get("last_run") or {}
            if lr:
                cvm = lr.get("cv_metrics") or {}
                v_lf1 = _prom_num(cvm.get("macro_f1"))
                if v_lf1 is not None:
                    last_run_f1_samples.append(({"side": s}, v_lf1))
            hm = (am.get("heuristic_metrics") or lr.get("heuristic_metrics") or {})
            v_hf1 = _prom_num(hm.get("macro_f1"))
            if v_hf1 is not None:
                heur_f1_samples.append(({"side": s}, v_hf1))
            lp = st.get("live_prediction") or {}
            if lp:
                v_c = _prom_num(lp.get("confidence"))
                if v_c is not None:
                    live_conf_samples.append(({"side": s}, v_c))
                v_e = _prom_num(lp.get("entropy"))
                if v_e is not None:
                    live_ent_samples.append(({"side": s}, v_e))
                for stage, pval in (lp.get("probs") or {}).items():
                    v_p = _prom_num(pval)
                    if v_p is not None:
                        live_prob_samples.append(({"side": s, "stage": str(stage)}, v_p))
            ch = st.get("chatter") or {}
            if ch:
                v_ct = _prom_num(ch.get("committed_transitions_1h"))
                if v_ct is not None:
                    chatter_trans_samples.append(({"side": s}, v_ct))
                v_rf = _prom_num(ch.get("raw_flips_1h"))
                if v_rf is not None:
                    chatter_raw_samples.append(({"side": s}, v_rf))

        emit(
            "nocturne_brain_stager_ready_nights",
            "Number of clean paired 0x34 nights ready for 1D-TCN training.",
            "gauge",
            ready_samples,
        )
        emit(
            "nocturne_brain_stager_archive_count",
            "Number of raw archive files discovered during stager inventory scan.",
            "gauge",
            arch_cnt_samples,
        )
        emit(
            "nocturne_brain_stager_active_macro_f1",
            "Held-out LOO-CV macro-F1 score of the actively promoted 1D-TCN model.",
            "gauge",
            active_f1_samples,
        )
        emit(
            "nocturne_brain_stager_active_sleep_wake_accuracy",
            "Held-out LOO-CV sleep/wake accuracy of the actively promoted 1D-TCN model.",
            "gauge",
            active_sw_samples,
        )
        emit(
            "nocturne_brain_stager_active_nights_used",
            "Number of paired nights used to train the actively promoted 1D-TCN model.",
            "gauge",
            active_nights_samples,
        )
        emit(
            "nocturne_brain_stager_last_run_macro_f1",
            "Held-out LOO-CV macro-F1 score from the most recent training run.",
            "gauge",
            last_run_f1_samples,
        )
        emit(
            "nocturne_brain_stager_heuristic_macro_f1",
            "Pod heuristic baseline macro-F1 on the exact same held-out epochs.",
            "gauge",
            heur_f1_samples,
        )
        emit(
            "nocturne_brain_stager_live_confidence",
            "Live 1D-TCN committed sleep-stage confidence.",
            "gauge",
            live_conf_samples,
        )
        emit(
            "nocturne_brain_stager_live_entropy",
            "Live 1D-TCN normalized predictive entropy (0-1).",
            "gauge",
            live_ent_samples,
        )
        emit(
            "nocturne_brain_stager_live_stage_prob",
            "Live 1D-TCN smoothed stage probability per sleep stage.",
            "gauge",
            live_prob_samples,
        )
        emit(
            "nocturne_brain_stager_chatter_transitions_1h",
            "Committed 1D-TCN sleep-stage transitions in the trailing 1h window.",
            "gauge",
            chatter_trans_samples,
        )
        emit(
            "nocturne_brain_stager_chatter_raw_flips_1h",
            "Raw unsmoothed argmax stage flips in the trailing 1h window.",
            "gauge",
            chatter_raw_samples,
        )

    return ("\n".join(lines) + "\n") if lines else ""


def start_control_http_server(
    bind_addr: str,
    public_url: str,
    brains: Dict[str, SideBrain],
    health_syncs: Dict[str, GoogleHealthSync],
    stagers: Dict[str, StagerManager],
    default_side: str = "right",
    on_state_change: Optional[Callable[[], None]] = None,
    runtime_metrics: Optional[BrainRuntimeMetrics] = None,
    raw_dir: Optional[Path] = None,
) -> Optional[threading.Thread]:
    """Serve pitch-black OLED status, per-side stager enrollment, & self-service Google Health OAuth."""
    if not bind_addr:
        return None
    host, _, port_s = bind_addr.rpartition(":")
    host = host or "127.0.0.1"
    port = int(port_s) if port_s else 8765
    pub = public_url.rstrip("/")
    pending_oauth: Dict[str, Tuple[str, float, str]] = {}
    oauth_lock = threading.Lock()

    def _find_oauth_client() -> Tuple[Optional[str], Optional[str]]:
        for s in (default_side, "right", "left"):
            hs = health_syncs.get(s)
            if hs is not None:
                cid, csec = _load_oauth_client_env(hs.token_path)
                if cid and csec:
                    return cid, csec
        return None, None

    class BrainHttpHandler(http.server.BaseHTTPRequestHandler):
        def _cors_headers(self) -> None:
            self.send_header("Access-Control-Allow-Origin", "*")
            self.send_header("Access-Control-Allow-Methods", "GET, POST, OPTIONS")
            self.send_header("Access-Control-Allow-Headers", "Content-Type, Accept")

        def _wants_json(self) -> bool:
            accept = (self.headers.get("Accept") or "").lower()
            return "application/json" in accept

        def _send_html(self, status: int, body: str) -> None:
            raw = body.encode("utf-8")
            self.send_response(status)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)

        def _send_json(self, status: int, obj: Any) -> None:
            raw = json.dumps(obj, indent=2).encode("utf-8")
            self.send_response(status)
            self.send_header("Content-Type", "application/json; charset=utf-8")
            self.send_header("Cache-Control", "no-store")
            self._cors_headers()
            self.send_header("Content-Length", str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)

        def _send_text(self, status: int, body: str, content_type: str = "text/plain; charset=utf-8") -> None:
            raw = body.encode("utf-8")
            self.send_response(status)
            self.send_header("Content-Type", content_type)
            self.send_header("Cache-Control", "no-store")
            self.send_header("Content-Length", str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)

        def _redirect(self, location: str) -> None:
            self.send_response(302)
            self.send_header("Location", location)
            self.end_headers()

        def _reply_action(self) -> None:
            if on_state_change is not None:
                threading.Thread(target=on_state_change, daemon=True).start()
            if self._wants_json():
                self._send_json(
                    200, build_brain_status_payload(pub, brains, health_syncs, stagers, default_side)
                )
            else:
                self._redirect("/")

        def do_OPTIONS(self) -> None:
            self.send_response(204)
            self._cors_headers()
            self.send_header("Content-Length", "0")
            self.end_headers()

        def do_GET(self) -> None:
            parsed = urllib.parse.urlparse(self.path)
            path = parsed.path
            qs = urllib.parse.parse_qs(parsed.query)

            if path == "/metrics":
                self._send_text(
                    200,
                    render_prometheus_metrics(
                        brains,
                        health_syncs,
                        stagers,
                        runtime_metrics=runtime_metrics,
                        raw_dir=raw_dir,
                    ),
                    content_type="text/plain; version=0.0.4; charset=utf-8",
                )
                return

            if path == "/api/status":
                self._send_json(
                    200, build_brain_status_payload(pub, brains, health_syncs, stagers, default_side)
                )
                return

            if path == "/privacy":
                self._send_html(
                    200,
                    "<html><body style='background:#000;color:#ddd;font-family:system-ui;max-width:640px;margin:48px auto;line-height:1.6'>"
                    "<h2>Nocturne Brain — Privacy Policy</h2>"
                    "<p>Nocturne Brain is a private, self-hosted personal automation service running on the owner's own hardware. "
                    "Google Health sleep, heart-rate, and activity data is read strictly to personalize local mattress temperature "
                    "control and train local sleep-stage models. Data is never sold, shared with third parties, or uploaded to external servers.</p>"
                    "</body></html>",
                )
                return

            if path == "/terms":
                self._send_html(
                    200,
                    "<html><body style='background:#000;color:#ddd;font-family:system-ui;max-width:640px;margin:48px auto;line-height:1.6'>"
                    "<h2>Nocturne Brain — Terms of Service</h2>"
                    "<p>Personal, non-commercial, self-hosted open-source software (GPL-3.0-only). Provided as-is.</p>"
                    "</body></html>",
                )
                return

            if path == "/auth/start":
                if ghealth is None:
                    self._send_html(500, "<pre>fetch_google_health module unavailable</pre>")
                    return
                req_side = (qs.get("side") or [default_side])[0]
                target_side = req_side if req_side in ("left", "right") else default_side
                cid, csec = _find_oauth_client()
                if not cid or not csec:
                    self._send_html(
                        500,
                        "<html><body style='background:#000;color:#f88;font-family:system-ui;padding:40px'>"
                        "<h2>Missing OAuth client credentials</h2>"
                        "<p>Set GOOGLE_HEALTH_CLIENT_ID and GOOGLE_HEALTH_CLIENT_SECRET via sops EnvironmentFile.</p>"
                        "</body></html>",
                    )
                    return
                state = secrets.token_urlsafe(24)
                verifier = secrets.token_urlsafe(48)
                challenge = (
                    base64.urlsafe_b64encode(hashlib.sha256(verifier.encode("ascii")).digest())
                    .decode("ascii")
                    .rstrip("=")
                )
                now_ts = time.time()
                with oauth_lock:
                    for k in [k for k, (_, ts, _) in pending_oauth.items() if now_ts - ts > 600]:
                        pending_oauth.pop(k, None)
                    pending_oauth[state] = (verifier, now_ts, target_side)
                params = {
                    "client_id": cid,
                    "redirect_uri": f"{pub}/auth/callback",
                    "response_type": "code",
                    "scope": " ".join(ghealth.SCOPES),
                    "access_type": "offline",
                    "prompt": "consent",
                    "state": state,
                    "code_challenge": challenge,
                    "code_challenge_method": "S256",
                }
                self._redirect(f"{ghealth.AUTH_URL}?{urllib.parse.urlencode(params)}")
                return

            if path == "/auth/callback":
                if ghealth is None:
                    self._send_html(500, "<pre>fetch_google_health module unavailable</pre>")
                    return
                err = (qs.get("error") or [None])[0]
                code = (qs.get("code") or [None])[0]
                state = (qs.get("state") or [None])[0]
                if err:
                    self._send_html(400, f"<body style='background:#000;color:#f88;padding:40px'>OAuth error: {html.escape(err)}</body>")
                    return
                with oauth_lock:
                    entry = pending_oauth.pop(state or "", None)
                if not code or entry is None:
                    self._send_html(400, "<body style='background:#000;color:#f88;padding:40px'>Invalid or expired OAuth state — try Connect again.</body>")
                    return
                verifier, _, target_side = entry
                hs_target = health_syncs.get(target_side)
                cid, csec = _find_oauth_client()
                if not cid or not csec or hs_target is None:
                    self._send_html(500, "<body style='background:#000;color:#f88;padding:40px'>Missing OAuth client credentials.</body>")
                    return
                try:
                    tok = ghealth.post_form(
                        ghealth.TOKEN_URL,
                        {
                            "code": code,
                            "client_id": cid,
                            "client_secret": csec,
                            "redirect_uri": f"{pub}/auth/callback",
                            "grant_type": "authorization_code",
                            "code_verifier": verifier,
                        },
                    )
                    tok["obtained_at"] = int(datetime.datetime.now(datetime.timezone.utc).timestamp())
                    tok["client_id"] = cid
                    tok["client_secret"] = csec
                    ghealth.save_token(hs_target.token_path, tok)
                    hs_target._last_sleep_sync = 0.0

                    def _post_oauth_sync() -> None:
                        hs_target.poll_once()
                        if on_state_change is not None:
                            on_state_change()

                    threading.Thread(target=_post_oauth_sync, daemon=True).start()
                    self._redirect(f"/?connected={target_side}")
                except Exception as exc:
                    self._send_html(500, f"<body style='background:#000;color:#f88;padding:40px'>Token exchange failed: {html.escape(str(exc))}</body>")
                return

            if path == "/":
                conn_side = (qs.get("connected") or [None])[0]
                connected_banner = (
                    f"<div style='padding:10px 14px;border-radius:10px;background:#0a2a16;border:1px solid #1e6b3a;color:#86efac;margin-bottom:16px'>"
                    f"Google Health ({html.escape(str(conn_side))}) connected &amp; syncing in background :3</div>"
                    if conn_side
                    else ""
                )
                sections_html = ""
                for s in ("left", "right"):
                    b = brains[s]
                    w_items = " ".join(f"{k}:{v:+.2f}" for k, v in b.thermal.human_summary().items() if abs(v) > 0.01)
                    sections_html += f"<h2 style='font-size:14px;letter-spacing:0.08em;color:#94a3b8;margin:24px 0 4px'>{s.upper()} SIDE</h2>"
                    if s in health_syncs:
                        sections_html += _render_health_card(health_syncs[s].status_dict())
                    if s in stagers:
                        sections_html += _render_stager_card(stagers[s])
                    sections_html += (
                        f"<div class='card'><div class='lbl'>THERMAL LEARNER ({s.upper()} SIDE)</div>"
                        f"<div class='val'>{b.last_pushed_offset:+.1f}°F · {html.escape(str(b.last_stage or 'idle'))}</div>"
                        f"<div class='sub'>nights={b.thermal.n_nights} explicit={b.thermal.n_explicit} implicit={b.thermal.n_implicit}</div>"
                        f"<div class='sub' style='font-family:monospace;margin-top:6px'>{html.escape(w_items or 'prior baseline')}</div></div>"
                    )

                page = f"""<!doctype html><html><head><meta name="viewport" content="width=device-width,initial-scale=1">
<title>Nocturne Brain</title>
<style>
body{{background:#000;color:#e5e7eb;font-family:-apple-system,system-ui,sans-serif;max-width:680px;margin:0 auto;padding:28px 18px}}
h1{{font-size:22px;font-weight:600;margin:0 0 6px;letter-spacing:-0.02em}}
.sub{{color:#8892a6;font-size:13px}}
.card{{background:#0a0a0c;border:1px solid #1c1f26;border-radius:16px;padding:18px;margin-top:12px}}
.lbl{{font-size:11px;letter-spacing:0.08em;color:#6b7280;margin-bottom:6px}}
.val{{font-size:18px;font-weight:600}}
.row{{display:flex;gap:10px;flex-wrap:wrap;margin-top:14px}}
.btn{{display:inline-block;padding:10px 16px;border-radius:10px;text-decoration:none;font-weight:600;font-size:14px;border:none;cursor:pointer}}
.primary{{background:#2563eb;color:#fff}}
.ghost{{background:#14171f;color:#cbd5e1;border:1px solid #262b36}}
</style></head><body>
<h1>Nocturne Brain</h1>
<div class="sub">Companion ML &amp; Google Health Sync · {html.escape(pub)}</div>
{connected_banner}
{sections_html}
</body></html>"""
                self._send_html(200, page)
                return

            self._send_html(404, "Not found")

        def do_POST(self) -> None:
            parsed = urllib.parse.urlparse(self.path)
            qs = urllib.parse.parse_qs(parsed.query)
            side, action = _parse_side_action_path(parsed.path, qs, default_side)
            hs = health_syncs.get(side)
            stg = stagers.get(side)

            if action == "/health/sync" and hs is not None:
                with hs._lock:
                    hs._syncing = True
                hs._last_sleep_sync = 0.0

                def _sync() -> None:
                    try:
                        hs.poll_once()
                    finally:
                        with hs._lock:
                            hs._syncing = False
                        if on_state_change is not None:
                            on_state_change()

                threading.Thread(target=_sync, daemon=True).start()
                self._reply_action()
                return
            if stg is not None:
                if action == "/stager/scan":
                    stg.trigger_scan_async(allow_auto_train=True)
                    self._reply_action()
                    return
                if action == "/stager/train":
                    stg.trigger_train_async()
                    self._reply_action()
                    return
                if action == "/stager/toggle":
                    stg.toggle_enabled()
                    self._reply_action()
                    return
                if action == "/stager/rollback":
                    stg.rollback()
                    self._reply_action()
                    return
            self._send_html(404, "Not found")

        def log_message(self, format: str, *args: Any) -> None:
            return

    server = http.server.ThreadingHTTPServer((host, port), BrainHttpHandler)
    t = threading.Thread(target=server.serve_forever, name="brain-http", daemon=True)
    t.start()
    print(f"[brain] control/OAuth HTTP listening on http://{host}:{port} (public: {pub})", flush=True)
    return t


def run_loop(
    base_url: str,
    data_dir: Path,
    push_interval_secs: float,
    health_syncs: Optional[Dict[str, GoogleHealthSync]] = None,
    stagers: Optional[Dict[str, StagerManager]] = None,
    default_side: str = "right",
    http_bind: str = "",
    public_url: str = "",
):
    u = urllib.parse.urlparse(base_url)
    host = u.hostname or "eight-pod"
    port = u.port or 3000
    brains = {
        "left": SideBrain("left", data_dir / "model-left.json"),
        "right": SideBrain("right", data_dir / "model-right.json"),
    }
    hs_map = health_syncs or {}
    stg_map = stagers or {}
    pub_effective = public_url or (f"http://{http_bind}" if http_bind else "")
    runtime_metrics = BrainRuntimeMetrics()

    def push_brain_status() -> None:
        try:
            http_json(
                f"{base_url.rstrip('/')}/api/brain/status",
                method="POST",
                body=build_brain_status_payload(pub_effective, brains, hs_map, stg_map, default_side),
            )
        except Exception:
            pass

    for stg in stg_map.values():
        stg.on_updated = push_brain_status
        stg.start()
    for hs in hs_map.values():
        hs.start()
    if http_bind and hs_map:
        start_control_http_server(
            http_bind,
            pub_effective,
            brains,
            hs_map,
            stg_map,
            default_side=default_side,
            on_state_change=push_brain_status,
            runtime_metrics=runtime_metrics,
        )
    ambient_f: Optional[float] = None
    humidity_pct: Optional[float] = None
    last_state_poll = 0.0
    side_meta = {
        "left": {"stage": None, "restlessness_5m": None, "target_temp_f": 70.0, "mode": "fixed"},
        "right": {"stage": None, "restlessness_5m": None, "target_temp_f": 70.0, "mode": "fixed"},
    }

    def push_side_nudge(
        side: str,
        now_ts: float,
        now_local: datetime.datetime,
        ml_stage_info: Optional[Tuple[str, float]],
        act: Optional[Dict[str, Any]],
    ) -> None:
        effective_stage = ml_stage_info[0] if ml_stage_info else side_meta[side]["stage"]
        offset_f, conf, reason = brains[side].compute_nudge(
            now_local,
            effective_stage,
            ambient_f,
            humidity_pct,
            activity=act,
        )
        brains[side].last_pushed_offset = offset_f
        brains[side].last_pushed_stage = ml_stage_info[0] if ml_stage_info is not None else None
        brains[side].last_push_ts = now_ts
        if (
            brains[side].thermal.n_explicit + brains[side].thermal.n_implicit == 0
            and abs(offset_f) < 0.25
        ):
            reason = f"observing · night #{brains[side].thermal.n_nights + 1}"
        nudge_body: Dict[str, Any] = {
            "offset_f": offset_f,
            "ttl_secs": NUDGE_TTL_SECS,
            "confidence": round(conf, 2),
            "reason": reason,
        }
        if ml_stage_info is not None:
            nudge_body["stage"] = ml_stage_info[0]
            nudge_body["confidence"] = round(max(conf, ml_stage_info[1]), 2)
            nudge_body["reason"] = f"{reason} · TCN {ml_stage_info[0]}"
        http_json(
            f"{base_url.rstrip('/')}/api/side/{side}/adaptive/nudge",
            method="POST",
            body=nudge_body,
        )
        runtime_metrics.note_nudge_pushed(side)

    backoff = 2.0
    while not STOP:
        sock = None
        try:
            sock = socket.create_connection((host, port), timeout=10.0)
            sock.settimeout(15.0)
            key = base64.b64encode(os.urandom(16)).decode("ascii")
            req = (
                f"GET /ws/raw HTTP/1.1\r\n"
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
                    raise ConnectionError("EOF during handshake")
                buf.extend(chunk)
            head, rest = buf.split(b"\r\n\r\n", 1)
            if b"101" not in head.split(b"\r\n", 1)[0]:
                raise ConnectionError(f"Bad WS status: {head[:80]!r}")
            buf = bytearray(rest)
            backoff = 2.0
            runtime_metrics.set_ws_connected(True)
            print(f"[brain] connected to {base_url}/ws/raw", flush=True)
            threading.Thread(target=push_brain_status, daemon=True).start()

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
                    payload = bytes(buf[off + 4 + i] ^ mask[i & 3] for i in range(ln))
                else:
                    payload = bytes(buf[off : off + ln])
                del buf[: off + mask_len + ln]

                if opcode == 0x9:
                    ws_send_frame(sock, 0xA, payload)
                    continue
                if opcode == 0x8:
                    break
                if opcode != 0x1:
                    continue

                now_ts = time.time()
                now_local = datetime.datetime.now().astimezone()
                try:
                    ev = json.loads(payload.decode("utf-8"))
                except Exception:
                    continue
                runtime_metrics.note_ws_event(now_ts)

                kind = ev.get("t")
                if kind == "ambient":
                    tc = ev.get("temp_c")
                    if tc is not None:
                        ambient_f = tc * 9.0 / 5.0 + 32.0
                    humidity_pct = ev.get("humidity_pct")
                elif kind == "cap":
                    brains["left"].on_presence(bool(ev.get("lp")), now_ts, now_local)
                    brains["right"].on_presence(bool(ev.get("rp")), now_ts, now_local)
                elif kind == "feedback":
                    side = ev.get("side")
                    if side in brains:
                        hs = hs_map.get(side)
                        act = hs.activity_for(side) if hs else None
                        brains[side].on_explicit_feedback(
                            float(ev.get("delta_f", 0.0)),
                            ev.get("stage") or side_meta[side]["stage"],
                            ev.get("ambient_f") if ev.get("ambient_f") is not None else ambient_f,
                            humidity_pct,
                            now_local,
                            activity=act,
                        )
                if kind in ("piezo", "lps", "cap", "hello"):
                    for s, stg in stg_map.items():
                        pred = stg.feed_raw_event(ev)
                        if (
                            pred is not None
                            and s in brains
                            and brains[s].present
                            and side_meta[s]["mode"] == "adaptive"
                        ):
                            ml_stage_info = stg.live_stage_override(now_ts)
                            if (
                                ml_stage_info is not None
                                and ml_stage_info[0] != brains[s].last_pushed_stage
                                and (now_ts - brains[s].last_push_ts) >= 30.0
                            ):
                                hs = hs_map.get(s)
                                act = hs.activity_for(s) if hs else None
                                try:
                                    push_side_nudge(s, now_ts, now_local, ml_stage_info, act)
                                    threading.Thread(target=push_brain_status, daemon=True).start()
                                except Exception as exc:
                                    print(f"[brain:{s}] stage-transition push warning: {exc}", flush=True)

                # Periodically poll /api/state (every 60s) for stage/restlessness and push nudges
                if now_ts - last_state_poll >= 60.0:
                    last_state_poll = now_ts
                    try:
                        st = http_json(f"{base_url.rstrip('/')}/api/state")
                        amb = (st.get("hardware") or {}).get("ambient") or {}
                        if amb.get("temp_f") is not None:
                            ambient_f = float(amb["temp_f"])
                        if amb.get("humidity_pct") is not None:
                            humidity_pct = float(amb["humidity_pct"])
                        for s in ("left", "right"):
                            rt = st.get(s) or {}
                            scfg = (st.get("config") or {}).get(s) or {}
                            acfg = scfg.get("adaptive") or {}
                            if (
                                acfg.get("entry_temp_f") is not None
                                and acfg.get("deep_temp_f") is not None
                                and acfg.get("late_temp_f") is not None
                            ):
                                brains[s].sync_schedule_anchor(
                                    float(acfg["entry_temp_f"]),
                                    float(acfg["deep_temp_f"]),
                                    float(acfg["late_temp_f"]),
                                )
                            side_meta[s] = {
                                "stage": rt.get("adaptive_phase"),
                                "restlessness_5m": rt.get("restlessness_5m"),
                                "target_temp_f": float(rt.get("target_temp_f", 70.0)),
                                "mode": scfg.get("schedule_mode", "fixed"),
                            }
                            brains[s].last_stage = rt.get("adaptive_phase")
                            hs = hs_map.get(s)
                            act = hs.activity_for(s) if hs else None
                            brains[s].on_implicit_tick(
                                now_ts,
                                now_local,
                                side_meta[s]["stage"],
                                side_meta[s]["restlessness_5m"],
                                ambient_f,
                                humidity_pct,
                                side_meta[s]["target_temp_f"],
                                activity=act,
                            )
                            if brains[s].present and side_meta[s]["mode"] == "adaptive":
                                stg = stg_map.get(s)
                                ml_stage_info = stg.live_stage_override(now_ts) if stg is not None else None
                                stage_changed = (
                                    ml_stage_info is not None
                                    and ml_stage_info[0] != brains[s].last_pushed_stage
                                )
                                since_push = now_ts - brains[s].last_push_ts
                                if since_push >= push_interval_secs or (stage_changed and since_push >= 30.0):
                                    push_side_nudge(s, now_ts, now_local, ml_stage_info, act)
                        push_brain_status()
                        runtime_metrics.note_state_poll(True, now_ts)
                    except Exception as exc:
                        runtime_metrics.note_state_poll(False, now_ts)
                        print(f"[brain] state poll/push warning: {exc}", flush=True)
        except Exception as exc:
            if STOP:
                break
            runtime_metrics.note_ws_reconnect()
            print(f"[brain] disconnected ({exc}); retrying in {backoff:.0f}s", flush=True)
            time.sleep(backoff)
            backoff = min(30.0, backoff * 1.5)
        finally:
            runtime_metrics.set_ws_connected(False)
            if sock is not None:
                try:
                    sock.close()
                except Exception:
                    pass


def main():
    parser = argparse.ArgumentParser(description="Nocturne self-refining companion ML brain")
    parser.add_argument("--url", default="http://eight-pod:3000", help="Nocturne Pod HTTP base URL")
    parser.add_argument("--data-dir", default="./nocturne-brain", help="Persistent model state directory")
    parser.add_argument("--push-interval", type=float, default=300.0, help="Seconds between adaptive nudge refreshes")
    parser.add_argument(
        "--google-health-token",
        type=Path,
        default=None,
        help="Path to self-contained Google Health OAuth token JSON (defaults to <data-dir>/google_health_token.json)",
    )
    parser.add_argument(
        "--google-health-side",
        choices=("left", "right"),
        default="right",
        help="Which sleeper side receives Google Health workout/activity adaptations",
    )
    parser.add_argument(
        "--health-poll-interval",
        type=float,
        default=1800.0,
        help="Seconds between background Google Health activity polls (default: 1800s / 30m)",
    )
    parser.add_argument(
        "--http-bind",
        default="",
        help="Optional loopback HTTP bind for status & OAuth UI (e.g. 127.0.0.1:8765 behind Tailscale HTTPS)",
    )
    parser.add_argument(
        "--public-url",
        default="",
        help="Public HTTPS base URL for OAuth redirect_uri (e.g. https://nocturne-brain.tail09d5b.ts.net)",
    )
    parser.add_argument(
        "--raw-dir",
        type=Path,
        default=None,
        help="Read-only directory of archived nocturne-YYYY-MM-DD.jsonl.gz files for auto-enrolled TCN training",
    )
    parser.add_argument(
        "--trainer-bin",
        default=None,
        help="Optional PyTorch trainer executable path (defaults to sibling train_stager.py via current Python)",
    )
    parser.add_argument(
        "--target-nights",
        type=int,
        default=7,
        help="Minimum clean paired 0x34 nights required before auto-promoting a trained sleep-stage TCN (default: 7)",
    )
    args = parser.parse_args()

    signal.signal(signal.SIGINT, handle_sig)
    signal.signal(signal.SIGTERM, handle_sig)
    data_dir = Path(args.data_dir)
    shared_job_lock = threading.Lock()
    stagers: Dict[str, StagerManager] = {}
    health_syncs: Dict[str, GoogleHealthSync] = {}
    for s in ("left", "right"):
        stg = StagerManager(
            data_dir=data_dir,
            raw_dir=args.raw_dir,
            side=s,
            trainer_bin=args.trainer_bin,
            target_nights=args.target_nights,
            job_lock=shared_job_lock,
        )
        stagers[s] = stg
        tok_path = resolve_token_path(
            data_dir,
            s,
            legacy_token_path=args.google_health_token,
            legacy_side=args.google_health_side,
        )
        health_syncs[s] = GoogleHealthSync(
            data_dir=data_dir,
            token_path=tok_path,
            side=s,
            activity_interval_secs=args.health_poll_interval,
            on_labels_updated=(lambda _stg=stg: _stg.trigger_scan_async(allow_auto_train=True)),
        )
    run_loop(
        args.url,
        data_dir,
        args.push_interval,
        health_syncs=health_syncs,
        stagers=stagers,
        default_side=args.google_health_side,
        http_bind=args.http_bind,
        public_url=args.public_url,
    )


if __name__ == "__main__":
    main()
