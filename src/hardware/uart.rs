//! Direct Pod 4 UART driver for Frozen (/dev/ttyS1) & Sensor (/dev/ttyS2) STM32 MCUs.
//!
//! Safety-critical behaviors verified against Pod 4 hardware:
//! - Sensor bootloader handshake at 38400 -> JumpToFirmware -> in-place `set_baud_rate(921600)`
//!   on the SAME open fd (never close/reopen, which can toggle DTR/RTS and reset the MCU).
//! - Stream-alive wedge protection: if piezo frames are already streaming on connect, skip
//!   re-sending piezo init commands so we never wedge a sampling Sensor MCU.
//! - Paced TX (~800ms between Sensor init commands, ACK-driven).
//!
//! SPDX-License-Identifier: GPL-3.0-only

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serialport::SerialPort;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::time;
use tokio_serial::SerialPortBuilderExt;

use crate::config::{f_to_centi, HardwareConfig};
use crate::hardware::led;
use crate::hardware::{HardwareCmd, HardwareEvent};
use crate::protocol::frame::FrameDecoder;
use crate::protocol::frozen::{self, FrozenPacket, FrozenTextEvent, McuMode};
use crate::protocol::sensor::{self, SensorPacket};

const BOOTLOADER_BAUD: u32 = 38_400;

pub fn spawn(
    hw_cfg: HardwareConfig,
    mut cmd_rx: mpsc::Receiver<HardwareCmd>,
    evt_tx: mpsc::Sender<HardwareEvent>,
) {
    let (frozen_tx, frozen_rx) = mpsc::channel::<Vec<u8>>(64);
    let (sensor_tx, sensor_rx) = mpsc::channel::<SensorAction>(64);

    let frozen_port = hw_cfg.frozen_port.clone();
    let frozen_baud = hw_cfg.frozen_baud;
    let frozen_evt = evt_tx.clone();
    tokio::spawn(async move {
        run_frozen_loop(frozen_port, frozen_baud, frozen_rx, frozen_evt).await;
    });

    let sensor_port = hw_cfg.sensor_port.clone();
    let sensor_baud = hw_cfg.sensor_baud;
    let piezo_freq = hw_cfg.piezo_freq_hz;
    let piezo_gain = hw_cfg.piezo_gain;
    let sensor_evt = evt_tx.clone();
    tokio::spawn(async move {
        run_sensor_loop(
            sensor_port,
            sensor_baud,
            piezo_freq,
            piezo_gain,
            sensor_rx,
            sensor_evt,
        )
        .await;
    });

    let i2c_bus = PathBuf::from(hw_cfg.i2c_led_bus);
    tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                HardwareCmd::SetTargetTemp {
                    side,
                    enabled,
                    temp_f,
                } => {
                    let frame = frozen::set_target_temperature(side, enabled, f_to_centi(temp_f));
                    let _ = frozen_tx.send(frame).await;
                }
                HardwareCmd::Prime => {
                    let _ = frozen_tx.send(frozen::prime()).await;
                }
                HardwareCmd::RequestTemperatures => {
                    let _ = frozen_tx.send(frozen::get_temperatures()).await;
                }
                HardwareCmd::Vibrate {
                    side,
                    intensity_pct,
                    pattern,
                    duration_secs,
                } => {
                    let _ = sensor_tx
                        .send(SensorAction::Vibrate {
                            side,
                            intensity_pct,
                            pattern,
                            duration_secs,
                        })
                        .await;
                }
                HardwareCmd::CancelVibration { side } => {
                    let _ = sensor_tx.send(SensorAction::Cancel { side }).await;
                }
                HardwareCmd::TapFeedback { side, taps } => {
                    let _ = sensor_tx
                        .send(SensorAction::TapFeedback { side, taps })
                        .await;
                }
                HardwareCmd::SetLed {
                    enabled,
                    rgb,
                    brightness,
                } => {
                    if let Err(e) = led::set_rgb(&i2c_bus, enabled, rgb, brightness) {
                        tracing::warn!(error = %e, "Failed to update IS31FL3194 LED");
                    }
                }
                HardwareCmd::SimulateTap { .. } | HardwareCmd::SimulatePresence { .. } => {}
            }
        }
    });
}

