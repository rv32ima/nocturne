# Nocturne Architecture

Technical deep dive into Nocturne's on-device Rust daemon, Pod 4 hardware protocols, biometric DSP, adaptive thermal control, zero-wear storage model, companion ML pipeline, and validation stack.

## System Topology

Nocturne splits cleanly across two trust boundaries: an **offline-first, deterministic Rust daemon** on the Pod 4 hub (`nocturne`, ~5.2 MB static `aarch64-unknown-linux-musl` binary) and an **optional off-device companion stack** (`scripts/record_raw.py` + `companion/nocturne_brain.py`) running on a separate machine over Tailscale.

```text
  Pod 4 Cover (STM32G0 Sensor MCU)          Pod 4 Hub (STM32F091 Frozen MCU)
  - 6-zone FDC1004 capacitance              - Dual Peltier H-bridge + PWM fans
  - 500 Hz 0x34 ADS131M02 piezo BCG         - Pump, solenoid priming, capwater
  - 50 Hz 0x35 LPS barometric pressure      - Supply/return DS18B20 + heatsink
  - Ambient SHT4x, taps, haptic motors      - Dew-point condensation sensor
          |                                           |
     /dev/ttyS2 (921600 HDLC)                /dev/ttyS1 (38400 ASCII/line)
     + /dev/i2c-1 (PCAL6416A / IS31FL3196)            |
          +-------------------+-----------------------+
                              |
                    nocturne (Pod 4, Rust)
                    - Real-time presence + BCG HR/HRV + breathing + motion DSP
                    - ThermalCascade + dew-point floor + shared-heatsink yield
                    - Two-timescale circadian AdaptiveSideState + slew limiter
                    - Embedded Preact OLED UI (:3000) + HA MQTT auto-discovery
                    - 64 MiB tmpfs ring spool (/tmp/nocturne-raw-spool, 0 eMMC writes)
                              |
           /ws/raw?since_ts=<ms>  <--->  POST /api/side/{side}/adaptive/nudge
                                         POST /api/brain/status (RAM-only)
                              |
                Companion Host (e.g. NixOS over Tailscale)
                - nocturne-recorder: multi-member RFC 1952 .jsonl.gz archival
                - nocturne-brain: per-side Bayesian Ridge thermal/bedtime learner,
                  Google Health v4 sync, paired-night enrollment, <1 ms pure-NumPy TCN
                - nocturne-train-stager: short-lived PyTorch subprocess for LOO-CV
```

The Pod daemon is always authoritative. If the companion host drops off the network, external nudges expire cleanly via TTL (`60–3600s`), temperature bounds (`55–110 F`) and dew-point condensation floors remain enforced locally, and the Pod falls back seamlessly to its built-in biometric stage heuristic.

---

## 1. Hardware Interfaces (`src/protocol/`, `src/hardware/`)

### Frozen Thermal MCU (`/dev/ttyS1`, 38400 baud)
- **Line-oriented protocol:** Sends target temperatures (`55–110 F`, converted to Celsius) for left/right zones, periodic target refresh, priming commands, and reads back supply/return water temps, shared heatsink temperature, top/bottom fan RPM, solenoid current, water-tank presence, hub condensation/dew point, and capacitive water level (`[capwater]`).
- **Startup reconciliation:** Persisted `left_thermal` / `right_thermal` state is reconciled against the Frozen MCU on daemon boot so a zone can never stay silently heating or cooling out of sync across restarts.

