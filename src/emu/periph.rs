//! STM32F091 peripheral bus wiring Flash, SRAM, SysTick, NVIC, RCC, SYSCFG, USART1/2/3,
//! decoupled I2C1/2 controllers, ADC1, DMA1/2, TIM1/3/6/14/15/16/17, and CRC.
//!
//! SPDX-License-Identifier: GPL-3.0-only

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

use crate::emu::cpu::Bus;
use crate::emu::devices::{
    ds18b20_rom_id, encode_pod4_cal_info_cbor, DigipotDevice, Ds18b20Sensor, Fdc1004Device,
    OneWireBus, ShtSensor, TempChannel, ThermalPlant, TmpSensor,
};
use crate::emu::i2c::{BitBangI2c, StmI2c};
use crate::emu::onewire::BitBangOneWire;

pub const FLASH_BASE: u32 = 0x0800_0000;
pub const FLASH_SIZE: usize = 256 * 1024;
pub const SRAM_BASE: u32 = 0x2000_0000;
pub const SRAM_SIZE: usize = 32 * 1024;
pub const BBIN_LOAD_ADDR: u32 = 0x0800_A000;
pub const BBIN_VECTOR_ADDR: u32 = 0x0800_A080;
pub const CAL_FLASH_ADDR: u32 = 0x0803_F000;

#[derive(Debug, Clone, Default)]
pub struct StmUsart {
    pub cr1: u32,
    pub cr2: u32,
    pub cr3: u32,
    pub brr: u32,
    pub isr: u32,
    pub rx_queue: VecDeque<u8>,
    pub tx_out: Vec<u8>,
    pub tx_pending_irq: bool,
}

impl StmUsart {
    pub fn new() -> Self {
        Self {
            isr: (1 << 7) | (1 << 6) | (1 << 21) | (1 << 22),
            ..Self::default()
        }
    }

    pub fn push_rx(&mut self, bytes: &[u8]) {
        self.rx_queue.extend(bytes);
        if !self.rx_queue.is_empty() {
            self.isr |= 1 << 5;
        }
    }

    pub fn take_tx(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.tx_out)
    }

    pub fn read(&mut self, off: u32) -> u32 {
        match off {
            0x00 => self.cr1,
            0x04 => self.cr2,
            0x08 => self.cr3,
            0x0C => self.brr,
            0x1C => {
                let mut isr = self.isr | (1 << 7) | (1 << 6);
                if (self.cr1 & 1) != 0 {
                    if (self.cr1 & (1 << 3)) != 0 {
                        isr |= 1 << 21;
                    }
                    if (self.cr1 & (1 << 2)) != 0 {
                        isr |= 1 << 22;
                    }
                }
                if !self.rx_queue.is_empty() {
                    isr |= 1 << 5;
                } else {
                    isr &= !(1 << 5);
                }
                isr
            }
            0x24 => {
                let b = self.rx_queue.pop_front().unwrap_or(0);
                if self.rx_queue.is_empty() {
                    self.isr &= !(1 << 5);
                }
                b as u32
            }
            _ => 0,
        }
    }

    pub fn write(&mut self, off: u32, val: u32) {
        match off {
            0x00 => self.cr1 = val,
            0x04 => self.cr2 = val,
            0x08 => self.cr3 = val,
            0x0C => self.brr = val,
            0x20 => self.isr &= !val,
            0x28 => {
                self.tx_out.push((val & 0xFF) as u8);
                self.isr |= (1 << 7) | (1 << 6);
                if (self.cr1 & ((1 << 7) | (1 << 6))) != 0 {
                    self.tx_pending_irq = true;
                }
            }
            _ => {}
        }
    }

    pub fn irq_asserted(&self) -> bool {
        if (self.cr1 & 1) == 0 {
            return false;
        }
        let rx_irq = (self.cr1 & (1 << 5)) != 0 && !self.rx_queue.is_empty();
        // On STM32F0, TXE is level-asserted whenever TDR is ready, so enabling TXEIE (bit 7)
        // immediately triggers the USART ISR to drain the firmware's software TX ring buffer.
        let tx_irq = (self.cr1 & (1 << 7)) != 0 && (self.isr & (1 << 7)) != 0;
        let tc_irq = (self.cr1 & (1 << 6)) != 0 && self.tx_pending_irq;
        rx_irq || tx_irq || tc_irq
    }
}

#[derive(Debug, Clone)]
pub struct StmTimer {
    pub cr1: u32,
    pub dier: u32,
    pub sr: u32,
    pub cnt: u32,
    pub psc: u32,
    pub arr: u32,
    pub ccr: [u32; 4],
    pub prescale_acc: u32,
    pub extra: HashMap<u32, u32>,
}

impl Default for StmTimer {
    fn default() -> Self {
        Self {
            cr1: 0,
            dier: 0,
            sr: 0,
            cnt: 0,
            psc: 0,
            arr: 0xFFFF,
            ccr: [0; 4],
            prescale_acc: 0,
            extra: HashMap::new(),
        }
    }
}

impl StmTimer {
    pub fn tick(&mut self, cycles: u32) -> bool {
        if (self.cr1 & 1) == 0 {
            return false;
        }
        let div = self.psc.saturating_add(1);
        self.prescale_acc = self.prescale_acc.saturating_add(cycles);
        let ticks = self.prescale_acc / div;
        self.prescale_acc %= div;
        if ticks == 0 {
            return false;
        }
        let limit = self.arr.max(1);
        let next = self.cnt + ticks;
        if next >= limit {
            self.cnt = next % (limit + 1);
            self.sr |= 1;
            return (self.dier & 1) != 0;
        } else {
            self.cnt = next;
        }
        false
    }

    pub fn read(&self, off: u32) -> u32 {
        match off {
            0x00 => self.cr1,
            0x0C => self.dier,
            0x10 => self.sr,
            0x24 => self.cnt,
            0x28 => self.psc,
            0x2C => self.arr,
            0x34 => self.ccr[0],
            0x38 => self.ccr[1],
            0x3C => self.ccr[2],
            0x40 => self.ccr[3],
            _ => self.extra.get(&off).copied().unwrap_or(0),
        }
    }

