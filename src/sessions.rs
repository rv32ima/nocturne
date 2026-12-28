//! Low-wear one-write nightly sleep session accumulator & JSON summary store.
//!
//! Accumulates per-side vitals and target-temperature traces strictly in RAM all night and
//! flushes a single ~1 KB atomic JSON file to `<sessions_dir>/YYYY-MM-DD-{side}.json` once
//! morning exit completes (empty bed >= 15 min after >= 45 min in bed), avoiding continuous
//! eMMC flash wear on the Pod 4.
//!
//! SPDX-License-Identifier: GPL-3.0-only

use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};

use crate::config::Side;

const MIN_SESSION_MINUTES: i64 = 45;
const EXIT_FLUSH_MINUTES: i64 = 15;
const TRACE_INTERVAL_SECS: i64 = 15 * 60;
const MAX_TRACE_POINTS: usize = 64;
const MAX_STORED_SESSIONS: usize = 90;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionTracePoint {
    pub t: String,
    pub target_f: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub water_f: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hr_bpm: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub br_rpm: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub motion: Option<f32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SleepScorePart {
    pub score: u8,
    pub max: u8,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SleepScore {
    pub total: u8,
    /// `"great"` (>= 85), `"good"` (70..=84), or `"fair"` (< 70).
    pub tier: String,
    pub label: String,
    pub duration: SleepScorePart,
    pub stillness: SleepScorePart,
    pub stages: SleepScorePart,
    pub recovery: SleepScorePart,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ThermalDiagnostic {
    /// `"warm_room"`, `"heatsink"`, `"condensation"`, or `"headroom"`.
    pub kind: String,
    pub message: String,
    pub avg_water_f: f32,
    pub avg_target_f: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ambient_avg_f: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heatsink_max_c: Option<f32>,
    pub missed_pct: u8,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SleepSessionSummary {
    pub date: String,
    pub side: Side,
    pub name: String,
    pub started_at: DateTime<Utc>,
    pub ended_at: DateTime<Utc>,
    pub duration_minutes: u32,
    pub in_bed_minutes: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hr_avg_bpm: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hr_min_bpm: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hr_max_bpm: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hrv_avg_ms: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub breathing_avg_rpm: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub motion_avg: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ambient_avg_f: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ambient_rh_avg: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heatsink_max_c: Option<f32>,
    pub schedule_mode: String,
    #[serde(default)]
    pub trace: Vec<SessionTracePoint>,
    /// Deterministic 0-100 sleep score computed on read against per-side history
    /// (never persisted to disk so formula tweaks apply retroactively with zero eMMC writes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sleep_score: Option<SleepScore>,
    /// Computed on read when cooling intervals persistently missed target temperature.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thermal_diagnostic: Option<ThermalDiagnostic>,
}

#[derive(Debug, Clone, Copy)]
pub struct SessionSample<'a> {
    pub now_utc: DateTime<Utc>,
    pub local_tz: Tz,
    pub side: Side,
    pub name: &'a str,
    pub present: bool,
    pub heart_rate_bpm: Option<f32>,
    pub hrv_rmssd_ms: Option<f32>,
    pub breathing_rate_rpm: Option<f32>,
    pub motion_index: Option<f32>,
    pub target_temp_f: f32,
    pub water_temp_f: Option<f32>,
    pub ambient_temp_f: Option<f32>,
    pub ambient_humidity_pct: Option<f32>,
    pub heatsink_c: Option<f32>,
    pub adaptive_phase: Option<&'a str>,
    pub schedule_mode: &'a str,
}

#[derive(Debug, Clone, Default)]
pub struct SessionAccumulator {
    active: Option<ActiveSession>,
}

#[derive(Debug, Clone)]
struct ActiveSession {
    side: Side,
    name: String,
    schedule_mode: String,
    local_date: String,
    started_at: DateTime<Utc>,
    last_present_at: DateTime<Utc>,
    last_sample_at: DateTime<Utc>,
    in_bed_secs: i64,
    empty_since: Option<DateTime<Utc>>,
    hr_sum: f64,
    hr_count: u32,
    hr_min: f32,
    hr_max: f32,
    hrv_sum: f64,
    hrv_count: u32,
    br_sum: f64,
    br_count: u32,
    motion_sum: f64,
    motion_count: u32,
    ambient_f_sum: f64,
    ambient_f_count: u32,
    ambient_rh_sum: f64,
    ambient_rh_count: u32,
    heatsink_max_c: f32,
    heatsink_count: u32,
    trace_hr_sum: f64,
    trace_hr_count: u32,
    trace_br_sum: f64,
    trace_br_count: u32,
    trace_motion_sum: f64,
    trace_motion_count: u32,
    last_trace_at: Option<DateTime<Utc>>,
    trace: Vec<SessionTracePoint>,
}

impl SessionAccumulator {
    /// Feed a periodic sample (e.g. every 5–30s). Returns `Some(summary)` exactly once when a
    /// qualifying night (>= 45m in bed) finishes after >= 15m of empty bed.
    pub fn update(&mut self, s: SessionSample<'_>) -> Option<SleepSessionSummary> {
        if s.present {
            let sess = self.active.get_or_insert_with(|| {
                let local = s.now_utc.with_timezone(&s.local_tz);
                ActiveSession {
                    side: s.side,
                    name: s.name.to_string(),
                    schedule_mode: s.schedule_mode.to_string(),
                    local_date: local.format("%Y-%m-%d").to_string(),
                    started_at: s.now_utc,
                    last_present_at: s.now_utc,
                    last_sample_at: s.now_utc,
                    in_bed_secs: 0,
                    empty_since: None,
                    hr_sum: 0.0,
                    hr_count: 0,
                    hr_min: f32::INFINITY,
                    hr_max: f32::NEG_INFINITY,
                    hrv_sum: 0.0,
                    hrv_count: 0,
                    br_sum: 0.0,
                    br_count: 0,
                    motion_sum: 0.0,
                    motion_count: 0,
                    ambient_f_sum: 0.0,
                    ambient_f_count: 0,
                    ambient_rh_sum: 0.0,
                    ambient_rh_count: 0,
                    heatsink_max_c: f32::NEG_INFINITY,
                    heatsink_count: 0,
                    trace_hr_sum: 0.0,
                    trace_hr_count: 0,
                    trace_br_sum: 0.0,
                    trace_br_count: 0,
                    trace_motion_sum: 0.0,
                    trace_motion_count: 0,
                    last_trace_at: None,
                    trace: Vec::new(),
                }
            });

            let dt = (s.now_utc - sess.last_sample_at).num_seconds().clamp(0, 120);
            if sess.empty_since.is_none() {
                sess.in_bed_secs += dt;
            }
            sess.last_sample_at = s.now_utc;
            sess.last_present_at = s.now_utc;
            sess.empty_since = None;
            sess.name = s.name.to_string();
            sess.schedule_mode = s.schedule_mode.to_string();

            if let Some(hr) = s.heart_rate_bpm {
                if (35.0..=150.0).contains(&hr) {
                    sess.hr_sum += f64::from(hr);
                    sess.hr_count += 1;
                    sess.hr_min = sess.hr_min.min(hr);
                    sess.hr_max = sess.hr_max.max(hr);
                    sess.trace_hr_sum += f64::from(hr);
                    sess.trace_hr_count += 1;
                }
            }
            if let Some(hrv) = s.hrv_rmssd_ms {
                if (5.0..=250.0).contains(&hrv) {
                    sess.hrv_sum += f64::from(hrv);
                    sess.hrv_count += 1;
                }
            }
            if let Some(br) = s.breathing_rate_rpm {
                if (6.0..=32.0).contains(&br) {
                    sess.br_sum += f64::from(br);
                    sess.br_count += 1;
                    sess.trace_br_sum += f64::from(br);
                    sess.trace_br_count += 1;
                }
            }
            if let Some(mot) = s.motion_index {
                sess.motion_sum += f64::from(mot);
                sess.motion_count += 1;
                sess.trace_motion_sum += f64::from(mot);
                sess.trace_motion_count += 1;
            }
            if let Some(amb) = s.ambient_temp_f {
                if (40.0..=110.0).contains(&amb) {
                    sess.ambient_f_sum += f64::from(amb);
                    sess.ambient_f_count += 1;
                }
            }
            if let Some(rh) = s.ambient_humidity_pct {
                if (5.0..=100.0).contains(&rh) {
                    sess.ambient_rh_sum += f64::from(rh);
                    sess.ambient_rh_count += 1;
                }
            }
            if let Some(hs) = s.heatsink_c {
                if (5.0..=90.0).contains(&hs) {
                    sess.heatsink_max_c = sess.heatsink_max_c.max(hs);
                    sess.heatsink_count += 1;
                }
            }

            let trace_due = sess
                .last_trace_at
                .map(|t| (s.now_utc - t).num_seconds() >= TRACE_INTERVAL_SECS)
                .unwrap_or(true);
            if trace_due && sess.trace.len() < MAX_TRACE_POINTS {
                let local = s.now_utc.with_timezone(&s.local_tz);
                let round1 = |v: f64| ((v * 10.0).round() / 10.0) as f32;
                let hr_bpm = (sess.trace_hr_count > 0)
                    .then(|| round1(sess.trace_hr_sum / f64::from(sess.trace_hr_count)));
                let br_rpm = (sess.trace_br_count > 0)
                    .then(|| round1(sess.trace_br_sum / f64::from(sess.trace_br_count)));
                let motion = (sess.trace_motion_count > 0)
                    .then(|| round1(sess.trace_motion_sum / f64::from(sess.trace_motion_count)));
                sess.trace.push(SessionTracePoint {
                    t: local.format("%H:%M").to_string(),
                    target_f: (s.target_temp_f * 10.0).round() / 10.0,
                    water_f: s.water_temp_f.map(|w| (w * 10.0).round() / 10.0),
                    phase: s.adaptive_phase.map(|p| p.to_string()),
                    hr_bpm,
                    br_rpm,
                    motion,
                });
                sess.trace_hr_sum = 0.0;
                sess.trace_hr_count = 0;
                sess.trace_br_sum = 0.0;
                sess.trace_br_count = 0;
                sess.trace_motion_sum = 0.0;
                sess.trace_motion_count = 0;
                sess.last_trace_at = Some(s.now_utc);
            }
            return None;
        }

        // Not present: track empty duration and flush once EXIT_FLUSH_MINUTES elapses.
        let sess = self.active.as_mut()?;
        sess.last_sample_at = s.now_utc;
        let empty_since = *sess.empty_since.get_or_insert(s.now_utc);
        if s.now_utc - empty_since >= Duration::minutes(EXIT_FLUSH_MINUTES) {
            let finished = self.active.take()?;
            return finish_session(finished);
        }
        None
    }

    /// Flush an in-progress session on graceful daemon shutdown if it already qualifies.
    #[allow(dead_code)]
    pub fn flush_if_qualifying(&mut self) -> Option<SleepSessionSummary> {
        let finished = self.active.take()?;
        finish_session(finished)
    }
}

fn finish_session(sess: ActiveSession) -> Option<SleepSessionSummary> {
    let in_bed_min = sess.in_bed_secs / 60;
    if in_bed_min < MIN_SESSION_MINUTES {
        return None;
    }
    let duration_min = (sess.last_present_at - sess.started_at)
        .num_minutes()
        .max(in_bed_min) as u32;
    let round1 = |v: f64| ((v * 10.0).round() / 10.0) as f32;
    Some(SleepSessionSummary {
        date: sess.local_date,
        side: sess.side,
        name: sess.name,
        started_at: sess.started_at,
        ended_at: sess.last_present_at,
        duration_minutes: duration_min,
        in_bed_minutes: in_bed_min as u32,
        hr_avg_bpm: (sess.hr_count > 0).then(|| round1(sess.hr_sum / f64::from(sess.hr_count))),
        hr_min_bpm: (sess.hr_count > 0).then(|| (sess.hr_min * 10.0).round() / 10.0),
        hr_max_bpm: (sess.hr_count > 0).then(|| (sess.hr_max * 10.0).round() / 10.0),
        hrv_avg_ms: (sess.hrv_count > 0).then(|| round1(sess.hrv_sum / f64::from(sess.hrv_count))),
        breathing_avg_rpm: (sess.br_count > 0)
            .then(|| round1(sess.br_sum / f64::from(sess.br_count))),
        motion_avg: (sess.motion_count > 0)
            .then(|| round1(sess.motion_sum / f64::from(sess.motion_count))),
        ambient_avg_f: (sess.ambient_f_count > 0)
            .then(|| round1(sess.ambient_f_sum / f64::from(sess.ambient_f_count))),
        ambient_rh_avg: (sess.ambient_rh_count > 0)
            .then(|| round1(sess.ambient_rh_sum / f64::from(sess.ambient_rh_count))),
        heatsink_max_c: (sess.heatsink_count > 0)
            .then(|| (sess.heatsink_max_c * 10.0).round() / 10.0),
        schedule_mode: sess.schedule_mode,
        trace: sess.trace,
        sleep_score: None,
        thermal_diagnostic: None,
    })
}

pub fn sessions_dir_for(state_path: &Path) -> PathBuf {
    state_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .join("sessions")
}

pub fn save_session_atomic(dir: &Path, summary: &SleepSessionSummary) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let base = format!("{}-{}", summary.date, summary.side.as_str());
    let mut path = dir.join(format!("{base}.json"));
    if path.exists() {
        for n in 2..=20 {
            let cand = dir.join(format!("{base}-{n}.json"));
            if !cand.exists() {
                path = cand;
                break;
            }
        }
    }
    let body = serde_json::to_string_pretty(summary).map_err(std::io::Error::other)?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, &path)?;
    prune_old_sessions(dir);
    Ok(path)
}

fn prune_old_sessions(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
        .collect();
    if files.len() <= MAX_STORED_SESSIONS {
        return;
    }
    files.sort();
    let drop_n = files.len() - MAX_STORED_SESSIONS;
    for old in files.into_iter().take(drop_n) {
        let _ = std::fs::remove_file(old);
    }
}

const BASELINE_MIN_MINUTES: u32 = 180;

#[derive(Debug, Clone, Default)]
struct SideBaseline {
    hr_median: Option<f64>,
    hrv_median: Option<f64>,
}

fn median(mut vals: Vec<f64>) -> Option<f64> {
    if vals.len() < 2 {
        return None;
    }
    vals.sort_by(|a, b| a.total_cmp(b));
    let mid = vals.len() / 2;
    if vals.len() % 2 == 1 {
        Some(vals[mid])
    } else {
        Some((vals[mid - 1] + vals[mid]) * 0.5)
    }
}

fn side_baseline_for(side: Side, all: &[SleepSessionSummary]) -> SideBaseline {
    let mut hrs = Vec::new();
    let mut hrvs = Vec::new();
    for s in all {
        if s.side != side || s.in_bed_minutes < BASELINE_MIN_MINUTES {
            continue;
        }
        if let Some(hr) = s.hr_avg_bpm {
            if hr.is_finite() {
                hrs.push(f64::from(hr));
            }
        }
        if let Some(hrv) = s.hrv_avg_ms {
            if hrv.is_finite() {
                hrvs.push(f64::from(hrv));
            }
        }
    }
    SideBaseline {
        hr_median: median(hrs),
        hrv_median: median(hrvs),
    }
}

fn fmt_duration_mins(mins: u32) -> String {
    let h = mins / 60;
    let m = mins % 60;
    if h == 0 {
        format!("{m}m")
    } else if m == 0 {
        format!("{h}h")
    } else {
        format!("{h}h {m}m")
    }
}

fn score_duration(in_bed_minutes: u32) -> SleepScorePart {
    let hours = f64::from(in_bed_minutes) / 60.0;
    let pts = if hours < 7.5 {
        35.0 * (hours / 7.5).clamp(0.0, 1.0).powf(1.15)
    } else if hours <= 9.0 {
        35.0
    } else {
        (35.0 - (hours - 9.0) * 2.5).max(26.0)
    };
    SleepScorePart {
        score: pts.round().clamp(0.0, 35.0) as u8,
        max: 35,
        detail: fmt_duration_mins(in_bed_minutes),
    }
}

fn score_stillness(motion_avg: Option<f32>) -> SleepScorePart {
    let Some(m) = motion_avg.filter(|v| v.is_finite()) else {
        return SleepScorePart {
            score: 18,
            max: 25,
            detail: "no motion data".to_string(),
        };
    };
    let m = f64::from(m);
    let pts = if m <= 8.0 {
        25.0
    } else if m >= 40.0 {
        6.0
    } else {
        25.0 - ((m - 8.0) / 32.0) * 19.0
    };
    SleepScorePart {
        score: pts.round().clamp(0.0, 25.0) as u8,
        max: 25,
        detail: format!("motion {m:.1}"),
    }
}

fn normalize_stage(raw: Option<&str>) -> Option<&'static str> {
    let p = raw?.trim().to_ascii_lowercase();
    match p.as_str() {
        "deep" | "n3" | "n3_deep" | "slow_wave" | "core" => Some("deep"),
        "rem" | "late" => Some("rem"),
        "light" | "n1" | "n2" | "onset" | "sleep" => Some("light"),
        "awake" | "wake_mid" | "restless" => Some("awake"),
        // Morning warm-up ramp ("wake") is intentionally excluded from mid-night awake count.
        _ => None,
    }
}

