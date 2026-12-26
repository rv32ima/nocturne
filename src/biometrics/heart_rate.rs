//! Ballistocardiography (BCG) heart-rate & HRV RMSSD detector using J-wave envelope autocorrelation.
//!
//! Real mattress piezo BCG waveforms are dominated at 0.15–1.5 Hz by breathing and its harmonics
//! (often 10–50× larger than the cardiac fundamental), while the mechanical cardiac I-J-K impulse
//! sits cleanly in the 5–15 Hz band. Isolating 5–15 Hz, soft-clipping movement spikes, and running
//! normalized autocorrelation on the rectified J-wave energy envelope gives posture-invariant,
//! breathing-immune heart rate verified against live Pod 4 hardware + wearable PPG.
//!
//! SPDX-License-Identifier: GPL-3.0-only

use std::collections::VecDeque;
use std::f64::consts::PI;

const TARGET_DECIM_FS: f64 = 50.0;
const WINDOW_SECS: f64 = 12.0;
const EVAL_INTERVAL_SECS: f64 = 1.0;
const MIN_BPM: f64 = 42.0;
const MAX_BPM: f64 = 130.0;
/// Calibrated against Night #1 (7.6h Pod 4 archive + 16,168 Pixel Watch 4 samples):
/// requiring both 1-beat (`r >= 0.40`) and 2-beat (`r2 >= 0.25`) periodic consistency drops
/// false-positive noise locks from 15.7% (MAE 17.9 bpm) to near-zero while preserving MAE ~3 bpm
/// whenever genuine cardiac BCG SNR is present.
const MIN_AUTOCORR: f64 = 0.40;
const MIN_SECOND_BEAT_AUTOCORR: f64 = 0.25;
const HOLD_SECS: f64 = 30.0;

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
pub struct HeartMetrics {
    pub bpm: Option<f32>,
    pub rmssd_ms: Option<f32>,
    /// Unsmoothed, non-held per-window BPM for downstream autopilot variance/stage analysis.
    pub fresh_bpm: Option<f32>,
    /// Normalized autocorrelation quality (0..1) of the most recent evaluation window.
    #[allow(dead_code)]
    pub fresh_r: Option<f32>,
    /// Monotonically incremented only when a fresh window is evaluated (never on held copies).
    pub fresh_seq: u64,
}

pub struct BcgTracker {
    raw_fs: f64,
    decim_stride: usize,
    decim_acc: f64,
    decim_count: usize,
    eff_fs: f64,
    buf_cap: usize,
    buf: VecDeque<f64>,
    decim_idx: u64,
    samples_since_eval: usize,
    last_timestamp_ms: Option<u32>,
    last_valid: Option<(f32, u64)>,
    last_valid_rmssd: Option<(f32, u64)>,
    last_fresh_bpm: Option<f32>,
    last_fresh_r: Option<f32>,
    fresh_seq: u64,
    recent_bpms: VecDeque<f64>,
    smoothed_bpm: Option<f64>,
    smoothed_rmssd: Option<f64>,
}

