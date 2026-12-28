//! Property-based & stateful invariant tests powered by Hegel (`hegeltest`).
//!
//! Supplements Nocturne's deterministic unit tests and full-night `nocturne-replay`
//! benchmarks by fuzzing protocol parsers, checking thermal/schedule invariants across
//! midnight wraps, and driving `AdaptiveSideState` through randomized rule-based state
//! machine sequences (bed entry/exit, biometrics, manual taps, daemon checkpoint restarts,
//! and thermal wake dismissals).
//!
//! SPDX-License-Identifier: GPL-3.0-only

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration as StdDuration, Instant};

use chrono::{DateTime, Duration, Timelike, Utc};
use hegel::generators as gs;
use hegel::{Generator, TestCase};

use nocturne::adaptive::{
    compute_macro_sleep_temp, AdaptiveInputs, AdaptiveSideState, SleepStage,
};
use nocturne::cascade::{CascadeInputs, ThermalCascade};
use nocturne::config::{AdaptiveConfig, AlarmConfig, AlarmPattern};
use nocturne::protocol::frame::{encode_frame, FrameDecoder, FRAME_ESCAPE, FRAME_START};
use nocturne::protocol::{frozen, sensor};
use nocturne::scheduler::{
    evaluate_alarm_wave, evaluate_daily_prime, evaluate_thermal_wake, DailyPrimeAction,
    ThermalWakeAction,
};
use nocturne::spool::{read_segment_since, RawSpool};

fn fmt_hhmm(mins: i32) -> String {
    let m = mins.rem_euclid(1440);
    format!("{:02}:{:02}", m / 60, m % 60)
}

#[hegel::test]
fn hdlc_frame_roundtrip_survives_escaping_garbage_and_arbitrary_chunking(tc: TestCase) {
    let payloads = tc.draw(
        gs::vecs(gs::vecs(gs::integers::<u8>()).min_size(1).max_size(255))
            .min_size(1)
            .max_size(12),
    );
    let garbage = tc.draw(
        gs::vecs(
            gs::integers::<u8>().filter(|&b| b != FRAME_START && b != FRAME_ESCAPE),
        )
        .max_size(32),
    );
    let chunk_size = tc.draw(gs::integers::<usize>().min_value(1).max_value(37));

    let mut wire = Vec::new();
    wire.extend_from_slice(&garbage);
    for p in &payloads {
        wire.extend_from_slice(&encode_frame(p));
    }

    let mut dec = FrameDecoder::new();
    let mut out = Vec::new();
    for chunk in wire.chunks(chunk_size) {
        dec.push(chunk);
        while let Some(frame) = dec.next_payload() {
            out.push(frame);
        }
    }

    assert_eq!(out, payloads);
}

#[hegel::test]
fn protocol_decoders_never_panic_on_arbitrary_bytes(tc: TestCase) {
    // Bias tag byte toward known opcodes half the time so Hegel explores deep parser branches.
    let use_known_tag = tc.draw(gs::booleans());
    let mut buf = tc.draw(gs::vecs(gs::integers::<u8>()).max_size(160));
    if use_known_tag && !buf.is_empty() {
        let tag = tc.draw(gs::sampled_from(vec![
            0x01u8, 0x02, 0x10, 0x21, 0x28, 0x2B, 0x2C, 0x2E, 0x2F, 0x33, 0x34, 0x35, 0x41,
            0x81, 0x82, 0x90, 0xC1, 0xF0, 0xFF,
        ]));
        buf[0] = tag;
    }

    if let Some(sensor::SensorPacket::Message {
        ambient: Some(a), ..
    }) = sensor::parse_packet(&buf)
    {
        assert!(a.temp_c.is_finite() && a.humidity_pct.is_finite());
    }
    if let Some(frozen::FrozenPacket::Temperatures(t)) = frozen::parse_packet(&buf) {
        assert!(t.left_c.is_finite() && t.right_c.is_finite() && t.heatsink_c.is_finite());
    }
}

