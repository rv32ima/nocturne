# Nocturne Roadmap

Nocturne already replaces the stock Pod 4 cloud/C++/.NET/Node stack with a single ~4.3 MB static Rust daemon, direct UART/I2C control, automatic cover power-cycle recovery, OLED bedside UI, and Home Assistant MQTT auto-discovery.

The next big step is closing the gap with Eight Sleep's Autopilot — without cloud ML black boxes, subscriptions, or eMMC-thrashing databases. Everything below is built on deterministic, inspectable rules driven by the live sensors Nocturne already reads in memory (6-zone capacitance presence, 24-bit piezo BCG/motion, and cover ambient temperature/humidity), with hard temperature guardrails and clear explanations for every automatic adjustment.

## Phase 1: Native Thermal Wake Alarm

Right now, a "heat alarm" (ramping the mattress warm to wake up gently) has to be faked as a separate manual temperature point in the thermal schedule. Moving or skipping an alarm leaves the heat blast firing at the old time.

- **Unified alarm config:** Extend `AlarmConfig` with `thermal_wake: bool`, `temp_f: f32`, `ramp_minutes: u16` (default `30`), and `hold_minutes: u16` (default `15`).
- **Smooth lead-in ramp:** Starting `ramp_minutes` before `alarm.time`, smoothly interpolate the side's target temperature from the active schedule target up to `alarm.temp_f`, peaking right at `alarm.time`.
- **Automatic override tracking:** Shifting an alarm (`alarm_time_override`) or skipping it (`skip_alarm_until`) automatically shifts or cancels the thermal ramp too.
- **Instant shutoff on wake:** Dismissing the alarm (cover tap or UI `Stop`) or exiting the bed (`present == false`) immediately ends the heat hold instead of baking an empty mattress.
- **UI & MQTT:** Render the warm-up ramp directly into the amber Alarm marker on the Schedules curve editor, and expose alarm skip / thermal wake controls over Home Assistant MQTT discovery.

## Phase 2: Bedtime-Relative Adaptive Schedules (Local Autopilot)

Wall-clock schedules break down the moment your bedtime varies from night to night. Going to bed at 1:00 AM shouldn't drop you straight into a 4:00 AM curve step or run cooling for three hours after you've already gotten up.

### Bedtime-relative sleep phases

Each side can choose between `fixed` (wall-clock curve) and `adaptive` (anchored to actual `bed_entry_at` detected by capacitance presence):

1. **Bedtime prep (pre-cool / pre-warm):** Starts at a configurable prep window (or manual/HA trigger) and holds `entry_temp_f` until you get into bed, with a max idle timeout (e.g., 2 hours) so an un-triggered Away night doesn't run all night.
2. **Sleep onset (`0..onset_minutes`, ~30-45 min after entry):** Holds `entry_temp_f` while settling in, optionally advancing once piezo motion stays quiet and heart rate drops toward resting baseline.
3. **Early-night / deep-sleep dip (`+45m..+3.5h`):** Shifts cooler (`deep_temp_f`, e.g., -2 to -4 F from entry) during the primary slow-wave sleep window.
4. **Late-night / REM lift (`+4h` to wake ramp):** Gently warms (`late_temp_f`, e.g., +2 to +4 F) as core body temperature bottoms out in the second half of the night.
5. **Wake handoff:** Transitions cleanly into Phase 1's thermal wake ramp (or a gentle morning warm-up if no alarm is set).
6. **Morning auto-off:** If `present` stays `false` for >= 15-20 minutes after minimum sleep duration (or after alarm dismissal), automatically turns off that side instead of running until the wall-clock `power_off` cutoff.

### Closed-loop environmental & restlessness nudges

Small, bounded adjustments layered on top of the active phase target:

