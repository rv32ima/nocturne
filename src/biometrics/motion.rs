//! Piezo motion & 5-minute restlessness index (0–100) for Local Autopilot and MQTT telemetry.
//! SPDX-License-Identifier: GPL-3.0-only

use std::collections::VecDeque;

/// Pod 4 24-bit `0x35` piezo baseline resting ptp (~250k) vs active tossing (~2.5M+).
const RESTING_PTP: f64 = 250_000.0;
const FULL_MOTION_SPAN: f64 = 2_250_000.0;
const WINDOW_5M_BUCKETS: usize = 300;
const WINDOW_15S_BUCKETS: usize = 15;

pub struct MotionTracker {
    bucket_samples: usize,
    cur_count: usize,
    cur_min: f64,
    cur_max: f64,
    buckets_5m: VecDeque<f32>,
    sum_5m: f64,
}

impl MotionTracker {
    pub fn new(fs_hz: usize) -> Self {
        Self {
            bucket_samples: fs_hz.clamp(50, 2000),
            cur_count: 0,
            cur_min: f64::INFINITY,
            cur_max: f64::NEG_INFINITY,
            buckets_5m: VecDeque::with_capacity(WINDOW_5M_BUCKETS + 1),
            sum_5m: 0.0,
        }
    }

    pub fn reset(&mut self) {
        self.cur_count = 0;
        self.cur_min = f64::INFINITY;
        self.cur_max = f64::NEG_INFINITY;
        self.buckets_5m.clear();
        self.sum_5m = 0.0;
    }

    pub fn push(&mut self, samples: &[f64], fs_hz: u32) {
        if (50..=2000).contains(&fs_hz) {
            self.bucket_samples = fs_hz as usize;
        }
        for &v in samples {
            if v < self.cur_min {
                self.cur_min = v;
            }
            if v > self.cur_max {
                self.cur_max = v;
            }
            self.cur_count += 1;
            if self.cur_count >= self.bucket_samples {
                let ptp = (self.cur_max - self.cur_min).max(0.0);
                let score = (((ptp - RESTING_PTP) / FULL_MOTION_SPAN) * 100.0).clamp(0.0, 100.0)
                    as f32;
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
            }
        }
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
    fn distinguishes_calm_sleep_from_sustained_tossing() {
        let mut tr = MotionTracker::new(200);
        let mut calm = vec![0.0; 200];
        calm[0] = 350_000.0;
        for _ in 0..30 {
            tr.push(&calm, 200);
        }
        assert!(tr.motion_15s() < 10.0, "got {}", tr.motion_15s());
        assert!(tr.restlessness_5m() < 10.0);

        let mut toss = vec![0.0; 200];
        toss[0] = 2_000_000.0;
        for _ in 0..60 {
            tr.push(&toss, 200);
        }
        assert!(tr.motion_15s() > 60.0, "got {}", tr.motion_15s());
        assert!(tr.restlessness_5m() > 40.0, "got {}", tr.restlessness_5m());
    }
}
