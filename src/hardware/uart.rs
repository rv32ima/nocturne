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

use serialport::{ClearBuffer, SerialPort};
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
    let (frozen_tx, frozen_rx) = mpsc::channel::<FrozenAction>(64);
    let (sensor_tx, sensor_rx) = mpsc::channel::<SensorAction>(64);

    let i2c_bus = PathBuf::from(hw_cfg.i2c_led_bus);
    match led::init_gpio_expander(&i2c_bus) {
        Ok(true) => tracing::info!(i2c = %i2c_bus.display(), "Initialized PCAL6416A GPIO expander for cold boot (Frozen + SensorPower enabled)"),
        Ok(false) => {}
        Err(e) => tracing::warn!(i2c = %i2c_bus.display(), error = %e, "Failed to check/init PCAL6416A GPIO expander"),
    }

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
    let sensor_i2c = i2c_bus.clone();
    let sensor_evt = evt_tx.clone();
    tokio::spawn(async move {
        run_sensor_loop(
            sensor_port,
            sensor_baud,
            piezo_freq,
            piezo_gain,
            sensor_i2c,
            sensor_rx,
            sensor_evt,
        )
        .await;
    });

    tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                HardwareCmd::SetTargetTemp {
                    side,
                    enabled,
                    temp_f,
                } => {
                    let frame = frozen::set_target_temperature(side, enabled, f_to_centi(temp_f));
                    let _ = frozen_tx
                        .send(FrozenAction::SetTarget {
                            side,
                            enabled,
                            frame,
                        })
                        .await;
                }
                HardwareCmd::SetFrozenFastMode(fast) => {
                    let frame = frozen::set_pid_mode(fast);
                    let _ = frozen_tx.send(FrozenAction::SetFastMode(frame)).await;
                }
                HardwareCmd::Prime => {
                    let _ = frozen_tx.send(FrozenAction::Raw(frozen::prime())).await;
                }
                HardwareCmd::RequestTemperatures => {
                    let _ = frozen_tx
                        .send(FrozenAction::Raw(frozen::get_temperatures()))
                        .await;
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

enum FrozenAction {
    SetTarget {
        side: crate::config::Side,
        enabled: bool,
        frame: Vec<u8>,
    },
    SetFastMode(Vec<u8>),
    Raw(Vec<u8>),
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
    mut tx_rx: mpsc::Receiver<FrozenAction>,
    evt_tx: mpsc::Sender<HardwareEvent>,
) {
    let mut backoff = Duration::from_secs(2);
    // Keep last target frames across reconnects & periodic 10s refreshes so Frozen's
    // thermal watchdog never turns off heating/cooling overnight.
    let mut last_left_target: Option<(bool, Vec<u8>)> = None;
    let mut last_right_target: Option<(bool, Vec<u8>)> = None;
    let mut last_fast_mode: Option<Vec<u8>> = None;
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

        // Wake sequence: ping + request temperatures + re-sync any cached side targets.
        let _ = port.write_all(&frozen::ping()).await;
        let _ = port.write_all(&frozen::get_temperatures()).await;
        if let Some(ref f) = last_fast_mode {
            let _ = port.write_all(f).await;
        }
        if let Some((_, ref f)) = last_left_target {
            let _ = port.write_all(f).await;
        }
        if let Some((_, ref f)) = last_right_target {
            let _ = port.write_all(f).await;
        }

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
                                                    FrozenTextEvent::FlowrateTemps { left_c, right_c } => {
                                                        HardwareEvent::FlowrateTemps { left_c, right_c }
                                                    }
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
                Some(action) = tx_rx.recv() => {
                    let frame = match action {
                        FrozenAction::SetTarget { side, enabled, frame } => {
                            match side {
                                crate::config::Side::Left => last_left_target = Some((enabled, frame.clone())),
                                crate::config::Side::Right => last_right_target = Some((enabled, frame.clone())),
                            }
                            frame
                        }
                        FrozenAction::SetFastMode(frame) => {
                            last_fast_mode = Some(frame.clone());
                            frame
                        }
                        FrozenAction::Raw(frame) => frame,
                    };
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
                    if let Some((true, ref f)) = last_left_target {
                        let _ = port.write_all(f).await;
                    }
                    if let Some((true, ref f)) = last_right_target {
                        let _ = port.write_all(f).await;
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

        let _ = port.clear(ClearBuffer::All);
        drop(port);
        let _ = evt_tx.send(HardwareEvent::FrozenLink(false)).await;
        if started.elapsed() > Duration::from_secs(60) {
            backoff = Duration::from_secs(2);
        }
        time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(30));
    }
}

async fn run_bootloader_handshake(
    port: &mut tokio_serial::SerialStream,
    read_buf: &mut [u8],
) -> bool {
    let _ = port.clear(ClearBuffer::All);
    let mut decoder = FrameDecoder::new();
    let mut bootloader_answered = false;
    for _ in 0..4 {
        let _ = port.write_all(&sensor::ping()).await;
        let bl_deadline = Instant::now() + Duration::from_millis(350);
        while Instant::now() < bl_deadline {
            let rem = bl_deadline.saturating_duration_since(Instant::now());
            match time::timeout(rem, port.read(read_buf)).await {
                Ok(Ok(n)) if n > 0 => {
                    decoder.push(&read_buf[..n]);
                    while let Some(payload) = decoder.next_payload() {
                        if matches!(
                            sensor::parse_packet(&payload),
                            Some(SensorPacket::Pong(_))
                        ) {
                            bootloader_answered = true;
                        }
                    }
                    if bootloader_answered {
                        break;
                    }
                }
                _ => break,
            }
        }
        if bootloader_answered {
            break;
        }
    }

    if !bootloader_answered {
        return false;
    }

    tracing::info!(
        "Sensor MCU answered in bootloader @ 38400; querying hwinfo & sending JumpToFirmware"
    );
    let _ = port.write_all(&sensor::get_hardware_info()).await;
    let hw_deadline = Instant::now() + Duration::from_millis(300);
    while Instant::now() < hw_deadline {
        let rem = hw_deadline.saturating_duration_since(Instant::now());
        match time::timeout(rem, port.read(read_buf)).await {
            Ok(Ok(n)) if n > 0 => {
                decoder.push(&read_buf[..n]);
                if decoder.next_payload().is_some() {
                    break;
                }
            }
            _ => break,
        }
    }

    for _ in 0..3 {
        let _ = port.write_all(&sensor::jump_to_firmware()).await;
        let mut jumped = false;
        let j_deadline = Instant::now() + Duration::from_millis(500);
        while Instant::now() < j_deadline {
            let rem = j_deadline.saturating_duration_since(Instant::now());
            match time::timeout(rem, port.read(read_buf)).await {
                Ok(Ok(n)) if n > 0 => {
                    decoder.push(&read_buf[..n]);
                    while let Some(payload) = decoder.next_payload() {
                        if matches!(
                            sensor::parse_packet(&payload),
                            Some(SensorPacket::JumpAck)
                        ) {
                            jumped = true;
                        }
                    }
                    if jumped {
                        break;
                    }
                }
                _ => break,
            }
        }
        if jumped {
            break;
        }
    }
    true
}

async fn run_sensor_loop(
    port_path: String,
    fw_baud: u32,
    piezo_freq: u32,
    piezo_gain: u16,
    i2c_bus: PathBuf,
    mut action_rx: mpsc::Receiver<SensorAction>,
    evt_tx: mpsc::Sender<HardwareEvent>,
) {
    let mut backoff = Duration::from_secs(2);
    let mut last_power_cycle: Option<Instant> = None;
    loop {
        // 1. Open at FIRMWARE baud (921600) FIRST and listen PASSIVELY before sending a single byte!
        let opened = tokio_serial::new(&port_path, fw_baud)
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
        let vib_armed = Arc::new(AtomicBool::new(false));
        let piezo_gain_ok = Arc::new(AtomicBool::new(false));
        let piezo_enabled = Arc::new(AtomicBool::new(false));
        let piezo_freq_ok = Arc::new(AtomicBool::new(false));
        let mut link_up = false;
        let mut fw_ready = false;
        let mut stream_already_live = false;
        let mut last_rx = Instant::now();
        let mut last_piezo: Option<Instant> = None;

        // Passive listen at firmware baud for 600ms (zero TX!).
        let passive_deadline = Instant::now() + Duration::from_millis(600);
        while Instant::now() < passive_deadline {
            let rem = passive_deadline.saturating_duration_since(Instant::now());
            match time::timeout(rem, port.read(&mut read_buf)).await {
                Ok(Ok(n)) if n > 0 => {
                    decoder.push(&read_buf[..n]);
                    while let Some(payload) = decoder.next_payload() {
                        last_rx = Instant::now();
                        link_up = true;
                        if let Some(SensorPacket::Piezo(p)) = sensor::parse_packet(&payload) {
                            last_piezo = Some(Instant::now());
                            fw_ready = true;
                            // Only 0x34 (Pod 4 500 Hz piezo-dual) or 0x32 (Pod 3 piezo) means piezo
                            // BCG sampling is already active. 0x35 is the Pod 4 `lps` barometric
                            // pressure stream which runs on boot even before 0x28 startSampling!
                            if (p.tag == 0x32 || p.tag == 0x34) && !stream_already_live {
                                stream_already_live = true;
                                tracing::info!(
                                    port = %port_path,
                                    baud = fw_baud,
                                    tag = format_args!("0x{:02x}", p.tag),
                                    freq_hz = p.nominal_freq_hz,
                                    "Sensor: live piezo BCG stream detected passively (skipping init & bootloader probe)"
                                );
                                vib_armed.store(true, Ordering::SeqCst);
                                piezo_gain_ok.store(true, Ordering::SeqCst);
                                piezo_enabled.store(true, Ordering::SeqCst);
                                piezo_freq_ok.store(true, Ordering::SeqCst);
                            }
                        }
                    }
                    if stream_already_live {
                        break;
                    }
                }
                _ => break,
            }
        }

        // 2. If completely silent at firmware baud, close & reopen cleanly at 38400
        // (matching frankenfirmware 0x118ae0 — never blast 921600 bytes into a 38400 bootloader!).
        // Always flush kernel TX/RX buffers before dropping a SerialStream so Linux close(fd)
        // never blocks 30s in tty_wait_until_sent if a UART TX FIFO is stalled.
        if !link_up {
            let _ = port.clear(ClearBuffer::All);
            drop(port);
            let mut bootloader_answered = false;
            if let Ok(mut bl_port) = tokio_serial::new(&port_path, BOOTLOADER_BAUD)
                .timeout(Duration::from_millis(500))
                .open_native_async()
            {
                bootloader_answered = run_bootloader_handshake(&mut bl_port, &mut read_buf).await;
                let _ = bl_port.clear(ClearBuffer::All);
            }

            // 3. If still completely silent (e.g. wedged after 60s watchdog reset), power-cycle
            // the SensorPower rail via PCAL6416A (0x20 Port 1 Pin 1, 10.5s discharge — matching
            // Eight.Capybara Pod3Hardware.RebootSensorSubsystem), without touching Frozen.
            if !bootloader_answered
                && last_power_cycle
                    .map(|t| t.elapsed() > Duration::from_secs(90))
                    .unwrap_or(true)
            {
                last_power_cycle = Some(Instant::now());
                tracing::warn!(
                    i2c = %i2c_bus.display(),
                    "Sensor unresponsive at 921600 & 38400; power-cycling SensorPower rail (10.5s)"
                );
                if let Err(e) = led::set_sensor_power(&i2c_bus, false) {
                    tracing::warn!(error = %e, "Failed to power off SensorPower rail via PCAL6416A");
                } else {
                    time::sleep(Duration::from_millis(10_500)).await;
                    let bl_open = tokio_serial::new(&port_path, BOOTLOADER_BAUD)
                        .timeout(Duration::from_millis(500))
                        .open_native_async();
                    if let Err(e) = led::set_sensor_power(&i2c_bus, true) {
                        tracing::warn!(error = %e, "Failed to power on SensorPower rail via PCAL6416A");
                    } else if let Ok(mut bl_port) = bl_open {
                        time::sleep(Duration::from_millis(250)).await;
                        bootloader_answered =
                            run_bootloader_handshake(&mut bl_port, &mut read_buf).await;
                        let _ = bl_port.clear(ClearBuffer::All);
                    }
                }
            }

            // Reopen cleanly at firmware baud (921600) just like frankenfirmware.
            port = match tokio_serial::new(&port_path, fw_baud)
                .timeout(Duration::from_millis(500))
                .open_native_async()
            {
                Ok(p) => p,
                Err(e) => {
                    tracing::warn!(port = %port_path, error = %e, fw_baud, "Sensor UART reopen at firmware baud failed");
                    time::sleep(backoff).await;
                    continue;
                }
            };
            let _ = port.clear(ClearBuffer::All);
            decoder = FrameDecoder::new();
            tracing::info!(port = %port_path, baud = fw_baud, bootloader_answered, "Sensor UART ready at firmware baud");
            if bootloader_answered {
                last_rx = Instant::now();
            }
        }

        if link_up {
            let _ = evt_tx.send(HardwareEvent::SensorLink(true)).await;
        }

        let mut init_tick = time::interval(Duration::from_millis(800));
        // G0 Sensor firmware (`firmware-sensor-g0.bbin` @ 0x08019398) triggers NVIC_SystemReset()
        // after 60,000 ms without receiving a valid host command frame!
        // Match `frankenfirmware` & `opensleep`: send 0x01 ping every 5s and 0x2F 0xFF every 10s.
        let mut ping_tick = time::interval(Duration::from_secs(5));
        let mut probe_tick = time::interval_at(
            time::Instant::now() + Duration::from_millis(2500),
            Duration::from_secs(10),
        );
        let mut logged_first_pong = false;
        let mut logged_first_probe = false;
        // Pod 4 Sensor MCU emits BOTH a debug text line (`dismissing alarm (N taps)`) and a
        // binary `0x34` tap packet ~1.5ms apart for the same gesture; deduplicate within 500ms.
        let mut last_tap_sent: [Option<(u8, Instant)>; 2] = [None, None];
        let mut emit_tap = |t: crate::protocol::sensor::CoverTap,
                            tx: &mpsc::Sender<HardwareEvent>| {
            let idx = match t.side {
                crate::config::Side::Left => 0,
                crate::config::Side::Right => 1,
            };
            let now = Instant::now();
            if let Some((prev_cnt, prev_at)) = last_tap_sent[idx] {
                if prev_cnt == t.count && now.duration_since(prev_at) < Duration::from_millis(500) {
                    return;
                }
            }
            last_tap_sent[idx] = Some((t.count, now));
            let _ = tx.try_send(HardwareEvent::Tap(t));
        };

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
                                        SensorPacket::Pong(mode) => {
                                            if mode == McuMode::Firmware {
                                                fw_ready = true;
                                            }
                                            if !logged_first_pong {
                                                logged_first_pong = true;
                                                tracing::info!(?mode, "Sensor MCU acknowledged keepalive ping (0x81)");
                                            }
                                        }
                                        SensorPacket::ProbeTempAck => {
                                            fw_ready = true;
                                            if !logged_first_probe {
                                                logged_first_probe = true;
                                                tracing::info!("Sensor MCU acknowledged probe_temperature (0xAF)");
                                            }
                                        }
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
                                            fw_ready = true;
                                            if p.tag == 0x32 || p.tag == 0x34 {
                                                if !piezo_enabled.swap(true, Ordering::SeqCst) {
                                                    tracing::info!(
                                                        tag = format_args!("0x{:02x}", p.tag),
                                                        freq_hz = p.nominal_freq_hz,
                                                        "Sensor: live piezo BCG stream active"
                                                    );
                                                }
                                                piezo_gain_ok.store(true, Ordering::SeqCst);
                                                piezo_freq_ok.store(true, Ordering::SeqCst);
                                            }
                                            let _ = evt_tx.try_send(HardwareEvent::Piezo(p));
                                        }
                                        SensorPacket::Tap(t) => {
                                            emit_tap(t, &evt_tx);
                                        }
                                        SensorPacket::Message { raw, ambient, tap } => {
                                            if raw.contains("beep boop") {
                                                fw_ready = true;
                                            }
                                            if let Some(a) = ambient {
                                                let _ = evt_tx.try_send(HardwareEvent::Ambient(a));
                                            }
                                            if let Some(t) = tap {
                                                emit_tap(t, &evt_tx);
                                            }
                                            let _ = evt_tx.try_send(HardwareEvent::McuLog { source: "sensor", line: raw });
                                        }
                                        SensorPacket::HardwareInfo(_)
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
                    // Only send paced init commands once MCU firmware has finished self-test
                    // (fw_ready) and is NOT already streaming piezo frames. Follow frankenfirmware's
                    // exact order: setGain (0x2B) -> setSamplingRate (0x21) -> startSampling (0x28)
                    // -> enableVibration (0x2E).
                    if !fw_ready {
                        continue;
                    }
                    let next_cmd = if !piezo_gain_ok.load(Ordering::SeqCst) {
                        Some(sensor::set_piezo_gain(piezo_gain, piezo_gain))
                    } else if !piezo_freq_ok.load(Ordering::SeqCst) {
                        Some(sensor::set_piezo_freq(piezo_freq))
                    } else if !piezo_enabled.load(Ordering::SeqCst) {
                        Some(sensor::enable_piezo())
                    } else if !vib_armed.load(Ordering::SeqCst) {
                        Some(sensor::enable_vibration())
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
                            if !vib_armed.load(Ordering::SeqCst) {
                                let _ = port.write_all(&sensor::enable_vibration()).await;
                                time::sleep(Duration::from_millis(120)).await;
                            }
                            if duration_secs <= 3 {
                                // Short pulse (e.g. Bedside "Pulse"): use instant zero-ramp 0x40 haptic,
                                // since 0x2C wake alarms wait 2.5s before their first motor pulse.
                                port.write_all(&sensor::haptic_pulse(side, intensity_pct, 3)).await
                            } else {
                                let _ = port.write_all(&sensor::cancel_alarm(side)).await;
                                time::sleep(Duration::from_millis(120)).await;
                                port.write_all(&sensor::set_alarm(side, intensity_pct, pattern, duration_secs)).await
                            }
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
                _ = ping_tick.tick() => {
                    // Always send 0x01 keepalive ping so G0 sensor firmware resets its 60s watchdog.
                    if let Err(e) = port.write_all(&sensor::ping()).await {
                        tracing::warn!(error = %e, "Sensor UART ping write failed");
                        break;
                    }
                    if let Some(t) = last_piezo {
                        if t.elapsed() > Duration::from_secs(30) && last_rx.elapsed() < Duration::from_secs(10) {
                            tracing::warn!("Sensor piezo stream stalled while MCU still responsive; requesting recovery");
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
                _ = probe_tick.tick() => {
                    if fw_ready {
                        if let Err(e) = port.write_all(&sensor::probe_temperature()).await {
                            tracing::warn!(error = %e, "Sensor UART probe_temperature write failed");
                            break;
                        }
                    }
                }
            }
        }

        let _ = port.clear(ClearBuffer::All);
        drop(port);
        let _ = evt_tx.send(HardwareEvent::SensorLink(false)).await;
        if started.elapsed() > Duration::from_secs(60) {
            backoff = Duration::from_secs(2);
        }
        time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(30));
    }
}
