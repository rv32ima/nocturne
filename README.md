# Nocturne

Offline-first Rust daemon, pitch-black OLED bedside UI, and self-hosted companion ML stack for jailbroken Eight Sleep Pod 4 hubs.

Replaces the stock `frank` + `capybara` + cloud stack (and heavier Node/Python wrappers) with a single static `aarch64-unknown-linux-musl` binary (~4.7 MB, ~1-3 MB RSS) that speaks directly to the Pod 4 MCUs over UART and I2C, keeps eMMC flash wear near zero, and optionally offloads lossless sensor archival and online ML inference to a companion machine on your own network.

## Core Architecture

- **Pod 4 daemon (`src/`):** Single static Rust binary handling thermal control, real-time 500 Hz BCG + 50 Hz LPS cardiorespiratory DSP, smooth circadian adaptive schedules, thermal wake alarms, Home Assistant MQTT auto-discovery, a zero-eMMC tmpfs raw telemetry ring spool, and the embedded Preact OLED web UI. Runs 100% standalone offline with hard temperature safety bounds.
- **Lossless telemetry & companion ML (`scripts/`, `companion/`):** Streams 100 Hz decimated `0x34` BCG piezo waveforms, 50 Hz `0x35` LPS pressure waveforms, 6-zone capacitance, biometrics, and user tap feedback over resumable `/ws/raw?since_ts=<ms>` (backed by a 64 MiB `/tmp` RAM-ring spool that survives Wi-Fi dropouts and daemon restarts with zero eMMC wear) to a separate host for multi-member gzipped archival, deterministic offline DSP replay, online Bayesian thermal personalization, and auto-enrolled personalized sleep-stage training.

## What It Talks To & Does

### Direct Pod 4 Hardware Control
- **Frozen MCU (`/dev/ttyS1`, 38400 baud):** Dual-zone water loop target control (55-110 F) with periodic refresh, priming, fan RPM, heatsink & condensation dew point telemetry, pump water-tank detection, and 30-minute capacitive water sensor (`[capwater]`) persistence across restarts.
- **Sensor MCU (`/dev/ttyS2`, 921600 / 38400 baud):** Full HDLC byte-stuffed framing with CRC16-CCITT, automatic bootloader detection and jump-to-firmware, 5s `0x01` + 10s `0x2F 0xFF` keepalives for the Pod 4 G0 60s watchdog, cover tap gestures, ambient temperature/humidity, instant `0x40` haptic pulses, and `0x2C` wake alarms.
- **I2C (`/dev/i2c-1`):** Automatic PCAL6416A (`0x20`, Port 1 Pin 1) 10.5s `SensorPower` recovery if the cover MCU locks up, plus IS31FL3196 hub LED control.

### On-Device Biometrics & Presence
- **Dual-zone presence (`src/biometrics/presence.rs`):** 6-zone FDC1004 capacitance + piezo fusion with empty-bed calibration, drift tracking, and dual-occupancy partner crosstalk protection.
- **Cardiorespiratory DSP (`src/biometrics/`):** Extracts heart rate, adjacent-beat HRV (RMSSD), breathing rate (`8-28 br/min`, `0.12-0.50 Hz` bandpass + unbiased autocorrelation), and high-passed (`>1.2 Hz`) piezo motion / 5-minute restlessness with partner-roll crosstalk cancellation from the 24-bit `0x35` piezo channels.
- **Low-wear sleep summaries (`src/sessions.rs`):** Accumulates nightly vitals and 15-minute temperature traces strictly in RAM and flushes a single ~1 KB atomic JSON file to `/persistent/nocturne/sessions/YYYY-MM-DD-{side}.json` once morning exit completes (`>=45m` in bed, `>=15m` empty).

