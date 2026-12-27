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
import sys
import threading
import time
import urllib.parse
import urllib.request
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple

import numpy as np
from scipy import linalg as sla

# Allow importing sibling fetch_google_health.py regardless of cwd / Nix store wrapper path
_COMPANION_DIR = str(Path(__file__).resolve().parent)
if _COMPANION_DIR not in sys.path:
    sys.path.insert(0, _COMPANION_DIR)
try:
    import fetch_google_health as ghealth
except Exception as _ghealth_err:
    print(f"[brain] WARNING: failed to import fetch_google_health: {_ghealth_err}", flush=True)
    ghealth = None  # type: ignore[assignment]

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
        self.present = False
        self.bed_entry_ts: Optional[float] = None
        self.empty_since_ts: Optional[float] = None
        self.last_stage: Optional[str] = None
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
        except Exception as exc:
            print(f"[brain:{self.side}] failed loading state ({exc}); starting fresh", flush=True)

    def save_atomic(self):
        self.state_path.parent.mkdir(parents=True, exist_ok=True)
        payload = {
            "side": self.side,
            "updated_at": datetime.datetime.now(datetime.timezone.utc).isoformat(),
            "thermal": self.thermal.to_dict(),
            "bedtime": self.bedtime.to_dict(),
        }
        tmp = self.state_path.with_suffix(".json.tmp")
        tmp.write_text(json.dumps(payload, indent=2), encoding="utf-8")
        tmp.replace(self.state_path)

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
                nudge = 0.5 if current_target_f < 78.0 else -0.5
                x = self.current_context(now_local, stage, ambient_f, humidity_pct, activity=activity)
                self.thermal.update(x, self.last_pushed_offset + nudge, weight=0.20, explicit=False)
                self.restless_since_ts = now_ts
                self.save_atomic()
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


class GoogleHealthSync:
    """Headless background Google Health v4 poller (activity/workouts + sleep/HR archives)."""

    def __init__(
        self,
        data_dir: Path,
        token_path: Path,
        side: str = "right",
        activity_interval_secs: float = 1800.0,
        sleep_interval_secs: float = 21600.0,
    ):
        self.data_dir = data_dir
        self.token_path = token_path
        self.side = side
        self.activity_interval_secs = max(300.0, activity_interval_secs)
        self.sleep_interval_secs = max(1800.0, sleep_interval_secs)
        self._lock = threading.Lock()
        self._activity: Optional[Dict[str, Any]] = None
        self._last_sync_at: Optional[str] = None
        self._last_error: Optional[str] = None
        self._last_sleep_sync = 0.0
        self._last_sleep_segments = 0
        self._last_hr_samples = 0
        self._warned_missing = False
        self._load_cached_activity()

    def status_dict(self) -> Dict[str, Any]:
        with self._lock:
            act = dict(self._activity) if self._activity else None
            last_sync = self._last_sync_at
            last_err = self._last_error
            sleep_segs = self._last_sleep_segments
            hr_n = self._last_hr_samples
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
                start_iso = (now - datetime.timedelta(days=2)).strftime("%Y-%m-%dT%H:%M:%SZ")
                sleep_pts = ghealth.fetch_datapoints(access, "sleep", start_iso)
                hr_pts = ghealth.fetch_datapoints(access, "heart-rate", start_iso)
                labels = ghealth.extract_stage_labels(sleep_pts)
                hr_rows = ghealth.extract_hr_series(hr_pts)
                if labels:
                    self._write_atomic(self.data_dir / f"health-labels-{self.side}.json", labels)
                if hr_rows:
                    self._write_atomic(self.data_dir / f"health-hr-{self.side}.json", hr_rows)
                with self._lock:
                    self._last_sleep_segments = len(labels)
                    self._last_hr_samples = len(hr_rows)
                self._last_sleep_sync = now_ts
                print(
                    f"[health:{self.side}] sleep/HR synced: {len(labels)} stage segments, {len(hr_rows)} HR samples",
                    flush=True,
                )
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


