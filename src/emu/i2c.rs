//! Pure STM32F0 I2C v2 peripheral controller decoupled from attached slave devices.
//!
//! Devices are registered by 7-bit address via [`StmI2c::attach`] as boxed [`I2cDevice`] trait
//! objects. Transactions targeting unpopulated addresses properly assert `ISR.NACKF`, matching
//! real I2C bus probing behavior.
//!
//! SPDX-License-Identifier: GPL-3.0-only

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::emu::devices::{I2cDevice, ThermalPlant};

pub struct StmI2c {
    pub bus_num: u8,
    pub cr1: u32,
    pub cr2: u32,
    pub timingr: u32,
    pub isr: u32,
    active_addr: u8,
    active_read: bool,
    remaining: u8,
    autoend: bool,
    cur_tx_buf: Vec<u8>,
    rx_buf: VecDeque<u8>,
    devices: BTreeMap<u8, Box<dyn I2cDevice>>,
    /// Every `(bus_num, addr7, acked)` transaction seen for diagnostics & board discovery.
    pub seen_addrs: BTreeSet<(u8, u8, bool)>,
}

impl StmI2c {
    pub fn new(bus_num: u8) -> Self {
        Self {
            bus_num,
            cr1: 0,
            cr2: 0,
            timingr: 0,
            isr: 1, // TXE = 1
            active_addr: 0,
            active_read: false,
            remaining: 0,
            autoend: false,
            cur_tx_buf: Vec::new(),
            rx_buf: VecDeque::new(),
            devices: BTreeMap::new(),
            seen_addrs: BTreeSet::new(),
        }
    }

    pub fn attach(&mut self, addr7: u8, device: Box<dyn I2cDevice>) {
        self.devices.insert(addr7 & 0x7F, device);
    }

    pub fn read(&mut self, off: u32) -> u32 {
        match off {
            0x00 => self.cr1,
            0x04 => self.cr2,
            0x10 => self.timingr,
            0x18 => self.isr,
            0x24 => {
                let b = self.rx_buf.pop_front().unwrap_or(0);
                if self.remaining > 0 {
                    self.remaining -= 1;
                }
                if self.remaining == 0 {
                    self.isr &= !(1 << 2); // clear RXNE
                    if self.autoend {
                        self.isr |= 1 << 5; // STOPF
                        self.isr &= !(1 << 15); // clear BUSY
                    } else {
                        self.isr |= 1 << 6; // TC
                    }
                }
                b as u32
            }
            _ => 0,
        }
    }