### Local Adaptive Schedules & Thermal Wake
- **Bedtime-relative adaptive schedules (`src/adaptive.rs`):** Per-side `fixed` or `adaptive` mode anchored to live `bed_entry_at` presence. Automatically detects sleep onset and cycles through `awake`, `light`, `deep`, and `rem` using live HR, breathing rate/coherence, and motion with anti-thrash hysteresis — just 3 comfort temps (`bedtime`, `deep`, `REM`) with one-tap presets.
- **Bounded closed-loop comfort & session resilience:** Live cover ambient compensation (`+/-2 F`), rolling restlessness guard (`+/-2 F`), session-scoped manual trim preservation (`+/-6 F` so midnight cover-tap or UI tweaks survive stage transitions), and low-write `AdaptiveCheckpoint` persistence in `state.json` so mid-night restarts never strand an active session.
- **Native thermal wake (`src/scheduler.rs`):** Unified wake alarms fold warm-up ramping (`temp_f`, `ramp_minutes`, `hold_minutes`) directly into `AlarmConfig`, shifting automatically with alarm overrides/skips and shutting off immediately on dismissal (cover tap or UI) or bed exit.

### Bedside UI & Home Assistant
- **Pitch-black `#000000` OLED web UI (`0.0.0.0:3000`, `ui/`):** Four top-level views:
  - **Bedside:** Dual-zone thermal dials, live presence/HR/HRV/breathing badges, active adaptive stage & companion brain attribution banner (exact offset, reason, confidence, TTL, 1-tap clear), and quick controls.
  - **Schedules:** Interactive SVG editor for both Fixed curves and Adaptive operating range bands with baseline presets, thermal wake ramp preview, and multi-step Undo (`Cmd/Ctrl+Z`).
  - **Nights:** Saved nightly summaries with per-sleeper filtering, bedtime-to-wake spans, vitals, and inline overnight temperature sparklines.
  - **Pod:** Live 6-zone capacitance bars, hub vitals, water/priming status, LED & cover-tap config, companion brain status, and MCU diagnostic log feed.
- **Home Assistant MQTT auto-discovery (`src/mqtt.rs`):** Pure-Rust `rumqttc` client publishing dual-zone `climate`, presence, HR, HRV, breathing rate, motion index, adaptive state/mode, thermal wake controls, away/skip switches, water/capwater/heatsink/dew point/ambient sensors, fan RPM, hub RGB light, vibrate/prime/calibrate buttons, birth-message re-announce, and diff-only state updates.

### Companion ML Brain & Replay Pipeline
- **Resumable raw flight recorder (`src/spool.rs`, `scripts/record_raw.py`):** Buffers 64 MiB of rotated NDJSON segments in Pod 4 RAM `tmpfs` (`/tmp/nocturne-raw-spool`, zero eMMC writes) so telemetry survives both Wi-Fi dropouts and daemon restarts; `record_raw.py` flushes self-contained RFC 1952 multi-member gzip frames every 60s / 256 KiB and automatically resumes via `?since_ts=<ms>` on reconnect.
- **Online Bayesian thermal & bedtime learner (`companion/nocturne_brain.py`):** Uses `numpy` + `scipy.linalg` Cholesky Bayesian Ridge regression with pessimistic uncertainty shrinkage (`0 F` rest-day prior, gentle post-workout cooling prior, nightly seasonal decay) learning from explicit cover-tap/UI adjustments and implicit comfort signals, pushing TTL-bounded nudges (`+/-4 F` hard-clamped by the Pod) via `POST /api/side/{side}/adaptive/nudge`.
- **Auto-enrolled causal 1D-TCN sleep stager (`companion/train_stager.py`):** Fuses dual-stream 100 Hz BCG cardiac (`0x34`), 50 Hz breathing/motion (`0x35`), 6-zone capacitance, and Pod biometric summaries into 25-feature 30-second epochs to train a per-sleeper strictly-causal dilated 1D-TCN (`~26.3k` params, 30.5-min receptive field) in a short-lived PyTorch subprocess, gates promotion on strict held-out Leave-One-Night-Out CV beating the Pod heuristic, and exports promoted weights to a tiny `.npz` for `<1 ms` pure-NumPy live inference inside the lean resident daemon.
- **Per-side Google Health API v4 sync (`companion/fetch_google_health.py`):** Independent per-side (`left` and `right`) OAuth 2.0 + PKCE syncing from `health.googleapis.com/v4` for cumulative sleep-stage labels, intraday heart rate, and 24h workout strain / Active Zone Minutes, surfaced directly inside Nocturne's `Nights` tab (`Companion Brain` card).

