//! Offline full-night regression harness for Nocturne.
//!
//! Streams archived `nocturne-recorder` JSONL telemetry (`piezo`, `lps`, `cap`, `ambient`,
//! `thermal`, `tap`) directly through the production Rust trackers (`PresenceDetector`,
//! `BcgTracker`, `BreathingTracker`, `MotionTracker`, `AdaptiveSideState`) and optionally
//! scores them against Pixel Watch / Fitbit ground truth (`--watch-hr`, `--watch-labels`)
//! with hard PASS/FAIL regression guardrails.
//!
//! Usage:
//!   gzip -dc nocturne-2026-12-26.jsonl.gz | nocturne-replay - \
//!     --side right --watch-hr watch_hr.json --watch-labels watch_labels.json \
//!     --min-occupied-presence 95 --max-empty-false-presence 1 \
//!     --min-deep-vs-awake-br-r 0.15 --min-awake-vs-deep-motion 1.1
//!
//! SPDX-License-Identifier: GPL-3.0-only

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, BufRead, BufReader};
use std::path::PathBuf;
use std::process::ExitCode;

use chrono::DateTime;
use chrono_tz::Tz;
use clap::{Parser, ValueEnum};
use serde::{Deserialize, Serialize};

use nocturne::adaptive::{AdaptiveInputs, AdaptiveSideState};
use nocturne::biometrics::breathing::BreathingTracker;
use nocturne::biometrics::heart_rate::BcgTracker;
use nocturne::biometrics::motion::MotionTracker;
use nocturne::biometrics::presence::{PresenceBaseline, PresenceDetector};
use nocturne::config::AdaptiveConfig;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ReplaySide {
    Left,
    Right,
}

#[derive(Parser, Debug)]
#[command(
    name = "nocturne-replay",
    version,
    about = "Replay recorded Pod 4 nights through Nocturne's production Rust biometrics & adaptive scheduler"
)]
struct Cli {
    /// Input JSONL archive path, or '-' to read from stdin (e.g. `gzip -dc file.jsonl.gz | nocturne-replay -`)
    input: String,

    /// Which sleeper side to score against optional wearable ground truth
    #[arg(long, value_enum, default_value_t = ReplaySide::Right)]
    side: ReplaySide,

    /// Optional Pixel Watch / Fitbit calibrated HR JSON (`[{ts_ms, bpm}, ...]`)
    #[arg(long)]
    watch_hr: Option<PathBuf>,

    /// Optional Pixel Watch / Fitbit sleep stage labels JSON (`[{start_ms, end_ms, stage}, ...]`)
    #[arg(long)]
    watch_labels: Option<PathBuf>,

    /// Optional comma-separated 6 empty-bed cap baseline zones (auto-bootstrapped from archive if omitted)
    #[arg(long)]
    baseline: Option<String>,

    /// Local timezone for adaptive schedule evaluation
    #[arg(long, default_value = "America/Los_Angeles")]
    tz: String,

    /// Optional start timestamp filter (epoch ms, inclusive)
    #[arg(long)]
    start_ms: Option<i64>,

    /// Optional end timestamp filter (epoch ms, inclusive)
    #[arg(long)]
    end_ms: Option<i64>,

    /// Emit machine-readable JSON scorecard instead of human summary
    #[arg(long)]
    json: bool,

    /// Optional path to write the full JSON scorecard
    #[arg(long)]
    write_report: Option<PathBuf>,

    // ---- Regression guardrails (non-zero exit if any fail) ----
    /// Minimum occupied presence % during watch sleep span
    #[arg(long)]
    min_occupied_presence: Option<f64>,

    /// Maximum false-positive presence % outside watch sleep span (>30m buffer)
    #[arg(long)]
    max_empty_false_presence: Option<f64>,

    /// Minimum breathing-rate coverage % while occupied
    #[arg(long)]
    min_br_coverage: Option<f64>,

    /// Minimum (deep br_r - awake br_r) separation
    #[arg(long)]
    min_deep_vs_awake_br_r: Option<f64>,

    /// Minimum (awake motion_15s / deep motion_15s) ratio (must stay > 1.0!)
    #[arg(long)]
    min_awake_vs_deep_motion: Option<f64>,

    /// Maximum HR MAE (bpm) vs --watch-hr on locked windows
    #[arg(long)]
    max_hr_mae: Option<f64>,

    /// Minimum number of fresh HR locks
    #[arg(long)]
    min_hr_locks: Option<usize>,

    /// Maximum number of fresh HR locks (useful for guarding noise-gating on barometer-only archives)
    #[arg(long)]
    max_hr_locks: Option<usize>,

    /// Minimum 4-class adaptive sleep stage accuracy % vs --watch-labels
    #[arg(long)]
    min_stage_acc: Option<f64>,