    pub fn write(&mut self, plant: &mut ThermalPlant, off: u32, val: u32) {
        match off {
            0x00 => {
                self.cr1 = val;
                if (val & 1) == 0 {
                    self.isr = 1; // PE=0 resets peripheral flags
                    self.remaining = 0;
                    self.rx_buf.clear();
                    self.cur_tx_buf.clear();
                }
            }
            0x04 => {
                self.cr2 = val & !((1 << 13) | (1 << 14));
                let start = (val & (1 << 13)) != 0;
                let stop = (val & (1 << 14)) != 0;
                if start {
                    self.active_addr = ((val >> 1) & 0x7F) as u8;
                    self.active_read = (val & (1 << 10)) != 0;
                    self.remaining = ((val >> 16) & 0xFF) as u8;
                    self.autoend = (val & (1 << 25)) != 0;
                    self.isr &= !((1 << 4) | (1 << 5) | (1 << 6) | (1 << 7));

                    let present = self.devices.contains_key(&self.active_addr);
                    if !present {
                        self.seen_addrs.insert((self.bus_num, self.active_addr, false));
                        self.isr |= (1 << 4) | (1 << 5); // NACKF | STOPF
                        self.isr &= !((1 << 1) | (1 << 2) | (1 << 15));
                        self.remaining = 0;
                        return;
                    }

                    if self.remaining == 0 {
                        let ack = self
                            .devices
                            .get_mut(&self.active_addr)
                            .map(|d| d.write(plant, &[]))
                            .unwrap_or(false);
                        self.seen_addrs.insert((self.bus_num, self.active_addr, ack));
                        if !ack {
                            self.isr |= (1 << 4) | (1 << 5);
                        } else if self.autoend {
                            self.isr |= 1 << 5; // STOPF
                        } else {
                            self.isr |= 1 << 6; // TC
                        }
                    } else if self.active_read {
                        let mut buf = vec![0u8; self.remaining as usize];
                        let ack = self
                            .devices
                            .get_mut(&self.active_addr)
                            .map(|d| d.read(plant, &mut buf))
                            .unwrap_or(false);
                        self.seen_addrs.insert((self.bus_num, self.active_addr, ack));
                        if ack {
                            self.rx_buf = buf.into_iter().collect();
                            self.isr |= (1 << 2) | (1 << 15); // RXNE | BUSY
                            self.isr &= !(1 << 1);
                        } else {
                            self.isr |= (1 << 4) | (1 << 5);
                            self.remaining = 0;
                        }
                    } else {
                        self.seen_addrs.insert((self.bus_num, self.active_addr, true));
                        self.cur_tx_buf.clear();
                        self.isr |= (1 << 0) | (1 << 1) | (1 << 15); // TXE | TXIS | BUSY
                        self.isr &= !(1 << 2);
                    }
                }
                if stop {
                    self.isr |= 1 << 5; // STOPF
                    self.isr &= !((1 << 15) | (1 << 1) | (1 << 2) | (1 << 6));
                    self.remaining = 0;
                }
            }
            0x10 => self.timingr = val,
            0x1C => self.isr &= !val,
            0x28 => {
                self.cur_tx_buf.push((val & 0xFF) as u8);
                if self.remaining > 0 {
                    self.remaining -= 1;
                }
                if self.remaining == 0 {
                    let ack = self
                        .devices
                        .get_mut(&self.active_addr)
                        .map(|d| d.write(plant, &self.cur_tx_buf))
                        .unwrap_or(false);
                    self.isr &= !(1 << 1); // clear TXIS
                    if !ack {
                        self.isr |= (1 << 4) | (1 << 5);
                        self.isr &= !(1 << 15);
                    } else if self.autoend {
                        self.isr |= 1 << 5; // STOPF
                        self.isr &= !(1 << 15);
                    } else {
                        self.isr |= 1 << 6; // TC
                    }
                } else {
                    self.isr |= (1 << 0) | (1 << 1);
                }
            }
            _ => {}
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BbState {
    Idle,
    Addr,
    WriteData,
    ReadData,
}

/// Electrical-level open-drain bit-banged I2C bus monitor sharing [`I2cDevice`] slaves.
pub struct BitBangI2c {
    pub bus_num: u8,
    devices: BTreeMap<u8, Box<dyn I2cDevice>>,
    prev_scl: bool,
    prev_sda: bool,
    state: BbState,
    bit_idx: u8,
    shift: u8,
    active_addr: u8,
    acked: bool,
    tx_buf: Vec<u8>,
    rx_buf: VecDeque<u8>,
    cur_rx_byte: u8,
    slave_sda_low: bool,
    pub seen_addrs: BTreeSet<(u8, u8, bool)>,
}

impl BitBangI2c {
    pub fn new(bus_num: u8) -> Self {
        Self {
            bus_num,
            devices: BTreeMap::new(),
            prev_scl: true,
            prev_sda: true,
            state: BbState::Idle,
            bit_idx: 0,
            shift: 0,
            active_addr: 0,
            acked: false,
            tx_buf: Vec::new(),
            rx_buf: VecDeque::new(),
            cur_rx_byte: 0xFF,
            slave_sda_low: false,
            seen_addrs: BTreeSet::new(),
        }
    }

    pub fn attach(&mut self, addr7: u8, device: Box<dyn I2cDevice>) {
        self.devices.insert(addr7 & 0x7F, device);
    }

    /// Returns `false` if an attached slave device is currently pulling SDA LOW (ACK or 0-bit).
    pub fn slave_sda_high(&self) -> bool {
        !self.slave_sda_low
    }

    /// Update electrical `(master_scl_high, master_sda_high)` levels on GPIO changes.
    pub fn on_pins(&mut self, plant: &mut ThermalPlant, scl_hi: bool, sda_hi: bool) {
        let scl_rise = !self.prev_scl && scl_hi;
        let scl_fall = self.prev_scl && !scl_hi;
        let sda_fall = self.prev_sda && !sda_hi;
        let sda_rise = !self.prev_sda && sda_hi;

        // START / repeated START: SDA falls while SCL is HIGH
        if scl_hi && self.prev_scl && sda_fall {
            self.flush_pending_write(plant);
            self.state = BbState::Addr;
            self.bit_idx = 0;
            self.shift = 0;
            self.acked = false;
            self.slave_sda_low = false;
        } else if scl_hi && self.prev_scl && sda_rise {
            // STOP: SDA rises while SCL is HIGH
            self.flush_pending_write(plant);
            self.state = BbState::Idle;
            self.slave_sda_low = false;
        } else if scl_rise {
            match self.state {
                BbState::Addr => {
                    if self.bit_idx < 8 {
                        self.shift = (self.shift << 1) | u8::from(sda_hi);
                        self.bit_idx += 1;
                    } else {
                        // 9th clock sampled (ACK bit was already driven during preceding SCL-low)
                        self.bit_idx = 0;
                        if !self.acked {
                            self.state = BbState::Idle;
                        } else if (self.shift & 1) != 0 {
                            // Read transaction
                            let mut buf = [0u8; 16];
                            if let Some(dev) = self.devices.get_mut(&self.active_addr) {
                                dev.read(plant, &mut buf);
                            }
                            self.rx_buf = buf.into_iter().collect();
                            self.cur_rx_byte = self.rx_buf.pop_front().unwrap_or(0xFF);
                            self.state = BbState::ReadData;
                        } else {
                            self.tx_buf.clear();
                            self.state = BbState::WriteData;
                        }
                    }
                }
                BbState::WriteData => {
                    if self.bit_idx < 8 {
                        self.shift = (self.shift << 1) | u8::from(sda_hi);
                        self.bit_idx += 1;
                    } else {
                        self.bit_idx = 0;
                        self.shift = 0;
                    }
                }
                BbState::ReadData => {
                    if self.bit_idx < 8 {
                        self.bit_idx += 1;
                    } else {
                        // Master ACK (sda_hi == false) continues read; NACK stops
                        self.bit_idx = 0;
                        if !sda_hi {
                            self.cur_rx_byte = self.rx_buf.pop_front().unwrap_or(0xFF);
                        } else {
                            self.state = BbState::Idle;
                        }
                    }
                }
                BbState::Idle => {}
            }
        } else if scl_fall {
            match self.state {
                BbState::Addr => {
                    if self.bit_idx == 8 {
                        self.active_addr = self.shift >> 1;
                        self.acked = self.devices.contains_key(&self.active_addr);
                        self.seen_addrs
                            .insert((self.bus_num, self.active_addr, self.acked));
                        self.slave_sda_low = self.acked;
                    } else {
                        self.slave_sda_low = false;
                    }
                }
                BbState::WriteData => {
                    if self.bit_idx == 8 {
                        self.tx_buf.push(self.shift);
                        self.slave_sda_low = true;
                    } else {
                        self.slave_sda_low = false;
                    }
                }
                BbState::ReadData => {
                    if self.bit_idx < 8 {
                        let bit = (self.cur_rx_byte >> (7 - self.bit_idx)) & 1;
                        self.slave_sda_low = bit == 0;
                    } else {
                        // Release SDA for master's ACK/NACK bit
                        self.slave_sda_low = false;
                    }
                }
                BbState::Idle => self.slave_sda_low = false,
            }
        }

        self.prev_scl = scl_hi;
        self.prev_sda = sda_hi;
    }

    fn flush_pending_write(&mut self, plant: &mut ThermalPlant) {
        if self.state == BbState::WriteData && !self.tx_buf.is_empty() {
            let bytes = std::mem::take(&mut self.tx_buf);
            if let Some(dev) = self.devices.get_mut(&self.active_addr) {
                let _ = dev.write(plant, &bytes);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::emu::devices::{Fdc1004Device, ThermalPlant};

    fn bb_start(bus: &mut BitBangI2c, plant: &mut ThermalPlant) {
        bus.on_pins(plant, true, true);
        bus.on_pins(plant, true, false);
        bus.on_pins(plant, false, false);
    }

    fn bb_stop(bus: &mut BitBangI2c, plant: &mut ThermalPlant) {
        bus.on_pins(plant, false, false);
        bus.on_pins(plant, true, false);
        bus.on_pins(plant, true, true);
    }

    fn bb_write_byte(bus: &mut BitBangI2c, plant: &mut ThermalPlant, byte: u8) -> bool {
        for bit in (0..8).rev() {
            let sda = ((byte >> bit) & 1) != 0;
            bus.on_pins(plant, false, sda);
            bus.on_pins(plant, true, sda);
            bus.on_pins(plant, false, sda);
        }
        // Release SDA for ACK bit and sample slave_sda_high on SCL high
        bus.on_pins(plant, false, true);
        bus.on_pins(plant, true, true);
        let ack = !bus.slave_sda_high();
        bus.on_pins(plant, false, true);
        ack
    }

    fn bb_read_byte(bus: &mut BitBangI2c, plant: &mut ThermalPlant, send_ack: bool) -> u8 {
        let mut out = 0u8;
        for _ in 0..8 {
            bus.on_pins(plant, false, true);
            bus.on_pins(plant, true, true);
            out = (out << 1) | u8::from(bus.slave_sda_high());
            bus.on_pins(plant, false, true);
        }
        // Master ACK (SDA low) or NACK (SDA high)
        bus.on_pins(plant, false, !send_ack);
        bus.on_pins(plant, true, !send_ack);
        bus.on_pins(plant, false, true);
        out
    }

    #[test]
    fn bitbang_i2c_reads_fdc1004_device_id_and_self_clears_reset() {
        let mut plant = ThermalPlant::default();
        let mut bus = BitBangI2c::new(0);
        bus.attach(0x50, Box::new(Fdc1004Device::new()));

        // Write reg 0xFF (device ID pointer), repeated START, read 2 bytes -> 0x1004
        bb_start(&mut bus, &mut plant);
        assert!(bb_write_byte(&mut bus, &mut plant, 0x50 << 1));
        assert!(bb_write_byte(&mut bus, &mut plant, 0xFF));
        bb_start(&mut bus, &mut plant);
        assert!(bb_write_byte(&mut bus, &mut plant, (0x50 << 1) | 1));
        let hi = bb_read_byte(&mut bus, &mut plant, true);
        let lo = bb_read_byte(&mut bus, &mut plant, false);
        bb_stop(&mut bus, &mut plant);
        assert_eq!(u16::from_be_bytes([hi, lo]), 0x1004);

        // Write FDC_CONF (0x0C) with RST=1 (0x8000) and verify RST self-clears on readback
        bb_start(&mut bus, &mut plant);
        assert!(bb_write_byte(&mut bus, &mut plant, 0x50 << 1));
        assert!(bb_write_byte(&mut bus, &mut plant, 0x0C));
        assert!(bb_write_byte(&mut bus, &mut plant, 0x80));
        assert!(bb_write_byte(&mut bus, &mut plant, 0x00));
        bb_stop(&mut bus, &mut plant);

        bb_start(&mut bus, &mut plant);
        assert!(bb_write_byte(&mut bus, &mut plant, 0x50 << 1));
        assert!(bb_write_byte(&mut bus, &mut plant, 0x0C));
        bb_start(&mut bus, &mut plant);
        assert!(bb_write_byte(&mut bus, &mut plant, (0x50 << 1) | 1));
        let rhi = bb_read_byte(&mut bus, &mut plant, true);
        let rlo = bb_read_byte(&mut bus, &mut plant, false);
        bb_stop(&mut bus, &mut plant);
        let conf = u16::from_be_bytes([rhi, rlo]);
        assert_eq!(conf & 0x8000, 0);
        assert_eq!(conf & 0x000F, 0x000F);
    }
}
