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
]

DEFAULT_TOKEN_PATH = Path.home() / ".config" / "nocturne" / "google_health_token.json"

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
    save_token(token_path, tok)
    print(f"Saved OAuth token to {token_path} (scopes: {tok.get('scope', '')})", flush=True)
    return tok


def get_access_token(client_id: str, client_secret: str, token_path: Path) -> str:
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

    new_tok = post_form(
        TOKEN_URL,
        {
            "client_id": client_id,
            "client_secret": client_secret,
            "refresh_token": refresh,
            "grant_type": "refresh_token",
        },
    )
    tok["access_token"] = new_tok["access_token"]
    tok["expires_in"] = new_tok.get("expires_in", 3600)
    tok["obtained_at"] = now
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
    if field:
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
    args = ap.parse_args()

    cid, csec = load_oauth_client(args.op_item)
    if args.auth:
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