#[hegel::test]
fn thermal_wake_and_alarm_waves_obey_bounds_and_midnight_wrap(tc: TestCase) {
    let alarm_min = tc.draw(gs::integers::<i32>().min_value(0).max_value(1439));
    let ramp_mins = tc.draw(gs::integers::<u16>().min_value(0).max_value(120));
    let hold_mins = tc.draw(gs::integers::<u16>().min_value(0).max_value(120));
    let start_f = tc.draw(gs::integers::<i32>().min_value(55).max_value(110)) as f32;
    let peak_f = tc.draw(gs::integers::<i32>().min_value(55).max_value(110)) as f32;
    let repeat_count = tc.draw(gs::integers::<u8>().min_value(1).max_value(8));
    let repeat_interval = tc.draw(gs::integers::<u8>().min_value(1).max_value(30));

    let alarm_hhmm = fmt_hhmm(alarm_min);
    let alarm = AlarmConfig {
        enabled: true,
        time: alarm_hhmm.clone(),
        intensity: 80,
        pattern: AlarmPattern::Double,
        duration_secs: 60,
        thermal_wake: true,
        temp_f: Some(peak_f),
        ramp_minutes: ramp_mins,
        hold_minutes: hold_mins,
        repeat_count,
        repeat_interval_minutes: u16::from(repeat_interval),
        audio_alarm: false,
        audio_sound: None,
    };

    // Sweep relative minutes across the ramp and verify monotonicity & strict [55, 110] bounds.
    let mut prev_temp: Option<f32> = None;
    for rel in -(i32::from(ramp_mins))..=0 {
        let now = fmt_hhmm(alarm_min + rel);
        let (action, got_rel) =
            evaluate_thermal_wake(&alarm, &alarm_hhmm, &now, start_f).expect("in ramp/peak");
        assert_eq!(got_rel, rel);
        let temp = match action {
            ThermalWakeAction::Ramp { temp_f } if rel < 0 => temp_f,
            ThermalWakeAction::Peak { temp_f } if rel == 0 => temp_f,
            other => panic!("unexpected action {other:?} at rel={rel}"),
        };
        assert!((55.0..=110.0).contains(&temp));
        if let Some(p) = prev_temp {
            if peak_f >= start_f {
                assert!(temp >= p, "ramp must be non-decreasing: {p} -> {temp}");
            } else {
                assert!(temp <= p, "ramp must be non-increasing: {p} -> {temp}");
            }
        }
        prev_temp = Some(temp);
    }

    // Finish fires strictly once at max(hold, 1) minutes after alarm.
    let end_rel = i32::from(hold_mins).max(1);
    assert_eq!(
        evaluate_thermal_wake(&alarm, &alarm_hhmm, &fmt_hhmm(alarm_min + end_rel), start_f),
        Some((ThermalWakeAction::Finish, end_rel))
    );

    // Repeating vibration alarm waves fire strictly 1..=repeat_count at exact interval multiples.
    let mut seen_waves = Vec::new();
    let max_rel = i32::from(repeat_count) * i32::from(repeat_interval) + 5;
    for rel in -2..=max_rel {
        if let Some((wave, got_rel)) =
            evaluate_alarm_wave(&alarm, &alarm_hhmm, &fmt_hhmm(alarm_min + rel))
        {
            assert_eq!(got_rel, rel);
            seen_waves.push(wave);
        }
    }
    let expected: Vec<u8> = (1..=repeat_count).collect();
    assert_eq!(seen_waves, expected);
}

