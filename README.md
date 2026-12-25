# Nocturne

Offline-first Rust daemon and pitch-black OLED bedside web UI for jailbroken Eight Sleep Pod 4 hubs. Replaces the stock `frank` + `capybara` + cloud stack (and heavier Node/Python wrappers) with a single static `aarch64-unknown-linux-musl` binary (~4.3 MB, ~1-3 MB RSS) that speaks directly to the Pod 4 MCUs over UART and I2C.

## What it talks to

- **Frozen MCU (`/dev/ttyS1`, 38400 baud):** Dual-zone water loop target control (55-110 F) with periodic refresh, priming, fan RPM, heatsink & condensation dew point telemetry, pump water-tank detection, and 30-minute capacitive water sensor (`[capwater]`) persistence across restarts.
- **Sensor MCU (`/dev/ttyS2`, 921600 / 38400 baud):** Full HDLC byte-stuffed framing with CRC16-CCITT, automatic bootloader detection and jump-to-firmware, 5s `0x01` + 10s `0x2F 0xFF` keepalives to satisfy the Pod 4 G0 60s host-activity watchdog, 6-zone FDC1004 capacitance presence detection with empty-bed calibration & drift tracking, Pod 4 `0x35` piezo-dual decoding for BCG heart rate & HRV, cover tap gestures, ambient temperature/humidity, instant `0x40` haptic pulses, and `0x2C` wake alarms.
- **I2C (`/dev/i2c-1`):** Automatic PCAL6416A (`0x20`, Port 1 Pin 1) 10.5s `SensorPower` recovery if the cover MCU ever locks up, plus IS31FL3196 hub LED control.
- **Home Assistant MQTT auto-discovery:** Pure-Rust `rumqttc` client publishing dual-zone `climate` entities, presence, heart rate, HRV, water tank, priming, capwater, heatsink/dew point/ambient sensors, fan RPM, hub RGB light, vibrate/prime/calibrate buttons, birth-message re-announce (`homeassistant/status`), and diff-only state publishing.
- **Bedside UI (`0.0.0.0:3000`):** Embedded pitch-black `#000000` web app with drag-editable per-day thermal curves, wake alarms, 6-zone live presence bars, and live hub vitals.

## Building

Requires Nix with flakes enabled:

```bash
# Host build + unit tests (supports --mock for UI development off-device)
nix build .#default

# Static aarch64-unknown-linux-musl cross-compile for Pod 4 (via rust-overlay + rust-lld)
nix build .#pod4
```

## Deploying to a Pod 4

1. Copy the static binary to `/usr/local/bin/nocturne`.
2. Copy `deploy/nocturne.toml` to `/persistent/nocturne/nocturne.toml` and edit side names, timezone, schedules, and optional `[mqtt]` settings (store the MQTT password in `/persistent/nocturne/mqtt.pass` with `chmod 600`).
3. Install `deploy/nocturne.service` to `/etc/systemd/system/nocturne.service`, disable the stock `frank` / `capybara` services, and enable `nocturne.service`:

```bash
systemctl disable --now frank.service capybara.service
systemctl daemon-reload
systemctl enable --now nocturne.service
```

To reduce eMMC wear on the Pod 4 hub, configure `systemd-journald` with `Storage=volatile` in `/etc/systemd/journald.conf.d/volatile.conf`.

## Roadmap

See [ROADMAP.md](ROADMAP.md) for planned work on native thermal wake alarms, bedtime-relative adaptive schedules (local Autopilot), breathing rate, and Home Assistant controls.

## License

GPL-3.0-only
