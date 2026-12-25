//! Ballistocardiography (BCG) heart-rate & HRV RMSSD detector in f64 precision.
//! Uses f64 throughout because Pod 4 piezo channels sit near ~32740 DC with ±1–2 LSB BCG swings.
//! SPDX-License-Identifier: GPL-3.0-only

use std::collections::VecDeque;
use std::f64::consts::PI;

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
}

pub struct BcgTracker {
    fs: f64,
    hp1: Biquad,
    hp2: Biquad,
    lp: Biquad,
    ma_buf: VecDeque<f64>,
    ma_sum: f64,
    ma_len: usize,
    stat_buf: VecDeque<f64>,
    stat_sum: f64,
    stat_sq: f64,
    stat_len: usize,
    sample_idx: u64,
    in_peak: bool,
    peak_val: f64,
    peak_idx: u64,
    last_beat_idx: Option<u64>,
    recent_peaks: VecDeque<f64>,
    ibis_ms: VecDeque<f64>,
    dc_est: Option<f64>,
    last_timestamp_ms: Option<u32>,
    last_valid: Option<(HeartMetrics, u64)>,
    last_ema_beat_idx: Option<u64>,
    smoothed_bpm: Option<f64>,
}

impl BcgTracker {
    pub fn new(initial_fs: f64) -> Self {
        let fs = initial_fs.clamp(50.0, 2000.0);
        let ma_len = ((0.18 * fs).round() as usize).max(4);
        let stat_len = ((4.0 * fs).round() as usize).max(32);
        Self {
            fs,
            // 4th-order Butterworth highpass @ 0.80 Hz crushes giant 0.2-0.3 Hz breathing waves (~-40 dB).
            hp1: Biquad::highpass(fs, 0.80, 0.5412),
            hp2: Biquad::highpass(fs, 0.80, 1.3066),
            lp: Biquad::lowpass(fs, 2.20, 0.7071),
            ma_buf: VecDeque::with_capacity(ma_len + 1),
            ma_sum: 0.0,
            ma_len,
            stat_buf: VecDeque::with_capacity(stat_len + 1),
            stat_sum: 0.0,
            stat_sq: 0.0,
            stat_len,
            sample_idx: 0,
            in_peak: false,
            peak_val: f64::NEG_INFINITY,
            peak_idx: 0,
            last_beat_idx: None,
            recent_peaks: VecDeque::with_capacity(12),
            ibis_ms: VecDeque::with_capacity(20),
            dc_est: None,
            last_timestamp_ms: None,
            last_valid: None,
            last_ema_beat_idx: None,
            smoothed_bpm: None,
        }
    }

    pub fn reset(&mut self) {
        *self = Self::new(self.fs);
    }

    pub fn set_nominal_fs(&mut self, fs: f64) {
        self.reconfigure_fs(fs);
    }

    fn reconfigure_fs(&mut self, new_fs: f64) {
        let clamped = new_fs.clamp(50.0, 2000.0);
        if (clamped - self.fs).abs() / self.fs > 0.08 {
            self.fs = clamped;
            self.hp1 = Biquad::highpass(clamped, 0.80, 0.5412);
            self.hp2 = Biquad::highpass(clamped, 0.80, 1.3066);
            self.lp = Biquad::lowpass(clamped, 2.20, 0.7071);
            self.ma_len = ((0.18 * clamped).round() as usize).max(4);
            self.stat_len = ((4.0 * clamped).round() as usize).max(32);
            self.ma_buf.clear();
            self.ma_sum = 0.0;
            self.stat_buf.clear();
            self.stat_sum = 0.0;
            self.stat_sq = 0.0;
        }
    }

    pub fn push_batch(&mut self, samples: &[f64], timestamp_ms: Option<u32>) -> HeartMetrics {
        if let (Some(prev), Some(curr)) = (self.last_timestamp_ms, timestamp_ms) {
            let dt = curr.wrapping_sub(prev);
            if dt >= 10 && dt <= 500 && !samples.is_empty() {
                let measured_fs = (samples.len() as f64) * 1000.0 / f64::from(dt);
                self.reconfigure_fs(0.9 * self.fs + 0.1 * measured_fs);
            }
        }
        if timestamp_ms.is_some() {
            self.last_timestamp_ms = timestamp_ms;
        }

        for &raw in samples {
            self.push_sample(raw);
        }
        self.update_valid();
        self.metrics()
    }