### Cover Sensor MCU (`/dev/ttyS2`, 921600 / 38400 baud)
- **Framing:** Full HDLC byte-stuffed framing (`FRAME_START = 0x7E`, `FRAME_ESCAPE = 0x7D`) with CRC16-CCITT (`src/protocol/frame.rs`).
- **Bootloader & watchdog:** Detects STM32G0 bootloader mode automatically and jumps to firmware; maintains 5s `0x01` + 10s `0x2F 0xFF` keepalives to feed the cover's 60s hardware watchdog.
- **High-rate sensor streams:**
  - `0x34` — true 500 Hz dual-channel 24-bit ADS131M02 piezo BCG (gain 400); processed at full 500 Hz on-device for cardiac J-wave detection and block-averaged 5x to 100 Hz for `/ws/raw` archival.
  - `0x35` — 50 Hz dual-channel barometric pressure (`lps`, repeated 4x inside 200 Hz frames); processed for breathing rate/coherence and high-passed motion.
  - `0x33` — 6-zone FDC1004 capacitance (3 zones left, 3 zones right), plus ambient temp/humidity, cover tap gestures (`double`/`triple`/`quad`), instant `0x40` haptic pulses, and `0x2C` wake alarm patterns.

### Hub I2C (`/dev/i2c-1`)
- **Automatic cover recovery:** Toggles `SensorPower` on the `PCAL6416A` GPIO expander (`0x20`, Port 1 Pin 1) for 10.5s if the cover MCU stops responding.
- **Status LED:** Drives the `IS31FL3196` RGB LED controller directly (supports `off`, `startup`, `manual`, and `status` modes).

---

## 2. On-Device Biometrics & Presence (`src/biometrics/`)

Every biometric tracker runs strictly in memory on the Pod with zero heap thrashing:

- **Dual-zone presence (`presence.rs`):** Fuses 6-zone FDC1004 capacitance deltas against an empty-bed baseline with piezo activity and centerline crosstalk caps. Rejects blanket/thermal drift and partner-roll coupling (`0.00%` false presence across multi-hour empty-bed and solo-side crosstalk guardrails).
- **Heart rate & HRV (`heart_rate.rs`):** Bandpass-filtered (`3–14 Hz`) J-wave envelope extraction and unbiased autocorrelation peak locking on the 500 Hz `0x34` BCG stream, with 1 Hz ADC-stall artifact rejection and adjacent-beat RMSSD HRV. Validated against 8,221 matched Pixel Watch 4 readings on a real two-person night (`MAE = 2.15 bpm`, `medAE = 1.35 bpm`, `80.7% <= 3 bpm`, `r = +0.886`).
- **Breathing rate & coherence (`breathing.rs`):** `0.12–0.50 Hz` (`8–28 br/min`) zero-mean bandpass + autocorrelation with coherence score `br_r` (`97.7–98.9%` overnight coverage, `+0.26` deep-vs-awake coherence separation).
- **Motion & restlessness (`motion.rs`):** High-passed (`>1.2 Hz`) LPS energy with partner-roll cancellation feeding a rolling 5-minute `restlessness_5m` index (`1.77–3.47x` awake/deep separation).

---

## 3. Thermal Control & Adaptive Scheduling (`src/cascade.rs`, `src/adaptive.rs`, `src/scheduler.rs`)

### Thermal Cascade & Physical Guardrails (`src/cascade.rs`)
Pod 4 cooling is strongly asymmetric: heating runs ~5x faster than dual-occupied cooling (`~0.06–0.15 F/min` when both Peltiers share one heatsink). `ThermalCascade` handles the physics:
- **Body-heat load compensation:** Compensates return-water vs target offset with anti-windup clamping.
- **Dew-point condensation floor:** Dynamically clamps wire targets above `dew_point_f + 3.0 F` (clamped `[55, 75] F`) so the cover never sweats.
- **Shared-heatsink yielding:** When one side is occupied and actively cooling under high heatsink load while the partner side is empty, the empty side yields heatsink headroom without ever heating above its own return water temperature.
- **Empty-bed prime deferral:** Scheduled daily priming defers up to 3 hours while either side is occupied or actively cooling/heating.