#[hegel::test]
fn thermal_cascade_never_violates_dew_floor_or_heats_empty_yielding_side(tc: TestCase) {
    let mut cascade = ThermalCascade::default();
    let mut now = Instant::now();
    let steps = tc.draw(gs::integers::<usize>().min_value(1).max_value(25));

    for _ in 0..steps {
        let dt_secs = tc.draw(gs::integers::<u64>().min_value(1).max_value(30));
        now += StdDuration::from_secs(dt_secs);

        let target_f = tc.draw(gs::integers::<i32>().min_value(55).max_value(110)) as f32;
        let return_f = tc.draw(gs::integers::<i32>().min_value(55).max_value(110)) as f32;
        let dew_point_f = tc
            .draw(gs::optional(gs::integers::<i32>().min_value(35).max_value(72)))
            .map(|v| v as f32);
        let heatsink_c = tc
            .draw(gs::optional(gs::integers::<i32>().min_value(20).max_value(60)))
            .map(|v| v as f32);
        let present = tc.draw(gs::booleans());
        let partner_cooling = tc.draw(gs::booleans());
        let partner_present = tc.draw(gs::booleans());
        let partner_err = tc.draw(gs::integers::<i32>().min_value(0).max_value(15)) as f32;

        let safe_floor = dew_point_f
            .map(|dp| (dp + 3.0).clamp(55.0, 75.0))
            .unwrap_or(55.0);

        if let Some(wire) = cascade.step(CascadeInputs {
            now,
            enabled: true,
            target_f,
            return_f,
            supply_f: None,
            dew_point_f,
            present,
            partner_cooling,
            partner_present,
            partner_cooling_err_f: partner_err,
            heatsink_c,
        }) {
            assert!(wire.is_finite());
            assert!((55.0..=110.0).contains(&wire));
            assert!(
                wire + 0.05 >= safe_floor,
                "wire target {wire} violated dew-point safe floor {safe_floor}"
            );
            if cascade.is_yielding() {
                assert!(
                    wire <= return_f + 0.15 || wire <= safe_floor + 0.15,
                    "empty-side yield heated above return temp: wire={wire} return={return_f}"
                );
            }
        }
    }
}

#[hegel::test]
fn adaptive_macro_arc_stays_inside_configured_envelope(tc: TestCase) {
    let entry_f = tc.draw(gs::integers::<i32>().min_value(55).max_value(110)) as f32;
    let deep_f = tc.draw(gs::integers::<i32>().min_value(55).max_value(110)) as f32;
    let late_f = tc.draw(gs::integers::<i32>().min_value(55).max_value(110)) as f32;
    let asleep_min = tc.draw(gs::integers::<i32>().min_value(0).max_value(720)) as f32;

    let cfg = AdaptiveConfig {
        entry_temp_f: entry_f,
        deep_temp_f: deep_f,
        late_temp_f: late_f,
        ..AdaptiveConfig::default()
    };

    let lo = entry_f.min(deep_f).min(late_f);
    let hi = entry_f.max(deep_f).max(late_f);
    let t = compute_macro_sleep_temp(&cfg, Some(asleep_min));
    assert!(t.is_finite());
    assert!(
        t >= lo - 1e-4 && t <= hi + 1e-4,
        "macro temp {t} escaped [{lo}, {hi}] at asleep_min={asleep_min}"
    );
    assert_eq!(compute_macro_sleep_temp(&cfg, None), entry_f);
    assert_eq!(compute_macro_sleep_temp(&cfg, Some(120.0)), deep_f);
    assert_eq!(compute_macro_sleep_temp(&cfg, Some(450.0)), late_f);
}

#[hegel::test]
fn daily_prime_never_triggers_while_bed_is_busy(tc: TestCase) {
    let mut now = Utc::now();
    let mut deferred = None;
    let scheduled = "14:00";
    let steps = tc.draw(gs::integers::<usize>().min_value(1).max_value(40));

    for idx in 0..steps {
        let dt_mins = tc.draw(gs::integers::<i64>().min_value(1).max_value(30));
        now += Duration::minutes(dt_mins);
        let prime_enabled = tc.draw(gs::booleans());
        let bed_busy = tc.draw(gs::booleans());
        let hit = idx == 0 && prime_enabled;
        let hhmm = if hit { scheduled } else { "14:15" };

        let action = evaluate_daily_prime(
            prime_enabled,
            scheduled,
            hhmm,
            hit,
            bed_busy,
            now,
            &mut deferred,
        );
        if bed_busy || !prime_enabled {
            assert_ne!(
                action,
                DailyPrimeAction::Trigger,
                "daily prime must never trigger while busy or disabled"
            );
        }
    }
}

#[derive(Default)]
struct StepTick {
    present: bool,
    manual_delta_f: f32,
    hr: Option<f32>,
    br: Option<f32>,
    br_r: Option<f32>,
    mot5: f32,
    ext_offset: f32,
    ext_stage: Option<SleepStage>,
    ambient_f: Option<f32>,
}

