//! On-device timezone-aware scheduler for weekly thermal curves, vibration alarms & daily priming.
//! Runs completely offline with zero dependency on Home Assistant or cloud servers.
//! SPDX-License-Identifier: GPL-3.0-only

use std::collections::HashSet;
use std::time::Duration;

use chrono::{Datelike, Timelike, Utc};
use tokio::time;

use crate::config::{DaySchedule, Side};
use crate::state::AppState;

pub fn spawn(state: AppState) {
    tokio::spawn(async move {
        let mut fired_minute_keys: HashSet<String> = HashSet::new();
        let mut last_minute_stamp = String::new();
        let mut tick = time::interval(Duration::from_secs(5));

        loop {
            tick.tick().await;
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

            // 1. Daily priming
            if snap.config.prime.enabled && snap.config.prime.time == hhmm {
                let key = format!("prime:{minute_stamp}");
                if fired_minute_keys.insert(key) {
                    tracing::info!(time = %hhmm, "Triggering scheduled daily prime");
                    state.trigger_prime().await;
                }
            }

            // 2. Per-side schedules & alarms
            for side in [Side::Left, Side::Right] {
                let side_cfg = snap.config.side(side);
                if side_cfg.away {
                    continue;
                }
                let Some(day_sched) = side_cfg.schedule_for(local.weekday()) else {
                    continue;
                };
                if !day_sched.enabled {
                    continue;
                }

                let skip_sched = side_cfg
                    .overrides
                    .skip_schedule_until
                    .map(|until| now_utc < until)
                    .unwrap_or(false);

                let mut sched_set_temp = false;
                if !skip_sched {
                    if let Some((on, temp_f)) = evaluate_schedule_trigger(day_sched, &hhmm) {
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

                    if effective_alarm_time == hhmm {
                        let key = format!("alarm:{}:{minute_stamp}", side.as_str());
                        if fired_minute_keys.insert(key) {
                            tracing::info!(
                                side = side.as_str(),
                                time = %hhmm,
                                intensity = day_sched.alarm.intensity,
                                "Triggering scheduled vibration alarm"
                            );
                            // Don't overwrite an explicit thermal schedule point at the same minute
                            // (e.g. a manual 110F heat-alarm step at 08:00).
                            if !sched_set_temp {
                                if let Some(alarm_temp) = day_sched.alarm.temp_f {
                                    state.set_side_thermal(side, Some(true), Some(alarm_temp)).await;
                                }
                            }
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
    });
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
    use crate::config::TempPoint;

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
}
