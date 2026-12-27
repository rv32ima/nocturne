//! Electrical-level bit-banged 1-Wire bus monitor for STM32 GPIO pins (e.g. `PB15`).
//!
//! Tracks exact CPU cycle timestamps of open-drain pin low/release transitions to emulate
//! Dallas/Maxim 1-Wire reset pulses (`>= 200 µs`), presence pulses (`15..160 µs`), write-0/write-1
//! slots, and read-bit slots, delegating protocol logic to independent [`Ds18b20Sensor`] structs.
//!
//! SPDX-License-Identifier: GPL-3.0-only

use crate::emu::devices::{Ds18b20Sensor, ThermalPlant};

const CYCLES_PER_US: u64 = 48; // 48 MHz STM32F0 HCLK

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OwProto {
    Idle,
    WaitRomCmd,
    MatchRom(usize),
    WaitFnCmd,
    ReadScratchpad { byte_idx: usize, bit_idx: u8 },
}

/// Pure electrical-level bit-banged 1-Wire controller hosting independent [`Ds18b20Sensor`] chips.
pub struct BitBangOneWire {
    pub sensors: Vec<Ds18b20Sensor>,
    proto: OwProto,
    bit_pos: u8,
    cur_byte: u8,
    match_buf: [u8; 8],
    selected: Option<usize>,
    read_sp: [u8; 9],

    // Electrical open-drain pin state
    master_low: bool,
    low_started_cycle: u64,
    /// When `Some((start, end))`, the slave device pulls the 1-Wire line LOW during `[start, end)`.
    slave_drive_low: Option<(u64, u64)>,
    pub resets_seen: u32,
    pub reads_completed: u32,
}

impl Default for BitBangOneWire {
    fn default() -> Self {
        Self::new()
    }
}

impl BitBangOneWire {
    pub fn new() -> Self {
        Self {
            sensors: Vec::new(),
            proto: OwProto::Idle,
            bit_pos: 0,
            cur_byte: 0,
            match_buf: [0; 8],
            selected: None,
            read_sp: [0; 9],
            master_low: false,
            low_started_cycle: 0,
            slave_drive_low: None,
            resets_seen: 0,
            reads_completed: 0,
        }
    }

    pub fn attach(&mut self, sensor: Ds18b20Sensor) {
        self.sensors.push(sensor);
    }

    /// Update electrical state when master changes GPIO mode or output level on the 1-Wire pin.
    /// `master_drives_low` is true when GPIO pin is configured as output (`MODER == 1`) AND `ODR == 0`.
    pub fn on_pin_change(&mut self, plant: &ThermalPlant, master_drives_low: bool, now_cycle: u64) {
        if master_drives_low == self.master_low {
            return;
        }
        if master_drives_low {
            // Falling edge: master initiates reset, write slot, or read slot
            self.master_low = true;
            self.low_started_cycle = now_cycle;
            // In ReadScratchpad mode, prepare slave output bit immediately on falling edge
            // so if the bit is 0, the bus stays pulled low for ~35 µs after the master releases!
            if let OwProto::ReadScratchpad {
                mut byte_idx,
                mut bit_idx,
            } = self.proto
            {
                let out_bit = if byte_idx < 9 {
                    (self.read_sp[byte_idx] >> bit_idx) & 1
                } else {
                    1
                };
                if out_bit == 0 {
                    self.slave_drive_low = Some((now_cycle, now_cycle + 35 * CYCLES_PER_US));
                } else {
                    self.slave_drive_low = None;
                }
                bit_idx += 1;
                if bit_idx >= 8 {
                    bit_idx = 0;
                    byte_idx += 1;
                    if byte_idx == 9 {
                        self.reads_completed += 1;
                    }
                }
                self.proto = OwProto::ReadScratchpad { byte_idx, bit_idx };
            }
        } else {
            // Rising edge: master released bus (switched to input or drove high)
            self.master_low = false;
            let low_us = now_cycle.saturating_sub(self.low_started_cycle) / CYCLES_PER_US;
            if low_us >= 200 {
                // 1-Wire Reset Pulse (~480 µs): respond with Presence Pulse (low 15..160 µs after release)
                self.resets_seen += 1;
                self.proto = OwProto::WaitRomCmd;
                self.bit_pos = 0;
                self.cur_byte = 0;
                self.selected = None;
                if !self.sensors.is_empty() {
                    self.slave_drive_low = Some((
                        now_cycle + 15 * CYCLES_PER_US,
                        now_cycle + 150 * CYCLES_PER_US,
                    ));
                }
            } else if !matches!(self.proto, OwProto::ReadScratchpad { .. } | OwProto::Idle) {
                // Write bit slot: low >= 25 µs = 0, low < 25 µs = 1
                let bit = if low_us >= 25 { 0u8 } else { 1u8 };
                self.cur_byte |= bit << self.bit_pos;
                self.bit_pos += 1;
                if self.bit_pos == 8 {
                    let b = self.cur_byte;
                    self.cur_byte = 0;
                    self.bit_pos = 0;
                    self.on_byte(plant, b);
                }
            }
        }
    }

