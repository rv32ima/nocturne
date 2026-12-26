//! High-passed, partner-crosstalk-cancelled piezo motion & 5-minute restlessness index (0–100).
//!
//! Applies a 1.2 Hz 1st-order high-pass filter before computing 1-second peak-to-peak energy so
//! slow breathing waves (~0.25 Hz) and DC drift never masquerade as tossing/turning, subtracts
//! 45% opposite-side mechanical piezo coupling, and reports 5-minute window maturity so initial
//! climb-in spikes never prematurely trigger autopilot's restlessness guard.
//!
//! SPDX-License-Identifier: GPL-3.0-only

use std::collections::VecDeque;
use std::f64::consts::PI;

/// High-passed (>1.2 Hz) resting BCG noise floor vs active tossing on Pod 4 24-bit `0x35` piezo.
const RESTING_HP_PTP: f64 = 120_000.0;
const FULL_MOTION_SPAN: f64 = 1_800_000.0;
const PARTNER_CROSSTALK_RATIO: f64 = 0.45;
const WINDOW_5M_BUCKETS: usize = 300;
const WINDOW_15S_BUCKETS: usize = 15;
const MATURE_5M_MIN_BUCKETS: usize = 180; // >= 3 minutes of samples before restlessness guard acts

#[derive(Debug, Clone, Copy)]
struct OnePoleHp {
    alpha: f64,
    prev_x: f64,
    prev_y: f64,
    init: bool,
}

impl OnePoleHp {
    fn new(fs_hz: f64, fc_hz: f64) -> Self {
        let rc = 1.0 / (2.0 * PI * fc_hz);
        let dt = 1.0 / fs_hz.max(20.0);
        Self {
            alpha: rc / (rc + dt),
            prev_x: 0.0,
            prev_y: 0.0,
            init: false,
        }
    }

    fn process(&mut self, x: f64) -> f64 {
        if !self.init {
            self.init = true;
            self.prev_x = x;
            self.prev_y = 0.0;
            return 0.0;
        }
        let y = self.alpha * (self.prev_y + x - self.prev_x);
        self.prev_x = x;
        self.prev_y = y;
        y
    }
}

pub struct MotionTracker {
    bucket_samples: usize,
    hp_self: OnePoleHp,
    hp_other: OnePoleHp,
    cur_count: usize,
    cur_min: f64,
    cur_max: f64,
    other_min: f64,
    other_max: f64,
    buckets_5m: VecDeque<f32>,
    sum_5m: f64,
}

impl MotionTracker {
    pub fn new(fs_hz: usize) -> Self {
        let fs = fs_hz.clamp(50, 2000);
        Self {
            bucket_samples: fs,
            hp_self: OnePoleHp::new(fs as f64, 1.2),
            hp_other: OnePoleHp::new(fs as f64, 1.2),
            cur_count: 0,
            cur_min: f64::INFINITY,
            cur_max: f64::NEG_INFINITY,
            other_min: f64::INFINITY,
            other_max: f64::NEG_INFINITY,
            buckets_5m: VecDeque::with_capacity(WINDOW_5M_BUCKETS + 1),
            sum_5m: 0.0,
        }
    }

    pub fn reset(&mut self) {
        *self = Self::new(self.bucket_samples);
    }