    /// Require adaptive scheduler to actually enter deep and/or rem sleep (not stuck in awake)
    #[arg(long)]
    require_sleep_stages: bool,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
enum ArchivedEvent {
    Piezo {
        ts: i64,
        #[serde(default)]
        fw_ts: u32,
        #[serde(default = "default_50")]
        hz: u32,
        l: Vec<i32>,
        r: Vec<i32>,
    },
    Lps {
        ts: i64,
        #[serde(default = "default_50")]
        hz: u32,
        l: Vec<i32>,
        r: Vec<i32>,
    },
    Cap {
        ts: i64,
        z: [u16; 6],
        #[serde(default)]
        lp: bool,
        #[serde(default)]
        rp: bool,
    },
    Ambient {
        ts: i64,
        temp_c: f32,
        humidity_pct: f32,
    },
    Thermal {
        ts: i64,
    },
    Tap {
        ts: i64,
    },
    #[serde(other)]
    Other,
}

fn default_50() -> u32 {
    50
}

#[derive(Debug, Deserialize)]
struct WatchHrPoint {
    ts_ms: i64,
    bpm: f64,
}

#[derive(Debug, Deserialize)]
struct WatchStageSeg {
    start_ms: i64,
    end_ms: i64,
    stage: String,
}

#[derive(Debug, Default, Clone, Serialize)]
struct StageAccum {
    samples: usize,
    br_r_sum: f64,
    br_r_n: usize,
    motion_sum: f64,
    rest_sum: f64,
    hr_sum: f64,
    hr_n: usize,
}

#[derive(Debug, Clone, Serialize)]
struct StageStats {
    samples: usize,
    br_r_mean: Option<f64>,
    motion_mean: f64,
    restlessness_mean: f64,
    hr_mean: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
struct CheckResult {
    name: String,
    passed: bool,
    detail: String,
}

#[derive(Debug, Clone, Serialize)]
struct ReplayReport {
    side: String,
    span_hours: f64,
    events: EventCounts,
    has_piezo34: bool,
    presence: PresenceReport,
    heart_rate: HrReport,
    breathing: BrReport,
    motion: MotionReport,
    adaptive: AdaptiveReport,
    per_watch_stage: BTreeMap<String, StageStats>,
    checks: Vec<CheckResult>,
    all_passed: bool,
}

#[derive(Debug, Default, Clone, Serialize)]
struct EventCounts {
    piezo: usize,
    lps: usize,
    cap: usize,
    ambient: usize,
    thermal: usize,
    tap: usize,
    skipped_lines: usize,
}

#[derive(Debug, Default, Clone, Serialize)]
struct PresenceReport {
    left_pct: f64,
    right_pct: f64,
    occupied_pct: Option<f64>,
    empty_false_pct: Option<f64>,
}

#[derive(Debug, Default, Clone, Serialize)]
struct HrReport {
    fresh_locks: usize,
    fresh_evals: usize,
    lock_pct: f64,
    mean_bpm: Option<f64>,
    std_bpm: Option<f64>,
    hrv_mean_ms: Option<f64>,
    watch_matched: usize,
    watch_mae: Option<f64>,
    watch_medae: Option<f64>,
    watch_within_3bpm_pct: Option<f64>,
    watch_within_5bpm_pct: Option<f64>,
    watch_pearson_r: Option<f64>,
}

#[derive(Debug, Default, Clone, Serialize)]
struct BrReport {
    coverage_pct: f64,
    mean_rpm: Option<f64>,
    mean_coherence: Option<f64>,
    deep_vs_awake_br_r_delta: Option<f64>,
}

#[derive(Debug, Default, Clone, Serialize)]
struct MotionReport {
    mean_motion_15s: f64,
    awake_vs_deep_ratio: Option<f64>,
}

#[derive(Debug, Default, Clone, Serialize)]
struct AdaptiveReport {
    phase_minutes: BTreeMap<String, f64>,
    stage_acc_4class_pct: Option<f64>,
    sleep_vs_wake_acc_pct: Option<f64>,
    evaluated_ticks: usize,
}

fn parse_baseline(s: &str) -> Result<PresenceBaseline, String> {
    let vals: Vec<f32> = s
        .split(',')
        .map(|x| x.trim().parse::<f32>().map_err(|e| e.to_string()))
        .collect::<Result<_, _>>()?;
    if vals.len() != 6 {
        return Err(format!("expected 6 comma-separated floats, got {}", vals.len()));
    }
    Ok(PresenceBaseline {
        zones: [vals[0], vals[1], vals[2], vals[3], vals[4], vals[5]],
        delta_threshold: 260.0,
    })
}

fn default_pod4_baseline() -> PresenceBaseline {
    PresenceBaseline {
        zones: [1157.3, 1235.1, 1128.1, 1112.6, 1286.7, 1055.6],
        delta_threshold: 260.0,
    }
}

fn load_watch_hr(path: &PathBuf) -> Result<Vec<WatchHrPoint>, String> {
    let f = File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let mut pts: Vec<WatchHrPoint> =
        serde_json::from_reader(BufReader::new(f)).map_err(|e| format!("parse watch_hr: {e}"))?;
    pts.sort_by_key(|p| p.ts_ms);
    Ok(pts)
}

fn load_watch_labels(path: &PathBuf) -> Result<Vec<WatchStageSeg>, String> {
    let f = File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let mut segs: Vec<WatchStageSeg> = serde_json::from_reader(BufReader::new(f))
        .map_err(|e| format!("parse watch_labels: {e}"))?;
    segs.sort_by_key(|s| s.start_ms);
    Ok(segs)
}

fn interp_watch_hr(pts: &[WatchHrPoint], ts_ms: i64) -> Option<f64> {
    if pts.is_empty() {
        return None;
    }
    let idx = pts.partition_point(|p| p.ts_ms < ts_ms);
    if idx == 0 {
        return ((pts[0].ts_ms - ts_ms).abs() <= 15_000).then_some(pts[0].bpm);
    }
    if idx >= pts.len() {
        let last = &pts[pts.len() - 1];
        return ((ts_ms - last.ts_ms).abs() <= 15_000).then_some(last.bpm);
    }
    let a = &pts[idx - 1];
    let b = &pts[idx];
    if b.ts_ms - a.ts_ms > 30_000 {
        return None;
    }
    let frac = (ts_ms - a.ts_ms) as f64 / (b.ts_ms - a.ts_ms).max(1) as f64;
    Some(a.bpm + frac * (b.bpm - a.bpm))
}

fn lookup_watch_stage(segs: &[WatchStageSeg], ts_ms: i64) -> Option<&str> {
    if segs.is_empty() {
        return None;
    }
    let idx = segs.partition_point(|s| s.end_ms <= ts_ms);
    if idx < segs.len() {
        let s = &segs[idx];
        if ts_ms >= s.start_ms && ts_ms < s.end_ms {
            return Some(s.stage.as_str());
        }
    }
    None
}

fn pearson_r(xs: &[f64], ys: &[f64]) -> Option<f64> {
    if xs.len() < 3 || xs.len() != ys.len() {
        return None;
    }
    let n = xs.len() as f64;
    let mx = xs.iter().sum::<f64>() / n;
    let my = ys.iter().sum::<f64>() / n;
    let mut num = 0.0;
    let mut dx = 0.0;
    let mut dy = 0.0;
    for (&x, &y) in xs.iter().zip(ys.iter()) {
        let a = x - mx;
        let b = y - my;
        num += a * b;
        dx += a * a;
        dy += b * b;
    }
    let den = (dx * dy).sqrt();
    (den > 1e-12).then_some(num / den)
}

fn median(mut v: Vec<f64>) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    v.sort_by(|a, b| a.total_cmp(b));
    Some(v[v.len() / 2])
}

fn run_replay(cli: &Cli) -> Result<ReplayReport, String> {
    let tz: Tz = cli
        .tz
        .parse()
        .map_err(|_| format!("invalid timezone: {}", cli.tz))?;
    let watch_hr = match &cli.watch_hr {
        Some(p) => load_watch_hr(p)?,
        None => Vec::new(),
    };
    let watch_labels = match &cli.watch_labels {
        Some(p) => load_watch_labels(p)?,
        None => Vec::new(),
    };
    let sleep_span: Option<(i64, i64)> = if !watch_labels.is_empty() {
        Some((watch_labels[0].start_ms, watch_labels[watch_labels.len() - 1].end_ms))
    } else {
        None
    };

    let mut reader: Box<dyn BufRead> = if cli.input == "-" {
        Box::new(BufReader::new(io::stdin()))
    } else {
        let f = File::open(&cli.input).map_err(|e| format!("open {}: {e}", cli.input))?;
        Box::new(BufReader::new(f))
    };

    let mut counts = EventCounts::default();
    let mut explicit_baseline = match &cli.baseline {
        Some(s) => Some(parse_baseline(s)?),
        None => None,
    };
    let mut auto_bl_samples: Vec<[u16; 6]> = Vec::new();
    let mut presence = PresenceDetector::new(Some(
        explicit_baseline.clone().unwrap_or_else(default_pod4_baseline),
    ));

    let mut hr_left = BcgTracker::new(100.0);
    let mut hr_right = BcgTracker::new(100.0);
    let mut br_left = BreathingTracker::new(50.0);
    let mut br_right = BreathingTracker::new(50.0);
    let mut motion_left = MotionTracker::new(50);
    let mut motion_right = MotionTracker::new(50);

    let mut adaptive_left = AdaptiveSideState::default();
    let mut adaptive_right = AdaptiveSideState::default();
    let adaptive_cfg = AdaptiveConfig::default();

    let mut last_hr_hz: u32 = 100;
    let mut last_lps_hz: u32 = 50;
    let mut has_piezo34 = false;

    let mut first_ts_ms: Option<i64> = None;
    let mut last_ts_ms: Option<i64> = None;
    let mut last_adaptive_ms: Option<i64> = None;

    let mut left_present = false;
    let mut right_present = false;
    let mut cap_left_present = 0usize;
    let mut cap_right_present = 0usize;
    let mut occ_total = 0usize;
    let mut occ_present = 0usize;
    let mut empty_total = 0usize;
    let mut empty_present = 0usize;

    let mut ambient_f: Option<f32> = None;
    let mut ambient_hum: Option<f32> = None;

    // Target side live metrics & accumulators
    let mut last_fresh_hr_seq: u64 = 0;
    let mut fresh_hr_evals: usize = 0;
    let mut locked_bpms: Vec<f64> = Vec::new();
    let mut locked_hrvs: Vec<f64> = Vec::new();
    let mut matched_pred: Vec<f64> = Vec::new();
    let mut matched_gt: Vec<f64> = Vec::new();

    let mut br_ticks_occ: usize = 0;
    let mut br_ticks_valid: usize = 0;
    let mut br_vals: Vec<f64> = Vec::new();
    let mut br_r_vals: Vec<f64> = Vec::new();
    let mut motion_vals: Vec<f64> = Vec::new();

    let mut phase_ticks: BTreeMap<String, usize> = BTreeMap::new();
    let mut stage_evals: usize = 0;
    let mut stage_4class_ok: usize = 0;
    let mut stage_sleepwake_ok: usize = 0;
    let mut per_stage: BTreeMap<String, StageAccum> = BTreeMap::new();

    // Latest side metrics cache
    let mut cur_hr_l = nocturne::biometrics::heart_rate::HeartMetrics::default();
    let mut cur_hr_r = nocturne::biometrics::heart_rate::HeartMetrics::default();
    let mut cur_br_l = nocturne::biometrics::breathing::BreathingMetrics::default();
    let mut cur_br_r = nocturne::biometrics::breathing::BreathingMetrics::default();

    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let ev: ArchivedEvent = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(_) => {
                counts.skipped_lines += 1;
                continue;
            }
        };