fn score_stages(trace: &[SessionTracePoint]) -> SleepScorePart {
    let mut deep_n = 0u32;
    let mut rem_n = 0u32;
    let mut light_n = 0u32;
    let mut awake_n = 0u32;
    for pt in trace {
        match normalize_stage(pt.phase.as_deref()) {
            Some("deep") => deep_n += 1,
            Some("rem") => rem_n += 1,
            Some("light") => light_n += 1,
            Some("awake") => awake_n += 1,
            _ => {}
        }
    }
    let total_n = deep_n + rem_n + light_n + awake_n;
    if total_n < 4 {
        return SleepScorePart {
            score: 18,
            max: 25,
            detail: "no stage trace".to_string(),
        };
    }

    let total_f = f64::from(total_n);
    let deep_pct = (f64::from(deep_n) / total_f) * 100.0;
    let rem_pct = (f64::from(rem_n) / total_f) * 100.0;
    let awake_pct = (f64::from(awake_n) / total_f) * 100.0;

    // Deep target: 15-30% -> 10 pts
    let deep_pts = if deep_pct < 15.0 {
        10.0 * (deep_pct / 15.0)
    } else if deep_pct <= 30.0 {
        10.0
    } else {
        (10.0 - (deep_pct - 30.0) * 0.1).max(8.0)
    };

    // REM target: 18-30% -> 9 pts
    let rem_pts = if rem_pct < 18.0 {
        9.0 * (rem_pct / 18.0)
    } else if rem_pct <= 30.0 {
        9.0
    } else {
        (9.0 - (rem_pct - 30.0) * 0.1).max(7.0)
    };

    // Mid-night awake: <= 8% -> 6 pts, >= 35% -> 0 pts
    let awake_pts = if awake_pct <= 8.0 {
        6.0
    } else if awake_pct >= 35.0 {
        0.0
    } else {
        6.0 * (1.0 - (awake_pct - 8.0) / 27.0)
    };

    let detail = if awake_pct >= 12.0 {
        format!("deep {deep_pct:.0}% · rem {rem_pct:.0}% · awake {awake_pct:.0}%")
    } else {
        format!("deep {deep_pct:.0}% · rem {rem_pct:.0}%")
    };

    SleepScorePart {
        score: (deep_pts + rem_pts + awake_pts).round().clamp(0.0, 25.0) as u8,
        max: 25,
        detail,
    }
}