    fn push_sample(&mut self, raw: f64) {
        self.sample_idx += 1;

        // Remove huge DC offset (~32740) immediately in f64 before biquad to prevent startup ringing.
        let dc = *self.dc_est.get_or_insert(raw);
        let centered = raw - dc;
        self.dc_est = Some(dc + 0.002 * centered);

        let bp = self.lp.process(self.hp2.process(self.hp1.process(centered)));

        // 180ms moving average smoothing merges BCG I/J/K sub-peaks into a single beat hump.
        self.ma_buf.push_back(bp);
        self.ma_sum += bp;
        if self.ma_buf.len() > self.ma_len {
            if let Some(old) = self.ma_buf.pop_front() {
                self.ma_sum -= old;
            }
        }
        let smoothed = self.ma_sum / (self.ma_buf.len() as f64);

        // Sliding 4s variance window for adaptive threshold.
        self.stat_buf.push_back(smoothed);
        self.stat_sum += smoothed;
        self.stat_sq += smoothed * smoothed;
        if self.stat_buf.len() > self.stat_len {
            if let Some(old) = self.stat_buf.pop_front() {
                self.stat_sum -= old;
                self.stat_sq -= old * old;
            }
        }
        if self.stat_buf.len() < self.stat_len / 2 {
            return;
        }

        let n = self.stat_buf.len() as f64;
        let mean = self.stat_sum / n;
        let var = (self.stat_sq / n - mean * mean).max(0.0);
        let std = var.sqrt();
        // Reject empty-bed ±1 LSB quantization noise floor.
        if std < 0.35 {
            return;
        }

        let sig = smoothed - mean;
        let hi_thresh = 0.65 * std;
        let lo_thresh = 0.25 * std;

        if !self.in_peak {
            if sig > hi_thresh {
                self.in_peak = true;
                self.peak_val = sig;
                self.peak_idx = self.sample_idx;
            }
        } else if sig > self.peak_val {
            self.peak_val = sig;
            self.peak_idx = self.sample_idx;
        } else if sig < lo_thresh {
            self.in_peak = false;
            self.accept_peak(self.peak_idx, self.peak_val);
        }
    }

    fn accept_peak(&mut self, idx: u64, height: f64) {
        let refractory_samples = (0.45 * self.fs) as u64;
        let dicrotic_samples = (0.70 * self.fs) as u64;

        if let Some(prev) = self.last_beat_idx {
            let delta = idx.saturating_sub(prev);
            if delta < refractory_samples {
                return;
            }
            if delta < dicrotic_samples && !self.recent_peaks.is_empty() {
                let avg_h = self.recent_peaks.iter().sum::<f64>() / (self.recent_peaks.len() as f64);
                if height < 0.75 * avg_h {
                    return;
                }
            }
            let ibi_ms = (delta as f64) * 1000.0 / self.fs;
            // Valid resting/sleeping heart rate range (~35–130 bpm).
            if (460.0..=1700.0).contains(&ibi_ms) {
                self.ibis_ms.push_back(ibi_ms);
                if self.ibis_ms.len() > 18 {
                    self.ibis_ms.pop_front();
                }
            } else if ibi_ms > 10_000.0 {
                self.ibis_ms.clear();
            }
        }

        self.last_beat_idx = Some(idx);
        self.recent_peaks.push_back(height);
        if self.recent_peaks.len() > 8 {
            self.recent_peaks.pop_front();
        }
    }

    fn compute_instant_metrics(&self) -> Option<HeartMetrics> {
        if let Some(last) = self.last_beat_idx {
            let age_s = (self.sample_idx.saturating_sub(last) as f64) / self.fs;
            if age_s > 4.0 {
                return None;
            }
        }
        if self.ibis_ms.len() < 4 {
            return None;
        }

        // Metronome artifact guard: reject if ≥8 IBIs have zero spread (periodic frame artifact).
        if self.ibis_ms.len() >= 8 {
            let min = self.ibis_ms.iter().copied().fold(f64::INFINITY, f64::min);
            let max = self.ibis_ms.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            if (max - min) < (1000.0 / self.fs) * 0.5 {
                return None;
            }
        }

        let mut sorted: Vec<f64> = self.ibis_ms.iter().copied().collect();
        sorted.sort_by(|a, b| a.total_cmp(b));
        let median_ibi = sorted[sorted.len() / 2];

        // Coherence guard: reject erratic non-periodic noise (IQR > 30% of median IBI).
        let q1 = sorted[sorted.len() / 4];
        let q3 = sorted[(sorted.len() * 3) / 4];
        if (q3 - q1) > median_ibi * 0.30 {
            return None;
        }
        let raw_bpm = 60_000.0 / median_ibi;

        let mut diff_sq = 0.0;
        let mut diff_n = 0usize;
        for w in self.ibis_ms.iter().collect::<Vec<_>>().windows(2) {
            let d = *w[1] - *w[0];
            if d.abs() < 250.0 {
                diff_sq += d * d;
                diff_n += 1;
            }
        }
        let rmssd_ms = if diff_n >= 3 {
            Some((diff_sq / diff_n as f64).sqrt() as f32)
        } else {
            None
        };

        Some(HeartMetrics {
            bpm: Some(raw_bpm as f32),
            rmssd_ms: rmssd_ms.map(|v| (v * 10.0).round() / 10.0),
        })
    }

