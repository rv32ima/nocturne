//! Deterministic bedtime-relative Adaptive Schedules (Local Autopilot).
//!
//! Anchors sleep phases (`prep` -> `onset` -> `deep` -> `late` -> `wake` -> morning auto-off)
//! to actual capacitance+piezo bed entry, layers bounded ambient room compensation (+/- 2 F) and
//! rate-limited restlessness nudges (+/- 2 F, 0.5 F / 15m), and emits a human-readable explanation
//! for every automatic target temperature so there is zero mystery state.
//!
//! SPDX-License-Identifier: GPL-3.0-only

use chrono::{DateTime, Duration, Utc};

use crate::config::AdaptiveConfig;

const NEUTRAL_ROOM_F: f32 = 70.0;
const NEUTRAL_BED_F: f32 = 78.0;
const RESTLESS_TRIGGER: f32 = 35.0;
const CALM_THRESHOLD: f32 = 15.0;
const EARLY_DEEP_CALM: f32 = 12.0;

#[derive(Debug, Clone, Default)]
pub struct AdaptiveSideState {
    pub prep_started_at: Option<DateTime<Utc>>,
    pub bed_entry_at: Option<DateTime<Utc>>,
    pub empty_since: Option<DateTime<Utc>>,
    pub last_session_ended_at: Option<DateTime<Utc>>,
    pub restless_offset_f: f32,
    pub last_restless_step_at: Option<DateTime<Utc>>,
    pub early_deep_entered: bool,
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
    pub ambient_f: Option<f32>,
    pub ambient_humidity_pct: Option<f32>,
    pub thermal_wake_active: bool,
}

