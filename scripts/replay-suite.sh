#!/usr/bin/env bash
set -euo pipefail

# Run Nocturne's production Rust replay regression suite against locally cached
# night archives + Pixel Watch ground truth. Keeps private biometric archives
# out of git while guarding every change against regressions before deploy.

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
REPLAY_BIN="${NOCTURNE_REPLAY_BIN:-$REPO_ROOT/result/bin/nocturne-replay}"
DATA_DIR="${NOCTURNE_REPLAY_DIR:-/tmp/nocturne_debrief}"

if [[ ! -x "$REPLAY_BIN" ]]; then
  echo "nocturne-replay binary not found at $REPLAY_BIN" >&2
  echo "build it first with: nix build .#default" >&2
  exit 1
fi

ran=0

# Case 1: Night #1 full archive (legacy 50 Hz lps-only stream -> verifies presence,
# breathing coherence separation, coupling-invariant motion, adaptive staging, and
# noise-gated HR rejection).
if [[ -f "$DATA_DIR/nocturne-2026-12-26.jsonl.gz" && -f "$DATA_DIR/watch_labels.json" && -f "$DATA_DIR/watch_hr.json" ]]; then
  echo "=== Suite 1a: Night #1 empty-bed presence guardrail (16:00-20:30 PST) ==="
  (gzip -dc "$DATA_DIR/nocturne-2026-12-26.jsonl.gz" 2>/dev/null || true) | "$REPLAY_BIN" - \
    --side right \
    --watch-labels "$DATA_DIR/watch_labels.json" \
    --start-ms 1798243200000 \
    --end-ms 1798259400000 \
    --max-empty-false-presence 0.5
  ran=$((ran + 1))

  echo ""
  echo "=== Suite 1b: Night #1 full sleep replay (presence, breathing, motion, staging, HR noise gate) ==="
  (gzip -dc "$DATA_DIR/nocturne-2026-12-26.jsonl.gz" 2>/dev/null || true) | "$REPLAY_BIN" - \
    --side right \
    --watch-hr "$DATA_DIR/watch_hr.json" \
    --watch-labels "$DATA_DIR/watch_labels.json" \
    --min-occupied-presence 98.0 \
    --min-br-coverage 80.0 \
    --min-deep-vs-awake-br-r 0.20 \
    --min-awake-vs-deep-motion 2.00 \
    --require-sleep-stages \
    --max-hr-locks 300
  ran=$((ran + 1))
fi

# Case 2: Live 0x34 500 Hz piezo-dual stair-sprint recovery capture (verifies real
# 0x34 BCG HR accuracy against synced Pixel Watch 4 ground truth).
if [[ -f "$DATA_DIR/live_0x34_stairs.jsonl" && -f "$DATA_DIR/watch_hr_stairs.json" ]]; then
  echo ""
  echo "=== Suite 2: Live 0x34 500 Hz piezo-dual HR calibration (post-stairs recovery) ==="
  # Slice settled recovery window (11:43:50..11:44:25 PST = 1798314230000..1798314265000 ms)
  "$REPLAY_BIN" "$DATA_DIR/live_0x34_stairs.jsonl" \
    --side right \
    --watch-hr "$DATA_DIR/watch_hr_stairs.json" \
    --start-ms 1798314215000 \
    --end-ms 1798314265000 \
    --min-hr-locks 15 \
    --max-hr-mae 3.5
  ran=$((ran + 1))
fi

# Case 3: Night #2 full 0x34 500 Hz archive (verifies full-night 500 Hz BCG HR accuracy,
# empty-bed + single-sleeper crosstalk rejection, and dual-occupancy high-partner hold).
if [[ -f "$DATA_DIR/nocturne-2026-12-27.jsonl.gz" && -f "$DATA_DIR/watch_labels_night2.json" && -f "$DATA_DIR/watch_hr_night2.json" ]]; then
  NIGHT2_BL="1157.33,1235.10,1128.10,1112.57,1286.71,1055.57"

  echo ""
  echo "=== Suite 3a: Night #2 empty-bed presence guardrail (16:00-19:50 PST) ==="
  (gzip -dc "$DATA_DIR/nocturne-2026-12-27.jsonl.gz" 2>/dev/null || true) | "$REPLAY_BIN" - \
    --side right \
    --baseline "$NIGHT2_BL" \
    --watch-labels "$DATA_DIR/watch_labels_night2.json" \
    --start-ms 1798329600000 \
    --end-ms 1798343400000 \
    --max-empty-false-presence 0.5
  ran=$((ran + 1))

  echo ""
  echo "=== Suite 3b: Night #2 solo-Right empty-Left crosstalk guardrail (22:30-23:50 PST) ==="
  (gzip -dc "$DATA_DIR/nocturne-2026-12-27.jsonl.gz" 2>/dev/null || true) | "$REPLAY_BIN" - \
    --side left \
    --baseline "$NIGHT2_BL" \
    --watch-labels "$DATA_DIR/watch_labels_night2.json" \
    --start-ms 1798353000000 \
    --end-ms 1798357800000 \
    --max-empty-false-presence 0.5
  ran=$((ran + 1))

  echo ""
  echo "=== Suite 3c: Night #2 full 0x34 500 Hz dual-occupancy replay (HR, breathing, presence) ==="
  (gzip -dc "$DATA_DIR/nocturne-2026-12-27.jsonl.gz" 2>/dev/null || true) | "$REPLAY_BIN" - \
    --side right \
    --baseline "$NIGHT2_BL" \
    --watch-hr "$DATA_DIR/watch_hr_night2.json" \
    --watch-labels "$DATA_DIR/watch_labels_night2.json" \
    --min-occupied-presence 94.0 \
    --max-hr-mae 3.0 \
    --min-hr-locks 5000 \
    --min-br-coverage 85.0 \
    --min-deep-vs-awake-br-r 0.20 \
    --min-awake-vs-deep-motion 1.50 \
    --require-sleep-stages
  ran=$((ran + 1))
fi

# Additional nightly archives named night-YYYY-MM-DD.jsonl.gz (with matching watch_*.json)
for gz in "$DATA_DIR"/night-*.jsonl.gz; do
  [[ -e "$gz" ]] || continue
  base="${gz%.jsonl.gz}"
  args=(--side right --min-occupied-presence 95.0 --min-br-coverage 80.0 --require-sleep-stages)
  if [[ -f "${base}_hr.json" ]]; then
    args+=(--watch-hr "${base}_hr.json" --max-hr-mae 5.0 --min-hr-locks 200)
  fi
  if [[ -f "${base}_labels.json" ]]; then
    args+=(--watch-labels "${base}_labels.json" --max-empty-false-presence 1.0 --min-deep-vs-awake-br-r 0.15 --min-awake-vs-deep-motion 1.10)
  fi
  echo ""
  echo "=== Nightly archive: $(basename "$gz") ==="
  (gzip -dc "$gz" 2>/dev/null || true) | "$REPLAY_BIN" - "${args[@]}"
  ran=$((ran + 1))
done

if [[ "$ran" -eq 0 ]]; then
  echo "no replay archives found in $DATA_DIR" >&2
  exit 1
fi

echo ""
echo "All $ran replay regression suites PASSED!"