fn score_recovery(session: &SleepSessionSummary, base: &SideBaseline) -> SleepScorePart {
    let hr_pair = session
        .hr_avg_bpm
        .filter(|v| v.is_finite())
        .zip(base.hr_median)
        .map(|(v, b)| (f64::from(v), b));
    let hrv_pair = session
        .hrv_avg_ms
        .filter(|v| v.is_finite())
        .zip(base.hrv_median)
        .map(|(v, b)| (f64::from(v), b));

    if hr_pair.is_none() && hrv_pair.is_none() {
        return SleepScorePart {
            score: 12,
            max: 15,
            detail: "building baseline".to_string(),
        };
    }

    let both = hr_pair.is_some() && hrv_pair.is_some();
    let weight = if both { 2.5 } else { 3.5 };
    let mut pts = 11.0;
    let mut chunks = Vec::new();

    if let Some((hr, med_hr)) = hr_pair {
        let delta = hr - med_hr;
        pts += (-delta / 4.0).clamp(-1.0, 1.0) * weight;
        let d_round = delta.round() as i32;
        if d_round == 0 {
            chunks.push(format!("hr {hr:.0}"));
        } else {
            chunks.push(format!("hr {hr:.0} ({d_round:+})"));
        }
    }
    if let Some((hrv, med_hrv)) = hrv_pair {
        let delta = hrv - med_hrv;
        pts += (delta / 12.0).clamp(-1.0, 1.0) * weight;
        let d_round = delta.round() as i32;
        if d_round == 0 {
            chunks.push(format!("hrv {hrv:.0} ms"));
        } else {
            chunks.push(format!("hrv {hrv:.0} ({d_round:+})"));
        }
    }

    SleepScorePart {
        score: pts.round().clamp(4.0, 15.0) as u8,
        max: 15,
        detail: chunks.join(" · "),
    }
}

