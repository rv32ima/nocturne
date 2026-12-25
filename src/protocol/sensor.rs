//! Sensor MCU (piezo BCG, capacitance presence, vibration alarms, cover taps) USART protocol.
//! SPDX-License-Identifier: GPL-3.0-only

use crate::config::{AlarmPattern, Side};
use crate::protocol::frame::encode_frame;
use crate::protocol::frozen::McuMode;

pub const PIEZO35_HEADER_LEN: usize = 14;

pub fn ping() -> Vec<u8> {
    encode_frame(&[0x01])
}

pub fn get_hardware_info() -> Vec<u8> {
    encode_frame(&[0x02])
}

pub fn jump_to_firmware() -> Vec<u8> {
    encode_frame(&[0x10])
}

/// Periodic bed temperature probe (`0x2F, 0xFF`) sent by `frankenfirmware` (`0xec6d0`) on Pod 4/5 G0.
pub fn probe_temperature() -> Vec<u8> {
    encode_frame(&[0x2F, 0xFF])
}

pub fn enable_vibration() -> Vec<u8> {
    encode_frame(&[0x2E])
}

pub fn set_piezo_gain(left: u16, right: u16) -> Vec<u8> {
    encode_frame(&[
        0x2B,
        (left >> 8) as u8,
        left as u8,
        (right >> 8) as u8,
        right as u8,
    ])
}

pub fn enable_piezo() -> Vec<u8> {
    encode_frame(&[0x28])
}

pub fn set_piezo_freq(freq_hz: u32) -> Vec<u8> {
    let b = freq_hz.to_be_bytes();
    encode_frame(&[0x21, b[0], b[1], b[2], b[3]])
}

pub fn set_alarm(side: Side, intensity_pct: u8, pattern: AlarmPattern, duration_secs: u32) -> Vec<u8> {
    let d = duration_secs.to_be_bytes();
    encode_frame(&[
        0x2C,
        side.wire_byte(),
        intensity_pct.min(100),
        pattern.wire_byte(),
        d[0],
        d[1],
        d[2],
        d[3],
    ])
}

pub fn cancel_alarm(side: Side) -> Vec<u8> {
    set_alarm(side, 0, AlarmPattern::Double, 0)
}

/// Stock Pod 4 native cover-tap haptic feedback (opcode `0x40`, zero ramp, 125ms on/125ms off).
pub fn tap_feedback(side: Side, taps: u8) -> Vec<u8> {
    let count = taps.clamp(1, 4);
    encode_frame(&[0x40, side.wire_byte(), 30, count.max(2), count])
}