    pub fn write(&mut self, off: u32, val: u32) {
        match off {
            0x00 => self.cr1 = val,
            0x0C => self.dier = val,
            0x10 => self.sr &= val,
            0x14 => {
                if (val & 1) != 0 {
                    self.cnt = 0;
                    self.prescale_acc = 0;
                }
            }
            0x24 => self.cnt = val,
            0x28 => self.psc = val & 0xFFFF,
            0x2C => self.arr = val,
            0x34 => self.ccr[0] = val,
            0x38 => self.ccr[1] = val,
            0x3C => self.ccr[2] = val,
            0x40 => self.ccr[3] = val,
            _ => {
                self.extra.insert(off, val);
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct StmAdc {
    pub isr: u32,
    pub ier: u32,
    pub cr: u32,
    pub cfgr1: u32,
    pub cfgr2: u32,
    pub smpr: u32,
    pub chselr: u32,
    pub ccr: u32,
    pub scan_idx: u8,
    pub channel_values: [u16; 19],
}

impl Default for StmAdc {
    fn default() -> Self {
        // Distinct mid-range defaults on ch[0..10] (~0.50-0.78V, safely inside pump 0.1-1.5A window)
        // plus internal temp sensor (ch16) and VREFINT (ch17).
        let mut ch = [700u16; 19];
        for (i, slot) in ch.iter_mut().enumerate().take(10) {
            *slot = 600 + (i as u16) * 40;
        }
        ch[16] = 1750;
        ch[17] = 1525;
        Self {
            isr: 0,
            ier: 0,
            cr: 0,
            cfgr1: 0,
            cfgr2: 0,
            smpr: 0,
            chselr: 0,
            ccr: 0,
            scan_idx: 0,
            channel_values: ch,
        }
    }
}

impl StmAdc {
    pub fn next_channel(&mut self) -> u16 {
        let mask = self.chselr & 0x7FFFF;
        if mask == 0 {
            return 2048;
        }
        for step in 0..19u8 {
            let idx = (self.scan_idx + step) % 19;
            if (mask & (1 << idx)) != 0 {
                self.scan_idx = (idx + 1) % 19;
                return self.channel_values[idx as usize];
            }
        }
        2048
    }

    pub fn read(&mut self, off: u32) -> u32 {
        match off {
            0x00 => self.isr,
            0x04 => self.ier,
            0x08 => self.cr,
            0x0C => self.cfgr1,
            0x10 => self.cfgr2,
            0x14 => self.smpr,
            0x28 => self.chselr,
            0x40 => {
                self.isr &= !(1 << 2);
                self.next_channel() as u32
            }
            0x308 => self.ccr,
            _ => 0,
        }
    }

    /// Returns `true` when `ADSTART` was triggered (so DMA1_Ch1 can service an ADC scan).
    pub fn write(&mut self, off: u32, val: u32) -> bool {
        let mut started = false;
        match off {
            0x00 => self.isr &= !val,
            0x04 => self.ier = val,
            0x08 => {
                if (val & (1 << 31)) != 0 {
                    self.cr &= !(1 << 31);
                }
                if (val & 1) != 0 {
                    self.cr |= 1;
                    self.isr |= 1; // ADRDY
                }
                if (val & 2) != 0 {
                    self.cr &= !3;
                }
                if (val & (1 << 2)) != 0 {
                    self.scan_idx = 0;
                    self.isr |= (1 << 2) | (1 << 3); // EOC | EOSEQ
                    // Keep ADSTART set if CONT (cfgr1 bit 13) is set; otherwise clear on completion.
                    if (self.cfgr1 & (1 << 13)) != 0 {
                        self.cr |= 1 << 2;
                    } else {
                        self.cr &= !(1 << 2);
                    }
                    started = true;
                }
                if (val & (1 << 4)) != 0 {
                    // ADSTP stops ongoing conversion
                    self.cr &= !((1 << 2) | (1 << 4));
                }
            }
            0x0C => self.cfgr1 = val,
            0x10 => self.cfgr2 = val,
            0x14 => self.smpr = val,
            0x28 => self.chselr = val,
            0x308 => self.ccr = val,
            _ => {}
        }
        started
    }
}

#[derive(Debug, Clone, Default)]
pub struct DmaChannel {
    pub ccr: u32,
    pub cndtr: u32,
    pub cpar: u32,
    pub cmar: u32,
}

#[derive(Debug, Clone, Default)]
pub struct StmDma {
    pub isr: u32,
    pub ch: [DmaChannel; 7],
}

impl StmDma {
    pub fn read(&self, off: u32) -> u32 {
        match off {
            0x00 => self.isr,
            0x08..=0x90 => {
                let idx = ((off - 0x08) / 0x14) as usize;
                let reg = (off - 0x08) % 0x14;
                if idx >= self.ch.len() {
                    return 0;
                }
                match reg {
                    0x00 => self.ch[idx].ccr,
                    0x04 => self.ch[idx].cndtr,
                    0x08 => self.ch[idx].cpar,
                    0x0C => self.ch[idx].cmar,
                    _ => 0,
                }
            }
            _ => 0,
        }
    }

    pub fn write(&mut self, off: u32, val: u32) -> Option<usize> {
        match off {
            0x04 => {
                self.isr &= !val; // IFCR clears ISR flags
                None
            }
            0x08..=0x90 => {
                let idx = ((off - 0x08) / 0x14) as usize;
                let reg = (off - 0x08) % 0x14;
                if idx >= self.ch.len() {
                    return None;
                }
                match reg {
                    0x00 => {
                        let prev_en = (self.ch[idx].ccr & 1) != 0;
                        self.ch[idx].ccr = val;
                        if !prev_en && (val & 1) != 0 {
                            return Some(idx);
                        }
                    }
                    0x04 => self.ch[idx].cndtr = val & 0xFFFF,
                    0x08 => self.ch[idx].cpar = val,
                    0x0C => self.ch[idx].cmar = val,
                    _ => {}
                }
                None
            }
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct StmCrc {
    pub dr: u32,
    pub idr: u32,
    pub cr: u32,
    pub init: u32,
}

impl Default for StmCrc {
    fn default() -> Self {
        Self {
            dr: 0xFFFF_FFFF,
            idr: 0,
            cr: 0,
            init: 0xFFFF_FFFF,
        }
    }
}

impl StmCrc {
    fn feed32(&mut self, word: u32) {
        let mut crc = self.dr ^ word;
        for _ in 0..32 {
            if (crc & 0x8000_0000) != 0 {
                crc = (crc << 1) ^ 0x04C1_1DB7;
            } else {
                crc <<= 1;
            }
        }
        self.dr = crc;
    }

    pub fn read(&self, off: u32) -> u32 {
        match off {
            0x00 => self.dr,
            0x04 => self.idr,
            0x08 => self.cr,
            0x10 => self.init,
            _ => 0,
        }
    }

    pub fn write(&mut self, off: u32, val: u32) {
        match off {
            0x00 => self.feed32(val),
            0x04 => self.idr = val & 0xFF,
            0x08 => {
                self.cr = val & !1;
                if (val & 1) != 0 {
                    self.dr = self.init;
                }
            }
            0x10 => self.init = val,
            _ => {}
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct StmExti {
    pub imr: u32,
    pub emr: u32,
    pub rtsr: u32,
    pub ftsr: u32,
    pub swier: u32,
    pub pr: u32,
}

impl StmExti {
    pub fn read(&self, off: u32) -> u32 {
        match off {
            0x00 => self.imr,
            0x04 => self.emr,
            0x08 => self.rtsr,
            0x0C => self.ftsr,
            0x10 => self.swier,
            0x14 => self.pr,
            _ => 0,
        }
    }

    pub fn write(&mut self, off: u32, val: u32) {
        match off {
            0x00 => self.imr = val,
            0x04 => self.emr = val,
            0x08 => self.rtsr = val,
            0x0C => self.ftsr = val,
            0x10 => {
                self.swier |= val;
                self.pr |= val & self.imr;
            }
            0x14 => self.pr &= !val, // write-1-to-clear
            _ => {}
        }
    }

    /// Trigger a rising/falling edge on EXTI `line` (0..15). Returns the STM32F0 NVIC IRQ if unmasked.
    pub fn trigger_line(&mut self, line: u8) -> Option<u8> {
        let bit = 1u32 << line;
        if (self.imr & bit) == 0 {
            return None;
        }
        self.pr |= bit;
        Some(match line {
            0..=1 => 5,  // EXTI0_1
            2..=3 => 6,  // EXTI2_3
            4..=15 => 7, // EXTI4_15
            _ => return None,
        })
    }
}

/// Complete STM32F091 bus with modular I2C devices and coupled thermal plant.
pub struct Stm32F0Bus {
    pub flash: Vec<u8>,
    pub sram: Vec<u8>,
    pub plant: Arc<Mutex<ThermalPlant>>,

    // PPB (SysTick / NVIC / SCB)
    pub syst_csr: u32,
    pub syst_rvr: u32,
    pub syst_cvr: u32,
    pub systick_pending: bool,
    pub nvic_iser: u32,
    pub nvic_ispr: u32,
    pub nvic_ipr: [u8; 32],
    pub scb_shpr3: u32,

    // Core system registers
    pub syscfg_cfgr1: u32,
    pub exti: StmExti,
    pub rcc: HashMap<u32, u32>,
    pub flash_regs: HashMap<u32, u32>,
    pub gpio: HashMap<u32, u32>,
    pub generic_mmio: HashMap<u32, u32>,

    // Modeled peripherals
    pub usart1: StmUsart,
    pub usart2: StmUsart,
    pub usart3: StmUsart,
    pub onewire: OneWireBus,
    pub bb_onewire: BitBangOneWire,
    pub bb_i2c: BitBangI2c,
    pub i2c1: StmI2c,
    pub i2c2: StmI2c,
    pub adc1: StmAdc,
    pub dma1: StmDma,
    pub dma2: StmDma,
    pub crc: StmCrc,
    pub timers: HashMap<u32, StmTimer>,

    // Diagnostics & cycle clock
    pub total_cycles: u64,
    pub unmodeled_bases: BTreeSet<u32>,
    pub systick_count: u64,
    pub gpio_pin_toggles: [[u32; 16]; 3],
    pub pb10_11_trace: Vec<(u8, u8, bool, bool)>,
    pub exti_writes: Vec<(u32, u32)>,
    pub usart2_tx_count: u64,
    pub i2c1_writes: u64,

    // Closed-loop actuator handles & tach phase accumulators
    pub pump_wiper_left: Arc<AtomicU8>,
    pub pump_wiper_right: Arc<AtomicU8>,
    pub top_fan_tach_phase: f32,
    pub bot_fan_tach_phase: f32,
}

impl Default for Stm32F0Bus {
    fn default() -> Self {
        Self::new(Arc::new(Mutex::new(ThermalPlant::default())))
    }
}

impl Stm32F0Bus {
    pub fn new(plant: Arc<Mutex<ThermalPlant>>) -> Self {
        let mut rcc = HashMap::new();
        rcc.insert(0x00, 0x0000_0083); // HSION | HSIRDY
        rcc.insert(0x34, 0x0000_0003); // HSI14ON | HSI14RDY
        let mut timers = HashMap::new();
        for base in [
            0x4000_0400, // TIM3
            0x4000_1000, // TIM6
            0x4000_2000, // TIM14
            0x4001_2C00, // TIM1
            0x4001_4000, // TIM15
            0x4001_4400, // TIM16
            0x4001_4800, // TIM17
        ] {
            timers.insert(base, StmTimer::default());
        }
        let mut bus = Self {
            flash: vec![0xFF; FLASH_SIZE],
            sram: vec![0x00; SRAM_SIZE],
            plant,
            syst_csr: 0x0000_0004,
            syst_rvr: 0,
            syst_cvr: 0,
            systick_pending: false,
            nvic_iser: 0,
            nvic_ispr: 0,
            nvic_ipr: [0; 32],
            scb_shpr3: 0,
            syscfg_cfgr1: 0,
            exti: StmExti::default(),
            rcc,
            flash_regs: HashMap::new(),
            gpio: HashMap::new(),
            generic_mmio: HashMap::new(),
            usart1: StmUsart::new(),
            usart2: StmUsart::new(),
            usart3: StmUsart::new(),
            onewire: OneWireBus::new(),
            bb_onewire: BitBangOneWire::new(),
            bb_i2c: BitBangI2c::new(0),
            i2c1: StmI2c::new(1),
            i2c2: StmI2c::new(2),
            adc1: StmAdc::default(),
            dma1: StmDma::default(),
            dma2: StmDma::default(),
            crc: StmCrc::default(),
            timers,
            total_cycles: 0,
            unmodeled_bases: BTreeSet::new(),
            systick_count: 0,
            gpio_pin_toggles: [[0; 16]; 3],
            pb10_11_trace: Vec::new(),
            exti_writes: Vec::new(),
            usart2_tx_count: 0,
            i2c1_writes: 0,
            pump_wiper_left: Arc::new(AtomicU8::new(0x40)),
            pump_wiper_right: Arc::new(AtomicU8::new(0x40)),
            top_fan_tach_phase: 0.0,
            bot_fan_tach_phase: 0.0,
        };
        bus.attach_default_pod4_devices();
        bus
    }

    /// Wire independent Pod 4 PCB I2C & 1-Wire devices and seed the CBOR `cal_info` flash page.
    pub fn attach_default_pod4_devices(&mut self) {
        let p = self.plant.clone();
        // 4 independent DS18B20 1-Wire sensors on PB15 (bit-banged 1-Wire bus)
        let rom_l = ds18b20_rom_id(0x01);
        let rom_r = ds18b20_rom_id(0x02);
        let rom_hs = ds18b20_rom_id(0x03);
        let rom_amb = ds18b20_rom_id(0x04);
        self.bb_onewire.attach(Ds18b20Sensor::new("tempLeft", rom_l, TempChannel::LeftSupply, p.clone()));
        self.bb_onewire.attach(Ds18b20Sensor::new("tempRight", rom_r, TempChannel::RightSupply, p.clone()));
        self.bb_onewire.attach(Ds18b20Sensor::new("tempHeatsink", rom_hs, TempChannel::Heatsink, p.clone()));
        self.bb_onewire.attach(Ds18b20Sensor::new("tempAmbient", rom_amb, TempChannel::HubAmbient, p.clone()));

        // Seed STM32 Flash calibration page at 0x0803_F000 with CBOR map
        let cal_cbor = encode_pod4_cal_info_cbor(rom_l, rom_r, rom_hs, rom_amb, 0.84, 0.81);
        let cal_off = (CAL_FLASH_ADDR - FLASH_BASE) as usize;
        self.flash[cal_off..cal_off + cal_cbor.len()].copy_from_slice(&cal_cbor);

        // Bit-banged I2C bus 0 (PB10 SCL / PB11 SDA): FDC1004 capwater, SHT3x condensation, flowrate
        self.bb_i2c.attach(0x50, Box::new(Fdc1004Device::new(p.clone())));
        self.bb_i2c.attach(0x44, Box::new(ShtSensor::new(p.clone())));
        self.bb_i2c.attach(0x48, Box::new(TmpSensor::new("tmp-flow-l", TempChannel::LeftReturn, p.clone())));
        self.bb_i2c.attach(0x49, Box::new(TmpSensor::new("tmp-flow-r", TempChannel::RightReturn, p.clone())));

        // Hardware I2C1 / I2C2 devices
        self.i2c1.attach(0x44, Box::new(ShtSensor::new(p.clone())));
        self.i2c1.attach(0x50, Box::new(Fdc1004Device::new(p.clone())));
        self.i2c2.attach(0x44, Box::new(ShtSensor::new(p)));
        self.i2c2.attach(
            0x2C,
            Box::new(DigipotDevice::with_shared("ad5121-l", self.pump_wiper_left.clone())),
        );
        self.i2c2.attach(
            0x2F,
            Box::new(DigipotDevice::with_shared("ad5121-r", self.pump_wiper_right.clone())),
        );
    }

    /// Closed-loop 1ms physical tick using the verified Pod 4 Frozen PCB pinout:
    /// - Left TEC PH/EN H-bridge: `TIM3_CH1` (`PB4`) PWM + `PB3` DIR + `PB8` nEN -> `ADC_CH4` (`PA4`)
    /// - Right TEC PH/EN H-bridge: `TIM3_CH2` (`PB5`) PWM + `PB2` DIR + `PB9` nEN -> `ADC_CH5` (`PA5`)
    /// - Fans: `TIM1_CH1` (`PA8`, bottom) / `TIM1_CH4` (`PA11`, top) -> `EXTI` tachs on lines 11–13 (`IRQ 7`)
    /// - Pumps: `PB6`/`PB7` enable + `AD5121` (`I2C2:0x2C`/`0x2F`) -> `ADC_CH6..9`
    fn sync_closed_loop_1ms(&mut self) {
        let tim_duty = |base: u32, ch: usize| -> f32 {
            self.timers
                .get(&base)
                .map(|t| {
                    let denom = t.arr.saturating_add(1).max(1) as f32;
                    (t.ccr[ch] as f32 / denom).clamp(0.0, 1.0)
                })
                .unwrap_or(0.0)
        };
        let gpiob_odr = self.gpio.get(&(0x4800_0400 + 0x14)).copied().unwrap_or(0);
        let gpiob_bit = |pin: u32| -> bool { ((gpiob_odr >> pin) & 1) != 0 };

        // Left TEC full H-bridge (PWM=TIM3_CH1 PB4, INA=PB3, INB=PB8):
        // (INA=1, INB=0) -> +heat, (INA=0, INB=1) -> -cool, (1,1)=brake, (0,0)=coast
        let left_dir = match (gpiob_bit(3), gpiob_bit(8)) {
            (true, false) => 1.0,
            (false, true) => -1.0,
            _ => 0.0,
        };
        let left_drive = (left_dir * tim_duty(0x4000_0400, 0)).clamp(-1.0, 1.0);

        // Right TEC full H-bridge (PWM=TIM3_CH2 PB5, INA=PB2, INB=PB9):
        let right_dir = match (gpiob_bit(2), gpiob_bit(9)) {
            (true, false) => 1.0,
            (false, true) => -1.0,
            _ => 0.0,
        };
        let right_drive = (right_dir * tim_duty(0x4000_0400, 1)).clamp(-1.0, 1.0);

        // Fans: TIM1_CH1 (PA8, ccr[0]) = bottom fan; TIM1_CH4 (PA11, ccr[3]) / TIM14_CH1 (PA7) = top fan
        let bot_fan = tim_duty(0x4001_2C00, 0);
        let top_fan = tim_duty(0x4001_2C00, 3).max(tim_duty(0x4000_2000, 0));

        // Pumps: PB6 (left) / PB7 (right) + AD5121 digipots
        let wl = self.pump_wiper_left.load(Ordering::Relaxed);
        let wr = self.pump_wiper_right.load(Ordering::Relaxed);
        let left_pump = if gpiob_bit(6) || left_drive.abs() > 0.01 || wl != 0x40 { 0.6 } else { 0.0 };
        let right_pump = if gpiob_bit(7) || right_drive.abs() > 0.01 || wr != 0x40 { 0.6 } else { 0.0 };

        if let Ok(mut p) = self.plant.try_lock() {
            p.left_tec_drive = left_drive;
            p.right_tec_drive = right_drive;
            p.left_pump_duty = left_pump;
            p.right_pump_duty = right_pump;
            p.top_fan_duty = top_fan;
            p.bottom_fan_duty = bot_fan;
            p.step(0.001);
        }

        // Exact Pod 4 ADC1 channel map (CHSELR = 0x303FF -> 0..9, 16, 17):
        // CH0=solenoid I, CH3=float valve I, CH4=TEC Left I, CH5=TEC Right I,
        // CH6=Pump Right V, CH7=Pump Right I, CH8=Pump Left I, CH9=Pump Left V.
        let tec_l_adc = (2048.0 + left_drive * 9.5 * 55.0).clamp(100.0, 3995.0) as u16;
        let tec_r_adc = (2048.0 + right_drive * 9.5 * 55.0).clamp(100.0, 3995.0) as u16;
        self.adc1.channel_values[0] = 600;
        self.adc1.channel_values[3] = 600;
        self.adc1.channel_values[4] = tec_l_adc;
        self.adc1.channel_values[5] = tec_r_adc;
        self.adc1.channel_values[6] = if right_pump > 0.0 { 1200 } else { 400 };
        self.adc1.channel_values[7] = 350;
        self.adc1.channel_values[8] = 350;
        self.adc1.channel_values[9] = if left_pump > 0.0 { 1200 } else { 400 };

        // Generate 2-pulses/rev fan tach pulses on EXTI lines (line 13 = top fan, line 11/12 = bottom fan) -> IRQ 7
        let top_rpm = top_fan * 1900.0;
        let bot_rpm = bot_fan * 1800.0;
        self.top_fan_tach_phase += (top_rpm * 2.0 / 60.0) * 0.001;
        if self.top_fan_tach_phase >= 1.0 {
            self.top_fan_tach_phase -= 1.0;
            if let Some(irq) = self.exti.trigger_line(13) {
                self.nvic_ispr |= 1 << irq;
            }
        }
        self.bot_fan_tach_phase += (bot_rpm * 2.0 / 60.0) * 0.001;
        if self.bot_fan_tach_phase >= 1.0 {
            self.bot_fan_tach_phase -= 1.0;
            for line in [11u8, 12u8] {
                if let Some(irq) = self.exti.trigger_line(line) {
                    self.nvic_ispr |= 1 << irq;
                }
            }
        }
    }

    /// Notify bit-banged GPIOB devices (PB15 = 1-Wire, PB10/PB11 = SW I2C) on MODER/ODR/BSRR/BRR updates.
    fn sync_gpiob_bitbang(&mut self) {
        const GPIOB: u32 = 0x4800_0400;
        let moder = self.gpio.get(&GPIOB).copied().unwrap_or(0);
        let odr = self.gpio.get(&(GPIOB + 0x14)).copied().unwrap_or(0);

        // PB15: 1-Wire open-drain (driven low when output mode == 1 and ODR bit == 0)
        let pb15_mode = (moder >> 30) & 3;
        let pb15_low = pb15_mode == 1 && ((odr >> 15) & 1) == 0;
        self.bb_onewire.on_pin_change(pb15_low, self.total_cycles);

        // PB11 (SCL) / PB10 (SDA): Pod 4 bit-banged I2C bus 0 toggles MODER bit 0 (|= 1 low, &= ~1 high)
        // with ODR=0 even after AF init leaves bit 1 set.
        let pb10_mode = ((moder >> 20) & 3) as u8;
        let pb11_mode = ((moder >> 22) & 3) as u8;
        let sda_hi = !((pb10_mode & 1) == 1 && ((odr >> 10) & 1) == 0);
        let scl_hi = !((pb11_mode & 1) == 1 && ((odr >> 11) & 1) == 0);
        if self.pb10_11_trace.len() < 48 {
            let entry = (pb10_mode, pb11_mode, sda_hi, scl_hi);
            if self.pb10_11_trace.last().copied() != Some(entry) {
                self.pb10_11_trace.push(entry);
            }
        }
        self.bb_i2c.on_pins(scl_hi, sda_hi);
    }

    pub fn load_bbin(&mut self, bbin: &[u8]) {
        let start = (BBIN_LOAD_ADDR - FLASH_BASE) as usize;
        let len = bbin.len().min(self.flash.len().saturating_sub(start));
        self.flash[start..start + len].copy_from_slice(&bbin[..len]);
        let vec_off = (BBIN_VECTOR_ADDR - FLASH_BASE) as usize;
        if vec_off + 0x100 <= self.flash.len() {
            let vtab = self.flash[vec_off..vec_off + 0x100].to_vec();
            self.flash[0..0x100].copy_from_slice(&vtab);
        }
    }

    fn service_adc_dma(&mut self) {
        let ch = self.dma1.ch[0].clone();
        if (ch.ccr & 1) == 0 || ch.cpar != 0x4001_2440 || ch.cndtr == 0 {
            return;
        }
        let msize = (ch.ccr >> 10) & 3;
        let minc = (ch.ccr & (1 << 7)) != 0;
        let circ = (ch.ccr & (1 << 5)) != 0;
        let step = match msize {
            0 => 1u32,
            1 => 2u32,
            _ => 4u32,
        };
        let mut dst = ch.cmar;
        for _ in 0..ch.cndtr {
            let sample = self.adc1.next_channel();
            match msize {
                0 => {
                    self.write_mem8(dst, sample as u8);
                }
                1 => {
                    let [b0, b1] = sample.to_le_bytes();
                    self.write_mem8(dst, b0);
                    self.write_mem8(dst.wrapping_add(1), b1);
                }
                _ => {
                    for (k, b) in (sample as u32).to_le_bytes().into_iter().enumerate() {
                        self.write_mem8(dst.wrapping_add(k as u32), b);
                    }
                }
            }
            if minc {
                dst = dst.wrapping_add(step);
            }
        }
        if !circ {
            self.dma1.ch[0].cndtr = 0;
        }
        // Set GIF1 | TCIF1 | HTIF1 (bits 0, 1, 2)
        self.dma1.isr |= 0x07;
    }

    #[inline]
    fn sram_remapped(&self) -> bool {
        (self.syscfg_cfgr1 & 3) == 3
    }

    fn read_mem8(&self, addr: u32) -> Option<u8> {
        if addr < 0x0004_0000 {
            if self.sram_remapped() && (addr as usize) < self.sram.len() {
                return Some(self.sram[addr as usize]);
            }
            return self.flash.get(addr as usize).copied();
        }
        if (FLASH_BASE..FLASH_BASE + FLASH_SIZE as u32).contains(&addr) {
            return Some(self.flash[(addr - FLASH_BASE) as usize]);
        }
        if (SRAM_BASE..SRAM_BASE + SRAM_SIZE as u32).contains(&addr) {
            return Some(self.sram[(addr - SRAM_BASE) as usize]);
        }
        if (0x1FFF_F7A0..0x1FFF_F800).contains(&addr) {
            let v: u16 = match addr & !1 {
                0x1FFF_F7B8 => 1765,
                0x1FFF_F7BA => 1525,
                0x1FFF_F7C2 => 1320,
                0x1FFF_F7CC => 256,
                _ => 0x1234,
            };
            return Some(if (addr & 1) == 0 { v as u8 } else { (v >> 8) as u8 });
        }
        None
    }

    fn write_mem8(&mut self, addr: u32, val: u8) -> bool {
        if addr < 0x0000_8000 && self.sram_remapped() {
            self.sram[addr as usize] = val;
            return true;
        }
        if (SRAM_BASE..SRAM_BASE + SRAM_SIZE as u32).contains(&addr) {
            self.sram[(addr - SRAM_BASE) as usize] = val;
            return true;
        }
        false
    }

    fn read_mmio32(&mut self, addr: u32) -> u32 {
        let base = addr & 0xFFFF_FC00;
        let off = addr & 0x3FF;
        match base {
            0xE000_E000 => match addr {
                0xE000_E010 => {
                    let v = self.syst_csr;
                    self.syst_csr &= !(1 << 16);
                    v
                }
                0xE000_E014 => self.syst_rvr,
                0xE000_E018 => self.syst_cvr,
                0xE000_E01C => 48_000,
                0xE000_E100 | 0xE000_E180 => self.nvic_iser,
                0xE000_E200 | 0xE000_E280 => self.nvic_ispr,
                0xE000_E400..=0xE000_E41F => {
                    let idx = ((addr - 0xE000_E400) as usize) & !3;
                    u32::from_le_bytes([
                        self.nvic_ipr[idx],
                        self.nvic_ipr[idx + 1],
                        self.nvic_ipr[idx + 2],
                        self.nvic_ipr[idx + 3],
                    ])
                }
                _ => self.generic_mmio.get(&addr).copied().unwrap_or(0),
            },
            0xE000_EC00 => match addr {
                0xE000_ED00 => 0x410C_C200,
                0xE000_ED20 => self.scb_shpr3,
                _ => self.generic_mmio.get(&addr).copied().unwrap_or(0),
            },
            0x4002_0000 => self.dma1.read(off),
            0x4002_0400 => self.dma2.read(off),
            0x4002_1000 => self.rcc.get(&off).copied().unwrap_or(0),
            0x4002_2000 => self.flash_regs.get(&off).copied().unwrap_or(0),
            0x4002_3000 => self.crc.read(off),
            0x4001_0000 => {
                if off == 0 {
                    self.syscfg_cfgr1
                } else {
                    self.generic_mmio.get(&addr).copied().unwrap_or(0)
                }
            }
            0x4001_0400 => self.exti.read(off),
            0x4001_3800 => self.usart1.read(off),
            0x4000_4400 => self.usart2.read(off),
            0x4000_4800 => self.usart3.read(off),
            0x4000_5400 => self.i2c1.read(off),
            0x4000_5800 => self.i2c2.read(off),
            0x4001_2400 => self.adc1.read(off),
            0x4000_0400 | 0x4000_1000 | 0x4000_2000 | 0x4001_2C00 | 0x4001_4000 | 0x4001_4400
            | 0x4001_4800 => self.timers.get(&base).map(|t| t.read(off)).unwrap_or(0),
            0x4800_0000..=0x4800_1400 => {
                if off == 0x10 {
                    // Open-drain / input / pull-up pins idle HIGH (pull-up resistors on I2C/1-Wire);
                    // push-pull output pins return ODR.
                    let moder = self.gpio.get(&base).copied().unwrap_or(0);
                    let otyper = self.gpio.get(&(base + 0x04)).copied().unwrap_or(0);
                    let odr = self.gpio.get(&(base + 0x14)).copied().unwrap_or(0);
                    let mut idr = 0u32;
                    for pin in 0..16u32 {
                        let mode = (moder >> (pin * 2)) & 3;
                        let od = (otyper >> pin) & 1 != 0;
                        let out_hi = (odr >> pin) & 1 != 0;
                        let bit = match mode {
                            0 => true,              // input: pulled high
                            1 if od => out_hi,      // open-drain output: high when released, low when driven 0
                            1 => out_hi,            // push-pull output
                            2 => true,              // AF (I2C/UART): idle high
                            _ => false,             // analog
                        };
                        if bit {
                            idr |= 1 << pin;
                        }
                    }
                    // Overlay electrical open-drain slave drives on GPIOB (PB15 = 1-Wire, PB10 = SW I2C SDA)
                    if base == 0x4800_0400 {
                        if !self.bb_onewire.sample_line_high(self.total_cycles) {
                            idr &= !(1 << 15);
                        }
                        // PB10 is SW I2C SDA; release HIGH when master isn't driving low, unless slave pulls low
                        let pb10_mode = (moder >> 20) & 3;
                        let pb10_low = (pb10_mode & 1) == 1 && ((odr >> 10) & 1) == 0;
                        if !pb10_low && self.bb_i2c.slave_sda_high() {
                            idr |= 1 << 10;
                        } else {
                            idr &= !(1 << 10);
                        }
                        // PB11 is SW I2C SCL
                        let pb11_mode = (moder >> 22) & 3;
                        let pb11_low = (pb11_mode & 1) == 1 && ((odr >> 11) & 1) == 0;
                        if !pb11_low {
                            idr |= 1 << 11;
                        } else {
                            idr &= !(1 << 11);
                        }
                    }
                    idr
                } else {
                    self.gpio.get(&addr).copied().unwrap_or(0)
                }
            }
            _ => {
                if (0x4000_0000..0x6000_0000).contains(&addr) {
                    self.unmodeled_bases.insert(base);
                }
                self.generic_mmio.get(&addr).copied().unwrap_or(0)
            }
        }
    }

    fn write_mmio32(&mut self, addr: u32, val: u32) {
        let base = addr & 0xFFFF_FC00;
        let off = addr & 0x3FF;
        match base {
            0xE000_E000 => match addr {
                0xE000_E010 => self.syst_csr = (self.syst_csr & (1 << 16)) | (val & 0x7),
                0xE000_E014 => self.syst_rvr = val & 0x00FF_FFFF,
                0xE000_E018 => {
                    self.syst_cvr = 0;
                    self.syst_csr &= !(1 << 16);
                }
                0xE000_E100 => self.nvic_iser |= val,
                0xE000_E180 => self.nvic_iser &= !val,
                0xE000_E200 => self.nvic_ispr |= val,
                0xE000_E280 => self.nvic_ispr &= !val,
                0xE000_E400..=0xE000_E41F => {
                    let idx = ((addr - 0xE000_E400) as usize) & !3;
                    let b = val.to_le_bytes();
                    self.nvic_ipr[idx..idx + 4].copy_from_slice(&b);
                }
                _ => {
                    self.generic_mmio.insert(addr, val);
                }
            },
            0xE000_EC00 => match addr {
                0xE000_ED20 => self.scb_shpr3 = val,
                _ => {
                    self.generic_mmio.insert(addr, val);
                }
            },
            0x4002_0000 => {
                if let Some(ch_idx) = self.dma1.write(off, val) {
                    if ch_idx == 0 {
                        self.service_adc_dma();
                    }
                }
            }
            0x4002_0400 => {
                let _ = self.dma2.write(off, val);
            }
            0x4002_1000 => {
                let mut v = val;
                match off {
                    0x00 => {
                        if (v & (1 << 0)) != 0 {
                            v |= 1 << 1;
                        }
                        if (v & (1 << 16)) != 0 {
                            v |= 1 << 17;
                        }
                        if (v & (1 << 24)) != 0 {
                            v |= 1 << 25;
                        }
                    }
                    0x04 => {
                        let sw = v & 3;
                        v = (v & !0xC) | (sw << 2);
                    }
                    0x20 => {
                        if (v & 1) != 0 {
                            v |= 2;
                        }
                    }
                    0x24 => {
                        if (v & 1) != 0 {
                            v |= 2;
                        }
                    }
                    0x34 => {
                        if (v & 1) != 0 {
                            v |= 2;
                        }
                        if (v & (1 << 16)) != 0 {
                            v |= 1 << 17;
                        }
                    }
                    _ => {}
                }
                self.rcc.insert(off, v);
            }
            0x4002_2000 => {
                self.flash_regs.insert(off, val);
            }
            0x4002_3000 => self.crc.write(off, val),
            0x4001_0000 => {
                if off == 0 {
                    self.syscfg_cfgr1 = val;
                } else {
                    self.generic_mmio.insert(addr, val);
                }
            }
            0x4001_0400 => {
                if self.exti_writes.len() < 32 {
                    self.exti_writes.push((off, val));
                }
                self.exti.write(off, val);
            }
            0x4001_3800 => self.usart1.write(off, val),
            0x4000_4400 => {
                self.usart2.write(off, val);
                if off == 0x28 {
                    self.usart2_tx_count += 1;
                    // Half-duplex 1-Wire over USART2: BRR >= 1000 is ~9600 baud reset pulse,
                    // BRR < 1000 is ~115200 baud bit slot.
                    let is_reset = self.usart2.brr >= 1000;
                    let rx = self.onewire.transfer_uart_byte((val & 0xFF) as u8, is_reset);
                    self.usart2.push_rx(&[rx]);
                    self.usart2.tx_out.clear();
                }
            }
            0x4000_4800 => self.usart3.write(off, val),
            0x4000_5400 => {
                self.i2c1_writes += 1;
                self.i2c1.write(off, val);
            }
            0x4000_5800 => self.i2c2.write(off, val),
            0x4001_2400 => {
                if self.adc1.write(off, val) {
                    self.service_adc_dma();
                }
            }
            0x4000_0400 | 0x4000_1000 | 0x4000_2000 | 0x4001_2C00 | 0x4001_4000 | 0x4001_4400
            | 0x4001_4800 => {
                if let Some(t) = self.timers.get_mut(&base) {
                    t.write(off, val);
                }
            }
            0x4800_0000..=0x4800_1400 => {
                let port_idx = ((base - 0x4800_0000) / 0x400) as usize;
                match off {
                    0x18 => {
                        if port_idx < 3 {
                            let mask = ((val & 0xFFFF) | ((val >> 16) & 0xFFFF)) as u16;
                            for pin in 0..16 {
                                if (mask & (1 << pin)) != 0 {
                                    self.gpio_pin_toggles[port_idx][pin] += 1;
                                }
                            }
                        }
                        let odr = self.gpio.entry(base + 0x14).or_insert(0);
                        *odr = (*odr & !((val >> 16) & 0xFFFF)) | (val & 0xFFFF);
                    }
                    0x28 => {
                        if port_idx < 3 {
                            let mask = (val & 0xFFFF) as u16;
                            for pin in 0..16 {
                                if (mask & (1 << pin)) != 0 {
                                    self.gpio_pin_toggles[port_idx][pin] += 1;
                                }
                            }
                        }
                        let odr = self.gpio.entry(base + 0x14).or_insert(0);
                        *odr &= !(val & 0xFFFF);
                    }
                    _ => {
                        self.gpio.insert(addr, val);
                    }
                }
                if base == 0x4800_0400 && matches!(off, 0x00 | 0x14 | 0x18 | 0x28) {
                    self.sync_gpiob_bitbang();
                }
            }
            _ => {
                if base == 0x4001_0400 && self.exti_writes.len() < 32 {
                    self.exti_writes.push((off, val));
                }
                if (0x4000_0000..0x6000_0000).contains(&addr) {
                    self.unmodeled_bases.insert(base);
                }
                self.generic_mmio.insert(addr, val);
            }
        }
    }
}

impl Bus for Stm32F0Bus {
    fn read8(&mut self, addr: u32) -> u8 {
        if let Some(b) = self.read_mem8(addr) {
            return b;
        }
        let w = self.read_mmio32(addr & !3);
        ((w >> ((addr & 3) * 8)) & 0xFF) as u8
    }

    fn read16(&mut self, addr: u32) -> u16 {
        if let (Some(b0), Some(b1)) = (self.read_mem8(addr), self.read_mem8(addr.wrapping_add(1))) {
            return u16::from_le_bytes([b0, b1]);
        }
        let w = self.read_mmio32(addr & !3);
        ((w >> ((addr & 2) * 8)) & 0xFFFF) as u16
    }

    fn read32(&mut self, addr: u32) -> u32 {
        if let (Some(b0), Some(b1), Some(b2), Some(b3)) = (
            self.read_mem8(addr),
            self.read_mem8(addr.wrapping_add(1)),
            self.read_mem8(addr.wrapping_add(2)),
            self.read_mem8(addr.wrapping_add(3)),
        ) {
            return u32::from_le_bytes([b0, b1, b2, b3]);
        }
        self.read_mmio32(addr)
    }

    fn write8(&mut self, addr: u32, val: u8) {
        if self.write_mem8(addr, val) {
            return;
        }
        let aligned = addr & !3;
        if matches!(aligned, 0x4001_3828 | 0x4000_4428 | 0x4000_4828 | 0x4000_5428 | 0x4000_5828) {
            self.write_mmio32(aligned, val as u32);
            return;
        }
        let shift = (addr & 3) * 8;
        let cur = self.read_mmio32(aligned);
        let next = (cur & !(0xFF << shift)) | ((val as u32) << shift);
        self.write_mmio32(aligned, next);
    }

    fn write16(&mut self, addr: u32, val: u16) {
        let [b0, b1] = val.to_le_bytes();
        if self.write_mem8(addr, b0) {
            self.write_mem8(addr.wrapping_add(1), b1);
            return;
        }
        let aligned = addr & !3;
        let shift = (addr & 2) * 8;
        let cur = self.read_mmio32(aligned);
        let next = (cur & !(0xFFFF << shift)) | ((val as u32) << shift);
        self.write_mmio32(aligned, next);
    }

    fn write32(&mut self, addr: u32, val: u32) {
        let [b0, b1, b2, b3] = val.to_le_bytes();
        if self.write_mem8(addr, b0) {
            self.write_mem8(addr.wrapping_add(1), b1);
            self.write_mem8(addr.wrapping_add(2), b2);
            self.write_mem8(addr.wrapping_add(3), b3);
            return;
        }
        self.write_mmio32(addr, val);
    }

    fn tick(&mut self, cycles: u32, primask: bool, active_exc: u8) -> Option<u8> {
        if cycles > 0 {
            self.total_cycles = self.total_cycles.wrapping_add(cycles as u64);
            if (self.syst_csr & 1) != 0 && self.syst_rvr > 0 {
                if self.syst_cvr == 0 {
                    self.syst_cvr = self.syst_rvr;
                }
                if cycles >= self.syst_cvr {
                    let rem = cycles - self.syst_cvr;
                    self.syst_cvr = self.syst_rvr.saturating_sub(rem % (self.syst_rvr + 1));
                    self.syst_csr |= 1 << 16;
                    self.systick_count += 1;
                    if (self.syst_csr & 2) != 0 {
                        self.systick_pending = true;
                    }
                    // Closed-loop 1ms physical tick + continuous circular ADC1 DMA refresh!
                    self.sync_closed_loop_1ms();
                    if (self.adc1.cr & (1 << 2)) != 0 && (self.adc1.cfgr1 & 1) != 0 {
                        self.adc1.scan_idx = 0;
                        self.service_adc_dma();
                    }
                } else {
                    self.syst_cvr -= cycles;
                }
            }

            for (&base, tim) in &mut self.timers {
                if tim.tick(cycles) && base == 0x4000_0400 {
                    self.nvic_ispr |= 1 << 16;
                }
            }
        }

        if self.usart1.irq_asserted() {
            self.nvic_ispr |= 1 << 27;
        }
        if self.usart2.irq_asserted() {
            self.nvic_ispr |= 1 << 28;
        }

        if primask || active_exc != 0 {
            return None;
        }

        if self.systick_pending {
            return Some(15);
        }
        let active_irqs = self.nvic_iser & self.nvic_ispr;
        if active_irqs != 0 {
            let irq = active_irqs.trailing_zeros() as u8;
            return Some(16 + irq);
        }
        None
    }

    fn ack_exception(&mut self, exc: u8) {
        if exc == 15 {
            self.systick_pending = false;
        } else if exc >= 16 {
            let irq = exc - 16;
            self.nvic_ispr &= !(1u32 << irq);
            if irq == 27 {
                self.usart1.tx_pending_irq = false;
            } else if irq == 28 {
                self.usart2.tx_pending_irq = false;
            }
        }
    }
}
