//! Independent virtual hardware devices & coupled thermal plant for the Frozen MCU emulator.
//!
//! Each I2C chip on the Pod 4 Frozen PCB is modeled as its own standalone struct implementing
//! [`I2cDevice`], decoupled from the STM32F0 I2C controller (`StmI2c`) so devices can be tested,
//! reconfigured, fault-injected, or swapped independently.
//!
//! SPDX-License-Identifier: GPL-3.0-only

/// Trait implemented by any virtual I2C slave device attached to an [`crate::emu::i2c::StmI2c`] bus.
pub trait I2cDevice: Send {
    fn name(&self) -> &'static str;
    /// Handle an I2C write transaction (master -> slave). Returns `true` for ACK, `false` for NACK.
    fn write(&mut self, plant: &mut ThermalPlant, data: &[u8]) -> bool;
    /// Handle an I2C read transaction (slave -> master). Fills `buf` and returns `true` for ACK.
    fn read(&mut self, plant: &ThermalPlant, buf: &mut [u8]) -> bool;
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
    pub left_pump_wiper: u8,
    pub right_pump_wiper: u8,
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
            left_pump_wiper: 0x40,
            right_pump_wiper: 0x40,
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
    reg_ptr: u8,
    config: u16,
    device_id: u16,
}

impl TmpSensor {
    pub fn new(label: &'static str, channel: TempChannel) -> Self {
        Self {
            label,
            channel,
            reg_ptr: 0x00,
            config: 0x0220,
            device_id: 0x0117, // TMP117 default ID
        }
    }

    fn current_temp_c(&self, plant: &ThermalPlant) -> f32 {
        match self.channel {
            TempChannel::LeftSupply => plant.left_supply_c,
            TempChannel::RightSupply => plant.right_supply_c,
            TempChannel::Heatsink => plant.heatsink_c,
            TempChannel::HubAmbient => plant.hub_ambient_c,
            TempChannel::LeftReturn => plant.left_return_c,
            TempChannel::RightReturn => plant.right_return_c,
        }
    }
}

