//! On-device timezone-aware scheduler for weekly thermal curves, vibration alarms & daily priming.
//! Runs completely offline with zero dependency on Home Assistant or cloud servers.
//! SPDX-License-Identifier: GPL-3.0-only

use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Duration;

use chrono::{DateTime, Datelike, Timelike, Utc, Weekday};
use tokio::time;

use crate::adaptive::{AdaptiveInputs, AdaptiveSideState, SleepStage};
use crate::config::{AlarmConfig, Config, DaySchedule, ScheduleMode, Side};
use crate::sessions::{save_session_atomic, SessionAccumulator, SessionSample};
use crate::state::{AppState, StateSnapshot};

pub fn spawn(state: AppState) {
    tokio::spawn(async move {
        let mut runner = SchedulerRunner::new(state).await;
        let mut tick = time::interval(Duration::from_secs(5));
        loop {
            tick.tick().await;
            runner.tick().await;
        }
    });
}

struct SchedulerRunner {
    state: AppState,
    sessions_dir: PathBuf,
    fired_minute_keys: HashSet<String>,
    fired_precool_keys: HashSet<String>,
    last_minute_stamp: String,
    deferred_prime_until: Option<DateTime<Utc>>,
    adaptive_states: [AdaptiveSideState; 2],
    last_adaptive_cmd: [Option<(bool, Option<f32>)>; 2],
    last_adaptive_phase: [Option<&'static str>; 2],
    session_acc: [SessionAccumulator; 2],
    tick_count: u64,
}

impl SchedulerRunner {
    async fn new(state: AppState) -> Self {
        let (l_cp, r_cp) = state.initial_adaptive_checkpoints().await;
        let boot_now = Utc::now();
        let sessions_dir = state.sessions_dir().await;
        Self {
            state,
            sessions_dir,
            fired_minute_keys: HashSet::new(),
            fired_precool_keys: HashSet::new(),
            last_minute_stamp: String::new(),
            deferred_prime_until: None,
            adaptive_states: [
                AdaptiveSideState::from_checkpoint(l_cp, boot_now),
                AdaptiveSideState::from_checkpoint(r_cp, boot_now),
            ],
            last_adaptive_cmd: [None, None],
            last_adaptive_phase: [None, None],
            session_acc: [SessionAccumulator::default(), SessionAccumulator::default()],
            tick_count: 0,
        }
    }