struct AdaptiveMachine {
    cfg: AdaptiveConfig,
    st: AdaptiveSideState,
    now: DateTime<Utc>,
    seq: u64,
    wake_ended_gen: u64,
    manual_off_at: Option<DateTime<Utc>>,
    last_target: Option<f32>,
    last_target_at: Option<DateTime<Utc>>,
    last_step_had_manual_tap: bool,
    last_step_restarted: bool,
    was_active_before: bool,
    last_power_on: bool,
    last_power_off: bool,
}

impl AdaptiveMachine {
    fn new(cfg: AdaptiveConfig, start_hour: u32) -> Self {
        let base = DateTime::parse_from_rfc3339("2026-12-27T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
            + Duration::hours(i64::from(start_hour));
        Self {
            cfg,
            st: AdaptiveSideState::default(),
            now: base,
            seq: 0,
            wake_ended_gen: 0,
            manual_off_at: None,
            last_target: None,
            last_target_at: None,
            last_step_had_manual_tap: false,
            last_step_restarted: false,
            was_active_before: false,
            last_power_on: false,
            last_power_off: false,
        }
    }

    fn hhmm(&self) -> String {
        format!("{:02}:{:02}", self.now.hour(), self.now.minute())
    }

    fn step_with(&mut self, tick: StepTick) {
        self.was_active_before = self.st.is_active();
        self.last_step_had_manual_tap = tick.manual_delta_f.abs() >= 0.25;
        self.last_step_restarted = false;
        self.seq += 1;
        let hhmm = self.hhmm();
        let dec = self.st.step(AdaptiveInputs {
            cfg: &self.cfg,
            now_utc: self.now,
            local_hhmm: &hhmm,
            power_off_hhmm: "10:00",
            day_enabled: true,
            is_on: false,
            present: tick.present,
            restlessness_5m: tick.mot5,
            motion_mature_5m: true,
            fresh_hr_bpm: tick.hr,
            fresh_hr_seq: self.seq,
            fresh_br_rpm: tick.br,
            fresh_br_r: tick.br_r,
            fresh_br_seq: self.seq,
            ambient_f: tick.ambient_f,
            ambient_humidity_pct: Some(50.0),
            thermal_wake_active: false,
            wake_ended_gen: self.wake_ended_gen,
            manual_off_at: self.manual_off_at,
            manual_delta_f: tick.manual_delta_f,
            external_offset_f: tick.ext_offset,
            external_stage: tick.ext_stage,
            external_reason: None,
            prep_lead_mins: 0,
            prep_lead_reason: None,
        });
        self.last_power_on = dec.power_on;
        self.last_power_off = dec.power_off;

        // Check automatic slew limit when continuously active in a sleep session without a manual tap.
        if self.was_active_before
            && self.st.bed_entry_at.is_some()
            && !self.last_step_had_manual_tap
            && dec.power_on
        {
            if let (Some(prev_t), Some(prev_at), Some(cur_t)) =
                (self.last_target, self.last_target_at, dec.target_temp_f)
            {
                let dt_secs = (self.now - prev_at).num_seconds().max(0) as f32;
                // Allow 5.0 F/hr auto slew + 0.5 F half-degree rounding margin + ambient step on prep->entry.
                let max_allowed = dt_secs * (5.0 / 3600.0) + 1.0;
                assert!(
                    (cur_t - prev_t).abs() <= max_allowed,
                    "slew limit exceeded: {prev_t} -> {cur_t} over {dt_secs}s (max {max_allowed})"
                );
            }
        }

        if dec.power_on && self.st.bed_entry_at.is_some() {
            self.last_target = dec.target_temp_f;
            self.last_target_at = Some(self.now);
        } else if !self.st.is_active() {
            self.last_target = None;
            self.last_target_at = None;
        }
    }
}

#[hegel::state_machine]
impl AdaptiveMachine {
    #[rule(weight = 5)]
    fn tick_present(&mut self, tc: TestCase) {
        let dt_mins = tc.draw(gs::integers::<i64>().min_value(1).max_value(15));
        self.now += Duration::minutes(dt_mins);
        let hr = tc
            .draw(gs::optional(gs::integers::<i32>().min_value(42).max_value(110)))
            .map(|v| v as f32);
        let br = tc
            .draw(gs::optional(gs::integers::<i32>().min_value(8).max_value(26)))
            .map(|v| v as f32);
        let br_r = tc
            .draw(gs::optional(gs::integers::<i32>().min_value(10).max_value(95)))
            .map(|v| v as f32 / 100.0);
        let mot5 = tc.draw(gs::integers::<i32>().min_value(0).max_value(60)) as f32;
        let ext_offset = tc.draw(gs::integers::<i32>().min_value(-8).max_value(8)) as f32;
        let ext_stage = tc.draw(gs::optional(gs::sampled_from(vec![
            SleepStage::Awake,
            SleepStage::Light,
            SleepStage::Deep,
            SleepStage::Rem,
        ])));
        let amb = tc
            .draw(gs::optional(gs::integers::<i32>().min_value(60).max_value(82)))
            .map(|v| v as f32);
        self.step_with(StepTick {
            present: true,
            hr,
            br,
            br_r,
            mot5,
            ext_offset,
            ext_stage,
            ambient_f: amb,
            ..StepTick::default()
        });
    }

