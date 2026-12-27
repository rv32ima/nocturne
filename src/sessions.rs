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
    pub schedule_mode: String,
    #[serde(default)]
    pub trace: Vec<SessionTracePoint>,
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
        schedule_mode: sess.schedule_mode,
        trace: sess.trace,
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
    out.sort_by_key(|a| std::cmp::Reverse(a.started_at));
    out.truncate(limit);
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
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
}
