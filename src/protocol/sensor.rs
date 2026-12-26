//! Sensor MCU (piezo BCG, capacitance presence, vibration alarms, cover taps) USART protocol.
//! SPDX-License-Identifier: GPL-3.0-only

use crate::config::{AlarmPattern, Side};
use crate::protocol::frame::encode_frame;
use crate::protocol::frozen::McuMode;

pub const PIEZO34_HEADER_LEN: usize = 14;
pub const PIEZO35_HEADER_LEN: usize = 16;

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
        0xAB if payload.len() >= 6 => Some(SensorPacket::PiezoGainAck(
            u16::from_be_bytes([payload[2], payload[3]]),
            u16::from_be_bytes([payload[4], payload[5]]),
        )),
        0xAB if payload.len() >= 5 => Some(SensorPacket::PiezoGainAck(
            u16::from_be_bytes([payload[1], payload[2]]),
            u16::from_be_bytes([payload[3], payload[4]]),
        )),
        0xA8 => Some(SensorPacket::PiezoEnabled),
        0xA1 if payload.len() >= 5 => Some(SensorPacket::PiezoFreqAck(u32::from_be_bytes([
            payload[1], payload[2], payload[3], payload[4],
        ]))),
        0xA1 if payload.len() >= 2 && payload[1] == 0 => Some(SensorPacket::PiezoFreqAck(0)),
        0xAC if payload.len() >= 2 => Some(SensorPacket::AlarmAck(payload[1])),
        0x33 => parse_capacitance(payload).map(SensorPacket::Capacitance),
        0x32 => parse_piezo32(payload).map(SensorPacket::Piezo),
        0x34 => parse_piezo34(payload).map(SensorPacket::Piezo),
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

/// Pod 4/5 true `piezo-dual` BCG frame (`0x34`), verified via live asymmetric gain (`0x2B`)
/// probe on Pod 4 G0:
/// Header (14 bytes): `[0x34, adc(0x41='A' ADS131M02), freq_hz(u32 BE), timestamp_ms(u32 BE), gain(u32 BE)]`.
/// Body: N × 8-byte pairs of signed 24-bit `i32` BE = `[right, left]` at native `freq_hz` (500 Hz).
/// Occasional `i32::MAX` (`0x7FFFFFFF`) dropped-sample sentinels are replaced with the previous
/// valid sample so they never inject spikes into downstream BCG filters.
fn parse_piezo34(payload: &[u8]) -> Option<PiezoBatch> {
    if payload.len() < PIEZO34_HEADER_LEN + 8 || payload[0] != 0x34 {
        return None;
    }
    let header_freq = u32::from_be_bytes([payload[2], payload[3], payload[4], payload[5]]);
    let timestamp_ms = u32::from_be_bytes([payload[6], payload[7], payload[8], payload[9]]);
    let body = &payload[PIEZO34_HEADER_LEN..];
    let pairs = body.len() / 8;
    if pairs == 0 {
        return None;
    }

    let mut left = Vec::with_capacity(pairs);
    let mut right = Vec::with_capacity(pairs);
    let mut last_r = 0.0f64;
    let mut last_l = 0.0f64;
    let mut have_r = false;
    let mut have_l = false;
    for p in 0..pairs {
        let base = p * 8;
        let rv = i32::from_be_bytes([body[base], body[base + 1], body[base + 2], body[base + 3]]);
        let lv = i32::from_be_bytes([
            body[base + 4],
            body[base + 5],
            body[base + 6],
            body[base + 7],
        ]);
        let r_f = if rv == i32::MAX || rv == i32::MIN {
            if have_r { last_r } else { continue }
        } else {
            last_r = f64::from(rv);
            have_r = true;
            last_r
        };
        let l_f = if lv == i32::MAX || lv == i32::MIN {
            if have_l { last_l } else { continue }
        } else {
            last_l = f64::from(lv);
            have_l = true;
            last_l
        };
        right.push(r_f);
        left.push(l_f);
    }
    if left.is_empty() {
        return None;
    }

    Some(PiezoBatch {
        tag: 0x34,
        timestamp_ms,
        nominal_freq_hz: if (50..=2000).contains(&header_freq) {
            header_freq
        } else {
            500
        },
        left,
        right,
    })
}

