# Nocturne Roadmap

Nocturne already replaces the stock Pod 4 cloud/C++/.NET/Node stack with a single ~4.3 MB static Rust daemon, direct UART/I2C control, automatic cover power-cycle recovery, OLED bedside UI, and Home Assistant MQTT auto-discovery.

The next big step is closing the gap with cloud-driven adaptive sleep control — without cloud ML black boxes, subscriptions, or eMMC-thrashing databases. Everything below is built on deterministic, inspectable rules driven by the live sensors Nocturne already reads in memory (6-zone capacitance presence, 24-bit piezo BCG/motion, and cover ambient temperature/humidity), with hard temperature guardrails and clear explanations for every automatic adjustment.

## Phase 1: Native Thermal Wake Alarm (Shipped)

Unified wake alarms now fold thermal warm-up directly into `AlarmConfig` (`thermal_wake`, `temp_f`, `ramp_minutes`, `hold_minutes`), with smooth 1 °F lead-in ramping peaking at `alarm.time`, automatic shift/cancel with alarm overrides & skips, instant heat shutoff on alarm dismissal (cover tap or UI) or bed exit (`present == false`), amber ramp visualization in the Schedules curve editor & Bedside mini-curve, and Home Assistant MQTT controls (`Away`, `Skip Alarm`, `Thermal Wake`, `Thermal Wake Temp`, `Thermal Wake Active`).

## Phase 2: Bedtime-Relative Adaptive Schedules (Shipped)

Each side can now switch between `fixed` (wall-clock curve) and `adaptive` (anchored to actual `bed_entry_at` / `sleep_onset_at` detected by capacitance + piezo presence), with zero cloud black boxes:

1. **Bedtime prep, lounging guard & on-call resume:** Starts at `prep_time` (with dual-zone heatsink stagger + warm-room lead) holding `entry_temp_f`, ignores early-evening lounging outside `[prep_time - 60m, 06:00)` via a 3m presence dwell, and skips the 2h post-session lockout on `<06:00` empty auto-off so 2–4 AM on-call pages shut the bed off while away and auto-resume cleanly on return.
2. **Two-timescale circadian + biometric control:** Detects sleep onset (staying at bedtime temp while reading/scrolling), drives a smooth circadian macro spine (`0–45m` `entry -> deep`, `45–240m` cool deep trough, `240–420m` `deep -> REM` glide), layers bounded real-time stage nudges (`-1.0°F` deep, `+1.5°F` REM, `0°F` light & brief mid-night awake blips) inside the user's configured temp envelope, and wraps automatic changes in a `5.0°F/hr` thermal slew-rate limiter (while keeping manual cover taps instantaneous) so Pod 4 Peltiers never build hour-long cooling debt.
3. **Bounded closed-loop nudges & safety guards:** Live cover `[ambient]` room temp/humidity compensation (`±2°F` around `70°F`), rolling 5-minute piezo `restlessness_guard` (`±2°F`, rate-limited `0.5°F / 15m`), pre-alarm ramp bathroom-break protection (never dismissing alarms early), and a 3h empty-bed/idle deferral guard on scheduled daily priming.
4. **Zero mystery state & accurate curve UI:** Every active adjustment is exposed via `adaptive_reason` in `/api/state`, Bedside cards, Home Assistant MQTT, and an interactive draggable circadian Adaptive SVG curve in Schedules + Bedside with a fixed physical temperature gradient.

## Phase 3: Biometrics Polish, Replay Harness & Low-Wear Sleep Summaries (Shipped)

- **500 Hz BCG HR/HRV (`src/biometrics/heart_rate.rs`):** Unlocks the G0 Sensor MCU's `0x34` 500 Hz dual-channel 24-bit ADS131M02 piezo stream (gain 400) for overnight heart rate & HRV, validated against 8,221 matched Pixel Watch 4 readings on a real two-person night (`MAE = 2.15 bpm`, `medAE = 1.35 bpm`, `80.7% <= 3 bpm`, `r = +0.886`).
- **Breathing rate & motion (`src/biometrics/{breathing,motion,presence}.rs`):** Extracts respiratory rate & coherence (`97.7–98.9%` coverage, `+0.26` deep-vs-awake coherence separation) and high-passed partner-cancelled motion (`1.77–3.47x` awake/deep separation) from `0x35` 50 Hz LPS pressure, plus crosstalk-capped 6-zone capacitance presence (`0.00%` empty-bed false presence).
- **Offline 6-suite regression harness (`nocturne-replay` + `scripts/replay-suite.sh`):** Replays archived full-night `.jsonl.gz` telemetry through production Rust biometrics and `AdaptiveSideState` with hard PASS/FAIL guardrails against wearable ground truth.
- **One-write nightly summaries & clickable Nights detail charts (`src/sessions.rs`, `NightsView.tsx`):** Accumulates per-side vitals and 15m bucket-averaged traces (`target_f`, `water_f`, `phase`, `hr_bpm`, `br_rpm`, `motion`) strictly in RAM and flushes one atomic JSON file on exit, rendered as expandable Night Detail cards with summary tiles, 15m sleep-stage hypnogram bars, and synced thermal & dual-axis vitals SVG charts.

