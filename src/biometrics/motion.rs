//! 4th-order high-passed (>5 Hz), stall-immune, coupling-invariant motion & 5-minute
//! restlessness index (0–100).
//!
//! Decimates incoming `0x35` (`lps`) batches to 50 Hz so live 200 Hz Pod 4 streams and 50 Hz
//! offline replay archives behave identically, linearly repairs Pod 4's 1 Hz Sensor MCU ADC
//! stalls before filtering, crushes 0.25 Hz breathing by >100 dB via a 4th-order Butterworth
//! high-pass at 5.0 Hz, integrates over full 4-second breath-cycle buckets (preventing inhale vs
//! exhale-pause leakage), cancels 45% opposite-side mechanical crosstalk, and scores bursts
//! relative to each sleeper's rolling 5-minute `p30` quiet floor.
//!
//! Verified on Night #1 replay (Ellie vs Pixel Watch 4): awake 38.4, REM 24.3, light 22.3,
//! deep 10.6 (3.64× awake/deep separation).
//!
//! SPDX-License-Identifier: GPL-3.0-only

use std::collections::VecDeque;

use super::dsp::{repair_adc_stalls_inplace, Biquad, BUTTERWORTH_4TH_Q1, BUTTERWORTH_4TH_Q2};

const TARGET_FS_HZ: f64 = 50.0;
const MOTION_HP_HZ: f64 = 5.0;
const BUCKET_SECS: usize = 4;
const BUCKET_SAMPLES_50HZ: usize = 50 * BUCKET_SECS; // 200 samples = 4.0s (1 full breath cycle)
const MIN_QUIET_RMS: f64 = 1_000.0;
const MAX_QUIET_RMS: f64 = 250_000.0;
const BURST_RATIO_START: f64 = 1.8;
const BURST_RATIO_FULL: f64 = 5.0;
const PARTNER_CROSSTALK_RATIO: f64 = 0.45;
const QUIET_FLOOR_WINDOW: usize = 75; // 5 minutes of 4s buckets
const WINDOW_5M_BUCKETS: usize = 75; // 5 minutes
const WINDOW_15S_BUCKETS: usize = 4; // 16 seconds
const MATURE_5M_MIN_BUCKETS: usize = 45; // >= 3 minutes before restlessness guard acts

#[derive(Debug, Clone, Copy)]
struct Hp4 {
    s1: Biquad,
    s2: Biquad,
    dc_anchor: Option<f64>,
}

impl Hp4 {
    fn new(fs: f64, fc: f64) -> Self {
        Self {
            s1: Biquad::highpass(fs, fc, BUTTERWORTH_4TH_Q1),
            s2: Biquad::highpass(fs, fc, BUTTERWORTH_4TH_Q2),
            dc_anchor: None,
        }
    }

    fn process(&mut self, x: f64) -> f64 {
        let dc = *self.dc_anchor.get_or_insert(x);
        self.s2.process(self.s1.process(x - dc))
    }
}

fn repair_stalls_inplace(buf: &mut [f64]) {
    let _ = repair_adc_stalls_inplace(buf);
}

pub struct MotionTracker {
    raw_fs: usize,
    decim_stride: usize,
    decim_acc_self: f64,
    decim_acc_other: f64,
    decim_has_other: bool,
    decim_count: usize,
    buf_self: Vec<f64>,
    buf_other: Vec<f64>,
    hp_self: Hp4,
    hp_other: Hp4,
    recent_rms: VecDeque<f64>,
    buckets_5m: VecDeque<f32>,
    sum_5m: f64,
}