impl I2cDevice for TmpSensor {
    fn name(&self) -> &'static str {
        self.label
    }

    fn write(&mut self, _plant: &mut ThermalPlant, data: &[u8]) -> bool {
        if let Some(&reg) = data.first() {
            self.reg_ptr = reg;
            if reg == 0x01 && data.len() >= 3 {
                self.config = u16::from_be_bytes([data[1], data[2]]);
            }
        }
        true
    }

    fn read(&mut self, plant: &ThermalPlant, buf: &mut [u8]) -> bool {
        let word: u16 = match self.reg_ptr {
            0x00 => {
                // 12-bit left-aligned 0.0625 °C/LSB (TMP102/LM75/PCT2075 standard encoding)
                let counts = (self.current_temp_c(plant) * 16.0)
                    .round()
                    .clamp(-2048.0, 2047.0) as i16;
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
#[derive(Default)]
pub struct ShtSensor {
    last_cmd: u16,
}

impl ShtSensor {
    pub fn new() -> Self {
        Self::default()
    }
}

impl I2cDevice for ShtSensor {
    fn name(&self) -> &'static str {
        "sht3x-condensation"
    }

    fn write(&mut self, _plant: &mut ThermalPlant, data: &[u8]) -> bool {
        if data.len() >= 2 {
            self.last_cmd = u16::from_be_bytes([data[0], data[1]]);
        } else if data.len() == 1 {
            self.last_cmd = data[0] as u16;
        }
        true
    }

    fn read(&mut self, plant: &ThermalPlant, buf: &mut [u8]) -> bool {
        let temp_c = plant.hub_ambient_c;
        let rh = plant.hub_humidity_pct;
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PumpRail {
    Left,
    Right,
}

/// Independent AD5121 / AD5258 I2C digital potentiometer (controls TEC/pump voltage rail trims).
pub struct DigipotDevice {
    label: &'static str,
    rail: Option<PumpRail>,
    wiper: u8,
    eeprom: u8,
    last_cmd: u8,
}

impl DigipotDevice {
    pub fn new(label: &'static str, initial_wiper: u8) -> Self {
        Self {
            label,
            rail: None,
            wiper: initial_wiper,
            eeprom: initial_wiper,
            last_cmd: 0,
        }
    }

    pub fn for_pump_rail(label: &'static str, rail: PumpRail, initial_wiper: u8) -> Self {
        Self {
            label,
            rail: Some(rail),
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

    fn write(&mut self, plant: &mut ThermalPlant, data: &[u8]) -> bool {
        if let Some(&cmd) = data.first() {
            self.last_cmd = cmd;
            // AD5121: cmd 0x10 = write RDAC wiper, 0x70 = store to EEPROM
            // AD5258: cmd 0x00 = RDAC, 0x20 = EEPROM
            if data.len() >= 2 {
                match cmd & 0xF0 {
                    0x00 | 0x10 => {
                        self.wiper = data[1];
                        match self.rail {
                            Some(PumpRail::Left) => plant.left_pump_wiper = data[1],
                            Some(PumpRail::Right) => plant.right_pump_wiper = data[1],
                            None => {}
                        }
                    }
                    0x20 | 0x70 => self.eeprom = data[1],
                    _ => {}
                }
            }
        }
        true
    }

    fn read(&mut self, _plant: &ThermalPlant, buf: &mut [u8]) -> bool {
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
    reg_ptr: u8,
    regs: [u16; 16],
}

impl Default for Fdc1004Device {
    fn default() -> Self {
        Self::new()
    }
}

impl Fdc1004Device {
    pub fn new() -> Self {
        let mut regs = [0u16; 16];
        regs[0x0C] = 0x000F; // FDC_CONF: all 4 measurement channels done
        Self { reg_ptr: 0, regs }
    }
}

impl I2cDevice for Fdc1004Device {
    fn name(&self) -> &'static str {
        "fdc1004-capwater"
    }

    fn write(&mut self, _plant: &mut ThermalPlant, data: &[u8]) -> bool {
        if let Some(&reg) = data.first() {
            self.reg_ptr = reg;
            if data.len() >= 3 && (reg as usize) < self.regs.len() {
                let mut val = u16::from_be_bytes([data[1], data[2]]);
                if reg == 0x0C {
                    // Bit 15 (RST) is self-clearing on real TI FDC1004 silicon; bits 3..0 are DONE_1..DONE_4.
                    val &= !0x8000;
                    val |= 0x000F;
                }
                self.regs[reg as usize] = val;
            }
        }
        true
    }

    fn read(&mut self, plant: &ThermalPlant, buf: &mut [u8]) -> bool {
        let word: u16 = match self.reg_ptr {
            0xFE => 0x5449, // TI manufacturer ID ("TI")
            0xFF => 0x1004, // FDC1004 device ID
            0x00 | 0x02 | 0x04 | 0x06 => {
                // 24-bit signed capacitance MSB derived from ThermalPlant::capwater_raw
                ((plant.capwater_raw * 8192.0).round() as i16) as u16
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

/// Dallas/Maxim 1-Wire CRC-8 (`x^8 + x^5 + x^4 + 1`, reflected poly `0x8C`).
pub fn crc8_maxim(bytes: &[u8]) -> u8 {
    let mut crc = 0u8;
    for &b in bytes {
        let mut cur = b;
        for _ in 0..8 {
            let mix = (crc ^ cur) & 1;
            crc >>= 1;
            if mix != 0 {
                crc ^= 0x8C;
            }
            cur >>= 1;
        }
    }
    crc
}

/// Construct a valid 8-byte DS18B20 1-Wire ROM ID (`family=0x28`, 6-byte serial, Maxim CRC-8).
pub fn ds18b20_rom_id(serial_tag: u8) -> [u8; 8] {
    let mut rom = [0x28, serial_tag, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
    rom[7] = crc8_maxim(&rom[..7]);
    rom
}

/// Independent Maxim DS18B20 1-Wire digital thermometer reading live from [`ThermalPlant`].
pub struct Ds18b20Sensor {
    pub label: &'static str,
    pub rom_id: [u8; 8],
    pub channel: TempChannel,
    latched_temp_c: f32,
}

impl Ds18b20Sensor {
    pub fn new(
        label: &'static str,
        rom_id: [u8; 8],
        channel: TempChannel,
        plant: &ThermalPlant,
    ) -> Self {
        Self {
            label,
            rom_id,
            channel,
            latched_temp_c: Self::read_channel(plant, channel),
        }
    }

    fn read_channel(p: &ThermalPlant, ch: TempChannel) -> f32 {
        match ch {
            TempChannel::LeftSupply => p.left_supply_c,
            TempChannel::RightSupply => p.right_supply_c,
            TempChannel::Heatsink => p.heatsink_c,
            TempChannel::HubAmbient => p.hub_ambient_c,
            TempChannel::LeftReturn => p.left_return_c,
            TempChannel::RightReturn => p.right_return_c,
        }
    }

    pub fn convert_t(&mut self, plant: &ThermalPlant) {
        self.latched_temp_c = Self::read_channel(plant, self.channel);
    }

    pub fn scratchpad(&self) -> [u8; 9] {
        let raw = (self.latched_temp_c * 16.0).round().clamp(-880.0, 2000.0) as i16;
        let [lsb, msb] = raw.to_le_bytes();
        let mut sp = [lsb, msb, 0x4B, 0x46, 0x7F, 0xFF, 0x0C, 0x10, 0x00];
        sp[8] = crc8_maxim(&sp[..8]);
        sp
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OwState {
    WaitRomCmd,
    MatchRomBytes(usize),
    WaitFnCmd,
    ReadScratchpad { byte_idx: usize, bit_idx: u8 },
}

/// STM32 half-duplex UART 1-Wire bus hosting independent [`Ds18b20Sensor`] devices.
pub struct OneWireBus {
    pub sensors: Vec<Ds18b20Sensor>,
    state: OwState,
    bit_pos: u8,
    cur_byte: u8,
    match_buf: [u8; 8],
    selected: Option<usize>,
    read_sp: [u8; 9],
}

impl Default for OneWireBus {
    fn default() -> Self {
        Self::new()
    }
}

impl OneWireBus {
    pub fn new() -> Self {
        Self {
            sensors: Vec::new(),
            state: OwState::WaitRomCmd,
            bit_pos: 0,
            cur_byte: 0,
            match_buf: [0; 8],
            selected: None,
            read_sp: [0; 9],
        }
    }

    pub fn attach(&mut self, sensor: Ds18b20Sensor) {
        self.sensors.push(sensor);
    }

    /// Process one byte written to the 1-Wire UART (`is_reset_baud` true around 9600 baud)
    /// and return the byte echoed back into `USART->RDR`.
    pub fn transfer_uart_byte(
        &mut self,
        plant: &ThermalPlant,
        tx: u8,
        is_reset_baud: bool,
    ) -> u8 {
        if is_reset_baud {
            self.state = OwState::WaitRomCmd;
            self.bit_pos = 0;
            self.cur_byte = 0;
            self.selected = None;
            // Presence pulse: pull line low (echo != 0xF0) if any sensor is attached
            return if !self.sensors.is_empty() && tx == 0xF0 {
                0xE0
            } else {
                tx
            };
        }

        // Data slot at 115200 baud: 0xFF = write-1 / read-slot, <0xFF = write-0
        let tx_bit = if tx == 0xFF { 1u8 } else { 0u8 };

        if let OwState::ReadScratchpad {
            mut byte_idx,
            mut bit_idx,
        } = self.state
        {
            let out_bit = if byte_idx < 9 {
                (self.read_sp[byte_idx] >> bit_idx) & 1
            } else {
                1
            };
            bit_idx += 1;
            if bit_idx >= 8 {
                bit_idx = 0;
                byte_idx += 1;
            }
            self.state = OwState::ReadScratchpad { byte_idx, bit_idx };
            return if out_bit != 0 { 0xFF } else { 0x00 };
        }

        // Collect 8 LSB-first master write bits
        self.cur_byte |= tx_bit << self.bit_pos;
        self.bit_pos += 1;
        if self.bit_pos == 8 {
            let byte = self.cur_byte;
            self.cur_byte = 0;
            self.bit_pos = 0;
            self.on_byte_written(plant, byte);
        }
        tx
    }

    fn on_byte_written(&mut self, plant: &ThermalPlant, byte: u8) {
        match self.state {
            OwState::WaitRomCmd => match byte {
                0x55 => self.state = OwState::MatchRomBytes(0), // MATCH ROM
                0xCC => {
                    // SKIP ROM (broadcast)
                    self.selected = None;
                    self.state = OwState::WaitFnCmd;
                }
                _ => {}
            },
            OwState::MatchRomBytes(idx) => {
                self.match_buf[idx] = byte;
                if idx + 1 >= 8 {
                    self.selected = self
                        .sensors
                        .iter()
                        .position(|s| s.rom_id == self.match_buf);
                    self.state = OwState::WaitFnCmd;
                } else {
                    self.state = OwState::MatchRomBytes(idx + 1);
                }
            }
            OwState::WaitFnCmd => match byte {
                0x44 => {
                    // CONVERT T
                    match self.selected {
                        Some(i) => self.sensors[i].convert_t(plant),
                        None => {
                            for s in &mut self.sensors {
                                s.convert_t(plant);
                            }
                        }
                    }
                    self.state = OwState::WaitRomCmd;
                }
                0xBE => {
                    // READ SCRATCHPAD
                    let idx = self.selected.unwrap_or(0);
                    self.read_sp = self
                        .sensors
                        .get(idx)
                        .map(|s| s.scratchpad())
                        .unwrap_or([0xFF; 9]);
                    self.state = OwState::ReadScratchpad {
                        byte_idx: 0,
                        bit_idx: 0,
                    };
                }
                _ => self.state = OwState::WaitRomCmd,
            },
            OwState::ReadScratchpad { .. } => {}
        }
    }
}

/// Encode a Pod 4 Frozen `cal_info` CBOR map for STM32 Flash `0x0803_F000`.
pub fn encode_pod4_cal_info_cbor(
    rom_left: [u8; 8],
    rom_right: [u8; 8],
    rom_heatsink: [u8; 8],
    rom_ambient: [u8; 8],
    cw_empty: f32,
    cw_full: f32,
) -> Vec<u8> {
    fn put_tstr(out: &mut Vec<u8>, s: &str) {
        let n = s.len();
        assert!(n < 24);
        out.push(0x60 | (n as u8));
        out.extend_from_slice(s.as_bytes());
    }
    fn put_bstr8(out: &mut Vec<u8>, b: [u8; 8]) {
        out.push(0x48);
        out.extend_from_slice(&b);
    }
    fn put_f32(out: &mut Vec<u8>, v: f32) {
        out.push(0xFA);
        out.extend_from_slice(&v.to_be_bytes());
    }
    let mut out = Vec::with_capacity(160);
    out.push(0xA6); // 6-entry CBOR map
    put_tstr(&mut out, "tempLeft");
    put_bstr8(&mut out, rom_left);
    put_tstr(&mut out, "tempRight");
    put_bstr8(&mut out, rom_right);
    put_tstr(&mut out, "tempHeatsink");
    put_bstr8(&mut out, rom_heatsink);
    put_tstr(&mut out, "tempAmbient");
    put_bstr8(&mut out, rom_ambient);
    put_tstr(&mut out, "cwEmpty");
    put_f32(&mut out, cw_empty);
    put_tstr(&mut out, "cwFull");
    put_f32(&mut out, cw_full);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tmp_sht_and_digipot_devices_behave_independently() {
        let mut plant = ThermalPlant {
            heatsink_c: 34.5,
            hub_ambient_c: 28.0,
            hub_humidity_pct: 40.0,
            ..ThermalPlant::default()
        };

        // TMP sensor encodes 34.5°C in 12-bit left-aligned 0.0625°C/LSB format
        let mut tmp = TmpSensor::new("tmp-hs", TempChannel::Heatsink);
        assert!(tmp.write(&mut plant, &[0x00]));
        let mut buf = [0u8; 2];
        assert!(tmp.read(&plant, &mut buf));
        let raw = (i16::from_be_bytes(buf) >> 4) as f32 * 0.0625;
        assert!((raw - 34.5).abs() < 0.1, "got {raw}");

        // SHT3x returns valid Sensirion CRC-8 and matches temp/humidity
        let mut sht = ShtSensor::new();
        assert!(sht.write(&mut plant, &[0x24, 0x00]));
        let mut sbuf = [0u8; 6];
        assert!(sht.read(&plant, &mut sbuf));
        assert_eq!(crc8_sensirion(&sbuf[0..2]), sbuf[2]);
        assert_eq!(crc8_sensirion(&sbuf[3..5]), sbuf[5]);
        let t_dec = -45.0 + 175.0 * (u16::from_be_bytes([sbuf[0], sbuf[1]]) as f32) / 65535.0;
        assert!((t_dec - 28.0).abs() < 0.05);

        // Digipot remembers wiper writes independently and updates pump rail on ThermalPlant
        let mut pot = DigipotDevice::for_pump_rail("ad5121", PumpRail::Left, 0x40);
        assert!(pot.write(&mut plant, &[0x10, 0x6A]));
        let mut pbuf = [0u8; 1];
        assert!(pot.read(&plant, &mut pbuf));
        assert_eq!(pbuf[0], 0x6A);
        assert_eq!(pot.wiper(), 0x6A);
        assert_eq!(plant.left_pump_wiper, 0x6A);
    }
}