## Phase 4: Self-Hosted Companion ML Brain (In Progress — Core Shipped)

Keep `nocturne` on the Pod 4 tiny, deterministic, and 100% safe offline while offloading heavy history storage and ML inference to a separate NixOS host (`peer2peer` over Tailscale):

- **Raw sensor + feedback tap, tmpfs ring spool & crash-safe archival (`GET /ws/raw`, `src/spool.rs`, `scripts/record_raw.py` — Shipped):** Zero-eMMC-wear 64 MiB tmpfs ring spool (`/tmp/nocturne-raw-spool`) surviving both Wi-Fi dropouts and `systemctl restart nocturne`, resumable `?since_ts=<ms>` replay with zero-gap/zero-dup handoff and broadcast lag catch-up, and `nocturne-recorder` flushing self-contained RFC 1952 multi-member gzip frames every 60s / 256 KiB raw with automatic `?since_ts` reconnect recovery.
- **TTL-bounded adaptive nudge API (`POST/DELETE /api/side/{side}/adaptive/nudge` — Shipped):** Accepts `{ offset_f, ttl_secs, stage, confidence, reason }` while keeping the Pod authoritative (hard-clamping offsets to `±4°F`, TTL `60..3600s`, automatic clean fallback if `peer2peer` drops off the network).
- **Self-refining Bayesian thermal, workout & bedtime learner (`companion/nocturne_brain.py` — Shipped):** Online Bayesian Ridge regression backed by `numpy` + `scipy.linalg` Cholesky with pessimistic uncertainty shrinkage (`0°F` rest-day prior, gentle post-workout cooling prior, seasonal forgetting `γ=0.97`, explicit tap/UI + implicit comfort updates), weekday-vs-weekend `bed_entry_at` EWMA predictor, and automated headless Google Health v4 background syncing (30m workout/activity strain polling + 6h cumulative sleep/HR label archival), packaged declaratively as `.#brain`.
- **Guided auto-enrolled personalized sleep-stage classifier (`companion/train_stager.py` + `nocturne_brain.py` — v1 Pipeline Shipped, Enrolling 7 Nights):** Zero-intervention, self-service workflow inside the companion brain UI (`https://nocturne-brain.tail09d5b.ts.net`):
  - **Dual-stream `0x34` + `0x35` epoch features (Shipped):** Shared `EpochAccumulator` fuses `0x34` (100 Hz BCG cardiac/HRV energy + J-wave envelope CV), `0x35` (50 Hz LPS breathing spectral entropy/prominence + partner motion ratio), 6-zone capacitance, and Pod biometric summaries (`hr`, `hrv`, `br_r`, `rest`) into 25-feature 30-second epochs with mtime/size-keyed disk caching.
  - **Automatic enrollment & self-service progress UI (Shipped):** Inventories clean paired `0x34` nights vs `legacy_0x35`/`unlabeled` sessions across UTC archive boundaries and displays live `N / 7` enrollment progress, per-night status, LOO-CV vs Pod heuristic metrics, manual `Rescan`/`Train Now`, one-click `Pause/Resume`, and `Rollback` directly in the web dashboard.
  - **Subprocess PyTorch training, gated LOO-CV promotion & pure-NumPy live inference (Shipped):** Launches real PyTorch `SleepStageTCN` (`~26.3k` params, 30.5-min strictly-causal receptive field, per-night sequences) in a short-lived subprocess once `>= 7` clean nights accumulate, gates promotion on strict held-out LOO-CV beating the Pod heuristic / active model, exports promoted weights to a tiny `.npz` verified to `<1e-3` parity against PyTorch, and runs `<1 ms` pure-NumPy live inference in the lean resident daemon (publishing `(stage, confidence)` via `/api/side/{side}/adaptive/nudge`).
  - **Multi-night architecture & loss tuning (Next — once 7+ `0x34` nights accumulate):** Inspect real held-out LOO-CV confusion matrices (Deep/Light/REM & partner crosstalk) and refine architecture/features against real multi-night ground truth.

