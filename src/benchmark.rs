//! Automated Pod 4 thermal diagnostic benchmark (dual-heat soak -> dual-cool pull-down).
//!
//! Heats both sides to 110°F for `heat_secs` (default 6 min) to load the mattress water loop,
//! then switches both sides directly to 55°F for `cool_secs` (default 12 min) — bypassing the
//! outer PI trim — so the shared hub heatsink and dual TECs are tested under peak dissipation
//! load. Measures heating rate, cooling pull-down rate, minimum water temperature vs room
//! ambient, peak heatsink temperature, fan RPM, and L/R symmetry to catch dusty vents,
//! airlocks, weak pumps, or failing Peltiers.
//!
//! SPDX-License-Identifier: GPL-3.0-only

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

pub const DEFAULT_HEAT_SECS: u64 = 360; // 6 min dual heat @ 110°F
pub const DEFAULT_COOL_SECS: u64 = 720; // 12 min dual cool @ 55°F
pub const MAX_SAFE_HEATSINK_C: f32 = 48.0;
pub const HEAT_TARGET_F: f32 = 110.0;
pub const COOL_TARGET_F: f32 = 55.0;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchmarkSample {
    pub t_s: u64,
    pub phase: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub l_f: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub r_f: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hs_c: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fan_rpm: Option<u16>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchmarkResult {
    pub started_at: DateTime<Utc>,
    pub finished_at: DateTime<Utc>,
    pub status: String,
    pub heat_secs: u64,
    pub cool_secs: u64,
    pub ambient_f: Option<f32>,
    pub start_left_f: Option<f32>,
    pub start_right_f: Option<f32>,
    pub peak_left_f: Option<f32>,
    pub peak_right_f: Option<f32>,
    pub heat_rate_left_f_per_min: Option<f32>,
    pub heat_rate_right_f_per_min: Option<f32>,
    pub min_left_f: Option<f32>,
    pub min_right_f: Option<f32>,
    pub cool_rate_left_f_per_min: Option<f32>,
    pub cool_rate_right_f_per_min: Option<f32>,
    pub delta_below_ambient_left_f: Option<f32>,
    pub delta_below_ambient_right_f: Option<f32>,
    pub min_heatsink_heat_c: Option<f32>,
    pub peak_heatsink_c: Option<f32>,
    pub end_heatsink_c: Option<f32>,
    pub peak_top_fan_rpm: Option<u16>,
    pub asymmetry_f: Option<f32>,
    pub grade: String,
    pub notes: Vec<String>,
    pub samples: Vec<BenchmarkSample>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BenchmarkStatus {
    pub active: bool,
    pub phase: Option<String>,
    pub elapsed_secs: u64,
    pub total_secs: u64,
    pub phase_elapsed_secs: u64,
    pub phase_total_secs: u64,
    pub live_samples: Vec<BenchmarkSample>,
    pub history: Vec<BenchmarkResult>,
}

#[derive(Debug, Clone)]
pub struct BenchmarkAccumulator {
    pub started_at: DateTime<Utc>,
    pub heat_secs: u64,
    pub cool_secs: u64,
    pub phase: &'static str,
    pub elapsed_secs: u64,
    pub phase_elapsed_secs: u64,
    pub samples: Vec<BenchmarkSample>,
    pub ambient_sum: f64,
    pub ambient_n: usize,
    pub start_left_f: Option<f32>,
    pub start_right_f: Option<f32>,
    pub cool_start_left_f: Option<f32>,
    pub cool_start_right_f: Option<f32>,
    pub cool_start_t_s: Option<u64>,
    pub peak_left_f: Option<f32>,
    pub peak_right_f: Option<f32>,
    pub min_left_f: Option<f32>,
    pub min_right_f: Option<f32>,
    pub min_heatsink_heat_c: Option<f32>,
    pub peak_heatsink_c: Option<f32>,
    pub last_heatsink_c: Option<f32>,
    pub peak_top_fan_rpm: Option<u16>,
}

fn round1(v: f32) -> f32 {
    (v * 10.0).round() / 10.0
}

fn round2(v: f32) -> f32 {
    (v * 100.0).round() / 100.0
}

impl BenchmarkAccumulator {
    pub fn new(started_at: DateTime<Utc>, heat_secs: u64, cool_secs: u64) -> Self {
        Self {
            started_at,
            heat_secs: heat_secs.clamp(60, 1200),
            cool_secs: cool_secs.clamp(120, 1800),
            phase: "heating",
            elapsed_secs: 0,
            phase_elapsed_secs: 0,
            samples: Vec::with_capacity(96),
            ambient_sum: 0.0,
            ambient_n: 0,
            start_left_f: None,
            start_right_f: None,
            cool_start_left_f: None,
            cool_start_right_f: None,
            cool_start_t_s: None,
            peak_left_f: None,
            peak_right_f: None,
            min_left_f: None,
            min_right_f: None,
            min_heatsink_heat_c: None,
            peak_heatsink_c: None,
            last_heatsink_c: None,
            peak_top_fan_rpm: None,
        }
    }

    pub fn record_sample(
        &mut self,
        t_s: u64,
        phase: &'static str,
        l_f: Option<f32>,
        r_f: Option<f32>,
        hs_c: Option<f32>,
        fan_rpm: Option<u16>,
        ambient_f: Option<f32>,
    ) {
        self.phase = phase;
        self.elapsed_secs = t_s;
        self.phase_elapsed_secs = if phase == "cooling" {
            t_s.saturating_sub(self.heat_secs)
        } else {
            t_s
        };

        if let Some(a) = ambient_f {
            self.ambient_sum += f64::from(a);
            self.ambient_n += 1;
        }
        if self.start_left_f.is_none() {
            self.start_left_f = l_f;
        }
        if self.start_right_f.is_none() {
            self.start_right_f = r_f;
        }
        if phase == "heating" {
            if let Some(v) = l_f {
                self.peak_left_f = Some(self.peak_left_f.map_or(v, |p| p.max(v)));
            }
            if let Some(v) = r_f {
                self.peak_right_f = Some(self.peak_right_f.map_or(v, |p| p.max(v)));
            }
            if let Some(h) = hs_c {
                self.min_heatsink_heat_c =
                    Some(self.min_heatsink_heat_c.map_or(h, |m| m.min(h)));
            }
        } else if phase == "cooling" {
            if self.cool_start_t_s.is_none() {
                self.cool_start_t_s = Some(t_s);
                self.cool_start_left_f = l_f.or(self.peak_left_f);
                self.cool_start_right_f = r_f.or(self.peak_right_f);
            }
            if let Some(v) = l_f {
                self.min_left_f = Some(self.min_left_f.map_or(v, |m| m.min(v)));
            }
            if let Some(v) = r_f {
                self.min_right_f = Some(self.min_right_f.map_or(v, |m| m.min(v)));
            }
        }

        if let Some(h) = hs_c {
            self.peak_heatsink_c = Some(self.peak_heatsink_c.map_or(h, |p| p.max(h)));
            self.last_heatsink_c = Some(h);
        }
        if let Some(rpm) = fan_rpm {
            self.peak_top_fan_rpm = Some(self.peak_top_fan_rpm.map_or(rpm, |p| p.max(rpm)));
        }

        self.samples.push(BenchmarkSample {
            t_s,
            phase: phase.to_string(),
            l_f: l_f.map(round1),
            r_f: r_f.map(round1),
            hs_c: hs_c.map(round1),
            fan_rpm,
        });
    }

    pub fn finalize(self, finished_at: DateTime<Utc>, status: &str) -> BenchmarkResult {
        let ambient_f = (self.ambient_n > 0)
            .then(|| round1((self.ambient_sum / (self.ambient_n as f64)) as f32));

        let heat_mins = (self.heat_secs as f32) / 60.0;
        let heat_rate_l = match (self.start_left_f, self.peak_left_f) {
            (Some(s), Some(p)) if heat_mins > 0.25 => Some(round2((p - s) / heat_mins)),
            _ => None,
        };
        let heat_rate_r = match (self.start_right_f, self.peak_right_f) {
            (Some(s), Some(p)) if heat_mins > 0.25 => Some(round2((p - s) / heat_mins)),
            _ => None,
        };

        // Measure cooling pull-down rate over the first ~5 minutes of cooling (linear ramp region)
        // or the entire cooling span if shorter.
        let (cool_rate_l, cool_rate_r) = if let Some(cs_t) = self.cool_start_t_s {
            let target_t = cs_t + 300;
            let end_sample = self
                .samples
                .iter()
                .filter(|s| s.phase == "cooling" && s.t_s > cs_t)
                .min_by_key(|s| s.t_s.abs_diff(target_t));
            if let Some(es) = end_sample {
                let dt_min = (es.t_s.saturating_sub(cs_t) as f32) / 60.0;
                if dt_min >= 0.5 {
                    let rl = self
                        .cool_start_left_f
                        .zip(es.l_f)
                        .map(|(a, b)| round2((a - b) / dt_min));
                    let rr = self
                        .cool_start_right_f
                        .zip(es.r_f)
                        .map(|(a, b)| round2((a - b) / dt_min));
                    (rl, rr)
                } else {
                    (None, None)
                }
            } else {
                (None, None)
            }
        } else {
            (None, None)
        };

        let delta_l = ambient_f.zip(self.min_left_f).map(|(a, m)| round1(a - m));
        let delta_r = ambient_f.zip(self.min_right_f).map(|(a, m)| round1(a - m));
        let asymmetry_f = self
            .min_left_f
            .zip(self.min_right_f)
            .map(|(l, r)| round1((l - r).abs()));

        let (grade, notes) = evaluate_health(
            status,
            delta_l,
            delta_r,
            self.peak_heatsink_c,
            asymmetry_f,
            cool_rate_l,
            cool_rate_r,
            self.peak_top_fan_rpm,
        );

        BenchmarkResult {
            started_at: self.started_at,
            finished_at,
            status: status.to_string(),
            heat_secs: self.heat_secs,
            cool_secs: self.cool_secs,
            ambient_f,
            start_left_f: self.start_left_f.map(round1),
            start_right_f: self.start_right_f.map(round1),
            peak_left_f: self.peak_left_f.map(round1),
            peak_right_f: self.peak_right_f.map(round1),
            heat_rate_left_f_per_min: heat_rate_l,
            heat_rate_right_f_per_min: heat_rate_r,
            min_left_f: self.min_left_f.map(round1),
            min_right_f: self.min_right_f.map(round1),
            cool_rate_left_f_per_min: cool_rate_l,
            cool_rate_right_f_per_min: cool_rate_r,
            delta_below_ambient_left_f: delta_l,
            delta_below_ambient_right_f: delta_r,
            min_heatsink_heat_c: self.min_heatsink_heat_c.map(round1),
            peak_heatsink_c: self.peak_heatsink_c.map(round1),
            end_heatsink_c: self.last_heatsink_c.map(round1),
            peak_top_fan_rpm: self.peak_top_fan_rpm,
            asymmetry_f,
            grade,
            notes,
            samples: self.samples,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn evaluate_health(
    status: &str,
    delta_l: Option<f32>,
    delta_r: Option<f32>,
    peak_hs_c: Option<f32>,
    asym_f: Option<f32>,
    cool_rate_l: Option<f32>,
    cool_rate_r: Option<f32>,
    peak_fan_rpm: Option<u16>,
) -> (String, Vec<String>) {
    let mut notes = Vec::new();
    if status != "completed" {
        if status == "aborted_heatsink" {
            notes.push("Aborted: heatsink exceeded 48°C safety cap — check vents & fans".into());
            return ("degraded".into(), notes);
        }
        notes.push(format!("Test ended early ({status})"));
        return ("incomplete".into(), notes);
    }

    let mut degraded = false;
    let mut fair = false;

    if let Some(hs) = peak_hs_c {
        if hs >= 43.0 {
            degraded = true;
            notes.push(format!(
                "Peak heatsink {hs:.1}°C is very hot — clean intake vents or improve clearance"
            ));
        } else if hs >= 38.5 {
            fair = true;
            notes.push(format!(
                "Peak heatsink {hs:.1}°C ran warm under full dual load"
            ));
        }
    }

    if let (Some(dl), Some(dr)) = (delta_l, delta_r) {
        let worst = dl.min(dr);
        if worst < 6.0 {
            degraded = true;
            notes.push(format!(
                "Weak cooling headroom ({worst:.1}°F below room) — check airflow, prime, or TECs"
            ));
        } else if worst < 10.0 {
            fair = true;
            notes.push(format!(
                "Moderate cooling headroom ({worst:.1}°F below room)"
            ));
        }
    }

    if let Some(a) = asym_f {
        if a > 4.5 {
            degraded = true;
            notes.push(format!(
                "Large L/R cooling gap ({a:.1}°F) — run a prime cycle or inspect hoses"
            ));
        } else if a > 2.5 {
            fair = true;
            notes.push(format!("Slight L/R cooling asymmetry ({a:.1}°F)"));
        }
    }

    if let (Some(cl), Some(cr)) = (cool_rate_l, cool_rate_r) {
        let slowest = cl.min(cr);
        if slowest < 2.0 {
            fair = true;
            notes.push(format!("Slow pull-down rate ({slowest:.1}°F/min)"));
        }
    }

    if let Some(rpm) = peak_fan_rpm {
        if rpm < 800 {
            degraded = true;
            notes.push(format!("Top fan peak only {rpm} RPM under full load"));
        }
    }

    let grade = if degraded {
        "degraded"
    } else if fair {
        "fair"
    } else {
        if notes.is_empty() {
            notes.push("Strong dual-side cooling, clean heatsink dissipation, balanced L/R loops".into());
        }
        "healthy"
    };
    (grade.into(), notes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    #[test]
    fn scores_healthy_and_degraded_thermal_benchmarks() {
        let t0 = Utc::now();
        let mut acc = BenchmarkAccumulator::new(t0, 360, 720);
        // Heating phase: 72 -> 105°F over 6 min, heatsink drops 25 -> 19°C
        for step in (0..=360).step_by(30) {
            let frac = (step as f32) / 360.0;
            let tf = 72.0 + 33.0 * frac;
            acc.record_sample(
                step,
                "heating",
                Some(tf),
                Some(tf - 0.5),
                Some(25.0 - 6.0 * frac),
                Some(900),
                Some(73.0),
            );
        }
        // Cooling phase: 105 -> 59°F over 12 min, heatsink rises to 34.5°C, fan 2400 RPM
        for step in (375..=1080).step_by(30) {
            let frac = ((step - 360) as f32) / 720.0;
            let tf = 105.0 - 46.0 * frac.powf(0.75);
            acc.record_sample(
                step,
                "cooling",
                Some(tf),
                Some(tf + 0.8),
                Some(22.0 + 12.5 * frac),
                Some(2400),
                Some(73.0),
            );
        }
        let res = acc.finalize(t0 + Duration::seconds(1080), "completed");
        assert_eq!(res.grade, "healthy", "notes: {:?}", res.notes);
        assert!(res.heat_rate_left_f_per_min.unwrap() > 5.0);
        assert!(res.cool_rate_left_f_per_min.unwrap() > 4.0);
        assert!(res.delta_below_ambient_left_f.unwrap() > 13.0);
        assert!(res.asymmetry_f.unwrap() < 1.5);

        // Clogged vents + airlock: hot 45°C heatsink, 5.5°F L/R gap, weak cooling -> degraded
        let mut bad = BenchmarkAccumulator::new(t0, 360, 720);
        bad.record_sample(0, "heating", Some(75.0), Some(75.0), Some(26.0), Some(1200), Some(75.0));
        bad.record_sample(360, "heating", Some(102.0), Some(102.0), Some(24.0), Some(1400), Some(75.0));
        bad.record_sample(660, "cooling", Some(82.0), Some(76.0), Some(45.2), Some(2800), Some(75.0));
        bad.record_sample(1080, "cooling", Some(73.0), Some(67.0), Some(45.2), Some(2800), Some(75.0));
        let bad_res = bad.finalize(t0 + Duration::seconds(1080), "completed");
        assert_eq!(bad_res.grade, "degraded");
        assert!(bad_res.notes.len() >= 3);
    }
}
