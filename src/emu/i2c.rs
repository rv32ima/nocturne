//! Pure STM32F0 I2C v2 peripheral controller decoupled from attached slave devices.
//!
//! Devices are registered by 7-bit address via [`StmI2c::attach`] as boxed [`I2cDevice`] trait
//! objects. Transactions targeting unpopulated addresses properly assert `ISR.NACKF`, matching
//! real I2C bus probing behavior.
//!
//! SPDX-License-Identifier: GPL-3.0-only

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::emu::devices::I2cDevice;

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

    pub fn write(&mut self, off: u32, val: u32) {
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
                            .map(|d| d.write(&[]))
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
                            .map(|d| d.read(&mut buf))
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
                        .map(|d| d.write(&self.cur_tx_buf))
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
