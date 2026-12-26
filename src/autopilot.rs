//! Biometric cyclical Adaptive Schedules (Local Autopilot).
//!
//! Automatically detects sleep onset and cycles between `awake`, `light`, `deep` (slow-wave),
//! and `rem` stages throughout the night using live cardiorespiratory + motion telemetry
//! (24-bit piezo motion/restlessness, BCG heart rate, and breathing rate) with anti-thrash
//! dwell hysteresis, bounded ambient room compensation (+/- 2 F), and rate-limited
//! restlessness nudges (+/- 2 F, 0.5 F / 15m).
//!
//! SPDX-License-Identifier: GPL-3.0-only

use std::collections::VecDeque;

use chrono::{DateTime, Duration, Utc};

use crate::config::AdaptiveConfig;

const NEUTRAL_ROOM_F: f32 = 70.0;
const NEUTRAL_BED_F: f32 = 78.0;
const RESTLESS_TRIGGER: f32 = 35.0;
const CALM_THRESHOLD: f32 = 15.0;

const BIO_WINDOW_SECS: i64 = 6 * 60;
const REM_MIN_LATENCY_MINS: i64 = 55;
const STAGE_CONFIRM_MINS: i64 = 3;
const AWAKE_CONFIRM_MINS: i64 = 4;
const ONSET_CONFIRM_MINS: i64 = 5;
const DEEP_REM_MIN_DWELL_MINS: i64 = 15;
const LIGHT_MIN_DWELL_MINS: i64 = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SleepStage {
    #[default]
    Awake,
    Light,
    Deep,
    Rem,
}

impl SleepStage {
    pub fn as_str(self) -> &'static str {
        match self {
            SleepStage::Awake => "awake",
            SleepStage::Light => "light",
            SleepStage::Deep => "deep",
            SleepStage::Rem => "rem",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct AdaptiveSideState {
    pub prep_started_at: Option<DateTime<Utc>>,
    pub bed_entry_at: Option<DateTime<Utc>>,
    pub sleep_onset_at: Option<DateTime<Utc>>,
    pub empty_since: Option<DateTime<Utc>>,
    pub last_session_ended_at: Option<DateTime<Utc>>,
    pub stage: SleepStage,
    pub stage_entered_at: Option<DateTime<Utc>>,
    pub candidate_stage: Option<(SleepStage, DateTime<Utc>)>,
    pub hr_win: VecDeque<(DateTime<Utc>, f32)>,
    pub br_win: VecDeque<(DateTime<Utc>, f32)>,
    pub baseline_hr: Option<f32>,
    pub entry_hr_sum: f64,
    pub entry_hr_count: u32,
    pub restless_offset_f: f32,
    pub last_restless_step_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AdaptiveDecision {
    pub phase: Option<&'static str>,
    pub target_temp_f: Option<f32>,
    pub power_on: bool,
    pub power_off: bool,
    pub reason: Option<String>,
    pub bed_entry_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Copy)]
pub struct AdaptiveInputs<'a> {
    pub cfg: &'a AdaptiveConfig,
    pub now_utc: DateTime<Utc>,
    pub local_hhmm: &'a str,
    pub power_off_hhmm: &'a str,
    pub present: bool,
    pub restlessness_5m: f32,
    pub heart_rate_bpm: Option<f32>,
    pub breathing_rate_rpm: Option<f32>,
    pub ambient_f: Option<f32>,
    pub ambient_humidity_pct: Option<f32>,
    pub thermal_wake_active: bool,
}

impl AdaptiveSideState {
    pub fn reset(&mut self) {
        self.prep_started_at = None;
        self.bed_entry_at = None;
        self.sleep_onset_at = None;
        self.empty_since = None;
        self.stage = SleepStage::Awake;
        self.stage_entered_at = None;
        self.candidate_stage = None;
        self.hr_win.clear();
        self.br_win.clear();
        self.baseline_hr = None;
        self.entry_hr_sum = 0.0;
        self.entry_hr_count = 0;
        self.restless_offset_f = 0.0;
        self.last_restless_step_at = None;
    }