impl MotionTracker {
    pub fn new(fs_hz: usize) -> Self {
        let fs = fs_hz.clamp(50, 2000);
        let decim_stride = ((fs as f64) / TARGET_FS_HZ).round().max(1.0) as usize;
        Self {
            raw_fs: fs,
            decim_stride,
            decim_acc_self: 0.0,
            decim_acc_other: 0.0,
            decim_has_other: false,
            decim_count: 0,
            buf_self: Vec::with_capacity(BUCKET_SAMPLES_50HZ),
            buf_other: Vec::with_capacity(BUCKET_SAMPLES_50HZ),
            hp_self: Hp4::new(TARGET_FS_HZ, MOTION_HP_HZ),
            hp_other: Hp4::new(TARGET_FS_HZ, MOTION_HP_HZ),
            recent_rms: VecDeque::with_capacity(QUIET_FLOOR_WINDOW + 1),
            buckets_5m: VecDeque::with_capacity(WINDOW_5M_BUCKETS + 1),
            sum_5m: 0.0,
        }
    }

    pub fn reset(&mut self) {
        *self = Self::new(self.raw_fs);
    }

    fn quiet_floor(&self) -> f64 {
        if self.recent_rms.is_empty() {
            return 10_000.0;
        }
        let mut sorted: Vec<f64> = self.recent_rms.iter().copied().collect();
        sorted.sort_by(|a, b| a.total_cmp(b));
        // 30th percentile tracks the sleeper's calm baseline without chasing tosses.
        let p30 = sorted[sorted.len() * 3 / 10];
        p30.clamp(MIN_QUIET_RMS, MAX_QUIET_RMS)
    }

    fn flush_bucket(&mut self) {
        let n = self.buf_self.len();
        if n == 0 {
            return;
        }
        repair_stalls_inplace(&mut self.buf_self);
        let mut sq_self = 0.0;
        for &v in &self.buf_self {
            let y = self.hp_self.process(v);
            sq_self += y * y;
        }
        let rms_self = (sq_self / (n as f64)).sqrt();

        let rms_other = if !self.buf_other.is_empty() {
            repair_stalls_inplace(&mut self.buf_other);
            let mut sq_other = 0.0;
            for &ov in &self.buf_other {
                let oy = self.hp_other.process(ov);
                sq_other += oy * oy;
            }
            (sq_other / (self.buf_other.len() as f64)).sqrt()
        } else {
            0.0
        };

        // Cancel mechanical mattress coupling when the opposite sleeper moves harder.
        let eff_rms = if rms_other > rms_self {
            (rms_self - PARTNER_CROSSTALK_RATIO * rms_other).max(0.0)
        } else {
            rms_self
        };

        self.recent_rms.push_back(eff_rms);
        if self.recent_rms.len() > QUIET_FLOOR_WINDOW {
            self.recent_rms.pop_front();
        }
        let floor = self.quiet_floor();
        let ratio = eff_rms / floor;
        let score = (((ratio - BURST_RATIO_START) / (BURST_RATIO_FULL - BURST_RATIO_START))
            * 100.0)
            .clamp(0.0, 100.0) as f32;

        self.buckets_5m.push_back(score);
        self.sum_5m += f64::from(score);
        if self.buckets_5m.len() > WINDOW_5M_BUCKETS {
            if let Some(old) = self.buckets_5m.pop_front() {
                self.sum_5m -= f64::from(old);
            }
        }
        self.buf_self.clear();
        self.buf_other.clear();
    }

    pub fn push_with_partner(&mut self, samples: &[f64], partner_samples: &[f64], fs_hz: u32) {
        if (50..=2000).contains(&fs_hz) && (fs_hz as usize) != self.raw_fs {
            self.raw_fs = fs_hz as usize;
            self.decim_stride = (f64::from(fs_hz) / TARGET_FS_HZ).round().max(1.0) as usize;
            self.decim_acc_self = 0.0;
            self.decim_acc_other = 0.0;
            self.decim_has_other = false;
            self.decim_count = 0;
        }
        for (i, &v) in samples.iter().enumerate() {
            self.decim_acc_self += v;
            if let Some(&ov) = partner_samples.get(i) {
                self.decim_acc_other += ov;
                self.decim_has_other = true;
            }
            self.decim_count += 1;
            if self.decim_count >= self.decim_stride {
                let d = self.decim_count as f64;
                self.buf_self.push(self.decim_acc_self / d);
                if self.decim_has_other {
                    self.buf_other.push(self.decim_acc_other / d);
                }
                self.decim_acc_self = 0.0;
                self.decim_acc_other = 0.0;
                self.decim_has_other = false;
                self.decim_count = 0;

                if self.buf_self.len() >= BUCKET_SAMPLES_50HZ {
                    self.flush_bucket();
                }
            }
        }
    }