        let ts_ms = match &ev {
            ArchivedEvent::Piezo { ts, .. }
            | ArchivedEvent::Lps { ts, .. }
            | ArchivedEvent::Cap { ts, .. }
            | ArchivedEvent::Ambient { ts, .. }
            | ArchivedEvent::Thermal { ts }
            | ArchivedEvent::Tap { ts } => *ts,
            ArchivedEvent::Other => continue,
        };

        if let Some(lo) = cli.start_ms {
            if ts_ms < lo {
                continue;
            }
        }
        if let Some(hi) = cli.end_ms {
            if ts_ms > hi {
                break;
            }
        }
        first_ts_ms.get_or_insert(ts_ms);
        last_ts_ms = Some(ts_ms);

        match ev {
            ArchivedEvent::Ambient {
                temp_c,
                humidity_pct,
                ..
            } => {
                counts.ambient += 1;
                ambient_f = Some(temp_c * 9.0 / 5.0 + 32.0);
                ambient_hum = Some(humidity_pct);
            }
            ArchivedEvent::Thermal { .. } => {
                counts.thermal += 1;
            }
            ArchivedEvent::Tap { .. } => {
                counts.tap += 1;
            }
            ArchivedEvent::Cap { ts, z, lp, rp } => {
                counts.cap += 1;
                if explicit_baseline.is_none() && !lp && !rp && auto_bl_samples.len() < 20 {
                    auto_bl_samples.push(z);
                    if auto_bl_samples.len() == 20 {
                        let mut zones = [0.0f32; 6];
                        for zi in 0..6 {
                            let mut col: Vec<u16> = auto_bl_samples.iter().map(|s| s[zi]).collect();
                            col.sort_unstable();
                            zones[zi] = f32::from(col[col.len() / 2]);
                        }
                        let bl = PresenceBaseline {
                            zones,
                            delta_threshold: 260.0,
                        };
                        explicit_baseline = Some(bl.clone());
                        presence = PresenceDetector::new(Some(bl));
                    }
                }

                let sim_now = std::time::Duration::from_millis(
                    ts.saturating_sub(first_ts_ms.unwrap_or(ts)) as u64,
                );
                let (pstate, _) = presence.update_at(z, sim_now);
                if left_present != pstate.left {
                    left_present = pstate.left;
                    if !left_present {
                        hr_left.reset();
                        br_left.reset();
                        motion_left.reset();
                        cur_hr_l = Default::default();
                        cur_br_l = Default::default();
                    }
                }
                if right_present != pstate.right {
                    right_present = pstate.right;
                    if !right_present {
                        hr_right.reset();
                        br_right.reset();
                        motion_right.reset();
                        cur_hr_r = Default::default();
                        cur_br_r = Default::default();
                    }
                }
                if left_present {
                    cap_left_present += 1;
                }
                if right_present {
                    cap_right_present += 1;
                }
                let tgt_present = match cli.side {
                    ReplaySide::Left => left_present,
                    ReplaySide::Right => right_present,
                };
                if let Some((s0, s1)) = sleep_span {
                    if ts >= s0 && ts <= s1 {
                        occ_total += 1;
                        if tgt_present {
                            occ_present += 1;
                        }
                    } else if ts < s0 - 30 * 60_000 || ts > s1 + 30 * 60_000 {
                        empty_total += 1;
                        if tgt_present {
                            empty_present += 1;
                        }
                    }
                }

                // 5-second adaptive + telemetry scorecard tick
                let should_tick = last_adaptive_ms.map(|prev| ts - prev >= 5_000).unwrap_or(true);
                if should_tick {
                    last_adaptive_ms = Some(ts);
                    if let Some(now_utc) = DateTime::from_timestamp_millis(ts) {
                        let local = now_utc.with_timezone(&tz);
                        let local_hhmm = local.format("%H:%M").to_string();

                        let dec_l = adaptive_left.step(AdaptiveInputs {
                            cfg: &adaptive_cfg,
                            now_utc,
                            local_hhmm: &local_hhmm,
                            power_off_hhmm: "10:00",
                            day_enabled: true,
                            is_on: false,
                            present: left_present,
                            restlessness_5m: motion_left.restlessness_5m(),
                            motion_mature_5m: motion_left.is_mature_5m(),
                            fresh_hr_bpm: cur_hr_l.fresh_bpm,
                            fresh_hr_seq: cur_hr_l.fresh_seq,
                            fresh_br_rpm: cur_br_l.fresh_rpm,
                            fresh_br_r: cur_br_l.fresh_r,
                            fresh_br_seq: cur_br_l.fresh_seq,
                            ambient_f,
                            ambient_humidity_pct: ambient_hum,
                            thermal_wake_active: false,
                            wake_ended_gen: 0,
                            manual_off_at: None,
                            manual_delta_f: 0.0,
                            external_offset_f: 0.0,
                            external_stage: None,
                            external_reason: None,
                            prep_lead_mins: 0,
                            prep_lead_reason: None,
                        });
                        let dec_r = adaptive_right.step(AdaptiveInputs {
                            cfg: &adaptive_cfg,
                            now_utc,
                            local_hhmm: &local_hhmm,
                            power_off_hhmm: "10:00",
                            day_enabled: true,
                            is_on: false,
                            present: right_present,
                            restlessness_5m: motion_right.restlessness_5m(),
                            motion_mature_5m: motion_right.is_mature_5m(),
                            fresh_hr_bpm: cur_hr_r.fresh_bpm,
                            fresh_hr_seq: cur_hr_r.fresh_seq,
                            fresh_br_rpm: cur_br_r.fresh_rpm,
                            fresh_br_r: cur_br_r.fresh_r,
                            fresh_br_seq: cur_br_r.fresh_seq,
                            ambient_f,
                            ambient_humidity_pct: ambient_hum,
                            thermal_wake_active: false,
                            wake_ended_gen: 0,
                            manual_off_at: None,
                            manual_delta_f: 0.0,
                            external_offset_f: 0.0,
                            external_stage: None,
                            external_reason: None,
                            prep_lead_mins: 0,
                            prep_lead_reason: None,
                        });

                        let (dec, br_m, hr_m, mot15, rest5) = match cli.side {
                            ReplaySide::Left => (
                                dec_l,
                                cur_br_l,
                                cur_hr_l,
                                motion_left.motion_15s(),
                                motion_left.restlessness_5m(),
                            ),
                            ReplaySide::Right => (
                                dec_r,
                                cur_br_r,
                                cur_hr_r,
                                motion_right.motion_15s(),
                                motion_right.restlessness_5m(),
                            ),
                        };

                        let phase_key = dec.phase.unwrap_or("off").to_string();
                        *phase_ticks.entry(phase_key.clone()).or_insert(0) += 1;

                        if tgt_present {
                            br_ticks_occ += 1;
                            if let Some(rpm) = br_m.rpm {
                                br_ticks_valid += 1;
                                br_vals.push(f64::from(rpm));
                            }
                            if let Some(r) = br_m.fresh_r {
                                br_r_vals.push(f64::from(r));
                            }
                            motion_vals.push(f64::from(mot15));
                        }

                        if let Some(gt_stage) = lookup_watch_stage(&watch_labels, ts) {
                            let acc = per_stage.entry(gt_stage.to_string()).or_default();
                            acc.samples += 1;
                            acc.motion_sum += f64::from(mot15);
                            acc.rest_sum += f64::from(rest5);
                            if let Some(r) = br_m.fresh_r {
                                acc.br_r_sum += f64::from(r);
                                acc.br_r_n += 1;
                            }
                            if let Some(b) = hr_m.fresh_bpm {
                                acc.hr_sum += f64::from(b);
                                acc.hr_n += 1;
                            }

                            let pred_stage = match phase_key.as_str() {
                                "deep" => "deep",
                                "rem" => "rem",
                                "light" => "light",
                                _ => "awake",
                            };
                            stage_evals += 1;
                            if pred_stage == gt_stage {
                                stage_4class_ok += 1;
                            }
                            let pred_asleep = pred_stage != "awake";
                            let gt_asleep = gt_stage != "awake";
                            if pred_asleep == gt_asleep {
                                stage_sleepwake_ok += 1;
                            }
                        }
                    }
                }
            }
            ArchivedEvent::Lps { ts: _, hz, l, r, .. } => {
                counts.lps += 1;
                has_piezo34 = true;
                let lf: Vec<f64> = l.iter().map(|&v| f64::from(v)).collect();
                let rf: Vec<f64> = r.iter().map(|&v| f64::from(v)).collect();
                presence.update_piezo(&lf, &rf, hz);
                if hz > 0 && hz != last_lps_hz {
                    last_lps_hz = hz;
                    br_left.set_nominal_fs(f64::from(hz));
                    br_right.set_nominal_fs(f64::from(hz));
                }
                if left_present {
                    motion_left.push_with_partner(&lf, &rf, hz);
                    cur_br_l = br_left.push_batch(&lf);
                }
                if right_present {
                    motion_right.push_with_partner(&rf, &lf, hz);
                    cur_br_r = br_right.push_batch(&rf);
                }
            }
            ArchivedEvent::Piezo {
                ts,
                fw_ts,
                hz,
                l,
                r,
            } => {
                counts.piezo += 1;
                if hz >= 90 {
                    has_piezo34 = true;
                }
                let lf: Vec<f64> = l.iter().map(|&v| f64::from(v)).collect();
                let rf: Vec<f64> = r.iter().map(|&v| f64::from(v)).collect();

                if hz > 0 && hz != last_hr_hz {
                    last_hr_hz = hz;
                    hr_left.set_nominal_fs(f64::from(hz));
                    hr_right.set_nominal_fs(f64::from(hz));
                }

                // Legacy Night #1 archives stored 0x35 lps (50 Hz) under `t: "piezo"` with no `t: "lps"`.
                let legacy_lps = !has_piezo34;
                if legacy_lps {
                    presence.update_piezo(&lf, &rf, hz);
                    if hz > 0 && hz != last_lps_hz {
                        last_lps_hz = hz;
                        br_left.set_nominal_fs(f64::from(hz));
                        br_right.set_nominal_fs(f64::from(hz));
                    }
                }

                if left_present {
                    cur_hr_l = hr_left.push_batch(&lf, Some(fw_ts));
                    if legacy_lps {
                        motion_left.push_with_partner(&lf, &rf, hz);
                        cur_br_l = br_left.push_batch(&lf);
                    }
                }
                if right_present {
                    cur_hr_r = hr_right.push_batch(&rf, Some(fw_ts));
                    if legacy_lps {
                        motion_right.push_with_partner(&rf, &lf, hz);
                        cur_br_r = br_right.push_batch(&rf);
                    }
                }

                let tgt_hr = match cli.side {
                    ReplaySide::Left => cur_hr_l,
                    ReplaySide::Right => cur_hr_r,
                };
                if tgt_hr.fresh_seq > last_fresh_hr_seq {
                    last_fresh_hr_seq = tgt_hr.fresh_seq;
                    fresh_hr_evals += 1;
                    if let Some(b) = tgt_hr.fresh_bpm {
                        let bf = f64::from(b);
                        locked_bpms.push(bf);
                        if let Some(h) = tgt_hr.rmssd_ms {
                            locked_hrvs.push(f64::from(h));
                        }
                        if let Some(gt) = interp_watch_hr(&watch_hr, ts) {
                            matched_pred.push(bf);
                            matched_gt.push(gt);
                        }
                    }
                }
            }
            ArchivedEvent::Other => {}
        }
    }

    let span_hours = match (first_ts_ms, last_ts_ms) {
        (Some(a), Some(b)) if b > a => (b - a) as f64 / 3_600_000.0,
        _ => 0.0,
    };

    let cap_n = counts.cap.max(1) as f64;
    let presence_rep = PresenceReport {
        left_pct: 100.0 * (cap_left_present as f64) / cap_n,
        right_pct: 100.0 * (cap_right_present as f64) / cap_n,
        occupied_pct: (occ_total > 0)
            .then_some(100.0 * (occ_present as f64) / (occ_total as f64)),
        empty_false_pct: (empty_total > 0)
            .then_some(100.0 * (empty_present as f64) / (empty_total as f64)),
    };

    let hr_mean = (!locked_bpms.is_empty())
        .then(|| locked_bpms.iter().sum::<f64>() / (locked_bpms.len() as f64));
    let hr_std = hr_mean.map(|m| {
        (locked_bpms.iter().map(|x| (x - m).powi(2)).sum::<f64>() / (locked_bpms.len() as f64))
            .sqrt()
    });
    let hrv_mean = (!locked_hrvs.is_empty())
        .then(|| locked_hrvs.iter().sum::<f64>() / (locked_hrvs.len() as f64));
    let abs_errs: Vec<f64> = matched_pred
        .iter()
        .zip(matched_gt.iter())
        .map(|(p, g)| (p - g).abs())
        .collect();
    let hr_rep = HrReport {
        fresh_locks: locked_bpms.len(),
        fresh_evals: fresh_hr_evals,
        lock_pct: if fresh_hr_evals > 0 {
            100.0 * (locked_bpms.len() as f64) / (fresh_hr_evals as f64)
        } else {
            0.0
        },
        mean_bpm: hr_mean,
        std_bpm: hr_std,
        hrv_mean_ms: hrv_mean,
        watch_matched: abs_errs.len(),
        watch_mae: (!abs_errs.is_empty())
            .then(|| abs_errs.iter().sum::<f64>() / (abs_errs.len() as f64)),
        watch_medae: median(abs_errs.clone()),
        watch_within_3bpm_pct: (!abs_errs.is_empty()).then(|| {
            100.0 * (abs_errs.iter().filter(|&&e| e <= 3.0).count() as f64)
                / (abs_errs.len() as f64)
        }),
        watch_within_5bpm_pct: (!abs_errs.is_empty()).then(|| {
            100.0 * (abs_errs.iter().filter(|&&e| e <= 5.0).count() as f64)
                / (abs_errs.len() as f64)
        }),
        watch_pearson_r: pearson_r(&matched_pred, &matched_gt),
    };

    let per_watch_stage: BTreeMap<String, StageStats> = per_stage
        .into_iter()
        .map(|(k, a)| {
            let n = a.samples.max(1) as f64;
            (
                k,
                StageStats {
                    samples: a.samples,
                    br_r_mean: (a.br_r_n > 0).then_some(a.br_r_sum / (a.br_r_n as f64)),
                    motion_mean: a.motion_sum / n,
                    restlessness_mean: a.rest_sum / n,
                    hr_mean: (a.hr_n > 0).then_some(a.hr_sum / (a.hr_n as f64)),
                },
            )
        })
        .collect();

    let deep_vs_awake_br_r_delta = match (
        per_watch_stage.get("deep").and_then(|s| s.br_r_mean),
        per_watch_stage.get("awake").and_then(|s| s.br_r_mean),
    ) {
        (Some(d), Some(a)) => Some(d - a),
        _ => None,
    };
    let awake_vs_deep_ratio = match (
        per_watch_stage.get("awake"),
        per_watch_stage.get("deep"),
    ) {
        (Some(a), Some(d)) if d.motion_mean > 1e-6 => Some(a.motion_mean / d.motion_mean),
        _ => None,
    };

    let br_rep = BrReport {
        coverage_pct: if br_ticks_occ > 0 {
            100.0 * (br_ticks_valid as f64) / (br_ticks_occ as f64)
        } else {
            0.0
        },
        mean_rpm: (!br_vals.is_empty())
            .then(|| br_vals.iter().sum::<f64>() / (br_vals.len() as f64)),
        mean_coherence: (!br_r_vals.is_empty())
            .then(|| br_r_vals.iter().sum::<f64>() / (br_r_vals.len() as f64)),
        deep_vs_awake_br_r_delta,
    };

    let motion_rep = MotionReport {
        mean_motion_15s: if !motion_vals.is_empty() {
            motion_vals.iter().sum::<f64>() / (motion_vals.len() as f64)
        } else {
            0.0
        },
        awake_vs_deep_ratio,
    };

    let phase_minutes: BTreeMap<String, f64> = phase_ticks
        .into_iter()
        .map(|(k, ticks)| (k, (ticks as f64) * 5.0 / 60.0))
        .collect();
    let adaptive_rep = AdaptiveReport {
        phase_minutes,
        stage_acc_4class_pct: (stage_evals > 0)
            .then_some(100.0 * (stage_4class_ok as f64) / (stage_evals as f64)),
        sleep_vs_wake_acc_pct: (stage_evals > 0)
            .then_some(100.0 * (stage_sleepwake_ok as f64) / (stage_evals as f64)),
        evaluated_ticks: stage_evals,
    };

    // ---- Evaluate guardrails ----
    let mut checks = Vec::new();
    if let Some(min_occ) = cli.min_occupied_presence {
        let got = presence_rep.occupied_pct.unwrap_or(0.0);
        checks.push(CheckResult {
            name: "occupied_presence".into(),
            passed: got >= min_occ,
            detail: format!("{got:.2}% (min {min_occ:.2}%)"),
        });
    }
    if let Some(max_emp) = cli.max_empty_false_presence {
        let got = presence_rep.empty_false_pct.unwrap_or(100.0);
        checks.push(CheckResult {
            name: "empty_false_presence".into(),
            passed: got <= max_emp,
            detail: format!("{got:.2}% (max {max_emp:.2}%)"),
        });
    }
    if let Some(min_br) = cli.min_br_coverage {
        checks.push(CheckResult {
            name: "br_coverage".into(),
            passed: br_rep.coverage_pct >= min_br,
            detail: format!("{:.1}% (min {min_br:.1}%)", br_rep.coverage_pct),
        });
    }
    if let Some(min_delta) = cli.min_deep_vs_awake_br_r {
        let got = br_rep.deep_vs_awake_br_r_delta.unwrap_or(-1.0);
        checks.push(CheckResult {
            name: "deep_vs_awake_br_r".into(),
            passed: got >= min_delta,
            detail: format!("{got:+.3} (min {min_delta:+.3})"),
        });
    }
    if let Some(min_ratio) = cli.min_awake_vs_deep_motion {
        let got = motion_rep.awake_vs_deep_ratio.unwrap_or(0.0);
        checks.push(CheckResult {
            name: "awake_vs_deep_motion".into(),
            passed: got >= min_ratio,
            detail: format!("{got:.2}x (min {min_ratio:.2}x)"),
        });
    }
    if let Some(max_mae) = cli.max_hr_mae {
        let got = hr_rep.watch_mae.unwrap_or(f64::INFINITY);
        checks.push(CheckResult {
            name: "hr_mae".into(),
            passed: got <= max_mae,
            detail: format!("{got:.2} bpm (max {max_mae:.2} bpm)"),
        });
    }
    if let Some(min_locks) = cli.min_hr_locks {
        checks.push(CheckResult {
            name: "min_hr_locks".into(),
            passed: hr_rep.fresh_locks >= min_locks,
            detail: format!("{} locks (min {min_locks})", hr_rep.fresh_locks),
        });
    }
    if let Some(max_locks) = cli.max_hr_locks {
        checks.push(CheckResult {
            name: "max_hr_locks".into(),
            passed: hr_rep.fresh_locks <= max_locks,
            detail: format!("{} locks (max {max_locks})", hr_rep.fresh_locks),
        });
    }
    if let Some(min_acc) = cli.min_stage_acc {
        let got = adaptive_rep.stage_acc_4class_pct.unwrap_or(0.0);
        checks.push(CheckResult {
            name: "stage_acc_4class".into(),
            passed: got >= min_acc,
            detail: format!("{got:.1}% (min {min_acc:.1}%)"),
        });
    }
    if cli.require_sleep_stages {
        let deep_m = adaptive_rep.phase_minutes.get("deep").copied().unwrap_or(0.0);
        let light_m = adaptive_rep.phase_minutes.get("light").copied().unwrap_or(0.0);
        let rem_m = adaptive_rep.phase_minutes.get("rem").copied().unwrap_or(0.0);
        let asleep_m = deep_m + light_m + rem_m;
        checks.push(CheckResult {
            name: "require_sleep_stages".into(),
            passed: asleep_m >= 60.0 && deep_m >= 15.0,
            detail: format!("deep={deep_m:.0}m light={light_m:.0}m rem={rem_m:.0}m"),
        });
    }

    let all_passed = checks.iter().all(|c| c.passed);

    Ok(ReplayReport {
        side: match cli.side {
            ReplaySide::Left => "left".into(),
            ReplaySide::Right => "right".into(),
        },
        span_hours,
        events: counts,
        has_piezo34,
        presence: presence_rep,
        heart_rate: hr_rep,
        breathing: br_rep,
        motion: motion_rep,
        adaptive: adaptive_rep,
        per_watch_stage,
        checks,
        all_passed,
    })
}