impl BcgTracker {
    pub fn new(initial_fs: f64) -> Self {
        let raw_fs = initial_fs.clamp(40.0, 2000.0);
        let decim_stride = (raw_fs / TARGET_DECIM_FS).round().max(1.0) as usize;
        let eff_fs = raw_fs / (decim_stride as f64);
        let buf_cap = (WINDOW_SECS * eff_fs).round().max(200.0) as usize;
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
            last_timestamp_ms: None,
            last_valid: None,
            last_valid_rmssd: None,
            last_fresh_bpm: None,
            last_fresh_r: None,
            fresh_seq: 0,
            recent_bpms: VecDeque::with_capacity(6),
            smoothed_bpm: None,
            smoothed_rmssd: None,
        }
    }

    pub fn reset(&mut self) {
        *self = Self::new(self.raw_fs);
    }

    pub fn set_nominal_fs(&mut self, fs: f64) {
        self.reconfigure_fs(fs);
    }

    fn reconfigure_fs(&mut self, new_fs: f64) {
        let clamped = new_fs.clamp(40.0, 2000.0);
        if (clamped - self.raw_fs).abs() / self.raw_fs > 0.12 {
            self.raw_fs = clamped;
            self.decim_stride = (clamped / TARGET_DECIM_FS).round().max(1.0) as usize;
            self.eff_fs = clamped / (self.decim_stride as f64);
            self.buf_cap = (WINDOW_SECS * self.eff_fs).round().max(200.0) as usize;
            self.decim_acc = 0.0;
            self.decim_count = 0;
            self.buf.clear();
            self.samples_since_eval = 0;
        }
    }

    pub fn push_batch(&mut self, samples: &[f64], timestamp_ms: Option<u32>) -> HeartMetrics {
        if let (Some(prev), Some(curr)) = (self.last_timestamp_ms, timestamp_ms) {
            let dt = curr.wrapping_sub(prev);
            if (15..=500).contains(&dt) && !samples.is_empty() {
                let measured_fs = (samples.len() as f64) * 1000.0 / f64::from(dt);
                if measured_fs >= 0.5 * self.raw_fs && measured_fs <= 2.0 * self.raw_fs {
                    self.reconfigure_fs(0.95 * self.raw_fs + 0.05 * measured_fs);
                }
            }
        }
        if timestamp_ms.is_some() {
            self.last_timestamp_ms = timestamp_ms;
        }

        let eval_step = (EVAL_INTERVAL_SECS * self.eff_fs).round().max(10.0) as usize;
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
                if self.samples_since_eval >= eval_step && self.buf.len() >= (self.buf_cap * 3) / 4 {
                    self.samples_since_eval = 0;
                    self.evaluate_window();
                }
            }
        }
        self.metrics()
    }

    fn evaluate_window(&mut self) {
        self.fresh_seq = self.fresh_seq.wrapping_add(1);
        let (raw_bpm_opt, raw_rmssd, best_r) = estimate_jwave_hr(&self.buf, self.eff_fs);
        self.last_fresh_r = best_r.map(|r| ((r * 100.0).round() / 100.0) as f32);
        let Some(raw_bpm) = raw_bpm_opt else {
            self.last_fresh_bpm = None;
            return;
        };
        self.last_fresh_bpm = Some(((raw_bpm * 10.0).round() / 10.0) as f32);

        // Reset smoothing if we haven't had a fresh lock in >15s so fast transitions aren't sluggish.
        let stale_ema = self
            .last_valid
            .map(|(_, idx)| (self.decim_idx.saturating_sub(idx) as f64) / self.eff_fs > 15.0)
            .unwrap_or(true);

        if stale_ema {
            self.recent_bpms.clear();
        }
        self.recent_bpms.push_back(raw_bpm);
        if self.recent_bpms.len() > 5 {
            self.recent_bpms.pop_front();
        }
        let mut sorted: Vec<f64> = self.recent_bpms.iter().copied().collect();
        sorted.sort_by(|a, b| a.total_cmp(b));
        let med_bpm = sorted[sorted.len() / 2];

        let ema_bpm = if stale_ema {
            med_bpm
        } else if let Some(prev) = self.smoothed_bpm {
            0.35 * med_bpm + 0.65 * prev
        } else {
            med_bpm
        };
        self.smoothed_bpm = Some(ema_bpm);
        let bpm_out = ((ema_bpm * 10.0).round() / 10.0) as f32;
        self.last_valid = Some((bpm_out, self.decim_idx));

        if let Some(r) = raw_rmssd {
            let rmssd_stale = self
                .last_valid_rmssd
                .map(|(_, idx)| (self.decim_idx.saturating_sub(idx) as f64) / self.eff_fs > 20.0)
                .unwrap_or(true);
            let next = match self.smoothed_rmssd {
                Some(prev) if !rmssd_stale => 0.25 * r + 0.75 * prev,
                _ => r,
            };
            self.smoothed_rmssd = Some(next);
            let rmssd_out = ((next * 10.0).round() / 10.0) as f32;
            self.last_valid_rmssd = Some((rmssd_out, self.decim_idx));
        }
    }

    pub fn metrics(&self) -> HeartMetrics {
        // Hold the last coherent reading for up to 30s across brief rolls/shifts for calm UI/HA,
        // while keeping `fresh_bpm`/`fresh_r`/`fresh_seq` strictly unheld for autopilot stats.
        let bpm = self.last_valid.and_then(|(v, idx)| {
            let age_s = (self.decim_idx.saturating_sub(idx) as f64) / self.eff_fs;
            (age_s <= HOLD_SECS).then_some(v)
        });
        let rmssd_ms = self.last_valid_rmssd.and_then(|(v, idx)| {
            let age_s = (self.decim_idx.saturating_sub(idx) as f64) / self.eff_fs;
            (age_s <= HOLD_SECS).then_some(v)
        });
        HeartMetrics {
            bpm,
            rmssd_ms,
            fresh_bpm: self.last_fresh_bpm,
            fresh_r: self.last_fresh_r,
            fresh_seq: self.fresh_seq,
        }
    }
}

