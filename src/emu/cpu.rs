//! Hand-rolled ARMv6-M (Cortex-M0 / M0+) CPU core for emulating STM32F0 firmware.
//!
//! Implements the full ARMv6-M Thumb-1 16-bit instruction set plus the 32-bit
//! `BL`, `MRS`, `MSR`, and barrier (`DMB`/`DSB`/`ISB`) instructions, along with
//! hardware exception stacking/unstacking (`EXC_RETURN`) and `SysTick`/NVIC
//! interrupt dispatch.
//!
//! SPDX-License-Identifier: GPL-3.0-only

/// Memory & peripheral bus interface seen by the Cortex-M0 core.
pub trait Bus {
    fn read8(&mut self, addr: u32) -> u8;
    fn read16(&mut self, addr: u32) -> u16;
    fn read32(&mut self, addr: u32) -> u32;
    fn write8(&mut self, addr: u32, val: u8);
    fn write16(&mut self, addr: u32, val: u16);
    fn write32(&mut self, addr: u32, val: u32);

    /// Advance timers, SysTick, USARTs, and return highest-priority pending
    /// exception number (15 = SysTick, 16..47 = IRQ0..IRQ31) if ready to fire.
    fn tick(&mut self, cycles: u32, primask: bool, active_exc: u8) -> Option<u8>;

    /// Acknowledge exception entry (clear NVIC pending bit / SysTick pending).
    fn ack_exception(&mut self, exc: u8);