enum SensorAction {
    Vibrate {
        side: crate::config::Side,
        intensity_pct: u8,
        pattern: crate::config::AlarmPattern,
        duration_secs: u32,
    },
    Cancel {
        side: crate::config::Side,
    },
    TapFeedback {
        side: crate::config::Side,
        taps: u8,
    },
}

async fn run_frozen_loop(
    port_path: String,
    baud: u32,
    mut tx_rx: mpsc::Receiver<Vec<u8>>,
    evt_tx: mpsc::Sender<HardwareEvent>,
) {
    let mut backoff = Duration::from_secs(2);
    loop {
        let opened = tokio_serial::new(&port_path, baud)
            .timeout(Duration::from_millis(500))
            .open_native_async();
        let mut port = match opened {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!(port = %port_path, error = %e, "Frozen UART open failed, retrying");
                let _ = evt_tx.send(HardwareEvent::FrozenLink(false)).await;
                time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(30));
                continue;
            }
        };

        tracing::info!(port = %port_path, baud, "Frozen UART connected");
        let started = Instant::now();
        let mut decoder = FrameDecoder::new();
        let mut read_buf = [0u8; 1024];
        let mut last_rx = Instant::now();
        let mut link_up = false;

        // Wake sequence: ping + request temperatures.
        let _ = port.write_all(&frozen::ping()).await;
        let _ = port.write_all(&frozen::get_temperatures()).await;

        let mut poll_tick = time::interval(Duration::from_secs(10));
        let mut keepalive_tick = time::interval(Duration::from_secs(15));

        loop {
            tokio::select! {
                read = port.read(&mut read_buf) => {
                    match read {
                        Ok(0) => {
                            tracing::warn!("Frozen UART EOF");
                            break;
                        }
                        Ok(n) => {
                            decoder.push(&read_buf[..n]);
                            while let Some(payload) = decoder.next_payload() {
                                last_rx = Instant::now();
                                if !link_up {
                                    link_up = true;
                                    let _ = evt_tx.send(HardwareEvent::FrozenLink(true)).await;
                                }
                                if let Some(pkt) = frozen::parse_packet(&payload) {
                                    match pkt {
                                        FrozenPacket::Pong(McuMode::Bootloader) => {
                                            tracing::info!("Frozen MCU in bootloader, sending JumpToFirmware");
                                            let _ = port.write_all(&frozen::jump_to_firmware()).await;
                                        }
                                        FrozenPacket::Pong(McuMode::Firmware) | FrozenPacket::JumpAck => {
                                            let _ = port.write_all(&frozen::get_temperatures()).await;
                                        }
                                        FrozenPacket::Temperatures(t) => {
                                            let _ = evt_tx.try_send(HardwareEvent::Temperatures(t));
                                        }
                                        FrozenPacket::Message { raw, parsed } => {
                                            if let Some(ev) = parsed {
                                                let hw_ev = match ev {
                                                    FrozenTextEvent::WaterTankPresent(v) => HardwareEvent::WaterTankPresent(v),
                                                    FrozenTextEvent::CapWater(c) => HardwareEvent::CapWater(c),
                                                    FrozenTextEvent::Condensation(c) => HardwareEvent::Condensation(c),
                                                    FrozenTextEvent::TopFanRpm(r) => HardwareEvent::TopFanRpm(r),
                                                    FrozenTextEvent::BottomFanRpm(r) => HardwareEvent::BottomFanRpm(r),
                                                    FrozenTextEvent::SolenoidAmps(a) => HardwareEvent::SolenoidAmps(a),
                                                    FrozenTextEvent::PrimingState(p) => HardwareEvent::PrimingState(p),
                                                    FrozenTextEvent::RawTemps(t) => HardwareEvent::RawFrozenTemps(t),
                                                };
                                                let _ = evt_tx.try_send(hw_ev);
                                            }
                                            let _ = evt_tx.try_send(HardwareEvent::McuLog { source: "frozen", line: raw });
                                        }
                                        FrozenPacket::Unknown(_) => {}
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, "Frozen UART read error");
                            break;
                        }
                    }
                }
                Some(frame) = tx_rx.recv() => {
                    if let Err(e) = port.write_all(&frame).await {
                        tracing::warn!(error = %e, "Frozen UART write error");
                        break;
                    }
                }
                _ = poll_tick.tick() => {
                    if let Err(e) = port.write_all(&frozen::get_temperatures()).await {
                        tracing::warn!(error = %e, "Frozen UART temp poll write failed");
                        break;
                    }
                }
                _ = keepalive_tick.tick() => {
                    let _ = port.write_all(&frozen::ping()).await;
                    if last_rx.elapsed() > Duration::from_secs(45) {
                        tracing::warn!("Frozen UART silent >45s, reconnecting");
                        break;
                    }
                }
            }
        }

        let _ = evt_tx.send(HardwareEvent::FrozenLink(false)).await;
        if started.elapsed() > Duration::from_secs(60) {
            backoff = Duration::from_secs(2);
        }
        time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(30));
    }
}