/// Instant zero-ramp haptic pulse via opcode `0x40` (unlike `0x2C` wake alarm, which has a 2.5s
/// silent ramp-in before its first motor pulse).
pub fn haptic_pulse(side: Side, intensity_pct: u8, pulses: u8) -> Vec<u8> {
    let count = pulses.clamp(1, 5);
    encode_frame(&[0x40, side.wire_byte(), intensity_pct.clamp(15, 100), 3, count])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapacitanceZones {
    pub sequence: u32,
    /// Six zones ordered left-to-right across the mattress cover.
    pub zones: [u16; 6],
}

#[derive(Debug, Clone, PartialEq)]
pub struct PiezoBatch {
    pub tag: u8,
    pub timestamp_ms: u32,
    pub nominal_freq_hz: u32,
    pub left: Vec<f64>,
    pub right: Vec<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AmbientReading {
    pub temp_c: f32,
    pub humidity_pct: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CoverTap {
    pub side: Side,
    pub count: u8,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SensorPacket {
    Pong(McuMode),
    HardwareInfo(Vec<u8>),
    JumpAck,
    VibrationEnabled,
    PiezoGainAck(u16, u16),
    PiezoEnabled,
    PiezoFreqAck(u32),
    AlarmAck(u8),
    ProbeTempAck,
    Capacitance(CapacitanceZones),
    Piezo(PiezoBatch),
    Tap(CoverTap),
    Message {
        raw: String,
        ambient: Option<AmbientReading>,
        tap: Option<CoverTap>,
    },
    Unknown(u8),
}

pub fn parse_packet(payload: &[u8]) -> Option<SensorPacket> {
    let &tag = payload.first()?;
    match tag {
        0x81 => {
            let mode_byte = payload.get(2).copied().or_else(|| payload.get(1).copied());
            match mode_byte {
                Some(0x46) => Some(SensorPacket::Pong(McuMode::Firmware)),
                Some(0x42) => Some(SensorPacket::Pong(McuMode::Bootloader)),
                _ => Some(SensorPacket::Unknown(tag)),
            }
        }
        0x82 => Some(SensorPacket::HardwareInfo(payload[1..].to_vec())),
        0x90 => Some(SensorPacket::JumpAck),
        0xAE => Some(SensorPacket::VibrationEnabled),
        0xAF => Some(SensorPacket::ProbeTempAck),
        0xAB if payload.len() >= 5 => Some(SensorPacket::PiezoGainAck(
            u16::from_be_bytes([payload[1], payload[2]]),
            u16::from_be_bytes([payload[3], payload[4]]),
        )),
        0xA8 => Some(SensorPacket::PiezoEnabled),
        0xA1 if payload.len() >= 5 => Some(SensorPacket::PiezoFreqAck(u32::from_be_bytes([
            payload[1], payload[2], payload[3], payload[4],
        ]))),
        0xAC if payload.len() >= 2 => Some(SensorPacket::AlarmAck(payload[1])),
        0x33 => parse_capacitance(payload).map(SensorPacket::Capacitance),
        0x32 => parse_piezo32(payload).map(SensorPacket::Piezo),
        0x35 => parse_piezo35(payload).map(SensorPacket::Piezo),
        0x36 if payload.len() >= 3 => {
            let side = Side::from_wire(payload[1])?;
            let count = payload[2].clamp(1, 5);
            Some(SensorPacket::Tap(CoverTap { side, count }))
        }
        0x07 if payload.len() >= 3 => {
            let raw = std::str::from_utf8(&payload[2..])
                .ok()?
                .trim_end_matches('\0')
                .trim()
                .to_string();
            let ambient = parse_ambient(&raw);
            let tap = parse_tap_text(&raw);
            Some(SensorPacket::Message { raw, ambient, tap })
        }
        other => Some(SensorPacket::Unknown(other)),
    }
}

fn parse_capacitance(payload: &[u8]) -> Option<CapacitanceZones> {
    if payload.len() != 27 || payload[0] != 0x33 {
        return None;
    }
    let ok = payload[9] == 0
        && payload[12] == 1
        && payload[15] == 2
        && payload[18] == 3
        && payload[21] == 4
        && payload[24] == 5;
    if !ok {
        return None;
    }
    Some(CapacitanceZones {
        sequence: u32::from_be_bytes([payload[1], payload[2], payload[3], payload[4]]),
        zones: [
            u16::from_be_bytes([payload[10], payload[11]]),
            u16::from_be_bytes([payload[13], payload[14]]),
            u16::from_be_bytes([payload[16], payload[17]]),
            u16::from_be_bytes([payload[19], payload[20]]),
            u16::from_be_bytes([payload[22], payload[23]]),
            u16::from_be_bytes([payload[25], payload[26]]),
        ],
    })
}

fn parse_piezo32(payload: &[u8]) -> Option<PiezoBatch> {
    if payload.len() < 18 || payload[0] != 0x32 {
        return None;
    }
    let freq = u32::from_be_bytes([payload[2], payload[3], payload[4], payload[5]]);
    let seq = u32::from_be_bytes([payload[6], payload[7], payload[8], payload[9]]);
    let n = (payload.len() - 14) / 4;
    let mut left = Vec::with_capacity(n);
    let mut right = Vec::with_capacity(n);
    for i in 0..n {
        let base = 14 + i * 4;
        left.push(f64::from(u16::from_be_bytes([payload[base], payload[base + 1]])));
        right.push(f64::from(u16::from_be_bytes([payload[base + 2], payload[base + 3]])));
    }
    Some(PiezoBatch {
        tag: 0x32,
        timestamp_ms: seq,
        nominal_freq_hz: if freq > 0 { freq } else { 1000 },
        left,
        right,
    })
}

/// Pod 4/5 piezo-dual frame (`0x35`), matching `frankenfirmware` (`0x10c250` / `0x10c2c0` / `0xdd420`):
/// Header (14 bytes): `[0x35, flags, freq_hz(u32 BE), timestamp_ms(u32 BE), gain(u32 BE)]`.
/// `mode = flags >> 6`:
/// - `0`: 4 signed `i32` BE channels per 16B group = `[right2, left2, right1, left1]`
/// - `1` or `2`: 2 signed `i32` BE channels per 8B group = `[right, left]`
fn parse_piezo35(payload: &[u8]) -> Option<PiezoBatch> {
    if payload.len() < PIEZO35_HEADER_LEN + 8 || payload[0] != 0x35 {
        return None;
    }
    let mode = payload[1] >> 6;
    let header_freq = u32::from_be_bytes([payload[2], payload[3], payload[4], payload[5]]);
    let timestamp_ms = u32::from_be_bytes([payload[6], payload[7], payload[8], payload[9]]);
    let body = &payload[PIEZO35_HEADER_LEN..];

    let read_i32 = |off: usize| -> f64 {
        f64::from(i32::from_be_bytes([
            body[off],
            body[off + 1],
            body[off + 2],
            body[off + 3],
        ]))
    };

    let (left, right) = if mode == 0 {
        let groups = body.len() / 16;
        if groups == 0 {
            return None;
        }
        let mut l = Vec::with_capacity(groups);
        let mut r = Vec::with_capacity(groups);
        for g in 0..groups {
            let base = g * 16;
            // [right2, left2, right1, left1] -> primary BCG channels are left1 (ch3) and right1 (ch2)
            r.push(read_i32(base + 8));
            l.push(read_i32(base + 12));
        }
        (l, r)
    } else {
        let groups = body.len() / 8;
        if groups == 0 {
            return None;
        }
        let mut l = Vec::with_capacity(groups);
        let mut r = Vec::with_capacity(groups);
        for g in 0..groups {
            let base = g * 8;
            r.push(read_i32(base));
            l.push(read_i32(base + 4));
        }
        (l, r)
    };

    Some(PiezoBatch {
        tag: 0x35,
        timestamp_ms,
        nominal_freq_hz: if (50..=2000).contains(&header_freq) {
            header_freq
        } else {
            200
        },
        left,
        right,
    })
}

pub fn parse_ambient(line: &str) -> Option<AmbientReading> {
    let idx = line.find("[ambient]")?;
    let sub = &line[idx + "[ambient]".len()..];
    let temp_c = parse_labeled_f32(sub, "temp")?;
    let humidity_pct = parse_labeled_f32(sub, "humidity")?;
    Some(AmbientReading {
        temp_c,
        humidity_pct,
    })
}

fn parse_labeled_f32(s: &str, label: &str) -> Option<f32> {
    let idx = s.find(label)?;
    let tail = s[idx + label.len()..].trim_start_matches(|c: char| c == ':' || c == '=' || c.is_whitespace());
    let end = tail
        .find(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-'))
        .unwrap_or(tail.len());
    tail[..end].parse().ok()
}

/// Parses lines like `FW: 20628 [lisR] dismissing alarm (2 taps)`.
pub fn parse_tap_text(line: &str) -> Option<CoverTap> {
    let pos_l = line.find("[lisL]");
    let pos_r = line.find("[lisR]");
    let (side, pos) = match (pos_l, pos_r) {
        (Some(l), Some(r)) => {
            if l <= r {
                (Side::Left, l)
            } else {
                (Side::Right, r)
            }
        }
        (Some(l), None) => (Side::Left, l),
        (None, Some(r)) => (Side::Right, r),
        (None, None) => return None,
    };
    let tail = &line[pos + 6..];
    let open = tail.find('(')?;
    let inner = tail[open + 1..].trim_start();
    let digits_end = inner
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(inner.len());
    if digits_end == 0 {
        return None;
    }
    let count: u8 = inner[..digits_end].parse().ok()?;
    let after = inner[digits_end..].trim_start().to_ascii_lowercase();
    if !(after.starts_with("tap)") || after.starts_with("taps)")) {
        return None;
    }
    if !(1..=5).contains(&count) {
        return None;
    }
    Some(CoverTap { side, count })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tap_and_ambient_messages() {
        assert_eq!(
            parse_tap_text("FW: 20628 [lisR] dismissing alarm (3 taps)"),
            Some(CoverTap {
                side: Side::Right,
                count: 3
            })
        );
        assert_eq!(
            parse_tap_text("FW: 123 [lisL] dismissing alarm (1 tap)"),
            Some(CoverTap {
                side: Side::Left,
                count: 1
            })
        );
        assert_eq!(
            parse_ambient("FW: [ambient] temp 21.45 humidity 48.20"),
            Some(AmbientReading {
                temp_c: 21.45,
                humidity_pct: 48.20
            })
        );
    }

    #[test]
    fn parses_capacitance_zones() {
        let mut p = [0u8; 27];
        p[0] = 0x33;
        p[1..5].copy_from_slice(&42u32.to_be_bytes());
        for z in 0..6u8 {
            let off = 9 + (z as usize) * 3;
            p[off] = z;
            p[off + 1..off + 3].copy_from_slice(&(1000u16 + u16::from(z) * 10).to_be_bytes());
        }
        let parsed = parse_capacitance(&p).unwrap();
        assert_eq!(parsed.sequence, 42);
        assert_eq!(parsed.zones, [1000, 1010, 1020, 1030, 1040, 1050]);
    }

    #[test]
    fn parses_pod4_piezo35_header_and_channels() {
        let mut p = Vec::new();
        p.push(0x35);
        p.push(0x00); // mode 0: 4 channels [right2, left2, right1, left1]
        p.extend_from_slice(&500u32.to_be_bytes()); // freq_hz
        p.extend_from_slice(&123_456u32.to_be_bytes()); // timestamp_ms
        p.extend_from_slice(&400u32.to_be_bytes()); // gain
        // Group 0: right2=1, left2=2, right1=-50000, left1=123456
        p.extend_from_slice(&1i32.to_be_bytes());
        p.extend_from_slice(&2i32.to_be_bytes());
        p.extend_from_slice(&(-50_000i32).to_be_bytes());
        p.extend_from_slice(&123_456i32.to_be_bytes());

        let parsed = parse_piezo35(&p).unwrap();
        assert_eq!(parsed.nominal_freq_hz, 500);
        assert_eq!(parsed.timestamp_ms, 123_456);
        assert_eq!(parsed.left, vec![123_456.0]);
        assert_eq!(parsed.right, vec![-50_000.0]);
    }
}
