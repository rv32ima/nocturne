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
- **One-write nightly summary (`src/sessions.rs`):** Accumulates per-side sleep vitals and 15m thermal traces strictly in RAM all night (bridging brief <15m bathroom exits) and flushes one atomic ~1 KB JSON summary to `/persistent/nocturne/sessions/YYYY-MM-DD-{side}.json` on morning exit (`>= 45m` in bed, `>= 15m` empty), browsable via `GET /api/sessions` and the dedicated `Nights` tab.
- **Overnight tuning (ongoing):** Tune BCG HR low-cut (`~2.8–3.0 Hz` vs `5.0 Hz`) and dual-occupancy thresholds against full-night `peer2peer` raw captures paired with Pixel Watch 4 ground truth.

## Phase 4: Self-Hosted Companion ML Brain (In Progress — Core Shipped)

Keep `nocturne` on the Pod 4 tiny, deterministic, and 100% safe offline while offloading heavy history storage and ML inference to a separate NixOS host (`peer2peer` over Tailscale):

- **Raw sensor + feedback tap (`GET /ws/raw` — Shipped):** Zero-overhead-when-idle WebSocket streaming 50 Hz-decimated 24-bit `0x35` piezo channels, 6-zone `0x33` capacitance, ambient temp/humidity, water loop temps, cover taps, and structured `feedback` events whenever a sleeper adjusts temp in bed.
- **TTL-bounded autopilot nudge API (`POST/DELETE /api/side/{side}/autopilot` — Shipped):** Accepts `{ offset_f, ttl_secs, stage, confidence, reason }` while keeping the Pod authoritative (hard-clamping offsets to `±4°F`, TTL `60..3600s`, automatic clean fallback if `peer2peer` drops off the network).
- **Self-refining Bayesian thermal, workout & bedtime learner (`companion/nocturne_brain.py` — Shipped):** Online Bayesian Ridge regression backed by `numpy` + `scipy.linalg` Cholesky with pessimistic uncertainty shrinkage (`0°F` rest-day prior, gentle post-workout cooling prior, seasonal forgetting `γ=0.97`, explicit tap/UI + implicit comfort updates), weekday-vs-weekend `bed_entry_at` EWMA predictor, and automated headless Google Health v4 background syncing (30m workout/activity strain polling for `day_strain` & `late_workout` thermal adaptation + 6h reconciled sleep/HR label archival), packaged declaratively as `.#brain`.
- **Wearable-calibrated causal 1D-TCN sleep stager (`companion/train_stager.py` — Ready for Overnight Data):** PyTorch + `numpy` + `scipy` (`.#stager` / `nix develop .#ml`) zero-phase Butterworth + Welch PSD + spectral entropy feeding a compact strictly-causal dilated 1D-TCN (`~40k` params, 30.5-min receptive field, <1 ms CPU inference) ready to train against full-night `peer2peer` archives + Pixel Watch 4 labels.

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