    #[rule(weight = 2)]
    fn tick_empty(&mut self, tc: TestCase) {
        let dt_mins = tc.draw(gs::integers::<i64>().min_value(1).max_value(25));
        self.now += Duration::minutes(dt_mins);
        self.step_with(StepTick {
            ambient_f: Some(72.0),
            ..StepTick::default()
        });
    }

    #[rule(weight = 2)]
    fn manual_tap(&mut self, tc: TestCase) {
        self.now += Duration::seconds(10);
        let delta = tc.draw(gs::sampled_from(vec![-2.0f32, -1.0, 1.0, 2.0]));
        self.step_with(StepTick {
            present: true,
            manual_delta_f: delta,
            hr: Some(62.0),
            br: Some(14.0),
            br_r: Some(0.55),
            mot5: 5.0,
            ambient_f: Some(70.0),
            ..StepTick::default()
        });
    }

    #[rule(weight = 1)]
    fn daemon_restart_via_checkpoint(&mut self, _tc: TestCase) {
        let cp = self.st.checkpoint();
        let json = serde_json::to_string(&cp).expect("checkpoint serializes");
        let back = serde_json::from_str(&json).expect("checkpoint deserializes");
        self.st = AdaptiveSideState::from_checkpoint(back, self.now);
        self.last_step_restarted = true;
        // Re-anchor slew clock cleanly across simulated restart.
        self.last_target_at = Some(self.now);
    }

    #[rule(weight = 1)]
    fn wake_dismissed(&mut self, _tc: TestCase) {
        self.now += Duration::seconds(5);
        self.wake_ended_gen += 1;
        self.step_with(StepTick {
            present: true,
            hr: Some(65.0),
            br: Some(15.0),
            br_r: Some(0.40),
            mot5: 10.0,
            ambient_f: Some(70.0),
            ..StepTick::default()
        });
        assert!(!self.st.is_active(), "wake dismissal must end active session");
    }

    #[rule(weight = 1)]
    fn manual_power_off(&mut self, _tc: TestCase) {
        self.now += Duration::seconds(5);
        self.manual_off_at = Some(self.now);
        self.step_with(StepTick {
            present: true,
            hr: Some(65.0),
            br: Some(15.0),
            br_r: Some(0.40),
            mot5: 10.0,
            ambient_f: Some(70.0),
            ..StepTick::default()
        });
        assert!(!self.st.is_active(), "manual off must end active session");
    }