    pub fn step(&mut self, inp: AdaptiveInputs<'_>) -> AdaptiveDecision {
        let cfg = inp.cfg;
        let now = inp.now_utc;

        // Hard morning backstop: if a session is still active at wall-clock power_off, end it.
        if inp.local_hhmm == inp.power_off_hhmm
            && (self.bed_entry_at.is_some() || self.prep_started_at.is_some())
            && !inp.thermal_wake_active
        {
            self.reset();
            self.last_session_ended_at = Some(now);
            return AdaptiveDecision {
                phase: None,
                target_temp_f: None,
                power_on: false,
                power_off: true,
                reason: Some("Morning cutoff · off".into()),
                bed_entry_at: None,
            };
        }

        // Start bedtime prep window at `cfg.prep_time` when idle.
        if self.bed_entry_at.is_none()
            && self.prep_started_at.is_none()
            && inp.local_hhmm == cfg.prep_time
        {
            self.prep_started_at = Some(now);
        }

        // Anchor `bed_entry_at` when sleeper enters bed during prep OR evening/night window
        // (18:00..05:59) as long as a previous session didn't just auto-end within 2 hours.
        if self.bed_entry_at.is_none() && inp.present {
            let recently_ended = self
                .last_session_ended_at
                .map(|t| now - t < Duration::hours(2))
                .unwrap_or(false);
            if self.prep_started_at.is_some()
                || (!recently_ended && in_night_entry_window(inp.local_hhmm))
            {
                self.reset();
                self.bed_entry_at = Some(now);
                self.stage = SleepStage::Awake;
                self.stage_entered_at = Some(now);
            }
        }

        let amb_offset = if cfg.ambient_comp {
            compute_ambient_offset(inp.ambient_f, inp.ambient_humidity_pct)
        } else {
            0.0
        };

        // 1. Pre-bedtime prep phase (waiting for sleeper to get into bed)
        if let Some(prep_at) = self.prep_started_at {
            if self.bed_entry_at.is_none() {
                let waited_min = (now - prep_at).num_minutes().max(0);
                if waited_min >= i64::from(cfg.prep_timeout_minutes) {
                    self.prep_started_at = None;
                    return AdaptiveDecision {
                        phase: None,
                        target_temp_f: None,
                        power_on: false,
                        power_off: true,
                        reason: Some("Prep timed out · bed empty".into()),
                        bed_entry_at: None,
                    };
                }
                let target = (cfg.entry_temp_f + amb_offset).round().clamp(55.0, 110.0);
                let mut reason = format!("Prep {:.0}° · waiting for bed entry", cfg.entry_temp_f);
                append_offset(&mut reason, "room", amb_offset);
                return AdaptiveDecision {
                    phase: Some("prep"),
                    target_temp_f: Some(target),
                    power_on: true,
                    power_off: false,
                    reason: Some(reason),
                    bed_entry_at: None,
                };
            }
        }

        // 2. Active sleep session anchored to `bed_entry_at`
        let Some(entry_at) = self.bed_entry_at else {
            return AdaptiveDecision {
                phase: None,
                target_temp_f: None,
                power_on: false,
                power_off: false,
                reason: None,
                bed_entry_at: None,
            };
        };

        let elapsed_min = (now - entry_at).num_minutes().max(0);
        if inp.present {
            self.empty_since = None;
            self.push_biometrics(now, elapsed_min, inp.heart_rate_bpm, inp.breathing_rate_rpm);
        } else {
            self.empty_since.get_or_insert(now);
        }

        // Morning auto-off: after minimum sleep duration + sustained empty bed, shut off cleanly.
        if !inp.present && elapsed_min >= i64::from(cfg.min_sleep_minutes) {
            if let Some(es) = self.empty_since {
                if (now - es).num_minutes() >= i64::from(cfg.empty_off_minutes) {
                    self.reset();
                    self.last_session_ended_at = Some(now);
                    return AdaptiveDecision {
                        phase: None,
                        target_temp_f: None,
                        power_on: false,
                        power_off: true,
                        reason: Some("Morning exit · auto-off".into()),
                        bed_entry_at: None,
                    };
                }
            }
        }

        // Yield to Phase 1 Native Thermal Wake Alarm once wake ramp/hold starts.
        if inp.thermal_wake_active {
            return AdaptiveDecision {
                phase: Some("wake"),
                target_temp_f: None,
                power_on: false,
                power_off: false,
                reason: Some("Wake ramp active".into()),
                bed_entry_at: Some(entry_at),
            };
        }

        // Automatic biometric sleep-stage classification & cyclical transitions.
        if inp.present {
            self.update_stage(now, elapsed_min, inp.restlessness_5m);
        }

        let (base_temp, stage_label, detail_hint) = match self.stage {
            SleepStage::Awake => (
                cfg.entry_temp_f,
                "Bedtime",
                if self.sleep_onset_at.is_none() {
                    Some("waiting for sleep")
                } else {
                    Some("awake")
                },
            ),
            SleepStage::Light => (cfg.entry_temp_f, "Light sleep", None),
            SleepStage::Deep => (cfg.deep_temp_f, "Deep sleep", Some("auto")),
            SleepStage::Rem => (cfg.late_temp_f, "REM sleep", Some("auto")),
        };

        // Restlessness guard: bounded +/- 2 F toward neutral, rate-limited to 0.5 F / 15 min.
        if cfg.restlessness_guard && inp.present {
            let due = self
                .last_restless_step_at
                .map(|t| now - t >= Duration::minutes(15))
                .unwrap_or(true);
            if due {
                if inp.restlessness_5m >= RESTLESS_TRIGGER {
                    let dir = if base_temp < NEUTRAL_BED_F { 0.5 } else { -0.5 };
                    let next = (self.restless_offset_f + dir).clamp(-2.0, 2.0);
                    if (next - self.restless_offset_f).abs() > 0.01 {
                        self.restless_offset_f = next;
                        self.last_restless_step_at = Some(now);
                    }
                } else if inp.restlessness_5m < CALM_THRESHOLD && self.restless_offset_f.abs() >= 0.5
                {
                    let decay = if self.restless_offset_f > 0.0 { -0.5 } else { 0.5 };
                    self.restless_offset_f =
                        ((self.restless_offset_f + decay) * 2.0).round() / 2.0;
                    self.last_restless_step_at = Some(now);
                }
            }
        } else if !cfg.restlessness_guard {
            self.restless_offset_f = 0.0;
        }

        let target = (base_temp + amb_offset + self.restless_offset_f)
            .round()
            .clamp(55.0, 110.0);

        let mut reason = format!("{stage_label} {base_temp:.0}°");
        if let Some(h) = detail_hint {
            reason.push_str(&format!(" · {h}"));
        }
        append_offset(
            &mut reason,
            if amb_offset < 0.0 { "room warm" } else { "room cool" },
            amb_offset,
        );
        append_offset(&mut reason, "restless", self.restless_offset_f);

        AdaptiveDecision {
            phase: Some(self.stage.as_str()),
            target_temp_f: Some(target),
            power_on: true,
            power_off: false,
            reason: Some(reason),
            bed_entry_at: Some(entry_at),
        }
    }