async fn run_sensor_loop(
    port_path: String,
    fw_baud: u32,
    piezo_freq: u32,
    piezo_gain: u16,
    mut action_rx: mpsc::Receiver<SensorAction>,
    evt_tx: mpsc::Sender<HardwareEvent>,
) {
    let mut backoff = Duration::from_secs(2);
    loop {
        // 1. Open at bootloader baud (38400) first; never close/reopen when switching to fw_baud.
        let opened = tokio_serial::new(&port_path, BOOTLOADER_BAUD)
            .timeout(Duration::from_millis(500))
            .open_native_async();
        let mut port = match opened {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!(port = %port_path, error = %e, "Sensor UART open failed, retrying");
                let _ = evt_tx.send(HardwareEvent::SensorLink(false)).await;
                time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(30));
                continue;
            }
        };

        let started = Instant::now();
        let mut decoder = FrameDecoder::new();
        let mut read_buf = [0u8; 2048];
        let mut bootloader_answered = false;

        // Bootloader probe at 38400 (3 pings, 400ms each).
        for _ in 0..3 {
            let _ = port.write_all(&sensor::ping()).await;
            if let Ok(Ok(n)) = time::timeout(Duration::from_millis(400), port.read(&mut read_buf)).await {
                if n > 0 {
                    decoder.push(&read_buf[..n]);
                    while let Some(payload) = decoder.next_payload() {
                        if matches!(
                            sensor::parse_packet(&payload),
                            Some(SensorPacket::Pong(McuMode::Bootloader))
                        ) {
                            bootloader_answered = true;
                        }
                    }
                }
            }
            if bootloader_answered {
                break;
            }
        }

        if bootloader_answered {
            tracing::info!("Sensor MCU answered in bootloader @ 38400; sending JumpToFirmware");
            for _ in 0..3 {
                let _ = port.write_all(&sensor::jump_to_firmware()).await;
                let mut jumped = false;
                if let Ok(Ok(n)) = time::timeout(Duration::from_millis(500), port.read(&mut read_buf)).await {
                    if n > 0 {
                        decoder.push(&read_buf[..n]);
                        while let Some(payload) = decoder.next_payload() {
                            if matches!(sensor::parse_packet(&payload), Some(SensorPacket::JumpAck)) {
                                jumped = true;
                            }
                        }
                    }
                }
                if jumped {
                    break;
                }
            }
        }

        // Switch SAME open fd to firmware baud (921600 on Pod 4) without closing/reopening!
        if let Err(e) = port.set_baud_rate(fw_baud) {
            tracing::warn!(error = %e, fw_baud, "Sensor UART set_baud_rate failed");
            time::sleep(backoff).await;
            continue;
        }
        tracing::info!(port = %port_path, baud = fw_baud, "Sensor UART switched to firmware baud");

        // Stream-alive gate: briefly listen before sending piezo init commands so we never
        // re-configure an already-streaming MCU (which can wedge it until a wall power cycle).
        let vib_armed = Arc::new(AtomicBool::new(false));
        let piezo_gain_ok = Arc::new(AtomicBool::new(false));
        let piezo_enabled = Arc::new(AtomicBool::new(false));
        let piezo_freq_ok = Arc::new(AtomicBool::new(false));
        let mut last_rx = Instant::now();
        let mut link_up = false;

        let listen_deadline = Instant::now() + Duration::from_millis(600);
        let _ = port.write_all(&sensor::ping()).await;
        while Instant::now() < listen_deadline {
            let rem = listen_deadline.saturating_duration_since(Instant::now());
            match time::timeout(rem, port.read(&mut read_buf)).await {
                Ok(Ok(n)) if n > 0 => {
                    decoder.push(&read_buf[..n]);
                    while let Some(payload) = decoder.next_payload() {
                        last_rx = Instant::now();
                        if !link_up {
                            link_up = true;
                            let _ = evt_tx.send(HardwareEvent::SensorLink(true)).await;
                        }
                        if matches!(sensor::parse_packet(&payload), Some(SensorPacket::Piezo(_))) {
                            tracing::info!("Sensor: live piezo stream already flowing (skipping init)");
                            vib_armed.store(true, Ordering::SeqCst);
                            piezo_gain_ok.store(true, Ordering::SeqCst);
                            piezo_enabled.store(true, Ordering::SeqCst);
                            piezo_freq_ok.store(true, Ordering::SeqCst);
                        }
                    }
                }
                _ => break,
            }
        }

        let mut init_tick = time::interval(Duration::from_millis(800));
        let mut keepalive_tick = time::interval(Duration::from_secs(15));
        let mut last_piezo: Option<Instant> = None;

        loop {
            tokio::select! {
                read = port.read(&mut read_buf) => {
                    match read {
                        Ok(0) => break,
                        Ok(n) => {
                            decoder.push(&read_buf[..n]);
                            while let Some(payload) = decoder.next_payload() {
                                last_rx = Instant::now();
                                if !link_up {
                                    link_up = true;
                                    let _ = evt_tx.send(HardwareEvent::SensorLink(true)).await;
                                }
                                if let Some(pkt) = sensor::parse_packet(&payload) {
                                    match pkt {
                                        SensorPacket::VibrationEnabled => {
                                            vib_armed.store(true, Ordering::SeqCst);
                                        }
                                        SensorPacket::PiezoGainAck(l, r) => {
                                            if (i32::from(l) - i32::from(piezo_gain)).abs() <= 6
                                                && (i32::from(r) - i32::from(piezo_gain)).abs() <= 6
                                            {
                                                piezo_gain_ok.store(true, Ordering::SeqCst);
                                            }
                                        }
                                        SensorPacket::PiezoEnabled => {
                                            piezo_enabled.store(true, Ordering::SeqCst);
                                        }
                                        SensorPacket::PiezoFreqAck(_) => {
                                            piezo_freq_ok.store(true, Ordering::SeqCst);
                                        }
                                        SensorPacket::Capacitance(c) => {
                                            let _ = evt_tx.try_send(HardwareEvent::Capacitance(c));
                                        }
                                        SensorPacket::Piezo(p) => {
                                            last_piezo = Some(Instant::now());
                                            vib_armed.store(true, Ordering::SeqCst);
                                            piezo_gain_ok.store(true, Ordering::SeqCst);
                                            piezo_enabled.store(true, Ordering::SeqCst);
                                            piezo_freq_ok.store(true, Ordering::SeqCst);
                                            let _ = evt_tx.try_send(HardwareEvent::Piezo(p));
                                        }
                                        SensorPacket::Tap(t) => {
                                            let _ = evt_tx.try_send(HardwareEvent::Tap(t));
                                        }
                                        SensorPacket::Message { raw, ambient, tap } => {
                                            if let Some(a) = ambient {
                                                let _ = evt_tx.try_send(HardwareEvent::Ambient(a));
                                            }
                                            if let Some(t) = tap {
                                                let _ = evt_tx.try_send(HardwareEvent::Tap(t));
                                            }
                                            let _ = evt_tx.try_send(HardwareEvent::McuLog { source: "sensor", line: raw });
                                        }
                                        SensorPacket::Pong(_)
                                        | SensorPacket::JumpAck
                                        | SensorPacket::AlarmAck(_)
                                        | SensorPacket::Unknown(_) => {}
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, "Sensor UART read error");
                            break;
                        }
                    }
                }
                _ = init_tick.tick() => {
                    // Paced, ACK-driven sensor initialization (one command per 800ms tick).
                    let next_cmd = if !vib_armed.load(Ordering::SeqCst) {
                        Some(sensor::enable_vibration())
                    } else if !piezo_gain_ok.load(Ordering::SeqCst) {
                        Some(sensor::set_piezo_gain(piezo_gain, piezo_gain))
                    } else if !piezo_enabled.load(Ordering::SeqCst) {
                        Some(sensor::enable_piezo())
                    } else if !piezo_freq_ok.load(Ordering::SeqCst) {
                        Some(sensor::set_piezo_freq(piezo_freq))
                    } else {
                        None
                    };
                    if let Some(frame) = next_cmd {
                        if let Err(e) = port.write_all(&frame).await {
                            tracing::warn!(error = %e, "Sensor UART init write error");
                            break;
                        }
                    }
                }
                Some(action) = action_rx.recv() => {
                    let res = match action {
                        SensorAction::Vibrate { side, intensity_pct, pattern, duration_secs } => {
                            let _ = port.write_all(&sensor::cancel_alarm(side)).await;
                            time::sleep(Duration::from_millis(120)).await;
                            if !vib_armed.load(Ordering::SeqCst) {
                                let _ = port.write_all(&sensor::enable_vibration()).await;
                                time::sleep(Duration::from_millis(200)).await;
                            }
                            port.write_all(&sensor::set_alarm(side, intensity_pct, pattern, duration_secs)).await
                        }
                        SensorAction::Cancel { side } => {
                            port.write_all(&sensor::cancel_alarm(side)).await
                        }
                        SensorAction::TapFeedback { side, taps } => {
                            if !vib_armed.load(Ordering::SeqCst) {
                                let _ = port.write_all(&sensor::enable_vibration()).await;
                                time::sleep(Duration::from_millis(120)).await;
                            }
                            port.write_all(&sensor::tap_feedback(side, taps)).await
                        }
                    };
                    if let Err(e) = res {
                        tracing::warn!(error = %e, "Sensor UART action write failed");
                        break;
                    }
                }
                _ = keepalive_tick.tick() => {
                    let _ = port.write_all(&sensor::ping()).await;
                    if let Some(t) = last_piezo {
                        if t.elapsed() > Duration::from_secs(30) {
                            tracing::warn!("Sensor piezo stream stalled >30s, requesting recovery");
                            piezo_enabled.store(false, Ordering::SeqCst);
                            piezo_freq_ok.store(false, Ordering::SeqCst);
                            last_piezo = None;
                        }
                    }
                    if last_rx.elapsed() > Duration::from_secs(45) {
                        tracing::warn!("Sensor UART silent >45s, reconnecting");
                        break;
                    }
                }
            }
        }

        let _ = evt_tx.send(HardwareEvent::SensorLink(false)).await;
        if started.elapsed() > Duration::from_secs(60) {
            backoff = Duration::from_secs(2);
        }
        time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(30));
    }
}