    #[invariant(always_run)]
    fn safety_invariants(&self, _tc: TestCase) {
        assert!(
            !(self.last_power_on && self.last_power_off),
            "cannot request both power_on and power_off"
        );
        assert!(
            (-6.0..=6.0).contains(&self.st.manual_trim_f),
            "manual_trim_f out of bounds: {}",
            self.st.manual_trim_f
        );
        assert!(
            (-2.0..=2.0).contains(&self.st.restless_offset_f),
            "restless_offset_f out of bounds: {}",
            self.st.restless_offset_f
        );
        if let Some(t) = self.last_target {
            assert!(t.is_finite(), "non-finite target temperature");
            assert!((55.0..=110.0).contains(&t), "target out of safe bounds: {t}");
            let doubled = (t * 2.0).round();
            assert!((t * 2.0 - doubled).abs() < 1e-4, "target not half-degree quantized: {t}");
        }
    }
}

#[hegel::test]
fn adaptive_state_machine_preserves_safety_and_slew_invariants(tc: TestCase) {
    let entry_f = tc.draw(gs::integers::<i32>().min_value(60).max_value(95)) as f32;
    let deep_f = tc.draw(gs::integers::<i32>().min_value(58).max_value(95)) as f32;
    let late_f = tc.draw(gs::integers::<i32>().min_value(60).max_value(98)) as f32;
    let start_hour = tc.draw(gs::integers::<u32>().min_value(21).max_value(23));

    let cfg = AdaptiveConfig {
        prep_time: "22:00".into(),
        prep_timeout_minutes: 120,
        entry_temp_f: entry_f,
        deep_temp_f: deep_f,
        late_temp_f: late_f,
        empty_off_minutes: 20,
        min_sleep_minutes: 180,
        ambient_comp: true,
        restlessness_guard: true,
    };

    let machine = AdaptiveMachine::new(cfg, start_hour);
    hegel::stateful::machine(machine).steps(30).run(tc);
}

static SPOOL_PBT_SEQ: AtomicU64 = AtomicU64::new(0);

#[hegel::test]
fn raw_spool_preserves_exact_suffix_and_bounds_across_restarts(tc: TestCase) {
    let id = SPOOL_PBT_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("nocturne-hegel-spool-{}-{id}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);

    let max_bytes = tc.draw(gs::integers::<u64>().min_value(1024).max_value(4096));
    let seg_bytes = tc.draw(gs::integers::<u64>().min_value(128).max_value(1024));
    let n_events = tc.draw(gs::integers::<usize>().min_value(1).max_value(50));

    let mut spool = RawSpool::open(dir.clone(), max_bytes, seg_bytes);
    let mut ts: i64 = 1_700_000_000_000;
    let mut written: Vec<(i64, String)> = Vec::with_capacity(n_events);

    for idx in 0..n_events {
        let dt = tc.draw(gs::integers::<i64>().min_value(0).max_value(500));
        ts += dt;
        let restart_here = tc.draw(gs::integers::<u8>().min_value(0).max_value(7)) == 0;
        if restart_here {
            spool = RawSpool::open(dir.clone(), max_bytes, seg_bytes);
        }
        let line = format!(r#"{{"t":"tap","ts":{ts},"side":"left","count":{idx}}}"#);
        spool.append_json(ts, &line).expect("append_json");
        written.push((ts, line));
    }

    // Re-open one final time to guarantee replay works right after daemon restart.
    let reopened = RawSpool::open(dir.clone(), max_bytes, seg_bytes);
    let (_seg_count, total_bytes) = reopened.stats();
    assert!(
        total_bytes <= max_bytes + seg_bytes,
        "spool exceeded ring budget: total={total_bytes} max={max_bytes} seg={seg_bytes}"
    );

    let mut retained = Vec::new();
    for seg in reopened.segments_since(0) {
        retained.extend(read_segment_since(&seg, 0));
    }
    assert!(!retained.is_empty(), "spool must retain at least the newest events");
    let suffix_start = written.len() - retained.len();
    assert_eq!(
        retained,
        written[suffix_start..],
        "retained events must be an exact gap-free, duplicate-free suffix"
    );

    let (oldest, newest) = reopened.bounds();
    assert_eq!(oldest, Some(retained[0].0));
    assert_eq!(newest, Some(retained.last().unwrap().0));

    // Draw an arbitrary cursor around the written window and verify exact `ts > since_ts` replay.
    let cursor_idx = tc.draw(gs::integers::<usize>().min_value(0).max_value(written.len() - 1));
    let cursor_offset = tc.draw(gs::integers::<i64>().min_value(-1).max_value(1));
    let since_ts = written[cursor_idx].0 + cursor_offset;

    let mut replayed = Vec::new();
    for seg in reopened.segments_since(since_ts) {
        replayed.extend(read_segment_since(&seg, since_ts));
    }
    let expected: Vec<(i64, String)> = retained
        .into_iter()
        .filter(|(t, _)| *t > since_ts)
        .collect();
    assert_eq!(
        replayed, expected,
        "replay since {since_ts} must match exact retained suffix"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
