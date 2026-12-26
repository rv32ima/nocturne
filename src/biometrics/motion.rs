//! High-passed (>5 Hz), coupling-invariant piezo motion & 5-minute restlessness index (0–100).
//!
//! Uses a 5.0 Hz high-pass filter to reject slow breathing (~0.25 Hz) and low-frequency cardiac
//! coupling, cancels 45% opposite-side mechanical mattress crosstalk, and scores 1-second RMS
//! bursts relative to each sleeper's own rolling quiet floor (clamped to `[12k, 65k]` on Pod 4
//! 24-bit `0x35` piezo). That keeps quiet deep sleep (<8) immune to body-coupling amplitude
//! changes while still catching both brief rolls and sustained tossing.
//!
//! SPDX-License-Identifier: GPL-3.0-only

use std::collections::VecDeque;
use std::f64::consts::PI;

const MOTION_HP_HZ: f64 = 5.0;
const MIN_QUIET_RMS: f64 = 12_000.0;
const MAX_QUIET_RMS: f64 = 65_000.0;
const BURST_RATIO_START: f64 = 1.55;
const BURST_RATIO_FULL: f64 = 6.0;
const PARTNER_CROSSTALK_RATIO: f64 = 0.45;
const QUIET_FLOOR_WINDOW: usize = 60;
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
    cur_sq_sum: f64,
    other_sq_sum: f64,
    other_count: usize,
    recent_rms: VecDeque<f64>,
    buckets_5m: VecDeque<f32>,
    sum_5m: f64,
}

impl MotionTracker {
    pub fn new(fs_hz: usize) -> Self {
        let fs = fs_hz.clamp(50, 2000);
        Self {
            bucket_samples: fs,
            hp_self: OnePoleHp::new(fs as f64, MOTION_HP_HZ),
            hp_other: OnePoleHp::new(fs as f64, MOTION_HP_HZ),
            cur_count: 0,
            cur_sq_sum: 0.0,
            other_sq_sum: 0.0,
            other_count: 0,
            recent_rms: VecDeque::with_capacity(QUIET_FLOOR_WINDOW + 1),
            buckets_5m: VecDeque::with_capacity(WINDOW_5M_BUCKETS + 1),
            sum_5m: 0.0,
        }
    }

    pub fn reset(&mut self) {
        *self = Self::new(self.bucket_samples);
    }

    fn quiet_floor(&self) -> f64 {
        if self.recent_rms.len() < 8 {
            return 22_000.0;
        }
        let mut sorted: Vec<f64> = self.recent_rms.iter().copied().collect();
        sorted.sort_by(|a, b| a.total_cmp(b));
        // 30th percentile tracks the sleeper's calm baseline without chasing tosses.
        let p30 = sorted[sorted.len() * 3 / 10];
        p30.clamp(MIN_QUIET_RMS, MAX_QUIET_RMS)
    }

    pub fn push_with_partner(&mut self, samples: &[f64], partner_samples: &[f64], fs_hz: u32) {
        if (50..=2000).contains(&fs_hz) && (fs_hz as usize) != self.bucket_samples {
            self.bucket_samples = fs_hz as usize;
            self.hp_self = OnePoleHp::new(f64::from(fs_hz), MOTION_HP_HZ);
            self.hp_other = OnePoleHp::new(f64::from(fs_hz), MOTION_HP_HZ);
        }
        for (i, &v) in samples.iter().enumerate() {
            let y = self.hp_self.process(v);
            self.cur_sq_sum += y * y;
            if let Some(&ov) = partner_samples.get(i) {
                let oy = self.hp_other.process(ov);
                self.other_sq_sum += oy * oy;
                self.other_count += 1;
            }
            self.cur_count += 1;
            if self.cur_count >= self.bucket_samples {
                let rms_self = (self.cur_sq_sum / self.cur_count as f64).sqrt();
                let rms_other = if self.other_count > 0 {
                    (self.other_sq_sum / self.other_count as f64).sqrt()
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
                let score = (((ratio - BURST_RATIO_START)
                    / (BURST_RATIO_FULL - BURST_RATIO_START))
                    * 100.0)
                    .clamp(0.0, 100.0) as f32;

                self.buckets_5m.push_back(score);
                self.sum_5m += f64::from(score);
                if self.buckets_5m.len() > WINDOW_5M_BUCKETS {
                    if let Some(old) = self.buckets_5m.pop_front() {
                        self.sum_5m -= f64::from(old);
                    }
                }
                self.cur_count = 0;
                self.cur_sq_sum = 0.0;
                self.other_sq_sum = 0.0;
                self.other_count = 0;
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

        // Giant 0.25 Hz slow breathing wave + steady 25k quiet coupling must NOT score as motion!
        for sec in 0..25 {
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
        for _ in 0..15 {
            tr.push_with_partner(&coupled_rattle, &partner_roll, 200);
        }
        assert!(
            tr.motion_15s() < 5.0,
            "partner roll leaked: {}",
            tr.motion_15s()
        );

        // Own active tossing (800k amp @ 6 Hz) scores high!
        let mut own_toss = vec![0.0; 200];
        for i in 0..200 {
            let t = i as f64 / 200.0;
            own_toss[i] = 800_000.0 * (2.0 * PI * 6.0 * t).sin();
        }
        for _ in 0..25 {
            tr.push_with_partner(&own_toss, &empty, 200);
        }
        assert!(
            tr.motion_15s() > 35.0,
            "own tossing too low: {}",
            tr.motion_15s()
        );
    }
}
