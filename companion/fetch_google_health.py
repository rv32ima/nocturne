#!/usr/bin/env python3
"""Google Health API v4 client for Nocturne sleep-stage & heart-rate calibration.

Fetches reconciled sleep stages, intraday heart rate, HRV, and respiratory rate
from the Google Health API (successor to the legacy Fitbit Web API) using OAuth 2.0
credentials stored in 1Password (`nocturne-oauth`) or environment variables.

Usage:
    # One-time OAuth consent (stores refresh token in ~/.config/nocturne/google_health_token.json)
    python3 companion/fetch_google_health.py --auth

    # Query last 2 days of sleep + heart rate and print summary
    python3 companion/fetch_google_health.py --days 2

    # Export sleep-stage labels for companion/train_stager.py
    python3 companion/fetch_google_health.py --days 7 --export-labels labels.json

SPDX-License-Identifier: GPL-3.0-only
"""

import argparse
import base64
import datetime as dt
import hashlib
import http.server
import json
import os
import secrets
import stat
import subprocess
import sys
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple

AUTH_URL = "https://accounts.google.com/o/oauth2/v2/auth"
TOKEN_URL = "https://oauth2.googleapis.com/token"
HEALTH_BASE = "https://health.googleapis.com/v4/users/me/dataTypes"

SCOPES = [
    "https://www.googleapis.com/auth/googlehealth.sleep.readonly",
    "https://www.googleapis.com/auth/googlehealth.health_metrics_and_measurements.readonly",
    "https://www.googleapis.com/auth/googlehealth.activity_and_fitness.readonly",
]

def _default_token_path() -> Path:
    try:
        return Path.home() / ".config" / "nocturne" / "google_health_token.json"
    except Exception:
        return Path("/var/lib/nocturne-brain/google_health_token.json")


DEFAULT_TOKEN_PATH = _default_token_path()

STAGE_MAP = {
    "AWAKE": "awake",
    "WAKE": "awake",
    "LIGHT": "light",
    "DEEP": "deep",
    "REM": "rem",
    "STAGE_TYPE_AWAKE": "awake",
    "STAGE_TYPE_LIGHT": "light",
    "STAGE_TYPE_DEEP": "deep",
    "STAGE_TYPE_REM": "rem",
}


def load_oauth_client(op_item: str = "nocturne-oauth") -> Tuple[str, str]:
    cid = os.environ.get("GOOGLE_HEALTH_CLIENT_ID")
    csec = os.environ.get("GOOGLE_HEALTH_CLIENT_SECRET")
    if cid and csec:
        return cid.strip(), csec.strip()

    op_bin = "/opt/homebrew/bin/op" if Path("/opt/homebrew/bin/op").exists() else "op"
    proc = subprocess.run(
        [op_bin, "item", "get", op_item, "--format", "json"],
        capture_output=True,
        text=True,
        check=True,
    )
    item = json.loads(proc.stdout)
    fields = {f.get("id"): f.get("value", "") for f in item.get("fields", [])}
    cid = (fields.get("username") or "").strip()
    csec = (fields.get("credential") or "").strip()
    if not cid or not csec:
        raise RuntimeError(f"1Password item '{op_item}' is missing username/credential fields")
    return cid, csec