    pub fn push_with_partner(&mut self, samples: &[f64], partner_samples: &[f64], fs_hz: u32) {
        if (50..=2000).contains(&fs_hz) && (fs_hz as usize) != self.bucket_samples {
            self.bucket_samples = fs_hz as usize;
            self.hp_self = OnePoleHp::new(f64::from(fs_hz), 1.2);
            self.hp_other = OnePoleHp::new(f64::from(fs_hz), 1.2);
        }
        for (i, &v) in samples.iter().enumerate() {
            let y = self.hp_self.process(v);
            if y < self.cur_min {
                self.cur_min = y;
            }
            if y > self.cur_max {
                self.cur_max = y;
            }
            if let Some(&ov) = partner_samples.get(i) {
                let oy = self.hp_other.process(ov);
                if oy < self.other_min {
                    self.other_min = oy;
                }
                if oy > self.other_max {
                    self.other_max = oy;
                }
            }
            self.cur_count += 1;
            if self.cur_count >= self.bucket_samples {
                let ptp_self = (self.cur_max - self.cur_min).max(0.0);
                let ptp_other = if self.other_max.is_finite() && self.other_min.is_finite() {
                    (self.other_max - self.other_min).max(0.0)
                } else {
                    0.0
                };
                // Cancel mechanical mattress coupling when the opposite sleeper moves harder.
                let eff_ptp = if ptp_other > ptp_self {
                    (ptp_self - PARTNER_CROSSTALK_RATIO * ptp_other).max(0.0)
                } else {
                    ptp_self
                };
                let score = (((eff_ptp - RESTING_HP_PTP) / FULL_MOTION_SPAN) * 100.0)
                    .clamp(0.0, 100.0) as f32;
                self.buckets_5m.push_back(score);
                self.sum_5m += f64::from(score);
                if self.buckets_5m.len() > WINDOW_5M_BUCKETS {
                    if let Some(old) = self.buckets_5m.pop_front() {
                        self.sum_5m -= f64::from(old);
                    }
                }
                self.cur_count = 0;
                self.cur_min = f64::INFINITY;
                self.cur_max = f64::NEG_INFINITY;
                self.other_min = f64::INFINITY;
                self.other_max = f64::NEG_INFINITY;
            }
        }
    }

    /// True once at least 3 minutes of 1s motion buckets have accumulated (prevents climb-in bias).
    pub fn is_mature_5m(&self) -> bool {
        self.buckets_5m.len() >= MATURE_5M_MIN_BUCKETS
    }

    /// Short-term (15s) smoothed 0–100 motion index for live display & HA graphs.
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

    #[test]
    fn distinguishes_calm_breathing_from_tossing_and_rejects_partner_roll() {
        let mut tr = MotionTracker::new(200);
        let empty = vec![0.0; 200];

        // Giant 0.25 Hz slow breathing wave (1,000,000 ptp raw!) must NOT score as motion!
        for sec in 0..20 {
            let mut breath = Vec::with_capacity(200);
            for i in 0..200 {
                let t = (sec * 200 + i) as f64 / 200.0;
                breath.push(500_000.0 * (2.0 * PI * 0.25 * t).sin());
            }
            tr.push_with_partner(&breath, &empty, 200);
        }
        assert!(tr.motion_15s() < 8.0, "breathing leaked into motion: {}", tr.motion_15s());

        // Partner rolls violently (2M ptp) rattling 45% (900k) into quiet sleeper -> cancelled!
        let mut partner_roll = vec![0.0; 200];
        let mut coupled_rattle = vec![0.0; 200];
        for i in 0..200 {
            let t = i as f64 / 200.0;
            let wave = (2.0 * PI * 4.0 * t).sin();
            partner_roll[i] = 1_000_000.0 * wave;
            coupled_rattle[i] = 440_000.0 * wave;
        }
        for _ in 0..15 {
            tr.push_with_partner(&coupled_rattle, &partner_roll, 200);
        }
        assert!(tr.motion_15s() < 5.0, "partner roll leaked: {}", tr.motion_15s());

        // Own active tossing (>1.8M ptp at 4 Hz) scores high!
        let mut own_toss = vec![0.0; 200];
        for i in 0..200 {
            let t = i as f64 / 200.0;
            own_toss[i] = 1_000_000.0 * (2.0 * PI * 4.0 * t).sin();
        }
        for _ in 0..30 {
            tr.push_with_partner(&own_toss, &empty, 200);
        }
        assert!(tr.motion_15s() > 60.0, "got {}", tr.motion_15s());
    }
}