    /// Sample electrical bus level (`true` = HIGH via pull-up, `false` = LOW driven by master or slave).
    pub fn sample_line_high(&mut self, now_cycle: u64) -> bool {
        if self.master_low {
            return false;
        }
        if let Some((start, end)) = self.slave_drive_low {
            if now_cycle >= end {
                self.slave_drive_low = None;
            } else if now_cycle >= start {
                return false;
            }
        }
        true
    }

    fn on_byte(&mut self, plant: &ThermalPlant, byte: u8) {
        match self.proto {
            OwProto::WaitRomCmd => match byte {
                0x55 => self.proto = OwProto::MatchRom(0), // MATCH ROM
                0xCC => {
                    self.selected = None;
                    self.proto = OwProto::WaitFnCmd;
                }
                _ => self.proto = OwProto::Idle,
            },
            OwProto::MatchRom(idx) => {
                self.match_buf[idx] = byte;
                if idx + 1 >= 8 {
                    self.selected = self
                        .sensors
                        .iter()
                        .position(|s| s.rom_id == self.match_buf);
                    self.proto = OwProto::WaitFnCmd;
                } else {
                    self.proto = OwProto::MatchRom(idx + 1);
                }
            }
            OwProto::WaitFnCmd => match byte {
                0x44 => {
                    match self.selected {
                        Some(i) => self.sensors[i].convert_t(plant),
                        None => {
                            for s in &mut self.sensors {
                                s.convert_t(plant);
                            }
                        }
                    }
                    self.proto = OwProto::Idle;
                }
                0xBE => {
                    let idx = self.selected.unwrap_or(0);
                    self.read_sp = self
                        .sensors
                        .get(idx)
                        .map(|s| s.scratchpad())
                        .unwrap_or([0xFF; 9]);
                    self.proto = OwProto::ReadScratchpad {
                        byte_idx: 0,
                        bit_idx: 0,
                    };
                }
                _ => self.proto = OwProto::Idle,
            },
            OwProto::Idle | OwProto::ReadScratchpad { .. } => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::emu::devices::{crc8_maxim, ds18b20_rom_id, TempChannel, ThermalPlant};

    #[test]
    fn bitbang_onewire_reads_ds18b20_scratchpad_with_valid_crc() {
        let plant = ThermalPlant {
            heatsink_c: 37.25,
            ..ThermalPlant::default()
        };
        let rom = ds18b20_rom_id(0x03);
        let mut ow = BitBangOneWire::new();
        ow.attach(Ds18b20Sensor::new("hs", rom, TempChannel::Heatsink, &plant));

        fn write_byte(ow: &mut BitBangOneWire, plant: &ThermalPlant, cyc: &mut u64, b: u8) {
            for bit in 0..8 {
                ow.on_pin_change(plant, true, *cyc);
                *cyc += if ((b >> bit) & 1) != 0 {
                    5 * CYCLES_PER_US
                } else {
                    60 * CYCLES_PER_US
                };
                ow.on_pin_change(plant, false, *cyc);
                *cyc += 10 * CYCLES_PER_US;
            }
        }

        let mut cyc = 1000u64;

        // Reset + verify presence pulse
        ow.on_pin_change(&plant, true, cyc);
        cyc += 480 * CYCLES_PER_US;
        ow.on_pin_change(&plant, false, cyc);
        cyc += 60 * CYCLES_PER_US;
        assert!(!ow.sample_line_high(cyc), "expected presence pulse LOW");
        cyc += 200 * CYCLES_PER_US;
        assert!(ow.sample_line_high(cyc), "expected bus released HIGH");

        // MATCH ROM + READ SCRATCHPAD
        write_byte(&mut ow, &plant, &mut cyc, 0x55);
        for b in rom {
            write_byte(&mut ow, &plant, &mut cyc, b);
        }
        write_byte(&mut ow, &plant, &mut cyc, 0xBE);

        let mut sp = [0u8; 9];
        for byte in &mut sp {
            let mut v = 0u8;
            for bit in 0..8 {
                ow.on_pin_change(&plant, true, cyc);
                cyc += 3 * CYCLES_PER_US;
                ow.on_pin_change(&plant, false, cyc);
                cyc += 10 * CYCLES_PER_US;
                if ow.sample_line_high(cyc) {
                    v |= 1 << bit;
                }
                cyc += 55 * CYCLES_PER_US;
            }
            *byte = v;
        }
        assert_eq!(crc8_maxim(&sp[..8]), sp[8]);
        let temp_c = i16::from_le_bytes([sp[0], sp[1]]) as f32 / 16.0;
        assert!((temp_c - 37.25).abs() < 0.01, "got {temp_c}");
    }
}