### Two-Timescale Smooth Circadian Adaptive Controller (`src/adaptive.rs`)
Naive stage-reactive setpoints (`Deep -> REM` jumps of `+8–10 F`) cause severe thermal sawtoothing because a 15-minute REM heat pulse creates 45–75 minutes of cooling debt. Nocturne separates thermal control into two timescales:
1. **Macro circadian spine:** Anchored to actual `sleep_onset_at`: `0–45m` glides `entry_temp_f -> deep_temp_f`, `45–240m` holds the deep trough, `240–420m` glides smoothly `deep_temp_f -> late_temp_f`.
2. **Bounded live nudges:** Real-time biometric stage trims (`-1.0 F` Deep, `+1.5 F` REM, `0 F` Light and brief mid-night Awake blips), room ambient compensation (`+/-2 F` around `70 F`), restlessness guard (`+/-2 F`, rate-limited `0.5 F / 15m`), and external companion ML nudges (`+/-4 F` hard-clamped), all clamped inside safe bounds and wrapped in a **`5.0 F/hr` automatic slew-rate limiter** (manual cover taps and UI tweaks bypass slew for instant response and persist as a `+/-6 F` session-scoped `manual_trim_f`).
3. **Real-world edge guards:** 3-minute lounging filter outside `[prep_time - 60m, 06:00)`, bathroom-break protection during pre-alarm thermal wake ramps (pauses heat after 15m empty without dismissing the alarm), and on-call `<06:00` empty auto-off resume (skips the 2h post-session lockout so 2–4 AM pages shut the bed off while away and auto-resume 3 minutes after returning).

---

## 4. Zero-Wear Storage & Resumable `/ws/raw` Ring Spool (`src/spool.rs`, `src/sessions.rs`)

Stock Pod 4 firmware had a notorious eMMC-wear bricking incident. Nocturne is engineered for **`0` idle eMMC write sectors**:
- **Raw telemetry spool (`src/spool.rs`):** Writes rotated 512 KiB NDJSON segments (`seg-<ts>-<seq>.jsonl`) into `/tmp/nocturne-raw-spool` on the Pod's 2.0 GB RAM `tmpfs` (64 MiB ring budget ≈ 2–3 hours of full raw telemetry). Direct unbuffered writes into kernel tmpfs survive `SIGTERM`, `SIGKILL`, and `systemctl restart nocturne` with zero eMMC touches.
- **Gapless/dup-free replay (`src/web/mod.rs`):** `GET /ws/raw?since_ts=<ms>` subscribes to the 4096-deep broadcast channel *before* scanning spool segments, streams missed frames with a same-millisecond boundary deduplication set, and automatically runs a catch-up replay pass if a slow Wi-Fi client ever lags the live channel.
- **Crash-safe archival (`scripts/record_raw.py`):** Appends self-contained RFC 1952 multi-member gzip frames every 60s or 256 KiB raw (so files are readable mid-night with `gzip -dc`), fast-scans the tail gzip member on restart to recover `last_ts`, and reconnects with `?since_ts=<ms>`.
- **Nightly summaries (`src/sessions.rs`):** Accumulates per-side vitals and 15-minute traces strictly in RAM and flushes one ~1 KB atomic JSON file per side on morning exit.
- **Host hardening:** Recommends `Storage=volatile` for `systemd-journald` and `TS_LOGS_DIR=/run/tailscale` + `--no-logs-no-support` for `tailscaled` (verified at `0` `mmcblk0` write sectors per 10s idle sample).

---

## 5. Companion ML Brain (`companion/`)

Runs off-device (packaged declaratively via Nix) with **per-side isolation** (`left` and `right` each maintain independent models, OAuth tokens, label histories, and enrollment states):

