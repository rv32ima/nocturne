use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, mpsc, RwLock};

use crate::adaptive::{AdaptiveCheckpoint, AdaptiveDecision};
use crate::benchmark::{
    BenchmarkAccumulator, BenchmarkReading, BenchmarkResult, BenchmarkStatus, COOL_TARGET_F,
    DEFAULT_COOL_SECS, DEFAULT_HEAT_SECS, HEAT_TARGET_F, MAX_SAFE_HEATSINK_C,
};
use crate::biometrics::presence::PresenceBaseline;
use crate::config::{
    c_to_f, AdaptiveConfig, AlarmPattern, Config, LedMode, ScheduleMode, Side, TapAction,
};
use crate::hardware::HardwareCmd;
use crate::protocol::frozen::{CapWaterReading, HubCondensation};
use crate::protocol::sensor::AmbientReading;

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct PersistedThermal {
    pub is_on: bool,
    pub target_temp_f: f32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PersistedState {
    #[serde(default)]
    pub presence_baseline: Option<PresenceBaseline>,
    #[serde(default)]
    pub capwater: Option<CapWaterSnapshot>,
    #[serde(default)]
    pub water_tank_present: Option<bool>,
    #[serde(default)]
    pub left_thermal: Option<PersistedThermal>,
    #[serde(default)]
    pub right_thermal: Option<PersistedThermal>,
    #[serde(default)]
    pub left_adaptive: Option<AdaptiveCheckpoint>,
    #[serde(default)]
    pub right_adaptive: Option<AdaptiveCheckpoint>,
    #[serde(default)]
    pub benchmarks: Vec<BenchmarkResult>,
}

impl PersistedState {
    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save_atomic(&self, path: &Path) {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = std::fs::create_dir_all(parent);
            }
        }
        if let Ok(body) = serde_json::to_string_pretty(self) {
            let tmp = path.with_extension("json.tmp");
            if std::fs::write(&tmp, body).is_ok() {
                let _ = std::fs::rename(&tmp, path);
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExternalNudge {
    pub offset_f: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SideRuntime {
    pub is_on: bool,
    pub target_temp_f: f32,
    pub current_temp_f: Option<f32>,
    pub current_temp_c: Option<f32>,
    #[serde(default)]
    pub supply_temp_c: Option<f32>,
    #[serde(default)]
    pub return_temp_c: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wire_target_f: Option<f32>,
    #[serde(default)]
    pub heatsink_yielding: bool,
    pub present: bool,
    pub heart_rate_bpm: Option<f32>,
    pub hrv_rmssd_ms: Option<f32>,
    #[serde(default)]
    pub breathing_rate_rpm: Option<f32>,
    #[serde(default)]
    pub motion_index: Option<f32>,
    #[serde(default)]
    pub restlessness_5m: Option<f32>,
    #[serde(skip)]
    pub motion_mature_5m: bool,
    #[serde(skip)]
    pub fresh_hr_bpm: Option<f32>,
    #[serde(skip)]
    pub fresh_hr_seq: u64,
    #[serde(skip)]
    pub fresh_br_rpm: Option<f32>,
    #[serde(skip)]
    pub fresh_br_r: Option<f32>,
    #[serde(skip)]
    pub fresh_br_seq: u64,
    #[serde(skip)]
    pub wake_ended_gen: u64,
    #[serde(skip)]
    pub manual_off_at: Option<DateTime<Utc>>,
    #[serde(skip)]
    pub pending_manual_delta_f: f32,
    pub alarm_ringing: bool,
    #[serde(default)]
    pub thermal_wake_active: bool,
    #[serde(default)]
    pub thermal_wake_phase: Option<String>,
    #[serde(default)]
    pub adaptive_phase: Option<String>,
    #[serde(default)]
    pub adaptive_reason: Option<String>,
    #[serde(default)]
    pub bed_entry_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "external_autopilot")]
    pub external_nudge: Option<ExternalNudge>,
    pub last_tap_count: Option<u8>,
    pub last_tap_at: Option<DateTime<Utc>>,
}

impl Default for SideRuntime {
    fn default() -> Self {
        Self {
            is_on: false,
            target_temp_f: 70.0,
            current_temp_f: None,
            current_temp_c: None,
            supply_temp_c: None,
            return_temp_c: None,
            wire_target_f: None,
            heatsink_yielding: false,
            present: false,
            heart_rate_bpm: None,
            hrv_rmssd_ms: None,
            breathing_rate_rpm: None,
            motion_index: None,
            restlessness_5m: None,
            motion_mature_5m: false,
            fresh_hr_bpm: None,
            fresh_hr_seq: 0,
            fresh_br_rpm: None,
            fresh_br_r: None,
            fresh_br_seq: 0,
            wake_ended_gen: 0,
            manual_off_at: None,
            pending_manual_delta_f: 0.0,
            alarm_ringing: false,
            thermal_wake_active: false,
            thermal_wake_phase: None,
            adaptive_phase: None,
            adaptive_reason: None,
            bed_entry_at: None,
            external_nudge: None,
            last_tap_count: None,
            last_tap_at: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CapWaterSnapshot {
    pub raw: f32,
    pub calibrated: bool,
    pub empty: Option<f32>,
    pub full: Option<f32>,
    #[serde(default)]
    pub updated_at: Option<DateTime<Utc>>,
}

impl From<CapWaterReading> for CapWaterSnapshot {
    fn from(v: CapWaterReading) -> Self {
        Self {
            raw: v.raw,
            calibrated: v.calibrated,
            empty: v.empty,
            full: v.full,
            updated_at: Some(Utc::now()),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CondensationSnapshot {
    pub temp_c: f32,
    pub humidity_pct: f32,
    pub dew_point_c: f32,
}

impl From<HubCondensation> for CondensationSnapshot {
    fn from(v: HubCondensation) -> Self {
        Self {
            temp_c: v.temp_c,
            humidity_pct: v.humidity_pct,
            dew_point_c: v.dew_point_c,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AmbientSnapshot {
    pub temp_c: f32,
    pub temp_f: f32,
    pub humidity_pct: f32,
}

impl From<AmbientReading> for AmbientSnapshot {
    fn from(v: AmbientReading) -> Self {
        Self {
            temp_c: v.temp_c,
            temp_f: (c_to_f(v.temp_c) * 10.0).round() / 10.0,
            humidity_pct: v.humidity_pct,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McuLogEntry {
    #[serde(default)]
    pub seq: u64,
    pub ts: DateTime<Utc>,
    pub source: String,
    pub line: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HardwareTelemetry {
    pub frozen_link: bool,
    pub sensor_link: bool,
    pub mqtt_connected: bool,
    pub heatsink_c: Option<f32>,
    pub raw_temps_c: Option<[f32; 4]>,
    pub water_tank_present: Option<bool>,
    pub capwater: Option<CapWaterSnapshot>,
    pub condensation: Option<CondensationSnapshot>,
    pub ambient: Option<AmbientSnapshot>,
    pub top_fan_rpm: Option<u16>,
    pub bottom_fan_rpm: Option<u16>,
    pub solenoid_amps: Option<f32>,
    pub priming: bool,
    pub cap_zones: [u16; 6],
    pub cap_baseline: Option<PresenceBaseline>,
    pub cap_calibrating: bool,
    pub piezo_ptp: [f64; 2],
    pub led_enabled: bool,
    pub led_rgb: [u8; 3],
    pub led_brightness: u8,
}

impl Default for HardwareTelemetry {
    fn default() -> Self {
        Self {
            frozen_link: false,
            sensor_link: false,
            mqtt_connected: false,
            heatsink_c: None,
            raw_temps_c: None,
            water_tank_present: None,
            capwater: None,
            condensation: None,
            ambient: None,
            top_fan_rpm: None,
            bottom_fan_rpm: None,
            solenoid_amps: None,
            priming: false,
            cap_zones: [0; 6],
            cap_baseline: None,
            cap_calibrating: false,
            piezo_ptp: [0.0; 2],
            led_enabled: false,
            led_rgb: [0, 180, 216],
            led_brightness: 24,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateSnapshot {
    pub version: String,
    pub mock_mode: bool,
    pub uptime_secs: u64,
    pub server_time: DateTime<Utc>,
    pub config: Config,
    pub left: SideRuntime,
    pub right: SideRuntime,
    pub hardware: HardwareTelemetry,
    pub benchmark: BenchmarkStatus,
    pub logs: Vec<McuLogEntry>,
    #[serde(default)]
    pub log_total: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brain: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Default)]
pub struct ThermalWakeTracker {
    pub active_key: Option<String>,
    pub dismissed_key: Option<String>,
    /// Set when the bed stays empty for >=15m during pre-alarm `ramp` so heat pauses without
    /// dismissing the upcoming alarm or ending the sleep session; clears if the sleeper returns.
    pub paused_empty_key: Option<String>,
    pub start_temp_f: Option<f32>,
    pub active_alarm_key: Option<String>,
    pub dismissed_alarm_key: Option<String>,
}

pub use crate::cascade::{CascadeInputs, ThermalCascade};

pub struct AppInner {
    pub config: Config,
    pub config_path: PathBuf,
    pub mock_mode: bool,
    pub started_at: Instant,
    pub left: SideRuntime,
    pub right: SideRuntime,
    pub left_alarm_gen: u64,
    pub right_alarm_gen: u64,
    pub left_wake: ThermalWakeTracker,
    pub right_wake: ThermalWakeTracker,
    pub left_adaptive_cp: Option<AdaptiveCheckpoint>,
    pub right_adaptive_cp: Option<AdaptiveCheckpoint>,
    pub left_cascade: ThermalCascade,
    pub right_cascade: ThermalCascade,
    pub hardware: HardwareTelemetry,
    pub benchmark: Option<BenchmarkAccumulator>,
    pub benchmark_gen: u64,
    pub benchmark_prev_targets: Option<(f32, f32)>,
    pub benchmark_history: Vec<BenchmarkResult>,
    pub logs: VecDeque<McuLogEntry>,
    pub log_total: u64,
    pub brain_status: Option<(serde_json::Value, DateTime<Utc>)>,
}

impl AppInner {
    pub fn to_persisted(&self) -> PersistedState {
        PersistedState {
            presence_baseline: self.hardware.cap_baseline.clone(),
            capwater: self.hardware.capwater.clone(),
            water_tank_present: self.hardware.water_tank_present,
            left_thermal: Some(PersistedThermal {
                is_on: self.left.is_on,
                target_temp_f: self.left.target_temp_f,
            }),
            right_thermal: Some(PersistedThermal {
                is_on: self.right.is_on,
                target_temp_f: self.right.target_temp_f,
            }),
            left_adaptive: self.left_adaptive_cp.clone(),
            right_adaptive: self.right_adaptive_cp.clone(),
            benchmarks: self.benchmark_history.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum RawSensorEvent {
    Piezo {
        ts: i64,
        fw_ts: u32,
        hz: u32,
        l: Vec<i32>,
        r: Vec<i32>,
    },
    Lps {
        ts: i64,
        fw_ts: u32,
        hz: u32,
        l: Vec<i32>,
        r: Vec<i32>,
    },
    Cap {
        ts: i64,
        z: [u16; 6],
        lp: bool,
        rp: bool,
        lhr: Option<f32>,
        rhr: Option<f32>,
        lfhr: Option<f32>,
        rfhr: Option<f32>,
        lhrv: Option<f32>,
        rhrv: Option<f32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        lbr: Option<f32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        rbr: Option<f32>,
        lfbr: Option<f32>,
        rfbr: Option<f32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        lbr_r: Option<f32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        rbr_r: Option<f32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        lrest: Option<f32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        rrest: Option<f32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        lstage: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        rstage: Option<String>,
        ptp: [f64; 2],
    },
    Ambient {
        ts: i64,
        temp_c: f32,
        humidity_pct: f32,
    },
    Tap {
        ts: i64,
        side: &'static str,
        count: u8,
    },
    Thermal {
        ts: i64,
        left_on: bool,
        left_target_f: f32,
        left_temp_f: Option<f32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        left_wire_f: Option<f32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        left_supply_f: Option<f32>,
        right_on: bool,
        right_target_f: f32,
        right_temp_f: Option<f32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        right_wire_f: Option<f32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        right_supply_f: Option<f32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        heatsink_c: Option<f32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        top_fan_rpm: Option<u16>,
        #[serde(skip_serializing_if = "Option::is_none")]
        bottom_fan_rpm: Option<u16>,
    },
    Feedback {
        ts: i64,
        side: &'static str,
        source: &'static str,
        prev_f: f32,
        new_f: f32,
        delta_f: f32,
        stage: Option<String>,
        ambient_f: Option<f32>,
    },
}

impl RawSensorEvent {
    pub fn ts(&self) -> i64 {
        match self {
            Self::Piezo { ts, .. }
            | Self::Lps { ts, .. }
            | Self::Cap { ts, .. }
            | Self::Ambient { ts, .. }
            | Self::Tap { ts, .. }
            | Self::Thermal { ts, .. }
            | Self::Feedback { ts, .. } => *ts,
        }
    }
}

#[derive(Clone)]
pub struct AppState {
    pub inner: Arc<RwLock<AppInner>>,
    pub hw_tx: mpsc::Sender<HardwareCmd>,
    pub events_tx: broadcast::Sender<StateSnapshot>,
    pub raw_tx: broadcast::Sender<RawSensorEvent>,
    pub raw_spool: crate::spool::RawSpool,
    pub cal_tx: mpsc::Sender<()>,
    pub audio: Arc<crate::audio::AudioAlarmController>,
}

impl AppState {
    pub fn new(
        config: Config,
        config_path: PathBuf,
        mock_mode: bool,
        persisted: PersistedState,
        hw_tx: mpsc::Sender<HardwareCmd>,
        cal_tx: mpsc::Sender<()>,
    ) -> Self {
        let hardware = HardwareTelemetry {
            cap_baseline: persisted.presence_baseline,
            capwater: persisted.capwater,
            water_tank_present: persisted.water_tank_present,
            led_rgb: config.led.color,
            led_brightness: config.led.brightness,
            led_enabled: matches!(config.led.mode, LedMode::Manual | LedMode::Status),
            ..Default::default()
        };

        let mut left = SideRuntime::default();
        let mut right = SideRuntime::default();
        left.target_temp_f = config
            .left
            .schedules
            .values()
            .next()
            .map(|s| s.on_temp_f)
            .unwrap_or(69.0);
        right.target_temp_f = config
            .right
            .schedules
            .values()
            .next()
            .map(|s| s.on_temp_f)
            .unwrap_or(70.0);
        if let Some(lt) = persisted.left_thermal {
            left.is_on = lt.is_on;
            left.target_temp_f = lt.target_temp_f.clamp(55.0, 110.0);
        }
        if let Some(rt) = persisted.right_thermal {
            right.is_on = rt.is_on;
            right.target_temp_f = rt.target_temp_f.clamp(55.0, 110.0);
        }
        if mock_mode {
            left.is_on = true;
            right.is_on = true;
        }

        let (events_tx, _) = broadcast::channel(64);
        let (raw_tx, _) = broadcast::channel(4096);
        let raw_spool = crate::spool::RawSpool::open_default();
        let inner = AppInner {
            config,
            config_path,
            mock_mode,
            started_at: Instant::now(),
            left,
            right,
            left_alarm_gen: 0,
            right_alarm_gen: 0,
            left_wake: ThermalWakeTracker::default(),
            right_wake: ThermalWakeTracker::default(),
            left_adaptive_cp: persisted.left_adaptive,
            right_adaptive_cp: persisted.right_adaptive,
            left_cascade: ThermalCascade::default(),
            right_cascade: ThermalCascade::default(),
            hardware,
            benchmark: None,
            benchmark_gen: 0,
            benchmark_prev_targets: None,
            benchmark_history: persisted.benchmarks,
            logs: VecDeque::with_capacity(200),
            log_total: 0,
            brain_status: None,
        };
        Self {
            inner: Arc::new(RwLock::new(inner)),
            hw_tx,
            events_tx,
            raw_tx,
            raw_spool,
            cal_tx,
            audio: crate::audio::AudioAlarmController::new(),
        }
    }

    pub async fn snapshot(&self) -> StateSnapshot {
        let g = self.inner.read().await;
        Self::snapshot_from_guard(&g)
    }

    pub fn snapshot_from_guard(g: &AppInner) -> StateSnapshot {
        let benchmark = if let Some(b) = &g.benchmark {
            BenchmarkStatus {
                active: true,
                phase: Some(b.phase.to_string()),
                elapsed_secs: b.elapsed_secs,
                total_secs: b.heat_secs + b.cool_secs,
                phase_elapsed_secs: b.phase_elapsed_secs,
                phase_total_secs: if b.phase == "cooling" {
                    b.cool_secs
                } else {
                    b.heat_secs
                },
                live_samples: b.samples.clone(),
                history: g.benchmark_history.clone(),
            }
        } else {
            BenchmarkStatus {
                active: false,
                phase: None,
                elapsed_secs: 0,
                total_secs: 0,
                phase_elapsed_secs: 0,
                phase_total_secs: 0,
                live_samples: Vec::new(),
                history: g.benchmark_history.clone(),
            }
        };
        let brain = g
            .brain_status
            .as_ref()
            .filter(|(_, ts)| (Utc::now() - *ts).num_seconds() <= 600)
            .map(|(v, _)| v.clone());
        StateSnapshot {
            version: env!("CARGO_PKG_VERSION").to_string(),
            mock_mode: g.mock_mode,
            uptime_secs: g.started_at.elapsed().as_secs(),
            server_time: Utc::now(),
            config: g.config.clone(),
            left: g.left.clone(),
            right: g.right.clone(),
            hardware: g.hardware.clone(),
            benchmark,
            logs: g.logs.iter().cloned().collect(),
            log_total: g.log_total,
            brain,
        }
    }

    pub async fn set_brain_status(&self, status: serde_json::Value) {
        let snap = {
            let mut g = self.inner.write().await;
            g.brain_status = Some((status, Utc::now()));
            Self::snapshot_from_guard(&g)
        };
        let _ = self.events_tx.send(snap);
    }

    pub async fn broadcast(&self) {
        let snap = self.snapshot().await;
        let _ = self.events_tx.send(snap);
    }

    pub async fn sync_initial_thermal(&self) {
        let (l_on, l_temp, r_on, r_temp) = {
            let g = self.inner.read().await;
            (
                g.left.is_on,
                g.left.target_temp_f,
                g.right.is_on,
                g.right.target_temp_f,
            )
        };
        let _ = self
            .hw_tx
            .send(HardwareCmd::SetFrozenFastMode(false))
            .await;
        let _ = self
            .hw_tx
            .send(HardwareCmd::SetTargetTemp {
                side: Side::Left,
                enabled: l_on,
                temp_f: l_temp,
            })
            .await;
        let _ = self
            .hw_tx
            .send(HardwareCmd::SetTargetTemp {
                side: Side::Right,
                enabled: r_on,
                temp_f: r_temp,
            })
            .await;
    }

    pub async fn set_side_thermal(&self, side: Side, enabled: Option<bool>, temp_f: Option<f32>) {
        let (final_on, wire_temp, ps, state_path) = {
            let mut guard = self.inner.write().await;
            let g = &mut *guard;
            let dew_point_f = g
                .hardware
                .condensation
                .as_ref()
                .map(|c| c_to_f(c.dew_point_c));
            let heatsink_c = g.hardware.heatsink_c;
            let partner_cooling = match side {
                Side::Left => {
                    g.right.is_on
                        && g.right
                            .current_temp_f
                            .map(|r| r > g.right.target_temp_f + 0.5)
                            .unwrap_or(false)
                }
                Side::Right => {
                    g.left.is_on
                        && g.left
                            .current_temp_f
                            .map(|l| l > g.left.target_temp_f + 0.5)
                            .unwrap_or(false)
                }
            };
            let (s, cascade) = match side {
                Side::Left => (&mut g.left, &mut g.left_cascade),
                Side::Right => (&mut g.right, &mut g.right_cascade),
            };
            if let Some(on) = enabled {
                s.is_on = on;
            }
            if let Some(t) = temp_f {
                s.target_temp_f = t.clamp(55.0, 110.0);
            }
            let wire = cascade.on_user_target(
                s.is_on,
                s.target_temp_f,
                dew_point_f,
                partner_cooling,
                heatsink_c,
            );
            s.wire_target_f = if s.is_on { Some(wire) } else { None };
            s.heatsink_yielding = false;
            let out = (s.is_on, wire);
            let ps = g.to_persisted();
            let path = g.config.state_path.clone();
            (out.0, out.1, ps, path)
        };
        ps.save_atomic(&state_path);
        let _ = self
            .hw_tx
            .send(HardwareCmd::SetTargetTemp {
                side,
                enabled: final_on,
                temp_f: wire_temp,
            })
            .await;
        self.broadcast().await;
    }

    pub async fn step_thermal_cascade(&self, left_return_c: f32, right_return_c: f32) {
        let now = Instant::now();
        let updates = {
            let mut guard = self.inner.write().await;
            let g = &mut *guard;
            if g.benchmark.is_some() {
                return;
            }
            let dew_point_f = g
                .hardware
                .condensation
                .as_ref()
                .map(|c| c_to_f(c.dew_point_c));

            let l_ret_f = c_to_f(left_return_c);
            let l_sup_f = g.left.supply_temp_c.map(c_to_f);
            let l_on = g.left.is_on;
            let l_tgt = g.left.target_temp_f;
            let l_pres = g.left.present;
            let r_ret_f = c_to_f(right_return_c);
            let r_sup_f = g.right.supply_temp_c.map(c_to_f);
            let r_on = g.right.is_on;
            let r_tgt = g.right.target_temp_f;
            let r_pres = g.right.present;
            let heatsink_c = g.hardware.heatsink_c;
            let l_err = (l_ret_f - l_tgt).max(0.0);
            let r_err = (r_ret_f - r_tgt).max(0.0);
            let l_cooling = l_on && l_err > 0.5;
            let r_cooling = r_on && r_err > 0.5;

            let l_wire = g.left_cascade.step(CascadeInputs {
                now,
                enabled: l_on,
                target_f: l_tgt,
                return_f: l_ret_f,
                supply_f: l_sup_f,
                dew_point_f,
                present: l_pres,
                partner_cooling: r_cooling,
                partner_present: r_pres,
                partner_cooling_err_f: r_err,
                heatsink_c,
            });
            g.left.heatsink_yielding = l_on && g.left_cascade.is_yielding();
            if !l_on {
                g.left.wire_target_f = None;
            } else if let Some(w) = l_wire {
                g.left.wire_target_f = Some(w);
            }

            let r_wire = g.right_cascade.step(CascadeInputs {
                now,
                enabled: r_on,
                target_f: r_tgt,
                return_f: r_ret_f,
                supply_f: r_sup_f,
                dew_point_f,
                present: r_pres,
                partner_cooling: l_cooling,
                partner_present: l_pres,
                partner_cooling_err_f: l_err,
                heatsink_c,
            });
            g.right.heatsink_yielding = r_on && g.right_cascade.is_yielding();
            if !r_on {
                g.right.wire_target_f = None;
            } else if let Some(w) = r_wire {
                g.right.wire_target_f = Some(w);
            }

            [(Side::Left, l_on, l_wire), (Side::Right, r_on, r_wire)]
        };

        for (side, is_on, maybe_wire) in updates {
            if let Some(wire_f) = maybe_wire {
                if is_on {
                    let _ = self
                        .hw_tx
                        .send(HardwareCmd::SetTargetTemp {
                            side,
                            enabled: true,
                            temp_f: wire_f,
                        })
                        .await;
                }
            }
        }
    }

    pub async fn trigger_vibrate(
        &self,
        side: Side,
        intensity_pct: u8,
        pattern: AlarmPattern,
        duration_secs: u32,
        is_alarm: bool,
    ) {
        let alarm_gen = if is_alarm {
            let mut g = self.inner.write().await;
            match side {
                Side::Left => {
                    g.left.alarm_ringing = true;
                    g.left_alarm_gen = g.left_alarm_gen.wrapping_add(1);
                    Some(g.left_alarm_gen)
                }
                Side::Right => {
                    g.right.alarm_ringing = true;
                    g.right_alarm_gen = g.right_alarm_gen.wrapping_add(1);
                    Some(g.right_alarm_gen)
                }
            }
        } else {
            None
        };
        let _ = self
            .hw_tx
            .send(HardwareCmd::Vibrate {
                side,
                intensity_pct: intensity_pct.clamp(1, 100),
                pattern,
                duration_secs,
            })
            .await;
        self.broadcast().await;

        // Auto-clear `alarm_ringing` once the MCU max duration elapses so the UI banner
        // doesn't stay stuck if nobody manually dismisses the alarm.
        if let Some(gen) = alarm_gen {
            let st = self.clone();
            let wait = std::time::Duration::from_secs(u64::from(duration_secs).saturating_add(1));
            tokio::spawn(async move {
                tokio::time::sleep(wait).await;
                let cleared = {
                    let mut g = st.inner.write().await;
                    match side {
                        Side::Left if g.left_alarm_gen == gen && g.left.alarm_ringing => {
                            g.left.alarm_ringing = false;
                            true
                        }
                        Side::Right if g.right_alarm_gen == gen && g.right.alarm_ringing => {
                            g.right.alarm_ringing = false;
                            true
                        }
                        _ => false,
                    }
                };
                if cleared {
                    st.broadcast().await;
                }
            });
        }
    }

    pub async fn dismiss_alarm(&self, side: Side) {
        let was_thermal_wake = {
            let mut g = self.inner.write().await;
            let inner = &mut *g;
            let (rt, wk) = match side {
                Side::Left => (&mut inner.left, &mut inner.left_wake),
                Side::Right => (&mut inner.right, &mut inner.right_wake),
            };
            rt.alarm_ringing = false;
            if let Some(akey) = wk.active_alarm_key.take() {
                wk.dismissed_alarm_key = Some(akey);
            }
            let tw = rt.thermal_wake_active;
            if tw {
                rt.thermal_wake_active = false;
                rt.thermal_wake_phase = None;
                rt.wake_ended_gen = rt.wake_ended_gen.wrapping_add(1);
                wk.dismissed_key = wk.active_key.take();
                wk.paused_empty_key = None;
                wk.start_temp_f = None;
            } else {
                wk.paused_empty_key = None;
            }
            tw
        };
        let _ = self.hw_tx.send(HardwareCmd::CancelVibration { side }).await;
        self.audio.stop();
        if was_thermal_wake {
            tracing::info!(
                side = side.as_str(),
                "Alarm dismissed during thermal wake; turning side off"
            );
            self.set_side_thermal(side, Some(false), None).await;
        } else {
            self.broadcast().await;
        }
    }

    pub async fn mark_alarm_wave_active(&self, side: Side, alarm_key: &str) {
        let mut g = self.inner.write().await;
        let wk = match side {
            Side::Left => &mut g.left_wake,
            Side::Right => &mut g.right_wake,
        };
        wk.active_alarm_key = Some(alarm_key.to_string());
    }

    pub async fn sounds_dir(&self) -> PathBuf {
        let g = self.inner.read().await;
        crate::audio::sounds_dir_for(&g.config.state_path)
    }

    pub async fn trigger_audio_alarm(&self, duration_secs: u32, sound_override: Option<&str>) {
        let (audio_cfg, sounds_dir) = {
            let g = self.inner.read().await;
            (
                g.config.audio.clone(),
                crate::audio::sounds_dir_for(&g.config.state_path),
            )
        };
        if let Some(mac) = audio_cfg.bt_speaker_mac {
            let sound = sound_override
                .filter(|s| !s.trim().is_empty())
                .map(|s| s.to_string())
                .unwrap_or(audio_cfg.chime);
            self.audio.start_alarm(
                mac,
                sound,
                audio_cfg.volume_pct,
                duration_secs,
                Some(sounds_dir),
            );
        }
    }

    pub async fn preconnect_audio(&self) {
        let mac = {
            let g = self.inner.read().await;
            g.config.audio.bt_speaker_mac.clone()
        };
        if let Some(mac) = mac {
            self.audio.preconnect(mac);
        }
    }

    pub async fn update_audio_config(
        &self,
        bt_speaker_mac: Option<Option<String>>,
        bt_speaker_name: Option<Option<String>>,
        volume_pct: Option<u8>,
        chime: Option<String>,
    ) -> Result<crate::config::AudioConfig, String> {
        let (cfg_clone, path, out_audio) = {
            let mut g = self.inner.write().await;
            if let Some(mac_opt) = bt_speaker_mac {
                g.config.audio.bt_speaker_mac = match mac_opt {
                    Some(m) if !m.trim().is_empty() => Some(crate::audio::normalize_mac(&m)?),
                    _ => None,
                };
            }
            if let Some(name_opt) = bt_speaker_name {
                g.config.audio.bt_speaker_name = name_opt.filter(|s| !s.trim().is_empty());
            }
            if let Some(v) = volume_pct {
                g.config.audio.volume_pct = v.clamp(1, 100);
            }
            if let Some(c) = chime {
                let trimmed = c.trim();
                if let Some(fname) = trimmed.strip_prefix("file:") {
                    let clean = crate::audio::sanitize_track_name(fname)?;
                    g.config.audio.chime = format!("file:{clean}");
                } else {
                    let norm = match trimmed.to_ascii_lowercase().as_str() {
                        "marimba" => "marimba",
                        "gentle" => "gentle",
                        _ => "sunrise",
                    };
                    g.config.audio.chime = norm.to_string();
                }
            }
            (g.config.clone(), g.config_path.clone(), g.config.audio.clone())
        };
        cfg_clone.save_atomic(&path).map_err(|e| e.to_string())?;
        self.broadcast().await;
        Ok(out_audio)
    }

    pub async fn is_alarm_dismissed(&self, side: Side, alarm_key: &str) -> bool {
        let g = self.inner.read().await;
        let wk = match side {
            Side::Left => &g.left_wake,
            Side::Right => &g.right_wake,
        };
        wk.dismissed_alarm_key.as_deref() == Some(alarm_key)
            || wk.dismissed_key.as_deref() == Some(alarm_key)
    }

    /// Returns true if thermal wake is dismissed for `alarm_key`, OR paused due to extended
    /// pre-alarm empty bed while the sleeper is still out of bed (clears pause on return).
    pub async fn is_wake_suppressed(&self, side: Side, alarm_key: &str, present: bool) -> bool {
        let mut g = self.inner.write().await;
        let wk = match side {
            Side::Left => &mut g.left_wake,
            Side::Right => &mut g.right_wake,
        };
        if wk.dismissed_key.as_deref() == Some(alarm_key) {
            return true;
        }
        if wk.paused_empty_key.as_deref() == Some(alarm_key) {
            if present {
                wk.paused_empty_key = None;
                return false;
            }
            return true;
        }
        false
    }

    /// Pause pre-alarm thermal wake heat after an extended empty-bed interval without
    /// dismissing the upcoming alarm or terminating the overnight adaptive session.
    pub async fn pause_thermal_wake_ramp(&self, side: Side) {
        let paused = {
            let mut g = self.inner.write().await;
            let inner = &mut *g;
            let (rt, wk) = match side {
                Side::Left => (&mut inner.left, &mut inner.left_wake),
                Side::Right => (&mut inner.right, &mut inner.right_wake),
            };
            if rt.thermal_wake_active && rt.thermal_wake_phase.as_deref() == Some("ramp") {
                rt.thermal_wake_active = false;
                rt.thermal_wake_phase = None;
                wk.paused_empty_key = wk.active_key.clone();
                true
            } else {
                false
            }
        };
        if paused {
            self.set_side_thermal(side, Some(false), None).await;
        }
    }

    pub async fn wake_start_temp(&self, side: Side, alarm_key: &str, fallback_f: f32) -> f32 {
        let mut g = self.inner.write().await;
        let inner = &mut *g;
        let (rt, wk) = match side {
            Side::Left => (&inner.left, &mut inner.left_wake),
            Side::Right => (&inner.right, &mut inner.right_wake),
        };
        if wk.active_key.as_deref() == Some(alarm_key) {
            if let Some(t) = wk.start_temp_f {
                return t;
            }
        }
        let start = if rt.is_on {
            rt.target_temp_f
        } else {
            fallback_f
        }
        .clamp(55.0, 110.0);
        wk.active_key = Some(alarm_key.to_string());
        wk.start_temp_f = Some(start);
        start
    }

    pub async fn apply_thermal_wake_step(
        &self,
        side: Side,
        alarm_key: &str,
        phase: &str,
        target_temp_f: Option<f32>,
    ) {
        let (should_push, should_broadcast) = {
            let mut g = self.inner.write().await;
            let inner = &mut *g;
            let (rt, wk) = match side {
                Side::Left => (&mut inner.left, &mut inner.left_wake),
                Side::Right => (&mut inner.right, &mut inner.right_wake),
            };
            if wk.dismissed_key.as_deref() == Some(alarm_key) {
                return;
            }
            wk.active_key = Some(alarm_key.to_string());
            let changed_meta = !rt.thermal_wake_active
                || rt.thermal_wake_phase.as_deref() != Some(phase);
            rt.thermal_wake_active = true;
            rt.thermal_wake_phase = Some(phase.to_string());
            let push = match target_temp_f {
                Some(t) => !rt.is_on || (rt.target_temp_f - t).abs() >= 0.5,
                None => false,
            };
            (push, changed_meta)
        };
        if should_push {
            if let Some(t) = target_temp_f {
                self.set_side_thermal(side, Some(true), Some(t)).await;
            }
        } else if should_broadcast {
            self.broadcast().await;
        }
    }

    pub async fn end_thermal_wake(&self, side: Side, turn_off: bool, mark_dismissed: bool) {
        let was_active = {
            let mut g = self.inner.write().await;
            let inner = &mut *g;
            let (rt, wk) = match side {
                Side::Left => (&mut inner.left, &mut inner.left_wake),
                Side::Right => (&mut inner.right, &mut inner.right_wake),
            };
            let active = rt.thermal_wake_active;
            rt.thermal_wake_active = false;
            rt.thermal_wake_phase = None;
            if active {
                rt.wake_ended_gen = rt.wake_ended_gen.wrapping_add(1);
            }
            if mark_dismissed {
                if let Some(k) = wk.active_key.take() {
                    wk.dismissed_key = Some(k);
                }
                if let Some(ak) = wk.active_alarm_key.take() {
                    wk.dismissed_alarm_key = Some(ak);
                }
            } else {
                wk.active_key = None;
            }
            wk.paused_empty_key = None;
            wk.start_temp_f = None;
            active
        };
        if was_active {
            if turn_off {
                self.set_side_thermal(side, Some(false), None).await;
            } else {
                self.broadcast().await;
            }
        }
    }

    pub async fn set_side_away(&self, side: Side, away: bool) {
        {
            let mut g = self.inner.write().await;
            g.config.side_mut(side).away = away;
            let _ = g.config.save_atomic(&g.config_path);
        }
        if away {
            self.end_thermal_wake(side, true, true).await;
            self.set_side_thermal(side, Some(false), None).await;
        } else {
            self.broadcast().await;
        }
    }

    pub async fn set_side_skip_alarm(&self, side: Side, skip: bool) {
        {
            let mut g = self.inner.write().await;
            g.config.side_mut(side).overrides.skip_alarm_until = if skip {
                Some(Utc::now() + chrono::Duration::hours(24))
            } else {
                None
            };
            let _ = g.config.save_atomic(&g.config_path);
        }
        if skip {
            self.end_thermal_wake(side, true, true).await;
        }
        self.broadcast().await;
    }

    pub async fn set_side_thermal_wake(&self, side: Side, enabled: bool) {
        {
            let mut g = self.inner.write().await;
            for sched in g.config.side_mut(side).schedules.values_mut() {
                sched.alarm.thermal_wake = enabled;
            }
            let _ = g.config.save_atomic(&g.config_path);
        }
        if !enabled {
            self.end_thermal_wake(side, false, false).await;
        }
        self.broadcast().await;
    }

    pub async fn set_side_thermal_wake_temp(&self, side: Side, temp_f: f32) {
        let clamped = temp_f.clamp(55.0, 110.0).round();
        {
            let mut g = self.inner.write().await;
            for sched in g.config.side_mut(side).schedules.values_mut() {
                sched.alarm.temp_f = Some(clamped);
            }
            let _ = g.config.save_atomic(&g.config_path);
        }
        self.broadcast().await;
    }

    pub async fn set_side_schedule_mode(&self, side: Side, mode: ScheduleMode) {
        {
            let mut g = self.inner.write().await;
            g.config.side_mut(side).schedule_mode = mode;
            if mode == ScheduleMode::Fixed {
                let rt = match side {
                    Side::Left => &mut g.left,
                    Side::Right => &mut g.right,
                };
                rt.adaptive_phase = None;
                rt.adaptive_reason = None;
                rt.bed_entry_at = None;
            }
            let _ = g.config.save_atomic(&g.config_path);
        }
        self.broadcast().await;
    }

    pub async fn update_side_adaptive(
        &self,
        side: Side,
        mode: ScheduleMode,
        mut adaptive: AdaptiveConfig,
    ) {
        adaptive.clamp_in_place();
        {
            let mut g = self.inner.write().await;
            let sc = g.config.side_mut(side);
            sc.schedule_mode = mode;
            sc.adaptive = adaptive;
            if mode == ScheduleMode::Fixed {
                let rt = match side {
                    Side::Left => &mut g.left,
                    Side::Right => &mut g.right,
                };
                rt.adaptive_phase = None;
                rt.adaptive_reason = None;
                rt.bed_entry_at = None;
            }
            let _ = g.config.save_atomic(&g.config_path);
        }
        self.broadcast().await;
    }

    pub async fn update_adaptive_meta(&self, side: Side, dec: &AdaptiveDecision) {
        let changed = {
            let mut g = self.inner.write().await;
            let rt = match side {
                Side::Left => &mut g.left,
                Side::Right => &mut g.right,
            };
            let next_phase = dec.phase.map(str::to_string);
            let ch = rt.adaptive_phase != next_phase
                || rt.adaptive_reason != dec.reason
                || rt.bed_entry_at != dec.bed_entry_at;
            rt.adaptive_phase = next_phase;
            rt.adaptive_reason = dec.reason.clone();
            rt.bed_entry_at = dec.bed_entry_at;
            ch
        };
        if changed {
            self.broadcast().await;
        }
    }

    pub async fn trigger_prime(&self) {
        {
            let mut g = self.inner.write().await;
            g.hardware.priming = true;
        }
        let _ = self.hw_tx.send(HardwareCmd::Prime).await;
        self.broadcast().await;
    }

    pub async fn set_led(&self, mode: Option<LedMode>, enabled: bool, rgb: [u8; 3], brightness: u8) {
        {
            let mut g = self.inner.write().await;
            if let Some(m) = mode {
                g.config.led.mode = m;
            }
            g.config.led.color = rgb;
            g.config.led.brightness = brightness;
            g.hardware.led_enabled = enabled;
            g.hardware.led_rgb = rgb;
            g.hardware.led_brightness = brightness;
            let _ = g.config.save_atomic(&g.config_path);
        }
        let _ = self
            .hw_tx
            .send(HardwareCmd::SetLed {
                enabled,
                rgb,
                brightness,
            })
            .await;
        self.broadcast().await;
    }

    pub async fn handle_cover_tap(&self, side: Side, count: u8) {
        let (action, feedback, curr_on, curr_temp, ringing, thermal_wake) = {
            let mut g = self.inner.write().await;
            let inner = &mut *g;
            let (side_rt, side_cfg) = match side {
                Side::Left => (&mut inner.left, &inner.config.left),
                Side::Right => (&mut inner.right, &inner.config.right),
            };
            side_rt.last_tap_count = Some(count);
            side_rt.last_tap_at = Some(Utc::now());
            let act = match count {
                2 => side_cfg.taps.double_tap.clone(),
                3 => side_cfg.taps.triple_tap.clone(),
                4 | 5 => side_cfg.taps.quad_tap.clone(),
                _ => TapAction::None,
            };
            (
                act,
                side_cfg.tap_feedback,
                side_rt.is_on,
                side_rt.target_temp_f,
                side_rt.alarm_ringing,
                side_rt.thermal_wake_active,
            )
        };

        // Pod 4 Sensor MCU firmware automatically stops a ringing alarm on any >= 2 tap;
        // mirror that here (and also end a thermal wake hold on >= 2 tap) so dismissing wake
        // alarms never shifts temperature or leaves the bed baking.
        if (ringing || thermal_wake) && count >= 2 {
            self.dismiss_alarm(side).await;
            return;
        }

        if feedback && count >= 2 && !matches!(action, TapAction::None) {
            let _ = self
                .hw_tx
                .send(HardwareCmd::TapFeedback { side, taps: count })
                .await;
        }

        match action {
            TapAction::None => {
                self.broadcast().await;
            }
            TapAction::TempDelta { delta_f } => {
                let next = (curr_temp + f32::from(delta_f)).clamp(55.0, 110.0);
                self.record_manual_temp_delta(side, next - curr_temp).await;
                self.emit_thermal_feedback(side, "tap", curr_temp, next)
                    .await;
                self.set_side_thermal(side, Some(true), Some(next)).await;
            }
            TapAction::DismissAlarm => {
                self.dismiss_alarm(side).await;
            }
            TapAction::TogglePower => {
                if curr_on {
                    self.mark_manual_off(side).await;
                }
                self.set_side_thermal(side, Some(!curr_on), None).await;
            }
            TapAction::DismissOrTogglePower { .. } => {
                if ringing {
                    self.dismiss_alarm(side).await;
                } else {
                    if curr_on {
                        self.mark_manual_off(side).await;
                    }
                    self.set_side_thermal(side, Some(!curr_on), None).await;
                }
            }
        }
    }

    pub async fn emit_thermal_feedback(
        &self,
        side: Side,
        source: &'static str,
        prev_f: f32,
        new_f: f32,
    ) {
        if self.raw_tx.receiver_count() == 0 || (new_f - prev_f).abs() < 0.25 {
            return;
        }
        let g = self.inner.read().await;
        let rt = match side {
            Side::Left => &g.left,
            Side::Right => &g.right,
        };
        if !rt.present {
            return;
        }
        let _ = self.raw_tx.send(RawSensorEvent::Feedback {
            ts: Utc::now().timestamp_millis(),
            side: side.as_str(),
            source,
            prev_f,
            new_f,
            delta_f: ((new_f - prev_f) * 10.0).round() / 10.0,
            stage: rt.adaptive_phase.clone(),
            ambient_f: g.hardware.ambient.as_ref().map(|a| a.temp_f),
        });
    }

    pub async fn set_external_nudge(
        &self,
        side: Side,
        offset_f: f32,
        stage: Option<String>,
        ttl_secs: u32,
        confidence: Option<f32>,
        reason: Option<String>,
    ) {
        let clamped_off = ((offset_f.clamp(-4.0, 4.0)) * 2.0).round() / 2.0;
        let ttl = i64::from(ttl_secs.clamp(60, 3600));
        let clean_stage = stage.and_then(|s| match s.to_ascii_lowercase().as_str() {
            "awake" | "light" | "deep" | "rem" => Some(s.to_ascii_lowercase()),
            _ => None,
        });
        let entry = ExternalNudge {
            offset_f: clamped_off,
            stage: clean_stage,
            confidence: confidence.map(|c| c.clamp(0.0, 1.0)),
            reason: reason.map(|r| r.chars().take(64).collect()),
            expires_at: Utc::now() + chrono::Duration::seconds(ttl),
        };
        {
            let mut g = self.inner.write().await;
            let rt = match side {
                Side::Left => &mut g.left,
                Side::Right => &mut g.right,
            };
            rt.external_nudge = Some(entry);
        }
        self.broadcast().await;
    }

    pub async fn clear_external_nudge(&self, side: Side) {
        let changed = {
            let mut g = self.inner.write().await;
            let rt = match side {
                Side::Left => &mut g.left,
                Side::Right => &mut g.right,
            };
            rt.external_nudge.take().is_some()
        };
        if changed {
            self.broadcast().await;
        }
    }

    pub async fn is_benchmark_active(&self) -> bool {
        self.inner.read().await.benchmark.is_some()
    }

    pub async fn start_benchmark(
        &self,
        heat_secs: Option<u64>,
        cool_secs: Option<u64>,
    ) -> Result<(), String> {
        let raw_heat = heat_secs.unwrap_or(DEFAULT_HEAT_SECS);
        let heat = if raw_heat == 0 {
            0
        } else {
            raw_heat.clamp(60, 1800)
        };
        let cool = cool_secs.unwrap_or(DEFAULT_COOL_SECS).clamp(120, 2700);
        let init_phase: &'static str = if heat == 0 { "cooling" } else { "heating" };
        let init_target_f = if heat == 0 { COOL_TARGET_F } else { HEAT_TARGET_F };
        let gen = {
            let mut guard = self.inner.write().await;
            let g = &mut *guard;
            if g.benchmark.is_some() {
                return Err("Thermal benchmark is already running".into());
            }
            if g.hardware.priming {
                return Err("Cannot run thermal benchmark while priming".into());
            }
            if g.hardware.water_tank_present == Some(false) {
                return Err("Water tank low or missing — refill before running benchmark".into());
            }
            if g.left.present || g.right.present {
                return Err("Bed must be empty to run thermal benchmark".into());
            }
            g.benchmark_gen = g.benchmark_gen.wrapping_add(1);
            g.benchmark_prev_targets = Some((g.left.target_temp_f, g.right.target_temp_f));
            let mut acc = BenchmarkAccumulator::new(Utc::now(), heat, cool);
            acc.record_sample(BenchmarkReading {
                t_s: 0,
                phase: init_phase,
                left_f: g.left.current_temp_f,
                right_f: g.right.current_temp_f,
                heatsink_c: g.hardware.heatsink_c,
                fan_rpm: g.hardware.top_fan_rpm,
                ambient_f: g.hardware.ambient.as_ref().map(|a| a.temp_f),
            });
            g.benchmark = Some(acc);
            g.left.is_on = true;
            g.left.target_temp_f = init_target_f;
            g.left.wire_target_f = Some(init_target_f);
            g.right.is_on = true;
            g.right.target_temp_f = init_target_f;
            g.right.wire_target_f = Some(init_target_f);
            g.left_cascade.reset();
            g.right_cascade.reset();
            g.benchmark_gen
        };

        tracing::info!(
            heat_secs = heat,
            cool_secs = cool,
            init_phase,
            "Starting thermal benchmark (enabling Frozen fast mode)"
        );
        let _ = self.hw_tx.send(HardwareCmd::SetFrozenFastMode(true)).await;
        for side in [Side::Left, Side::Right] {
            let _ = self
                .hw_tx
                .send(HardwareCmd::SetTargetTemp {
                    side,
                    enabled: true,
                    temp_f: init_target_f,
                })
                .await;
        }
        self.broadcast().await;

        let st = self.clone();
        tokio::spawn(async move {
            let started = Instant::now();
            let mut in_cooling = heat == 0;
            let mut last_sample_s: u64 = 0;
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(5));
            tick.tick().await;

            loop {
                tick.tick().await;
                let elapsed = started.elapsed().as_secs();
                let mut switch_to_cool = false;
                let mut finish_reason: Option<&'static str> = None;

                {
                    let mut guard = st.inner.write().await;
                    let g = &mut *guard;
                    if g.benchmark_gen != gen || g.benchmark.is_none() {
                        return;
                    }
                    let l_f = g.left.current_temp_f;
                    let r_f = g.right.current_temp_f;
                    let hs_c = g.hardware.heatsink_c;
                    let fan_rpm = g.hardware.top_fan_rpm;
                    let amb_f = g.hardware.ambient.as_ref().map(|a| a.temp_f);
                    let occupied = g.left.present || g.right.present;

                    if occupied {
                        finish_reason = Some("aborted_occupied");
                    } else if hs_c.map(|h| h > MAX_SAFE_HEATSINK_C).unwrap_or(false) {
                        finish_reason = Some("aborted_heatsink");
                    } else if !in_cooling && elapsed >= heat {
                        in_cooling = true;
                        switch_to_cool = true;
                        g.left.target_temp_f = COOL_TARGET_F;
                        g.left.wire_target_f = Some(COOL_TARGET_F);
                        g.right.target_temp_f = COOL_TARGET_F;
                        g.right.wire_target_f = Some(COOL_TARGET_F);
                    } else if elapsed >= heat + cool {
                        finish_reason = Some("completed");
                    }

                    let phase = if in_cooling { "cooling" } else { "heating" };
                    if let Some(acc) = &mut g.benchmark {
                        acc.phase = phase;
                        acc.elapsed_secs = elapsed;
                        acc.phase_elapsed_secs = if in_cooling {
                            elapsed.saturating_sub(heat)
                        } else {
                            elapsed
                        };
                        if switch_to_cool
                            || finish_reason.is_some()
                            || elapsed >= last_sample_s + 15
                        {
                            last_sample_s = elapsed;
                            acc.record_sample(BenchmarkReading {
                                t_s: elapsed,
                                phase,
                                left_f: l_f,
                                right_f: r_f,
                                heatsink_c: hs_c,
                                fan_rpm,
                                ambient_f: amb_f,
                            });
                        }
                    }
                }

                if let Some(reason) = finish_reason {
                    st.finish_benchmark(gen, reason).await;
                    return;
                }

                if switch_to_cool {
                    tracing::info!("Thermal benchmark switching to dual max-cooling phase (55°F)");
                    for side in [Side::Left, Side::Right] {
                        let _ = st
                            .hw_tx
                            .send(HardwareCmd::SetTargetTemp {
                                side,
                                enabled: true,
                                temp_f: COOL_TARGET_F,
                            })
                            .await;
                    }
                }
                st.broadcast().await;
            }
        });

        Ok(())
    }

    pub async fn stop_benchmark(&self) -> bool {
        let gen = {
            let g = self.inner.read().await;
            if g.benchmark.is_none() {
                return false;
            }
            g.benchmark_gen
        };
        self.finish_benchmark(gen, "stopped").await;
        true
    }

    async fn finish_benchmark(&self, expected_gen: u64, status: &str) {
        let restore = {
            let mut guard = self.inner.write().await;
            let g = &mut *guard;
            if g.benchmark_gen != expected_gen {
                return;
            }
            let Some(acc) = g.benchmark.take() else {
                return;
            };
            g.benchmark_gen = g.benchmark_gen.wrapping_add(1);
            let elapsed = acc.elapsed_secs;
            let result = acc.finalize(Utc::now(), status);
            if status != "stopped" || elapsed >= 60 {
                g.benchmark_history.insert(0, result);
                g.benchmark_history.truncate(10);
            }
            let (prev_l, prev_r) = g.benchmark_prev_targets.take().unwrap_or((70.0, 70.0));
            g.left.is_on = false;
            g.left.target_temp_f = prev_l;
            g.left.wire_target_f = None;
            g.left.heatsink_yielding = false;
            g.left_cascade.reset();
            g.right.is_on = false;
            g.right.target_temp_f = prev_r;
            g.right.wire_target_f = None;
            g.right.heatsink_yielding = false;
            g.right_cascade.reset();
            let ps = g.to_persisted();
            let path = g.config.state_path.clone();
            Some((prev_l, prev_r, ps, path))
        };

        if let Some((prev_l, prev_r, ps, path)) = restore {
            tracing::info!(status, "Thermal benchmark finished; disabling Frozen fast mode & restoring both sides off");
            ps.save_atomic(&path);
            let _ = self.hw_tx.send(HardwareCmd::SetFrozenFastMode(false)).await;
            let _ = self
                .hw_tx
                .send(HardwareCmd::SetTargetTemp {
                    side: Side::Left,
                    enabled: false,
                    temp_f: prev_l,
                })
                .await;
            let _ = self
                .hw_tx
                .send(HardwareCmd::SetTargetTemp {
                    side: Side::Right,
                    enabled: false,
                    temp_f: prev_r,
                })
                .await;
            self.broadcast().await;
        }
    }

    pub async fn mark_manual_off(&self, side: Side) {
        let mut g = self.inner.write().await;
        let rt = match side {
            Side::Left => &mut g.left,
            Side::Right => &mut g.right,
        };
        rt.manual_off_at = Some(Utc::now());
        rt.pending_manual_delta_f = 0.0;
    }

    pub async fn record_manual_temp_delta(&self, side: Side, delta_f: f32) {
        if delta_f.abs() < 0.25 {
            return;
        }
        let mut g = self.inner.write().await;
        let rt = match side {
            Side::Left => &mut g.left,
            Side::Right => &mut g.right,
        };
        if rt.present {
            rt.pending_manual_delta_f = (rt.pending_manual_delta_f + delta_f).clamp(-6.0, 6.0);
        }
    }

    pub async fn take_manual_temp_delta(&self, side: Side) -> f32 {
        let mut g = self.inner.write().await;
        let rt = match side {
            Side::Left => &mut g.left,
            Side::Right => &mut g.right,
        };
        let d = rt.pending_manual_delta_f;
        rt.pending_manual_delta_f = 0.0;
        d
    }

    pub async fn initial_adaptive_checkpoints(
        &self,
    ) -> (Option<AdaptiveCheckpoint>, Option<AdaptiveCheckpoint>) {
        let g = self.inner.read().await;
        (g.left_adaptive_cp.clone(), g.right_adaptive_cp.clone())
    }

    pub async fn save_adaptive_checkpoint(&self, side: Side, cp: Option<AdaptiveCheckpoint>) {
        let (ps, path) = {
            let mut g = self.inner.write().await;
            let slot = match side {
                Side::Left => &mut g.left_adaptive_cp,
                Side::Right => &mut g.right_adaptive_cp,
            };
            if *slot == cp {
                return;
            }
            *slot = cp;
            (g.to_persisted(), g.config.state_path.clone())
        };
        ps.save_atomic(&path);
    }

    pub async fn clear_adaptive_meta(&self, side: Side) {
        let changed = {
            let mut g = self.inner.write().await;
            let rt = match side {
                Side::Left => &mut g.left,
                Side::Right => &mut g.right,
            };
            let had = rt.adaptive_phase.is_some()
                || rt.adaptive_reason.is_some()
                || rt.bed_entry_at.is_some();
            rt.adaptive_phase = None;
            rt.adaptive_reason = None;
            rt.bed_entry_at = None;
            had
        };
        if changed {
            self.broadcast().await;
        }
    }

    pub async fn sessions_dir(&self) -> PathBuf {
        let g = self.inner.read().await;
        crate::sessions::sessions_dir_for(&g.config.state_path)
    }

    pub async fn push_log(&self, source: &str, line: String) {
        let mut g = self.inner.write().await;
        g.log_total = g.log_total.wrapping_add(1);
        let seq = g.log_total;
        if g.logs.len() >= 200 {
            g.logs.pop_front();
        }
        g.logs.push_back(McuLogEntry {
            seq,
            ts: Utc::now(),
            source: source.to_string(),
            line,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pause_thermal_wake_ramp_keeps_alarm_armed_and_resumes_on_return() {
        let (hw_tx, _hw_rx) = mpsc::channel(16);
        let (cal_tx, _cal_rx) = mpsc::channel(4);
        let st = AppState::new(
            Config::default(),
            PathBuf::from("/tmp/nocturne-test-unused.toml"),
            true,
            PersistedState::default(),
            hw_tx,
            cal_tx,
        );
        let key = "2026-12-27 09:30";

        // Ramp starts at 09:00
        st.apply_thermal_wake_step(Side::Right, key, "ramp", Some(80.0))
            .await;
        assert!(!st.is_wake_suppressed(Side::Right, key, true).await);

        // Extended empty bed pauses ramp heat WITHOUT dismissing alarm or ending session!
        st.pause_thermal_wake_ramp(Side::Right).await;
        let snap = st.snapshot().await;
        assert!(!snap.right.is_on);
        assert!(!snap.right.thermal_wake_active);
        assert_eq!(snap.right.wake_ended_gen, 0);
        assert!(!st.is_alarm_dismissed(Side::Right, key).await);
        assert!(st.is_wake_suppressed(Side::Right, key, false).await);

        // Climbing back into bed before 09:30 clears pause so ramp resumes and alarm still fires!
        assert!(!st.is_wake_suppressed(Side::Right, key, true).await);
        assert!(!st.is_alarm_dismissed(Side::Right, key).await);

        // Post-alarm hold exit DOES dismiss alarm and end session cleanly.
        st.apply_thermal_wake_step(Side::Right, key, "hold", Some(110.0))
            .await;
        st.end_thermal_wake(Side::Right, true, true).await;
        assert!(st.is_alarm_dismissed(Side::Right, key).await);
        assert!(st.is_wake_suppressed(Side::Right, key, true).await);
    }
}