pub fn compute_sleep_score(
    session: &SleepSessionSummary,
    all_sessions: &[SleepSessionSummary],
) -> SleepScore {
    let base = side_baseline_for(session.side, all_sessions);
    compute_sleep_score_with_baseline(session, &base)
}

fn compute_sleep_score_with_baseline(
    session: &SleepSessionSummary,
    base: &SideBaseline,
) -> SleepScore {
    let duration = score_duration(session.in_bed_minutes);
    let stillness = score_stillness(session.motion_avg);
    let stages = score_stages(&session.trace);
    let recovery = score_recovery(session, base);

    let total = duration
        .score
        .saturating_add(stillness.score)
        .saturating_add(stages.score)
        .saturating_add(recovery.score)
        .min(100);
    let (tier, label) = if total >= 85 {
        ("great", "Restorative")
    } else if total >= 70 {
        ("good", "Solid")
    } else {
        ("fair", "Light")
    };

    SleepScore {
        total,
        tier: tier.to_string(),
        label: label.to_string(),
        duration,
        stillness,
        stages,
        recovery,
    }
}

fn dew_point_f(temp_f: f64, rh_pct: f64) -> f64 {
    let temp_c = (temp_f - 32.0) * 5.0 / 9.0;
    let rh = rh_pct.clamp(1.0, 100.0);
    let gamma = (rh / 100.0).ln() + (17.625 * temp_c) / (243.04 + temp_c);
    let dp_c = (243.04 * gamma) / (17.625 - gamma);
    dp_c * 9.0 / 5.0 + 32.0
}