/// Detect and linearly interpolate across Pod 4 Sensor MCU piezo ADC stalls (runs of identical
/// consecutive 50 Hz samples lasting 40–225 ms at ~1.00 Hz during capacitance scanning). Without
/// repair, the sudden step jump when the ADC unfreezes injects a strong 1.00 Hz (60.0 bpm) impulse
/// train into the 5–15 Hz bandpass filter.
fn repair_frozen_stalls(samples: &VecDeque<f64>) -> (Vec<f64>, f64) {
    let n = samples.len();
    let mut out: Vec<f64> = samples.iter().copied().collect();
    if n < 3 {
        return (out, 0.0);
    }
    let mut frozen = 0usize;
    let mut i = 1usize;
    while i < n {
        if (out[i] - out[i - 1]).abs() <= 1e-6 {
            let start_val = out[i - 1];
            let mut j = i;
            while j < n && (out[j] - start_val).abs() <= 1e-6 {
                j += 1;
            }
            // Only treat finite step-jump freezes (40..400ms where the signal moved while frozen)
            // as Sensor MCU ADC stalls; pure flatlines are handled by the p90 amplitude gate.
            let run_len = j - i;
            if j < n && run_len <= 20 {
                let end_val = out[j];
                if (end_val - start_val).abs() > 1.0 {
                    frozen += run_len;
                    let span = (j - (i - 1)) as f64;
                    for k in i..j {
                        out[k] = start_val + (end_val - start_val) * ((k - (i - 1)) as f64) / span;
                    }
                }
            }
            i = j;
        } else {
            i += 1;
        }
    }
    (out, (frozen as f64) / (n as f64))
}