    fn update_valid(&mut self) {
        if let Some(mut m) = self.compute_instant_metrics() {
            if let Some(raw_bpm) = m.bpm {
                let raw = f64::from(raw_bpm);
                let ema = if self.last_ema_beat_idx != self.last_beat_idx {
                    self.last_ema_beat_idx = self.last_beat_idx;
                    let next = match self.smoothed_bpm {
                        Some(prev) => 0.25 * raw + 0.75 * prev,
                        None => raw,
                    };
                    self.smoothed_bpm = Some(next);
                    next
                } else {
                    self.smoothed_bpm.unwrap_or(raw)
                };
                m.bpm = Some(((ema * 10.0).round() / 10.0) as f32);
            }
            self.last_valid = Some((m, self.sample_idx));
        }
    }

    pub fn metrics(&self) -> HeartMetrics {
        // Hold the last coherent reading for up to 30s across brief movement/breath pauses
        // so the bedside UI and HA sensor don't pop in and out.
        if let Some((m, valid_idx)) = self.last_valid {
            let age_s = (self.sample_idx.saturating_sub(valid_idx) as f64) / self.fs;
            if age_s <= 30.0 {
                return m;
            }
        }
        HeartMetrics::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_64bpm_bcg_signal_on_32740_dc_offset() {
        let fs = 200.0;
        let mut tracker = BcgTracker::new(fs);
        let mut last = HeartMetrics::default();
        // 15 seconds of synthetic 64 bpm BCG with slight physiological HRV jitter
        let mut t = 0.0;
        let mut phase = 0.0;
        let dt = 1.0 / fs;
        let mut batch = Vec::with_capacity(11);
        for i in 0..(15 * 200) {
            // Subtle respiratory modulation so metronome guard sees real HRV
            let inst_freq = (64.0 / 60.0) + 0.03 * (2.0 * PI * 0.2 * t).sin();
            phase += 2.0 * PI * inst_freq * dt;
            let bcg = 2.0 * phase.sin() + 0.4 * (2.0 * phase).sin();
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
    fn detects_68bpm_pod4_24bit_bcg_under_heavy_breathing() {
        let fs = 200.0;
        let mut tracker = BcgTracker::new(fs);
        let mut last = HeartMetrics::default();
        let mut t = 0.0;
        let mut phase = 0.0;
        let dt = 1.0 / fs;
        let mut batch = Vec::with_capacity(10);
        let mut held = 1_000_000.0;
        for i in 0..(18 * 200) {
            let inst_freq = (68.0 / 60.0) + 0.025 * (2.0 * PI * 0.22 * t).sin();
            phase += 2.0 * PI * inst_freq * dt;
            // Pod 4 c2/c3 updates at ~50 Hz (zero-order hold every 4 samples in 200 Hz stream)
            if i % 4 == 0 {
                let breathing = 500_000.0 * (2.0 * PI * 0.25 * t).sin();
                let bcg = 15_000.0 * phase.sin() + 3_000.0 * (2.0 * phase).sin();
                held = 1_000_000.0 + breathing + bcg;
            }
            batch.push(held);
            if batch.len() == 10 {
                let ts = ((i as f64) * 1000.0 / fs) as u32;
                last = tracker.push_batch(&batch, Some(ts));
                batch.clear();
            }
            t += dt;
        }
        let bpm = last.bpm.expect("expected locked heart rate on 24-bit Pod 4 waveform");
        assert!((bpm - 68.0).abs() < 3.0, "got bpm={bpm}");

        // 8 seconds of flat/motion gap should hold the smoothed reading rather than popping out.
        for j in 0..(8 * 20) {
            let ts = ((18 * 1000) + j * 50) as u32;
            last = tracker.push_batch(&[1_000_000.0; 10], Some(ts));
        }
        assert!(last.bpm.is_some(), "expected HR hold across 8s pause");
    }
}