pub fn compute_thermal_diagnostic(session: &SleepSessionSummary) -> Option<ThermalDiagnostic> {
    let mut cooling_total = 0u32;
    let mut missed_n = 0u32;
    let mut water_sum = 0.0f64;
    let mut target_sum = 0.0f64;
    let mut shortfall_sum = 0.0f64;

    for pt in &session.trace {
        // Skip morning warm-up ramp intervals so wake heating doesn't look like a cooling miss.
        if pt
            .phase
            .as_deref()
            .is_some_and(|p| p.eq_ignore_ascii_case("wake"))
        {
            continue;
        }
        let Some(water) = pt.water_f.filter(|v| v.is_finite()) else {
            continue;
        };
        if !pt.target_f.is_finite() || pt.target_f > 74.0 {
            continue;
        }
        cooling_total += 1;
        let diff = f64::from(water - pt.target_f);
        if diff >= 3.0 {
            missed_n += 1;
            water_sum += f64::from(water);
            target_sum += f64::from(pt.target_f);
            shortfall_sum += diff;
        }
    }

    if cooling_total < 3 || missed_n == 0 {
        return None;
    }
    let missed_frac = f64::from(missed_n) / f64::from(cooling_total);
    if missed_frac < 0.25 {
        return None;
    }

    let avg_water = water_sum / f64::from(missed_n);
    let avg_target = target_sum / f64::from(missed_n);
    let avg_shortfall = shortfall_sum / f64::from(missed_n);
    let missed_pct = (missed_frac * 100.0).round().clamp(0.0, 100.0) as u8;
    let round1 = |v: f64| ((v * 10.0).round() / 10.0) as f32;

    let amb = session.ambient_avg_f.filter(|v| v.is_finite()).map(f64::from);
    let rh = session.ambient_rh_avg.filter(|v| v.is_finite()).map(f64::from);
    let hs = session.heatsink_max_c.filter(|v| v.is_finite()).map(f64::from);

    let (kind, message) = if let Some(hs_c) = hs.filter(|&c| c >= 58.0) {
        (
            "heatsink",
            format!(
                "Water averaged {avg_water:.0}° vs {avg_target:.0}° target ({missed_pct}% of cooling) — hub heatsink peaked at {hs_c:.0}°C; check pod airflow or dust filter"
            ),
        )
    } else if let (Some(amb_f), Some(rh_p)) = (amb, rh) {
        let dp_f = dew_point_f(amb_f, rh_p);
        if dp_f + 3.0 >= avg_target {
            (
                "condensation",
                format!(
                    "Water averaged {avg_water:.0}° vs {avg_target:.0}° target — humid room ({rh_p:.0}% RH, dew point {dp_f:.0}°) engaged the condensation floor"
                ),
            )
        } else if amb_f >= 73.0 || (amb_f - avg_water) >= 8.0 {
            let delta = (amb_f - avg_water).max(0.0);
            (
                "warm_room",
                format!(
                    "Water held {avg_water:.0}° vs {avg_target:.0}° target — room averaged {amb_f:.0}° (~{delta:.0}° below ambient); a cooler room gives the pod more headroom"
                ),
            )
        } else {
            (
                "headroom",
                format!(
                    "Water averaged {avg_water:.0}° ({avg_shortfall:.0}° above {avg_target:.0}° target, room {amb_f:.0}°) — likely dual-zone load or Peltier cooling headroom"
                ),
            )
        }
    } else if let Some(amb_f) = amb {
        let delta = (amb_f - avg_water).max(0.0);
        if amb_f >= 73.0 || delta >= 8.0 {
            (
                "warm_room",
                format!(
                    "Water held {avg_water:.0}° vs {avg_target:.0}° target — room averaged {amb_f:.0}° (~{delta:.0}° below ambient); a cooler room gives the pod more headroom"
                ),
            )
        } else {
            (
                "headroom",
                format!(
                    "Water averaged {avg_water:.0}° ({avg_shortfall:.0}° above {avg_target:.0}° target, room {amb_f:.0}°) — likely dual-zone load or Peltier cooling headroom"
                ),
            )
        }
    } else {
        (
            "headroom",
            format!(
                "Water averaged {avg_water:.0}° (~{avg_shortfall:.0}° above {avg_target:.0}° target for {missed_pct}% of cooling) — likely warm room temp or Peltier cooling headroom"
            ),
        )
    };

    Some(ThermalDiagnostic {
        kind: kind.to_string(),
        message,
        avg_water_f: round1(avg_water),
        avg_target_f: round1(avg_target),
        ambient_avg_f: session.ambient_avg_f,
        heatsink_max_c: session.heatsink_max_c,
        missed_pct,
    })
}

