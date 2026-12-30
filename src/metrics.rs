//! Zero-dependency Prometheus text exposition (`/metrics`) for the Pod 4 daemon.
//! SPDX-License-Identifier: GPL-3.0-only

use std::fmt::Write;

use chrono::Utc;

use crate::config::ScheduleMode;
use crate::state::{AppState, SideRuntime, StateSnapshot};

pub const CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";

#[derive(Debug, Clone, Copy, Default)]
pub struct RuntimeMetricsMeta {
    pub ws_clients: usize,
    pub raw_subscribers: usize,
    pub spool_segments: usize,
    pub spool_bytes: u64,
    pub spool_oldest_ms: Option<i64>,
    pub spool_newest_ms: Option<i64>,
}

impl RuntimeMetricsMeta {
    pub fn from_state(state: &AppState) -> Self {
        let (spool_segments, spool_bytes) = state.raw_spool.stats();
        let (spool_oldest_ms, spool_newest_ms) = state.raw_spool.bounds();
        Self {
            ws_clients: state.events_tx.receiver_count(),
            raw_subscribers: state.raw_tx.receiver_count(),
            spool_segments,
            spool_bytes,
            spool_oldest_ms,
            spool_newest_ms,
        }
    }
}

fn escape_label_value(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    for ch in v.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            _ => out.push(ch),
        }
    }
    out
}

fn fmt_labels(labels: &[(&str, &str)]) -> String {
    if labels.is_empty() {
        return String::new();
    }
    let mut out = String::from("{");
    for (idx, (k, v)) in labels.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        let _ = write!(out, "{k}=\"{}\"", escape_label_value(v));
    }
    out.push('}');
    out
}

#[derive(Debug, Clone, Copy)]
enum Val {
    F32(f32),
    F64(f64),
    U64(u64),
}

impl Val {
    fn is_finite(self) -> bool {
        match self {
            Self::F32(v) => v.is_finite(),
            Self::F64(v) => v.is_finite(),
            Self::U64(_) => true,
        }
    }

    fn write_to(self, buf: &mut String) {
        match self {
            Self::F32(v) => {
                let _ = write!(buf, "{v}");
            }
            Self::F64(v) => {
                let _ = write!(buf, "{v}");
            }
            Self::U64(v) => {
                let _ = write!(buf, "{v}");
            }
        }
    }
}

impl From<f32> for Val {
    fn from(v: f32) -> Self {
        Self::F32(v)
    }
}

impl From<f64> for Val {
    fn from(v: f64) -> Self {
        Self::F64(v)
    }
}

impl From<u64> for Val {
    fn from(v: u64) -> Self {
        Self::U64(v)
    }
}

impl From<u16> for Val {
    fn from(v: u16) -> Self {
        Self::U64(u64::from(v))
    }
}

impl From<usize> for Val {
    fn from(v: usize) -> Self {
        Self::U64(v as u64)
    }
}

fn write_header(buf: &mut String, name: &str, help: &str, kind: &str) {
    let _ = writeln!(buf, "# HELP {name} {help}");
    let _ = writeln!(buf, "# TYPE {name} {kind}");
}

fn write_gauge(buf: &mut String, name: &str, help: &str, value: impl Into<Val>) {
    let v = value.into();
    if !v.is_finite() {
        return;
    }
    write_header(buf, name, help, "gauge");
    let _ = write!(buf, "{name} ");
    v.write_to(buf);
    buf.push('\n');
}

fn write_gauge_opt<T: Into<Val>>(buf: &mut String, name: &str, help: &str, value: Option<T>) {
    if let Some(v) = value {
        write_gauge(buf, name, help, v);
    }
}

fn write_gauge_samples(
    buf: &mut String,
    name: &str,
    help: &str,
    samples: &[(Vec<(&str, &str)>, Val)],
) {
    let valid: Vec<&(Vec<(&str, &str)>, Val)> =
        samples.iter().filter(|(_, v)| v.is_finite()).collect();
    if valid.is_empty() {
        return;
    }
    write_header(buf, name, help, "gauge");
    for (labels, value) in valid {
        let lbl = fmt_labels(labels);
        let _ = write!(buf, "{name}{lbl} ");
        value.write_to(buf);
        buf.push('\n');
    }
}

