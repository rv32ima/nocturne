#!/usr/bin/env python3
"""Nocturne Phase 4 Companion ML Brain (self-refining bedtime & thermal preference model).

Runs off-device (e.g. on peer2peer via NixOS) with zero third-party dependencies:
  - Streams live /ws/raw sensor + feedback events from eight-pod over Tailscale
  - Learns per-side personalized thermal preferences online via Bayesian Ridge regression
    with pessimistic uncertainty shrinkage and seasonal forgetting (from cover taps, UI
    adjustments, and calm/restless sleep windows)
  - Learns separate weekday vs weekend bedtime distributions (EWMA) from bed_entry_at
  - Pushes TTL-bounded nudges to POST /api/side/{side}/autopilot (Pod stays authoritative)
  - Persists human-readable learned weights & bedtime stats to JSON

SPDX-License-Identifier: GPL-3.0-only
"""

import argparse
import base64
import datetime
import json
import math
import os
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
except Exception:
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
        self._last_sleep_sync = 0.0
        self._warned_missing = False
        self._load_cached_activity()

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
                self._last_sleep_sync = now_ts
                print(
                    f"[health:{self.side}] sleep/HR synced: {len(labels)} stage segments, {len(hr_rows)} HR samples",
                    flush=True,
                )
        except Exception as exc:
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


def run_loop(
    base_url: str,
    data_dir: Path,
    push_interval_secs: float,
    health_sync: Optional[GoogleHealthSync] = None,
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
                                    f"{base_url.rstrip('/')}/api/side/{s}/autopilot",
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
    parser.add_argument("--push-interval", type=float, default=300.0, help="Seconds between autopilot nudge refreshes")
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
    run_loop(args.url, data_dir, args.push_interval, health_sync=health_sync)


if __name__ == "__main__":
    main()
