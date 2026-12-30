//! Biometric cyclical Adaptive Schedules with TTL-bounded external ML nudge hook.
//!
//! Automatically detects sleep onset and cycles between `awake`, `light`, `deep` (slow-wave),
//! and `rem` stages using fresh (non-held) BCG heart rate, breathing rate & autocorrelation
//! coherence, and high-passed partner-cancelled piezo motion. Uses tick-rate-independent time
//! constants, 4-minute sample-variance windows, anti-thrash dwell hysteresis, bounded ambient
//! room compensation (+/- 2 F), and restlessness recovery toward the sleeper's own baseline.
//!
//! SPDX-License-Identifier: GPL-3.0-only

use std::collections::VecDeque;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use crate::config::AdaptiveConfig;

const NEUTRAL_ROOM_F: f32 = 70.0;
const RESTLESS_TRIGGER: f32 = 35.0;
const CALM_THRESHOLD: f32 = 15.0;

const BIO_WINDOW_SECS: i64 = 6 * 60;
const MIN_STATS_SPAN_SECS: i64 = 4 * 60;
const MIN_STATS_SAMPLES: usize = 8;
const BASELINE_HR_TAU_SECS: f64 = 120.0 * 60.0; // 2-hour time constant, tick-rate invariant
const REM_MIN_LATENCY_MINS: i64 = 70;
const STAGE_CONFIRM_MINS: i64 = 5;
const AWAKE_CONFIRM_MINS: i64 = 6;
const ONSET_CONFIRM_MINS: i64 = 5;
const EXTERNAL_STAGE_MIN_DWELL_MINS: i64 = 3;
const DEEP_REM_MIN_DWELL_MINS: i64 = 25;
const LIGHT_MIN_DWELL_MINS: i64 = 12;
const AWAKE_FROM_SLEEP_MIN_DWELL_MINS: i64 = 5;
const PRE_SLEEP_EMPTY_OFF_MINS: i64 = 15;
/// Macro circadian sleep arc timings (minutes after sleep onset):
/// 0..45m cools smoothly from entry -> deep, 45..240m holds the cool deep-sleep trough,
/// 240..420m ramps smoothly from deep -> late/REM temperature.
const DEEP_RAMP_MINS: f32 = 45.0;
const LATE_RAMP_START_MINS: f32 = 240.0;
const LATE_RAMP_END_MINS: f32 = 420.0;
/// Bounded real-time stage trim layered on top of the smooth macro arc (never 8-10 F cliffs!).
const MAX_DEEP_STAGE_TRIM_F: f32 = 1.0;
const MAX_REM_STAGE_TRIM_F: f32 = 1.5;
/// Maximum automatic target slew rate (5.0 F/hr = 0.5 F per 6m) so Pod 4 Peltiers can track
/// smoothly under two-person body load instead of building hour-long cooling debt.
const AUTO_SLEW_F_PER_SEC: f32 = 5.0 / 3600.0;
/// Auto-start adaptive session on bed entry up to 60m before `cfg.prep_time` (not during early-evening lounging).
const EARLY_ENTRY_LEAD_MINS: i32 = 60;
/// Require 3m of sustained presence before auto-starting a session when bedtime prep is not already running.
const BED_ENTRY_DWELL_SECS: i64 = 3 * 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SleepStage {
    #[default]
    Awake,
    Light,
    Deep,
    Rem,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AdaptiveCheckpoint {
    #[serde(default)]
    pub prep_started_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub bed_entry_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub sleep_onset_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub empty_since: Option<DateTime<Utc>>,
    #[serde(default)]
    pub last_session_ended_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub stage: SleepStage,
    #[serde(default)]
    pub stage_entered_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub baseline_hr: Option<f32>,
    #[serde(default)]
    pub restless_offset_f: f32,
    #[serde(default)]
    pub manual_trim_f: f32,
    #[serde(default)]
    pub smoothed_auto_target_f: Option<f32>,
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

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "awake" => Some(SleepStage::Awake),
            "light" => Some(SleepStage::Light),
            "deep" => Some(SleepStage::Deep),
            "rem" => Some(SleepStage::Rem),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct AdaptiveSideState {
    pub prep_started_at: Option<DateTime<Utc>>,
    pub bed_entry_at: Option<DateTime<Utc>>,
    pub sleep_onset_at: Option<DateTime<Utc>>,
    pub present_since: Option<DateTime<Utc>>,
    pub empty_since: Option<DateTime<Utc>>,
    pub last_session_ended_at: Option<DateTime<Utc>>,
    pub stage: SleepStage,
    pub stage_entered_at: Option<DateTime<Utc>>,
    pub candidate_stage: Option<(SleepStage, DateTime<Utc>)>,
    pub hr_win: VecDeque<(DateTime<Utc>, f32)>,
    pub br_win: VecDeque<(DateTime<Utc>, f32)>,
    pub br_r_win: VecDeque<(DateTime<Utc>, f32)>,
    pub last_hr_seq: u64,
    pub last_br_seq: u64,
    pub last_baseline_update_at: Option<DateTime<Utc>>,
    pub baseline_hr: Option<f32>,
    pub entry_hr_sum: f64,
    pub entry_hr_count: u32,
    pub restless_offset_f: f32,
    pub last_restless_step_at: Option<DateTime<Utc>>,
    pub manual_trim_f: f32,
    pub smoothed_auto_target_f: Option<f32>,
    pub last_slew_at: Option<DateTime<Utc>>,
    pub last_wake_ended_gen: u64,
    pub last_manual_off_at: Option<DateTime<Utc>>,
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
    pub day_enabled: bool,
    pub is_on: bool,
    pub present: bool,
    pub restlessness_5m: f32,
    pub motion_mature_5m: bool,
    /// Fresh, non-held HR reading & monotonic evaluation sequence from `BcgTracker`.
    pub fresh_hr_bpm: Option<f32>,
    pub fresh_hr_seq: u64,
    /// Fresh, non-held breathing rate, autocorr coherence (0..1), and sequence from `BreathingTracker`.
    pub fresh_br_rpm: Option<f32>,
    pub fresh_br_r: Option<f32>,
    pub fresh_br_seq: u64,
    pub ambient_f: Option<f32>,
    pub ambient_humidity_pct: Option<f32>,
    pub thermal_wake_active: bool,
    pub wake_ended_gen: u64,
    pub manual_off_at: Option<DateTime<Utc>>,
    /// Session-scoped manual temp delta from cover taps or UI adjustments since last tick.
    pub manual_delta_f: f32,
    pub external_offset_f: f32,
    pub external_stage: Option<SleepStage>,
    pub external_reason: Option<&'a str>,
    /// Extra pre-cool lead minutes (e.g. dual-zone stagger or warm-room lead) before `cfg.prep_time`.
    pub prep_lead_mins: u16,
    /// Optional short label describing why prep started early (e.g. "20m stagger").
    pub prep_lead_reason: Option<&'a str>,
}

impl AdaptiveSideState {
    pub fn from_checkpoint(cp: Option<AdaptiveCheckpoint>, now: DateTime<Utc>) -> Self {
        let Some(cp) = cp else {
            return Self::default();
        };
        let fresh_session = cp
            .bed_entry_at
            .or(cp.prep_started_at)
            .map(|t| now - t < Duration::hours(14) && t <= now + Duration::minutes(5))
            .unwrap_or(false);
        let fresh_end = cp
            .last_session_ended_at
            .map(|t| now - t < Duration::hours(2) && t <= now + Duration::minutes(5))
            .unwrap_or(false);
        if !fresh_session && !fresh_end {
            return Self::default();
        }
        Self {
            prep_started_at: if fresh_session { cp.prep_started_at } else { None },
            bed_entry_at: if fresh_session { cp.bed_entry_at } else { None },
            sleep_onset_at: if fresh_session { cp.sleep_onset_at } else { None },
            empty_since: if fresh_session { cp.empty_since } else { None },
            last_session_ended_at: if fresh_end { cp.last_session_ended_at } else { None },
            stage: if fresh_session { cp.stage } else { SleepStage::Awake },
            stage_entered_at: if fresh_session { cp.stage_entered_at } else { None },
            baseline_hr: if fresh_session { cp.baseline_hr } else { None },
            restless_offset_f: if fresh_session {
                cp.restless_offset_f.clamp(-2.0, 2.0)
            } else {
                0.0
            },
            manual_trim_f: if fresh_session {
                cp.manual_trim_f.clamp(-6.0, 6.0)
            } else {
                0.0
            },
            smoothed_auto_target_f: if fresh_session {
                cp.smoothed_auto_target_f.map(|v| v.clamp(55.0, 110.0))
            } else {
                None
            },
            ..Self::default()
        }
    }

    pub fn checkpoint(&self) -> Option<AdaptiveCheckpoint> {
        if !self.is_active() && self.last_session_ended_at.is_none() {
            return None;
        }
        Some(AdaptiveCheckpoint {
            prep_started_at: self.prep_started_at,
            bed_entry_at: self.bed_entry_at,
            sleep_onset_at: self.sleep_onset_at,
            empty_since: self.empty_since,
            last_session_ended_at: self.last_session_ended_at,
            stage: self.stage,
            stage_entered_at: self.stage_entered_at,
            baseline_hr: self.baseline_hr.map(|v| (v * 10.0).round() / 10.0),
            restless_offset_f: self.restless_offset_f,
            manual_trim_f: self.manual_trim_f,
            smoothed_auto_target_f: self
                .smoothed_auto_target_f
                .map(|v| (v * 10.0).round() / 10.0),
        })
    }

    pub fn is_active(&self) -> bool {
        self.bed_entry_at.is_some() || self.prep_started_at.is_some()
    }

    pub fn reset(&mut self) {
        self.prep_started_at = None;
        self.bed_entry_at = None;
        self.sleep_onset_at = None;
        self.present_since = None;
        self.empty_since = None;
        self.stage = SleepStage::Awake;
        self.stage_entered_at = None;
        self.candidate_stage = None;
        self.hr_win.clear();
        self.br_win.clear();
        self.br_r_win.clear();
        self.last_baseline_update_at = None;
        self.baseline_hr = None;
        self.entry_hr_sum = 0.0;
        self.entry_hr_count = 0;
        self.restless_offset_f = 0.0;
        self.last_restless_step_at = None;
        self.manual_trim_f = 0.0;
        self.smoothed_auto_target_f = None;
        self.last_slew_at = None;
    }

    pub fn step(&mut self, inp: AdaptiveInputs<'_>) -> AdaptiveDecision {
        let cfg = inp.cfg;
        let now = inp.now_utc;

        // If Phase 1 Thermal Wake just finished or was dismissed (cover tap / UI / bed exit),
        // end any active session and engage the 2h post-wake lockout so adaptive mode never
        // resurrects power 5s later (even if the dismissal coincides with prep_time).
        if inp.wake_ended_gen != self.last_wake_ended_gen {
            self.last_wake_ended_gen = inp.wake_ended_gen;
            let was_active = self.is_active();
            self.reset();
            self.last_session_ended_at = Some(now);
            return AdaptiveDecision {
                phase: None,
                target_temp_f: None,
                power_on: false,
                power_off: false,
                reason: was_active.then(|| "Wake finished · off".into()),
                bed_entry_at: None,
            };
        }

        // Respect explicit user power-OFF (quad-tap / bedside power button): suspend current
        // session and suppress auto-start for 2h even if pressed right before prep_time.
        if inp.manual_off_at != self.last_manual_off_at {
            self.last_manual_off_at = inp.manual_off_at;
            if inp.manual_off_at.is_some() {
                let was_active = self.is_active();
                self.reset();
                self.last_session_ended_at = Some(now);
                return AdaptiveDecision {
                    phase: None,
                    target_temp_f: None,
                    power_on: false,
                    power_off: false,
                    reason: was_active.then(|| "Paused · turned off".into()),
                    bed_entry_at: None,
                };
            }
        }

        // Hard morning backstop: if a session is still active at wall-clock power_off, end it.
        if inp.local_hhmm == inp.power_off_hhmm && self.is_active() && !inp.thermal_wake_active {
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

        // Start bedtime prep window at `cfg.prep_time - prep_lead_mins`..=`cfg.prep_time` when idle,
        // OR immediately if the user manually turned the bed ON inside the bedtime entry window
        // (`[prep_time - 60m, 06:00)`), so manual power-on near bedtime seamlessly engages adaptive.
        let in_entry_window = in_bedtime_entry_window(inp.local_hhmm, &cfg.prep_time);
        let recently_ended = self
            .last_session_ended_at
            .map(|t| now - t < Duration::hours(2))
            .unwrap_or(false);
        if inp.day_enabled
            && !recently_ended
            && self.bed_entry_at.is_none()
            && self.prep_started_at.is_none()
            && (in_prep_start_window(inp.local_hhmm, &cfg.prep_time, inp.prep_lead_mins)
                || (inp.is_on && in_entry_window))
        {
            self.prep_started_at = Some(now);
        }

        // Track continuous presence dwell inside the bedtime entry window (or during active prep)
        // so brief sit-downs, pets, or capacitance blips don't prematurely trigger sleep mode.
        if inp.present && (in_entry_window || self.prep_started_at.is_some()) {
            self.present_since.get_or_insert(now);
        } else {
            self.present_since = None;
        }

        // Anchor `bed_entry_at` only after sustained presence (`BED_ENTRY_DWELL_SECS`) — both
        // during active prep and within `prep_time - 60m .. 06:00` — so brief blips during prep
        // never clear prep or arm the 15m pre-sleep auto-off. Preserve `prep_started_at` until
        // sleep onset latches so a pre-sleep exit can fall back to prep while its window is open.
        let sustained_entry = self
            .present_since
            .map(|t| (now - t).num_seconds() >= BED_ENTRY_DWELL_SECS)
            .unwrap_or(false);
        if inp.day_enabled
            && self.bed_entry_at.is_none()
            && inp.present
            && sustained_entry
            && (self.prep_started_at.is_some() || (!recently_ended && in_entry_window))
        {
            let prev_prep = self.prep_started_at;
            self.reset();
            self.prep_started_at = prev_prep;
            self.bed_entry_at = Some(now);
            self.stage = SleepStage::Awake;
            self.stage_entered_at = Some(now);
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
                let effective_timeout =
                    i64::from(cfg.prep_timeout_minutes) + i64::from(inp.prep_lead_mins.min(60));
                if waited_min >= effective_timeout {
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
                return build_prep_decision(cfg, amb_offset, &inp);
            }
        }

        // 2. Active sleep session anchored to `bed_entry_at`
        let Some(entry_at) = self.bed_entry_at else {
            let dwell_reason = if inp.day_enabled && !recently_ended && in_entry_window {
                self.present_since.map(|since| {
                    let rem_secs = (BED_ENTRY_DWELL_SECS - (now - since).num_seconds()).max(1);
                    let rem_mins = (rem_secs + 59) / 60;
                    format!("Starting adaptive in ~{rem_mins}m…")
                })
            } else {
                None
            };
            return AdaptiveDecision {
                phase: None,
                target_temp_f: None,
                power_on: false,
                power_off: false,
                reason: dwell_reason,
                bed_entry_at: None,
            };
        };

        let elapsed_min = (now - entry_at).num_minutes().max(0);
        if inp.present {
            // Clear bio windows after any brief bed exit (>30s) so post-walk HR doesn't mix with
            // pre-exit calm HR and falsely trigger REM irregularity.
            if let Some(es) = self.empty_since.take() {
                if (now - es).num_seconds() >= 30 {
                    self.hr_win.clear();
                    self.br_win.clear();
                    self.br_r_win.clear();
                }
            }
            self.push_biometrics(
                now,
                elapsed_min,
                inp.fresh_hr_bpm,
                inp.fresh_hr_seq,
                inp.fresh_br_rpm,
                inp.fresh_br_r,
                inp.fresh_br_seq,
            );
        } else {
            let es = *self.empty_since.get_or_insert(now);
            let empty_min = (now - es).num_minutes();

            // Pre-sleep empty timeout: if someone sat in bed for >=3m and left before ever falling
            // asleep, fall back to active `prep` if still within the original prep timeout window;
            // otherwise turn off cleanly after 15m WITHOUT setting the 2h bedtime lockout.
            if self.sleep_onset_at.is_none() && empty_min >= PRE_SLEEP_EMPTY_OFF_MINS {
                let effective_timeout =
                    i64::from(cfg.prep_timeout_minutes) + i64::from(inp.prep_lead_mins.min(60));
                if let Some(prep_at) = self.prep_started_at {
                    if (now - prep_at).num_minutes().max(0) < effective_timeout {
                        self.reset();
                        self.prep_started_at = Some(prep_at);
                        return build_prep_decision(cfg, amb_offset, &inp);
                    }
                }
                self.reset();
                return AdaptiveDecision {
                    phase: None,
                    target_temp_f: None,
                    power_on: false,
                    power_off: true,
                    reason: Some("Bed empty · auto-off".into()),
                    bed_entry_at: None,
                };
            }

            // Morning auto-off: after minimum sleep duration + sustained empty bed, shut off cleanly.
            // Only engage the 2h post-session lockout once outside the overnight entry window
            // (>=06:00), so a 2-4am on-call page that keeps the sleeper out of bed for 30-60m
            // turns the bed off while away and still auto-resumes when they crawl back into bed.
            if elapsed_min >= i64::from(cfg.min_sleep_minutes)
                && empty_min >= i64::from(cfg.empty_off_minutes)
            {
                self.reset();
                if !in_entry_window {
                    self.last_session_ended_at = Some(now);
                }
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

        // Automatic biometric sleep-stage classification & cyclical transitions (or external ML override).
        if inp.present {
            if let Some(ext_stage) = inp.external_stage {
                if self.sleep_onset_at.is_none() {
                    if ext_stage == SleepStage::Awake {
                        self.candidate_stage = None;
                        if self.stage != SleepStage::Awake {
                            self.stage = SleepStage::Awake;
                            self.stage_entered_at = Some(now);
                        }
                    } else {
                        match self.candidate_stage {
                            Some((cand, since)) if cand != SleepStage::Awake => {
                                if now - since >= Duration::minutes(ONSET_CONFIRM_MINS) {
                                    self.prep_started_at = None;
                                    self.sleep_onset_at = Some(now);
                                    self.stage = ext_stage;
                                    self.stage_entered_at = Some(now);
                                    self.candidate_stage = None;
                                } else if cand != ext_stage {
                                    self.candidate_stage = Some((ext_stage, since));
                                }
                            }
                            _ => {
                                self.candidate_stage = Some((ext_stage, now));
                            }
                        }
                    }
                } else if self.stage != ext_stage {
                    let dwell_min = self
                        .stage_entered_at
                        .map(|t| (now - t).num_minutes())
                        .unwrap_or(EXTERNAL_STAGE_MIN_DWELL_MINS);
                    if dwell_min >= EXTERNAL_STAGE_MIN_DWELL_MINS {
                        self.stage = ext_stage;
                        self.stage_entered_at = Some(now);
                        self.candidate_stage = None;
                    }
                }
            } else {
                self.update_stage(now, elapsed_min, inp.restlessness_5m);
            }
        }

        let asleep_mins_f = self
            .sleep_onset_at
            .map(|t| ((now - t).num_seconds().max(0) as f32) / 60.0);
        let macro_temp = compute_macro_sleep_temp(cfg, asleep_mins_f);
        let stage_trim = compute_stage_trim(cfg, self.stage, asleep_mins_f.is_some());
        let env_lo = cfg.entry_temp_f.min(cfg.deep_temp_f).min(cfg.late_temp_f);
        let env_hi = cfg.entry_temp_f.max(cfg.deep_temp_f).max(cfg.late_temp_f);
        let base_temp = (macro_temp + stage_trim).clamp(env_lo, env_hi);

        let (stage_label, detail_hint) = match self.stage {
            SleepStage::Awake => (
                "Bedtime",
                if self.sleep_onset_at.is_none() {
                    Some("waiting for sleep")
                } else {
                    Some("awake")
                },
            ),
            SleepStage::Light => ("Light sleep", None),
            SleepStage::Deep => (
                "Deep sleep",
                Some(if inp.external_stage.is_some() { "ML" } else { "auto" }),
            ),
            SleepStage::Rem => (
                "REM sleep",
                Some(if inp.external_stage.is_some() { "ML" } else { "auto" }),
            ),
        };

        // Restlessness guard: only active once asleep with a mature >=3m motion window, gently
        // relaxing stage excursions (Deep/REM) back toward the user's own `entry_temp_f` baseline
        // instead of pushing cool sleepers toward an arbitrary hardcoded 78 F.
        if cfg.restlessness_guard && inp.present && self.sleep_onset_at.is_some() && inp.motion_mature_5m {
            let due = self
                .last_restless_step_at
                .map(|t| now - t >= Duration::minutes(15))
                .unwrap_or(true);
            if due {
                if inp.restlessness_5m >= RESTLESS_TRIGGER {
                    let diff_to_entry = cfg.entry_temp_f - base_temp;
                    if diff_to_entry.abs() >= 0.5 {
                        let dir = if diff_to_entry > 0.0 { 0.5 } else { -0.5 };
                        let max_mag = diff_to_entry.abs().min(2.0);
                        let next = (self.restless_offset_f + dir).clamp(-max_mag, max_mag);
                        if (next - self.restless_offset_f).abs() > 0.01 {
                            self.restless_offset_f = round_half(next);
                            self.last_restless_step_at = Some(now);
                        }
                    }
                } else if inp.restlessness_5m < CALM_THRESHOLD && self.restless_offset_f.abs() >= 0.5 {
                    let decay = if self.restless_offset_f > 0.0 { -0.5 } else { 0.5 };
                    self.restless_offset_f = round_half(self.restless_offset_f + decay);
                    self.last_restless_step_at = Some(now);
                }
            }
        } else if !cfg.restlessness_guard {
            self.restless_offset_f = 0.0;
        }

        if inp.manual_delta_f.abs() >= 0.25 {
            self.manual_trim_f = round_half((self.manual_trim_f + inp.manual_delta_f).clamp(-6.0, 6.0));
        }

        let ext_offset = inp.external_offset_f.clamp(-4.0, 4.0);
        let auto_desired =
            (base_temp + amb_offset + self.restless_offset_f + ext_offset).clamp(55.0, 110.0);

        // Rate-limit automatic target changes (max 5 F/hr) so Pod 4's Peltiers track smoothly
        // without creating cooling debt. Manual taps (`manual_trim_f`) apply AFTER the slew
        // limiter so cover taps & UI adjustments respond instantaneously.
        let smoothed_auto = match self.smoothed_auto_target_f {
            None => {
                self.smoothed_auto_target_f = Some(auto_desired);
                self.last_slew_at = Some(now);
                auto_desired
            }
            Some(prev) => {
                let dt_secs = self
                    .last_slew_at
                    .map(|t| (now - t).num_seconds().max(0) as f32)
                    .unwrap_or(0.0);
                let max_step = dt_secs * AUTO_SLEW_F_PER_SEC;
                let next = if (auto_desired - prev).abs() <= max_step {
                    auto_desired
                } else {
                    prev + (auto_desired - prev).signum() * max_step
                };
                self.smoothed_auto_target_f = Some(next);
                self.last_slew_at = Some(now);
                next
            }
        };

        let target = round_half((smoothed_auto + self.manual_trim_f).clamp(55.0, 110.0));

        let base_disp = round_half(base_temp);
        let mut reason = if (base_disp - base_disp.round()).abs() < 0.05 {
            format!("{stage_label} {:.0}°", base_disp)
        } else {
            format!("{stage_label} {:.1}°", base_disp)
        };
        if let Some(h) = detail_hint {
            reason.push_str(&format!(" · {h}"));
        }
        append_offset(
            &mut reason,
            if amb_offset < 0.0 { "room warm" } else { "room cool" },
            amb_offset,
        );
        append_offset(&mut reason, "restless", self.restless_offset_f);
        append_offset(&mut reason, "trim", self.manual_trim_f);
        if ext_offset.abs() >= 0.25 {
            if let Some(ext_r) = inp.external_reason {
                reason.push_str(&format!(" · {ext_r}"));
            } else {
                append_offset(&mut reason, "learned", ext_offset);
            }
        }

        AdaptiveDecision {
            phase: Some(self.stage.as_str()),
            target_temp_f: Some(target),
            power_on: true,
            power_off: false,
            reason: Some(reason),
            bed_entry_at: Some(entry_at),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn push_biometrics(
        &mut self,
        now: DateTime<Utc>,
        elapsed_min: i64,
        fresh_hr: Option<f32>,
        hr_seq: u64,
        fresh_br: Option<f32>,
        fresh_br_r: Option<f32>,
        br_seq: u64,
    ) {
        let cutoff = now - Duration::seconds(BIO_WINDOW_SECS);
        while self.hr_win.front().map(|(t, _)| *t < cutoff).unwrap_or(false) {
            self.hr_win.pop_front();
        }
        while self.br_win.front().map(|(t, _)| *t < cutoff).unwrap_or(false) {
            self.br_win.pop_front();
        }
        while self.br_r_win.front().map(|(t, _)| *t < cutoff).unwrap_or(false) {
            self.br_r_win.pop_front();
        }

        // Only push genuinely fresh (non-held) HR samples so dropout holds never inject flat lines.
        if hr_seq != self.last_hr_seq {
            self.last_hr_seq = hr_seq;
            if let Some(h) = fresh_hr {
                if (38.0..=140.0).contains(&h) {
                    self.hr_win.push_back((now, h));
                    if self.sleep_onset_at.is_none() && elapsed_min <= 12 {
                        self.entry_hr_sum += f64::from(h);
                        self.entry_hr_count += 1;
                        self.baseline_hr =
                            Some((self.entry_hr_sum / f64::from(self.entry_hr_count)) as f32);
                        self.last_baseline_update_at = Some(now);
                    } else if self.baseline_hr.is_none() {
                        self.baseline_hr = Some(h);
                        self.last_baseline_update_at = Some(now);
                    } else if self.stage == SleepStage::Light {
                        // Tick-rate invariant 2-hour EMA tracking light-sleep HR baseline.
                        let dt_secs = self
                            .last_baseline_update_at
                            .map(|t| (now - t).num_seconds().clamp(1, 300) as f64)
                            .unwrap_or(5.0);
                        let alpha = (1.0 - (-dt_secs / BASELINE_HR_TAU_SECS).exp()) as f32;
                        if let Some(b) = self.baseline_hr {
                            self.baseline_hr = Some(b + alpha * (h - b));
                        }
                        self.last_baseline_update_at = Some(now);
                    }
                }
            }
        }

        // Only push genuinely fresh breathing samples + autocorr coherence (even when lock drops!).
        if br_seq != self.last_br_seq {
            self.last_br_seq = br_seq;
            if let Some(b) = fresh_br {
                if (6.0..=32.0).contains(&b) {
                    self.br_win.push_back((now, b));
                }
            }
            if let Some(r) = fresh_br_r {
                self.br_r_win.push_back((now, r.clamp(0.0, 1.0)));
            }
        }
    }

    fn update_stage(&mut self, now: DateTime<Utc>, elapsed_min: i64, mot5: f32) {
        let hr_stats = window_stats(&self.hr_win);
        let br_stats = window_stats(&self.br_win);
        let br_r_mean = window_mean(&self.br_r_win);

        // 1. Pre-sleep onset detection: hold Bedtime/Awake while user is still reading/scrolling/moving.
        if self.sleep_onset_at.is_none() {
            let hr_settled = match (hr_stats, self.baseline_hr) {
                (Some((mean, std)), Some(base)) => {
                    (mean <= base - 1.5 && mot5 < 24.0) || (std < 2.2 && mot5 < 16.0)
                }
                _ => false,
            };
            // Calibrated on Night #1 + Night #2 Pod 4 data: awake br_r ~0.35 vs light ~0.47-0.53 / deep ~0.61-0.62;
            // real Light sleep rest5m averages ~17-23 under 500 Hz 0x34 piezo.
            let br_settled = br_r_mean.map(|r| r >= 0.44).unwrap_or(false) && mot5 < 24.0;
            let quiet_fallback = mot5 < 16.0 && elapsed_min >= 18;
            let asleep_signal =
                elapsed_min >= 8 && mot5 < 26.0 && (br_settled || hr_settled || quiet_fallback);
            if asleep_signal {
                let since = match self.candidate_stage {
                    Some((SleepStage::Light, t)) => t,
                    _ => {
                        self.candidate_stage = Some((SleepStage::Light, now));
                        now
                    }
                };
                if now - since >= Duration::minutes(ONSET_CONFIRM_MINS) {
                    self.prep_started_at = None;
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

        let raw = classify_biometric_stage(
            asleep_min,
            mot5,
            hr_stats,
            br_stats,
            br_r_mean,
            self.baseline_hr,
        );

        if raw == self.stage {
            self.candidate_stage = None;
            return;
        }

        let min_dwell = match (self.stage, raw) {
            (_, SleepStage::Awake) => AWAKE_FROM_SLEEP_MIN_DWELL_MINS,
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

/// Unbiased sample mean & std-dev requiring both >= 8 fresh samples and >= 4 min time span.
fn window_stats(win: &VecDeque<(DateTime<Utc>, f32)>) -> Option<(f32, f32)> {
    let n = win.len();
    if n < MIN_STATS_SAMPLES {
        return None;
    }
    let span_secs = (win.back()?.0 - win.front()?.0).num_seconds();
    if span_secs < MIN_STATS_SPAN_SECS {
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
        / ((n - 1) as f64);
    Some((mean as f32, var.sqrt() as f32))
}

fn window_mean(win: &VecDeque<(DateTime<Utc>, f32)>) -> Option<f32> {
    if win.len() < MIN_STATS_SAMPLES {
        return None;
    }
    let span_secs = (win.back()?.0 - win.front()?.0).num_seconds();
    if span_secs < MIN_STATS_SPAN_SECS {
        return None;
    }
    let mean = win.iter().map(|(_, v)| f64::from(*v)).sum::<f64>() / (win.len() as f64);
    Some(mean as f32)
}

/// Smooth macro circadian sleep curve across the night:
/// - Pre-onset: holds `entry_temp_f`
/// - 0..45m asleep: cools smoothly from `entry_temp_f` to `deep_temp_f`
/// - 45..240m asleep: holds `deep_temp_f` through the first half (slow-wave Deep window)
/// - 240..420m asleep: ramps smoothly from `deep_temp_f` to `late_temp_f` (morning REM arc)
/// - >=420m asleep: holds `late_temp_f`
pub fn compute_macro_sleep_temp(cfg: &AdaptiveConfig, asleep_mins: Option<f32>) -> f32 {
    let Some(m) = asleep_mins else {
        return cfg.entry_temp_f;
    };
    if m <= 0.0 {
        return cfg.entry_temp_f;
    }
    if m < DEEP_RAMP_MINS {
        let frac = (m / DEEP_RAMP_MINS).clamp(0.0, 1.0);
        return cfg.entry_temp_f + frac * (cfg.deep_temp_f - cfg.entry_temp_f);
    }
    if m <= LATE_RAMP_START_MINS {
        return cfg.deep_temp_f;
    }
    if m < LATE_RAMP_END_MINS {
        let frac = ((m - LATE_RAMP_START_MINS) / (LATE_RAMP_END_MINS - LATE_RAMP_START_MINS))
            .clamp(0.0, 1.0);
        return cfg.deep_temp_f + frac * (cfg.late_temp_f - cfg.deep_temp_f);
    }
    cfg.late_temp_f
}

/// Small, bounded real-time stage trim layered on top of the macro arc. Brief mid-night
/// awakenings intentionally return `0.0` so waking up at 3am never blasts heat into the bed.
fn compute_stage_trim(cfg: &AdaptiveConfig, stage: SleepStage, is_asleep: bool) -> f32 {
    if !is_asleep {
        return 0.0;
    }
    match stage {
        SleepStage::Deep => {
            (cfg.deep_temp_f - cfg.entry_temp_f).clamp(-MAX_DEEP_STAGE_TRIM_F, MAX_DEEP_STAGE_TRIM_F)
        }
        SleepStage::Rem => {
            (cfg.late_temp_f - cfg.entry_temp_f).clamp(-MAX_REM_STAGE_TRIM_F, MAX_REM_STAGE_TRIM_F)
        }
        SleepStage::Light | SleepStage::Awake => 0.0,
    }
}

fn classify_biometric_stage(
    asleep_min: i64,
    mot5: f32,
    hr_stats: Option<(f32, f32)>,
    br_stats: Option<(f32, f32)>,
    br_r_mean: Option<f32>,
    baseline_hr: Option<f32>,
) -> SleepStage {
    // Require either sustained high movement (>=42) or elevated movement (>=28) paired with
    // broken breathing coherence (<0.42) so brief Light/REM turns never kick the night to Awake.
    if mot5 >= 42.0 || (mot5 >= 28.0 && br_r_mean.map(|r| r < 0.42).unwrap_or(true)) {
        return SleepStage::Awake;
    }

    // REM sleep: after physiological latency (~70m), body stays below awake restlessness while
    // cardiorespiratory variability surges OR breathing autocorrelation coherence drops.
    // Guard HR-driven REM against high breathing coherence (>=0.54) so BCG HR jitter never
    // flips metronomic Deep sleep into REM.
    if asleep_min >= REM_MIN_LATENCY_MINS && mot5 < 24.0 {
        let br_not_deep = br_r_mean.map(|r| r < 0.54).unwrap_or(true);
        let hr_rem = br_not_deep
            && match (hr_stats, baseline_hr) {
                // High-HRV sleepers naturally have 3-5 bpm beat-to-beat std in calm Light sleep,
                // so require genuinely elevated mean HR above Light baseline (+3 bpm) rather than
                // raw HR std alone.
                (Some((mean, std)), Some(base)) => {
                    (mean >= base + 3.0 && (1.8..=14.0).contains(&std))
                        || (mean >= base + 1.0 && (6.5..=14.0).contains(&std))
                }
                (Some((_, std)), None) => (6.5..=14.0).contains(&std),
                _ => false,
            };
        let br_var_rem = br_not_deep && br_stats.map(|(_, std)| std >= 1.45).unwrap_or(false);
        let br_irreg_rem = br_r_mean.map(|r| r < 0.40).unwrap_or(false) && mot5 < 16.0;
        if hr_rem || br_var_rem || br_irreg_rem {
            return SleepStage::Rem;
        }
    }

    // Deep (slow-wave) sleep: low motion (<20) + highly coherent, metronomic breathing
    // (Night #1 & #2 calibrated: deep br_r ~0.61-0.62 vs light ~0.47-0.53 / awake ~0.35),
    // or depressed regular HR + coherent breathing.
    if mot5 < 20.0 {
        let br_strong_deep = br_r_mean.map(|r| r >= 0.57).unwrap_or(false)
            && br_stats.map(|(_, std)| std < 0.95).unwrap_or(true);
        let hr_deep = match (hr_stats, baseline_hr) {
            (Some((mean, std)), Some(base)) => mean <= base - 1.5 && std < 2.2,
            (Some((_, std)), None) => std < 1.5,
            _ => false,
        };
        let br_regular = br_stats.map(|(_, std)| std < 1.0).unwrap_or(true)
            && br_r_mean.map(|r| r >= 0.48).unwrap_or(true);
        if br_strong_deep || (hr_deep && br_regular) {
            return SleepStage::Deep;
        }
        // Graceful circadian fallback if sensors temporarily lose lock in a quiet posture.
        if hr_stats.is_none() && br_stats.is_none() && br_r_mean.is_none() && mot5 < 8.0 {
            if (20..180).contains(&asleep_min) {
                return SleepStage::Deep;
            }
            if asleep_min >= 300 {
                return SleepStage::Rem;
            }
        }
    }

    if hr_stats.is_none() && br_stats.is_none() && asleep_min >= 330 && mot5 < 16.0 {
        return SleepStage::Rem;
    }

    SleepStage::Light
}

pub fn compute_ambient_offset(ambient_f: Option<f32>, humidity_pct: Option<f32>) -> f32 {
    let Some(room_f) = ambient_f else {
        return 0.0;
    };
    let humid_bump = if humidity_pct.unwrap_or(45.0) > 60.0 {
        1.5
    } else {
        0.0
    };
    let raw = -(((room_f + humid_bump) - NEUTRAL_ROOM_F) * 0.25);
    round_half(raw).clamp(-2.0, 2.0)
}

fn round_half(v: f32) -> f32 {
    (v * 2.0).round() / 2.0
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

/// Returns true when `local_hhmm` is within `[prep_time - EARLY_ENTRY_LEAD_MINS, 06:00)`
/// (capped at 8h for daytime/shift-work prep schedules), preventing early-evening lounging
/// hours before `prep_time` from auto-starting an overnight session.
fn in_bedtime_entry_window(local_hhmm: &str, prep_hhmm: &str) -> bool {
    let Some(now_m) = parse_hhmm_mins(local_hhmm) else {
        return false;
    };
    let Some(prep_m) = parse_hhmm_mins(prep_hhmm) else {
        return false;
    };
    let start_m = (prep_m - EARLY_ENTRY_LEAD_MINS).rem_euclid(1440);
    let end_m = 6 * 60; // 06:00 local cutoff
    let mut span = (end_m - start_m).rem_euclid(1440);
    if span == 0 || span > 11 * 60 {
        span = 8 * 60;
    }
    let fwd = (now_m - start_m).rem_euclid(1440);
    fwd < span
}

fn parse_hhmm_mins(s: &str) -> Option<i32> {
    let (h, m) = s.split_once(':')?;
    let hh: i32 = h.parse().ok()?;
    let mm: i32 = m.parse().ok()?;
    ((0..24).contains(&hh) && (0..60).contains(&mm)).then_some(hh * 60 + mm)
}

fn in_prep_start_window(local_hhmm: &str, prep_hhmm: &str, lead_mins: u16) -> bool {
    let (Some(now_m), Some(prep_m)) = (parse_hhmm_mins(local_hhmm), parse_hhmm_mins(prep_hhmm))
    else {
        return local_hhmm == prep_hhmm;
    };
    let mut diff = now_m - prep_m;
    if diff > 720 {
        diff -= 1440;
    } else if diff < -720 {
        diff += 1440;
    }
    let lead = i32::from(lead_mins.min(60));
    diff >= -lead && diff <= 0
}

fn build_prep_decision(
    cfg: &AdaptiveConfig,
    amb_offset: f32,
    inp: &AdaptiveInputs<'_>,
) -> AdaptiveDecision {
    let target = round_half((cfg.entry_temp_f + amb_offset).clamp(55.0, 110.0));
    let mut reason = format!("Prep {:.0}° · waiting for bed entry", cfg.entry_temp_f);
    if let Some(lead_tag) = inp.prep_lead_reason {
        if inp.prep_lead_mins > 0 {
            reason.push_str(&format!(" · {lead_tag}"));
        }
    }
    append_offset(&mut reason, "room", amb_offset);
    AdaptiveDecision {
        phase: Some("prep"),
        target_temp_f: Some(target),
        power_on: true,
        power_off: false,
        reason: Some(reason),
        bed_entry_at: None,
    }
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
            late_temp_f: 75.0,
            empty_off_minutes: 20,
            min_sleep_minutes: 180,
            ambient_comp: true,
            restlessness_guard: true,
        }
    }

    fn base_inputs<'a>(cfg: &'a AdaptiveConfig, now: DateTime<Utc>, hhmm: &'a str) -> AdaptiveInputs<'a> {
        AdaptiveInputs {
            cfg,
            now_utc: now,
            local_hhmm: hhmm,
            power_off_hhmm: "10:00",
            day_enabled: true,
            is_on: false,
            present: false,
            restlessness_5m: 0.0,
            motion_mature_5m: true,
            fresh_hr_bpm: None,
            fresh_hr_seq: 0,
            fresh_br_rpm: None,
            fresh_br_r: None,
            fresh_br_seq: 0,
            ambient_f: Some(70.0),
            ambient_humidity_pct: Some(45.0),
            thermal_wake_active: false,
            wake_ended_gen: 0,
            manual_off_at: None,
            manual_delta_f: 0.0,
            external_offset_f: 0.0,
            external_stage: None,
            external_reason: None,
            prep_lead_mins: 0,
            prep_lead_reason: None,
        }
    }

    #[test]
    fn cycles_at_real_5s_cadence_including_phasic_rem_coherence_drop_and_wake_dismiss() {
        let cfg = test_cfg();
        let mut st = AdaptiveSideState::default();
        let t0 = Utc::now();
        let mut seq: u64 = 0;

        // 1. 22:00 prep starts in warm 72F room (-0.5 F ambient offset must NOT be swallowed!)
        let mut inp = base_inputs(&cfg, t0, "22:00");
        inp.ambient_f = Some(72.0);
        let d = st.step(inp);
        assert_eq!(d.phase, Some("prep"));
        assert_eq!(d.target_temp_f, Some(69.5));

        // 2. Climb in at 23:00 with immature climb-in motion spike and awake irregular breathing (br_r=0.32)
        //    -> must stay Awake at Bedtime temp (70F) and NOT fire restlessness_guard!
        let mut t = t0 + Duration::minutes(60);
        let mut last = d;
        for step in 0..(45 * 12) {
            t += Duration::seconds(5);
            seq += 1;
            let mut i = base_inputs(&cfg, t, "23:15");
            i.present = true;
            i.restlessness_5m = if step < 12 { 85.0 } else { 28.0 };
            i.motion_mature_5m = step >= 36;
            i.fresh_hr_bpm = Some(74.0 + ((step % 4) as f32 - 1.5));
            i.fresh_hr_seq = seq;
            i.fresh_br_rpm = Some(16.0);
            i.fresh_br_r = Some(0.32);
            i.fresh_br_seq = seq;
            last = st.step(i);
        }
        assert_eq!(last.phase, Some("awake"));
        assert_eq!(last.target_temp_f, Some(70.0));

        // 3. Fall asleep: still (mot=3), steady HR=65, coherent BR=14 (r=0.72) -> Light then Deep!
        //    With 5m onset + 12m Light dwell + 5m Deep confirm + 45m cool ramp, allow 50m to settle into Deep (67F).
        for step in 0..(50 * 12) {
            t += Duration::seconds(5);
            seq += 1;
            let mut i = base_inputs(&cfg, t, "00:10");
            i.present = true;
            i.restlessness_5m = 3.0;
            i.fresh_hr_bpm = Some(65.0 + (step % 2) as f32 * 0.3);
            i.fresh_hr_seq = seq;
            i.fresh_br_rpm = Some(14.0 + (step % 2) as f32 * 0.2);
            i.fresh_br_r = Some(0.72);
            i.fresh_br_seq = seq;
            last = st.step(i);
        }
        assert_eq!(last.phase, Some("deep"));
        assert_eq!(last.target_temp_f, Some(67.0));

        // 4. Advance past 55m latency into phasic REM: breathing loses lock (fresh_br_rpm = None,
        //    fresh_br_r = 0.25!) -> enters REM, but early-night REM ONLY nudges +1.5F (68.5F),
        //    NEVER blasting an 8F spike to 75F in the middle of the first half of the night!
        let mut prev_t = last.target_temp_f.unwrap();
        let mut max_step_jump = 0.0f32;
        for _ in 0..(55 * 12) {
            t += Duration::seconds(5);
            seq += 1;
            let mut i = base_inputs(&cfg, t, "01:30");
            i.present = true;
            i.restlessness_5m = 5.0;
            i.fresh_hr_bpm = Some(72.0);
            i.fresh_hr_seq = seq;
            i.fresh_br_rpm = None; // Irregular phasic REM breathing dropped autocorr lock!
            i.fresh_br_r = Some(0.25);
            i.fresh_br_seq = seq;
            last = st.step(i);
            let cur = last.target_temp_f.unwrap();
            max_step_jump = max_step_jump.max((cur - prev_t).abs());
            prev_t = cur;
        }
        assert_eq!(last.phase, Some("rem"));
        assert_eq!(last.target_temp_f, Some(68.5));
        assert!(max_step_jump <= 0.5, "slew limiter must prevent multi-degree jumps, got {max_step_jump}");

        // 5. Cycle 2: calm steady HR=64, coherent BR=13.5 (r=0.75) -> cycles back to Deep (67F)!
        for step in 0..(35 * 12) {
            t += Duration::seconds(5);
            seq += 1;
            let mut i = base_inputs(&cfg, t, "02:15");
            i.present = true;
            i.restlessness_5m = 2.5;
            i.fresh_hr_bpm = Some(64.0 + (step % 2) as f32 * 0.3);
            i.fresh_hr_seq = seq;
            i.fresh_br_rpm = Some(13.5);
            i.fresh_br_r = Some(0.75);
            i.fresh_br_seq = seq;
            last = st.step(i);
        }
        assert_eq!(last.phase, Some("deep"));
        assert_eq!(last.target_temp_f, Some(67.0));

        // 6. Late morning (7+ hours asleep) in REM -> macro circadian arc has smoothly climbed to late_temp_f (75F)!
        for _ in 0..(320 * 12) {
            t += Duration::seconds(5);
            seq += 1;
            let mut i = base_inputs(&cfg, t, "06:30");
            i.present = true;
            i.restlessness_5m = 5.0;
            i.fresh_hr_bpm = Some(72.0);
            i.fresh_hr_seq = seq;
            i.fresh_br_rpm = None;
            i.fresh_br_r = Some(0.25);
            i.fresh_br_seq = seq;
            last = st.step(i);
        }
        assert_eq!(last.phase, Some("rem"));
        assert_eq!(last.target_temp_f, Some(75.0));

        // 7. Thermal wake dismissal (wake_ended_gen increments) -> session ends and NEVER turns back ON!
        t += Duration::seconds(5);
        let mut i_end = base_inputs(&cfg, t, "08:00");
        i_end.present = true;
        i_end.wake_ended_gen = 1;
        let d_end = st.step(i_end);
        assert!(!d_end.power_on);
        assert!(!st.is_active());

        // 5 seconds later while still in bed, must stay OFF (not resurrect!)
        t += Duration::seconds(5);
        let mut i_after = base_inputs(&cfg, t, "08:00");
        i_after.present = true;
        i_after.wake_ended_gen = 1;
        let d_after = st.step(i_after);
        assert!(!d_after.power_on);
    }

    #[test]
    fn evening_lounging_is_ignored_and_pre_sleep_empty_timeout_survives_restart() {
        let cfg = test_cfg(); // prep_time 22:00 -> entry window opens at 21:00
        let mut st = AdaptiveSideState::default();
        let t0 = Utc::now();

        // 1. Lounging at 19:30 for 20 minutes (well before 21:00 window) -> must stay OFF!
        for m in 0..=20 {
            let mut i = base_inputs(&cfg, t0 + Duration::minutes(m), "19:30");
            i.present = true;
            assert!(!st.step(i).power_on);
        }
        // Leave bed at 19:51
        assert!(!st.step(base_inputs(&cfg, t0 + Duration::minutes(21), "19:51")).power_on);

        // 2. Brief 2-minute sit-down inside the 21:00 window -> dwell prevents false start!
        let t_win = t0 + Duration::minutes(95);
        for m in 0..=2 {
            let mut i = base_inputs(&cfg, t_win + Duration::minutes(m), "21:05");
            i.present = true;
            assert!(!st.step(i).power_on);
        }
        // Leave before 3m dwell completes -> dwell resets cleanly
        assert!(!st.step(base_inputs(&cfg, t_win + Duration::minutes(3), "21:08")).power_on);

        // 3. Sustained 3m+ stay at 21:10 -> engages cleanly
        let t_stay = t_win + Duration::minutes(5);
        let mut i_s0 = base_inputs(&cfg, t_stay, "21:10");
        i_s0.present = true;
        assert!(!st.step(i_s0).power_on);
        let mut i_s1 = base_inputs(&cfg, t_stay + Duration::minutes(3), "21:13");
        i_s1.present = true;
        let d_on = st.step(i_s1);
        assert!(d_on.power_on);
        assert_eq!(d_on.phase, Some("awake"));

        // 4. Leave bed at 21:14, then restart daemon at 21:24 -> checkpoint preserves empty_since
        //    so pre-sleep empty timeout still fires at 21:29 (15m total empty, not reset!)
        assert!(!st.step(base_inputs(&cfg, t_stay + Duration::minutes(4), "21:14")).power_off);
        let cp = st.checkpoint().expect("expected checkpoint");
        let mut restored = AdaptiveSideState::from_checkpoint(Some(cp), t_stay + Duration::minutes(14));
        assert!(!restored.step(base_inputs(&cfg, t_stay + Duration::minutes(14), "21:24")).power_off);
        assert!(restored.step(base_inputs(&cfg, t_stay + Duration::minutes(20), "21:30")).power_off);

        // 5. Real bedtime at 21:45 (3m dwell) -> must engage cleanly (NOT locked out for 2h!)
        let t_real = t_stay + Duration::minutes(35);
        let mut i_r0 = base_inputs(&cfg, t_real, "21:45");
        i_r0.present = true;
        assert!(!restored.step(i_r0).power_on);
        let mut i_r1 = base_inputs(&cfg, t_real + Duration::minutes(3), "21:48");
        i_r1.present = true;
        let d4 = restored.step(i_r1);
        assert!(d4.power_on);
        assert_eq!(d4.phase, Some("awake"));
    }

    #[test]
    fn external_ml_nudge_is_clamped_and_prep_times_out() {
        let cfg = test_cfg();
        let mut st = AdaptiveSideState::default();
        let t0 = Utc::now();

        let d1 = st.step(base_inputs(&cfg, t0, "22:00"));
        assert!(d1.power_on);

        // Enter bed at 22:02 (3m dwell) so 22:05 anchors `awake`, then external ML nudge requesting
        // -9F gets hard-clamped to -4F once onset is confirmed (5m):
        // First non-Awake tick starts confirmation without latching sleep_onset_at.
        let mut i_dwell = base_inputs(&cfg, t0 + Duration::minutes(2), "22:02");
        i_dwell.present = true;
        assert_eq!(st.step(i_dwell).phase, Some("prep"));
        let mut i_ml0 = base_inputs(&cfg, t0 + Duration::minutes(5), "22:05");
        i_ml0.present = true;
        i_ml0.external_stage = Some(SleepStage::Deep);
        i_ml0.external_offset_f = -9.0;
        i_ml0.external_reason = Some("learned -4.0°");
        let d_ml0 = st.step(i_ml0);
        assert_eq!(d_ml0.phase, Some("awake"));
        assert!(st.sleep_onset_at.is_none());

        // Confirm after ONSET_CONFIRM_MINS (5m): Deep latches with -4F clamp (70 - 1 - 4 = 65F),
        // slewing smoothly from 66F at 5F/hr (65.5F after 5m, reaching 65.0F after 15m).
        let mut i_ml = base_inputs(&cfg, t0 + Duration::minutes(10), "22:10");
        i_ml.present = true;
        i_ml.external_stage = Some(SleepStage::Deep);
        i_ml.external_offset_f = -9.0;
        i_ml.external_reason = Some("learned -4.0°");
        let d_ml = st.step(i_ml);
        assert_eq!(d_ml.phase, Some("deep"));
        assert_eq!(d_ml.target_temp_f, Some(65.5));

        let mut i_ml2 = base_inputs(&cfg, t0 + Duration::minutes(20), "22:20");
        i_ml2.present = true;
        i_ml2.external_stage = Some(SleepStage::Deep);
        i_ml2.external_offset_f = -9.0;
        i_ml2.external_reason = Some("learned -4.0°");
        let d_ml2 = st.step(i_ml2);
        assert_eq!(d_ml2.phase, Some("deep"));
        assert_eq!(d_ml2.target_temp_f, Some(65.0));

        // Fresh state: prep timeout if nobody ever gets into bed
        let mut st2 = AdaptiveSideState::default();
        assert!(st2.step(base_inputs(&cfg, t0, "22:00")).power_on);
        assert!(st2.step(base_inputs(&cfg, t0 + Duration::minutes(121), "00:01")).power_off);
    }

    #[test]
    fn preserves_midnight_manual_trim_across_stages_and_survives_post_6am_restart() {
        let cfg = test_cfg();
        let mut st = AdaptiveSideState::default();
        let t0 = Utc::now();

        // Enter bed at 23:00 (after 3m dwell), confirm sleep onset at 23:05 (5m external confirm),
        // and let macro arc cool into Deep trough (67F at +45m asleep = 23:50).
        let mut i0 = base_inputs(&cfg, t0 - Duration::minutes(3), "22:57");
        i0.present = true;
        let _ = st.step(i0);
        let mut i1 = base_inputs(&cfg, t0, "23:00");
        i1.present = true;
        i1.external_stage = Some(SleepStage::Deep);
        let _ = st.step(i1);
        let mut i_confirm = base_inputs(&cfg, t0 + Duration::minutes(5), "23:05");
        i_confirm.present = true;
        i_confirm.external_stage = Some(SleepStage::Deep);
        let _ = st.step(i_confirm);
        let mut i_deep = base_inputs(&cfg, t0 + Duration::minutes(50), "23:50");
        i_deep.present = true;
        i_deep.external_stage = Some(SleepStage::Deep);
        let d1 = st.step(i_deep);
        assert_eq!(d1.target_temp_f, Some(67.0));

        // Sleeper double-taps -2F in the middle of the night -> IMMEDIATELY drops to 65F (manual taps bypass slew!)
        let mut i_tap = base_inputs(&cfg, t0 + Duration::minutes(51), "23:51");
        i_tap.present = true;
        i_tap.external_stage = Some(SleepStage::Deep);
        i_tap.manual_delta_f = -2.0;
        let d_tap = st.step(i_tap);
        assert_eq!(d_tap.target_temp_f, Some(65.0));
        assert!(d_tap.reason.as_deref().unwrap_or("").contains("trim −2°"));

        // Daemon restarts at 06:15 AM (outside 19:00..05:59 entry window!) -> checkpoint restores cleanly!
        let cp = st.checkpoint().expect("expected checkpoint");
        let t_restart = t0 + Duration::minutes(435);
        let mut restored = AdaptiveSideState::from_checkpoint(Some(cp), t_restart);
        assert!(restored.is_active());
        assert_eq!(restored.manual_trim_f, -2.0);

        // Glide into late morning REM (base 75F) after restart preserves the -2F manual trim -> 73F!
        let mut d_rem = d_tap;
        for step in 0..=120 {
            let mut i_rem = base_inputs(&cfg, t_restart + Duration::minutes(step), "06:15");
            i_rem.present = true;
            i_rem.external_stage = Some(SleepStage::Rem);
            d_rem = restored.step(i_rem);
        }
        assert_eq!(d_rem.phase, Some("rem"));
        assert_eq!(d_rem.target_temp_f, Some(73.0));

        // Morning bed exit for 21m still triggers morning auto-off after restart!
        let t_exit = t_restart + Duration::minutes(125);
        let _ = restored.step(base_inputs(&cfg, t_exit, "08:20"));
        let d_off = restored.step(base_inputs(&cfg, t_exit + Duration::minutes(21), "08:41"));
        assert!(d_off.power_off);
    }

    #[test]
    fn early_prep_lead_starts_on_time_extends_timeout_and_respects_manual_off() {
        let cfg = test_cfg(); // prep_time 22:00, timeout 120m
        let mut st = AdaptiveSideState::default();
        let t0 = Utc::now();

        // 21:39 is outside 20m lead window
        let mut i_before = base_inputs(&cfg, t0, "21:39");
        i_before.prep_lead_mins = 20;
        i_before.prep_lead_reason = Some("20m stagger");
        assert!(!st.step(i_before).power_on);

        // 21:40 starts prep early and tags the reason
        let mut i_start = base_inputs(&cfg, t0 + Duration::minutes(1), "21:40");
        i_start.prep_lead_mins = 20;
        i_start.prep_lead_reason = Some("20m stagger");
        let d_start = st.step(i_start);
        assert!(d_start.power_on);
        assert_eq!(d_start.phase, Some("prep"));
        assert!(d_start.reason.as_deref().unwrap_or("").contains("20m stagger"));

        // Timeout is extended by lead (120 + 20 = 140m), so 130m later is still prepping!
        let mut i_hold = base_inputs(&cfg, t0 + Duration::minutes(131), "23:50");
        i_hold.prep_lead_mins = 20;
        assert!(st.step(i_hold).power_on);

        // Manual power off during early window must NOT re-trigger prep 5s later!
        let mut st2 = AdaptiveSideState::default();
        let mut i2 = base_inputs(&cfg, t0, "21:40");
        i2.prep_lead_mins = 20;
        assert!(st2.step(i2).power_on);
        let mut i_off = base_inputs(&cfg, t0 + Duration::minutes(2), "21:42");
        i_off.prep_lead_mins = 20;
        i_off.manual_off_at = Some(t0 + Duration::minutes(2));
        let d_off = st2.step(i_off);
        assert!(!d_off.power_on);
        let mut i_after = base_inputs(&cfg, t0 + Duration::minutes(5), "21:45");
        i_after.prep_lead_mins = 20;
        i_after.manual_off_at = Some(t0 + Duration::minutes(2));
        assert!(!st2.step(i_after).power_on);
    }

    #[test]
    fn night2_stage_pingpong_stays_smooth_and_never_spikes_heat_in_first_half() {
        let cfg = test_cfg(); // entry=70, deep=67, late=75
        let mut st = AdaptiveSideState::default();
        let t0 = Utc::now();

        // Enter bed at 00:30 (after 3m dwell during active prep) and fall asleep via external stage
        let _ = st.step(base_inputs(&cfg, t0 - Duration::minutes(30), "22:00"));
        let mut i_dwell = base_inputs(&cfg, t0 - Duration::minutes(3), "00:27");
        i_dwell.present = true;
        assert_eq!(st.step(i_dwell).phase, Some("prep"));
        let mut last_t = 70.0f32;
        let mut max_first_half_f = 0.0f32;
        let mut max_15m_swing_f = 0.0f32;

        // Replay 7.5 hours of aggressive 15-minute REM/Deep/Awake ping-pong at 1-minute steps
        let stages = [
            SleepStage::Light,
            SleepStage::Rem,
            SleepStage::Deep,
            SleepStage::Awake,
            SleepStage::Deep,
            SleepStage::Rem,
        ];
        for min in 0..450 {
            let t = t0 + Duration::minutes(min);
            let mut i = base_inputs(&cfg, t, "03:00");
            i.present = true;
            i.external_stage = Some(stages[(min / 15) as usize % stages.len()]);
            let d = st.step(i);
            let cur = d.target_temp_f.expect("active target");
            if (45..=240).contains(&min) {
                max_first_half_f = max_first_half_f.max(cur);
            }
            if min > 0 && min % 15 == 0 {
                max_15m_swing_f = max_15m_swing_f.max((cur - last_t).abs());
                last_t = cur;
            } else if min == 0 {
                last_t = cur;
            }
        }

        // First half (0:45..4:00 asleep) MUST stay in the cool trough (<= deep + 1.5F = 68.5F)
        // instead of blasting 75F REM heat spikes!
        assert!(
            max_first_half_f <= 68.5,
            "first-half target spiked too high: {max_first_half_f}F"
        );
        // Slew limiter (5 F/hr = 1.25 F per 15m) guarantees <= 1.5 F swing per 15m bucket!
        assert!(
            max_15m_swing_f <= 1.5,
            "15m target swing exceeded Pod 4 tracking rate: {max_15m_swing_f}F"
        );
        // By hour 7.5 (min 449), macro arc has glided smoothly up near late_temp_f (75F)
        let final_t = last_t;
        assert!(
            (73.5..=75.0).contains(&final_t),
            "expected smooth late-morning climb near 75F, got {final_t}F"
        );
    }

    #[test]
    fn oncall_page_at_3am_turns_off_while_away_and_resumes_on_return() {
        let cfg = test_cfg(); // prep_time=22:00, min_sleep=180m, empty_off=20m
        let mut st = AdaptiveSideState::default();
        let t0 = Utc::now();

        // Enter bed at 23:00 (after 3m dwell during active prep) and sleep 3.5h until 02:30 AM
        let _ = st.step(base_inputs(&cfg, t0 - Duration::minutes(60), "22:00"));
        let mut i_dwell = base_inputs(&cfg, t0 - Duration::minutes(3), "22:57");
        i_dwell.present = true;
        assert_eq!(st.step(i_dwell).phase, Some("prep"));
        let mut i_in = base_inputs(&cfg, t0, "23:00");
        i_in.present = true;
        i_in.external_stage = Some(SleepStage::Deep);
        assert!(st.step(i_in).power_on);

        // 02:30 AM on-call page -> leave bed for 45 minutes
        let t_page = t0 + Duration::minutes(210);
        assert!(!st.step(base_inputs(&cfg, t_page, "02:30")).power_off);
        // After 20m empty (02:50 AM), bed turns OFF to save power while away
        let d_off = st.step(base_inputs(&cfg, t_page + Duration::minutes(20), "02:50"));
        assert!(d_off.power_off);
        assert!(!st.is_active());

        // 03:15 AM incident mitigated -> crawl back into bed; after 3m dwell (03:18 AM)
        // Adaptive MUST auto-resume instead of staying locked out for 2 hours!
        let t_back = t_page + Duration::minutes(45);
        let mut i_b0 = base_inputs(&cfg, t_back, "03:15");
        i_b0.present = true;
        assert!(!st.step(i_b0).power_on);
        let mut i_b1 = base_inputs(&cfg, t_back + Duration::minutes(3), "03:18");
        i_b1.present = true;
        let d_resume = st.step(i_b1);
        assert!(d_resume.power_on);
        assert_eq!(d_resume.phase, Some("awake"));
        assert_eq!(d_resume.target_temp_f, Some(70.0));
    }

    #[test]
    fn external_stage_confirms_onset_and_enforces_antithrash_dwell() {
        let cfg = test_cfg();
        let mut st = AdaptiveSideState::default();
        let t0 = Utc::now();

        let _ = st.step(base_inputs(&cfg, t0 - Duration::minutes(10), "22:00"));
        let mut i_dwell = base_inputs(&cfg, t0 - Duration::minutes(3), "22:07");
        i_dwell.present = true;
        assert_eq!(st.step(i_dwell).phase, Some("prep"));

        // Single early Light nudge while reading in bed must NOT latch sleep_onset_at.
        let mut i = base_inputs(&cfg, t0, "22:10");
        i.present = true;
        i.external_stage = Some(SleepStage::Light);
        let d0 = st.step(i);
        assert_eq!(d0.phase, Some("awake"));
        assert!(st.sleep_onset_at.is_none());

        // An Awake tick at +3m resets the onset confirmation timer.
        let mut i_wake = base_inputs(&cfg, t0 + Duration::minutes(3), "22:13");
        i_wake.present = true;
        i_wake.external_stage = Some(SleepStage::Awake);
        let _ = st.step(i_wake);
        assert!(st.candidate_stage.is_none());
        assert!(st.sleep_onset_at.is_none());

        // Sustained non-Awake (Light -> Deep) over 5m latches onset cleanly without restarting timer.
        let mut i_s0 = base_inputs(&cfg, t0 + Duration::minutes(4), "22:14");
        i_s0.present = true;
        i_s0.external_stage = Some(SleepStage::Light);
        let _ = st.step(i_s0);
        assert!(st.sleep_onset_at.is_none());

        let mut i_s1 = base_inputs(&cfg, t0 + Duration::minutes(7), "22:17");
        i_s1.present = true;
        i_s1.external_stage = Some(SleepStage::Deep);
        let _ = st.step(i_s1);
        assert!(st.sleep_onset_at.is_none());

        let mut i_s2 = base_inputs(&cfg, t0 + Duration::minutes(9), "22:19");
        i_s2.present = true;
        i_s2.external_stage = Some(SleepStage::Deep);
        let d_onset = st.step(i_s2);
        assert_eq!(st.sleep_onset_at, Some(t0 + Duration::minutes(9)));
        assert_eq!(d_onset.phase, Some("deep"));

        // Rapid external flip to REM at +1m and +2m is held off by the 3m anti-thrash dwell.
        let mut i_f1 = base_inputs(&cfg, t0 + Duration::minutes(10), "22:20");
        i_f1.present = true;
        i_f1.external_stage = Some(SleepStage::Rem);
        assert_eq!(st.step(i_f1).phase, Some("deep"));

        let mut i_f2 = base_inputs(&cfg, t0 + Duration::minutes(11), "22:21");
        i_f2.present = true;
        i_f2.external_stage = Some(SleepStage::Rem);
        assert_eq!(st.step(i_f2).phase, Some("deep"));

        // At +3m (no 25m heuristic double-lag!), external REM transitions cleanly.
        let mut i_f3 = base_inputs(&cfg, t0 + Duration::minutes(12), "22:22");
        i_f3.present = true;
        i_f3.external_stage = Some(SleepStage::Rem);
        assert_eq!(st.step(i_f3).phase, Some("rem"));
    }

    #[test]
    fn manual_power_on_in_bedtime_window_engages_adaptive_and_dwell_shows_countdown() {
        let cfg = test_cfg(); // prep_time=22:00 -> entry window [21:00, 06:00)
        let t0 = Utc::now();

        // 1. Climb in at 23:15 with bed OFF -> shows dwell countdown instead of blank silence
        let mut st = AdaptiveSideState::default();
        let mut i0 = base_inputs(&cfg, t0, "23:15");
        i0.present = true;
        let d0 = st.step(i0);
        assert!(!d0.power_on);
        assert_eq!(d0.reason.as_deref(), Some("Starting adaptive in ~3m…"));

        let mut i1 = base_inputs(&cfg, t0 + Duration::seconds(90), "23:16");
        i1.present = true;
        let d1 = st.step(i1);
        assert!(!d1.power_on);
        assert_eq!(d1.reason.as_deref(), Some("Starting adaptive in ~2m…"));

        // 2. Manual power-on while empty inside bedtime window (23:04) immediately enters prep
        let mut st2 = AdaptiveSideState::default();
        let mut i_on = base_inputs(&cfg, t0, "23:04");
        i_on.is_on = true;
        let d_prep = st2.step(i_on);
        assert!(d_prep.power_on);
        assert_eq!(d_prep.phase, Some("prep"));

        // 3. Manual power-on while ALREADY in bed inside bedtime window immediately powers on in
        //    `prep` and promotes to `awake` after 3m of sustained presence!
        let mut st3 = AdaptiveSideState::default();
        let mut i_both = base_inputs(&cfg, t0, "23:04");
        i_both.is_on = true;
        i_both.present = true;
        let d_prep2 = st3.step(i_both);
        assert!(d_prep2.power_on);
        assert_eq!(d_prep2.phase, Some("prep"));
        let mut i_both_3m = base_inputs(&cfg, t0 + Duration::minutes(3), "23:07");
        i_both_3m.is_on = true;
        i_both_3m.present = true;
        let d_awake = st3.step(i_both_3m);
        assert!(d_awake.power_on);
        assert_eq!(d_awake.phase, Some("awake"));

        // 4. Manual power-on outside bedtime window (14:00 afternoon nap) does NOT hijack adaptive
        let mut st4 = AdaptiveSideState::default();
        let mut i_day = base_inputs(&cfg, t0, "14:00");
        i_day.is_on = true;
        i_day.present = true;
        let d_day = st4.step(i_day);
        assert!(!d_day.power_on);
        assert_eq!(d_day.phase, None);
    }

    #[test]
    fn prep_ignores_brief_presence_blip_and_falls_back_on_pre_sleep_exit() {
        let cfg = test_cfg(); // prep_time=22:00, timeout=120m
        let mut st = AdaptiveSideState::default();
        let t0 = Utc::now();

        // 1. Prep starts 10m early at 21:50 due to warm room.
        let mut i_start = base_inputs(&cfg, t0, "21:50");
        i_start.prep_lead_mins = 10;
        i_start.prep_lead_reason = Some("10m early · warm room");
        assert_eq!(st.step(i_start).phase, Some("prep"));

        // 2. Brief 20s presence blip at 21:50:10..21:50:30 must NOT leave prep or arm 15m auto-off!
        let mut i_blip = base_inputs(&cfg, t0 + Duration::seconds(10), "21:50");
        i_blip.present = true;
        i_blip.prep_lead_mins = 10;
        assert_eq!(st.step(i_blip).phase, Some("prep"));
        let mut i_empty = base_inputs(&cfg, t0 + Duration::seconds(30), "21:50");
        i_empty.prep_lead_mins = 10;
        assert_eq!(st.step(i_empty).phase, Some("prep"));

        // 16m later at 22:06 (past prep_time and past PRE_SLEEP_EMPTY_OFF_MINS), still in prep!
        let mut i_2206 = base_inputs(&cfg, t0 + Duration::minutes(16), "22:06");
        i_2206.prep_lead_mins = 10;
        let d_2206 = st.step(i_2206);
        assert!(d_2206.power_on);
        assert!(!d_2206.power_off);
        assert_eq!(d_2206.phase, Some("prep"));

        // 3. Sustained 4m sit-down at 22:10..22:14 promotes to `awake`, then leaving for 15m
        //    before sleep onset falls back to `prep` (instead of shutting off!) while prep window is open.
        let mut i_in0 = base_inputs(&cfg, t0 + Duration::minutes(20), "22:10");
        i_in0.present = true;
        i_in0.prep_lead_mins = 10;
        assert_eq!(st.step(i_in0).phase, Some("prep"));
        let mut i_in3 = base_inputs(&cfg, t0 + Duration::minutes(23), "22:13");
        i_in3.present = true;
        i_in3.prep_lead_mins = 10;
        assert_eq!(st.step(i_in3).phase, Some("awake"));

        // Leave at 22:14, stay empty 15m until 22:29 -> falls back to `prep`, stays ON!
        let mut i_out0 = base_inputs(&cfg, t0 + Duration::minutes(24), "22:14");
        i_out0.prep_lead_mins = 10;
        assert_eq!(st.step(i_out0).phase, Some("awake"));
        let mut i_out15 = base_inputs(&cfg, t0 + Duration::minutes(39), "22:29");
        i_out15.prep_lead_mins = 10;
        let d_back = st.step(i_out15);
        assert!(d_back.power_on);
        assert!(!d_back.power_off);
        assert_eq!(d_back.phase, Some("prep"));

        // 4. Original prep timeout (120m + 10m lead = 130m from 21:50 -> 00:00) still turns off cleanly.
        let mut i_timeout = base_inputs(&cfg, t0 + Duration::minutes(130), "00:00");
        i_timeout.prep_lead_mins = 10;
        let d_timeout = st.step(i_timeout);
        assert!(d_timeout.power_off);
        assert!(!st.is_active());
    }
}