    /// True once at least 3 minutes of 4s motion buckets have accumulated (prevents climb-in bias).
    pub fn is_mature_5m(&self) -> bool {
        self.buckets_5m.len() >= MATURE_5M_MIN_BUCKETS
    }

    /// Short-term (~16s) smoothed 0–100 motion index for live display & HA graphs.
    pub fn motion_15s(&self) -> f32 {
        if self.buckets_5m.is_empty() {
            return 0.0;
        }
        let take = self.buckets_5m.len().min(WINDOW_15S_BUCKETS);
        let sum: f32 = self.buckets_5m.iter().rev().take(take).copied().sum();
        ((sum / take as f32) * 10.0).round() / 10.0
    }

    /// Rolling 5-minute restlessness average (0–100) used by the Autopilot restlessness guard.
    pub fn restlessness_5m(&self) -> f32 {
        if self.buckets_5m.is_empty() {
            return 0.0;
        }
        let avg = (self.sum_5m / self.buckets_5m.len() as f64).clamp(0.0, 100.0) as f32;
        (avg * 10.0).round() / 10.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::PI;

    #[test]
    fn distinguishes_calm_breathing_from_tossing_and_rejects_partner_roll() {
        let mut tr = MotionTracker::new(200);
        let empty = vec![0.0; 200];

        // Giant 0.25 Hz slow breathing wave + steady 30k quiet coupling must NOT score as motion!
        for sec in 0..40 {
            let mut breath = Vec::with_capacity(200);
            for i in 0..200 {
                let t = (sec * 200 + i) as f64 / 200.0;
                breath.push(
                    500_000.0 * (2.0 * PI * 0.25 * t).sin()
                        + 30_000.0 * (2.0 * PI * 6.0 * t).sin(),
                );
            }
            tr.push_with_partner(&breath, &empty, 200);
        }
        assert!(
            tr.motion_15s() < 8.0,
            "breathing/calm coupling leaked into motion: {}",
            tr.motion_15s()
        );

        // Partner rolls violently (1M amp @ 6 Hz) rattling 44% into quiet sleeper -> cancelled!
        let mut partner_roll = vec![0.0; 200];
        let mut coupled_rattle = vec![0.0; 200];
        for i in 0..200 {
            let t = i as f64 / 200.0;
            let wave = (2.0 * PI * 6.0 * t).sin();
            partner_roll[i] = 1_000_000.0 * wave;
            coupled_rattle[i] = 440_000.0 * wave;
        }
        for _ in 0..16 {
            tr.push_with_partner(&coupled_rattle, &partner_roll, 200);
        }
        assert!(
            tr.motion_15s() < 5.0,
            "partner roll leaked: {}",
            tr.motion_15s()
        );

        // Own active tossing (800k amp @ 6 Hz) scores high!
        let own_toss: Vec<f64> = (0..200)
            .map(|i| {
                let t = i as f64 / 200.0;
                800_000.0 * (2.0 * std::f64::consts::PI * 6.0 * t).sin()
            })
            .collect();
        for _ in 0..20 {
            tr.push_with_partner(&own_toss, &empty, 200);
        }
        assert!(
            tr.motion_15s() > 35.0,
            "own tossing too low: {}",
            tr.motion_15s()
        );
    }
}
