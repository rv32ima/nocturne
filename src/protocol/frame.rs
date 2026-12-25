//! Eight Sleep Pod USART wire framing (`0x7E` + len + payload + BE CRC16-CCITT).
//! Compatible with Pod 3/4/5 Frozen and Sensor STM32 MCUs.
//! SPDX-License-Identifier: GPL-3.0-only

pub const FRAME_START: u8 = 0x7E;
const CRC_INIT: u16 = 0x1D0F;
const CRC_POLY: u16 = 0x1021;
const MAX_INCOMPLETE_BYTES: usize = 4096;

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

/// CRC16-CCITT (poly `0x1021`, init `0x1D0F`) computed over the payload bytes only.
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

/// Encode a payload into `[0x7E, len, payload..., crc_hi, crc_lo]`.
pub fn encode_frame(payload: &[u8]) -> Vec<u8> {
    assert!(
        payload.len() <= u8::MAX as usize,
        "USART frame payload exceeds 255 bytes"
    );
    let crc = crc_ccitt(payload);
    let mut out = Vec::with_capacity(payload.len() + 4);
    out.push(FRAME_START);
    out.push(payload.len() as u8);
    out.extend_from_slice(payload);
    out.extend_from_slice(&crc.to_be_bytes());
    out
}

/// Streaming frame deframer that handles partial reads, garbage prefixes, and CRC resync.
#[derive(Debug, Default)]
pub struct FrameDecoder {
    buf: Vec<u8>,
}

impl FrameDecoder {
    pub fn new() -> Self {
        Self {
            buf: Vec::with_capacity(512),
        }
    }

    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// Pop the next CRC-verified payload, or `None` if more bytes are needed.
    pub fn next_payload(&mut self) -> Option<Vec<u8>> {
        loop {
            let start = match self.buf.iter().position(|&b| b == FRAME_START) {
                Some(i) => i,
                None => {
                    self.buf.clear();
                    return None;
                }
            };
            if start > 0 {
                self.buf.drain(..start);
            }
            if self.buf.len() < 4 {
                return None;
            }
            let plen = self.buf[1] as usize;
            let total = 2 + plen + 2;
            if self.buf.len() < total {
                if self.buf.len() > MAX_INCOMPLETE_BYTES {
                    self.buf.remove(0);
                    continue;
                }
                return None;
            }
            let payload = &self.buf[2..2 + plen];
            let crc_rx = u16::from_be_bytes([self.buf[2 + plen], self.buf[2 + plen + 1]]);
            if crc_ccitt(payload) != crc_rx {
                // False 0x7E sync byte — advance by 1 and resync.
                self.buf.remove(0);
                continue;
            }
            let out = payload.to_vec();
            self.buf.drain(..total);
            return Some(out);
        }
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
