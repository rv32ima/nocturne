# Nocturne Roadmap

Nocturne already replaces the stock Pod 4 cloud/C++/.NET/Node stack with a single ~4.3 MB static Rust daemon, direct UART/I2C control, automatic cover power-cycle recovery, OLED bedside UI, and Home Assistant MQTT auto-discovery.

The next big step is closing the gap with Eight Sleep's Autopilot — without cloud ML black boxes, subscriptions, or eMMC-thrashing databases. Everything below is built on deterministic, inspectable rules driven by the live sensors Nocturne already reads in memory (6-zone capacitance presence, 24-bit piezo BCG/motion, and cover ambient temperature/humidity), with hard temperature guardrails and clear explanations for every automatic adjustment.

## Phase 1: Native Thermal Wake Alarm (Shipped)

Unified wake alarms now fold thermal warm-up directly into `AlarmConfig` (`thermal_wake`, `temp_f`, `ramp_minutes`, `hold_minutes`), with smooth 1 °F lead-in ramping peaking at `alarm.time`, automatic shift/cancel with alarm overrides & skips, instant heat shutoff on alarm dismissal (cover tap or UI) or bed exit (`present == false`), amber ramp visualization in the Schedules curve editor & Bedside mini-curve, and Home Assistant MQTT controls (`Away`, `Skip Alarm`, `Thermal Wake`, `Thermal Wake Temp`, `Thermal Wake Active`).

## Phase 2: Bedtime-Relative Adaptive Schedules (Local Autopilot — Shipped)

Each side can now switch between `fixed` (wall-clock curve) and `adaptive` (anchored to actual `bed_entry_at` detected by capacitance + piezo presence), with zero cloud black boxes:

1. **Bedtime prep & timeout:** Starts at `prep_time` holding `entry_temp_f` and auto-shuts off after `prep_timeout_minutes` (default 120m) if nobody gets into bed.
2. **Automatic cyclical sleep-stage detection:** Detects sleep onset (staying at bedtime temp while reading/scrolling) and cycles automatically across `awake`, `light`, `deep` (rock-still + lowered steady HR/breathing), and `rem` (still body + elevated cardiorespiratory variability after REM latency) with anti-thrash dwell hysteresis, handing off to Phase 1 `wake` and morning empty-bed auto-off — only 3 comfort temps (`bedtime`, `deep`, `REM`) to configure, zero manual phase-minute cutoffs.
3. **Bounded closed-loop nudges:** Live cover `[ambient]` room temp/humidity compensation (`±2°F` around `70°F`) and rolling 5-minute 24-bit piezo `restlessness_guard` (`±2°F` toward neutral, rate-limited `0.5°F / 15m`).
4. **Zero mystery state & live-shifting UI:** Every active adjustment is exposed via `adaptive_reason` in `/api/state`, Bedside cards, Home Assistant MQTT (`Schedule Mode` select, `Motion Index`, `Autopilot` sensor), and a live-shifting draggable Adaptive SVG curve in Schedules.

## Phase 3: Biometrics Polish & Low-Wear Sleep Summaries (Shipped)

- **Breathing rate (`src/biometrics/breathing.rs`):** Extracts respiratory rate (`8–28 br/min`, `0.12–0.50 Hz` bandpass + unbiased normalized autocorrelation with subharmonic protection) from the 24-bit `0x35` piezo channels, published to the Bedside UI, `/ws/raw` archives, and Home Assistant MQTT (`Breathing Rate` sensor).
- **Motion / restlessness sensor (`src/biometrics/motion.rs`):** Normalized `0–100` piezo motion index published over MQTT so Home Assistant's recorder handles long-term graphs with zero Pod eMMC writes.
- **One-write nightly summary (`src/sessions.rs`):** Accumulates per-side sleep vitals and 15m thermal traces strictly in RAM all night (bridging brief <15m bathroom exits) and flushes one atomic ~1 KB JSON summary to `/persistent/nocturne/sessions/YYYY-MM-DD-{side}.json` on morning exit (`>= 45m` in bed, `>= 15m` empty), browsable via `GET /api/sessions` and the Pod tab's Recent Nights panel.
- **Overnight tuning (ongoing):** Tune BCG HR low-cut (`~2.8–3.0 Hz` vs `5.0 Hz`) and dual-occupancy thresholds against full-night `peer2peer` raw captures paired with Pixel Watch 4 ground truth.

## Phase 4: Self-Hosted Companion ML Brain (In Progress — Core Shipped)

Keep `nocturne` on the Pod 4 tiny, deterministic, and 100% safe offline while offloading heavy history storage and ML inference to a separate NixOS host (`peer2peer` over Tailscale):

- **Raw sensor + feedback tap (`GET /ws/raw` — Shipped):** Zero-overhead-when-idle WebSocket streaming 50 Hz-decimated 24-bit `0x35` piezo channels, 6-zone `0x33` capacitance, ambient temp/humidity, water loop temps, cover taps, and structured `feedback` events whenever a sleeper adjusts temp in bed.
- **TTL-bounded autopilot nudge API (`POST/DELETE /api/side/{side}/autopilot` — Shipped):** Accepts `{ offset_f, ttl_secs, stage, confidence, reason }` while keeping the Pod authoritative (hard-clamping offsets to `±4°F`, TTL `60..3600s`, automatic clean fallback if `peer2peer` drops off the network).
- **Self-refining Bayesian thermal & bedtime learner (`companion/nocturne_brain.py` — Shipped):** Online Bayesian Ridge regression backed by `numpy` + `scipy.linalg` Cholesky with pessimistic uncertainty shrinkage (`0°F` night #1 prior, seasonal forgetting `γ=0.97`, explicit tap/UI + implicit comfort updates) and weekday-vs-weekend `bed_entry_at` EWMA predictor, packaged declaratively as `.#brain`.
- **Wearable-calibrated causal 1D-TCN sleep stager (`companion/train_stager.py` — Ready for Overnight Data):** PyTorch + `numpy` + `scipy` (`.#stager` / `nix develop .#ml`) zero-phase Butterworth + Welch PSD + spectral entropy feeding a compact strictly-causal dilated 1D-TCN (`~40k` params, 30.5-min receptive field, <1 ms CPU inference) ready to train against full-night `peer2peer` archives + Pixel Watch 4 labels.

## Phase 5: Home Assistant Controls & Packaging

- **Richer HA MQTT controls:** Expose per-side Away switch, Schedule/Alarm skip switches, Adaptive mode select, and thermal wake temperature controls in MQTT auto-discovery.
- **Pre-built static releases:** Publish `aarch64-unknown-linux-musl` binaries via GitHub Releases alongside a simple systemd install/upgrade script for users without Nix.
- **Broader Pod hardware coverage:** Verify Pod 3 (`0x32` piezo) and Pod 5 (`capSense2`) support as captures become available.