### DIY Personalized Sleep-Stage Enrollment (No Forever-Wearable Required)

You do **not** have to wear a smartwatch to bed forever to get accurate, personalized sleep-stage classification from your mattress:

1. **Borrow or grab a cheap sleep-comfortable wearable for a week:** Any tracker that syncs `awake / light / deep / rem` sleep stages to Google Health works — a Pixel Watch you already own, or a ~$60–$80 **Fitbit Inspire 3** (uses the exact same Fitbit sleep-staging engine as pricier watches, ~18g low-profile band that stays comfortable for side-sleepers, 10-day battery).
2. **Link your side in one click:** Open Nocturne's `Nights` tab, select your side (`Left` or `Right`) in the `Companion Brain` card, and click `Connect Google Health`. Each sleeper on the bed has their own independent OAuth link, label archive, and TCN model.
3. **Sleep normally for 7 nights:** Your companion host records lossless Pod 4 BCG/pressure/capacitance archives and automatically pairs them with your wearable's reconciled sleep stages (`Enrolling N/7 nights` in the UI).
4. **Automatic training & gated promotion:** Once 7 clean nights with cardiac BCG data accumulate, `nocturne-brain` automatically runs Leave-One-Night-Out cross-validation in a short-lived PyTorch subprocess and promotes the exported pure-NumPy model only if held-out macro-F1 beats the Pod's on-device heuristic (with visible LOO-CV metrics, Pause/Resume, and one-click Rollback right in the UI).
5. **Take the wearable off (or keep it on for bonus data):** Once promoted, the 1D-TCN classifies your sleep stages live strictly from the mattress cover's own sensors with zero wearable required. If you choose to keep wearing it — or put it back on occasionally — Nocturne keeps accumulating nights, re-evaluates weekly to improve accuracy even further, and feeds daytime workouts/AZM into post-workout thermal adaptation.

## Building

Requires Nix with flakes enabled (uses [Crane](https://github.com/ipetkov/crane) for cached incremental Rust builds):

```bash
# Host build + Rust unit tests (supports --mock for UI development off-device)
nix build .#default

# Static aarch64-unknown-linux-musl cross-compile for Pod 4 (via rust-overlay + rust-lld)
nix build .#pod4

# Companion ML packages & Python/PyTorch dev shell
nix build .#brain .#stager
nix develop .#ml
```

## Deploying to a Pod 4

1. Copy `result/bin/nocturne` (from `nix build .#pod4`) to `/usr/local/bin/nocturne`.
2. Copy `deploy/nocturne.toml` to `/persistent/nocturne/nocturne.toml` and edit side names, timezone, schedules, and optional `[mqtt]` settings (store the MQTT password in `/persistent/nocturne/mqtt.pass` with `chmod 600`).
3. Install `deploy/nocturne.service` to `/etc/systemd/system/nocturne.service`, disable the stock `frank` / `capybara` services, and enable `nocturne.service`:

```bash
systemctl disable --now frank.service capybara.service
systemctl daemon-reload
systemctl enable --now nocturne.service
```

To minimize eMMC wear on the Pod 4 hub, configure `systemd-journald` with `Storage=volatile` in `/etc/systemd/journald.conf.d/volatile.conf`.

## Status & Roadmap

Phases 1-4 are live on real Pod 4 hardware, backed by Rust unit tests, Hegel property/state-machine tests (`tests/hegel_properties.rs`), 6 full-night replay regression suites (`scripts/replay-suite.sh`), and a hand-rolled STM32F091 emulator (`src/emu/`) preparing for clean-room Embassy Rust Frozen firmware. See [ROADMAP.md](ROADMAP.md) for detailed phase notes and upcoming work.

## License

GPL-3.0-only
