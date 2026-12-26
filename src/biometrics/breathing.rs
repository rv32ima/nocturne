//! Respiratory rate (breathing) estimator from 24-bit mattress piezo waveforms.
//!
//! Decimates the raw 200 Hz Pod 4 piezo channel down to 10 Hz, applies a 0.12–0.50 Hz
//! Butterworth bandpass filter with robust movement soft-clipping, and computes unbiased
//! normalized autocorrelation across 8–28 breaths/min with parabolic lag interpolation.
//!
//! SPDX-License-Identifier: GPL-3.0-only

use std::collections::VecDeque;
use std::f64::consts::PI;

const TARGET_DECIM_FS: f64 = 10.0;
const WINDOW_SECS: f64 = 26.0;
const EVAL_INTERVAL_SECS: f64 = 2.0;
const MIN_RPM: f64 = 8.0;
const MAX_RPM: f64 = 28.0;
const MIN_AUTOCORR: f64 = 0.28;
const HOLD_SECS: f64 = 45.0;

#[derive(Debug, Clone, Copy)]
struct Biquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1: f64,
    z2: f64,
}

impl Biquad {
    fn highpass(fs: f64, fc: f64, q: f64) -> Self {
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

    fn lowpass(fs: f64, fc: f64, q: f64) -> Self {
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

    fn process(&mut self, x: f64) -> f64 {
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        y
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct BreathingMetrics {
    pub rpm: Option<f32>,
    /// Unsmoothed, non-held per-window breathing rate (None when autocorr drops below threshold).
    pub fresh_rpm: Option<f32>,
    /// Normalized autocorrelation coherence (0..1) of the latest 2s evaluation (drops in phasic REM!).
    pub fresh_r: Option<f32>,
    pub fresh_seq: u64,
}

pub struct BreathingTracker {
    raw_fs: f64,
    decim_stride: usize,
    decim_acc: f64,
    decim_count: usize,
    eff_fs: f64,
    buf_cap: usize,
    buf: VecDeque<f64>,
    decim_idx: u64,
    samples_since_eval: usize,
    last_valid: Option<(f32, u64)>,
    last_fresh_rpm: Option<f32>,
    last_fresh_r: Option<f32>,
    fresh_seq: u64,
    recent_rpms: VecDeque<f64>,
    smoothed_rpm: Option<f64>,
}

impl BreathingTracker {
    pub fn new(initial_fs: f64) -> Self {
        let raw_fs = initial_fs.clamp(20.0, 2000.0);
        let decim_stride = (raw_fs / TARGET_DECIM_FS).round().max(1.0) as usize;
        let eff_fs = raw_fs / (decim_stride as f64);
        let buf_cap = (WINDOW_SECS * eff_fs).round().max(120.0) as usize;
        Self {
            raw_fs,
            decim_stride,
            decim_acc: 0.0,
            decim_count: 0,
            eff_fs,
            buf_cap,
            buf: VecDeque::with_capacity(buf_cap + 4),
            decim_idx: 0,
            samples_since_eval: 0,
            last_valid: None,
            last_fresh_rpm: None,
            last_fresh_r: None,
            fresh_seq: 0,
            recent_rpms: VecDeque::with_capacity(6),
            smoothed_rpm: None,
        }
    }

    pub fn reset(&mut self) {
        *self = Self::new(self.raw_fs);
    }

    pub fn set_nominal_fs(&mut self, fs: f64) {
        let clamped = fs.clamp(20.0, 2000.0);
        if (clamped - self.raw_fs).abs() / self.raw_fs > 0.12 {
            *self = Self::new(clamped);
        }
    }

    pub fn push_batch(&mut self, samples: &[f64]) -> BreathingMetrics {
        let eval_step = (EVAL_INTERVAL_SECS * self.eff_fs).round().max(5.0) as usize;
        for &raw in samples {
            self.decim_acc += raw;
            self.decim_count += 1;
            if self.decim_count >= self.decim_stride {
                let avg = self.decim_acc / (self.decim_count as f64);
                self.decim_acc = 0.0;
                self.decim_count = 0;
                self.decim_idx += 1;
                self.buf.push_back(avg);
                if self.buf.len() > self.buf_cap {
                    self.buf.pop_front();
                }
                self.samples_since_eval += 1;
                if self.samples_since_eval >= eval_step && self.buf.len() >= (self.buf_cap * 2) / 3
                {
                    self.samples_since_eval = 0;
                    self.evaluate_window();
                }
            }
        }
        self.metrics()
    }

    fn evaluate_window(&mut self) {
        self.fresh_seq = self.fresh_seq.wrapping_add(1);
        let (raw_rpm_opt, best_r) = estimate_breathing_rpm(&self.buf, self.eff_fs);
        self.last_fresh_r = best_r.map(|r| ((r * 100.0).round() / 100.0) as f32);
        let Some(raw_rpm) = raw_rpm_opt else {
            self.last_fresh_rpm = None;
            return;
        };
        self.last_fresh_rpm = Some(((raw_rpm * 10.0).round() / 10.0) as f32);

        let stale = self
            .last_valid
            .map(|(_, idx)| (self.decim_idx.saturating_sub(idx) as f64) / self.eff_fs > 25.0)
            .unwrap_or(true);
        if stale {
            self.recent_rpms.clear();
        }
        self.recent_rpms.push_back(raw_rpm);
        if self.recent_rpms.len() > 5 {
            self.recent_rpms.pop_front();
        }
        let mut sorted: Vec<f64> = self.recent_rpms.iter().copied().collect();
        sorted.sort_by(|a, b| a.total_cmp(b));
        let med = sorted[sorted.len() / 2];

        let ema = if stale {
            med
        } else if let Some(prev) = self.smoothed_rpm {
            0.30 * med + 0.70 * prev
        } else {
            med
        };
        self.smoothed_rpm = Some(ema);
        let rounded = ((ema * 10.0).round() / 10.0) as f32;
        self.last_valid = Some((rounded, self.decim_idx));
    }

    pub fn metrics(&self) -> BreathingMetrics {
        let rpm = self.last_valid.and_then(|(v, idx)| {
            let age_s = (self.decim_idx.saturating_sub(idx) as f64) / self.eff_fs;
            (age_s <= HOLD_SECS).then_some(v)
        });
        BreathingMetrics {
            rpm,
            fresh_rpm: self.last_fresh_rpm,
            fresh_r: self.last_fresh_r,
            fresh_seq: self.fresh_seq,
        }
    }
}

fn estimate_breathing_rpm(samples: &VecDeque<f64>, fs: f64) -> (Option<f64>, Option<f64>) {
    let n = samples.len();
    if n < 120 || fs < 5.0 {
        return (None, None);
    }

    let mean = samples.iter().sum::<f64>() / (n as f64);
    let mut hp = Biquad::highpass(fs, 0.12, 0.7071);
    let mut lp = Biquad::lowpass(fs, 0.50, 0.7071);
    let trim = (2.5 * fs).round() as usize;
    if n <= trim + 90 {
        return (None, None);
    }

    let mut bp = Vec::with_capacity(n - trim);
    for (i, &v) in samples.iter().enumerate() {
        let y = lp.process(hp.process(v - mean));
        if i >= trim {
            bp.push(y);
        }
    }

    let mut abs_vals: Vec<f64> = bp.iter().map(|v| v.abs()).collect();
    abs_vals.sort_by(|a, b| a.total_cmp(b));
    let med_abs = abs_vals[abs_vals.len() / 2];
    let p90_abs = abs_vals[(abs_vals.len() * 9) / 10];
    if p90_abs < 0.5 {
        return (None, None);
    }
    let clip = (3.5 * med_abs).max(1.25 * p90_abs);
    let mut sig: Vec<f64> = bp.iter().map(|&v| v.clamp(-clip, clip)).collect();
    let s_mean = sig.iter().sum::<f64>() / (sig.len() as f64);
    for v in &mut sig {
        *v -= s_mean;
    }

    let lag_min = (fs * 60.0 / MAX_RPM).round().max(3.0) as usize;
    let lag_max = (fs * 60.0 / MIN_RPM).round() as usize;
    if sig.len() <= lag_max + 10 || lag_max <= lag_min {
        return (None, None);
    }

    let mut corr = vec![0.0f64; lag_max + 2];
    for lag in (lag_min.saturating_sub(1))..=(lag_max + 1).min(sig.len() - 1) {
        let m = sig.len() - lag;
        let mut num = 0.0;
        let mut e1 = 0.0;
        let mut e2 = 0.0;
        for i in 0..m {
            let a = sig[i];
            let b = sig[i + lag];
            num += a * b;
            e1 += a * a;
            e2 += b * b;
        }
        let denom = (e1 * e2).sqrt();
        corr[lag] = if denom > 1e-12 { num / denom } else { 0.0 };
    }

    let mut best_lag = 0usize;
    let mut best_r = f64::NEG_INFINITY;
    for lag in lag_min..=lag_max {
        if corr[lag] > best_r
            && corr[lag] >= corr[lag.saturating_sub(1)]
            && corr[lag] >= corr[(lag + 1).min(lag_max + 1)]
        {
            best_r = corr[lag];
            best_lag = lag;
        }
    }
    if best_lag == 0 || best_r < MIN_AUTOCORR {
        let reported_r = if best_r.is_finite() { Some(best_r.max(0.0)) } else { Some(0.0) };
        return (None, reported_r);
    }

    // Subharmonic protection: if half-lag (double frequency = 1 breath vs 2 breaths) is nearly
    // as strong, prefer the fundamental breath period.
    let half = best_lag / 2;
    if half >= lag_min {
        let lo = half.saturating_sub(2).max(lag_min);
        let hi = (half + 2).min(lag_max);
        let mut sub_lag = 0usize;
        let mut sub_r = f64::NEG_INFINITY;
        for l in lo..=hi {
            if corr[l] > sub_r {
                sub_r = corr[l];
                sub_lag = l;
            }
        }
        if sub_lag > 0 && sub_r >= best_r * 0.72 && sub_r >= MIN_AUTOCORR {
            best_lag = sub_lag;
            best_r = sub_r;
        }
    }

    // Parabolic interpolation around best_lag for sub-sample precision.
    let y0 = corr[best_lag.saturating_sub(1)];
    let y1 = corr[best_lag];
    let y2 = corr[(best_lag + 1).min(lag_max + 1)];
    let denom = 2.0 * (2.0 * y1 - y0 - y2);
    let delta = if denom.abs() > 1e-9 {
        ((y2 - y0) / denom).clamp(-0.5, 0.5)
    } else {
        0.0
    };
    let refined_lag = (best_lag as f64) + delta;
    let rpm = 60.0 * fs / refined_lag;
    if (MIN_RPM..=MAX_RPM).contains(&rpm) {
        (Some(rpm), Some(best_r))
    } else {
        (None, Some(best_r))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_16rpm_breathing_under_87bpm_bcg_and_dc_offset() {
        let mut tracker = BreathingTracker::new(200.0);
        let fs = 200.0;
        let breath_hz = 16.1 / 60.0;
        let hr_hz = 87.0 / 60.0;

        let mut batch = Vec::with_capacity(40);
        let mut rpm = None;
        for i in 0..(200 * 32) {
            let t = (i as f64) / fs;
            let dc = 5_200_000.0;
            let breath = 120_000.0 * (2.0 * PI * breath_hz * t).sin()
                + 18_000.0 * (2.0 * PI * 2.0 * breath_hz * t).sin();
            let cardiac = 6_500.0 * (2.0 * PI * hr_hz * t).sin()
                + 5_000.0 * (2.0 * PI * 6.0 * t).sin() * ((2.0 * PI * hr_hz * t).sin().max(0.0));
            batch.push(dc + breath + cardiac);
            if batch.len() == 40 {
                rpm = tracker.push_batch(&batch).rpm;
                batch.clear();
            }
        }
        let est = rpm.expect("expected breathing rate lock");
        assert!(
            (est - 16.1).abs() <= 0.6,
            "expected ~16.1 br/min, got {est}"
        );
    }

    #[test]
    fn survives_brief_movement_spike_at_13rpm() {
        let mut tracker = BreathingTracker::new(200.0);
        let fs = 200.0;
        let breath_hz = 13.5 / 60.0;

        let mut batch = Vec::with_capacity(40);
        let mut rpm = None;
        for i in 0..(200 * 34) {
            let t = (i as f64) / fs;
            let mut v = 80_000.0 * (2.0 * PI * breath_hz * t).sin();
            if (14.0..15.0).contains(&t) {
                v += 1_500_000.0 * (2.0 * PI * 1.8 * t).sin();
            }
            batch.push(v);
            if batch.len() == 40 {
                rpm = tracker.push_batch(&batch).rpm;
                batch.clear();
            }
        }
        let est = rpm.expect("expected breathing rate lock after shift");
        assert!(
            (est - 13.5).abs() <= 0.8,
            "expected ~13.5 br/min, got {est}"
        );
    }
}