/// Pod 4/5 `lps` barometric pressure frame (`0x35`), verified against live Pod 4 G0 captures:
/// Header (16 bytes): `[0x35, version(0x02), 6B reserved/flags, freq_hz(u32 BE), timestamp_ms(u32 BE)]`.
/// Body: N × 16-byte groups of 4 signed `i32` BE channels = `[right2, left2, right1, left1]`.
/// `right2`/`left2` sit near `0x7FFF` on single-piezo-per-side covers; `right1` (`ch2`) and
/// `left1` (`ch3`) carry the live 24-bit signed ADS131M04 BCG waveforms.
fn parse_piezo35(payload: &[u8]) -> Option<PiezoBatch> {
    if payload.len() < PIEZO35_HEADER_LEN + 16 || payload[0] != 0x35 {
        return None;
    }
    let header_freq = u32::from_be_bytes([payload[8], payload[9], payload[10], payload[11]]);
    let timestamp_ms = u32::from_be_bytes([payload[12], payload[13], payload[14], payload[15]]);
    let body = &payload[PIEZO35_HEADER_LEN..];
    let groups = body.len() / 16;
    if groups == 0 {
        return None;
    }

    let read_i32 = |off: usize| -> f64 {
        f64::from(i32::from_be_bytes([
            body[off],
            body[off + 1],
            body[off + 2],
            body[off + 3],
        ]))
    };

    let mut left = Vec::with_capacity(groups);
    let mut right = Vec::with_capacity(groups);
    for g in 0..groups {
        let base = g * 16;
        // [right2, left2, right1, left1] -> primary BCG channels are right1 (ch2) and left1 (ch3)
        right.push(read_i32(base + 8));
        left.push(read_i32(base + 12));
    }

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
        // Real Pod 4 G0 0x35 frame header + 1 sample group
        let mut p = Vec::new();
        p.extend_from_slice(&[0x35, 0x02, 0, 0, 0, 0, 0, 0]);
        p.extend_from_slice(&200u32.to_be_bytes()); // freq_hz
        p.extend_from_slice(&2_215_478u32.to_be_bytes()); // timestamp_ms
        // Group 0: right2=32766, left2=32767, right1=2_188_507, left1=1_103_863
        p.extend_from_slice(&32_766i32.to_be_bytes());
        p.extend_from_slice(&32_767i32.to_be_bytes());
        p.extend_from_slice(&2_188_507i32.to_be_bytes());
        p.extend_from_slice(&1_103_863i32.to_be_bytes());

        let parsed = parse_piezo35(&p).unwrap();
        assert_eq!(parsed.nominal_freq_hz, 200);
        assert_eq!(parsed.timestamp_ms, 2_215_478);
        assert_eq!(parsed.right, vec![2_188_507.0]);
        assert_eq!(parsed.left, vec![1_103_863.0]);
    }

    #[test]
    fn parses_pod4_piezo34_dual_500hz_and_acks() {
        // Real Pod 4 G0 0x34 piezo-dual header + 2 sample pairs (plus a sentinel)
        let mut p = Vec::new();
        p.extend_from_slice(&[0x34, 0x41]);
        p.extend_from_slice(&500u32.to_be_bytes());
        p.extend_from_slice(&36_630_519u32.to_be_bytes());
        p.extend_from_slice(&400u32.to_be_bytes());
        p.extend_from_slice(&(-495_033i32).to_be_bytes()); // right
        p.extend_from_slice(&(-451_798i32).to_be_bytes()); // left
        p.extend_from_slice(&i32::MAX.to_be_bytes()); // sentinel -> hold previous right
        p.extend_from_slice(&(-451_800i32).to_be_bytes()); // left

        let parsed = parse_piezo34(&p).unwrap();
        assert_eq!(parsed.tag, 0x34);
        assert_eq!(parsed.nominal_freq_hz, 500);
        assert_eq!(parsed.timestamp_ms, 36_630_519);
        assert_eq!(parsed.right, vec![-495_033.0, -495_033.0]);
        assert_eq!(parsed.left, vec![-451_798.0, -451_800.0]);

        // Pod 4 6-byte 0xAB gain ack + 2-byte 0xA1 freq ack
        match parse_packet(&[0xAB, 0x00, 0x01, 0x90, 0x01, 0x90]) {
            Some(SensorPacket::PiezoGainAck(400, 400)) => {}
            other => panic!("unexpected gain ack: {other:?}"),
        }
        assert!(matches!(
            parse_packet(&[0xA1, 0x00]),
            Some(SensorPacket::PiezoFreqAck(0))
        ));
    }
}