def save_token(path: Path, token: Dict[str, Any]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix(".tmp")
    tmp.write_text(json.dumps(token, indent=2), encoding="utf-8")
    os.chmod(tmp, stat.S_IRUSR | stat.S_IWUSR)
    tmp.replace(path)


def post_form(url: str, data: Dict[str, str]) -> Dict[str, Any]:
    encoded = urllib.parse.urlencode(data).encode("utf-8")
    req = urllib.request.Request(
        url,
        data=encoded,
        headers={"Content-Type": "application/x-www-form-urlencoded"},
        method="POST",
    )
    try:
        with urllib.request.urlopen(req, timeout=20) as resp:
            return json.loads(resp.read().decode("utf-8"))
    except urllib.error.HTTPError as e:
        body = e.read().decode("utf-8", errors="replace")
        raise RuntimeError(f"HTTP {e.code} from {url}: {body}") from e


def run_oauth_flow(
    client_id: str,
    client_secret: str,
    token_path: Path,
    port: int = 8765,
    redirect_uri: Optional[str] = None,
    timeout_secs: int = 180,
) -> Dict[str, Any]:
    redirect = redirect_uri or f"http://127.0.0.1:{port}/callback"
    state = secrets.token_urlsafe(24)
    verifier = secrets.token_urlsafe(48)
    challenge = (
        base64.urlsafe_b64encode(hashlib.sha256(verifier.encode("ascii")).digest())
        .decode("ascii")
        .rstrip("=")
    )

    params = {
        "client_id": client_id,
        "redirect_uri": redirect,
        "response_type": "code",
        "scope": " ".join(SCOPES),
        "access_type": "offline",
        "prompt": "consent",
        "state": state,
        "code_challenge": challenge,
        "code_challenge_method": "S256",
    }
    consent_url = f"{AUTH_URL}?{urllib.parse.urlencode(params)}"

    result: Dict[str, Optional[str]] = {"code": None, "error": None, "state": None}

    class CallbackHandler(http.server.BaseHTTPRequestHandler):
        def do_GET(self) -> None:
            parsed = urllib.parse.urlparse(self.path)
            qs = urllib.parse.parse_qs(parsed.query)
            result["code"] = (qs.get("code") or [None])[0]
            result["error"] = (qs.get("error") or [None])[0]
            result["state"] = (qs.get("state") or [None])[0]

            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.end_headers()
            if result["code"] and not result["error"]:
                body = b"<html><body style='background:#000;color:#ddd;font-family:sans-serif;padding:40px'><h2>Nocturne OAuth connected :3</h2><p>You can close this tab now!</p></body></html>"
            else:
                err = result["error"] or "missing code"
                body = f"<html><body style='background:#000;color:#f88;font-family:sans-serif;padding:40px'><h2>OAuth error</h2><p>{err}</p></body></html>".encode("utf-8")
            self.wfile.write(body)

        def log_message(self, format: str, *args: Any) -> None:
            return

    server = http.server.HTTPServer(("127.0.0.1", port), CallbackHandler)
    server.timeout = timeout_secs

    print(f"OAUTH_CONSENT_URL={consent_url}", flush=True)
    print(f"Waiting for callback on {redirect} (timeout {timeout_secs}s)...", flush=True)

    server.handle_request()
    server.server_close()

    if result["error"]:
        raise RuntimeError(f"OAuth consent failed: {result['error']}")
    if not result["code"]:
        raise RuntimeError("Timed out waiting for OAuth callback")
    if result["state"] != state:
        raise RuntimeError("OAuth state mismatch")

    tok = post_form(
        TOKEN_URL,
        {
            "code": result["code"],
            "client_id": client_id,
            "client_secret": client_secret,
            "redirect_uri": redirect,
            "grant_type": "authorization_code",
            "code_verifier": verifier,
        },
    )
    tok["obtained_at"] = int(dt.datetime.now(dt.timezone.utc).timestamp())
    # Persist client_id/client_secret in the 0600 token file so headless hosts (e.g. peer2peer)
    # can refresh access tokens automatically without requiring 1Password CLI.
    tok["client_id"] = client_id
    tok["client_secret"] = client_secret
    save_token(token_path, tok)
    print(f"Saved OAuth token to {token_path} (scopes: {tok.get('scope', '')})", flush=True)
    return tok


def get_access_token(
    client_id: Optional[str],
    client_secret: Optional[str],
    token_path: Path,
) -> str:
    if not token_path.exists():
        raise RuntimeError(f"No token at {token_path}; run with --auth first")
    tok = json.loads(token_path.read_text(encoding="utf-8"))
    now = int(dt.datetime.now(dt.timezone.utc).timestamp())
    obtained = int(tok.get("obtained_at", 0))
    expires_in = int(tok.get("expires_in", 0))
    if tok.get("access_token") and now < obtained + expires_in - 60:
        return str(tok["access_token"])

    refresh = tok.get("refresh_token")
    if not refresh:
        raise RuntimeError("Token expired and no refresh_token stored; re-run --auth")

    cid = (client_id or os.environ.get("GOOGLE_HEALTH_CLIENT_ID") or tok.get("client_id") or "").strip()
    csec = (client_secret or os.environ.get("GOOGLE_HEALTH_CLIENT_SECRET") or tok.get("client_secret") or "").strip()
    if not cid or not csec:
        raise RuntimeError("Missing client_id/client_secret for token refresh")

    new_tok = post_form(
        TOKEN_URL,
        {
            "client_id": str(cid),
            "client_secret": str(csec),
            "refresh_token": str(refresh),
            "grant_type": "refresh_token",
        },
    )
    tok["access_token"] = new_tok["access_token"]
    tok["expires_in"] = new_tok.get("expires_in", 3600)
    tok["obtained_at"] = now
    tok["client_id"] = str(cid)
    tok["client_secret"] = str(csec)
    if "refresh_token" in new_tok:
        tok["refresh_token"] = new_tok["refresh_token"]
    save_token(token_path, tok)
    return str(tok["access_token"])


def health_get(access_token: str, path: str, params: Optional[Dict[str, str]] = None) -> Dict[str, Any]:
    url = f"{HEALTH_BASE}/{path}"
    if params:
        url = f"{url}?{urllib.parse.urlencode(params)}"
    req = urllib.request.Request(
        url,
        headers={
            "Authorization": f"Bearer {access_token}",
            "Accept": "application/json",
        },
        method="GET",
    )
    try:
        with urllib.request.urlopen(req, timeout=25) as resp:
            return json.loads(resp.read().decode("utf-8"))
    except urllib.error.HTTPError as e:
        body = e.read().decode("utf-8", errors="replace")
        raise RuntimeError(f"HTTP {e.code} GET {url}: {body}") from e


FILTER_FIELD = {
    "sleep": "sleep.interval.end_time",
    "heart-rate": "heart_rate.sample_time.physical_time",
    "exercise": "exercise.interval.civil_start_time",
    "active-zone-minutes": "active_zone_minutes.interval.start_time",
    "steps": "steps.interval.start_time",
    "active-minutes": "active_minutes.interval.start_time",
    "calories-in-heart-rate-zone": "calories_in_heart_rate_zone.interval.start_time",
}


def fetch_datapoints(
    access_token: str,
    data_type: str,
    start_iso: str,
    end_iso: Optional[str] = None,
    reconcile: bool = True,
    max_pages: int = 40,
) -> List[Dict[str, Any]]:
    suffix = "dataPoints:reconcile" if reconcile else "dataPoints"
    field = FILTER_FIELD.get(data_type)
    filt_parts: List[str] = []
    if field and "civil_" in field:
        # Session types like `exercise` filter on local civil date (no timezone suffix).
        # Widen by -1d / +2d so UTC-vs-local offset never drops a workout; callers filter exact UTC.
        st_dt = _parse_iso_dt(start_iso) or dt.datetime.now(dt.timezone.utc)
        en_dt = _parse_iso_dt(end_iso) if end_iso else dt.datetime.now(dt.timezone.utc)
        if en_dt is None:
            en_dt = dt.datetime.now(dt.timezone.utc)
        c_start = (st_dt.date() - dt.timedelta(days=1)).isoformat()
        c_end = (en_dt.date() + dt.timedelta(days=2)).isoformat()
        filt_parts.append(f'{field} >= "{c_start}"')
        filt_parts.append(f'{field} < "{c_end}"')
    elif field:
        filt_parts.append(f'{field} >= "{start_iso}"')
        if end_iso:
            filt_parts.append(f'{field} <= "{end_iso}"')

    points: List[Dict[str, Any]] = []
    page_token: Optional[str] = None

    for page in range(max_pages):
        params: Dict[str, str] = {"pageSize": "500"}
        if filt_parts:
            params["filter"] = " AND ".join(filt_parts)
        if page_token:
            params["pageToken"] = page_token
        try:
            res = health_get(access_token, f"{data_type}/{suffix}", params)
        except RuntimeError as e:
            if page == 0 and reconcile and ("404" in str(e) or "400" in str(e)):
                suffix = "dataPoints"
                continue
            raise

        batch = (
            res.get("dataPoints")
            or res.get("reconciledDataPoints")
            or res.get("items")
            or []
        )
        points.extend(batch)
        page_token = res.get("nextPageToken")
        if not page_token:
            break
    return points


def iso_to_ms(s: str) -> int:
    return int(dt.datetime.fromisoformat(s.replace("Z", "+00:00")).timestamp() * 1000)


def extract_stage_labels(sleep_points: List[Dict[str, Any]]) -> List[Dict[str, Any]]:
    labels: List[Dict[str, Any]] = []
    for dp in sleep_points:
        sl = dp.get("sleep") or dp
        stages = sl.get("stages") or sl.get("sleepStages") or []
        for seg in stages:
            st_raw = str(seg.get("type") or seg.get("stage") or "").upper()
            stage = STAGE_MAP.get(st_raw)
            if not stage:
                continue
            start_s = seg.get("startTime") or (seg.get("interval") or {}).get("startTime")
            end_s = seg.get("endTime") or (seg.get("interval") or {}).get("endTime")
            if start_s and end_s:
                labels.append(
                    {
                        "start_ms": iso_to_ms(start_s),
                        "end_ms": iso_to_ms(end_s),
                        "stage": stage,
                    }
                )
    labels.sort(key=lambda x: x["start_ms"])
    return labels


def extract_hr_series(hr_points: List[Dict[str, Any]]) -> List[Dict[str, Any]]:
    rows: List[Dict[str, Any]] = []
    for dp in hr_points:
        hr = dp.get("heartRate") or dp
        st = hr.get("sampleTime") or {}
        phys = st.get("physicalTime") if isinstance(st, dict) else None
        bpm = hr.get("beatsPerMinute")
        if phys and bpm is not None:
            rows.append({"ts_ms": iso_to_ms(phys), "bpm": float(bpm)})
    rows.sort(key=lambda x: x["ts_ms"])
    return rows


def _parse_iso_dt(s: Optional[str]) -> Optional[dt.datetime]:
    if not s or not isinstance(s, str):
        return None
    try:
        return dt.datetime.fromisoformat(s.replace("Z", "+00:00"))
    except Exception:
        return None


def _num(val: Any) -> float:
    if isinstance(val, (int, float)):
        return float(val)
    if isinstance(val, str):
        try:
            return float(val)
        except ValueError:
            return 0.0
    if isinstance(val, dict):
        for k in ("count", "value", "minutes", "activeZoneMinutes", "calories", "kcal", "inKilocalories"):
            if k in val:
                return _num(val[k])
    return 0.0


def _dedup_overlapping_workouts(raw_workouts: List[Dict[str, Any]]) -> List[Dict[str, Any]]:
    """Collapse overlapping duplicate exercise records from multiple synced apps/devices.

    When two sessions overlap by >= 50% of the shorter session's duration, keep the richer
    record (higher AZM, then higher kcal, then longer duration) so multi-source syncs
    (e.g. Pixel Watch + phone/Fitbit auto-detect) never double-count workout minutes.
    """
    if len(raw_workouts) <= 1:
        return list(raw_workouts)

    # Sort richest-first so authoritative wearable records (with AZM/kcal) win over passive duplicates.
    ranked = sorted(
        raw_workouts,
        key=lambda w: (
            w["_azm"] > 0.0,
            w["_azm"],
            w["_kcal"],
            w["_dur_mins"],
        ),
        reverse=True,
    )
    kept: List[Dict[str, Any]] = []
    for cand in ranked:
        c_st = cand["_start"]
        c_en = cand["_end"]
        duplicate = False
        if c_st is not None and c_en is not None and c_en > c_st:
            c_secs = (c_en - c_st).total_seconds()
            for prev in kept:
                p_st = prev["_start"]
                p_en = prev["_end"]
                if p_st is None or p_en is None or p_en <= p_st:
                    continue
                ov_secs = (min(c_en, p_en) - max(c_st, p_st)).total_seconds()
                if ov_secs <= 0:
                    continue
                shorter = min(c_secs, (p_en - p_st).total_seconds())
                if shorter > 0 and (ov_secs / shorter) >= 0.50:
                    duplicate = True
                    break
        if not duplicate:
            kept.append(cand)
    return kept


def summarize_activity(
    exercise_points: List[Dict[str, Any]],
    azm_points: List[Dict[str, Any]],
    steps_points: List[Dict[str, Any]],
    now_utc: Optional[dt.datetime] = None,
) -> Dict[str, Any]:
    """Summarize 24h workout & activity strain into clean features for nocturne_brain.py."""
    now = now_utc or dt.datetime.now(dt.timezone.utc)
    cutoff = now - dt.timedelta(hours=24)

    raw_workouts: List[Dict[str, Any]] = []
    for dp in exercise_points:
        ex = dp.get("exercise") or dp
        iv = ex.get("interval") or {}
        st = _parse_iso_dt(iv.get("startTime") or ex.get("startTime"))
        en = _parse_iso_dt(iv.get("endTime") or ex.get("endTime"))
        if en is None or en < cutoff:
            continue
        dur_mins = max(0.0, (en - st).total_seconds() / 60.0) if st else _num(ex.get("activeDuration")) / 60.0
        metrics = ex.get("metricsSummary") or ex.get("metrics") or {}
        azm = _num(metrics.get("activeZoneMinutes") or ex.get("activeZoneMinutes"))
        kcal = _num(metrics.get("calories") or metrics.get("activeCalories") or ex.get("calories"))
        ex_type = str(ex.get("exerciseType") or ex.get("type") or ex.get("displayName") or "workout")
        ex_type = ex_type.replace("EXERCISE_TYPE_", "").lower().replace("_", " ").strip() or "workout"
        raw_workouts.append(
            {
                "_start": st,
                "_end": en,
                "_dur_mins": dur_mins,
                "_azm": azm,
                "_kcal": kcal,
                "type": ex_type,
                "start": st.isoformat() if st else None,
                "end": en.isoformat(),
                "duration_mins": round(dur_mins, 1),
                "azm": round(azm, 1),
                "kcal": round(kcal, 1),
            }
        )

    deduped = _dedup_overlapping_workouts(raw_workouts)
    workouts: List[Dict[str, Any]] = []
    total_workout_mins = 0.0
    workout_azm = 0.0
    workout_kcal = 0.0
    latest_end: Optional[dt.datetime] = None
    latest_type: Optional[str] = None
    for w in deduped:
        total_workout_mins += w["_dur_mins"]
        workout_azm += w["_azm"]
        workout_kcal += w["_kcal"]
        if latest_end is None or w["_end"] > latest_end:
            latest_end = w["_end"]
            latest_type = w["type"]
        workouts.append(
            {
                "type": w["type"],
                "start": w["start"],
                "end": w["end"],
                "duration_mins": w["duration_mins"],
                "azm": w["azm"],
                "kcal": w["kcal"],
            }
        )

    stream_azm = 0.0
    for dp in azm_points:
        obj = dp.get("activeZoneMinutes") or dp.get("activeMinutes") or dp
        iv = obj.get("interval") or {}
        en = _parse_iso_dt(iv.get("endTime") or obj.get("endTime"))
        if en is not None and en < cutoff:
            continue
        stream_azm += _num(obj.get("activeZoneMinutes") or obj.get("minutes") or obj.get("count") or obj)

    total_steps = 0.0
    for dp in steps_points:
        obj = dp.get("steps") or dp
        iv = obj.get("interval") or {}
        en = _parse_iso_dt(iv.get("endTime") or obj.get("endTime"))
        if en is not None and en < cutoff:
            continue
        total_steps += _num(obj.get("count") or obj.get("steps") or obj)

    azm_24h = max(workout_azm, stream_azm)
    # Normalized 0.0..1.5 daily strain score:
    # - 0.0 on a low-activity rest day
    # - ~0.7 on a 30m moderate workout / ~30 AZM
    # - 1.2..1.5 on a heavy training day (>=45 AZM or >=60m workout)
    step_bonus = max(0.0, (total_steps - 5000.0) / 15000.0) * 0.3
    day_strain = min(1.5, (azm_24h / 45.0) * 0.7 + (total_workout_mins / 60.0) * 0.6 + step_bonus)

    hours_since: Optional[float] = None
    late_workout = 0.0
    if latest_end is not None:
        hours_since = max(0.0, (now - latest_end).total_seconds() / 3600.0)
        # 1.0 if a workout finished <= 4h ago, smoothly tapering to 0.0 at 10h
        if total_workout_mins >= 10.0:
            late_workout = max(0.0, min(1.0, (10.0 - hours_since) / 6.0))

    workouts.sort(key=lambda w: w["end"])
    return {
        "updated_at": now.isoformat(),
        "day_strain": round(day_strain, 3),
        "late_workout": round(late_workout, 3),
        "total_workout_mins_24h": round(total_workout_mins, 1),
        "active_zone_mins_24h": round(azm_24h, 1),
        "workout_kcal_24h": round(workout_kcal, 1),
        "steps_24h": int(round(total_steps)),
        "hours_since_workout": round(hours_since, 2) if hours_since is not None else None,
        "latest_workout_type": latest_type,
        "workouts": workouts,
    }


def fetch_activity_summary(
    access_token: str,
    now_utc: Optional[dt.datetime] = None,
    lookback_hours: int = 24,
) -> Dict[str, Any]:
    now = now_utc or dt.datetime.now(dt.timezone.utc)
    start_iso = (now - dt.timedelta(hours=lookback_hours)).strftime("%Y-%m-%dT%H:%M:%SZ")

    def _safe_fetch(dtype: str, reconcile: bool = True) -> List[Dict[str, Any]]:
        try:
            return fetch_datapoints(access_token, dtype, start_iso, reconcile=reconcile, max_pages=10)
        except RuntimeError as exc:
            # 403 means scope missing; surface that clearly so callers know to re-run --auth
            if "HTTP 403" in str(exc) or "PERMISSION_DENIED" in str(exc):
                raise
            print(f"[health] {dtype} fetch skipped: {exc}", file=sys.stderr, flush=True)
            return []

    exercises = _safe_fetch("exercise", reconcile=False)
    azm = _safe_fetch("active-zone-minutes", reconcile=True)
    if not azm:
        azm = _safe_fetch("active-minutes", reconcile=False)
    steps = _safe_fetch("steps", reconcile=True)
    return summarize_activity(exercises, azm, steps, now_utc=now)


def main() -> None:
    ap = argparse.ArgumentParser(description="Fetch Fitbit / Pixel Watch data via Google Health API v4")
    ap.add_argument("--auth", action="store_true", help="Run interactive local OAuth consent flow")
    ap.add_argument("--port", type=int, default=8765, help="Local callback port for --auth")
    ap.add_argument("--redirect-uri", default=None, help="Explicit redirect URI (if Web OAuth client)")
    ap.add_argument("--op-item", default="nocturne-oauth", help="1Password item name")
    ap.add_argument("--token-path", type=Path, default=DEFAULT_TOKEN_PATH)
    ap.add_argument("--days", type=int, default=2, help="Lookback window in days")
    ap.add_argument("--dump-raw", type=Path, default=None, help="Save raw JSON response")
    ap.add_argument("--export-labels", type=Path, default=None, help="Export train_stager.py label JSON")
    ap.add_argument("--export-hr", type=Path, default=None, help="Export calibrated HR series JSON")
    ap.add_argument("--export-activity", type=Path, default=None, help="Export 24h workout/activity summary JSON")
    args = ap.parse_args()

    cid: Optional[str] = None
    csec: Optional[str] = None
    if args.auth or not args.token_path.exists():
        cid, csec = load_oauth_client(args.op_item)
    else:
        cid = (os.environ.get("GOOGLE_HEALTH_CLIENT_ID") or "").strip() or None
        csec = (os.environ.get("GOOGLE_HEALTH_CLIENT_SECRET") or "").strip() or None
        if not cid or not csec:
            try:
                tok_preview = json.loads(args.token_path.read_text(encoding="utf-8"))
                cid = cid or tok_preview.get("client_id")
                csec = csec or tok_preview.get("client_secret")
            except Exception:
                pass
        if not cid or not csec:
            cid, csec = load_oauth_client(args.op_item)

    if args.auth:
        assert cid and csec
        run_oauth_flow(cid, csec, args.token_path, port=args.port, redirect_uri=args.redirect_uri)
        return

    token = get_access_token(cid, csec, args.token_path)
    now = dt.datetime.now(dt.timezone.utc)
    start_iso = (now - dt.timedelta(days=args.days)).strftime("%Y-%m-%dT%H:%M:%SZ")

    out: Dict[str, Any] = {"fetched_at": now.isoformat(), "start_iso": start_iso}
    for dtype in ("sleep", "heart-rate"):
        try:
            pts = fetch_datapoints(token, dtype, start_iso)
            out[dtype] = pts
            print(f"{dtype}: {len(pts)} dataPoints", flush=True)
        except Exception as e:
            out[f"{dtype}_error"] = str(e)
            print(f"{dtype} ERROR: {e}", file=sys.stderr, flush=True)

    try:
        act = fetch_activity_summary(token, now_utc=now, lookback_hours=max(24, args.days * 24))
        out["activity"] = act
        print(
            f"activity: strain={act['day_strain']:.2f} late={act['late_workout']:.2f} "
            f"workouts={len(act['workouts'])} ({act['total_workout_mins_24h']}m, "
            f"AZM={act['active_zone_mins_24h']}, steps={act['steps_24h']})",
            flush=True,
        )
    except Exception as e:
        out["activity_error"] = str(e)
        print(f"activity ERROR: {e}", file=sys.stderr, flush=True)

    if args.dump_raw:
        args.dump_raw.write_text(json.dumps(out, indent=2), encoding="utf-8")
        print(f"Wrote raw dump to {args.dump_raw}")

    if args.export_labels and isinstance(out.get("sleep"), list):
        labels = extract_stage_labels(out["sleep"])
        args.export_labels.write_text(json.dumps(labels, indent=2), encoding="utf-8")
        print(f"Exported {len(labels)} stage segments to {args.export_labels}")

    if args.export_hr and isinstance(out.get("heart-rate"), list):
        hr_rows = extract_hr_series(out["heart-rate"])
        args.export_hr.write_text(json.dumps(hr_rows, indent=2), encoding="utf-8")
        print(f"Exported {len(hr_rows)} HR samples to {args.export_hr}")

    if args.export_activity and isinstance(out.get("activity"), dict):
        args.export_activity.write_text(json.dumps(out["activity"], indent=2), encoding="utf-8")
        print(f"Exported activity summary to {args.export_activity}")

    if isinstance(out.get("sleep"), list) and out["sleep"]:
        sl = out["sleep"][-1].get("sleep", {})
        iv = sl.get("interval", {})
        print(f"Latest sleep: {iv.get('startTime')} -> {iv.get('endTime')} ({len(sl.get('stages', []))} stages)")
    if isinstance(out.get("heart-rate"), list) and out["heart-rate"]:
        hr_rows = extract_hr_series(out["heart-rate"])
        if hr_rows:
            first_t = dt.datetime.fromtimestamp(hr_rows[0]["ts_ms"] / 1000, dt.timezone.utc).isoformat()
            last_t = dt.datetime.fromtimestamp(hr_rows[-1]["ts_ms"] / 1000, dt.timezone.utc).isoformat()
            bpms = [r["bpm"] for r in hr_rows]
            print(f"HR range: {first_t} -> {last_t} ({len(hr_rows)} pts, {min(bpms):.0f}-{max(bpms):.0f} bpm)")


if __name__ == "__main__":
    main()