fn bool_val(b: bool) -> Val {
    Val::U64(u64::from(b))
}

fn schedule_mode_str(mode: ScheduleMode) -> &'static str {
    match mode {
        ScheduleMode::Fixed => "fixed",
        ScheduleMode::Adaptive => "adaptive",
    }
}

/// Render a full Prometheus text exposition payload from a `StateSnapshot` and runtime metadata.
pub fn render(snap: &StateSnapshot, meta: RuntimeMetricsMeta) -> String {
    let mut out = String::with_capacity(8192);

    // Daemon info, uptime, clients, and tmpfs ring spool
    write_gauge_samples(
        &mut out,
        "nocturne_info",
        "Nocturne daemon build metadata.",
        &[(vec![("version", snap.version.as_str())], Val::U64(1))],
    );
    write_gauge(
        &mut out,
        "nocturne_uptime_seconds",
        "Daemon uptime in seconds.",
        snap.uptime_secs,
    );
    write_gauge(
        &mut out,
        "nocturne_mock_mode",
        "Whether Nocturne is running in mock Pod 4 simulation mode (1=mock, 0=real hardware).",
        bool_val(snap.mock_mode),
    );
    write_gauge(
        &mut out,
        "nocturne_ws_clients",
        "Active UI /ws WebSocket subscribers.",
        meta.ws_clients,
    );
    write_gauge(
        &mut out,
        "nocturne_raw_subscribers",
        "Active /ws/raw broadcast subscribers (includes internal tmpfs spool writer).",
        meta.raw_subscribers,
    );
    write_gauge(
        &mut out,
        "nocturne_brain_status_present",
        "Whether a fresh companion brain status snapshot is cached in RAM (1=yes, 0=no).",
        bool_val(snap.brain.is_some()),
    );
    write_gauge(
        &mut out,
        "nocturne_spool_segments",
        "Number of NDJSON segments currently retained in the tmpfs raw telemetry ring spool.",
        meta.spool_segments,
    );
    write_gauge(
        &mut out,
        "nocturne_spool_bytes",
        "Total bytes retained in the tmpfs raw telemetry ring spool.",
        meta.spool_bytes,
    );
    write_gauge_opt(
        &mut out,
        "nocturne_spool_oldest_timestamp_seconds",
        "Unix timestamp of the oldest event retained in the tmpfs raw telemetry ring spool.",
        meta.spool_oldest_ms.map(|ms| ms as f64 / 1000.0),
    );
    write_gauge_opt(
        &mut out,
        "nocturne_spool_newest_timestamp_seconds",
        "Unix timestamp of the newest event retained in the tmpfs raw telemetry ring spool.",
        meta.spool_newest_ms.map(|ms| ms as f64 / 1000.0),
    );

    // Hardware links, fans, heatsink, water, condensation, ambient, cap zones, piezo
    let hw = &snap.hardware;
    write_gauge(
        &mut out,
        "nocturne_hardware_frozen_link_up",
        "Whether the Frozen thermal MCU UART link is active (1=up, 0=down).",
        bool_val(hw.frozen_link),
    );
    write_gauge(
        &mut out,
        "nocturne_hardware_sensor_link_up",
        "Whether the cover Sensor MCU UART link is active (1=up, 0=down).",
        bool_val(hw.sensor_link),
    );
    write_gauge(
        &mut out,
        "nocturne_hardware_mqtt_connected",
        "Whether the optional Home Assistant MQTT bridge is connected (1=connected, 0=disconnected).",
        bool_val(hw.mqtt_connected),
    );
    write_gauge(
        &mut out,
        "nocturne_hardware_priming",
        "Whether the hub water priming cycle is currently running (1=priming, 0=idle).",
        bool_val(hw.priming),
    );
    write_gauge(
        &mut out,
        "nocturne_hardware_cap_calibrating",
        "Whether empty-bed capacitance baseline calibration is currently running.",
        bool_val(hw.cap_calibrating),
    );
    write_gauge_opt(
        &mut out,
        "nocturne_hardware_heatsink_temp_celsius",
        "Shared Peltier heatsink temperature in Celsius.",
        hw.heatsink_c,
    );
    write_gauge_opt(
        &mut out,
        "nocturne_hardware_top_fan_rpm",
        "Hub top cooling fan speed in RPM.",
        hw.top_fan_rpm,
    );
    write_gauge_opt(
        &mut out,
        "nocturne_hardware_bottom_fan_rpm",
        "Hub bottom cooling fan speed in RPM.",
        hw.bottom_fan_rpm,
    );
    write_gauge_opt(
        &mut out,
        "nocturne_hardware_solenoid_amps",
        "Hub solenoid current draw in amps.",
        hw.solenoid_amps,
    );
    write_gauge_opt(
        &mut out,
        "nocturne_hardware_water_tank_present",
        "Whether the hub water tank is seated (1=present, 0=removed).",
        hw.water_tank_present.map(bool_val),
    );

    if let Some(cw) = &hw.capwater {
        write_gauge(
            &mut out,
            "nocturne_hardware_capwater_raw",
            "Raw capacitive water level sensor reading.",
            cw.raw,
        );
        write_gauge(
            &mut out,
            "nocturne_hardware_capwater_calibrated",
            "Whether capacitive water level calibration bounds are available (1=yes, 0=no).",
            bool_val(cw.calibrated),
        );
        if cw.calibrated {
            if let (Some(empty), Some(full)) = (cw.empty, cw.full) {
                let span = f64::from(full) - f64::from(empty);
                if span.abs() > 1e-3 {
                    let ratio = ((f64::from(cw.raw) - f64::from(empty)) / span).clamp(0.0, 1.0);
                    write_gauge(
                        &mut out,
                        "nocturne_hardware_capwater_level_ratio",
                        "Normalized hub water tank fill ratio (0.0=empty, 1.0=full).",
                        ratio,
                    );
                }
            }
        }
    }

    if let Some(cond) = &hw.condensation {
        write_gauge(
            &mut out,
            "nocturne_hardware_condensation_temp_celsius",
            "Hub internal air temperature measured by the condensation sensor in Celsius.",
            cond.temp_c,
        );
        write_gauge(
            &mut out,
            "nocturne_hardware_condensation_humidity_percent",
            "Hub internal relative humidity percentage.",
            cond.humidity_pct,
        );
        write_gauge(
            &mut out,
            "nocturne_hardware_condensation_dew_point_celsius",
            "Computed hub dew point temperature in Celsius.",
            cond.dew_point_c,
        );
    }

    if let Some(amb) = &hw.ambient {
        write_gauge(
            &mut out,
            "nocturne_hardware_ambient_temp_celsius",
            "Bedroom ambient temperature from the cover sensor in Celsius.",
            amb.temp_c,
        );
        write_gauge(
            &mut out,
            "nocturne_hardware_ambient_temp_fahrenheit",
            "Bedroom ambient temperature from the cover sensor in Fahrenheit.",
            amb.temp_f,
        );
        write_gauge(
            &mut out,
            "nocturne_hardware_ambient_humidity_percent",
            "Bedroom ambient relative humidity percentage.",
            amb.humidity_pct,
        );
    }

    let zone_labels = ["0", "1", "2", "3", "4", "5"];
    let cap_samples: Vec<(Vec<(&str, &str)>, Val)> = hw
        .cap_zones
        .iter()
        .enumerate()
        .map(|(i, &v)| (vec![("zone", zone_labels[i])], Val::from(v)))
        .collect();
    write_gauge_samples(
        &mut out,
        "nocturne_hardware_cap_zone_raw",
        "Raw FDC1004 capacitance reading per cover zone (0-2 left, 3-5 right).",
        &cap_samples,
    );

    write_gauge_samples(
        &mut out,
        "nocturne_hardware_piezo_ptp",
        "Recent piezo BCG peak-to-peak amplitude per side.",
        &[
            (vec![("side", "left")], Val::from(hw.piezo_ptp[0])),
            (vec![("side", "right")], Val::from(hw.piezo_ptp[1])),
        ],
    );

    // Per-side runtime, thermal, adaptive, and biometric metrics
    let sides: [(&str, &SideRuntime, &crate::config::SideConfig); 2] = [
        ("left", &snap.left, &snap.config.left),
        ("right", &snap.right, &snap.config.right),
    ];

    let info_samples: Vec<(Vec<(&str, &str)>, Val)> = sides
        .iter()
        .map(|(s, _, cfg)| {
            (
                vec![
                    ("side", *s),
                    ("name", cfg.name.as_str()),
                    ("schedule_mode", schedule_mode_str(cfg.schedule_mode)),
                ],
                Val::U64(1),
            )
        })
        .collect();
    write_gauge_samples(
        &mut out,
        "nocturne_side_info",
        "Configured side metadata (name and schedule mode).",
        &info_samples,
    );

    macro_rules! side_gauge {
        ($name:expr, $help:expr, $extract:expr) => {{
            let samples: Vec<(Vec<(&str, &str)>, Val)> = sides
                .iter()
                .filter_map(|(s, rt, cfg)| {
                    let val: Option<Val> = ($extract)(*rt, *cfg);
                    val.map(|v| (vec![("side", *s)], v))
                })
                .collect();
            write_gauge_samples(&mut out, $name, $help, &samples);
        }};
    }

    side_gauge!(
        "nocturne_side_on",
        "Whether thermal control is powered on for this side (1=on, 0=off).",
        |rt: &SideRuntime, _| Some(bool_val(rt.is_on))
    );
    side_gauge!(
        "nocturne_side_away",
        "Whether away mode is enabled for this side (1=away, 0=active).",
        |_, cfg: &crate::config::SideConfig| Some(bool_val(cfg.away))
    );
    side_gauge!(
        "nocturne_side_present",
        "Whether a sleeper is currently detected on this side (1=present, 0=empty).",
        |rt: &SideRuntime, _| Some(bool_val(rt.present))
    );
    side_gauge!(
        "nocturne_side_target_temp_fahrenheit",
        "User/schedule target temperature for this side in Fahrenheit.",
        |rt: &SideRuntime, _| Some(Val::from(rt.target_temp_f))
    );
    side_gauge!(
        "nocturne_side_current_temp_fahrenheit",
        "Current measured water temperature for this side in Fahrenheit.",
        |rt: &SideRuntime, _| rt.current_temp_f.map(Val::from)
    );
    side_gauge!(
        "nocturne_side_current_temp_celsius",
        "Current measured water temperature for this side in Celsius.",
        |rt: &SideRuntime, _| rt.current_temp_c.map(Val::from)
    );
    side_gauge!(
        "nocturne_side_supply_temp_celsius",
        "Water supply temperature leaving the hub for this side in Celsius.",
        |rt: &SideRuntime, _| rt.supply_temp_c.map(Val::from)
    );
    side_gauge!(
        "nocturne_side_return_temp_celsius",
        "Water return temperature entering the hub for this side in Celsius.",
        |rt: &SideRuntime, _| rt.return_temp_c.map(Val::from)
    );
    side_gauge!(
        "nocturne_side_wire_target_temp_fahrenheit",
        "Actual cascade-compensated wire target sent to Frozen MCU in Fahrenheit.",
        |rt: &SideRuntime, _| rt.wire_target_f.map(Val::from)
    );
    side_gauge!(
        "nocturne_side_heatsink_yielding",
        "Whether this empty side is yielding shared heatsink capacity to the occupied partner side.",
        |rt: &SideRuntime, _| Some(bool_val(rt.heatsink_yielding))
    );
    side_gauge!(
        "nocturne_side_alarm_ringing",
        "Whether the wake alarm is currently ringing on this side.",
        |rt: &SideRuntime, _| Some(bool_val(rt.alarm_ringing))
    );
    side_gauge!(
        "nocturne_side_thermal_wake_active",
        "Whether the pre-alarm thermal wake ramp/hold is currently active on this side.",
        |rt: &SideRuntime, _| Some(bool_val(rt.thermal_wake_active))
    );
    side_gauge!(
        "nocturne_side_heart_rate_bpm",
        "On-device BCG heart rate estimate in beats per minute.",
        |rt: &SideRuntime, _| rt.heart_rate_bpm.map(Val::from)
    );
    side_gauge!(
        "nocturne_side_hrv_rmssd_ms",
        "On-device BCG HRV RMSSD estimate in milliseconds.",
        |rt: &SideRuntime, _| rt.hrv_rmssd_ms.map(Val::from)
    );
    side_gauge!(
        "nocturne_side_breathing_rate_rpm",
        "On-device respiratory rate estimate in breaths per minute.",
        |rt: &SideRuntime, _| rt.breathing_rate_rpm.map(Val::from)
    );
    side_gauge!(
        "nocturne_side_motion_index",
        "Instantaneous partner-cancelled motion index.",
        |rt: &SideRuntime, _| rt.motion_index.map(Val::from)
    );
    side_gauge!(
        "nocturne_side_restlessness_5m",
        "Rolling 5-minute restlessness index.",
        |rt: &SideRuntime, _| rt.restlessness_5m.map(Val::from)
    );

    let now = Utc::now();
    side_gauge!(
        "nocturne_side_external_nudge_active",
        "Whether an unexpired external companion ML nudge is active on this side.",
        |rt: &SideRuntime, _| Some(bool_val(
            rt.external_nudge
                .as_ref()
                .is_some_and(|n| n.expires_at > now)
        ))
    );
    side_gauge!(
        "nocturne_side_external_nudge_offset_fahrenheit",
        "Active external companion ML temperature nudge offset in Fahrenheit.",
        |rt: &SideRuntime, _| rt
            .external_nudge
            .as_ref()
            .filter(|n| n.expires_at > now)
            .map(|n| Val::from(n.offset_f))
    );
    side_gauge!(
        "nocturne_side_external_nudge_confidence",
        "Confidence score of the active external companion ML nudge.",
        |rt: &SideRuntime, _| rt
            .external_nudge
            .as_ref()
            .filter(|n| n.expires_at > now)
            .and_then(|n| n.confidence.map(Val::from))
    );

    let phase_samples: Vec<(Vec<(&str, &str)>, Val)> = sides
        .iter()
        .filter_map(|(s, rt, _)| {
            rt.adaptive_phase
                .as_deref()
                .map(|phase| (vec![("side", *s), ("phase", phase)], Val::U64(1)))
        })
        .collect();
    write_gauge_samples(
        &mut out,
        "nocturne_side_adaptive_phase",
        "Current adaptive schedule / sleep stage phase (value is 1 for active phase label).",
        &phase_samples,
    );

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::benchmark::BenchmarkStatus;
    use crate::config::Config;
    use crate::state::{
        AmbientSnapshot, CapWaterSnapshot, CondensationSnapshot, ExternalNudge, HardwareTelemetry,
    };
    use chrono::Duration;

    fn sample_snapshot() -> StateSnapshot {
        let mut cfg = Config::default();
        cfg.left.name = "Left \"Quoted\"".into();
        cfg.right.name = "Ellie".into();
        cfg.right.schedule_mode = ScheduleMode::Adaptive;

        let right = SideRuntime {
            is_on: true,
            present: true,
            target_temp_f: 67.5,
            current_temp_f: Some(68.2),
            current_temp_c: Some(20.1),
            supply_temp_c: Some(19.5),
            return_temp_c: Some(20.4),
            wire_target_f: Some(66.0),
            heart_rate_bpm: Some(58.5),
            hrv_rmssd_ms: Some(74.0),
            breathing_rate_rpm: Some(14.2),
            motion_index: Some(0.12),
            restlessness_5m: Some(3.4),
            adaptive_phase: Some("deep".into()),
            external_nudge: Some(ExternalNudge {
                offset_f: -1.25,
                stage: Some("deep".into()),
                confidence: Some(0.82),
                reason: Some("post-workout".into()),
                expires_at: Utc::now() + Duration::minutes(10),
            }),
            ..Default::default()
        };

        let hardware = HardwareTelemetry {
            frozen_link: true,
            sensor_link: true,
            mqtt_connected: false,
            heatsink_c: Some(31.5),
            top_fan_rpm: Some(1450),
            bottom_fan_rpm: Some(1380),
            solenoid_amps: Some(0.42),
            water_tank_present: Some(true),
            capwater: Some(CapWaterSnapshot {
                raw: 1500.0,
                calibrated: true,
                empty: Some(1000.0),
                full: Some(2000.0),
                updated_at: None,
            }),
            condensation: Some(CondensationSnapshot {
                temp_c: 22.0,
                humidity_pct: 48.0,
                dew_point_c: 10.5,
            }),
            ambient: Some(AmbientSnapshot {
                temp_c: 20.5,
                temp_f: 68.9,
                humidity_pct: 46.0,
            }),
            cap_zones: [1010, 1020, 1030, 1400, 1450, 1420],
            piezo_ptp: [120.5, 4800.0],
            ..Default::default()
        };

        StateSnapshot {
            version: "0.1.0".into(),
            mock_mode: false,
            uptime_secs: 3600,
            server_time: Utc::now(),
            config: cfg,
            left: SideRuntime::default(),
            right,
            hardware,
            benchmark: BenchmarkStatus::default(),
            logs: Vec::new(),
            log_total: 0,
            brain: Some(serde_json::json!({"ok": true})),
        }
    }

    #[test]
    fn renders_hardware_side_and_spool_metrics_with_escaped_labels() {
        let snap = sample_snapshot();
        let meta = RuntimeMetricsMeta {
            ws_clients: 2,
            raw_subscribers: 3,
            spool_segments: 12,
            spool_bytes: 6_291_456,
            spool_oldest_ms: Some(1_700_000_000_000),
            spool_newest_ms: Some(1_700_003_600_000),
        };
        let text = render(&snap, meta);

        assert!(text.contains("nocturne_info{version=\"0.1.0\"} 1\n"));
        assert!(text.contains("nocturne_uptime_seconds 3600\n"));
        assert!(text.contains("nocturne_spool_bytes 6291456\n"));
        assert!(text.contains("nocturne_spool_newest_timestamp_seconds 1700003600\n"));
        assert!(text.contains("nocturne_hardware_frozen_link_up 1\n"));
        assert!(text.contains("nocturne_hardware_sensor_link_up 1\n"));
        assert!(text.contains("nocturne_hardware_heatsink_temp_celsius 31.5\n"));
        assert!(text.contains("nocturne_hardware_capwater_level_ratio 0.5\n"));
        assert!(text.contains("nocturne_hardware_ambient_temp_fahrenheit 68.9\n"));
        assert!(text.contains("nocturne_hardware_cap_zone_raw{zone=\"4\"} 1450\n"));
        assert!(text.contains(
            "nocturne_side_info{side=\"left\",name=\"Left \\\"Quoted\\\"\",schedule_mode=\"fixed\"} 1\n"
        ));
        assert!(text.contains(
            "nocturne_side_info{side=\"right\",name=\"Ellie\",schedule_mode=\"adaptive\"} 1\n"
        ));
        assert!(text.contains("nocturne_side_present{side=\"right\"} 1\n"));
        assert!(text.contains("nocturne_side_heart_rate_bpm{side=\"right\"} 58.5\n"));
        assert!(text.contains("nocturne_side_external_nudge_active{side=\"right\"} 1\n"));
        assert!(text.contains("nocturne_side_external_nudge_offset_fahrenheit{side=\"right\"} -1.25\n"));
        assert!(text.contains("nocturne_side_adaptive_phase{side=\"right\",phase=\"deep\"} 1\n"));
    }

    #[test]
    fn skips_non_finite_values_and_handles_empty_snapshot() {
        let mut snap = sample_snapshot();
        snap.hardware.heatsink_c = Some(f32::NAN);
        snap.hardware.piezo_ptp = [f64::INFINITY, 250.0];
        snap.right.heart_rate_bpm = Some(f32::NEG_INFINITY);
        let text = render(&snap, RuntimeMetricsMeta::default());

        assert!(!text.contains("nocturne_hardware_heatsink_temp_celsius"));
        assert!(!text.contains("nocturne_side_heart_rate_bpm"));
        assert!(!text.contains("NaN"));
        assert!(!text.contains(" inf"));
        assert!(!text.contains(" -inf"));
        assert!(text.contains("nocturne_hardware_piezo_ptp{side=\"right\"} 250\n"));
    }
}