    fn push_biometrics(
        &mut self,
        now: DateTime<Utc>,
        elapsed_min: i64,
        hr: Option<f32>,
        br: Option<f32>,
    ) {
        let cutoff = now - Duration::seconds(BIO_WINDOW_SECS);
        while self.hr_win.front().map(|(t, _)| *t < cutoff).unwrap_or(false) {
            self.hr_win.pop_front();
        }
        while self.br_win.front().map(|(t, _)| *t < cutoff).unwrap_or(false) {
            self.br_win.pop_front();
        }
        if let Some(h) = hr {
            if (38.0..=140.0).contains(&h) {
                self.hr_win.push_back((now, h));
                if self.sleep_onset_at.is_none() && elapsed_min <= 12 {
                    self.entry_hr_sum += f64::from(h);
                    self.entry_hr_count += 1;
                    self.baseline_hr = Some((self.entry_hr_sum / f64::from(self.entry_hr_count)) as f32);
                } else if self.baseline_hr.is_none() {
                    self.baseline_hr = Some(h);
                } else if self.stage == SleepStage::Light {
                    // Gently track light-sleep reference without letting Deep or REM drag it away.
                    if let Some(b) = self.baseline_hr {
                        self.baseline_hr = Some(0.992 * b + 0.008 * h);
                    }
                }
            }
        }
        if let Some(b) = br {
            if (6.0..=32.0).contains(&b) {
                self.br_win.push_back((now, b));
            }
        }
    }

