//! Independent virtual hardware devices & coupled thermal plant for the Frozen MCU emulator.
//!
//! Each I2C chip on the Pod 4 Frozen PCB is modeled as its own standalone struct implementing
//! [`I2cDevice`], decoupled from the STM32F0 I2C controller (`StmI2c`) so devices can be tested,
//! reconfigured, fault-injected, or swapped independently.
//!
//! SPDX-License-Identifier: GPL-3.0-only

use std::sync::{Arc, Mutex};

/// Trait implemented by any virtual I2C slave device attached to an [`crate::emu::i2c::StmI2c`] bus.
pub trait I2cDevice: Send {
    fn name(&self) -> &'static str;
    /// Handle an I2C write transaction (master -> slave). Returns `true` for ACK, `false` for NACK.
    fn write(&mut self, data: &[u8]) -> bool;
    /// Handle an I2C read transaction (slave -> master). Fills `buf` and returns `true` for ACK.
    fn read(&mut self, buf: &mut [u8]) -> bool;
}

/// Shared physical state of the Pod 4 hub, TECs, heatsink, fans, and dual mattress water loops.
#[derive(Debug, Clone)]
pub struct ThermalPlant {
    pub room_temp_c: f32,
    pub hub_humidity_pct: f32,
    pub left_supply_c: f32,
    pub right_supply_c: f32,
    pub left_return_c: f32,
    pub right_return_c: f32,
    pub heatsink_c: f32,
    pub hub_ambient_c: f32,
    pub capwater_raw: f32,
    pub water_tank_full: bool,
    /// Normalized actuator drives (`-1.0` max cool .. `+1.0` max heat; `0.0..1.0` for fans/pumps).
    pub left_tec_drive: f32,
    pub right_tec_drive: f32,
    pub left_pump_duty: f32,
    pub right_pump_duty: f32,
    pub top_fan_duty: f32,
    pub bottom_fan_duty: f32,
}

impl Default for ThermalPlant {
    fn default() -> Self {
        Self {
            room_temp_c: 22.5,
            hub_humidity_pct: 32.0,
            left_supply_c: 23.0,
            right_supply_c: 23.0,
            left_return_c: 23.0,
            right_return_c: 23.0,
            heatsink_c: 24.0,
            hub_ambient_c: 24.0,
            capwater_raw: 0.79,
            water_tank_full: true,
            left_tec_drive: 0.0,
            right_tec_drive: 0.0,
            left_pump_duty: 0.0,
            right_pump_duty: 0.0,
            top_fan_duty: 0.25,
            bottom_fan_duty: 0.0,
        }
    }
}