## Phase 5: Home Assistant Controls & Packaging

- **Richer HA MQTT controls:** Expose per-side Away switch, Schedule/Alarm skip switches, Adaptive mode select, and thermal wake temperature controls in MQTT auto-discovery.
- **Pre-built static releases:** Publish `aarch64-unknown-linux-musl` binaries via GitHub Releases alongside a simple systemd install/upgrade script for users without Nix.
- **Broader Pod hardware coverage:** Verify Pod 3 (`0x32` piezo) and Pod 5 (`capSense2`) support as captures become available.

## Phase 6: Custom Open-Source Frozen Firmware & SIL/HIL Validation Suite (In Progress)

Replace the final proprietary blob in the thermal path (`firmware-frozen.bbin`, unsigned STM32F091 `.bbin` protected only by a plain zlib CRC32) with clean-room `no_std` Rust firmware built on **[Embassy](https://embassy.dev/)** (`embassy-stm32` + `embassy-executor` + `embassy-time` using the unused 32-bit `TIM2` time driver on `thumbv6m-none-eabi`), fully derisked on Nocturne's hand-rolled Cortex-M0 emulator before touching real silicon (`docs/frozen-hardware-map.md`):

1. **Hand-rolled STM32F091 emulator & hardware map (Shipped):** Pure-Rust ARMv6-M CPU core (`src/emu/cpu.rs`), decoupled `I2cDevice` & bit-banged `PB15` 1-Wire / `PB10–11` SW-I2C peripherals, `EXTI` fan tachs, circular `ADC1` DMA, closed-loop `TIM3/TIM1` PWM <-> `ThermalPlant` physics, and `--pty` virtual serial bridge (`nocturne-frozen-emu`), booting stock Pod 4 Frozen firmware through TEC unlock and live closed-loop cooling at ~19 MIPS.
2. **Rigorous SIL/HIL fault-injection & invariant verification harness (Next):**
   - **Per-cycle hardware invariant guards** in `Stm32F0Bus`: H-bridge `INA`/`INB` direction-reversal dead-time (`>= 100 ms`), Flash write-protection over bootloader (`0x0800_0000..0x0800_9FFF`) & `cal_info`/`HWINFO` (`0x0803_F000..0x0803_FFFF`), `IWDG` (`0x4000_3000`) watchdog hang-reset fail-safe verification, `TIM2` (`0x4000_0000`) + `WFE`/`SEV` support for Embassy's async executor, and zero-TEC-on-fault enforcement.
   - **Stock-firmware hardware oracle suite**: Inject 1-Wire CRC corruption/dropout, pump stall (`> 1.5 A`), dry pump (`< 0.1 A`), dead fan tach (`0 rpm`), heatsink runaway, leak trip (`PC14`), `AD5121` NACK, and UART HDLC fuzzing against stock `firmware-frozen.bbin` first to prove our virtual PCB triggers the exact same hardware lockouts as real silicon.
   - **ARMv6-M CPU compliance verification**: Validate `src/emu/cpu.rs` against Thumb-1 instruction test vectors (`SingleStepTests`) / differential checks so an emulator bug can never mask a firmware bug.
3. **Clean-room Embassy `no_std` Rust Frozen firmware (`thumbv6m-none-eabi`):**
   - Zero-heap static async tasks (`uart`, `onewire`, `control_loop`, `safety_monitor`, `watchdog`) via `embassy-stm32` + `embassy-sync`, giving compile-time peripheral ownership, clean `Timer::after_millis(100).await` H-bridge reversal dead-time, and a ~30–45 KB Flash / ~6 KB SRAM footprint well inside STM32F091's 212 KB app Flash / 32 KB SRAM budget.
   - Preserve stock bootloader (`0x0800_0000..0x0800_9FFF`) and factory calibration pages (`0x0803_F000..0x0803_FFFF`) for unbrickable UART flashing & instant rollback to stock.
   - Pass 100% of the SIL fault-injection & live `nocturne` `--pty` integration suite before any hardware flash.
   - Graduate to real Pod 4 hardware via a **passive bringup build** (TEC PWM compile-time disabled, verifying every DS18B20, ADC channel, fan tach, and pump rail matches stock 1-for-1) before enabling H-bridge control.
   - Unlock hardware capabilities stock Frozen leaves on the table: immediate fan pre-ramp (eliminating early heatsink spikes), higher pump flow (`8–12 V` during high thermal load to lower cold-plate ΔT), and ΔT-aware optimal-COP TEC current control.
