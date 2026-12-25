//! Eight Sleep Pod USART wire framing (`0x7E` + HDLC-escaped `[len, payload..., BE CRC16-CCITT]`).
//! Compatible with Pod 3/4/5 Frozen and Sensor STM32 MCUs (verified against `frankenfirmware`
//! and `firmware-sensor-g0.bbin`).
//! SPDX-License-Identifier: GPL-3.0-only

pub const FRAME_START: u8 = 0x7E;
pub const FRAME_ESCAPE: u8 = 0x7D;
pub const FRAME_ESCAPE_XOR: u8 = 0x20;
const CRC_INIT: u16 = 0x1D0F;
const CRC_POLY: u16 = 0x1021;
const MAX_FRAME_PAYLOAD: usize = 255;

const CRC_TABLE: [u16; 256] = {
    let mut table = [0u16; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = 0u16;
        let mut c = (i as u16) << 8;
        let mut j = 0;
        while j < 8 {
            if (crc ^ c) & 0x8000 != 0 {
                crc = (crc << 1) ^ CRC_POLY;
            } else {
                crc <<= 1;
            }
            c <<= 1;
            j += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

/// CRC16-CCITT (poly `0x1021`, init `0x1D0F`) computed over the unescaped payload bytes only.
pub const fn crc_ccitt(payload: &[u8]) -> u16 {
    let mut crc = CRC_INIT;
    let mut i = 0;
    while i < payload.len() {
        let idx = ((crc >> 8) ^ (payload[i] as u16)) & 0x00FF;
        crc = (crc << 8) ^ CRC_TABLE[idx as usize];
        i += 1;
    }
    crc
}

#[inline]
fn push_escaped(out: &mut Vec<u8>, b: u8) {
    if b == FRAME_START || b == FRAME_ESCAPE {
        out.push(FRAME_ESCAPE);
        out.push(b ^ FRAME_ESCAPE_XOR);
    } else {
        out.push(b);
    }
}

/// Encode a payload into `0x7E` followed by HDLC-escaped `[len, payload..., crc_hi, crc_lo]`.
pub fn encode_frame(payload: &[u8]) -> Vec<u8> {
    assert!(
        payload.len() <= MAX_FRAME_PAYLOAD,
        "USART frame payload exceeds 255 bytes"
    );
    let crc = crc_ccitt(payload);
    let crc_bytes = crc.to_be_bytes();
    let mut out = Vec::with_capacity(payload.len() + 8);
    out.push(FRAME_START);
    push_escaped(&mut out, payload.len() as u8);
    for &b in payload {
        push_escaped(&mut out, b);
    }
    push_escaped(&mut out, crc_bytes[0]);
    push_escaped(&mut out, crc_bytes[1]);
    out
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum RxState {
    #[default]
    Idle,
    ExpectLen,
    Payload,
    CrcHi,
    CrcLo,
}

/// Streaming HDLC-unescaping frame deframer matching `frankenfirmware` (`0xcd410`/`0xcd674`)
/// and G0 sensor firmware (`0x08018fd2`/`0x080193d4`).
#[derive(Debug, Default)]
pub struct FrameDecoder {
    state: RxState,
    escaped: bool,
    expected_len: usize,
    payload: Vec<u8>,
    crc_hi: u8,
    ready: std::collections::VecDeque<Vec<u8>>,
}

impl FrameDecoder {
    pub fn new() -> Self {
        Self {
            state: RxState::Idle,
            escaped: false,
            expected_len: 0,
            payload: Vec::with_capacity(256),
            crc_hi: 0,
            ready: std::collections::VecDeque::new(),
        }
    }

    pub fn push(&mut self, bytes: &[u8]) {
        for &raw in bytes {
            if !self.escaped {
                if raw == FRAME_ESCAPE {
                    self.escaped = true;
                    continue;
                }
                if raw == FRAME_START {
                    self.state = RxState::ExpectLen;
                    self.expected_len = 0;
                    self.payload.clear();
                    continue;
                }
            }
            let b = if self.escaped {
                self.escaped = false;
                raw ^ FRAME_ESCAPE_XOR
            } else {
                raw
            };

            match self.state {
                RxState::Idle => {}
                RxState::ExpectLen => {
                    self.expected_len = b as usize;
                    self.payload.clear();
                    if self.expected_len == 0 {
                        self.state = RxState::Idle;
                    } else {
                        self.state = RxState::Payload;
                    }
                }
                RxState::Payload => {
                    self.payload.push(b);
                    if self.payload.len() == self.expected_len {
                        self.state = RxState::CrcHi;
                    }
                }
                RxState::CrcHi => {
                    self.crc_hi = b;
                    self.state = RxState::CrcLo;
                }
                RxState::CrcLo => {
                    let crc_rx = u16::from_be_bytes([self.crc_hi, b]);
                    if crc_ccitt(&self.payload) == crc_rx {
                        self.ready.push_back(std::mem::take(&mut self.payload));
                    } else {
                        self.payload.clear();
                    }
                    self.state = RxState::Idle;
                }
            }
        }
    }

    /// Pop the next CRC-verified payload, or `None` if more bytes are needed.
    pub fn next_payload(&mut self) -> Option<Vec<u8>> {
        self.ready.pop_front()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_hardware_vectors_match() {
        assert_eq!(encode_frame(&[0x52]), vec![0x7E, 0x01, 0x52, 0xB6, 0x2B]);
        assert_eq!(encode_frame(&[0x01]), vec![0x7E, 0x01, 0x01, 0xDC, 0xBD]);
        assert_eq!(encode_frame(&[0x10]), vec![0x7E, 0x01, 0x10, 0xDE, 0xAD]);
        assert_eq!(encode_frame(&[0x02]), vec![0x7E, 0x01, 0x02, 0xEC, 0xDE]);
        assert_eq!(
            encode_frame(&[0x40, 0x00, 0x01, 0x0E, 0x10]),
            vec![0x7E, 0x05, 0x40, 0x00, 0x01, 0x0E, 0x10, 0xE6, 0xA8]
        );
    }

    #[test]
    fn hdlc_byte_stuffing_roundtrips() {
        let tricky = vec![0x35, 0x7E, 0x7D, 0x5E, 0x5D, 0x00, 0xFF];
        let encoded = encode_frame(&tricky);
        // After leading 0x7E, no raw 0x7E may appear on the wire.
        assert!(!encoded[1..].contains(&0x7E));
        let mut dec = FrameDecoder::new();
        for chunk in encoded.chunks(2) {
            dec.push(chunk);
        }
        assert_eq!(dec.next_payload(), Some(tricky));
        assert_eq!(dec.next_payload(), None);
    }

    #[test]
    fn decoder_recovers_from_garbage_and_false_sync() {
        let mut dec = FrameDecoder::new();
        let f1 = encode_frame(&[0x52]);
        let f2 = encode_frame(&[0x40, 0x00, 0x01, 0x0E, 0x10]);
        dec.push(&[0x00, 0xFF, 0x7E, 0x02, 0xAA, 0xBB, 0x00, 0x00]);
        dec.push(&f1[..3]);
        assert_eq!(dec.next_payload(), None);
        dec.push(&f1[3..]);
        dec.push(&f2);
        assert_eq!(dec.next_payload(), Some(vec![0x52]));
        assert_eq!(
            dec.next_payload(),
            Some(vec![0x40, 0x00, 0x01, 0x0E, 0x10])
        );
        assert_eq!(dec.next_payload(), None);
    }
}