impl ThermalPlant {
    /// Advance the coupled 2-zone TEC / heatsink / mattress water thermal ODE by `dt_s` seconds.
    pub fn step(&mut self, dt_s: f32) {
        let dt = dt_s.clamp(0.0, 2.0);
        // TEC heat transfer into/out of supply blocks + I^2*R Joule heating on the heatsink.
        let q_l = self.left_tec_drive * 85.0; // W into water (>0 heating, <0 cooling)
        let q_r = self.right_tec_drive * 85.0;
        let i2r_l = self.left_tec_drive.powi(2) * 55.0;
        let i2r_r = self.right_tec_drive.powi(2) * 55.0;

        // Flow coupling between supply block (small thermal mass) and mattress return loop (large mass).
        let flow_l = 0.02 + 0.14 * self.left_pump_duty;
        let flow_r = 0.02 + 0.14 * self.right_pump_duty;

        self.left_supply_c += dt * (q_l / 120.0 + flow_l * (self.left_return_c - self.left_supply_c));
        self.right_supply_c += dt * (q_r / 120.0 + flow_r * (self.right_return_c - self.right_supply_c));

        // Mattress loop exchanges heat with supply water and relaxes gently toward room temp.
        self.left_return_c +=
            dt * (flow_l * 0.18 * (self.left_supply_c - self.left_return_c) + 0.002 * (self.room_temp_c - self.left_return_c));
        self.right_return_c +=
            dt * (flow_r * 0.18 * (self.right_supply_c - self.right_return_c) + 0.002 * (self.room_temp_c - self.right_return_c));

        // Shared heatsink absorbs (-q_l - q_r + I^2*R) and rejects heat via top/bottom fans to room.
        let q_hs = -(q_l + q_r) + (i2r_l + i2r_r);
        let fan_cool = 2.5 + 14.0 * (0.65 * self.top_fan_duty + 0.35 * self.bottom_fan_duty);
        self.heatsink_c += dt * ((q_hs - fan_cool * (self.heatsink_c - self.room_temp_c)) / 240.0);
        self.hub_ambient_c +=
            dt * (0.04 * ((self.room_temp_c + 0.18 * (self.heatsink_c - self.room_temp_c)) - self.hub_ambient_c));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TempChannel {
    LeftSupply,
    RightSupply,
    Heatsink,
    HubAmbient,
    LeftReturn,
    RightReturn,
}

/// Independent I2C temperature sensor chip (TMP102 / TMP117 / LM75 compatible).
pub struct TmpSensor {
    label: &'static str,
    channel: TempChannel,
    plant: Arc<Mutex<ThermalPlant>>,
    reg_ptr: u8,
    config: u16,
    device_id: u16,
}

impl TmpSensor {
    pub fn new(label: &'static str, channel: TempChannel, plant: Arc<Mutex<ThermalPlant>>) -> Self {
        Self {
            label,
            channel,
            plant,
            reg_ptr: 0x00,
            config: 0x0220,
            device_id: 0x0117, // TMP117 default ID
        }
    }

    fn current_temp_c(&self) -> f32 {
        let p = self.plant.lock().unwrap();
        match self.channel {
            TempChannel::LeftSupply => p.left_supply_c,
            TempChannel::RightSupply => p.right_supply_c,
            TempChannel::Heatsink => p.heatsink_c,
            TempChannel::HubAmbient => p.hub_ambient_c,
            TempChannel::LeftReturn => p.left_return_c,
            TempChannel::RightReturn => p.right_return_c,
        }
    }
}

impl I2cDevice for TmpSensor {
    fn name(&self) -> &'static str {
        self.label
    }

    fn write(&mut self, data: &[u8]) -> bool {
        if let Some(&reg) = data.first() {
            self.reg_ptr = reg;
            if reg == 0x01 && data.len() >= 3 {
                self.config = u16::from_be_bytes([data[1], data[2]]);
            }
        }
        true
    }

    fn read(&mut self, buf: &mut [u8]) -> bool {
        let word: u16 = match self.reg_ptr {
            0x00 => {
                // 12-bit left-aligned 0.0625 °C/LSB (TMP102/LM75/PCT2075 standard encoding)
                let counts = (self.current_temp_c() * 16.0).round().clamp(-2048.0, 2047.0) as i16;
                (counts << 4) as u16
            }
            0x01 => self.config,
            0x0F => self.device_id,
            _ => 0x0000,
        };
        let bytes = word.to_be_bytes();
        for (i, slot) in buf.iter_mut().enumerate() {
            *slot = bytes[i % 2];
        }
        true
    }
}

/// Independent Sensirion SHT3x/SHT4x humidity & hub-condensation sensor with real CRC-8 (`0x31`).
pub struct ShtSensor {
    plant: Arc<Mutex<ThermalPlant>>,
    last_cmd: u16,
}

impl ShtSensor {
    pub fn new(plant: Arc<Mutex<ThermalPlant>>) -> Self {
        Self {
            plant,
            last_cmd: 0,
        }
    }
}

impl I2cDevice for ShtSensor {
    fn name(&self) -> &'static str {
        "sht3x-condensation"
    }

    fn write(&mut self, data: &[u8]) -> bool {
        if data.len() >= 2 {
            self.last_cmd = u16::from_be_bytes([data[0], data[1]]);
        } else if data.len() == 1 {
            self.last_cmd = data[0] as u16;
        }
        true
    }

    fn read(&mut self, buf: &mut [u8]) -> bool {
        let (temp_c, rh) = {
            let p = self.plant.lock().unwrap();
            (p.hub_ambient_c, p.hub_humidity_pct)
        };
        // SHT3x encoding: T = -45 + 175 * raw / 65535; RH = 100 * raw / 65535
        let t_raw = (((temp_c + 45.0) / 175.0).clamp(0.0, 1.0) * 65535.0).round() as u16;
        let rh_raw = ((rh / 100.0).clamp(0.0, 1.0) * 65535.0).round() as u16;
        let tb = t_raw.to_be_bytes();
        let hb = rh_raw.to_be_bytes();
        let frame = [
            tb[0],
            tb[1],
            crc8_sensirion(&tb),
            hb[0],
            hb[1],
            crc8_sensirion(&hb),
        ];
        for (i, slot) in buf.iter_mut().enumerate() {
            *slot = frame[i % frame.len()];
        }
        true
    }
}

/// Independent AD5121 / AD5258 I2C digital potentiometer (controls TEC/pump voltage rail trims).
pub struct DigipotDevice {
    label: &'static str,
    wiper: u8,
    eeprom: u8,
    last_cmd: u8,
}

impl DigipotDevice {
    pub fn new(label: &'static str, initial_wiper: u8) -> Self {
        Self {
            label,
            wiper: initial_wiper,
            eeprom: initial_wiper,
            last_cmd: 0,
        }
    }

    pub fn wiper(&self) -> u8 {
        self.wiper
    }
}

