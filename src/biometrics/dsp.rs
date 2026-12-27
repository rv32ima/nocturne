//! Shared digital signal processing primitives for Pod 4 biometric trackers.
//!
//! SPDX-License-Identifier: GPL-3.0-only

use std::f64::consts::{FRAC_1_SQRT_2, PI};

/// 2nd-order Butterworth quality factor (`1 / sqrt(2)`).
pub const BUTTERWORTH_Q: f64 = FRAC_1_SQRT_2;

/// 4th-order Butterworth cascade section 1 quality factor (`1 / (2 cos(3π/8))`).
pub const BUTTERWORTH_4TH_Q1: f64 = 0.541_196_100_146_197;

/// 4th-order Butterworth cascade section 2 quality factor (`1 / (2 cos(π/8))`).
pub const BUTTERWORTH_4TH_Q2: f64 = 1.306_562_964_876_376_6;

/// Direct Form II Transposed 2nd-order IIR biquad filter.
#[derive(Debug, Clone, Copy)]
pub struct Biquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1: f64,
    z2: f64,
}

impl Biquad {
    pub fn highpass(fs: f64, fc: f64, q: f64) -> Self {
        let w0 = 2.0 * PI * (fc / fs).clamp(0.0005, 0.45);
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / (2.0 * q);
        let a0 = 1.0 + alpha;
        Self {
            b0: ((1.0 + cos_w0) / 2.0) / a0,
            b1: (-(1.0 + cos_w0)) / a0,
            b2: ((1.0 + cos_w0) / 2.0) / a0,
            a1: (-2.0 * cos_w0) / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    pub fn lowpass(fs: f64, fc: f64, q: f64) -> Self {
        let w0 = 2.0 * PI * (fc / fs).clamp(0.0005, 0.45);
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / (2.0 * q);
        let a0 = 1.0 + alpha;
        Self {
            b0: ((1.0 - cos_w0) / 2.0) / a0,
            b1: (1.0 - cos_w0) / a0,
            b2: ((1.0 - cos_w0) / 2.0) / a0,
            a1: (-2.0 * cos_w0) / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    pub fn butterworth_hp(fs: f64, fc: f64) -> Self {
        Self::highpass(fs, fc, BUTTERWORTH_Q)
    }

    pub fn butterworth_lp(fs: f64, fc: f64) -> Self {
        Self::lowpass(fs, fc, BUTTERWORTH_Q)
    }

    pub fn process(&mut self, x: f64) -> f64 {
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        y
    }
}

/// Linearly interpolate across finite step-jump Sensor MCU ADC freezes (`40..400 ms` at 50 Hz)
/// so Pod 4's 1.00 Hz stalls don't ring downstream high-pass filters.
/// Returns the fraction of samples that were repaired.
pub fn repair_adc_stalls_inplace(buf: &mut [f64]) -> f64 {
    let n = buf.len();
    if n < 3 {
        return 0.0;
    }
    let mut frozen = 0usize;
    let mut i = 1usize;
    while i < n {
        if (buf[i] - buf[i - 1]).abs() <= 1e-6 {
            let start_val = buf[i - 1];
            let mut j = i;
            while j < n && (buf[j] - start_val).abs() <= 1e-6 {
                j += 1;
            }
            let run_len = j - i;
            if j < n && run_len <= 20 {
                let end_val = buf[j];
                if (end_val - start_val).abs() > 1.0 {
                    frozen += run_len;
                    let span = (j - (i - 1)) as f64;
                    for (offset, slot) in buf[i..j].iter_mut().enumerate() {
                        *slot = start_val + (end_val - start_val) * ((offset + 1) as f64) / span;
                    }
                }
            }
            i = j;
        } else {
            i += 1;
        }
    }
    (frozen as f64) / (n as f64)
}
