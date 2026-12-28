# Nocturne

A local, offline-first Rust daemon, OLED bedside UI, and optional self-hosted ML brain for jailbroken Eight Sleep Pod 4 hubs.

Eight Sleep built genuinely impressive mattress hardware — and then locked basic scheduling and your own bedside sensors behind a monthly cloud subscription and a heavy cloud stack that loves thrashing eMMC flash. Nocturne replaces `frank`, `capybara`, and the cloud tether with a single ~5 MB static Rust binary that talks directly to the Pod 4's MCUs over UART and I2C, keeps flash wear near zero, and stays 100% functional if your internet vanishes.

## What it does

- **Direct Pod 4 control, no cloud:** Talks straight to the Frozen thermal MCU (`/dev/ttyS1`) and cover Sensor MCU (`/dev/ttyS2`) with automatic I2C cover power-cycle recovery if the sensor board ever hangs, hub LED control, cover-tap gestures, and haptic wake alarms.
- **On-device biometrics & presence:** Reads 6-zone capacitance plus the cover's 500 Hz dual-channel 24-bit piezo BCG and 50 Hz pressure streams to detect who's in bed (without partner crosstalk), track heart rate, HRV, breathing rate, and restlessness, and save one tiny JSON sleep summary per night when you get up.
- **Adaptive schedules & thermal wake:** Pick fixed curves or bedtime-relative adaptive schedules anchored to when you actually get into bed. Adaptive mode runs a smooth circadian temperature curve with bounded live stage nudges, room-temp compensation, a slew-rate limiter so the Peltiers don't dig themselves into cooling debt, and warm-up ramps tied directly to your wake alarms.
- **Pitch-black OLED bedside UI + Home Assistant:** Embedded Preact web UI (`:3000`) with dual-zone dials, interactive SVG schedule curves, expandable nightly sleep/vitals charts, and Pod hardware diagnostics — plus native Home Assistant MQTT auto-discovery.
- **Lossless companion archival & ML (`scripts/`, `companion/`):** Streams raw sensor telemetry over a resumable `/ws/raw` WebSocket backed by a 64 MiB RAM `tmpfs` ring spool (survives Wi-Fi blips and daemon restarts with zero eMMC writes) to a separate box on your network for gzipped archival, offline replay regression testing, Bayesian thermal/workout learning, and personalized sleep-stage classification.

## DIY sleep-stage training (no forever-wearable required)

If you want personalized `awake / light / deep / rem` staging tuned to your own body without wearing a smartwatch to bed for the rest of your life:

1. **Use any wearable you have — or grab a cheap sleep band for a week.** Anything that syncs sleep stages to Google Health works. A Pixel Watch you already own is great, or a ~$60–$80 Fitbit Inspire 3 (same Fitbit sleep-staging engine as pricier watches, featherlight for side-sleeping, 10-day battery).
2. **Link your side in Nocturne.** Open the **Nights** tab, pick your side in the **Companion Brain** card, and click **Connect Google Health**. Left and right sides are completely independent, so two people on the same bed get their own separate accounts and models.
3. **Sleep normally for 7 nights.** The companion recorder archives high-res mattress BCG and breathing waveforms while `nocturne-brain` automatically pairs them with your wearable's sleep stages (`Enrolling N/7` in the UI).
4. **Hands-free training & promotion.** Once 7 clean nights land, `nocturne-brain` spins up a short-lived PyTorch job, runs strict leave-one-night-out cross-validation against the Pod's built-in heuristic, and only promotes the new causal 1D-TCN (~26k params) if held-out accuracy actually improves. Promoted weights export to a tiny `.npz` for `<1 ms` pure-NumPy inference — with one-click Pause and Rollback right in the UI.
5. **Take the band off.** Once enrolled, the mattress classifies your sleep stages on its own with no wearable required. Keep wearing it if you want weekly retraining as more data piles up (plus automatic post-workout cooling from daytime workouts and Active Zone Minutes), or toss it in a drawer and forget about it.

## Building

Requires Nix with flakes enabled:

```bash
# Host build + unit & Hegel property tests (run with --mock to hack on the UI off-device)
nix build .#default

# Static aarch64-unknown-linux-musl binary for Pod 4
nix build .#pod4

# Companion brain & PyTorch trainer packages
nix build .#brain .#stager
```

## Deploying to a Pod 4

1. Copy `result/bin/nocturne` (from `nix build .#pod4`) to `/usr/local/bin/nocturne`.
2. Copy `deploy/nocturne.toml` to `/persistent/nocturne/nocturne.toml` and fill in your side names, timezone, schedules, and optional `[mqtt]` block (put the MQTT password in `/persistent/nocturne/mqtt.pass` with `chmod 600`).
3. Install `deploy/nocturne.service` to `/etc/systemd/system/nocturne.service`, disable the stock daemons, and start Nocturne:

```bash
systemctl disable --now frank.service capybara.service
systemctl daemon-reload
systemctl enable --now nocturne.service
```

To keep Pod 4 eMMC flash wear minimal, set `Storage=volatile` in `/etc/systemd/journald.conf.d/volatile.conf` (and if you run Tailscale on the Pod, pass `--no-logs-no-support` with `TS_LOGS_DIR=/run/tailscale`).

## Status & roadmap

Phases 1–4 are running live on real Pod 4 hardware, guarded by Rust unit tests, Hegel property/state-machine tests (`tests/hegel_properties.rs`), and 6 full-night replay regression suites (`scripts/replay-suite.sh`). Next up: tuning the multi-night 1D-TCN once a full week of data lands, and replacing the final proprietary thermal MCU blob (`firmware-frozen.bbin`) with clean-room Embassy Rust firmware validated on our hand-rolled STM32F091 emulator (`src/emu/`).

See [ARCHITECTURE.md](ARCHITECTURE.md) for the full technical deep dive (hardware protocols, biometric DSP, thermal physics, zero-wear storage, ML pipeline, and validation stack) and [ROADMAP.md](ROADMAP.md) for upcoming work.

## License

GPL-3.0-only