    async fn tick(&mut self) {
        self.tick_count = self.tick_count.wrapping_add(1);
        let snap = self.state.snapshot().await;
        let tz = snap.config.tz();
        let now_utc = Utc::now();
        let local = now_utc.with_timezone(&tz);
        let hhmm = format!("{:02}:{:02}", local.hour(), local.minute());
        let minute_stamp = format!(
            "{}-{:02}-{:02} {}",
            local.year(),
            local.month(),
            local.day(),
            hhmm
        );

        if minute_stamp != self.last_minute_stamp {
            self.fired_minute_keys.clear();
            self.last_minute_stamp = minute_stamp.clone();
        }

        // 0. Low-wear in-RAM nightly sleep session accumulator (sampled every 30s, flushed ONCE on exit)
        if self.tick_count.is_multiple_of(6) {
            self.step_sessions(&snap, now_utc, tz);
        }

        // Pause scheduled priming & thermal transitions while a thermal benchmark owns the loop.
        if self.state.is_benchmark_active().await {
            return;
        }

        // 1. Daily priming (empty-bed + idle guard with 3h deferral window)
        let prime_bed_busy = snap.left.present
            || snap.right.present
            || snap.left.is_on
            || snap.right.is_on
            || snap.hardware.priming;
        let schedule_hit_unfired = snap.config.prime.enabled
            && snap.config.prime.time == hhmm
            && self.fired_minute_keys.insert(format!("prime:{minute_stamp}"));
        let was_deferred = self.deferred_prime_until.is_some();
        match evaluate_daily_prime(
            snap.config.prime.enabled,
            &snap.config.prime.time,
            &hhmm,
            schedule_hit_unfired,
            prime_bed_busy,
            now_utc,
            &mut self.deferred_prime_until,
        ) {
            DailyPrimeAction::Trigger => {
                if was_deferred && !schedule_hit_unfired {
                    tracing::info!(
                        time = %hhmm,
                        scheduled = %snap.config.prime.time,
                        "Triggering deferred daily prime (bed now empty & idle)"
                    );
                } else {
                    tracing::info!(time = %hhmm, "Triggering scheduled daily prime");
                }
                self.state.trigger_prime().await;
            }
            DailyPrimeAction::Deferred => {
                tracing::info!(
                    time = %hhmm,
                    left_present = snap.left.present,
                    right_present = snap.right.present,
                    left_on = snap.left.is_on,
                    right_on = snap.right.is_on,
                    priming = snap.hardware.priming,
                    defer_hours = PRIME_DEFER_WINDOW_HOURS,
                    "Deferring scheduled daily prime (bed occupied or thermally active)"
                );
            }
            DailyPrimeAction::Expired => {
                tracing::info!(
                    time = %hhmm,
                    scheduled = %snap.config.prime.time,
                    "Skipping deferred daily prime after 3h busy window"
                );
            }
            DailyPrimeAction::None => {}
        }

        // 2. Per-side schedules & alarms (with dual-zone heatsink stagger + warm-room lead)
        let ambient_f = snap.hardware.ambient.as_ref().map(|a| a.temp_f);
        let precool_plans =
            compute_precool_plans(&snap.config, local.weekday(), now_utc, ambient_f);
        if self.fired_precool_keys.len() > 16 {
            self.fired_precool_keys.clear();
        }

        for (idx, side) in [Side::Left, Side::Right].into_iter().enumerate() {
            self.step_side(
                idx,
                side,
                &snap,
                now_utc,
                local,
                &hhmm,
                &minute_stamp,
                ambient_f,
                &precool_plans[idx],
            )
            .await;
        }
    }