    fn update_stage(&mut self, now: DateTime<Utc>, elapsed_min: i64, mot5: f32) {
        let hr_stats = window_stats(&self.hr_win);
        let br_stats = window_stats(&self.br_win);

        // 1. Pre-sleep onset detection: hold Bedtime/Awake while user is still reading/scrolling/moving.
        if self.sleep_onset_at.is_none() {
            let hr_settled = match (hr_stats, self.baseline_hr) {
                (Some((mean, std)), Some(base)) => mean <= base - 1.5 || (std < 2.2 && mot5 < 6.0),
                _ => mot5 < 5.5 && elapsed_min >= 12,
            };
            let asleep_signal = elapsed_min >= 8 && mot5 < 10.0 && hr_settled;
            if asleep_signal {
                let since = match self.candidate_stage {
                    Some((SleepStage::Light, t)) => t,
                    _ => {
                        self.candidate_stage = Some((SleepStage::Light, now));
                        now
                    }
                };
                if now - since >= Duration::minutes(ONSET_CONFIRM_MINS) {
                    self.sleep_onset_at = Some(now);
                    self.stage = SleepStage::Light;
                    self.stage_entered_at = Some(now);
                    self.candidate_stage = None;
                }
            } else {
                self.candidate_stage = None;
            }
            return;
        }

        let asleep_min = self
            .sleep_onset_at
            .map(|t| (now - t).num_minutes().max(0))
            .unwrap_or(elapsed_min);
        let dwell_min = self
            .stage_entered_at
            .map(|t| (now - t).num_minutes().max(0))
            .unwrap_or(0);

        // 2. Classify instantaneous candidate stage from live cardiorespiratory + motion signature.
        let raw = classify_biometric_stage(asleep_min, mot5, hr_stats, br_stats, self.baseline_hr);

        if raw == self.stage {
            self.candidate_stage = None;
            return;
        }

        // Enforce minimum dwell so water thermal inertia never chases brief noise.
        let min_dwell = match (self.stage, raw) {
            (_, SleepStage::Awake) => 0, // Sustained arousal can always exit a sleep stage
            (SleepStage::Deep | SleepStage::Rem, _) => DEEP_REM_MIN_DWELL_MINS,
            (SleepStage::Light, SleepStage::Deep | SleepStage::Rem) => LIGHT_MIN_DWELL_MINS,
            (SleepStage::Awake, _) => 3,
            _ => 5,
        };
        if dwell_min < min_dwell {
            self.candidate_stage = None;
            return;
        }

        let confirm_mins = if raw == SleepStage::Awake {
            AWAKE_CONFIRM_MINS
        } else if self.stage == SleepStage::Awake {
            ONSET_CONFIRM_MINS
        } else {
            STAGE_CONFIRM_MINS
        };

        let since = match self.candidate_stage {
            Some((cand, t)) if cand == raw => t,
            _ => {
                self.candidate_stage = Some((raw, now));
                now
            }
        };

        if now - since >= Duration::minutes(confirm_mins) {
            self.stage = raw;
            self.stage_entered_at = Some(now);
            self.candidate_stage = None;
        }
    }
}

fn window_stats(win: &VecDeque<(DateTime<Utc>, f32)>) -> Option<(f32, f32)> {
    let n = win.len();
    if n < 6 {
        return None;
    }
    let mean = win.iter().map(|(_, v)| f64::from(*v)).sum::<f64>() / (n as f64);
    let var = win
        .iter()
        .map(|(_, v)| {
            let d = f64::from(*v) - mean;
            d * d
        })
        .sum::<f64>()
        / (n as f64);
    Some((mean as f32, var.sqrt() as f32))
}

fn classify_biometric_stage(
    asleep_min: i64,
    mot5: f32,
    hr_stats: Option<(f32, f32)>,
    br_stats: Option<(f32, f32)>,
    baseline_hr: Option<f32>,
) -> SleepStage {
    // Sustained motion / tossing -> awake arousal
    if mot5 >= 28.0 {
        return SleepStage::Awake;
    }

    // REM sleep: after physiological latency (~55m), body is still (atonia) while cardiorespiratory
    // variability and/or heart rate surge relative to resting baseline.
    if asleep_min >= REM_MIN_LATENCY_MINS && mot5 < 14.0 {
        let hr_rem = match (hr_stats, baseline_hr) {
            (Some((mean, std)), Some(base)) => std >= 2.8 || (mean >= base + 1.5 && std >= 1.6),
            (Some((_, std)), None) => std >= 3.0,
            _ => false,
        };
        let br_rem = br_stats.map(|(_, std)| std >= 1.35).unwrap_or(false);
        if hr_rem || br_rem {
            return SleepStage::Rem;
        }
    }

    // Deep (slow-wave) sleep: rock-still body + depressed, regular HR + steady breathing.
    if mot5 < 8.0 {
        let hr_deep = match (hr_stats, baseline_hr) {
            (Some((mean, std)), Some(base)) => mean <= base - 1.5 && std < 2.2,
            (Some((_, std)), None) => std < 1.5,
            _ => false,
        };
        let br_steady = br_stats
            .map(|(mean, std)| std < 1.1 && mean <= 18.5)
            .unwrap_or(true);
        if hr_deep && br_steady {
            return SleepStage::Deep;
        }
        // Graceful circadian fallback if HR/BR sensor temporarily loses lock in a quiet posture.
        if hr_stats.is_none() && br_stats.is_none() && mot5 < 5.0 {
            if asleep_min >= 20 && asleep_min < 180 {
                return SleepStage::Deep;
            }
            if asleep_min >= 300 {
                return SleepStage::Rem;
            }
        }
    }

    // Late-morning REM-heavy fallback when biometrics are unavailable after 5.5h asleep.
    if hr_stats.is_none() && br_stats.is_none() && asleep_min >= 330 && mot5 < 12.0 {
        return SleepStage::Rem;
    }

    SleepStage::Light
}

pub fn compute_ambient_offset(ambient_f: Option<f32>, humidity_pct: Option<f32>) -> f32 {
    let Some(room_f) = ambient_f else {
        return 0.0;
    };
    let humid_bump = if humidity_pct.unwrap_or(45.0) > 60.0 {
        0.5
    } else {
        0.0
    };
    let raw = -(((room_f + humid_bump) - NEUTRAL_ROOM_F) * 0.25);
    let stepped = (raw * 2.0).round() / 2.0;
    stepped.clamp(-2.0, 2.0)
}

fn append_offset(buf: &mut String, label: &str, offset: f32) {
    if offset.abs() < 0.25 {
        return;
    }
    let sign = if offset > 0.0 { "+" } else { "−" };
    let mag = offset.abs();
    if (mag - mag.round()).abs() < 0.05 {
        buf.push_str(&format!(" · {label} {sign}{:.0}°", mag));
    } else {
        buf.push_str(&format!(" · {label} {sign}{:.1}°", mag));
    }
}

fn in_night_entry_window(hhmm: &str) -> bool {
    let Some((h, _)) = hhmm.split_once(':') else {
        return false;
    };
    let Ok(hour) = h.parse::<u32>() else {
        return false;
    };
    hour >= 18 || hour < 6
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_cfg() -> AdaptiveConfig {
        AdaptiveConfig {
            prep_time: "22:00".into(),
            prep_timeout_minutes: 120,
            entry_temp_f: 70.0,
            deep_temp_f: 67.0,
            late_temp_f: 73.0,
            empty_off_minutes: 20,
            min_sleep_minutes: 180,
            ambient_comp: true,
            restlessness_guard: true,
        }
    }

    #[test]
    fn cycles_automatically_across_awake_light_deep_rem_deep_and_morning_auto_off() {
        let cfg = test_cfg();
        let mut st = AdaptiveSideState::default();
        let t0 = Utc::now();

        // 1. 22:00 prep starts in warm 78F room (-2F ambient offset -> 68F)
        let d = st.step(AdaptiveInputs {
            cfg: &cfg,
            now_utc: t0,
            local_hhmm: "22:00",
            power_off_hhmm: "10:00",
            present: false,
            restlessness_5m: 0.0,
            heart_rate_bpm: None,
            breathing_rate_rpm: None,
            ambient_f: Some(78.0),
            ambient_humidity_pct: Some(40.0),
            thermal_wake_active: false,
        });
        assert_eq!(d.phase, Some("prep"));
        assert_eq!(d.target_temp_f, Some(68.0));
        assert!(d.power_on);

        // 2. User gets into bed at 23:00 and scrolls on phone for 45 min (mot=18, HR=74) -> stays Bedtime/Awake!
        let mut t = t0 + Duration::minutes(60);
        let mut last = d;
        for m in 0..45 {
            t = t0 + Duration::minutes(60 + m);
            last = st.step(AdaptiveInputs {
                cfg: &cfg,
                now_utc: t,
                local_hhmm: "23:15",
                power_off_hhmm: "10:00",
                present: true,
                restlessness_5m: 18.0,
                heart_rate_bpm: Some(74.0 + ((m % 3) as f32 - 1.0)),
                breathing_rate_rpm: Some(16.0),
                ambient_f: Some(70.0),
                ambient_humidity_pct: Some(45.0),
                thermal_wake_active: false,
            });
        }
        assert_eq!(last.phase, Some("awake"));
        assert_eq!(last.target_temp_f, Some(70.0));

        // 3. Falls asleep: goes still (mot=3) and HR drops to 65 bpm, steady breathing 13.5 -> auto-enters Light then Deep!
        for step in 1..=30 {
            t += Duration::minutes(1);
            last = st.step(AdaptiveInputs {
                cfg: &cfg,
                now_utc: t,
                local_hhmm: "00:10",
                power_off_hhmm: "10:00",
                present: true,
                restlessness_5m: 3.0,
                heart_rate_bpm: Some(65.0 + (step % 2) as f32 * 0.4),
                breathing_rate_rpm: Some(13.5 + (step % 2) as f32 * 0.2),
                ambient_f: Some(70.0),
                ambient_humidity_pct: Some(45.0),
                thermal_wake_active: false,
            });
        }
        assert_eq!(last.phase, Some("deep"));
        assert_eq!(last.target_temp_f, Some(67.0));

        // 4. Advance past 60m sleep latency into REM bout (still body mot=6, variable HR 70..81 & irregular BR 14..19) -> auto-enters REM!
        for step in 1..=55 {
            t += Duration::minutes(1);
            let var_hr = if step % 2 == 0 { 79.0 } else { 70.0 };
            let var_br = if step % 2 == 0 { 18.5 } else { 14.0 };
            last = st.step(AdaptiveInputs {
                cfg: &cfg,
                now_utc: t,
                local_hhmm: "01:30",
                power_off_hhmm: "10:00",
                present: true,
                restlessness_5m: 6.0,
                heart_rate_bpm: Some(var_hr),
                breathing_rate_rpm: Some(var_br),
                ambient_f: Some(70.0),
                ambient_humidity_pct: Some(45.0),
                thermal_wake_active: false,
            });
        }
        assert_eq!(last.phase, Some("rem"));
        assert_eq!(last.target_temp_f, Some(73.0));

        // 5. Cycle 2: drops BACK into calm slow-wave Deep sleep (mot=2, HR steady 64, BR steady 13.0) -> cycles back to Deep!
        for step in 1..=25 {
            t += Duration::minutes(1);
            last = st.step(AdaptiveInputs {
                cfg: &cfg,
                now_utc: t,
                local_hhmm: "02:15",
                power_off_hhmm: "10:00",
                present: true,
                restlessness_5m: 2.0,
                heart_rate_bpm: Some(64.0 + (step % 2) as f32 * 0.3),
                breathing_rate_rpm: Some(13.0 + (step % 2) as f32 * 0.2),
                ambient_f: Some(70.0),
                ambient_humidity_pct: Some(45.0),
                thermal_wake_active: false,
            });
        }
        assert_eq!(last.phase, Some("deep"));
        assert_eq!(last.target_temp_f, Some(67.0));

        // 6. Past min_sleep_minutes (180m) + 21m empty bed -> morning auto-off!
        t += Duration::minutes(60);
        let d_out1 = st.step(AdaptiveInputs {
            cfg: &cfg,
            now_utc: t,
            local_hhmm: "07:00",
            power_off_hhmm: "10:00",
            present: false,
            restlessness_5m: 0.0,
            heart_rate_bpm: None,
            breathing_rate_rpm: None,
            ambient_f: Some(70.0),
            ambient_humidity_pct: Some(45.0),
            thermal_wake_active: false,
        });
        assert!(!d_out1.power_off);

        t += Duration::minutes(21);
        let d_out2 = st.step(AdaptiveInputs {
            cfg: &cfg,
            now_utc: t,
            local_hhmm: "07:21",
            power_off_hhmm: "10:00",
            present: false,
            restlessness_5m: 0.0,
            heart_rate_bpm: None,
            breathing_rate_rpm: None,
            ambient_f: Some(70.0),
            ambient_humidity_pct: Some(45.0),
            thermal_wake_active: false,
        });
        assert!(d_out2.power_off);
    }

    #[test]
    fn prep_times_out_if_nobody_gets_into_bed() {
        let cfg = test_cfg();
        let mut st = AdaptiveSideState::default();
        let t0 = Utc::now();

        let d1 = st.step(AdaptiveInputs {
            cfg: &cfg,
            now_utc: t0,
            local_hhmm: "22:00",
            power_off_hhmm: "10:00",
            present: false,
            restlessness_5m: 0.0,
            heart_rate_bpm: None,
            breathing_rate_rpm: None,
            ambient_f: Some(70.0),
            ambient_humidity_pct: Some(45.0),
            thermal_wake_active: false,
        });
        assert!(d1.power_on);

        let d2 = st.step(AdaptiveInputs {
            cfg: &cfg,
            now_utc: t0 + Duration::minutes(121),
            local_hhmm: "00:01",
            power_off_hhmm: "10:00",
            present: false,
            restlessness_5m: 0.0,
            heart_rate_bpm: None,
            breathing_rate_rpm: None,
            ambient_f: Some(70.0),
            ambient_humidity_pct: Some(45.0),
            thermal_wake_active: false,
        });
        assert!(d2.power_off);
        assert_eq!(d2.phase, None);
    }
}