pub fn list_recent_sessions(dir: &Path, limit: usize) -> Vec<SleepSessionSummary> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<SleepSessionSummary> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
        .filter_map(|p| std::fs::read_to_string(&p).ok())
        .filter_map(|s| serde_json::from_str::<SleepSessionSummary>(&s).ok())
        .collect();
    let left_base = side_baseline_for(Side::Left, &out);
    let right_base = side_baseline_for(Side::Right, &out);
    out.sort_by_key(|a| std::cmp::Reverse(a.started_at));
    out.truncate(limit);
    for s in &mut out {
        let base = match s.side {
            Side::Left => &left_base,
            Side::Right => &right_base,
        };
        s.sleep_score = Some(compute_sleep_score_with_baseline(s, base));
        s.thermal_diagnostic = compute_thermal_diagnostic(s);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accumulates_full_session_survives_brief_break_and_flushes_once() {
        let mut acc = SessionAccumulator::default();
        let tz: Tz = "America/Los_Angeles".parse().unwrap();
        let t0 = Utc::now();

        // 30 minutes in bed (every 30s)
        for step in 0..60 {
            let res = acc.update(SessionSample {
                now_utc: t0 + Duration::seconds(step * 30),
                local_tz: tz,
                side: Side::Right,
                name: "Ellie",
                present: true,
                heart_rate_bpm: Some(72.0 + (step % 5) as f32),
                hrv_rmssd_ms: Some(46.0),
                breathing_rate_rpm: Some(15.5),
                motion_index: Some(6.0),
                target_temp_f: 68.0,
                water_temp_f: Some(68.2),
                ambient_temp_f: Some(72.0),
                ambient_humidity_pct: Some(45.0),
                heatsink_c: Some(34.5),
                adaptive_phase: Some("deep"),
                schedule_mode: "adaptive",
            });
            assert!(res.is_none());
        }

        // 5-minute bathroom break -> must NOT flush or reset session
        for step in 60..70 {
            let res = acc.update(SessionSample {
                now_utc: t0 + Duration::seconds(step * 30),
                local_tz: tz,
                side: Side::Right,
                name: "Ellie",
                present: false,
                heart_rate_bpm: None,
                hrv_rmssd_ms: None,
                breathing_rate_rpm: None,
                motion_index: None,
                target_temp_f: 68.0,
                water_temp_f: Some(68.2),
                ambient_temp_f: Some(72.0),
                ambient_humidity_pct: Some(45.0),
                heatsink_c: Some(34.5),
                adaptive_phase: Some("deep"),
                schedule_mode: "adaptive",
            });
            assert!(res.is_none());
        }

        // Another 30 minutes in bed -> 60m total in bed
        for step in 70..130 {
            let res = acc.update(SessionSample {
                now_utc: t0 + Duration::seconds(step * 30),
                local_tz: tz,
                side: Side::Right,
                name: "Ellie",
                present: true,
                heart_rate_bpm: Some(66.0),
                hrv_rmssd_ms: Some(54.0),
                breathing_rate_rpm: Some(14.5),
                motion_index: Some(4.0),
                target_temp_f: 72.0,
                water_temp_f: Some(71.8),
                ambient_temp_f: Some(74.0),
                ambient_humidity_pct: Some(47.0),
                heatsink_c: Some(36.2),
                adaptive_phase: Some("late"),
                schedule_mode: "adaptive",
            });
            assert!(res.is_none());
        }

        // Morning exit for 16 minutes -> triggers single flush!
        let mut flushed = None;
        for step in 130..165 {
            if let Some(sum) = acc.update(SessionSample {
                now_utc: t0 + Duration::seconds(step * 30),
                local_tz: tz,
                side: Side::Right,
                name: "Ellie",
                present: false,
                heart_rate_bpm: None,
                hrv_rmssd_ms: None,
                breathing_rate_rpm: None,
                motion_index: None,
                target_temp_f: 72.0,
                water_temp_f: Some(72.0),
                ambient_temp_f: None,
                ambient_humidity_pct: None,
                heatsink_c: None,
                adaptive_phase: None,
                schedule_mode: "adaptive",
            }) {
                assert!(flushed.is_none(), "must only flush once");
                flushed = Some(sum);
            }
        }

        let summary = flushed.expect("expected single morning summary flush");
        assert!(summary.in_bed_minutes >= 58);
        assert_eq!(summary.hr_min_bpm, Some(66.0));
        assert_eq!(summary.hr_max_bpm, Some(76.0));
        assert!(summary.breathing_avg_rpm.unwrap() > 14.5 && summary.breathing_avg_rpm.unwrap() < 15.5);
        assert!(summary.trace.len() >= 3);
        assert!(summary.trace.iter().all(|pt| pt.hr_bpm.is_some() && pt.br_rpm.is_some() && pt.motion.is_some()));
        // Later trace bucket should reflect the 66 bpm / 14.5 rpm / 4.0 motion segment
        let last_pt = summary.trace.last().unwrap();
        assert_eq!(last_pt.hr_bpm, Some(66.0));
        assert_eq!(last_pt.br_rpm, Some(14.5));
        assert_eq!(last_pt.motion, Some(4.0));

        // Legacy trace points without hr_bpm / br_rpm / motion still deserialize cleanly
        let legacy: SessionTracePoint =
            serde_json::from_str(r#"{"t":"03:15","target_f":66.0,"water_f":68.4,"phase":"deep"}"#)
                .expect("legacy trace point deserializes");
        assert_eq!(legacy.hr_bpm, None);
        assert_eq!(legacy.br_rpm, None);
        assert_eq!(legacy.motion, None);

        // Round-trip atomic JSON write & listing in temp directory
        let tmp_dir = std::env::temp_dir().join(format!("nocturne-sessions-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        let written = save_session_atomic(&tmp_dir, &summary).expect("write session");
        assert!(written.exists());
        let listed = list_recent_sessions(&tmp_dir, 14);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "Ellie");
        assert!(listed[0].sleep_score.is_some());
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    fn make_session(
        side: Side,
        in_bed_minutes: u32,
        motion_avg: Option<f32>,
        hr_avg_bpm: Option<f32>,
        hrv_avg_ms: Option<f32>,
        phases: &[&str],
    ) -> SleepSessionSummary {
        let t0 = Utc::now();
        let trace = phases
            .iter()
            .enumerate()
            .map(|(i, p)| SessionTracePoint {
                t: format!("{:02}:00", i % 24),
                target_f: 68.0,
                water_f: Some(68.0),
                phase: Some((*p).to_string()),
                hr_bpm: hr_avg_bpm,
                br_rpm: Some(14.0),
                motion: motion_avg,
            })
            .collect();
        SleepSessionSummary {
            date: "2026-12-27".to_string(),
            side,
            name: if side == Side::Left { "Haven" } else { "Ellie" }.to_string(),
            started_at: t0,
            ended_at: t0 + Duration::minutes(i64::from(in_bed_minutes)),
            duration_minutes: in_bed_minutes,
            in_bed_minutes,
            hr_avg_bpm,
            hr_min_bpm: hr_avg_bpm.map(|v| v - 5.0),
            hr_max_bpm: hr_avg_bpm.map(|v| v + 8.0),
            hrv_avg_ms,
            breathing_avg_rpm: Some(14.0),
            motion_avg,
            ambient_avg_f: None,
            ambient_rh_avg: None,
            heatsink_max_c: None,
            schedule_mode: "adaptive".to_string(),
            trace,
            sleep_score: None,
            thermal_diagnostic: None,
        }
    }

    #[test]
    fn thermal_diagnostic_distinguishes_causes_and_stays_quiet_when_on_target() {
        let mut on_target = make_session(
            Side::Right,
            480,
            Some(9.0),
            Some(62.0),
            Some(90.0),
            &["light", "deep", "deep", "rem", "rem"],
        );
        assert!(compute_thermal_diagnostic(&on_target).is_none());

        // Shortfall: water stuck at 70° vs 64° target
        for pt in &mut on_target.trace {
            pt.target_f = 64.0;
            pt.water_f = Some(70.0);
        }

        // 1. Retroactive fallback (no ambient/heatsink recorded yet)
        let diag_fb = compute_thermal_diagnostic(&on_target).expect("expected fallback diag");
        assert_eq!(diag_fb.kind, "headroom");
        assert_eq!(diag_fb.missed_pct, 100);

        // 2. Warm room ambient
        on_target.ambient_avg_f = Some(77.5);
        on_target.ambient_rh_avg = Some(42.0);
        let diag_warm = compute_thermal_diagnostic(&on_target).expect("expected warm_room diag");
        assert_eq!(diag_warm.kind, "warm_room");
        assert!(diag_warm.message.contains("78°"));

        // 3. Humid room -> condensation floor
        on_target.ambient_avg_f = Some(74.0);
        on_target.ambient_rh_avg = Some(78.0);
        let diag_rh = compute_thermal_diagnostic(&on_target).expect("expected condensation diag");
        assert_eq!(diag_rh.kind, "condensation");

        // 4. Hot heatsink overrides (>= 58°C indicates airflow/dust bottleneck, not normal load)
        on_target.heatsink_max_c = Some(60.2);
        let diag_hs = compute_thermal_diagnostic(&on_target).expect("expected heatsink diag");
        assert_eq!(diag_hs.kind, "heatsink");
        assert!(diag_hs.message.contains("60°C"));
    }

    #[test]
    fn sleep_score_rewards_restorative_night_and_uses_per_side_baseline() {
        let good_phases = [
            "light", "deep", "deep", "deep", "light", "rem", "rem", "light", "deep", "light",
            "rem", "rem", "light", "light", "wake",
        ];
        let baseline_a = make_session(Side::Right, 480, Some(10.0), Some(66.0), Some(80.0), &good_phases);
        let baseline_b = make_session(Side::Right, 470, Some(12.0), Some(64.0), Some(84.0), &good_phases);
        // Short nap with wild HR must NOT pollute overnight baseline (< 180m)
        let nap = make_session(Side::Right, 90, Some(22.0), Some(95.0), Some(30.0), &[]);
        // Great night: 8h, super still, ideal deep/rem, lower HR + higher HRV than median
        let great = make_session(Side::Right, 480, Some(7.5), Some(60.0), Some(96.0), &good_phases);
        // Rough short restless night
        let rough_phases = ["awake", "awake", "light", "awake", "light", "light"];
        let rough = make_session(Side::Right, 260, Some(34.0), Some(72.0), Some(62.0), &rough_phases);
        // First-ever night on Left side -> neutral 12/15 recovery ("building baseline")
        let left_first = make_session(Side::Left, 490, Some(8.8), Some(64.7), Some(91.9), &[]);

        let all = vec![baseline_a, baseline_b, nap, great.clone(), rough.clone(), left_first.clone()];

        let s_great = compute_sleep_score(&great, &all);
        assert!(s_great.total >= 90, "expected >= 90, got {:?}", s_great);
        assert_eq!(s_great.tier, "great");
        assert_eq!(s_great.duration.score, 35);
        assert_eq!(s_great.stillness.score, 25);
        assert!(s_great.stages.score >= 23);
        assert!(s_great.recovery.score >= 13);

        let s_rough = compute_sleep_score(&rough, &all);
        assert!(s_rough.total < 65, "expected < 65, got {:?}", s_rough);
        assert_eq!(s_rough.tier, "fair");

        let s_left = compute_sleep_score(&left_first, &all);
        assert_eq!(s_left.stages.score, 18);
        assert_eq!(s_left.stages.detail, "no stage trace");
        assert_eq!(s_left.recovery.score, 12);
        assert_eq!(s_left.recovery.detail, "building baseline");
    }
}