    fn step_sessions(&mut self, snap: &StateSnapshot, now_utc: DateTime<Utc>, tz: chrono_tz::Tz) {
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
            if let Some(summary) = self.session_acc[idx].update(SessionSample {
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
                ambient_temp_f: snap.hardware.ambient.as_ref().map(|a| a.temp_f),
                ambient_humidity_pct: snap.hardware.ambient.as_ref().map(|a| a.humidity_pct),
                heatsink_c: snap.hardware.heatsink_c,
                adaptive_phase: side_rt.adaptive_phase.as_deref(),
                schedule_mode: mode_str,
            }) {
                match save_session_atomic(&self.sessions_dir, &summary) {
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

    #[allow(clippy::too_many_arguments)]
    async fn step_side(
        &mut self,
        idx: usize,
        side: Side,
        snap: &StateSnapshot,
        now_utc: DateTime<Utc>,
        local: DateTime<chrono_tz::Tz>,
        hhmm: &str,
        minute_stamp: &str,
        ambient_f: Option<f32>,
        precool: &PreCoolPlan,
    ) {
        let side_cfg = snap.config.side(side);
        let side_rt = match side {
            Side::Left => &snap.left,
            Side::Right => &snap.right,
        };
        if side_cfg.away {
            self.adaptive_states[idx].reset();
            self.last_adaptive_cmd[idx] = None;
            self.state.clear_adaptive_meta(side).await;
            self.state.save_adaptive_checkpoint(side, None).await;
            return;
        }
        let Some(day_sched) = side_cfg.schedule_for(local.weekday()) else {
            return;
        };
        if !day_sched.enabled
            && !(side_cfg.schedule_mode == ScheduleMode::Adaptive
                && self.adaptive_states[idx].is_active())
        {
            self.adaptive_states[idx].reset();
            self.last_adaptive_cmd[idx] = None;
            self.state.clear_adaptive_meta(side).await;
            return;
        }

        let skip_sched = side_cfg
            .overrides
            .skip_schedule_until
            .map(|until| now_utc < until)
            .unwrap_or(false);

        let mut sched_set_temp = false;
        if skip_sched {
            self.adaptive_states[idx].reset();
            self.last_adaptive_cmd[idx] = None;
            self.state.clear_adaptive_meta(side).await;
        } else {
            match side_cfg.schedule_mode {
                ScheduleMode::Fixed => {
                    self.adaptive_states[idx].reset();
                    self.last_adaptive_cmd[idx] = None;
                    self.state.save_adaptive_checkpoint(side, None).await;
                    if day_sched.enabled {
                        if let Some(rel_min) = evaluate_precool_window(
                            &day_sched.power_on,
                            hhmm,
                            precool.total_lead_mins,
                        ) {
                            let nominal_dt =
                                local - chrono::Duration::minutes(i64::from(rel_min));
                            let pkey = format!(
                                "precool:{}:{}-{:02}-{:02} {}",
                                side.as_str(),
                                nominal_dt.year(),
                                nominal_dt.month(),
                                nominal_dt.day(),
                                day_sched.power_on
                            );
                            let manual_off_recently = side_rt
                                .manual_off_at
                                .map(|t| {
                                    now_utc - t
                                        < chrono::Duration::minutes(
                                            i64::from(precool.total_lead_mins) + 5,
                                        )
                                })
                                .unwrap_or(false);
                            let skip_early =
                                rel_min < 0 && (side_rt.is_on || manual_off_recently);
                            if !skip_early && self.fired_precool_keys.insert(pkey) {
                                tracing::info!(
                                    side = side.as_str(),
                                    target_f = day_sched.on_temp_f,
                                    time = %hhmm,
                                    nominal = %day_sched.power_on,
                                    lead_mins = precool.total_lead_mins,
                                    reason = ?precool.reason,
                                    "Applying scheduled bedtime power-on"
                                );
                                self.state
                                    .set_side_thermal(side, Some(true), Some(day_sched.on_temp_f))
                                    .await;
                                sched_set_temp = true;
                            }
                        }
                        if let Some((on, temp_f)) = evaluate_schedule_points_or_off(day_sched, hhmm)
                        {
                            let key = format!("sched:{}:{minute_stamp}", side.as_str());
                            if self.fired_minute_keys.insert(key) {
                                tracing::info!(
                                    side = side.as_str(),
                                    enabled = on,
                                    ?temp_f,
                                    time = %hhmm,
                                    "Applying scheduled thermal step"
                                );
                                self.state.set_side_thermal(side, Some(on), temp_f).await;
                                if temp_f.is_some() {
                                    sched_set_temp = true;
                                }
                            }
                        }
                    }
                }
                ScheduleMode::Adaptive => {
                    let active_ext = side_rt
                        .external_nudge
                        .as_ref()
                        .filter(|e| e.expires_at > now_utc);
                    if side_rt.external_nudge.is_some() && active_ext.is_none() {
                        self.state.clear_external_nudge(side).await;
                    }
                    let manual_delta_f = self.state.take_manual_temp_delta(side).await;
                    let dec = self.adaptive_states[idx].step(AdaptiveInputs {
                        cfg: &side_cfg.adaptive,
                        now_utc,
                        local_hhmm: hhmm,
                        power_off_hhmm: &day_sched.power_off,
                        day_enabled: day_sched.enabled,
                        is_on: side_rt.is_on,
                        present: side_rt.present,
                        restlessness_5m: side_rt.restlessness_5m.unwrap_or(0.0),
                        motion_mature_5m: side_rt.motion_mature_5m,
                        fresh_hr_bpm: side_rt.fresh_hr_bpm,
                        fresh_hr_seq: side_rt.fresh_hr_seq,
                        fresh_br_rpm: side_rt.fresh_br_rpm,
                        fresh_br_r: side_rt.fresh_br_r,
                        fresh_br_seq: side_rt.fresh_br_seq,
                        ambient_f,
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
                            .and_then(SleepStage::parse),
                        external_reason: active_ext.and_then(|e| e.reason.as_deref()),
                        prep_lead_mins: precool.total_lead_mins,
                        prep_lead_reason: precool.reason.as_deref(),
                    });
                    self.state.update_adaptive_meta(side, &dec).await;
                    self.state
                        .save_adaptive_checkpoint(side, self.adaptive_states[idx].checkpoint())
                        .await;
                    if dec.power_off {
                        let cmd = Some((false, None));
                        self.last_adaptive_phase[idx] = dec.phase;
                        if self.last_adaptive_cmd[idx] != cmd {
                            self.last_adaptive_cmd[idx] = cmd;
                            tracing::info!(
                                side = side.as_str(),
                                reason = ?dec.reason,
                                "Adaptive schedule turning side off"
                            );
                            self.state.set_side_thermal(side, Some(false), None).await;
                        }
                    } else if dec.power_on {
                        let cmd = Some((true, dec.target_temp_f));
                        let phase_changed = self.last_adaptive_phase[idx] != dec.phase;
                        self.last_adaptive_phase[idx] = dec.phase;
                        if self.last_adaptive_cmd[idx] != cmd {
                            self.last_adaptive_cmd[idx] = cmd;
                            tracing::info!(
                                side = side.as_str(),
                                phase = ?dec.phase,
                                target = ?dec.target_temp_f,
                                reason = ?dec.reason,
                                "Applying adaptive thermal step"
                            );
                            self.state
                                .set_side_thermal(side, Some(true), dec.target_temp_f)
                                .await;
                            if dec.target_temp_f.is_some() {
                                sched_set_temp = true;
                            }
                        } else if phase_changed {
                            tracing::info!(
                                side = side.as_str(),
                                phase = ?dec.phase,
                                target = ?dec.target_temp_f,
                                reason = ?dec.reason,
                                "Adaptive phase changed"
                            );
                        }
                    } else if !self.adaptive_states[idx].is_active() {
                        self.last_adaptive_cmd[idx] = None;
                        self.last_adaptive_phase[idx] = None;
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
            self.step_alarm(
                side,
                day_sched,
                effective_alarm_time,
                side_rt.present,
                sched_set_temp,
                local,
                hhmm,
                minute_stamp,
            )
            .await;
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn step_alarm(
        &mut self,
        side: Side,
        day_sched: &DaySchedule,
        effective_alarm_time: &str,
        present: bool,
        sched_set_temp: bool,
        local: DateTime<chrono_tz::Tz>,
        hhmm: &str,
        minute_stamp: &str,
    ) {
        // 2a. Native Thermal Wake Alarm (smooth lead-in ramp + peak + post-wake hold)
        if day_sched.alarm.thermal_wake {
            if let Some((prelim_action, rel_min)) = evaluate_thermal_wake(
                &day_sched.alarm,
                effective_alarm_time,
                hhmm,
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
                if !self.state.is_wake_suppressed(side, &alarm_key, present).await {
                    let wake_tick_key = format!("twake:{}:{minute_stamp}", side.as_str());
                    if self.fired_minute_keys.insert(wake_tick_key) {
                        let start_f = self
                            .state
                            .wake_start_temp(side, &alarm_key, day_sched.on_temp_f)
                            .await;
                        let action = evaluate_thermal_wake(
                            &day_sched.alarm,
                            effective_alarm_time,
                            hhmm,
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
                                self.state
                                    .apply_thermal_wake_step(side, &alarm_key, "ramp", Some(temp_f))
                                    .await;
                            }
                            ThermalWakeAction::Peak { temp_f } => {
                                tracing::info!(
                                    side = side.as_str(),
                                    time = %hhmm,
                                    temp_f,
                                    "Thermal wake peak reached"
                                );
                                self.state
                                    .apply_thermal_wake_step(side, &alarm_key, "hold", Some(temp_f))
                                    .await;
                            }
                            ThermalWakeAction::Hold => {
                                self.state
                                    .apply_thermal_wake_step(side, &alarm_key, "hold", None)
                                    .await;
                            }
                            ThermalWakeAction::Finish => {
                                tracing::info!(
                                    side = side.as_str(),
                                    time = %hhmm,
                                    "Thermal wake hold finished; turning side off"
                                );
                                self.state.end_thermal_wake(side, true, false).await;
                            }
                        }
                    }
                }
            }
        }

        // 2a-bis. Pre-connect paired Bluetooth speaker 1 minute before alarm.time so it wakes cleanly.
        if day_sched.alarm.enabled && day_sched.alarm.audio_alarm {
            if let (Some(now_m), Some(alarm_m)) =
                (parse_hhmm(hhmm), parse_hhmm(effective_alarm_time))
            {
                if (alarm_m + 1440 - now_m) % 1440 == 1 {
                    let pkey = format!("audio_pre:{}:{minute_stamp}", side.as_str());
                    if self.fired_minute_keys.insert(pkey) {
                        self.state.preconnect_audio().await;
                    }
                }
            }
        }

        // 2b. Multi-wave vibration + Bluetooth audio alarm (wave 1 at effective_alarm_time,
        // follow-up waves every repeat_interval_minutes until dismissed or bed exit).
        if let Some((wave, rel_min)) =
            evaluate_alarm_wave(&day_sched.alarm, effective_alarm_time, hhmm)
        {
            let alarm_dt = local - chrono::Duration::minutes(i64::from(rel_min));
            let alarm_key = format!(
                "{}-{:02}-{:02} {}",
                alarm_dt.year(),
                alarm_dt.month(),
                alarm_dt.day(),
                effective_alarm_time
            );
            let dismissed = self.state.is_alarm_dismissed(side, &alarm_key).await;
            let allow_wave = !dismissed && (wave == 1 || present);
            if allow_wave {
                let key = format!("alarm:{}:{minute_stamp}", side.as_str());
                if self.fired_minute_keys.insert(key) {
                    if wave == 1 && !day_sched.alarm.thermal_wake && !sched_set_temp {
                        if let Some(alarm_temp) = day_sched.alarm.temp_f {
                            self.state
                                .set_side_thermal(side, Some(true), Some(alarm_temp))
                                .await;
                        }
                    }
                    if day_sched.alarm.intensity > 0 || day_sched.alarm.audio_alarm {
                        self.state.mark_alarm_wave_active(side, &alarm_key).await;
                    }
                    if day_sched.alarm.intensity > 0 {
                        let total_waves = day_sched.alarm.repeat_count.clamp(1, 8);
                        tracing::info!(
                            side = side.as_str(),
                            time = %hhmm,
                            wave,
                            total_waves,
                            intensity = day_sched.alarm.intensity,
                            "Triggering scheduled vibration alarm"
                        );
                        self.state
                            .trigger_vibrate(
                                side,
                                day_sched.alarm.intensity,
                                day_sched.alarm.pattern,
                                day_sched.alarm.duration_secs,
                                true,
                            )
                            .await;
                    }
                    if day_sched.alarm.audio_alarm {
                        tracing::info!(
                            side = side.as_str(),
                            time = %hhmm,
                            wave,
                            duration_secs = day_sched.alarm.duration_secs,
                            "Triggering Bluetooth audio alarm chime"
                        );
                        self.state
                            .trigger_audio_alarm(
                                day_sched.alarm.duration_secs,
                                day_sched.alarm.audio_sound.as_deref(),
                            )
                            .await;
                    }
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DailyPrimeAction {
    None,
    Trigger,
    Deferred,
    Expired,
}

const PRIME_DEFER_WINDOW_HOURS: i64 = 3;

/// Guard scheduled daily prime so it never fires while someone is in bed, either side is
/// thermally active, or a prime is already running. Defers up to 3 hours until the bed is
/// empty and idle, then triggers once or expires cleanly.
pub fn evaluate_daily_prime(
    prime_enabled: bool,
    scheduled_hhmm: &str,
    now_hhmm: &str,
    schedule_hit_unfired: bool,
    bed_busy: bool,
    now_utc: DateTime<Utc>,
    deferred_until: &mut Option<DateTime<Utc>>,
) -> DailyPrimeAction {
    if !prime_enabled {
        *deferred_until = None;
        return DailyPrimeAction::None;
    }

    if scheduled_hhmm == now_hhmm && schedule_hit_unfired {
        if !bed_busy {
            *deferred_until = None;
            return DailyPrimeAction::Trigger;
        }
        *deferred_until = Some(now_utc + chrono::Duration::hours(PRIME_DEFER_WINDOW_HOURS));
        return DailyPrimeAction::Deferred;
    }

    if let Some(until) = *deferred_until {
        if now_utc > until {
            *deferred_until = None;
            return DailyPrimeAction::Expired;
        }
        if !bed_busy {
            *deferred_until = None;
            return DailyPrimeAction::Trigger;
        }
    }

    DailyPrimeAction::None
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

const DUAL_STAGGER_GAP_MINS: i32 = 20;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PreCoolPlan {
    pub total_lead_mins: u16,
    pub warm_lead_mins: u16,
    pub stagger_lead_mins: u16,
    pub reason: Option<String>,
}

/// Compute per-side `[Left, Right]` bedtime pre-cool lead times so dual-zone cooling
/// staggers across the shared Pod 4 heatsink instead of hitting Frozen's 50 °C throttle
/// knee simultaneously, and adds modest extra lead time on warm (>=73 °F) evenings.
pub fn compute_precool_plans(
    cfg: &Config,
    weekday: Weekday,
    now_utc: DateTime<Utc>,
    ambient_f: Option<f32>,
) -> [PreCoolPlan; 2] {
    let warm_lead: u16 = match ambient_f {
        Some(amb) if amb >= 77.0 => 20,
        Some(amb) if amb >= 73.0 => 10,
        _ => 0,
    };

    let side_cooling_start = |side: Side| -> Option<(i32, f32)> {
        let sc = cfg.side(side);
        if sc.away {
            return None;
        }
        let skipped = sc
            .overrides
            .skip_schedule_until
            .map(|until| now_utc < until)
            .unwrap_or(false);
        if skipped {
            return None;
        }
        let day = sc.schedule_for(weekday)?;
        if !day.enabled {
            return None;
        }
        let (start_hhmm, target_f) = match sc.schedule_mode {
            ScheduleMode::Fixed => (day.power_on.as_str(), day.on_temp_f),
            ScheduleMode::Adaptive => (sc.adaptive.prep_time.as_str(), sc.adaptive.entry_temp_f),
        };
        let is_cooling = match ambient_f {
            Some(amb) => target_f <= amb - 2.0,
            None => target_f <= 73.0,
        };
        if !is_cooling {
            return None;
        }
        Some((parse_hhmm(start_hhmm)?, target_f))
    };

    let left_cool = side_cooling_start(Side::Left);
    let right_cool = side_cooling_start(Side::Right);

    let warm = [
        if left_cool.is_some() { warm_lead } else { 0 },
        if right_cool.is_some() { warm_lead } else { 0 },
    ];
    let mut stagger = [0u16; 2];

    if let (Some((l_min, l_tgt)), Some((r_min, r_tgt))) = (left_cool, right_cool) {
        let diff = signed_min_diff(l_min, r_min);
        if diff.abs() < DUAL_STAGGER_GAP_MINS {
            let extra = (DUAL_STAGGER_GAP_MINS - diff.abs()) as u16;
            let shift_right = if diff > 0 {
                true
            } else if diff < 0 {
                false
            } else {
                // Identical start time: pull the cooler side down solo first (Left on tie).
                r_tgt + 0.25 < l_tgt
            };
            if shift_right {
                stagger[1] = extra;
            } else {
                stagger[0] = extra;
            }
        }
    }

    let make_plan = |i: usize| -> PreCoolPlan {
        let w = warm[i];
        let s = stagger[i];
        let total = w.saturating_add(s).min(60);
        let reason = match (s > 0, w > 0) {
            (true, true) => Some(format!("{total}m early · stagger + warm room")),
            (true, false) => Some(format!("{total}m early · dual stagger")),
            (false, true) => Some(format!("{total}m early · warm room")),
            (false, false) => None,
        };
        PreCoolPlan {
            total_lead_mins: total,
            warm_lead_mins: w,
            stagger_lead_mins: s,
            reason,
        }
    };
    [make_plan(0), make_plan(1)]
}

/// Returns `Some(rel_min)` in `-(lead_mins)..=0` if `now_hhmm` is inside the pre-cool
/// start window leading up to `nominal_hhmm` (midnight-wrap safe).
pub fn evaluate_precool_window(nominal_hhmm: &str, now_hhmm: &str, lead_mins: u16) -> Option<i32> {
    let nominal = parse_hhmm(nominal_hhmm)?;
    let now = parse_hhmm(now_hhmm)?;
    let rel = signed_min_diff(now, nominal);
    let lead = i32::from(lead_mins.min(60));
    if rel >= -lead && rel <= 0 {
        Some(rel)
    } else {
        None
    }
}

/// Evaluates exact-minute `power_off` or intermediate schedule `points` (excluding `power_on`,
/// which is handled by `evaluate_precool_window`).
pub fn evaluate_schedule_points_or_off(
    sched: &DaySchedule,
    hhmm: &str,
) -> Option<(bool, Option<f32>)> {
    if sched.power_off == hhmm {
        return Some((false, None));
    }
    for pt in &sched.points {
        if pt.time == hhmm {
            return Some((true, Some(pt.temp_f)));
        }
    }
    None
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
            audio_alarm: false,
            audio_sound: None,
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
            audio_alarm: false,
            audio_sound: None,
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

    #[test]
    fn staggers_dual_zone_cooling_and_adds_warm_room_lead() {
        let mut cfg = Config::default();
        let now = Utc::now();
        // Default config: Left Fixed 22:00 @ 69F, Right Fixed 22:00 @ 70F.
        // Switch Right to Adaptive 22:00 @ 70F (matches live Pod 4!).
        cfg.right.schedule_mode = ScheduleMode::Adaptive;
        cfg.right.adaptive.prep_time = "22:00".into();
        cfg.right.adaptive.entry_temp_f = 70.0;

        // Warm 74.6F room: both get 10m warm lead, Left (cooler 69F) gets +20m stagger = 30m!
        let plans = compute_precool_plans(&cfg, Weekday::Mon, now, Some(74.6));
        assert_eq!(plans[0].warm_lead_mins, 10);
        assert_eq!(plans[0].stagger_lead_mins, 20);
        assert_eq!(plans[0].total_lead_mins, 30);
        assert_eq!(plans[1].warm_lead_mins, 10);
        assert_eq!(plans[1].stagger_lead_mins, 0);
        assert_eq!(plans[1].total_lead_mins, 10);

        // Mild 72F room (below 73F warm-lead threshold, both sides >=2F below room):
        // no warm lead, only 20m stagger on Left!
        let plans_mild = compute_precool_plans(&cfg, Weekday::Mon, now, Some(72.0));
        assert_eq!(plans_mild[0].total_lead_mins, 20);
        assert_eq!(plans_mild[1].total_lead_mins, 0);

        // Cool 71F room: Right (70F) is only 1F below room so no dual-cooling contention -> no stagger.
        let plans_cool = compute_precool_plans(&cfg, Weekday::Mon, now, Some(71.0));
        assert_eq!(plans_cool[0].total_lead_mins, 0);
        assert_eq!(plans_cool[1].total_lead_mins, 0);

        // If Right is strictly cooler (66F vs 69F), Right leads instead!
        cfg.right.adaptive.entry_temp_f = 66.0;
        let plans_rcool = compute_precool_plans(&cfg, Weekday::Mon, now, Some(72.0));
        assert_eq!(plans_rcool[0].total_lead_mins, 0);
        assert_eq!(plans_rcool[1].total_lead_mins, 20);

        // If already >=20m apart (Left 22:00, Right 22:25), no stagger needed!
        cfg.right.adaptive.prep_time = "22:25".into();
        let plans_apart = compute_precool_plans(&cfg, Weekday::Mon, now, Some(72.0));
        assert_eq!(plans_apart[0].stagger_lead_mins, 0);
        assert_eq!(plans_apart[1].stagger_lead_mins, 0);

        // If one side is heating (82F) while the other cools (69F), no stagger needed!
        cfg.right.adaptive.prep_time = "22:00".into();
        cfg.right.adaptive.entry_temp_f = 82.0;
        let plans_heat = compute_precool_plans(&cfg, Weekday::Mon, now, Some(74.6));
        assert_eq!(plans_heat[0].stagger_lead_mins, 0);
        assert_eq!(plans_heat[0].warm_lead_mins, 10);
        assert_eq!(plans_heat[1].total_lead_mins, 0);

        // If one side is away, no stagger needed!
        cfg.right.adaptive.entry_temp_f = 68.0;
        cfg.left.away = true;
        let plans_away = compute_precool_plans(&cfg, Weekday::Mon, now, Some(74.6));
        assert_eq!(plans_away[0].total_lead_mins, 0);
        assert_eq!(plans_away[1].stagger_lead_mins, 0);
        assert_eq!(plans_away[1].warm_lead_mins, 10);

        // Window helper wraps cleanly across midnight!
        assert_eq!(evaluate_precool_window("00:10", "23:40", 30), Some(-30));
        assert_eq!(evaluate_precool_window("00:10", "23:39", 30), None);
        assert_eq!(evaluate_precool_window("00:10", "00:10", 30), Some(0));
        assert_eq!(evaluate_precool_window("00:10", "00:11", 30), None);
    }

    #[test]
    fn daily_prime_defers_while_bed_busy_and_fires_when_empty() {
        let t0 = Utc::now();
        let mut deferred = None;

        // 1. Empty & idle at 14:00 -> triggers immediately
        assert_eq!(
            evaluate_daily_prime(true, "14:00", "14:00", true, false, t0, &mut deferred),
            DailyPrimeAction::Trigger
        );
        assert!(deferred.is_none());

        // 2. Occupied (afternoon nap) at 14:00 -> defers for 3 hours
        assert_eq!(
            evaluate_daily_prime(true, "14:00", "14:00", true, true, t0, &mut deferred),
            DailyPrimeAction::Deferred
        );
        assert!(deferred.is_some());

        // Still napping 45m later -> silent wait (None)
        assert_eq!(
            evaluate_daily_prime(
                true,
                "14:00",
                "14:45",
                false,
                true,
                t0 + chrono::Duration::minutes(45),
                &mut deferred,
            ),
            DailyPrimeAction::None
        );
        assert!(deferred.is_some());

        // Nap ends at 15:10 -> triggers once and clears deferral
        assert_eq!(
            evaluate_daily_prime(
                true,
                "14:00",
                "15:10",
                false,
                false,
                t0 + chrono::Duration::minutes(70),
                &mut deferred,
            ),
            DailyPrimeAction::Trigger
        );
        assert!(deferred.is_none());

        // Next tick stays idle (does not double-fire)
        assert_eq!(
            evaluate_daily_prime(
                true,
                "14:00",
                "15:11",
                false,
                false,
                t0 + chrono::Duration::minutes(71),
                &mut deferred,
            ),
            DailyPrimeAction::None
        );

        // 3. Busy for >3 hours -> expires cleanly and never fires late into evening
        assert_eq!(
            evaluate_daily_prime(true, "14:00", "14:00", true, true, t0, &mut deferred),
            DailyPrimeAction::Deferred
        );
        assert_eq!(
            evaluate_daily_prime(
                true,
                "14:00",
                "17:01",
                false,
                true,
                t0 + chrono::Duration::minutes(181),
                &mut deferred,
            ),
            DailyPrimeAction::Expired
        );
        assert!(deferred.is_none());
        assert_eq!(
            evaluate_daily_prime(
                true,
                "14:00",
                "17:05",
                false,
                false,
                t0 + chrono::Duration::minutes(185),
                &mut deferred,
            ),
            DailyPrimeAction::None
        );

        // 4. Disabling prime clears any pending deferral
        assert_eq!(
            evaluate_daily_prime(true, "14:00", "14:00", true, true, t0, &mut deferred),
            DailyPrimeAction::Deferred
        );
        assert_eq!(
            evaluate_daily_prime(
                false,
                "14:00",
                "14:30",
                false,
                false,
                t0 + chrono::Duration::minutes(30),
                &mut deferred,
            ),
            DailyPrimeAction::None
        );
        assert!(deferred.is_none());
    }
}