    /// Vector table base address (0x0000_0000, aliased to SRAM when SYSCFG MEM_MODE=3).
    fn vector_base(&self) -> u32 {
        0x0000_0000
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepError {
    UndefinedInstruction { pc: u32, hw1: u16, hw2: Option<u16> },
    Breakpoint { pc: u32, imm: u8 },
    Lockup { pc: u32 },
}

/// Pure-Rust ARMv6-M (Cortex-M0) processor state.
#[derive(Debug, Clone)]
pub struct CortexM0 {
    /// General-purpose registers r0..r12, SP (r13), LR (r14), PC (r15).
    pub r: [u32; 16],
    pub msp: u32,
    pub psp: u32,
    pub n: bool,
    pub z: bool,
    pub c: bool,
    pub v: bool,
    /// Active exception number (`0` = Thread mode, `15` = SysTick, `16+n` = IRQn).
    pub ipsr: u8,
    pub primask: bool,
    pub control: u32,
    pub wfi: bool,
    pub cycles: u64,
    pub instructions: u64,
}

impl Default for CortexM0 {
    fn default() -> Self {
        Self::new()
    }
}

impl CortexM0 {
    pub fn new() -> Self {
        Self {
            r: [0; 16],
            msp: 0,
            psp: 0,
            n: false,
            z: false,
            c: false,
            v: false,
            ipsr: 0,
            primask: false,
            control: 0,
            wfi: false,
            cycles: 0,
            instructions: 0,
        }
    }

    /// Reset CPU using an explicit vector table base (e.g. `0x0800_A080` for an
    /// application image booted past a bootloader, or `0x0000_0000` for raw flash).
    pub fn reset_at(&mut self, bus: &mut impl Bus, vector_table_addr: u32) {
        self.r = [0; 16];
        let sp = bus.read32(vector_table_addr) & !3;
        let reset_vec = bus.read32(vector_table_addr + 4);
        self.msp = sp;
        self.psp = 0;
        self.r[13] = sp;
        self.r[14] = 0xFFFF_FFFF;
        self.r[15] = reset_vec & !1;
        self.n = false;
        self.z = false;
        self.c = false;
        self.v = false;
        self.ipsr = 0;
        self.primask = false;
        self.control = 0;
        self.wfi = false;
        self.cycles = 0;
        self.instructions = 0;
    }

    #[inline]
    pub fn xpsr(&self) -> u32 {
        ((self.n as u32) << 31)
            | ((self.z as u32) << 30)
            | ((self.c as u32) << 29)
            | ((self.v as u32) << 28)
            | (1 << 24) // Thumb bit T=1 always in ARMv6-M
            | (self.ipsr as u32 & 0x3F)
    }

    #[inline]
    pub fn set_xpsr(&mut self, val: u32) {
        self.n = (val >> 31) & 1 != 0;
        self.z = (val >> 30) & 1 != 0;
        self.c = (val >> 29) & 1 != 0;
        self.v = (val >> 28) & 1 != 0;
        self.ipsr = (val & 0x3F) as u8;
    }

    #[inline]
    fn set_nz(&mut self, res: u32) {
        self.n = (res as i32) < 0;
        self.z = res == 0;
    }

    #[inline]
    fn using_psp(&self) -> bool {
        self.ipsr == 0 && (self.control & 2) != 0
    }

    #[inline]
    fn sync_sp_to_bank(&mut self) {
        if self.using_psp() {
            self.psp = self.r[13];
        } else {
            self.msp = self.r[13];
        }
    }

    #[inline]
    fn load_sp_from_bank(&mut self) {
        self.r[13] = if self.using_psp() { self.psp } else { self.msp };
    }

    #[inline]
    fn cond_passed(&self, cond: u8) -> bool {
        match cond & 0xF {
            0x0 => self.z,                          // EQ
            0x1 => !self.z,                         // NE
            0x2 => self.c,                          // CS/HS
            0x3 => !self.c,                         // CC/LO
            0x4 => self.n,                          // MI
            0x5 => !self.n,                         // PL
            0x6 => self.v,                          // VS
            0x7 => !self.v,                         // VC
            0x8 => self.c && !self.z,               // HI
            0x9 => !self.c || self.z,               // LS
            0xA => self.n == self.v,                // GE
            0xB => self.n != self.v,                // LT
            0xC => !self.z && (self.n == self.v),   // GT
            0xD => self.z || (self.n != self.v),    // LE
            0xE | 0xF => true,                      // AL
            _ => unreachable!(),
        }
    }

    fn enter_exception(&mut self, bus: &mut impl Bus, exc: u8) {
        self.wfi = false;
        let from_thread = self.ipsr == 0;
        let use_psp = self.using_psp();
        self.sync_sp_to_bank();

        let frame_sp = if use_psp { self.psp } else { self.msp };
        let align_pad = (frame_sp & 4) != 0;
        let new_sp = (frame_sp.wrapping_sub(32)) & !7;
        let stacked_xpsr = self.xpsr() | ((align_pad as u32) << 9);

        bus.write32(new_sp, self.r[0]);
        bus.write32(new_sp + 4, self.r[1]);
        bus.write32(new_sp + 8, self.r[2]);
        bus.write32(new_sp + 12, self.r[3]);
        bus.write32(new_sp + 16, self.r[12]);
        bus.write32(new_sp + 20, self.r[14]);
        bus.write32(new_sp + 24, self.r[15]);
        bus.write32(new_sp + 28, stacked_xpsr);

        if use_psp {
            self.psp = new_sp;
        } else {
            self.msp = new_sp;
        }

        self.r[14] = if !from_thread {
            0xFFFF_FFF1
        } else if use_psp {
            0xFFFF_FFFD
        } else {
            0xFFFF_FFF9
        };

        self.ipsr = exc;
        self.r[13] = self.msp; // Handler mode always uses MSP
        let vec_addr = bus.vector_base().wrapping_add((exc as u32) * 4);
        let handler = bus.read32(vec_addr);
        self.r[15] = handler & !1;
        bus.ack_exception(exc);
        self.cycles += 12;
    }

    fn exit_exception(&mut self, bus: &mut impl Bus, exc_return: u32) {
        self.sync_sp_to_bank();
        let ret_to_thread = (exc_return & 0x8) != 0;
        let ret_to_psp = (exc_return & 0x4) != 0;
        let frame_sp = if ret_to_thread && ret_to_psp {
            self.psp
        } else {
            self.msp
        };

        self.r[0] = bus.read32(frame_sp);
        self.r[1] = bus.read32(frame_sp + 4);
        self.r[2] = bus.read32(frame_sp + 8);
        self.r[3] = bus.read32(frame_sp + 12);
        self.r[12] = bus.read32(frame_sp + 16);
        self.r[14] = bus.read32(frame_sp + 20);
        let ret_pc = bus.read32(frame_sp + 24);
        let stacked_xpsr = bus.read32(frame_sp + 28);
        let align_pad = ((stacked_xpsr >> 9) & 1) << 2;
        let restored_sp = frame_sp.wrapping_add(32).wrapping_add(align_pad);

        if ret_to_thread && ret_to_psp {
            self.psp = restored_sp;
        } else {
            self.msp = restored_sp;
        }

        self.set_xpsr(stacked_xpsr);
        if ret_to_thread {
            self.ipsr = 0;
        }
        self.load_sp_from_bank();
        self.r[15] = ret_pc & !1;
        self.cycles += 10;
    }

    #[inline]
    fn branch_or_exc_return(&mut self, bus: &mut impl Bus, target: u32) {
        if target >= 0xFFFF_FFF0 && self.ipsr != 0 {
            self.exit_exception(bus, target);
        } else {
            self.r[15] = target & !1;
        }
    }

    /// Execute one instruction (or advance a WFI slice) and service pending interrupts.
    pub fn step(&mut self, bus: &mut impl Bus) -> Result<u32, StepError> {
        if let Some(exc) = bus.tick(0, self.primask, self.ipsr) {
            self.enter_exception(bus, exc);
            return Ok(12);
        }

        if self.wfi {
            let cyc = 64;
            self.cycles += cyc as u64;
            if let Some(exc) = bus.tick(cyc, self.primask, self.ipsr) {
                self.enter_exception(bus, exc);
            }
            return Ok(cyc);
        }

        let pc = self.r[15];
        let hw1 = bus.read16(pc);
        let top5 = hw1 >> 11;
        let cyc = if matches!(top5, 0x1D..=0x1F) {
            let hw2 = bus.read16(pc.wrapping_add(2));
            self.r[15] = pc.wrapping_add(4);
            self.exec32(bus, pc, hw1, hw2)?
        } else {
            self.r[15] = pc.wrapping_add(2);
            self.exec16(bus, pc, hw1)?
        };

        self.instructions += 1;
        self.cycles += cyc as u64;
        if let Some(exc) = bus.tick(cyc, self.primask, self.ipsr) {
            self.enter_exception(bus, exc);
        }
        Ok(cyc)
    }

    fn exec32(&mut self, _bus: &mut impl Bus, pc: u32, hw1: u16, hw2: u16) -> Result<u32, StepError> {
        // BL <label>
        if (hw1 & 0xF800) == 0xF000 && (hw2 & 0xD000) == 0xD000 {
            let s = ((hw1 >> 10) & 1) as u32;
            let j1 = ((hw2 >> 13) & 1) as u32;
            let j2 = ((hw2 >> 11) & 1) as u32;
            let i1 = (!(j1 ^ s)) & 1;
            let i2 = (!(j2 ^ s)) & 1;
            let imm10 = (hw1 & 0x03FF) as u32;
            let imm11 = (hw2 & 0x07FF) as u32;
            let raw = (s << 24) | (i1 << 23) | (i2 << 22) | (imm10 << 12) | (imm11 << 1);
            let offset = if s != 0 { (raw | 0xFE00_0000) as i32 } else { raw as i32 };
            self.r[14] = pc.wrapping_add(4) | 1;
            self.r[15] = pc.wrapping_add(4).wrapping_add(offset as u32) & !1;
            return Ok(4);
        }

        // DSB / DMB / ISB
        if hw1 == 0xF3BF && (hw2 & 0xFF00) == 0x8F00 {
            return Ok(3);
        }

        // MSR <spec_reg>, Rn
        if (hw1 & 0xFFF0) == 0xF380 && (hw2 & 0xFF00) == 0x8800 {
            let rn = (hw1 & 0xF) as usize;
            let sysm = (hw2 & 0xFF) as u8;
            let val = self.r[rn];
            match sysm {
                0..=3 => {
                    self.n = (val >> 31) & 1 != 0;
                    self.z = (val >> 30) & 1 != 0;
                    self.c = (val >> 29) & 1 != 0;
                    self.v = (val >> 28) & 1 != 0;
                }
                8 => {
                    self.msp = val & !3;
                    if !self.using_psp() {
                        self.r[13] = self.msp;
                    }
                }
                9 => {
                    self.psp = val & !3;
                    if self.using_psp() {
                        self.r[13] = self.psp;
                    }
                }
                16 => self.primask = (val & 1) != 0,
                20 if self.ipsr == 0 => {
                    self.sync_sp_to_bank();
                    self.control = val & 2;
                    self.load_sp_from_bank();
                }
                _ => {}
            }
            return Ok(4);
        }

        // MRS Rd, <spec_reg>
        if hw1 == 0xF3EF && (hw2 & 0xF000) == 0x8000 {
            let rd = ((hw2 >> 8) & 0xF) as usize;
            let sysm = (hw2 & 0xFF) as u8;
            self.sync_sp_to_bank();
            let val = match sysm {
                0 => self.xpsr() & 0xF000_0000, // APSR
                1 => self.xpsr() & 0xF000_003F, // IAPSR
                2 => self.xpsr() & 0xF000_0000, // EAPSR
                3 => self.xpsr() & 0xF000_003F, // XPSR
                5 => self.ipsr as u32 & 0x3F,   // IPSR
                6 => 0,                         // EPSR reads as 0
                7 => self.ipsr as u32 & 0x3F,   // IEPSR
                8 => self.msp,
                9 => self.psp,
                16 => self.primask as u32,
                20 => self.control,
                _ => 0,
            };
            if rd < 13 {
                self.r[rd] = val;
            }
            return Ok(4);
        }

        Err(StepError::UndefinedInstruction {
            pc,
            hw1,
            hw2: Some(hw2),
        })
    }

    fn exec16(&mut self, bus: &mut impl Bus, pc: u32, hw: u16) -> Result<u32, StepError> {
        let pc_plus_4 = pc.wrapping_add(4);
        match hw >> 11 {
            // Shift (immediate), add, subtract, move, compare
            0x00 => {
                // LSLS Rd, Rm, #imm5
                let rd = (hw & 7) as usize;
                let rm = ((hw >> 3) & 7) as usize;
                let imm5 = ((hw >> 6) & 0x1F) as u32;
                let val = self.r[rm];
                let res = if imm5 == 0 {
                    val
                } else {
                    self.c = (val >> (32 - imm5)) & 1 != 0;
                    val << imm5
                };
                self.r[rd] = res;
                self.set_nz(res);
                Ok(1)
            }
            0x01 => {
                // LSRS Rd, Rm, #imm5
                let rd = (hw & 7) as usize;
                let rm = ((hw >> 3) & 7) as usize;
                let imm5 = ((hw >> 6) & 0x1F) as u32;
                let val = self.r[rm];
                let res = if imm5 == 0 {
                    self.c = (val >> 31) & 1 != 0;
                    0
                } else {
                    self.c = (val >> (imm5 - 1)) & 1 != 0;
                    val >> imm5
                };
                self.r[rd] = res;
                self.set_nz(res);
                Ok(1)
            }
            0x02 => {
                // ASRS Rd, Rm, #imm5
                let rd = (hw & 7) as usize;
                let rm = ((hw >> 3) & 7) as usize;
                let imm5 = ((hw >> 6) & 0x1F) as u32;
                let val = self.r[rm] as i32;
                let res = if imm5 == 0 {
                    self.c = val < 0;
                    if val < 0 { u32::MAX } else { 0 }
                } else {
                    self.c = ((val as u32) >> (imm5 - 1)) & 1 != 0;
                    (val >> imm5) as u32
                };
                self.r[rd] = res;
                self.set_nz(res);
                Ok(1)
            }
            0x03 => {
                let rd = (hw & 7) as usize;
                let rn = ((hw >> 3) & 7) as usize;
                let op = (hw >> 9) & 3;
                let a = self.r[rn];
                let (res, c, v) = match op {
                    0 => add_with_carry(a, self.r[((hw >> 6) & 7) as usize], false),
                    1 => add_with_carry(a, !self.r[((hw >> 6) & 7) as usize], true),
                    2 => add_with_carry(a, ((hw >> 6) & 7) as u32, false),
                    3 => add_with_carry(a, !(((hw >> 6) & 7) as u32), true),
                    _ => unreachable!(),
                };
                self.r[rd] = res;
                self.set_nz(res);
                self.c = c;
                self.v = v;
                Ok(1)
            }
            0x04 => {
                // MOVS Rd, #imm8
                let rd = ((hw >> 8) & 7) as usize;
                let res = (hw & 0xFF) as u32;
                self.r[rd] = res;
                self.set_nz(res);
                Ok(1)
            }
            0x05 => {
                // CMP Rn, #imm8
                let rn = ((hw >> 8) & 7) as usize;
                let imm8 = (hw & 0xFF) as u32;
                let (res, c, v) = add_with_carry(self.r[rn], !imm8, true);
                self.set_nz(res);
                self.c = c;
                self.v = v;
                Ok(1)
            }
            0x06 => {
                // ADDS Rdn, #imm8
                let rdn = ((hw >> 8) & 7) as usize;
                let imm8 = (hw & 0xFF) as u32;
                let (res, c, v) = add_with_carry(self.r[rdn], imm8, false);
                self.r[rdn] = res;
                self.set_nz(res);
                self.c = c;
                self.v = v;
                Ok(1)
            }
            0x07 => {
                // SUBS Rdn, #imm8
                let rdn = ((hw >> 8) & 7) as usize;
                let imm8 = (hw & 0xFF) as u32;
                let (res, c, v) = add_with_carry(self.r[rdn], !imm8, true);
                self.r[rdn] = res;
                self.set_nz(res);
                self.c = c;
                self.v = v;
                Ok(1)
            }
            0x08 => {
                if (hw & 0xFC00) == 0x4000 {
                    // Data-processing register (010000)
                    let rd = (hw & 7) as usize;
                    let rm = ((hw >> 3) & 7) as usize;
                    let op = (hw >> 6) & 0xF;
                    let a = self.r[rd];
                    let b = self.r[rm];
                    match op {
                        0x0 => {
                            let res = a & b;
                            self.r[rd] = res;
                            self.set_nz(res);
                        }
                        0x1 => {
                            let res = a ^ b;
                            self.r[rd] = res;
                            self.set_nz(res);
                        }
                        0x2 => {
                            let sh = b & 0xFF;
                            let res = if sh == 0 {
                                a
                            } else if sh < 32 {
                                self.c = (a >> (32 - sh)) & 1 != 0;
                                a << sh
                            } else if sh == 32 {
                                self.c = (a & 1) != 0;
                                0
                            } else {
                                self.c = false;
                                0
                            };
                            self.r[rd] = res;
                            self.set_nz(res);
                        }
                        0x3 => {
                            let sh = b & 0xFF;
                            let res = if sh == 0 {
                                a
                            } else if sh < 32 {
                                self.c = (a >> (sh - 1)) & 1 != 0;
                                a >> sh
                            } else if sh == 32 {
                                self.c = (a >> 31) & 1 != 0;
                                0
                            } else {
                                self.c = false;
                                0
                            };
                            self.r[rd] = res;
                            self.set_nz(res);
                        }
                        0x4 => {
                            let sh = b & 0xFF;
                            let sa = a as i32;
                            let res = if sh == 0 {
                                a
                            } else if sh < 32 {
                                self.c = (a >> (sh - 1)) & 1 != 0;
                                (sa >> sh) as u32
                            } else {
                                self.c = sa < 0;
                                if sa < 0 { u32::MAX } else { 0 }
                            };
                            self.r[rd] = res;
                            self.set_nz(res);
                        }
                        0x5 => {
                            let (res, c, v) = add_with_carry(a, b, self.c);
                            self.r[rd] = res;
                            self.set_nz(res);
                            self.c = c;
                            self.v = v;
                        }
                        0x6 => {
                            let (res, c, v) = add_with_carry(a, !b, self.c);
                            self.r[rd] = res;
                            self.set_nz(res);
                            self.c = c;
                            self.v = v;
                        }
                        0x7 => {
                            let sh = b & 0xFF;
                            let res = if sh == 0 {
                                a
                            } else {
                                let rsh = sh & 31;
                                if rsh == 0 {
                                    self.c = (a >> 31) & 1 != 0;
                                    a
                                } else {
                                    let r = a.rotate_right(rsh);
                                    self.c = (r >> 31) & 1 != 0;
                                    r
                                }
                            };
                            self.r[rd] = res;
                            self.set_nz(res);
                        }
                        0x8 => self.set_nz(a & b), // TST
                        0x9 => {
                            // RSBS Rd, Rn, #0  (negate b)
                            let (res, c, v) = add_with_carry(!b, 0, true);
                            self.r[rd] = res;
                            self.set_nz(res);
                            self.c = c;
                            self.v = v;
                        }
                        0xA => {
                            let (res, c, v) = add_with_carry(a, !b, true);
                            self.set_nz(res);
                            self.c = c;
                            self.v = v;
                        }
                        0xB => {
                            let (res, c, v) = add_with_carry(a, b, false);
                            self.set_nz(res);
                            self.c = c;
                            self.v = v;
                        }
                        0xC => {
                            let res = a | b;
                            self.r[rd] = res;
                            self.set_nz(res);
                        }
                        0xD => {
                            let res = a.wrapping_mul(b);
                            self.r[rd] = res;
                            self.set_nz(res);
                        }
                        0xE => {
                            let res = a & !b;
                            self.r[rd] = res;
                            self.set_nz(res);
                        }
                        0xF => {
                            let res = !b;
                            self.r[rd] = res;
                            self.set_nz(res);
                        }
                        _ => unreachable!(),
                    }
                    Ok(1)
                } else {
                    // Special data & branch exchange (010001)
                    let op = (hw >> 8) & 3;
                    let rm = ((hw >> 3) & 0xF) as usize;
                    let rdn = (((hw >> 4) & 8) | (hw & 7)) as usize;
                    let val_m = if rm == 15 { pc_plus_4 } else { self.r[rm] };
                    match op {
                        0 => {
                            // ADD Rdn, Rm (no flag update)
                            let val_n = if rdn == 15 { pc_plus_4 } else { self.r[rdn] };
                            let res = val_n.wrapping_add(val_m);
                            if rdn == 15 {
                                self.r[15] = res & !1;
                                Ok(3)
                            } else {
                                self.r[rdn] = if rdn == 13 { res & !3 } else { res };
                                Ok(1)
                            }
                        }
                        1 => {
                            // CMP Rn, Rm
                            let val_n = if rdn == 15 { pc_plus_4 } else { self.r[rdn] };
                            let (res, c, v) = add_with_carry(val_n, !val_m, true);
                            self.set_nz(res);
                            self.c = c;
                            self.v = v;
                            Ok(1)
                        }
                        2 => {
                            // MOV Rd, Rm (no flag update)
                            if rdn == 15 {
                                self.r[15] = val_m & !1;
                                Ok(3)
                            } else {
                                self.r[rdn] = if rdn == 13 { val_m & !3 } else { val_m };
                                Ok(1)
                            }
                        }
                        3 => {
                            let link = (hw >> 7) & 1 != 0;
                            if link {
                                self.r[14] = pc.wrapping_add(2) | 1;
                            }
                            self.branch_or_exc_return(bus, val_m);
                            Ok(3)
                        }
                        _ => unreachable!(),
                    }
                }
            }
            0x09 => {
                // LDR Rt, [PC, #imm8*4]
                let rt = ((hw >> 8) & 7) as usize;
                let imm = ((hw & 0xFF) as u32) << 2;
                let addr = (pc_plus_4 & !3).wrapping_add(imm);
                self.r[rt] = bus.read32(addr);
                Ok(2)
            }
            0x0A | 0x0B => {
                // Load/store register offset (0101)
                let rt = (hw & 7) as usize;
                let rn = ((hw >> 3) & 7) as usize;
                let rm = ((hw >> 6) & 7) as usize;
                let op = (hw >> 9) & 7;
                let addr = self.r[rn].wrapping_add(self.r[rm]);
                match op {
                    0 => bus.write32(addr, self.r[rt]),
                    1 => bus.write16(addr, self.r[rt] as u16),
                    2 => bus.write8(addr, self.r[rt] as u8),
                    3 => self.r[rt] = (bus.read8(addr) as i8) as i32 as u32,
                    4 => self.r[rt] = bus.read32(addr),
                    5 => self.r[rt] = bus.read16(addr) as u32,
                    6 => self.r[rt] = bus.read8(addr) as u32,
                    7 => self.r[rt] = (bus.read16(addr) as i16) as i32 as u32,
                    _ => unreachable!(),
                }
                Ok(2)
            }
            0x0C => {
                // STR Rt, [Rn, #imm5*4]
                let rt = (hw & 7) as usize;
                let rn = ((hw >> 3) & 7) as usize;
                let imm = (((hw >> 6) & 0x1F) as u32) << 2;
                bus.write32(self.r[rn].wrapping_add(imm), self.r[rt]);
                Ok(2)
            }
            0x0D => {
                // LDR Rt, [Rn, #imm5*4]
                let rt = (hw & 7) as usize;
                let rn = ((hw >> 3) & 7) as usize;
                let imm = (((hw >> 6) & 0x1F) as u32) << 2;
                self.r[rt] = bus.read32(self.r[rn].wrapping_add(imm));
                Ok(2)
            }
            0x0E => {
                // STRB Rt, [Rn, #imm5]
                let rt = (hw & 7) as usize;
                let rn = ((hw >> 3) & 7) as usize;
                let imm = ((hw >> 6) & 0x1F) as u32;
                bus.write8(self.r[rn].wrapping_add(imm), self.r[rt] as u8);
                Ok(2)
            }
            0x0F => {
                // LDRB Rt, [Rn, #imm5]
                let rt = (hw & 7) as usize;
                let rn = ((hw >> 3) & 7) as usize;
                let imm = ((hw >> 6) & 0x1F) as u32;
                self.r[rt] = bus.read8(self.r[rn].wrapping_add(imm)) as u32;
                Ok(2)
            }
            0x10 => {
                // STRH Rt, [Rn, #imm5*2]
                let rt = (hw & 7) as usize;
                let rn = ((hw >> 3) & 7) as usize;
                let imm = (((hw >> 6) & 0x1F) as u32) << 1;
                bus.write16(self.r[rn].wrapping_add(imm), self.r[rt] as u16);
                Ok(2)
            }
            0x11 => {
                // LDRH Rt, [Rn, #imm5*2]
                let rt = (hw & 7) as usize;
                let rn = ((hw >> 3) & 7) as usize;
                let imm = (((hw >> 6) & 0x1F) as u32) << 1;
                self.r[rt] = bus.read16(self.r[rn].wrapping_add(imm)) as u32;
                Ok(2)
            }
            0x12 => {
                // STR Rt, [SP, #imm8*4]
                let rt = ((hw >> 8) & 7) as usize;
                let imm = ((hw & 0xFF) as u32) << 2;
                bus.write32(self.r[13].wrapping_add(imm), self.r[rt]);
                Ok(2)
            }
            0x13 => {
                // LDR Rt, [SP, #imm8*4]
                let rt = ((hw >> 8) & 7) as usize;
                let imm = ((hw & 0xFF) as u32) << 2;
                self.r[rt] = bus.read32(self.r[13].wrapping_add(imm));
                Ok(2)
            }
            0x14 => {
                // ADR Rd, label  (Align(PC, 4) + imm8*4)
                let rd = ((hw >> 8) & 7) as usize;
                let imm = ((hw & 0xFF) as u32) << 2;
                self.r[rd] = (pc_plus_4 & !3).wrapping_add(imm);
                Ok(1)
            }
            0x15 => {
                // ADD Rd, SP, #imm8*4
                let rd = ((hw >> 8) & 7) as usize;
                let imm = ((hw & 0xFF) as u32) << 2;
                self.r[rd] = self.r[13].wrapping_add(imm);
                Ok(1)
            }
            0x16 | 0x17 => {
                // Miscellaneous 16-bit instructions (1011)
                if (hw & 0xFF80) == 0xB000 {
                    let imm = ((hw & 0x7F) as u32) << 2;
                    self.r[13] = self.r[13].wrapping_add(imm);
                    Ok(1)
                } else if (hw & 0xFF80) == 0xB080 {
                    let imm = ((hw & 0x7F) as u32) << 2;
                    self.r[13] = self.r[13].wrapping_sub(imm);
                    Ok(1)
                } else if (hw & 0xFF00) == 0xB200 {
                    let rd = (hw & 7) as usize;
                    let rm = ((hw >> 3) & 7) as usize;
                    let v = self.r[rm];
                    self.r[rd] = match (hw >> 6) & 3 {
                        0 => (v as i16) as i32 as u32, // SXTH
                        1 => (v as i8) as i32 as u32,  // SXTB
                        2 => (v as u16) as u32,        // UXTH
                        3 => (v as u8) as u32,         // UXTB
                        _ => unreachable!(),
                    };
                    Ok(1)
                } else if (hw & 0xFE00) == 0xB400 {
                    // PUSH {reglist, lr?}
                    let mut regs = hw & 0xFF;
                    let push_lr = (hw >> 8) & 1 != 0;
                    let count = regs.count_ones() + u32::from(push_lr);
                    let mut addr = self.r[13].wrapping_sub(count * 4);
                    self.r[13] = addr;
                    for &reg_val in &self.r[..8] {
                        if (regs & 1) != 0 {
                            bus.write32(addr, reg_val);
                            addr = addr.wrapping_add(4);
                        }
                        regs >>= 1;
                    }
                    if push_lr {
                        bus.write32(addr, self.r[14]);
                    }
                    Ok(1 + count)
                } else if (hw & 0xFFE8) == 0xB660 {
                    // CPSIE i / CPSID i
                    self.primask = (hw & 0x10) != 0;
                    Ok(1)
                } else if (hw & 0xFF00) == 0xBA00 {
                    let rd = (hw & 7) as usize;
                    let rm = ((hw >> 3) & 7) as usize;
                    let v = self.r[rm];
                    self.r[rd] = match (hw >> 6) & 3 {
                        0 => v.swap_bytes(),                                           // REV
                        1 => ((v as u16).swap_bytes() as u32)
                            | ((((v >> 16) as u16).swap_bytes() as u32) << 16),        // REV16
                        3 => ((v as u16).swap_bytes() as i16) as i32 as u32,           // REVSH
                        _ => return Err(StepError::UndefinedInstruction { pc, hw1: hw, hw2: None }),
                    };
                    Ok(1)
                } else if (hw & 0xFE00) == 0xBC00 {
                    // POP {reglist, pc?}
                    let mut regs = hw & 0xFF;
                    let pop_pc = (hw >> 8) & 1 != 0;
                    let count = regs.count_ones() + u32::from(pop_pc);
                    let mut addr = self.r[13];
                    for reg_slot in &mut self.r[..8] {
                        if (regs & 1) != 0 {
                            *reg_slot = bus.read32(addr);
                            addr = addr.wrapping_add(4);
                        }
                        regs >>= 1;
                    }
                    let new_pc = if pop_pc {
                        let v = bus.read32(addr);
                        addr = addr.wrapping_add(4);
                        Some(v)
                    } else {
                        None
                    };
                    self.r[13] = addr;
                    if let Some(target) = new_pc {
                        self.branch_or_exc_return(bus, target);
                    }
                    Ok(1 + count + u32::from(pop_pc) * 2)
                } else if (hw & 0xFF00) == 0xBE00 {
                    Err(StepError::Breakpoint {
                        pc,
                        imm: (hw & 0xFF) as u8,
                    })
                } else if (hw & 0xFF0F) == 0xBF00 {
                    // Hints: NOP (0xBF00), YIELD (0xBF10), WFE (0xBF20), WFI (0xBF30), SEV (0xBF40)
                    if hw == 0xBF30 || hw == 0xBF20 {
                        self.wfi = true;
                    }
                    Ok(1)
                } else {
                    Err(StepError::UndefinedInstruction {
                        pc,
                        hw1: hw,
                        hw2: None,
                    })
                }
            }
            0x18 => {
                // STMIA Rn!, {reglist}
                let rn = ((hw >> 8) & 7) as usize;
                let mut regs = hw & 0xFF;
                let count = regs.count_ones();
                let mut addr = self.r[rn];
                for &reg_val in &self.r[..8] {
                    if (regs & 1) != 0 {
                        bus.write32(addr, reg_val);
                        addr = addr.wrapping_add(4);
                    }
                    regs >>= 1;
                }
                self.r[rn] = addr;
                Ok(1 + count)
            }
            0x19 => {
                // LDMIA Rn!, {reglist}
                let rn = ((hw >> 8) & 7) as usize;
                let mut regs = hw & 0xFF;
                let writeback = (regs & (1 << rn)) == 0;
                let count = regs.count_ones();
                let mut addr = self.r[rn];
                for reg_slot in &mut self.r[..8] {
                    if (regs & 1) != 0 {
                        *reg_slot = bus.read32(addr);
                        addr = addr.wrapping_add(4);
                    }
                    regs >>= 1;
                }
                if writeback {
                    self.r[rn] = addr;
                }
                Ok(1 + count)
            }
            0x1A | 0x1B => {
                let cond = ((hw >> 8) & 0xF) as u8;
                if cond == 0xE {
                    return Err(StepError::UndefinedInstruction {
                        pc,
                        hw1: hw,
                        hw2: None,
                    });
                } else if cond == 0xF {
                    // SVC #imm8
                    self.enter_exception(bus, 11);
                    return Ok(12);
                }
                if self.cond_passed(cond) {
                    let off = ((hw & 0xFF) as i8 as i32) << 1;
                    self.r[15] = pc_plus_4.wrapping_add(off as u32) & !1;
                    Ok(3)
                } else {
                    Ok(1)
                }
            }
            0x1C => {
                // Unconditional B <label>
                let imm11 = (hw & 0x7FF) as u32;
                let off = if (imm11 & 0x400) != 0 {
                    ((imm11 | 0xFFFF_F800) as i32) << 1
                } else {
                    (imm11 as i32) << 1
                };
                self.r[15] = pc_plus_4.wrapping_add(off as u32) & !1;
                Ok(3)
            }
            _ => Err(StepError::UndefinedInstruction {
                pc,
                hw1: hw,
                hw2: None,
            }),
        }
    }
}

#[inline]
fn add_with_carry(a: u32, b: u32, carry_in: bool) -> (u32, bool, bool) {
    let sum_u64 = (a as u64) + (b as u64) + u64::from(carry_in);
    let res = sum_u64 as u32;
    let carry = sum_u64 > (u32::MAX as u64);
    let sum_i64 = (a as i32 as i64) + (b as i32 as i64) + i64::from(carry_in);
    let overflow = sum_i64 != (res as i32 as i64);
    (res, carry, overflow)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FlatBus {
        mem: Vec<u8>,
        pending_exc: Option<u8>,
    }

    impl FlatBus {
        fn new(size: usize) -> Self {
            Self {
                mem: vec![0; size],
                pending_exc: None,
            }
        }
        fn put16(&mut self, addr: u32, v: u16) {
            let a = addr as usize;
            self.mem[a..a + 2].copy_from_slice(&v.to_le_bytes());
        }
        fn put32(&mut self, addr: u32, v: u32) {
            let a = addr as usize;
            self.mem[a..a + 4].copy_from_slice(&v.to_le_bytes());
        }
    }

    impl Bus for FlatBus {
        fn read8(&mut self, addr: u32) -> u8 {
            self.mem[addr as usize]
        }
        fn read16(&mut self, addr: u32) -> u16 {
            let a = addr as usize;
            u16::from_le_bytes([self.mem[a], self.mem[a + 1]])
        }
        fn read32(&mut self, addr: u32) -> u32 {
            let a = addr as usize;
            u32::from_le_bytes([self.mem[a], self.mem[a + 1], self.mem[a + 2], self.mem[a + 3]])
        }
        fn write8(&mut self, addr: u32, val: u8) {
            self.mem[addr as usize] = val;
        }
        fn write16(&mut self, addr: u32, val: u16) {
            let a = addr as usize;
            self.mem[a..a + 2].copy_from_slice(&val.to_le_bytes());
        }
        fn write32(&mut self, addr: u32, val: u32) {
            let a = addr as usize;
            self.mem[a..a + 4].copy_from_slice(&val.to_le_bytes());
        }
        fn tick(&mut self, _cycles: u32, primask: bool, active_exc: u8) -> Option<u8> {
            if !primask && active_exc == 0 {
                self.pending_exc
            } else {
                None
            }
        }
        fn ack_exception(&mut self, _exc: u8) {
            self.pending_exc = None;
        }
    }

    #[test]
    fn executes_thumb1_alu_bl_push_pop_and_exception_roundtrip() {
        let mut bus = FlatBus::new(4096);
        bus.put32(0x00, 0x0000_0800); // SP
        bus.put32(0x04, 0x0000_0101); // Reset -> 0x100
        bus.put32(0x3C, 0x0000_0201); // SysTick (exc 15) -> 0x200

        // 0x100: movs r0, #10; movs r1, #32; bl +0x10 (0x118); bkpt #0
        bus.put16(0x100, 0x200A); // movs r0, #10
        bus.put16(0x102, 0x2120); // movs r1, #32
        // BL from 0x104 -> 0x118: offset = +0x10 -> imm11 = 8
        bus.put16(0x104, 0xF000);
        bus.put16(0x106, 0xF808);
        bus.put16(0x108, 0xBE00); // bkpt #0

        // 0x118: push {r4, lr}; adds r0, r0, r1; rev r4, r0; rev r0, r4; pop {r4, pc}
        bus.put16(0x118, 0xB510); // push {r4, lr}
        bus.put16(0x11A, 0x1840); // adds r0, r0, r1 (r0 = 42)
        bus.put16(0x11C, 0xBA04); // rev r4, r0
        bus.put16(0x11E, 0xBA20); // rev r0, r4
        bus.put16(0x120, 0xBD10); // pop {r4, pc}

        // 0x200 (SysTick ISR): movs r2, #99; bx lr (EXC_RETURN!)
        bus.put16(0x200, 0x2263); // movs r2, #99
        bus.put16(0x202, 0x4770); // bx lr

        let mut cpu = CortexM0::new();
        cpu.reset_at(&mut bus, 0x00);

        // Execute movs r0, movs r1, then fire SysTick!
        cpu.step(&mut bus).unwrap();
        cpu.step(&mut bus).unwrap();
        bus.pending_exc = Some(15);
        // Run until bkpt
        let mut hit_bkpt = false;
        for _ in 0..32 {
            match cpu.step(&mut bus) {
                Ok(_) => {}
                Err(StepError::Breakpoint { .. }) => {
                    hit_bkpt = true;
                    break;
                }
                Err(e) => panic!("unexpected step error: {e:?}"),
            }
        }
        assert!(hit_bkpt);
        assert_eq!(cpu.r[0], 42);
        // r2 was clobbered by SysTick ISR and restored on exception return!
        assert_eq!(cpu.r[2], 0);
        assert_eq!(cpu.r[13], 0x0800);
        assert_eq!(cpu.ipsr, 0);
    }

    fn run_one(hw: u16, init: impl FnOnce(&mut CortexM0, &mut FlatBus)) -> (CortexM0, FlatBus) {
        let mut bus = FlatBus::new(4096);
        bus.put32(0x00, 0x0000_0800);
        bus.put32(0x04, 0x0000_0101);
        bus.put16(0x100, hw);
        let mut cpu = CortexM0::new();
        cpu.reset_at(&mut bus, 0x00);
        init(&mut cpu, &mut bus);
        cpu.step(&mut bus).unwrap();
        (cpu, bus)
    }

    #[test]
    fn verifies_armv6m_shifts_alu_flags_and_edge_cases() {
        // LSRS imm5=0 shifts by 32: result=0, C=bit 31
        let (c, _) = run_one(0x0808, |cpu, _| cpu.r[1] = 0x8000_0001); // lsrs r0, r1, #32
        assert_eq!((c.r[0], c.z, c.n, c.c), (0, true, false, true));

        // ASRS imm5=0 shifts by 32: negative -> 0xFFFF_FFFF, C=1; positive -> 0, C=0
        let (c, _) = run_one(0x1008, |cpu, _| cpu.r[1] = 0x8000_0000); // asrs r0, r1, #32
        assert_eq!((c.r[0], c.z, c.n, c.c), (u32::MAX, false, true, true));

        // Register LSLS by 32: result=0, C=bit 0; by 33: result=0, C=0
        let (c, _) = run_one(0x4088, |cpu, _| { cpu.r[0] = 0x1; cpu.r[1] = 32; }); // lsls r0, r1
        assert_eq!((c.r[0], c.z, c.c), (0, true, true));
        let (c, _) = run_one(0x4088, |cpu, _| { cpu.r[0] = 0x1; cpu.r[1] = 33; });
        assert_eq!((c.r[0], c.z, c.c), (0, true, false));

        // RORS by 32 leaves value unchanged and sets C = bit 31
        let (c, _) = run_one(0x41C8, |cpu, _| { cpu.r[0] = 0x8000_0005; cpu.r[1] = 32; }); // rors r0, r1
        assert_eq!((c.r[0], c.n, c.c), (0x8000_0005, true, true));

        // ADDS signed overflow (0x7FFF_FFFF + 1 = 0x8000_0000): N=1, Z=0, C=0, V=1
        let (c, _) = run_one(0x1C40, |cpu, _| cpu.r[0] = 0x7FFF_FFFF); // adds r0, r0, #1
        assert_eq!((c.r[0], c.n, c.z, c.c, c.v), (0x8000_0000, true, false, false, true));

        // ADDS unsigned carry (0xFFFF_FFFF + 1 = 0): N=0, Z=1, C=1, V=0
        let (c, _) = run_one(0x1C40, |cpu, _| cpu.r[0] = 0xFFFF_FFFF);
        assert_eq!((c.r[0], c.n, c.z, c.c, c.v), (0, false, true, true, false));

        // RSBS r0, r1, #0 on 0 sets C=1, Z=1, V=0; on 0x8000_0000 sets V=1, C=0
        let (c, _) = run_one(0x4248, |cpu, _| cpu.r[1] = 0); // rsbs r0, r1, #0
        assert_eq!((c.r[0], c.z, c.c, c.v), (0, true, true, false));
        let (c, _) = run_one(0x4248, |cpu, _| cpu.r[1] = 0x8000_0000);
        assert_eq!((c.r[0], c.n, c.c, c.v), (0x8000_0000, true, false, true));

        // SBCS with C=0 borrows 1: 10 - 3 - 1 = 6
        let (c, _) = run_one(0x4188, |cpu, _| { cpu.r[0] = 10; cpu.r[1] = 3; cpu.c = false; });
        assert_eq!((c.r[0], c.c, c.v), (6, true, false));

        // High-register ADD / MOV must NOT alter NZCV flags
        let (c, _) = run_one(0x4440, |cpu, _| {
            cpu.r[0] = 0xFFFF_FFFF;
            cpu.r[8] = 1;
            cpu.z = false;
            cpu.c = false;
            cpu.n = true;
        }); // add r0, r8
        assert_eq!((c.r[0], c.n, c.z, c.c), (0, true, false, false));

        // Sign/zero extensions & byte-reverse instructions
        let (c, _) = run_one(0xB248, |cpu, _| cpu.r[1] = 0x0000_0080); // sxtb r0, r1
        assert_eq!(c.r[0], 0xFFFF_FF80);
        let (c, _) = run_one(0xB208, |cpu, _| cpu.r[1] = 0x0000_8001); // sxth r0, r1
        assert_eq!(c.r[0], 0xFFFF_8001);
        let (c, _) = run_one(0xBA48, |cpu, _| cpu.r[1] = 0x1234_5678); // rev16 r0, r1
        assert_eq!(c.r[0], 0x3412_7856);
        let (c, _) = run_one(0xBAC8, |cpu, _| cpu.r[1] = 0x0000_0080); // revsh r0, r1
        assert_eq!(c.r[0], 0xFFFF_8000);

        // LDMIA Rn!, {reglist} must NOT write back Rn when Rn is in reglist (ARMv6-M rule)
        let (c, _) = run_one(0xC803, |cpu, bus| {
            cpu.r[0] = 0x400;
            bus.put32(0x400, 0xDEAD_BEEF);
            bus.put32(0x404, 0xCAFE_BABE);
        }); // ldmia r0!, {r0, r1}
        assert_eq!((c.r[0], c.r[1]), (0xDEAD_BEEF, 0xCAFE_BABE));

        // Unaligned 4-byte SP on exception entry sets bit 9 of stacked xPSR and restores SP cleanly
        let mut bus = FlatBus::new(4096);
        bus.put32(0x00, 0x0000_0804); // 4-byte aligned, NOT 8-byte aligned!
        bus.put32(0x04, 0x0000_0101);
        bus.put32(0x2C, 0x0000_0201); // SVC (exc 11) -> 0x200
        bus.put16(0x100, 0xDF00);     // svc #0
        bus.put16(0x200, 0x4770);     // bx lr (EXC_RETURN)
        let mut cpu = CortexM0::new();
        cpu.reset_at(&mut bus, 0x00);
        cpu.step(&mut bus).unwrap(); // enters SVC
        assert_eq!(cpu.r[13] & 7, 0, "handler SP must be 8-byte aligned");
        assert_eq!(cpu.ipsr, 11);
        cpu.step(&mut bus).unwrap(); // returns from SVC
        assert_eq!(cpu.r[13], 0x0804, "original non-8-byte SP must be restored via xPSR[9]");
        assert_eq!(cpu.ipsr, 0);
        assert_eq!(cpu.r[15], 0x102);
    }
}
