//! On-device timezone-aware scheduler for weekly thermal curves, vibration alarms & daily priming.
//! Runs completely offline with zero dependency on Home Assistant or cloud servers.
//! SPDX-License-Identifier: GPL-3.0-only

use std::collections::HashSet;
use std::time::Duration;

use chrono::{Datelike, Timelike, Utc};
use tokio::time;

use crate::autopilot::{AdaptiveInputs, AdaptiveSideState};
use crate::config::{AlarmConfig, DaySchedule, ScheduleMode, Side};
use crate::sessions::{save_session_atomic, SessionAccumulator, SessionSample};
use crate::state::AppState;

pub fn spawn(state: AppState) {
    tokio::spawn(async move {
        let mut fired_minute_keys: HashSet<String> = HashSet::new();
        let mut last_minute_stamp = String::new();
        let (l_cp, r_cp) = state.initial_adaptive_checkpoints().await;
        let boot_now = Utc::now();
        let mut adaptive_states = [
            AdaptiveSideState::from_checkpoint(l_cp, boot_now),
            AdaptiveSideState::from_checkpoint(r_cp, boot_now),
        ];
        let mut last_adaptive_cmd: [Option<(bool, Option<f32>)>; 2] = [None, None];
        let mut session_acc = [SessionAccumulator::default(), SessionAccumulator::default()];
        let sessions_dir = state.sessions_dir().await;
        let mut tick_count: u64 = 0;
        let mut tick = time::interval(Duration::from_secs(5));

        loop {
            tick.tick().await;
            tick_count = tick_count.wrapping_add(1);
            let snap = state.snapshot().await;
            let tz = snap.config.tz();
            let now_utc = Utc::now();
            let local = now_utc.with_timezone(&tz);
            let hhmm = format!("{:02}:{:02}", local.hour(), local.minute());
            let minute_stamp = format!("{}-{:02}-{:02} {}", local.year(), local.month(), local.day(), hhmm);

            if minute_stamp != last_minute_stamp {
                fired_minute_keys.clear();
                last_minute_stamp = minute_stamp.clone();
            }

            // 0. Low-wear in-RAM nightly sleep session accumulator (sampled every 30s, flushed ONCE on exit)
            if tick_count % 6 == 0 {
                for (idx, side) in [Side::Left, Side::Right].into_iter().enumerate() {
                    let side_cfg = snap.config.side(side);
                    let side_rt = match side {
                        Side::Left => &snap.left,
                        Side::Right => &snap.right,
                    };
                    let mode_str = match side_cfg.schedule_mode {
                        ScheduleMode::Fixed => "fixed",
                        ScheduleMode::Adaptive => "adaptive",
                    };
                    if let Some(summary) = session_acc[idx].update(SessionSample {
                        now_utc,
                        local_tz: tz,
                        side,
                        name: &side_cfg.name,
                        present: side_rt.present,
                        heart_rate_bpm: side_rt.heart_rate_bpm,
                        hrv_rmssd_ms: side_rt.hrv_rmssd_ms,
                        breathing_rate_rpm: side_rt.breathing_rate_rpm,
                        motion_index: side_rt.motion_index,
                        target_temp_f: side_rt.target_temp_f,
                        water_temp_f: side_rt.current_temp_f,
                        adaptive_phase: side_rt.adaptive_phase.as_deref(),
                        schedule_mode: mode_str,
                    }) {
                        match save_session_atomic(&sessions_dir, &summary) {
                            Ok(path) => tracing::info!(
                                side = side.as_str(),
                                mins = summary.in_bed_minutes,
                                hr = ?summary.hr_avg_bpm,
                                br = ?summary.breathing_avg_rpm,
                                path = %path.display(),
                                "Saved nightly sleep session summary"
                            ),
                            Err(e) => tracing::warn!(
                                side = side.as_str(),
                                error = %e,
                                "Failed to save nightly sleep session summary"
                            ),
                        }
                    }
                }
            }

            // Pause scheduled priming & thermal transitions while a thermal benchmark owns the loop.
            if state.is_benchmark_active().await {
                continue;
            }

            // 1. Daily priming
            if snap.config.prime.enabled && snap.config.prime.time == hhmm {
                let key = format!("prime:{minute_stamp}");
                if fired_minute_keys.insert(key) {
                    tracing::info!(time = %hhmm, "Triggering scheduled daily prime");
                    state.trigger_prime().await;
                }
            }

            // 2. Per-side schedules & alarms
            for (idx, side) in [Side::Left, Side::Right].into_iter().enumerate() {
                let side_cfg = snap.config.side(side);
                let side_rt = match side {
                    Side::Left => &snap.left,
                    Side::Right => &snap.right,
                };
                if side_cfg.away {
                    adaptive_states[idx].reset();
                    last_adaptive_cmd[idx] = None;
                    state.clear_adaptive_meta(side).await;
                    state.save_adaptive_checkpoint(side, None).await;
                    continue;
                }
                let Some(day_sched) = side_cfg.schedule_for(local.weekday()) else {
                    continue;
                };
                if !day_sched.enabled
                    && !(side_cfg.schedule_mode == ScheduleMode::Adaptive
                        && adaptive_states[idx].is_active())
                {
                    adaptive_states[idx].reset();
                    last_adaptive_cmd[idx] = None;
                    state.clear_adaptive_meta(side).await;
                    continue;
                }

                let skip_sched = side_cfg
                    .overrides
                    .skip_schedule_until
                    .map(|until| now_utc < until)
                    .unwrap_or(false);

                let mut sched_set_temp = false;
                if skip_sched {
                    adaptive_states[idx].reset();
                    last_adaptive_cmd[idx] = None;
                    state.clear_adaptive_meta(side).await;
                } else {
                    match side_cfg.schedule_mode {
                        ScheduleMode::Fixed => {
                            adaptive_states[idx].reset();
                            last_adaptive_cmd[idx] = None;
                            state.save_adaptive_checkpoint(side, None).await;
                            if day_sched.enabled {
                                if let Some((on, temp_f)) =
                                    evaluate_schedule_trigger(day_sched, &hhmm)
                                {
                                    let key = format!("sched:{}:{minute_stamp}", side.as_str());
                                    if fired_minute_keys.insert(key) {
                                        tracing::info!(
                                            side = side.as_str(),
                                            enabled = on,
                                            ?temp_f,
                                            time = %hhmm,
                                            "Applying scheduled thermal step"
                                        );
                                        state.set_side_thermal(side, Some(on), temp_f).await;
                                        if temp_f.is_some() {
                                            sched_set_temp = true;
                                        }
                                    }
                                }
                            }
                        }
                        ScheduleMode::Adaptive => {
                            let active_ext = side_rt
                                .external_autopilot
                                .as_ref()
                                .filter(|e| e.expires_at > now_utc);
                            if side_rt.external_autopilot.is_some() && active_ext.is_none() {
                                state.clear_external_autopilot(side).await;
                            }
                            let manual_delta_f = state.take_manual_temp_delta(side).await;
                            let dec = adaptive_states[idx].step(AdaptiveInputs {
                                cfg: &side_cfg.adaptive,
                                now_utc,
                                local_hhmm: &hhmm,
                                power_off_hhmm: &day_sched.power_off,
                                day_enabled: day_sched.enabled,
                                present: side_rt.present,
                                restlessness_5m: side_rt.restlessness_5m.unwrap_or(0.0),
                                motion_mature_5m: side_rt.motion_mature_5m,
                                fresh_hr_bpm: side_rt.fresh_hr_bpm,
                                fresh_hr_seq: side_rt.fresh_hr_seq,
                                fresh_br_rpm: side_rt.fresh_br_rpm,
                                fresh_br_r: side_rt.fresh_br_r,
                                fresh_br_seq: side_rt.fresh_br_seq,
                                ambient_f: snap.hardware.ambient.as_ref().map(|a| a.temp_f),
                                ambient_humidity_pct: snap
                                    .hardware
                                    .ambient
                                    .as_ref()
                                    .map(|a| a.humidity_pct),
                                thermal_wake_active: side_rt.thermal_wake_active,
                                wake_ended_gen: side_rt.wake_ended_gen,
                                manual_off_at: side_rt.manual_off_at,
                                manual_delta_f,
                                external_offset_f: active_ext.map(|e| e.offset_f).unwrap_or(0.0),
                                external_stage: active_ext
                                    .and_then(|e| e.stage.as_deref())
                                    .and_then(crate::autopilot::SleepStage::from_str),
                                external_reason: active_ext.and_then(|e| e.reason.as_deref()),
                            });
                            state.update_adaptive_meta(side, &dec).await;
                            state
                                .save_adaptive_checkpoint(side, adaptive_states[idx].checkpoint())
                                .await;
                            if dec.power_off {
                                let cmd = Some((false, None));
                                if last_adaptive_cmd[idx] != cmd {
                                    last_adaptive_cmd[idx] = cmd;
                                    tracing::info!(
                                        side = side.as_str(),
                                        reason = ?dec.reason,
                                        "Adaptive schedule turning side off"
                                    );
                                    state.set_side_thermal(side, Some(false), None).await;
                                }
                            } else if dec.power_on {
                                let cmd = Some((true, dec.target_temp_f));
                                if last_adaptive_cmd[idx] != cmd {
                                    last_adaptive_cmd[idx] = cmd;
                                    tracing::info!(
                                        side = side.as_str(),
                                        phase = ?dec.phase,
                                        target = ?dec.target_temp_f,
                                        reason = ?dec.reason,
                                        "Applying adaptive thermal step"
                                    );
                                    state
                                        .set_side_thermal(side, Some(true), dec.target_temp_f)
                                        .await;
                                    if dec.target_temp_f.is_some() {
                                        sched_set_temp = true;
                                    }
                                }
                            } else if !adaptive_states[idx].is_active() {
                                last_adaptive_cmd[idx] = None;
                            }
                        }
                    }
                }

                let skip_alarm = side_cfg
                    .overrides
                    .skip_alarm_until
                    .map(|until| now_utc < until)
                    .unwrap_or(false);

                if !skip_alarm && day_sched.alarm.enabled {
                    let effective_alarm_time = side_cfg
                        .overrides
                        .alarm_time_override
                        .as_deref()
                        .filter(|_| {
                            side_cfg
                                .overrides
                                .alarm_override_expires
                                .map(|exp| now_utc < exp)
                                .unwrap_or(true)
                        })
                        .unwrap_or(day_sched.alarm.time.as_str());

                    // 2a. Native Thermal Wake Alarm (smooth lead-in ramp + peak + post-wake hold)
                    if day_sched.alarm.thermal_wake {
                        if let Some((prelim_action, rel_min)) = evaluate_thermal_wake(
                            &day_sched.alarm,
                            effective_alarm_time,
                            &hhmm,
                            day_sched.on_temp_f,
                        ) {
                            let alarm_dt = local - chrono::Duration::minutes(i64::from(rel_min));
                            let alarm_key = format!(
                                "{}-{:02}-{:02} {}",
                                alarm_dt.year(),
                                alarm_dt.month(),
                                alarm_dt.day(),
                                effective_alarm_time
                            );
                            if !state.is_wake_dismissed(side, &alarm_key).await {
                                let wake_tick_key =
                                    format!("twake:{}:{minute_stamp}", side.as_str());
                                if fired_minute_keys.insert(wake_tick_key) {
                                    let start_f = state
                                        .wake_start_temp(side, &alarm_key, day_sched.on_temp_f)
                                        .await;
                                    let action = evaluate_thermal_wake(
                                        &day_sched.alarm,
                                        effective_alarm_time,
                                        &hhmm,
                                        start_f,
                                    )
                                    .map(|(a, _)| a)
                                    .unwrap_or(prelim_action);
                                    match action {
                                        ThermalWakeAction::Ramp { temp_f } => {
                                            tracing::info!(
                                                side = side.as_str(),
                                                time = %hhmm,
                                                alarm = %effective_alarm_time,
                                                temp_f,
                                                "Thermal wake ramp step"
                                            );
                                            state
                                                .apply_thermal_wake_step(
                                                    side,
                                                    &alarm_key,
                                                    "ramp",
                                                    Some(temp_f),
                                                )
                                                .await;
                                        }
                                        ThermalWakeAction::Peak { temp_f } => {
                                            tracing::info!(
                                                side = side.as_str(),
                                                time = %hhmm,
                                                temp_f,
                                                "Thermal wake peak reached"
                                            );
                                            state
                                                .apply_thermal_wake_step(
                                                    side,
                                                    &alarm_key,
                                                    "hold",
                                                    Some(temp_f),
                                                )
                                                .await;
                                        }
                                        ThermalWakeAction::Hold => {
                                            state
                                                .apply_thermal_wake_step(
                                                    side,
                                                    &alarm_key,
                                                    "hold",
                                                    None,
                                                )
                                                .await;
                                        }
                                        ThermalWakeAction::Finish => {
                                            tracing::info!(
                                                side = side.as_str(),
                                                time = %hhmm,
                                                "Thermal wake hold finished; turning side off"
                                            );
                                            state.end_thermal_wake(side, true, false).await;
                                        }
                                    }
                                }
                            }
                        }
                    }

                    // 2b. Multi-wave vibration alarm (wave 1 at effective_alarm_time, follow-up
                    // waves every repeat_interval_minutes until dismissed or bed exit).
                    if let Some((wave, rel_min)) =
                        evaluate_alarm_wave(&day_sched.alarm, effective_alarm_time, &hhmm)
                    {
                        let alarm_dt = local - chrono::Duration::minutes(i64::from(rel_min));
                        let alarm_key = format!(
                            "{}-{:02}-{:02} {}",
                            alarm_dt.year(),
                            alarm_dt.month(),
                            alarm_dt.day(),
                            effective_alarm_time
                        );
                        let dismissed = state.is_alarm_dismissed(side, &alarm_key).await;
                        // Wave 1 always fires; follow-up waves stop automatically if dismissed or out of bed.
                        let allow_wave = !dismissed && (wave == 1 || side_rt.present);
                        if allow_wave {
                            let key = format!("alarm:{}:{minute_stamp}", side.as_str());
                            if fired_minute_keys.insert(key) {
                                // Legacy non-thermal-wake mode: apply alarm.temp_f on wave 1 unless
                                // a schedule point explicitly owns this exact minute.
                                if wave == 1 && !day_sched.alarm.thermal_wake && !sched_set_temp {
                                    if let Some(alarm_temp) = day_sched.alarm.temp_f {
                                        state
                                            .set_side_thermal(side, Some(true), Some(alarm_temp))
                                            .await;
                                    }
                                }
                                if day_sched.alarm.intensity > 0 {
                                    let total_waves = day_sched.alarm.repeat_count.clamp(1, 8);
                                    state.mark_alarm_wave_active(side, &alarm_key).await;
                                    tracing::info!(
                                        side = side.as_str(),
                                        time = %hhmm,
                                        wave,
                                        total_waves,
                                        intensity = day_sched.alarm.intensity,
                                        "Triggering scheduled vibration alarm"
                                    );
                                    state
                                        .trigger_vibrate(
                                            side,
                                            day_sched.alarm.intensity,
                                            day_sched.alarm.pattern,
                                            day_sched.alarm.duration_secs,
                                            true,
                                        )
                                        .await;
                                }
                            }
                        }
                    }
                }
            }
        }
    });
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ThermalWakeAction {
    Ramp { temp_f: f32 },
    Peak { temp_f: f32 },
    Hold,
    Finish,
}

fn parse_hhmm(s: &str) -> Option<i32> {
    let (h, m) = s.split_once(':')?;
    let hh: i32 = h.parse().ok()?;
    let mm: i32 = m.parse().ok()?;
    if (0..24).contains(&hh) && (0..60).contains(&mm) {
        Some(hh * 60 + mm)
    } else {
        None
    }
}

fn signed_min_diff(now_min: i32, target_min: i32) -> i32 {
    let mut d = now_min - target_min;
    if d > 720 {
        d -= 1440;
    } else if d < -720 {
        d += 1440;
    }
    d
}

/// Evaluate whether `now_hhmm` hits vibration alarm wave `1..=repeat_count`.
/// Returns `Some((wave_1_based, minutes_since_alarm))`.
pub fn evaluate_alarm_wave(
    alarm: &AlarmConfig,
    alarm_hhmm: &str,
    now_hhmm: &str,
) -> Option<(u8, i32)> {
    if !alarm.enabled {
        return None;
    }
    let alarm_min = parse_hhmm(alarm_hhmm)?;
    let now_min = parse_hhmm(now_hhmm)?;
    let rel = signed_min_diff(now_min, alarm_min);
    let count = i32::from(alarm.repeat_count.clamp(1, 8));
    let interval = i32::from(alarm.repeat_interval_minutes.clamp(1, 30));
    if rel < 0 || rel % interval != 0 {
        return None;
    }
    let idx = rel / interval;
    if idx < count {
        Some(((idx + 1) as u8, rel))
    } else {
        None
    }
}

/// Evaluate whether `now_hhmm` falls inside a native thermal wake ramp, peak, hold, or end minute.
/// Returns `Some((action, rel_minutes_from_alarm))`.
pub fn evaluate_thermal_wake(
    alarm: &AlarmConfig,
    effective_alarm_hhmm: &str,
    now_hhmm: &str,
    start_temp_f: f32,
) -> Option<(ThermalWakeAction, i32)> {
    if !alarm.enabled || !alarm.thermal_wake {
        return None;
    }
    let now_min = parse_hhmm(now_hhmm)?;
    let alarm_min = parse_hhmm(effective_alarm_hhmm)?;
    let rel = signed_min_diff(now_min, alarm_min);
    let ramp = i32::from(alarm.ramp_minutes.min(120));
    let hold = i32::from(alarm.hold_minutes.min(120));
    let end_min = hold.max(1);
    let peak = alarm.temp_f.unwrap_or(105.0).clamp(55.0, 110.0);

    if ramp > 0 && rel >= -ramp && rel < 0 {
        let frac = (rel + ramp) as f32 / (ramp as f32);
        let step = (start_temp_f + frac * (peak - start_temp_f))
            .round()
            .clamp(55.0, 110.0);
        Some((ThermalWakeAction::Ramp { temp_f: step }, rel))
    } else if rel == 0 {
        Some((ThermalWakeAction::Peak { temp_f: peak }, rel))
    } else if hold > 0 && rel > 0 && rel < hold {
        Some((ThermalWakeAction::Hold, rel))
    } else if rel == end_min {
        Some((ThermalWakeAction::Finish, rel))
    } else {
        None
    }
}

/// Returns `Some((power_on, optional_target_temp_f))` if `hhmm` matches a schedule event.
pub fn evaluate_schedule_trigger(sched: &DaySchedule, hhmm: &str) -> Option<(bool, Option<f32>)> {
    if sched.power_off == hhmm {
        return Some((false, None));
    }
    if sched.power_on == hhmm {
        return Some((true, Some(sched.on_temp_f)));
    }
    for pt in &sched.points {
        if pt.time == hhmm {
            return Some((true, Some(pt.temp_f)));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AlarmPattern, TempPoint};

    #[test]
    fn matches_power_on_points_and_off() {
        let sched = DaySchedule {
            enabled: true,
            power_on: "22:00".into(),
            power_off: "10:00".into(),
            on_temp_f: 70.0,
            points: vec![
                TempPoint {
                    time: "06:30".into(),
                    temp_f: 80.0,
                },
                TempPoint {
                    time: "08:00".into(),
                    temp_f: 110.0,
                },
            ],
            alarm: Default::default(),
        };
        assert_eq!(evaluate_schedule_trigger(&sched, "22:00"), Some((true, Some(70.0))));
        assert_eq!(evaluate_schedule_trigger(&sched, "06:30"), Some((true, Some(80.0))));
        assert_eq!(evaluate_schedule_trigger(&sched, "08:00"), Some((true, Some(110.0))));
        assert_eq!(evaluate_schedule_trigger(&sched, "10:00"), Some((false, None)));
        assert_eq!(evaluate_schedule_trigger(&sched, "03:00"), None);
    }

    #[test]
    fn evaluates_thermal_wake_ramp_peak_hold_and_midnight_wrap() {
        let alarm = AlarmConfig {
            enabled: true,
            time: "08:00".into(),
            intensity: 100,
            pattern: AlarmPattern::Double,
            duration_secs: 60,
            thermal_wake: true,
            temp_f: Some(110.0),
            ramp_minutes: 30,
            hold_minutes: 15,
            repeat_count: 3,
            repeat_interval_minutes: 5,
        };
        // Outside window
        assert_eq!(evaluate_thermal_wake(&alarm, "08:00", "07:29", 70.0), None);
        // Start of ramp (-30m)
        assert_eq!(
            evaluate_thermal_wake(&alarm, "08:00", "07:30", 70.0),
            Some((ThermalWakeAction::Ramp { temp_f: 70.0 }, -30))
        );
        // Midpoint (-15m): 70 + 0.5*(110-70) = 90
        assert_eq!(
            evaluate_thermal_wake(&alarm, "08:00", "07:45", 70.0),
            Some((ThermalWakeAction::Ramp { temp_f: 90.0 }, -15))
        );
        // Peak at alarm time (0m)
        assert_eq!(
            evaluate_thermal_wake(&alarm, "08:00", "08:00", 70.0),
            Some((ThermalWakeAction::Peak { temp_f: 110.0 }, 0))
        );
        // Hold (+5m)
        assert_eq!(
            evaluate_thermal_wake(&alarm, "08:00", "08:05", 70.0),
            Some((ThermalWakeAction::Hold, 5))
        );
        // Finish (+15m)
        assert_eq!(
            evaluate_thermal_wake(&alarm, "08:00", "08:15", 70.0),
            Some((ThermalWakeAction::Finish, 15))
        );
        // Past finish (+16m)
        assert_eq!(evaluate_thermal_wake(&alarm, "08:00", "08:16", 70.0), None);

        // Midnight-crossing override (alarm at 00:10, now at 23:55 -> -15m -> 90F!)
        assert_eq!(
            evaluate_thermal_wake(&alarm, "00:10", "23:55", 70.0),
            Some((ThermalWakeAction::Ramp { temp_f: 90.0 }, -15))
        );
    }

    #[test]
    fn evaluates_repeating_alarm_waves_and_midnight_wrap() {
        let alarm = AlarmConfig {
            enabled: true,
            time: "08:00".into(),
            intensity: 100,
            pattern: AlarmPattern::Double,
            duration_secs: 60,
            thermal_wake: true,
            temp_f: Some(110.0),
            ramp_minutes: 30,
            hold_minutes: 15,
            repeat_count: 3,
            repeat_interval_minutes: 5,
        };
        assert_eq!(evaluate_alarm_wave(&alarm, "08:00", "07:59"), None);
        assert_eq!(evaluate_alarm_wave(&alarm, "08:00", "08:00"), Some((1, 0)));
        assert_eq!(evaluate_alarm_wave(&alarm, "08:00", "08:01"), None);
        assert_eq!(evaluate_alarm_wave(&alarm, "08:00", "08:05"), Some((2, 5)));
        assert_eq!(evaluate_alarm_wave(&alarm, "08:00", "08:10"), Some((3, 10)));
        assert_eq!(evaluate_alarm_wave(&alarm, "08:00", "08:15"), None);

        // Midnight wrap: alarm at 23:58 -> wave 2 at 00:03, wave 3 at 00:08
        assert_eq!(evaluate_alarm_wave(&alarm, "23:58", "23:58"), Some((1, 0)));
        assert_eq!(evaluate_alarm_wave(&alarm, "23:58", "00:03"), Some((2, 5)));
        assert_eq!(evaluate_alarm_wave(&alarm, "23:58", "00:08"), Some((3, 10)));
        assert_eq!(evaluate_alarm_wave(&alarm, "23:58", "00:13"), None);

        // Single buzz mode
        let single = AlarmConfig {
            repeat_count: 1,
            ..alarm
        };
        assert_eq!(evaluate_alarm_wave(&single, "08:00", "08:00"), Some((1, 0)));
        assert_eq!(evaluate_alarm_wave(&single, "08:00", "08:05"), None);
    }
}