- **Online Bayesian thermal & bedtime learner (`nocturne_brain.py`):** 11-feature Bayesian Ridge regression (`scipy.linalg.cho_factor`/`cho_solve`) with pessimistic uncertainty shrinkage (`mean / (1 + 1.5 * std)`), conservative rest-day zero prior + gentle post-workout cooling prior, `gamma = 0.97` nightly seasonal forgetting, and separate weekday vs weekend EWMA bedtime predictors.
- **Dual-stream 1D-TCN sleep-stage pipeline (`train_stager.py`):**
  - `EpochAccumulator` is shared identically between offline archive extraction and live `/ws/raw` streaming to eliminate training/serving feature skew. Extracts 25 features per 30-second occupied epoch across `0x34` BCG cardiac energy/J-wave Hilbert envelope CV, `0x35` breathing Welch PSD/spectral entropy/partner motion ratio, 6-zone capacitance, and Pod biometric summaries, with atomic `(size, mtime_ns)`-keyed disk caching.
  - `SleepStageTCN` (~26.3k params): `Conv1d(25 -> 32, k=1)` + 4 strictly-causal dilated residual blocks (`k=3`, `dilations = 1, 2, 4, 8`, `GroupNorm(4, 32)`, `GELU`, `Dropout(0.15)`) + `Conv1d(32 -> 4, k=1)`, yielding a 30.5-minute strictly-causal receptive field with zero future leakage. Each night is trained as its own separate sequence so causal padding never crosses night boundaries.
  - **Subprocess isolation & pure-NumPy inference:** Resident `nocturne-brain` imports only `numpy` and `scipy` (~35 MB RAM). Training jobs run `train_stager.py` in a short-lived PyTorch subprocess (serialized via a shared job lock), evaluate strict Leave-One-Night-Out CV against the Pod heuristic on the exact same held-out epochs, gate promotion (`>= 7` clean nights + beating baseline macro-F1 + safety floors), export promoted weights to a tiny `.npz` verified to `<1e-3` max logit diff against PyTorch, and free 100% of PyTorch RAM on exit.
  - **Unified UI integration:** `nocturne-brain` pushes a read-only RAM status snapshot to `POST /api/brain/status` on the Pod (auto-expiring after 10m) and exposes CORS-enabled `/api/status` and `/api/side/{left,right}/...` endpoints over Tailscale HTTPS so Nocturne's `Nights` tab renders live enrollment progress, metrics, Google Health sync, and one-click `Rescan` / `Train` / `Pause` / `Rollback` controls in one place.

---

## 6. Validation Stack & STM32F091 Emulator

- **Unit tests (Rust + Python):** 49 Rust unit tests covering protocol framing/parsing, biometrics DSP, thermal cascade, adaptive state transitions, scheduler midnight wraps, and tmpfs spool crash/restart recovery; 9 Python unit tests verifying Bayesian updates, cumulative label merging, dual-stream epoch extraction, PyTorch-vs-NumPy `.npz` parity (`<1e-4`), LOO-CV gating, and per-side OAuth routing.
- **Property-based & stateful machine tests (`tests/hegel_properties.rs`):** Powered by `hegeltest` (statically linked pure-Rust `libhegel`, 100% offline inside Nix sandbox). Fuzzes HDLC framing, protocol decoders, midnight-wrapping alarm waves, dew-point cascade safety, tmpfs spool restart suffix invariants, and drives `AdaptiveSideState` through randomized rule-based state-machine sequences (bed entry/exit, biometrics, manual taps, checkpoint restarts, wake dismissals) checking safety & slew-rate invariants on every step.
- **Full-night replay regression harness (`nocturne-replay` + `scripts/replay-suite.sh`):** 6 deterministic replay suites running archived full-night `.jsonl.gz` captures through production Rust biometrics and `AdaptiveSideState` against Pixel Watch ground truth with hard PASS/FAIL guardrails (empty false-presence `<= 0.5%`, occupied presence, breathing coverage/coherence separation, motion separation, HR MAE `<= 3.0 bpm`).
- **STM32F091 Cortex-M0 emulator (`src/emu/`, `docs/frozen-hardware-map.md`):** Hand-rolled ARMv6-M CPU core, bit-banged 1-Wire (`DS18B20`) & SW-I2C (`FDC1004`/`AD5121`/`SHT4x`), `EXTI` fan tachs, circular `ADC1` DMA, closed-loop `ThermalPlant` physics, and `--pty` virtual serial bridge (`nocturne-frozen-emu`) booting stock `firmware-frozen.bbin` at ~19 MIPS to derisk Phase 6 clean-room Embassy Rust Frozen firmware.
