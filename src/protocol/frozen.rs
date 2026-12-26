//! Frozen MCU (thermal / pump / water reservoir) USART commands & telemetry decoder.
//! SPDX-License-Identifier: GPL-3.0-only

use crate::config::Side;
use crate::protocol::frame::encode_frame;

pub fn ping() -> Vec<u8> {
    encode_frame(&[0x01])
}

#[allow(dead_code)]
pub fn get_hardware_info() -> Vec<u8> {
    encode_frame(&[0x02])
}

pub fn jump_to_firmware() -> Vec<u8> {
    encode_frame(&[0x10])
}

/// Set target water temperature in centidegrees °C (e.g. `3600` = 36.00 °C).
pub fn set_target_temperature(side: Side, enabled: bool, temp_centi_c: u16) -> Vec<u8> {
    encode_frame(&[
        0x40,
        side.wire_byte(),
        u8::from(enabled),
        (temp_centi_c >> 8) as u8,
        temp_centi_c as u8,
    ])
}

pub fn get_temperatures() -> Vec<u8> {
    encode_frame(&[0x41])
}

pub fn prime() -> Vec<u8> {
    encode_frame(&[0x52])
}

/// Set Frozen MCU PID / performance mode (`0x44`).
/// Bits `[2:0]` select the PID mode (`0` = normal, `1` = pillow); bit `3` (`0x08`) enables
/// `fast` mode (max performance mode + fast TEC ramp).
pub fn set_pid_mode(fast: bool) -> Vec<u8> {
    let mode: u32 = if fast { 0x08 } else { 0x00 };
    let b = mode.to_be_bytes();
    encode_frame(&[0x44, b[0], b[1], b[2], b[3]])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McuMode {
    Bootloader,
    Firmware,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FrozenTemperatures {
    pub left_c: f32,
    pub right_c: f32,
    pub heatsink_c: f32,
    pub hub_ambient_c: Option<f32>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CapWaterReading {
    pub raw: f32,
    pub calibrated: bool,
    pub empty: Option<f32>,
    pub full: Option<f32>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct HubCondensation {
    pub temp_c: f32,
    pub humidity_pct: f32,
    pub dew_point_c: f32,
}

#[derive(Debug, Clone, PartialEq)]
pub enum FrozenTextEvent {
    WaterTankPresent(bool),
    CapWater(CapWaterReading),
    Condensation(HubCondensation),
    TopFanRpm(u16),
    BottomFanRpm(u16),
    SolenoidAmps(f32),
    PrimingState(bool),
    RawTemps([f32; 4]),
    FlowrateTemps { left_c: f32, right_c: f32 },
}

#[derive(Debug, Clone, PartialEq)]
pub enum FrozenPacket {
    Pong(McuMode),
    JumpAck,
    Temperatures(FrozenTemperatures),
    Message {
        raw: String,
        parsed: Option<FrozenTextEvent>,
    },
    Unknown(u8),
}

pub fn parse_packet(payload: &[u8]) -> Option<FrozenPacket> {
    let &tag = payload.first()?;
    match tag {
        0x81 => {
            let mode_byte = payload.get(2).copied().or_else(|| payload.get(1).copied());
            match mode_byte {
                Some(0x46) => Some(FrozenPacket::Pong(McuMode::Firmware)),
                Some(0x42) => Some(FrozenPacket::Pong(McuMode::Bootloader)),
                _ => Some(FrozenPacket::Unknown(tag)),
            }
        }
        0x90 => Some(FrozenPacket::JumpAck),
        // Pod 4 unsolicited 9-byte `0x41` push orders the last two fields as [ambient, heatsink],
        // opposite of `0xC1` (which tags 3=tempHeatsink, 4=tempAmbient). Verified live on Pod 4.
        0x41 if payload.len() == 9 => Some(FrozenPacket::Temperatures(FrozenTemperatures {
            left_c: u16::from_be_bytes([payload[1], payload[2]]) as f32 / 100.0,
            right_c: u16::from_be_bytes([payload[3], payload[4]]) as f32 / 100.0,
            heatsink_c: u16::from_be_bytes([payload[7], payload[8]]) as f32 / 100.0,
            hub_ambient_c: Some(u16::from_be_bytes([payload[5], payload[6]]) as f32 / 100.0),
        })),
        // Pod 4 returns 14 bytes (4 sensors matching firmware-frozen.bbin order:
        // 1=tempLeft, 2=tempRight, 3=tempHeatsink, 4=tempAmbient);
        // Pod 3 returns 27 bytes with the same leading 4 sensor entries.
        0xC1 if payload.len() >= 14
            && payload[1] == 0
            && payload[2] == 1
            && payload[5] == 2
            && payload[8] == 3
            && payload[11] == 4 =>
        {
            Some(FrozenPacket::Temperatures(FrozenTemperatures {
                left_c: u16::from_be_bytes([payload[3], payload[4]]) as f32 / 100.0,
                right_c: u16::from_be_bytes([payload[6], payload[7]]) as f32 / 100.0,
                heatsink_c: u16::from_be_bytes([payload[9], payload[10]]) as f32 / 100.0,
                hub_ambient_c: Some(
                    u16::from_be_bytes([payload[12], payload[13]]) as f32 / 100.0,
                ),
            }))
        }
        0x07 if payload.len() >= 3 => {
            let text = std::str::from_utf8(&payload[2..])
                .ok()?
                .trim_end_matches('\0')
                .trim()
                .to_string();
            let parsed = parse_frozen_text(&text);
            Some(FrozenPacket::Message { raw: text, parsed })
        }
        other => Some(FrozenPacket::Unknown(other)),
    }
}

/// Parse structured telemetry out of Frozen MCU `0x07` diagnostic text lines.
pub fn parse_frozen_text(line: &str) -> Option<FrozenTextEvent> {
    let s = line.strip_prefix("FW:").map(str::trim).unwrap_or(line.trim());

    if s == "water full -> empty" || s == "water empty" {
        return Some(FrozenTextEvent::WaterTankPresent(false));
    }
    if s == "water empty -> full" || s == "water full" {
        return Some(FrozenTextEvent::WaterTankPresent(true));
    }

    // FW: pump[left] off @ 0% (0 rpm) [water]  /  [no water]  (emitted every 10s)
    if s.starts_with("pump[") {
        if s.ends_with("[water]") {
            return Some(FrozenTextEvent::WaterTankPresent(true));
        }
        if s.ends_with("[no water]") {
            return Some(FrozenTextEvent::WaterTankPresent(false));
        }
    }

    // [capwater] Raw: 0.794071, Capwater calibrated. Empty: 0.84, Full: 0.81
    // [capwater] Raw: 0.794071, Capwater not calibrated
    if let Some(rest) = s.strip_prefix("[capwater]") {
        let raw_str = extract_after(rest, "Raw:")?;
        let raw: f32 = raw_str.parse().ok()?;
        let calibrated = rest.contains("Capwater calibrated");
        let empty = extract_after(rest, "Empty:").and_then(|v| v.parse().ok());
        let full = extract_after(rest, "Full:").and_then(|v| v.parse().ok());
        return Some(FrozenTextEvent::CapWater(CapWaterReading {
            raw,
            calibrated,
            empty,
            full,
        }));
    }

    // [condensation] temp: 38.917755, humidity: 16.993439, dew point: 9.406332
    if let Some(rest) = s.strip_prefix("[condensation]") {
        let temp_c: f32 = extract_after(rest, "temp:")?.parse().ok()?;
        let humidity_pct: f32 = extract_after(rest, "humidity:")?.parse().ok()?;
        let dew_point_c: f32 = extract_after(rest, "dew point:")?.parse().ok()?;
        return Some(FrozenTextEvent::Condensation(HubCondensation {
            temp_c,
            humidity_pct,
            dew_point_c,
        }));
    }

    // [top-fan] 0.265360 @ 402 rpm
    if let Some(rest) = s.strip_prefix("[top-fan]") {
        let rpm: u16 = extract_after(rest, "@")?.parse().ok()?;
        return Some(FrozenTextEvent::TopFanRpm(rpm));
    }

    // [bottom-fan] 0.000000 @ 0 rpm
    if let Some(rest) = s.strip_prefix("[bottom-fan]") {
        let rpm: u16 = extract_after(rest, "@")?.parse().ok()?;
        return Some(FrozenTextEvent::BottomFanRpm(rpm));
    }

    // [solenoid] solenoid_current @ 0.002556A  or  [float_valve] solenoid_current @ 0.000307A
    if s.contains("solenoid_current @") {
        let amps_str = extract_after(s, "@")?.trim_end_matches('A');
        let amps: f32 = amps_str.parse().ok()?;
        return Some(FrozenTextEvent::SolenoidAmps(amps));
    }

    if s.starts_with("[priming]") {
        if s.contains("done") || s.contains("finished") && s.contains("final") {
            return Some(FrozenTextEvent::PrimingState(false));
        }
        return Some(FrozenTextEvent::PrimingState(true));
    }

    // [flowrate] t0: 21.50, t1: 22.44  (emitted every 10s; return water loop temps for left/right)
    if let Some(rest) = s.strip_prefix("[flowrate]") {
        let t0: f32 = extract_after(rest, "t0:")?.parse().ok()?;
        let t1: f32 = extract_after(rest, "t1:")?.parse().ok()?;
        return Some(FrozenTextEvent::FlowrateTemps {
            left_c: t0,
            right_c: t1,
        });
    }

    // temps 27.00 27.06 26.62 27.00
    if let Some(rest) = s.strip_prefix("temps ") {
        let vals: Vec<f32> = rest
            .split_whitespace()
            .filter_map(|t| t.parse::<f32>().ok())
            .collect();
        if vals.len() == 4 {
            return Some(FrozenTextEvent::RawTemps([vals[0], vals[1], vals[2], vals[3]]));
        }
    }

    None
}

fn extract_after<'a>(haystack: &'a str, key: &str) -> Option<&'a str> {
    let idx = haystack.find(key)?;
    let tail = haystack[idx + key.len()..].trim_start();
    let end = tail
        .find(|c: char| c == ',' || c.is_whitespace())
        .unwrap_or(tail.len());
    let token = tail[..end].trim_end_matches('.');
    if token.is_empty() {
        None
    } else {
        Some(token)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_pod4_frozen_logs() {
        assert_eq!(
            parse_frozen_text("FW: [capwater] Raw: 0.794071, Capwater calibrated. Empty: 0.84, Full: 0.81"),
            Some(FrozenTextEvent::CapWater(CapWaterReading {
                raw: 0.794071,
                calibrated: true,
                empty: Some(0.84),
                full: Some(0.81),
            }))
        );
        assert_eq!(
            parse_frozen_text("FW: [condensation] temp: 38.917755, humidity: 16.993439, dew point: 9.406332"),
            Some(FrozenTextEvent::Condensation(HubCondensation {
                temp_c: 38.917755,
                humidity_pct: 16.993439,
                dew_point_c: 9.406332,
            }))
        );
        assert_eq!(
            parse_frozen_text("FW: [top-fan] 0.265360 @ 402 rpm"),
            Some(FrozenTextEvent::TopFanRpm(402))
        );
        assert_eq!(
            parse_frozen_text("FW: [solenoid] solenoid_current @ 0.002556A"),
            Some(FrozenTextEvent::SolenoidAmps(0.002556))
        );
        assert_eq!(
            parse_frozen_text("FW: water full"),
            Some(FrozenTextEvent::WaterTankPresent(true))
        );
        assert_eq!(
            parse_frozen_text("FW: water full -> empty"),
            Some(FrozenTextEvent::WaterTankPresent(false))
        );
        assert_eq!(
            parse_frozen_text("FW: pump[right] slow @ 52% (1984 rpm) [water]"),
            Some(FrozenTextEvent::WaterTankPresent(true))
        );
        assert_eq!(
            parse_frozen_text("FW: pump[left] off @ 0% (0 rpm) [no water]"),
            Some(FrozenTextEvent::WaterTankPresent(false))
        );
        assert_eq!(
            parse_frozen_text("FW: temps 27.00 27.06 26.62 27.00"),
            Some(FrozenTextEvent::RawTemps([27.00, 27.06, 26.62, 27.00]))
        );
        assert_eq!(
            parse_frozen_text("FW: [flowrate] t0: 21.50, t1: 22.44"),
            Some(FrozenTextEvent::FlowrateTemps {
                left_c: 21.50,
                right_c: 22.44,
            })
        );
    }

    #[test]
    fn parses_binary_temperature_update() {
        let pkt = parse_packet(&[0x41, 0x09, 0xF6, 0x0A, 0x73, 0x08, 0xFC, 0x0B, 0x8C]);
        assert_eq!(
            pkt,
            Some(FrozenPacket::Temperatures(FrozenTemperatures {
                left_c: 25.50,
                right_c: 26.75,
                heatsink_c: 29.56,
                hub_ambient_c: Some(23.00),
            }))
        );
        // Live Pod 4 14-byte 0xC1 capture: c1 00 01 0808 02 11f8 03 1187 04 0bc4
        let pod4_c1 = parse_packet(&[
            0xC1, 0x00, 0x01, 0x08, 0x08, 0x02, 0x11, 0xF8, 0x03, 0x11, 0x87, 0x04, 0x0B, 0xC4,
        ]);
        assert_eq!(
            pod4_c1,
            Some(FrozenPacket::Temperatures(FrozenTemperatures {
                left_c: 20.56,
                right_c: 46.00,
                heatsink_c: 44.87,
                hub_ambient_c: Some(30.12),
            }))
        );
        // 0x44 set_pid_mode frames
        let fast = set_pid_mode(true);
        let normal = set_pid_mode(false);
        assert_ne!(fast, normal);
        assert!(fast.windows(5).any(|w| w == [0x44, 0x00, 0x00, 0x00, 0x08]));
        assert!(normal.windows(5).any(|w| w == [0x44, 0x00, 0x00, 0x00, 0x00]));
    }
}