fn print_human(rep: &ReplayReport) {
    println!(
        "Nocturne Replay ({}, {:.2}h, piezo34={}): piezo={} lps={} cap={} ambient={} thermal={} tap={} skipped={}",
        rep.side,
        rep.span_hours,
        rep.has_piezo34,
        rep.events.piezo,
        rep.events.lps,
        rep.events.cap,
        rep.events.ambient,
        rep.events.thermal,
        rep.events.tap,
        rep.events.skipped_lines
    );
    println!(
        "  Presence : left={:.1}% right={:.1}% | occupied={} empty_fp={}",
        rep.presence.left_pct,
        rep.presence.right_pct,
        rep.presence
            .occupied_pct
            .map(|v| format!("{v:.2}%"))
            .unwrap_or_else(|| "-".into()),
        rep.presence
            .empty_false_pct
            .map(|v| format!("{v:.2}%"))
            .unwrap_or_else(|| "-".into())
    );
    println!(
        "  HR       : locks={}/{} ({:.1}%) mean={} std={} hrv={} | vs_watch(n={}): MAE={} medAE={} <=3={} <=5={} r={}",
        rep.heart_rate.fresh_locks,
        rep.heart_rate.fresh_evals,
        rep.heart_rate.lock_pct,
        rep.heart_rate
            .mean_bpm
            .map(|v| format!("{v:.1}"))
            .unwrap_or_else(|| "-".into()),
        rep.heart_rate
            .std_bpm
            .map(|v| format!("{v:.1}"))
            .unwrap_or_else(|| "-".into()),
        rep.heart_rate
            .hrv_mean_ms
            .map(|v| format!("{v:.1}ms"))
            .unwrap_or_else(|| "-".into()),
        rep.heart_rate.watch_matched,
        rep.heart_rate
            .watch_mae
            .map(|v| format!("{v:.2}"))
            .unwrap_or_else(|| "-".into()),
        rep.heart_rate
            .watch_medae
            .map(|v| format!("{v:.2}"))
            .unwrap_or_else(|| "-".into()),
        rep.heart_rate
            .watch_within_3bpm_pct
            .map(|v| format!("{v:.1}%"))
            .unwrap_or_else(|| "-".into()),
        rep.heart_rate
            .watch_within_5bpm_pct
            .map(|v| format!("{v:.1}%"))
            .unwrap_or_else(|| "-".into()),
        rep.heart_rate
            .watch_pearson_r
            .map(|v| format!("{v:+.3}"))
            .unwrap_or_else(|| "-".into()),
    );
    println!(
        "  Breathing: cov={:.1}% mean={} br/m coh={} | deep-awake br_r={}",
        rep.breathing.coverage_pct,
        rep.breathing
            .mean_rpm
            .map(|v| format!("{v:.1}"))
            .unwrap_or_else(|| "-".into()),
        rep.breathing
            .mean_coherence
            .map(|v| format!("{v:.3}"))
            .unwrap_or_else(|| "-".into()),
        rep.breathing
            .deep_vs_awake_br_r_delta
            .map(|v| format!("{v:+.3}"))
            .unwrap_or_else(|| "-".into()),
    );
    println!(
        "  Motion   : mean_15s={:.2} | awake/deep={}",
        rep.motion.mean_motion_15s,
        rep.motion
            .awake_vs_deep_ratio
            .map(|v| format!("{v:.2}x"))
            .unwrap_or_else(|| "-".into()),
    );
    let phases: Vec<String> = rep
        .adaptive
        .phase_minutes
        .iter()
        .map(|(k, m)| format!("{k}={m:.0}m"))
        .collect();
    println!(
        "  Adaptive : {} | 4-class={} sleep/wake={}",
        phases.join(" "),
        rep.adaptive
            .stage_acc_4class_pct
            .map(|v| format!("{v:.1}%"))
            .unwrap_or_else(|| "-".into()),
        rep.adaptive
            .sleep_vs_wake_acc_pct
            .map(|v| format!("{v:.1}%"))
            .unwrap_or_else(|| "-".into()),
    );
    if !rep.per_watch_stage.is_empty() {
        println!("  Per Watch Stage:");
        for (st, s) in &rep.per_watch_stage {
            println!(
                "    {:6}: n={:4} br_r={} mot15={:5.2} rest5m={:5.2} hr={}",
                st,
                s.samples,
                s.br_r_mean
                    .map(|v| format!("{v:.3}"))
                    .unwrap_or_else(|| "  -  ".into()),
                s.motion_mean,
                s.restlessness_mean,
                s.hr_mean
                    .map(|v| format!("{v:.1}"))
                    .unwrap_or_else(|| "-".into()),
            );
        }
    }
    if !rep.checks.is_empty() {
        println!("  Guardrails:");
        for c in &rep.checks {
            println!(
                "    [{}] {}: {}",
                if c.passed { "PASS" } else { "FAIL" },
                c.name,
                c.detail
            );
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run_replay(&cli) {
        Ok(rep) => {
            if let Some(p) = &cli.write_report {
                if let Ok(s) = serde_json::to_string_pretty(&rep) {
                    let _ = std::fs::write(p, s);
                }
            }
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&rep).unwrap_or_else(|_| "{}".into())
                );
            } else {
                print_human(&rep);
            }
            if rep.all_passed {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(e) => {
            eprintln!("nocturne-replay error: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interpolates_watch_hr_and_looks_up_stages() {
        let pts = vec![
            WatchHrPoint { ts_ms: 1000, bpm: 60.0 },
            WatchHrPoint { ts_ms: 5000, bpm: 68.0 },
        ];
        assert_eq!(interp_watch_hr(&pts, 3000), Some(64.0));
        assert_eq!(interp_watch_hr(&pts, 1000), Some(60.0));
        assert_eq!(interp_watch_hr(&pts, 100_000), None);

        let segs = vec![
            WatchStageSeg { start_ms: 0, end_ms: 1000, stage: "awake".into() },
            WatchStageSeg { start_ms: 1000, end_ms: 5000, stage: "deep".into() },
        ];
        assert_eq!(lookup_watch_stage(&segs, 500), Some("awake"));
        assert_eq!(lookup_watch_stage(&segs, 2500), Some("deep"));
        assert_eq!(lookup_watch_stage(&segs, 6000), None);
    }
}