- **Ambient compensation:** Uses the cover's live `[ambient]` temperature and humidity sensor to apply a bounded offset (clamped to +/- 2 F around a neutral room baseline like 70 F) on unusually warm/humid or cold nights.
- **Restlessness guard:** Computes a rolling 5-minute piezo motion energy index from the 24-bit `0x35` stream (`right1` / `left1`) alongside heart-rate elevation. Sustained tossing or waking triggers a gentle nudge back toward neutral (clamped to +/- 2 F total, rate-limited to 0.5 F per 15 minutes).
- **Zero mystery state:** Every active adjustment is exposed in `/api/state` and the Bedside UI (e.g. `Deep phase -3 F, room warm -1 F`) so you always know why the pod picked a target temperature.
- **Live shifting curve in UI:** In Adaptive mode, the curve editor previews phases against your typical bedtime and shifts live to match actual `bed_entry_at` once you are in bed.

## Phase 3: Biometrics Polish & Low-Wear Sleep Summaries

- **Breathing rate:** Extract respiratory rate (0.15-0.45 Hz band) from the same 24-bit `0x35` piezo channels already decoded for BCG heart rate, and publish to UI + Home Assistant MQTT.
- **Motion / restlessness sensor:** Publish a normalized 0-100 motion index over MQTT so Home Assistant's recorder handles long-term graphs without writing continuously to the Pod's eMMC.
- **Overnight validation:** Tune BCG HR/HRV coherence and dual-occupancy capacitance cross-talk subtraction across real full-night and two-person sessions.
- **One-write nightly summary:** Keep session metrics in RAM all night and flush a single ~1 KB JSON summary to `/persistent/nocturne/sessions/` on morning exit (bedtime, wake time, duration, avg/min HR, avg HRV, breathing rate, adaptive target trace) — negligible eMMC wear.

## Phase 4: Self-Hosted Companion ML Brain (External CPU Inference)

Keep `nocturne` on the Pod 4 tiny, deterministic, and 100% safe offline while offloading heavy history storage and neural-net inference to a separate home-lab / personal infra box (e.g., a NixOS host on the LAN):

- **Raw sensor tap (`GET /ws/raw`):** Zero-overhead-when-idle WebSocket streaming 50 Hz-decimated 24-bit `0x35` piezo channels (`right1`/`left1`), 6-zone `0x33` capacitance, ambient temp/humidity, water loop temps, and cover tap events (~3 KB/s) for off-device archiving (Parquet / compressed NDJSON) with zero Pod eMMC wear.
- **TTL-bounded autopilot nudge API:** Expose `POST /api/side/{side}/autopilot` (and matching MQTT topic) accepting `{ offset_f, ttl_secs, stage, reason }`. The Pod remains authoritative: hard-clamping offsets (e.g., +/- 4 F), enforcing dew-point/min/max safety, and automatically decaying back to the local deterministic schedule if the external ML box reboots or drops off the network.
- **Wearable-calibrated training data:** Pair archived raw Pod 4 nights against consumer wearable exports (e.g., Pixel Watch / Fitbit / Health Connect PPG heart rate, respiration, HRV, and 4-stage Awake/Light/Deep/REM sleep labels) to solve cold-start labeling without clinical PSG hardware.
- **Tiny CPU-only models:**
  - **BCG waveform -> vitals & sleep staging:** Lightweight 1D-CNN / TCN / GRU over 10-30s epochs running in < 1 ms on CPU (ONNX Runtime / PyTorch / Burn) for posture-robust HR, breathing rate, and Wake/Light/Deep/REM classification.
  - **Personalized thermal preference model:** Contextual bandit / small MLP trained per-side directly on cover tap feedback (`-1 F` / `+1 F` taps at night) and restlessness bursts to learn each sleeper's individual thermal curve.

## Phase 5: Home Assistant Controls & Packaging

- **Richer HA MQTT controls:** Expose per-side Away switch, Schedule/Alarm skip switches, Adaptive mode select, and thermal wake temperature controls in MQTT auto-discovery.
- **Pre-built static releases:** Publish `aarch64-unknown-linux-musl` binaries via GitHub Releases alongside a simple systemd install/upgrade script for users without Nix.
- **Broader Pod hardware coverage:** Verify Pod 3 (`0x32` piezo) and Pod 5 (`capSense2`) support as captures become available.