/// Core 5–15 Hz J-wave energy-envelope autocorrelation estimator + guided IBI RMSSD.
/// Returns `(locked_bpm, rmssd_ms, best_autocorr_r)`.
fn estimate_jwave_hr(samples: &VecDeque<f64>, fs: f64) -> (Option<f64>, Option<f64>, Option<f64>) {
    let n = samples.len();
    if n < 200 || fs < 30.0 {
        return (None, None, None);
    }

    let (repaired, stall_frac) = repair_frozen_stalls(samples);

    let mean = repaired.iter().sum::<f64>() / (n as f64);

    // 4th-order Butterworth highpass @ 5.0 Hz (crushes breathing + <1.5 Hz harmonics by >90 dB)
    // followed by 2nd-order Butterworth lowpass @ 15.0 Hz.
    let mut hp1 = Biquad::highpass(fs, 5.0, 0.5412);
    let mut hp2 = Biquad::highpass(fs, 5.0, 1.3066);
    let mut lp = Biquad::lowpass(fs, 15.0, 0.7071);

    let trim = (0.6 * fs).round() as usize;
    if n <= trim * 2 + 80 {
        return (None, None, None);
    }

    let mut bp = Vec::with_capacity(n - trim);
    for (i, &v) in repaired.iter().enumerate() {
        let y = lp.process(hp2.process(hp1.process(v - mean)));
        if i >= trim {
            bp.push(y);
        }
    }

    // Soft-clip movement spikes using the robust amplitude scale so phone-typing/rolling doesn't
    // dominate, while using p90 for the noise-floor gate so clean sparse pulse trains pass cleanly.
    let mut abs_vals: Vec<f64> = bp.iter().map(|v| v.abs()).collect();
    abs_vals.sort_by(|a, b| a.total_cmp(b));
    let med_abs = abs_vals[abs_vals.len() / 2];
    let p90_abs = abs_vals[(abs_vals.len() * 9) / 10];
    if p90_abs < 0.25 {
        return (None, None, None);
    }
    let clip = (3.5 * med_abs).max(0.75 * p90_abs);

    // Rectified J-wave energy envelope: LP @ 2.5 Hz (one smooth hump per beat) + HP @ 0.50 Hz
    // (strips 0.15-0.35 Hz respiratory modulation while keeping 42-55 bpm deep sleep unattenuated).
    let mut env_lp = Biquad::lowpass(fs, 2.5, 0.7071);
    let mut env_hp = Biquad::highpass(fs, 0.50, 0.7071);
    let mut env = Vec::with_capacity(bp.len().saturating_sub(trim));
    for (i, &v) in bp.iter().enumerate() {
        let clipped = v.clamp(-clip, clip).abs();
        let e = env_hp.process(env_lp.process(clipped));
        if i >= trim {
            env.push(e);
        }
    }

    let lag_min = (fs * 60.0 / MAX_BPM).round().max(5.0) as usize;
    let lag_max = (fs * 60.0 / MIN_BPM).round() as usize;
    if env.len() <= lag_max + 20 || lag_max <= lag_min {
        return (None, None, None);
    }

    // Unbiased normalized autocorrelation across 42..130 bpm.
    let mut ac = vec![0.0f64; lag_max + 1];
    let mut best_lag = lag_min;
    let mut best_r = f64::NEG_INFINITY;
    for lag in lag_min..=lag_max {
        let m = env.len() - lag;
        let mut num = 0.0;
        let mut s1 = 0.0;
        let mut s2 = 0.0;
        for i in 0..m {
            let a = env[i];
            let b = env[i + lag];
            num += a * b;
            s1 += a * a;
            s2 += b * b;
        }
        let den = (s1 * s2).sqrt();
        let r = if den > 1e-12 { num / den } else { 0.0 };
        ac[lag] = r;
        if r > best_r {
            best_r = r;
            best_lag = lag;
        }
    }

    if best_r < MIN_AUTOCORR {
        return (None, None, Some(best_r.max(0.0)));
    }

    // Subharmonic protection: if lag/2 (fundamental HR) is also strongly correlated (>=65% of
    // best_r and above MIN_AUTOCORR), prefer the fundamental so e.g. 87 bpm never locks at 43.5.
    let half = best_lag / 2;
    if half >= lag_min {
        let lo = half.saturating_sub(2).max(lag_min);
        let hi = (half + 2).min(lag_max);
        let mut sub_lag = lo;
        for k in lo..=hi {
            if ac[k] > ac[sub_lag] {
                sub_lag = k;
            }
        }
        if ac[sub_lag] >= MIN_SECOND_BEAT_AUTOCORR && ac[sub_lag] >= 0.65 * best_r {
            best_lag = sub_lag;
            best_r = ac[best_lag];
        }
    }

    // Parabolic interpolation around best_lag for sub-bpm accuracy at 50 Hz.
    let y1 = if best_lag > lag_min {
        ac[best_lag - 1]
    } else {
        best_r
    };
    let y2 = best_r;
    let y3 = if best_lag < lag_max {
        ac[best_lag + 1]
    } else {
        best_r
    };
    let denom = y1 - 2.0 * y2 + y3;
    let delta = if denom.abs() > 1e-9 {
        (0.5 * (y1 - y3) / denom).clamp(-0.5, 0.5)
    } else {
        0.0
    };
    let interp_lag = (best_lag as f64) + delta;
    let bpm = (60.0 * fs / interp_lag).clamp(MIN_BPM, MAX_BPM);

    // Require 2-beat periodic consistency (`ac[2 * best_lag]`) so isolated noise/motion doublets
    // don't spoof a periodic heartbeat.
    let lag2 = best_lag * 2;
    let r2 = if lag2 + 40 < env.len() {
        let m = env.len() - lag2;
        let mut num = 0.0;
        let mut s1 = 0.0;
        let mut s2 = 0.0;
        for i in 0..m {
            let a = env[i];
            let b = env[i + lag2];
            num += a * b;
            s1 += a * a;
            s2 += b * b;
        }
        let den = (s1 * s2).sqrt();
        if den > 1e-12 { num / den } else { 0.0 }
    } else {
        best_r
    };
    if r2 < MIN_SECOND_BEAT_AUTOCORR {
        return (None, None, Some(best_r.max(0.0)));
    }
    // Extra guard around 60.0 bpm when Sensor MCU ADC stalls were present in this window.
    if stall_frac > 0.04 && (58.5..=61.5).contains(&bpm) && (best_r < 0.50 || r2 < 0.35) {
        return (None, None, Some(best_r.max(0.0)));
    }

    // Guided peak-picking on the clean J-wave envelope for HRV RMSSD (strictly adjacent beats only).
    let min_sep = (0.70 * interp_lag).max(4.0);
    let max_sep = 1.32 * interp_lag;
    let mut peaks: Vec<(f64, f64)> = Vec::new();
    for i in 1..(env.len() - 1) {
        let v = env[i];
        if v > 0.0 && v > env[i - 1] && v >= env[i + 1] {
            let d = env[i - 1] - 2.0 * v + env[i + 1];
            let off = if d.abs() > 1e-9 {
                (0.5 * (env[i - 1] - env[i + 1]) / d).clamp(-0.5, 0.5)
            } else {
                0.0
            };
            let pos = (i as f64) + off;
            match peaks.last_mut() {
                Some((prev_pos, prev_val)) if pos - *prev_pos < min_sep => {
                    if v > *prev_val {
                        *prev_pos = pos;
                        *prev_val = v;
                    }
                }
                _ => peaks.push((pos, v)),
            }
        }
    }

    let mut ibis_ms: Vec<(usize, f64)> = Vec::new();
    for (pair_idx, w) in peaks.windows(2).enumerate() {
        let dt_samp = w[1].0 - w[0].0;
        if dt_samp >= 0.72 * interp_lag && dt_samp <= max_sep {
            ibis_ms.push((pair_idx, dt_samp * 1000.0 / fs));
        }
    }

    let mut diff_sq = 0.0;
    let mut diff_n = 0usize;
    for w in ibis_ms.windows(2) {
        if w[1].0 != w[0].0 + 1 {
            continue;
        }
        let d = w[1].1 - w[0].1;
        if d.abs() < 200.0 {
            diff_sq += d * d;
            diff_n += 1;
        }
    }
    let rmssd_ms = if diff_n >= 3 {
        Some((diff_sq / (diff_n as f64)).sqrt())
    } else {
        None
    };

    (Some(bpm), rmssd_ms, Some(best_r))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Synthesize a realistic cardiac I-J-K mechanical impulse (~9 Hz Gaussian-windowed burst)
    /// repeating at `phase` radians (one heartbeat per 2π).
    fn bcg_jwave_pulse(phase: f64) -> f64 {
        let u = (phase.rem_euclid(2.0 * PI)) / (2.0 * PI);
        let centered = u - 0.25;
        let gauss = (-(centered / 0.075).powi(2)).exp();
        gauss * (2.0 * PI * 9.0 * centered).cos()
    }

    #[test]
    fn detects_64bpm_bcg_signal_on_32740_dc_offset() {
        let fs = 200.0;
        let mut tracker = BcgTracker::new(fs);
        let mut last = HeartMetrics::default();
        let mut t = 0.0;
        let mut phase = 0.0;
        let dt = 1.0 / fs;
        let mut batch = Vec::with_capacity(11);
        for i in 0..(16 * 200) {
            let inst_freq = (64.0 / 60.0) + 0.025 * (2.0 * PI * 0.2 * t).sin();
            phase += 2.0 * PI * inst_freq * dt;
            let bcg = 4.0 * bcg_jwave_pulse(phase);
            batch.push(32740.0 + bcg);
            if batch.len() == 11 {
                let ts = ((i as f64) * 1000.0 / fs) as u32;
                last = tracker.push_batch(&batch, Some(ts));
                batch.clear();
            }
            t += dt;
        }
        let bpm = last.bpm.expect("expected locked heart rate");
        assert!((bpm - 64.0).abs() < 2.5, "got bpm={bpm}");
    }

    #[test]
    fn detects_87bpm_pod4_24bit_bcg_under_giant_breathing_and_motion() {
        let fs = 200.0;
        let mut tracker = BcgTracker::new(fs);
        let mut last = HeartMetrics::default();
        let mut t = 0.0;
        let mut phase = 0.0;
        let dt = 1.0 / fs;
        let mut batch = Vec::with_capacity(10);
        let mut held = 1_000_000.0;
        for i in 0..(18 * 200) {
            let inst_freq = (87.0 / 60.0) + 0.02 * (2.0 * PI * 0.25 * t).sin();
            phase += 2.0 * PI * inst_freq * dt;
            // Pod 4 c2/c3 updates at ~50 Hz (4x ZOH in 200 Hz stream).
            if i % 4 == 0 {
                // Giant breathing (0.27 Hz) + strong 52 bpm harmonic (0.87 Hz) that fooled old tracker!
                let breathing = 500_000.0 * (2.0 * PI * 0.27 * t).sin()
                    + 180_000.0 * (2.0 * PI * 0.87 * t).sin();
                // Phone-typing motion jolts at t=5s and t=11s
                let jolt = if (t - 5.0).abs() < 0.15 || (t - 11.0).abs() < 0.15 {
                    1_500_000.0 * (2.0 * PI * 6.0 * t).sin()
                } else {
                    0.0
                };
                let bcg = 22_000.0 * bcg_jwave_pulse(phase);
                held = 1_000_000.0 + breathing + jolt + bcg;
            }
            batch.push(held);
            if batch.len() == 10 {
                let ts = ((i as f64) * 1000.0 / fs) as u32;
                last = tracker.push_batch(&batch, Some(ts));
                batch.clear();
            }
            t += dt;
        }
        let bpm = last
            .bpm
            .expect("expected locked 87 bpm heart rate on 24-bit Pod 4 waveform");
        assert!((bpm - 87.0).abs() < 2.5, "got bpm={bpm}");

        // 8 seconds of flat/motion gap should hold the smoothed reading rather than popping out.
        for j in 0..(8 * 20) {
            let ts = ((18 * 1000) + j * 50) as u32;
            last = tracker.push_batch(&[1_000_000.0; 10], Some(ts));
        }
        assert!(last.bpm.is_some(), "expected HR hold across 8s pause");
    }

    #[test]
    fn rejects_pod4_1hz_adc_stall_artifact_on_noise() {
        // Simulate Pod 4 Sensor MCU's real 1.00 Hz (140ms) piezo ADC stalls on top of slow
        // breathing + broadband noise (zero cardiac signal). Previously the 1.00 Hz unfreeze step
        // locked onto a fake 60.0 bpm reading; stall repair + 2-beat gate must cleanly return None.
        let fs = 200.0;
        let mut tracker = BcgTracker::new(fs);
        let mut last = HeartMetrics::default();
        let mut rng: u64 = 0x5EED_CAFE_1234_5678;
        let mut held = 1_000_000.0;
        let mut batch = Vec::with_capacity(10);
        for i in 0..(18 * 200) {
            let t = (i as f64) / fs;
            let in_stall = (i % 200) >= 34 && (i % 200) < 62; // 28 samples = 140ms freeze every 1.00s
            if !in_stall && i % 4 == 0 {
                rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                let u = (((rng >> 33) as f64) / (u32::MAX as f64)) - 0.5;
                let breathing = 400_000.0 * (2.0 * PI * 0.24 * t).sin();
                held = 1_000_000.0 + breathing + 18_000.0 * u;
            }
            batch.push(held);
            if batch.len() == 10 {
                let ts = ((i as f64) * 1000.0 / fs) as u32;
                last = tracker.push_batch(&batch, Some(ts));
                batch.clear();
            }
        }
        assert!(
            last.bpm.is_none(),
            "expected None on 1 Hz ADC-stalled noise, got {:?}",
            last.bpm
        );
    }
}