impl AdaptiveSideState {
    pub fn reset(&mut self) {
        self.prep_started_at = None;
        self.bed_entry_at = None;
        self.empty_since = None;
        self.restless_offset_f = 0.0;
        self.last_restless_step_at = None;
        self.early_deep_entered = false;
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

        // Anchor `bed_entry_at` when sleeper enters bed during prep OR during evening/night window
        // (18:00..05:59) as long as a previous session didn't just auto-end within 2 hours.
        if self.bed_entry_at.is_none() && inp.present {
            let recently_ended = self
                .last_session_ended_at
                .map(|t| now - t < Duration::hours(2))
                .unwrap_or(false);
            if self.prep_started_at.is_some()
                || (!recently_ended && in_night_entry_window(inp.local_hhmm))
            {
                self.bed_entry_at = Some(now);
                self.prep_started_at = None;
                self.empty_since = None;
                self.restless_offset_f = 0.0;
                self.last_restless_step_at = None;
                self.early_deep_entered = false;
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

        // Determine sleep phase relative to `bed_entry_at`.
        if elapsed_min >= 20
            && elapsed_min < i64::from(cfg.onset_minutes)
            && inp.present
            && inp.restlessness_5m < EARLY_DEEP_CALM
        {
            self.early_deep_entered = true;
        }

        let (phase, phase_label, base_temp) =
            if elapsed_min < i64::from(cfg.onset_minutes) && !self.early_deep_entered {
                ("onset", "Onset", cfg.entry_temp_f)
            } else if elapsed_min < i64::from(cfg.deep_end_minutes) {
                ("deep", "Deep phase", cfg.deep_temp_f)
            } else {
                ("late", "REM lift", cfg.late_temp_f)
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

        let mut reason = format!("{phase_label} {base_temp:.0}°");
        append_offset(&mut reason, if amb_offset < 0.0 { "room warm" } else { "room cool" }, amb_offset);
        append_offset(&mut reason, "restless", self.restless_offset_f);

        AdaptiveDecision {
            phase: Some(phase),
            target_temp_f: Some(target),
            power_on: true,
            power_off: false,
            reason: Some(reason),
            bed_entry_at: Some(entry_at),
        }
    }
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

    #[test]
    fn adaptive_lifecycle_prep_entry_deep_late_and_morning_auto_off() {
        let cfg = AdaptiveConfig {
            prep_time: "22:00".into(),
            prep_timeout_minutes: 120,
            entry_temp_f: 70.0,
            onset_minutes: 40,
            deep_temp_f: 67.0,
            deep_end_minutes: 210,
            late_temp_f: 73.0,
            empty_off_minutes: 20,
            min_sleep_minutes: 180,
            ambient_comp: true,
            restlessness_guard: true,
        };
        let mut st = AdaptiveSideState::default();
        let t0 = Utc::now();

        // 22:00 prep starts in warm 78F room (-2F ambient offset -> 68F)
        let d = st.step(AdaptiveInputs {
            cfg: &cfg,
            now_utc: t0,
            local_hhmm: "22:00",
            power_off_hhmm: "10:00",
            present: false,
            restlessness_5m: 0.0,
            ambient_f: Some(78.0),
            ambient_humidity_pct: Some(40.0),
            thermal_wake_active: false,
        });
        assert_eq!(d.phase, Some("prep"));
        assert_eq!(d.target_temp_f, Some(68.0));
        assert!(d.power_on);

        // User gets in bed late at 23:30 (90m after prep) -> anchors bed_entry_at and enters onset!
        let t_entry = t0 + Duration::minutes(90);
        let d = st.step(AdaptiveInputs {
            cfg: &cfg,
            now_utc: t_entry,
            local_hhmm: "23:30",
            power_off_hhmm: "10:00",
            present: true,
            restlessness_5m: 20.0,
            ambient_f: Some(70.0),
            ambient_humidity_pct: Some(45.0),
            thermal_wake_active: false,
        });
        assert_eq!(d.phase, Some("onset"));
        assert_eq!(d.target_temp_f, Some(70.0));
        assert_eq!(d.bed_entry_at, Some(t_entry));

        // +50m after entry -> deep phase (67F)
        let d = st.step(AdaptiveInputs {
            cfg: &cfg,
            now_utc: t_entry + Duration::minutes(50),
            local_hhmm: "00:20",
            power_off_hhmm: "10:00",
            present: true,
            restlessness_5m: 8.0,
            ambient_f: Some(70.0),
            ambient_humidity_pct: Some(45.0),
            thermal_wake_active: false,
        });
        assert_eq!(d.phase, Some("deep"));
        assert_eq!(d.target_temp_f, Some(67.0));

        // +4h after entry -> late/REM lift (73F), plus sustained tossing -> +0.5F nudge toward 78F
        let d = st.step(AdaptiveInputs {
            cfg: &cfg,
            now_utc: t_entry + Duration::minutes(240),
            local_hhmm: "03:30",
            power_off_hhmm: "10:00",
            present: true,
            restlessness_5m: 45.0,
            ambient_f: Some(70.0),
            ambient_humidity_pct: Some(45.0),
            thermal_wake_active: false,
        });
        assert_eq!(d.phase, Some("late"));
        assert_eq!(d.target_temp_f, Some(74.0)); // 73 + 0.5 rounded -> 74
        assert!(d.reason.as_deref().unwrap().contains("restless"));

        // Morning exit: out of bed for 10m -> stays on; out of bed for 20m -> auto-off!
        let t_exit = t_entry + Duration::minutes(420);
        let d1 = st.step(AdaptiveInputs {
            cfg: &cfg,
            now_utc: t_exit,
            local_hhmm: "06:30",
            power_off_hhmm: "10:00",
            present: false,
            restlessness_5m: 0.0,
            ambient_f: Some(70.0),
            ambient_humidity_pct: Some(45.0),
            thermal_wake_active: false,
        });
        assert!(!d1.power_off);
        let d2 = st.step(AdaptiveInputs {
            cfg: &cfg,
            now_utc: t_exit + Duration::minutes(20),
            local_hhmm: "06:50",
            power_off_hhmm: "10:00",
            present: false,
            restlessness_5m: 0.0,
            ambient_f: Some(70.0),
            ambient_humidity_pct: Some(45.0),
            thermal_wake_active: false,
        });
        assert!(d2.power_off);
        assert!(d2.bed_entry_at.is_none());
    }

    #[test]
    fn prep_times_out_if_nobody_gets_into_bed() {
        let cfg = AdaptiveConfig::default();
        let mut st = AdaptiveSideState::default();
        let t0 = Utc::now();
        let d1 = st.step(AdaptiveInputs {
            cfg: &cfg,
            now_utc: t0,
            local_hhmm: "22:00",
            power_off_hhmm: "10:00",
            present: false,
            restlessness_5m: 0.0,
            ambient_f: Some(70.0),
            ambient_humidity_pct: Some(45.0),
            thermal_wake_active: false,
        });
        assert!(d1.power_on);
        let d2 = st.step(AdaptiveInputs {
            cfg: &cfg,
            now_utc: t0 + Duration::minutes(120),
            local_hhmm: "00:00",
            power_off_hhmm: "10:00",
            present: false,
            restlessness_5m: 0.0,
            ambient_f: Some(70.0),
            ambient_humidity_pct: Some(45.0),
            thermal_wake_active: false,
        });
        assert!(d2.power_off);
    }
}