impl I2cDevice for DigipotDevice {
    fn name(&self) -> &'static str {
        self.label
    }

    fn write(&mut self, data: &[u8]) -> bool {
        if let Some(&cmd) = data.first() {
            self.last_cmd = cmd;
            // AD5121: cmd 0x10 = write RDAC wiper, 0x70 = store to EEPROM
            // AD5258: cmd 0x00 = RDAC, 0x20 = EEPROM
            if data.len() >= 2 {
                match cmd & 0xF0 {
                    0x00 | 0x10 => self.wiper = data[1],
                    0x20 | 0x70 => self.eeprom = data[1],
                    _ => {}
                }
            }
        }
        true
    }

    fn read(&mut self, buf: &mut [u8]) -> bool {
        let val = if (self.last_cmd & 0xF0) == 0x20 || (self.last_cmd & 0xF0) == 0x70 {
            self.eeprom
        } else {
            self.wiper
        };
        for slot in buf.iter_mut() {
            *slot = val;
        }
        true
    }
}

/// Independent TI FDC1004 4-channel capacitive water-level sensor (`I2C1:0x50`).
pub struct Fdc1004Device {
    plant: Arc<Mutex<ThermalPlant>>,
    reg_ptr: u8,
    regs: [u16; 16],
}

impl Fdc1004Device {
    pub fn new(plant: Arc<Mutex<ThermalPlant>>) -> Self {
        let mut regs = [0u16; 16];
        regs[0x0C] = 0x000F; // FDC_CONF: all 4 measurement channels done
        Self {
            plant,
            reg_ptr: 0,
            regs,
        }
    }
}

impl I2cDevice for Fdc1004Device {
    fn name(&self) -> &'static str {
        "fdc1004-capwater"
    }

    fn write(&mut self, data: &[u8]) -> bool {
        if let Some(&reg) = data.first() {
            self.reg_ptr = reg;
            if data.len() >= 3 && (reg as usize) < self.regs.len() {
                let mut val = u16::from_be_bytes([data[1], data[2]]);
                if reg == 0x0C {
                    // Mark triggered measurement channels immediately done (bits 3..0)
                    val |= 0x000F;
                }
                self.regs[reg as usize] = val;
            }
        }
        true
    }

    fn read(&mut self, buf: &mut [u8]) -> bool {
        let word: u16 = match self.reg_ptr {
            0xFE => 0x5449, // TI manufacturer ID ("TI")
            0xFF => 0x1004, // FDC1004 device ID
            0x00 | 0x02 | 0x04 | 0x06 => {
                // 24-bit signed capacitance MSB derived from ThermalPlant::capwater_raw
                let raw = self.plant.lock().unwrap().capwater_raw;
                ((raw * 8192.0).round() as i16) as u16
            }
            r if (r as usize) < self.regs.len() => self.regs[r as usize],
            _ => 0x0000,
        };
        let bytes = word.to_be_bytes();
        for (i, slot) in buf.iter_mut().enumerate() {
            *slot = bytes[i % 2];
        }
        true
    }
}

pub fn crc8_sensirion(bytes: &[u8]) -> u8 {
    let mut crc = 0xFFu8;
    for &b in bytes {
        crc ^= b;
        for _ in 0..8 {
            if (crc & 0x80) != 0 {
                crc = (crc << 1) ^ 0x31;
            } else {
                crc <<= 1;
            }
        }
    }
    crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tmp_sht_and_digipot_devices_behave_independently() {
        let plant = Arc::new(Mutex::new(ThermalPlant {
            heatsink_c: 34.5,
            hub_ambient_c: 28.0,
            hub_humidity_pct: 40.0,
            ..ThermalPlant::default()
        }));

        // TMP sensor encodes 34.5°C in 12-bit left-aligned 0.0625°C/LSB format
        let mut tmp = TmpSensor::new("tmp-hs", TempChannel::Heatsink, plant.clone());
        assert!(tmp.write(&[0x00]));
        let mut buf = [0u8; 2];
        assert!(tmp.read(&mut buf));
        let raw = (i16::from_be_bytes(buf) >> 4) as f32 * 0.0625;
        assert!((raw - 34.5).abs() < 0.1, "got {raw}");

        // SHT3x returns valid Sensirion CRC-8 and matches temp/humidity
        let mut sht = ShtSensor::new(plant.clone());
        assert!(sht.write(&[0x24, 0x00]));
        let mut sbuf = [0u8; 6];
        assert!(sht.read(&mut sbuf));
        assert_eq!(crc8_sensirion(&sbuf[0..2]), sbuf[2]);
        assert_eq!(crc8_sensirion(&sbuf[3..5]), sbuf[5]);
        let t_dec = -45.0 + 175.0 * (u16::from_be_bytes([sbuf[0], sbuf[1]]) as f32) / 65535.0;
        assert!((t_dec - 28.0).abs() < 0.05);

        // Digipot remembers wiper writes independently
        let mut pot = DigipotDevice::new("ad5121", 0x40);
        assert!(pot.write(&[0x10, 0x6A]));
        let mut pbuf = [0u8; 1];
        assert!(pot.read(&mut pbuf));
        assert_eq!(pbuf[0], 0x6A);
        assert_eq!(pot.wiper(), 0x6A);
    }
}