def start_control_http_server(
    bind_addr: str,
    public_url: str,
    brains: Dict[str, SideBrain],
    health_sync: GoogleHealthSync,
) -> Optional[threading.Thread]:
    """Serve pitch-black OLED status & self-service Google Health OAuth over loopback (behind Tailscale HTTPS)."""
    if not bind_addr:
        return None
    host, _, port_s = bind_addr.rpartition(":")
    host = host or "127.0.0.1"
    port = int(port_s) if port_s else 8765
    pub = public_url.rstrip("/")
    pending_oauth: Dict[str, Tuple[str, float]] = {}
    oauth_lock = threading.Lock()

    class BrainHttpHandler(http.server.BaseHTTPRequestHandler):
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
            self.send_header("Content-Length", str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)

        def _redirect(self, location: str) -> None:
            self.send_response(302)
            self.send_header("Location", location)
            self.end_headers()

        def do_GET(self) -> None:
            parsed = urllib.parse.urlparse(self.path)
            path = parsed.path
            qs = urllib.parse.parse_qs(parsed.query)

            if path == "/api/status":
                self._send_json(
                    200,
                    {
                        "public_url": pub,
                        "health": health_sync.status_dict(),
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
                            }
                            for s, b in brains.items()
                        },
                    },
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
                cid, csec = _load_oauth_client_env(health_sync.token_path)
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
                    # Prune stale pending flows (>10 min)
                    for k in [k for k, (_, ts) in pending_oauth.items() if now_ts - ts > 600]:
                        pending_oauth.pop(k, None)
                    pending_oauth[state] = (verifier, now_ts)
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
                verifier, _ = entry
                cid, csec = _load_oauth_client_env(health_sync.token_path)
                if not cid or not csec:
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
                    ghealth.save_token(health_sync.token_path, tok)
                    # Force immediate sync in background
                    health_sync._last_sleep_sync = 0.0
                    threading.Thread(target=health_sync.poll_once, daemon=True).start()
                    self._redirect("/?connected=1")
                except Exception as exc:
                    self._send_html(500, f"<body style='background:#000;color:#f88;padding:40px'>Token exchange failed: {html.escape(str(exc))}</body>")
                return

            if path == "/":
                hs = health_sync.status_dict()
                act = hs.get("activity") or {}
                connected_banner = (
                    "<div style='padding:10px 14px;border-radius:10px;background:#0a2a16;border:1px solid #1e6b3a;color:#86efac;margin-bottom:16px'>"
                    "Google Health connected & syncing in background :3</div>"
                    if qs.get("connected")
                    else ""
                )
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

                side_cards = ""
                for s, b in brains.items():
                    w_items = " ".join(f"{k}:{v:+.2f}" for k, v in b.thermal.human_summary().items() if abs(v) > 0.01)
                    side_cards += (
                        f"<div class='card'><div class='lbl'>{s.upper()} SIDE</div>"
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
.card{{background:#0a0a0c;border:1px solid #1c1f26;border-radius:16px;padding:18px;margin-top:14px}}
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
<div class="card">
  <div class="lbl">GOOGLE HEALTH ({html.escape(hs['side'].upper())} SIDE)</div>
  <div class="val" style="color:{status_color}">{html.escape(status_text)}</div>
  <div class="sub" style="margin-top:4px">Last sync: {html.escape(str(hs['last_sync_at'] or 'never'))} · Sleep segments: {hs['sleep_segments']} · HR samples: {hs['hr_samples']}</div>
  <div class="sub" style="margin-top:8px">24h Strain: <b>{act.get('day_strain', 0.0)}</b> · Late workout: <b>{act.get('late_workout', 0.0)}</b> · AZM: <b>{act.get('active_zone_mins_24h', 0)}</b> · Steps: <b>{act.get('steps_24h', 0)}</b></div>
  <div style="margin-top:8px">{workouts_html}</div>
  <div class="row">
    <a class="btn primary" href="/auth/start">{'Re-authorize Google Health' if hs['has_token'] else 'Connect Google Health'}</a>
    <form method="post" action="/health/sync" style="margin:0"><button class="btn ghost" type="submit">Sync Now</button></form>
  </div>
</div>
{side_cards}
</body></html>"""
                self._send_html(200, page)
                return

            self._send_html(404, "Not found")

        def do_POST(self) -> None:
            parsed = urllib.parse.urlparse(self.path)
            if parsed.path == "/health/sync":
                threading.Thread(target=health_sync.poll_once, daemon=True).start()
                self._redirect("/")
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
    health_sync: Optional[GoogleHealthSync] = None,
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
    if health_sync is not None:
        health_sync.start()
        if http_bind:
            start_control_http_server(
                http_bind,
                public_url or f"http://{http_bind}",
                brains,
                health_sync,
            )
    ambient_f: Optional[float] = None
    humidity_pct: Optional[float] = None
    last_state_poll = 0.0
    side_meta = {
        "left": {"stage": None, "restlessness_5m": None, "target_temp_f": 70.0, "mode": "fixed"},
        "right": {"stage": None, "restlessness_5m": None, "target_temp_f": 70.0, "mode": "fixed"},
    }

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
            print(f"[brain] connected to {base_url}/ws/raw", flush=True)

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
                        act = health_sync.activity_for(side) if health_sync else None
                        brains[side].on_explicit_feedback(
                            float(ev.get("delta_f", 0.0)),
                            ev.get("stage") or side_meta[side]["stage"],
                            ev.get("ambient_f") if ev.get("ambient_f") is not None else ambient_f,
                            humidity_pct,
                            now_local,
                            activity=act,
                        )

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
                            side_meta[s] = {
                                "stage": rt.get("adaptive_phase"),
                                "restlessness_5m": rt.get("restlessness_5m"),
                                "target_temp_f": float(rt.get("target_temp_f", 70.0)),
                                "mode": scfg.get("schedule_mode", "fixed"),
                            }
                            brains[s].last_stage = rt.get("adaptive_phase")
                            act = health_sync.activity_for(s) if health_sync else None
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
                            if (
                                brains[s].present
                                and side_meta[s]["mode"] == "adaptive"
                                and (now_ts - brains[s].last_push_ts) >= push_interval_secs
                            ):
                                offset_f, conf, reason = brains[s].compute_nudge(
                                    now_local,
                                    side_meta[s]["stage"],
                                    ambient_f,
                                    humidity_pct,
                                    activity=act,
                                )
                                brains[s].last_pushed_offset = offset_f
                                brains[s].last_push_ts = now_ts
                                if (
                                    brains[s].thermal.n_explicit + brains[s].thermal.n_implicit == 0
                                    and abs(offset_f) < 0.25
                                ):
                                    reason = f"observing · night #{brains[s].thermal.n_nights + 1}"
                                http_json(
                                    f"{base_url.rstrip('/')}/api/side/{s}/adaptive/nudge",
                                    method="POST",
                                    body={
                                        "offset_f": offset_f,
                                        "ttl_secs": NUDGE_TTL_SECS,
                                        "confidence": round(conf, 2),
                                        "reason": reason,
                                    },
                                )
                    except Exception as exc:
                        print(f"[brain] state poll/push warning: {exc}", flush=True)
        except Exception as exc:
            if STOP:
                break
            print(f"[brain] disconnected ({exc}); retrying in {backoff:.0f}s", flush=True)
            time.sleep(backoff)
            backoff = min(30.0, backoff * 1.5)
        finally:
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
    args = parser.parse_args()

    signal.signal(signal.SIGINT, handle_sig)
    signal.signal(signal.SIGTERM, handle_sig)
    data_dir = Path(args.data_dir)
    token_path = args.google_health_token or (data_dir / "google_health_token.json")
    health_sync = GoogleHealthSync(
        data_dir=data_dir,
        token_path=token_path,
        side=args.google_health_side,
        activity_interval_secs=args.health_poll_interval,
    )
    run_loop(
        args.url,
        data_dir,
        args.push_interval,
        health_sync=health_sync,
        http_bind=args.http_bind,
        public_url=args.public_url,
    )


if __name__ == "__main__":
    main()
