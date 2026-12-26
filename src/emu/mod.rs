//! Pure-Rust ARMv6-M (Cortex-M0) + STM32F091 emulator for booting Pod 4 Frozen MCU firmware.
//!
//! SPDX-License-Identifier: GPL-3.0-only

pub mod cpu;
pub mod devices;
pub mod i2c;
pub mod onewire;
pub mod periph;

use std::sync::{Arc, Mutex};

use crate::emu::cpu::{CortexM0, StepError};
use crate::emu::devices::ThermalPlant;
use crate::emu::periph::{Stm32F0Bus, BBIN_VECTOR_ADDR};
use crate::protocol::frame::FrameDecoder;
use crate::protocol::frozen::{self, FrozenPacket};

/// Top-level Frozen MCU emulator instance.
pub struct FrozenEmulator {
    pub cpu: CortexM0,
    pub bus: Stm32F0Bus,
    pub usart1_dec: FrameDecoder,
    pub usart2_dec: FrameDecoder,
    pub decoded_packets: Vec<(&'static str, FrozenPacket)>,
}

impl FrozenEmulator {
    pub fn from_bbin(bbin: &[u8]) -> Self {
        Self::from_bbin_with_plant(bbin, Arc::new(Mutex::new(ThermalPlant::default())))
    }

    pub fn from_bbin_with_plant(bbin: &[u8], plant: Arc<Mutex<ThermalPlant>>) -> Self {
        let mut bus = Stm32F0Bus::new(plant);
        bus.load_bbin(bbin);
        let mut cpu = CortexM0::new();
        cpu.reset_at(&mut bus, BBIN_VECTOR_ADDR);
        Self {
            cpu,
            bus,
            usart1_dec: FrameDecoder::new(),
            usart2_dec: FrameDecoder::new(),
            decoded_packets: Vec::new(),
        }
    }

    /// Inject a framed host command into USART1 (Pod 4 host control UART).
    pub fn send_host_frame(&mut self, frame: &[u8]) {
        self.bus.usart1.push_rx(frame);
    }

    /// Run `steps` CPU instructions, decoding any emitted Frozen protocol packets and returning raw USART1 TX bytes.
    pub fn run_steps_raw(&mut self, steps: u64) -> Result<Vec<u8>, StepError> {
        let mut raw_tx = Vec::new();
        for _ in 0..steps {
            self.cpu.step(&mut self.bus)?;
            if !self.bus.usart1.tx_out.is_empty() {
                let bytes = self.bus.usart1.take_tx();
                raw_tx.extend_from_slice(&bytes);
                self.usart1_dec.push(&bytes);
                while let Some(payload) = self.usart1_dec.next_payload() {
                    if let Some(pkt) = frozen::parse_packet(&payload) {
                        self.decoded_packets.push(("usart1", pkt));
                    }
                }
            }
            if !self.bus.usart2.tx_out.is_empty() {
                let bytes = self.bus.usart2.take_tx();
                self.usart2_dec.push(&bytes);
                while let Some(payload) = self.usart2_dec.next_payload() {
                    if let Some(pkt) = frozen::parse_packet(&payload) {
                        self.decoded_packets.push(("usart2", pkt));
                    }
                }
            }
        }
        Ok(raw_tx)
    }

    /// Run `steps` CPU instructions, decoding any emitted Frozen protocol packets.
    pub fn run_steps(&mut self, steps: u64) -> Result<(), StepError> {
        self.run_steps_raw(steps).map(|_| ())
    }

    pub fn drain_packets(&mut self) -> Vec<(&'static str, FrozenPacket)> {
        std::mem::take(&mut self.decoded_packets)
    }
}
