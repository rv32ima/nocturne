use std::path::PathBuf;
use std::time::{Duration, Instant};

use clap::Parser;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tracing_subscriber::EnvFilter;

use nocturne::biometrics::breathing::{BreathingMetrics, BreathingTracker};
use nocturne::biometrics::heart_rate::{BcgTracker, HeartMetrics};
use nocturne::biometrics::motion::MotionTracker;
use nocturne::biometrics::presence::{PresenceBaseline, PresenceDetector};
use nocturne::config::{c_to_f, Config, LedMode, Side};
use nocturne::hardware::{HardwareCmd, HardwareEvent};
use nocturne::protocol::sensor::{CapacitanceZones, PiezoBatch};
use nocturne::state::{AppInner, AppState, PersistedState, RawSensorEvent, SideRuntime};
use nocturne::{hardware, mqtt, scheduler, spool, web};

#[derive(Parser, Debug)]
#[command(name = "nocturne", version, about = "Offline-first Rust daemon & OLED bedside UI for Eight Sleep Pod 4")]
struct Cli {
    /// Path to TOML configuration file
    #[arg(short, long, default_value = "./nocturne.local.toml")]
    config: PathBuf,

    /// Run with simulated Pod 4 hardware (for local macOS dev & UI testing)
    #[arg(long)]
    mock: bool,

    /// Override HTTP listen address (e.g. 127.0.0.1:3000)
    #[arg(long)]
    listen: Option<String>,
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("nocturne=info")),
        )
        .init();

    let cli = Cli::parse();

    let mut cfg = if cli.config.exists() {
        match Config::load(&cli.config) {
            Ok(c) => {
                tracing::info!(path = %cli.config.display(), "Loaded configuration");
                c
            }
            Err(e) => {
                tracing::error!(path = %cli.config.display(), error = %e, "Failed to parse config");
                std::process::exit(1);
            }
        }
    } else {
        let mut c = Config::default();
        if cli.mock {
            c.http_listen = "127.0.0.1:3000".into();
        }
        if let Err(e) = c.save_atomic(&cli.config) {
            tracing::warn!(error = %e, "Could not persist default config");
        } else {
            tracing::info!(path = %cli.config.display(), "Created default configuration");
        }
        c
    };

    if let Some(listen) = cli.listen {
        cfg.http_listen = listen;
    }

    let persisted = PersistedState::load(&cfg.state_path);
    let (hw_tx, hw_rx) = mpsc::channel::<HardwareCmd>(128);
    let (evt_tx, mut evt_rx) = mpsc::channel::<HardwareEvent>(256);
    let (cal_tx, mut cal_rx) = mpsc::channel::<()>(8);

    let state = AppState::new(
        cfg.clone(),
        cli.config.clone(),
        cli.mock,
        persisted.clone(),
        hw_tx.clone(),
        cal_tx,
    );

    // Keep the process-external tmpfs raw telemetry ring spool subscribed before
    // hardware starts so zero frames are dropped during boot, Wi-Fi outages, or restarts.
    spool::spawn_writer(state.raw_spool.clone(), state.raw_tx.subscribe());

    // Spawn hardware backend
    if cli.mock {
        tracing::info!("Starting in MOCK Pod 4 simulation mode");
        hardware::mock::spawn(hw_rx, evt_tx);
    } else {
        tracing::info!(
            frozen = %cfg.hardware.frozen_port,
            sensor = %cfg.hardware.sensor_port,
            "Starting direct Pod 4 UART + I2C backend"
        );
        hardware::uart::spawn(cfg.hardware.clone(), hw_rx, evt_tx);
    }

    // Reconcile Frozen MCU thermal state immediately on startup so neither side can stay
    // silently running (or silently off) out of sync with nocturne across restarts.
    state.sync_initial_thermal().await;

    // Apply initial LED mode
    match cfg.led.mode {
        LedMode::Off => {
            let _ = hw_tx
                .send(HardwareCmd::SetLed {
                    enabled: false,
                    rgb: [0, 0, 0],
                    brightness: 0,
                })
                .await;
        }
        LedMode::Manual | LedMode::Status => {
            let _ = hw_tx
                .send(HardwareCmd::SetLed {
                    enabled: true,
                    rgb: cfg.led.color,
                    brightness: cfg.led.brightness,
                })
                .await;
        }
        LedMode::Startup => {
            let tx = hw_tx.clone();
            let br = cfg.led.brightness;
            tokio::spawn(async move {
                let _ = tx
                    .send(HardwareCmd::SetLed {
                        enabled: true,
                        rgb: [0, 200, 120],
                        brightness: br.max(32),
                    })
                    .await;
                tokio::time::sleep(Duration::from_secs(5)).await;
                let _ = tx
                    .send(HardwareCmd::SetLed {
                        enabled: false,
                        rgb: [0, 0, 0],
                        brightness: 0,
                    })
                    .await;
            });
        }
    }

    // Hardware event consumer + biometrics processor
    let evt_state = state.clone();
    let state_path = cfg.state_path.clone();
    let mock_mode = cli.mock;
    tokio::spawn(async move {
        let mut processor = EventProcessor::new(
            evt_state,
            state_path,
            mock_mode,
            persisted.presence_baseline,
        )
        .await;
        loop {
            tokio::select! {
                Some(()) = cal_rx.recv() => processor.handle_calibration().await,
                Some(ev) = evt_rx.recv() => processor.handle_event(ev).await,
                else => break,
            }
        }
    });

    // Spawn on-device scheduler & optional MQTT bridge
    scheduler::spawn(state.clone());
    mqtt::spawn(state.clone(), cfg.mqtt.clone());

    // Start HTTP + WebSocket UI server
    let app = web::router(state);
    let listener = TcpListener::bind(&cfg.http_listen)
        .await
        .expect("failed to bind HTTP listen address");
    tracing::info!(addr = %cfg.http_listen, "Nocturne bedside UI & API listening");

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .expect("HTTP server error");
}

#[derive(Default)]
struct RawDecimator {
    piezo34_acc: (f64, f64, usize),
    lps_decim_idx: usize,
}

impl RawDecimator {
    fn decimate_piezo34(&mut self, batch: &PiezoBatch) -> Option<RawSensorEvent> {
        // Pod 4 0x34 true 500 Hz piezo-dual BCG: 5x block-average to 100 Hz
        // anti-aliased archive (preserves full 5-40 Hz J-wave harmonics).
        let stride: usize = if batch.nominal_freq_hz >= 400 { 5 } else { 1 };
        let mut l_out = Vec::with_capacity(batch.left.len() / stride + 1);
        let mut r_out = Vec::with_capacity(batch.right.len() / stride + 1);
        for (&lv, &rv) in batch.left.iter().zip(batch.right.iter()) {
            self.piezo34_acc.0 += lv;
            self.piezo34_acc.1 += rv;
            self.piezo34_acc.2 += 1;
            if self.piezo34_acc.2 >= stride {
                let d = self.piezo34_acc.2 as f64;
                l_out.push((self.piezo34_acc.0 / d).round() as i32);
                r_out.push((self.piezo34_acc.1 / d).round() as i32);
                self.piezo34_acc = (0.0, 0.0, 0);
            }
        }
        if l_out.is_empty() {
            return None;
        }
        Some(RawSensorEvent::Piezo {
            ts: chrono::Utc::now().timestamp_millis(),
            fw_ts: batch.timestamp_ms,
            hz: (batch.nominal_freq_hz / stride as u32).max(1),
            l: l_out,
            r: r_out,
        })
    }

    fn decimate_lps35(&mut self, batch: &PiezoBatch) -> Option<RawSensorEvent> {
        // Pod 4 0x35 `lps` barometric pressure repeats each 50 Hz sample 4x
        // inside the 200 Hz frame; decimate by 4x (~50 Hz).
        let stride = if batch.nominal_freq_hz >= 180 { 4 } else { 1 };
        let mut l_out = Vec::with_capacity(batch.left.len() / stride + 1);
        let mut r_out = Vec::with_capacity(batch.right.len() / stride + 1);
        for (&lv, &rv) in batch.left.iter().zip(batch.right.iter()) {
            if self.lps_decim_idx.is_multiple_of(stride) {
                l_out.push(lv.round() as i32);
                r_out.push(rv.round() as i32);
            }
            self.lps_decim_idx = self.lps_decim_idx.wrapping_add(1);
        }
        if l_out.is_empty() {
            return None;
        }
        Some(RawSensorEvent::Lps {
            ts: chrono::Utc::now().timestamp_millis(),
            fw_ts: batch.timestamp_ms,
            hz: (batch.nominal_freq_hz / stride as u32).max(1),
            l: l_out,
            r: r_out,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WakeExitAction {
    None,
    /// Post-alarm hold/ringing + >=60s empty bed: user is up for the morning.
    EndHold,
    /// Pre-alarm ramp + >=15m empty bed: pause heat without dismissing the alarm.
    PauseRamp,
}

const WAKE_HOLD_EXIT_DEBOUNCE: Duration = Duration::from_secs(60);
const WAKE_RAMP_EMPTY_PAUSE: Duration = Duration::from_secs(15 * 60);

struct SideBiometrics {
    hr: BcgTracker,
    br: BreathingTracker,
    motion: MotionTracker,
    wake_empty_since: Option<Instant>,
}

struct BrMotionUpdate {
    br: BreathingMetrics,
    motion_15s: f32,
    restlessness_5m: f32,
    mature_5m: bool,
}

impl SideBiometrics {
    fn new() -> Self {
        Self {
            hr: BcgTracker::new(500.0),
            br: BreathingTracker::new(200.0),
            motion: MotionTracker::new(200),
            wake_empty_since: None,
        }
    }

    /// Reconcile presence transition & phase-aware thermal-wake empty-bed debounce.
    /// Returns `(presence_changed, wake_exit_action)`.
    fn reconcile_presence(&mut self, rt: &mut SideRuntime, present: bool) -> (bool, WakeExitAction) {
        self.reconcile_presence_at(rt, present, Instant::now())
    }

    fn reconcile_presence_at(
        &mut self,
        rt: &mut SideRuntime,
        present: bool,
        now: Instant,
    ) -> (bool, WakeExitAction) {
        let mut changed = false;
        if rt.present != present {
            rt.present = present;
            changed = true;
            if !present {
                self.hr.reset();
                self.br.reset();
                self.motion.reset();
                rt.heart_rate_bpm = None;
                rt.hrv_rmssd_ms = None;
                rt.breathing_rate_rpm = None;
                rt.motion_index = None;
                rt.restlessness_5m = None;
                rt.motion_mature_5m = false;
                rt.fresh_hr_bpm = None;
                rt.fresh_br_rpm = None;
                rt.fresh_br_r = None;
            } else {
                self.wake_empty_since = None;
            }
        }

        let watch_wake = rt.thermal_wake_active || rt.alarm_ringing;
        if !watch_wake || rt.present {
            self.wake_empty_since = None;
            return (changed, WakeExitAction::None);
        }

        let since = *self.wake_empty_since.get_or_insert(now);
        let elapsed = now.saturating_duration_since(since);
        let in_hold_or_ringing =
            rt.alarm_ringing || rt.thermal_wake_phase.as_deref() == Some("hold");
        if in_hold_or_ringing {
            if elapsed >= WAKE_HOLD_EXIT_DEBOUNCE {
                self.wake_empty_since = None;
                return (changed, WakeExitAction::EndHold);
            }
        } else if rt.thermal_wake_phase.as_deref() == Some("ramp")
            && elapsed >= WAKE_RAMP_EMPTY_PAUSE
        {
            self.wake_empty_since = None;
            return (changed, WakeExitAction::PauseRamp);
        }

        (changed, WakeExitAction::None)
    }

    fn apply_hr(rt: &mut SideRuntime, m: HeartMetrics) {
        if rt.present {
            rt.heart_rate_bpm = m.bpm;
            rt.hrv_rmssd_ms = m.rmssd_ms;
            rt.fresh_hr_bpm = m.fresh_bpm;
            rt.fresh_hr_seq = m.fresh_seq;
        }
    }

    fn apply_br_motion(rt: &mut SideRuntime, u: BrMotionUpdate) {
        if rt.present {
            rt.breathing_rate_rpm = u.br.rpm;
            rt.fresh_br_rpm = u.br.fresh_rpm;
            rt.fresh_br_r = u.br.fresh_r;
            rt.fresh_br_seq = u.br.fresh_seq;
            rt.motion_index = Some(u.motion_15s);
            rt.restlessness_5m = Some(u.restlessness_5m);
            rt.motion_mature_5m = u.mature_5m;
        }
    }
}

struct EventProcessor {
    state: AppState,
    state_path: PathBuf,
    mock_mode: bool,
    presence: PresenceDetector,
    sides: [SideBiometrics; 2],
    last_hr_hz: u32,
    last_lps_hz: u32,
    saw_piezo34: bool,
    decimator: RawDecimator,
    last_broadcast: Instant,
}

impl EventProcessor {
    async fn new(
        state: AppState,
        state_path: PathBuf,
        mock_mode: bool,
        baseline: Option<PresenceBaseline>,
    ) -> Self {
        let presence = PresenceDetector::new(baseline);
        if let Some(bl) = presence.baseline().cloned() {
            state.inner.write().await.hardware.cap_baseline = Some(bl);
        }
        Self {
            state,
            state_path,
            mock_mode,
            presence,
            sides: [SideBiometrics::new(), SideBiometrics::new()],
            last_hr_hz: 500,
            last_lps_hz: 200,
            saw_piezo34: false,
            decimator: RawDecimator::default(),
            last_broadcast: Instant::now() - Duration::from_secs(10),
        }
    }

    async fn handle_calibration(&mut self) {
        tracing::info!("Starting 10s empty-bed capacitance presence calibration");
        self.presence.start_calibration();
        self.state.inner.write().await.hardware.cap_calibrating = true;
        self.state.broadcast().await;
    }

    fn build_thermal_event(g: &AppInner) -> RawSensorEvent {
        RawSensorEvent::Thermal {
            ts: chrono::Utc::now().timestamp_millis(),
            left_on: g.left.is_on,
            left_target_f: g.left.target_temp_f,
            left_temp_f: g.left.current_temp_f,
            left_wire_f: g.left.wire_target_f,
            left_supply_f: g
                .left
                .supply_temp_c
                .map(|c| (c_to_f(c) * 10.0).round() / 10.0),
            right_on: g.right.is_on,
            right_target_f: g.right.target_temp_f,
            right_temp_f: g.right.current_temp_f,
            right_wire_f: g.right.wire_target_f,
            right_supply_f: g
                .right
                .supply_temp_c
                .map(|c| (c_to_f(c) * 10.0).round() / 10.0),
            heatsink_c: g.hardware.heatsink_c.map(|c| (c * 10.0).round() / 10.0),
            top_fan_rpm: g.hardware.top_fan_rpm,
            bottom_fan_rpm: g.hardware.bottom_fan_rpm,
        }
    }

    async fn handle_event(&mut self, ev: HardwareEvent) {
        let mut force_broadcast = false;
        match ev {
            HardwareEvent::FrozenLink(up) => {
                self.state.inner.write().await.hardware.frozen_link = up;
                force_broadcast = true;
            }
            HardwareEvent::SensorLink(up) => {
                self.state.inner.write().await.hardware.sensor_link = up;
                force_broadcast = true;
            }
            HardwareEvent::Temperatures(t) => {
                let mut g = self.state.inner.write().await;
                g.left.supply_temp_c = Some(t.left_c);
                g.right.supply_temp_c = Some(t.right_c);
                g.hardware.heatsink_c = Some(t.heatsink_c);
                g.hardware.raw_temps_c = Some([
                    t.left_c,
                    t.right_c,
                    t.heatsink_c,
                    t.hub_ambient_c.unwrap_or(0.0),
                ]);
                // On Pod 4, `[flowrate] t0/t1` reports the actual mattress return water
                // loop while `0x41`/`0xC1` reports the TEC-outlet supply thermistor inside
                // the ~45°C hub (which bakes up to ~115°F when a pump is idle). Prefer
                // `return_temp_c` whenever available, and only fall back to supply temp
                // when actively running (or in mock mode / Pod 3 without flowrate).
                if g.left.return_temp_c.is_none() && (g.left.is_on || self.mock_mode) {
                    g.left.current_temp_c = Some(t.left_c);
                    g.left.current_temp_f = Some((c_to_f(t.left_c) * 10.0).round() / 10.0);
                }
                if g.right.return_temp_c.is_none() && (g.right.is_on || self.mock_mode) {
                    g.right.current_temp_c = Some(t.right_c);
                    g.right.current_temp_f = Some((c_to_f(t.right_c) * 10.0).round() / 10.0);
                }
                if g.left.return_temp_c.is_none()
                    && g.right.return_temp_c.is_none()
                    && self.state.raw_tx.receiver_count() > 0
                {
                    let _ = self.state.raw_tx.send(Self::build_thermal_event(&g));
                }
            }
            HardwareEvent::FlowrateTemps { left_c, right_c } => {
                {
                    let mut g = self.state.inner.write().await;
                    g.left.return_temp_c = Some(left_c);
                    g.left.current_temp_c = Some(left_c);
                    g.left.current_temp_f = Some((c_to_f(left_c) * 10.0).round() / 10.0);
                    g.right.return_temp_c = Some(right_c);
                    g.right.current_temp_c = Some(right_c);
                    g.right.current_temp_f = Some((c_to_f(right_c) * 10.0).round() / 10.0);
                }
                self.state.step_thermal_cascade(left_c, right_c).await;
                if self.state.raw_tx.receiver_count() > 0 {
                    let g = self.state.inner.read().await;
                    let _ = self.state.raw_tx.send(Self::build_thermal_event(&g));
                }
            }
            HardwareEvent::WaterTankPresent(v) => {
                let changed = {
                    let mut g = self.state.inner.write().await;
                    let prev = g.hardware.water_tank_present;
                    g.hardware.water_tank_present = Some(v);
                    (prev != Some(v)).then(|| g.to_persisted())
                };
                if let Some(ps) = changed {
                    ps.save_atomic(&self.state_path);
                    force_broadcast = true;
                }
            }
            HardwareEvent::CapWater(cw) => {
                let ps = {
                    let mut g = self.state.inner.write().await;
                    g.hardware.capwater = Some(cw.into());
                    g.to_persisted()
                };
                ps.save_atomic(&self.state_path);
                force_broadcast = true;
            }
            HardwareEvent::Condensation(c) => {
                self.state.inner.write().await.hardware.condensation = Some(c.into());
            }
            HardwareEvent::TopFanRpm(rpm) => {
                self.state.inner.write().await.hardware.top_fan_rpm = Some(rpm);
            }
            HardwareEvent::BottomFanRpm(rpm) => {
                self.state.inner.write().await.hardware.bottom_fan_rpm = Some(rpm);
            }
            HardwareEvent::SolenoidAmps(a) => {
                self.state.inner.write().await.hardware.solenoid_amps = Some(a);
            }
            HardwareEvent::PrimingState(p) => {
                self.state.inner.write().await.hardware.priming = p;
                force_broadcast = true;
            }
            HardwareEvent::RawFrozenTemps(raw) => {
                self.state.inner.write().await.hardware.raw_temps_c = Some(raw);
            }
            HardwareEvent::Ambient(a) => {
                if self.state.raw_tx.receiver_count() > 0 {
                    let _ = self.state.raw_tx.send(RawSensorEvent::Ambient {
                        ts: chrono::Utc::now().timestamp_millis(),
                        temp_c: a.temp_c,
                        humidity_pct: a.humidity_pct,
                    });
                }
                self.state.inner.write().await.hardware.ambient = Some(a.into());
            }
            HardwareEvent::Capacitance(c) => {
                force_broadcast = self.handle_capacitance(c).await;
            }
            HardwareEvent::Piezo(batch) => {
                self.handle_piezo(batch).await;
            }
            HardwareEvent::Tap(tap) => {
                tracing::info!(
                    side = tap.side.as_str(),
                    count = tap.count,
                    "Cover tap gesture"
                );
                if self.state.raw_tx.receiver_count() > 0 {
                    let _ = self.state.raw_tx.send(RawSensorEvent::Tap {
                        ts: chrono::Utc::now().timestamp_millis(),
                        side: tap.side.as_str(),
                        count: tap.count,
                    });
                }
                self.state.handle_cover_tap(tap.side, tap.count).await;
                return;
            }
            HardwareEvent::McuLog { source, line } => {
                self.state.push_log(source, line).await;
            }
        }

        if force_broadcast || self.last_broadcast.elapsed() >= Duration::from_secs(1) {
            self.last_broadcast = Instant::now();
            self.state.broadcast().await;
        }
    }

    async fn handle_capacitance(&mut self, c: CapacitanceZones) -> bool {
        let mut force_broadcast = false;
        let (pstate, new_bl) = if self.mock_mode && self.presence.baseline().is_none() {
            let l = c.zones[0..3].iter().any(|&z| z > 1080);
            let r = c.zones[3..6].iter().any(|&z| z > 1080);
            (self.presence.force_state(l, r, c.zones), None)
        } else {
            self.presence.update(c.zones)
        };
        if let Some(bl) = new_bl {
            tracing::info!(zones = ?bl.zones, "Presence calibration complete");
            let ps = {
                let mut g = self.state.inner.write().await;
                g.hardware.cap_baseline = Some(bl);
                g.to_persisted()
            };
            ps.save_atomic(&self.state_path);
            force_broadcast = true;
        }

        let (cancel_l, cancel_r) = {
            let mut g = self.state.inner.write().await;
            g.hardware.cap_zones = pstate.zones;
            g.hardware.cap_calibrating = pstate.calibrating;
            g.hardware.piezo_ptp = self.presence.piezo_ptps();

            let (chg_l, can_l) = self.sides[0].reconcile_presence(&mut g.left, pstate.left);
            let (chg_r, can_r) = self.sides[1].reconcile_presence(&mut g.right, pstate.right);
            if chg_l || chg_r {
                force_broadcast = true;
            }

            if self.state.raw_tx.receiver_count() > 0 {
                let _ = self.state.raw_tx.send(RawSensorEvent::Cap {
                    ts: chrono::Utc::now().timestamp_millis(),
                    z: pstate.zones,
                    lp: g.left.present,
                    rp: g.right.present,
                    lhr: g.left.heart_rate_bpm,
                    rhr: g.right.heart_rate_bpm,
                    lfhr: g.left.fresh_hr_bpm,
                    rfhr: g.right.fresh_hr_bpm,
                    lhrv: g.left.hrv_rmssd_ms,
                    rhrv: g.right.hrv_rmssd_ms,
                    lbr: g.left.breathing_rate_rpm,
                    rbr: g.right.breathing_rate_rpm,
                    lfbr: g.left.fresh_br_rpm,
                    rfbr: g.right.fresh_br_rpm,
                    lbr_r: g.left.fresh_br_r,
                    rbr_r: g.right.fresh_br_r,
                    lrest: g.left.restlessness_5m,
                    rrest: g.right.restlessness_5m,
                    lstage: g.left.adaptive_phase.clone(),
                    rstage: g.right.adaptive_phase.clone(),
                    ptp: g.hardware.piezo_ptp,
                });
            }
            (can_l, can_r)
        };

        for (side, action) in [(Side::Left, cancel_l), (Side::Right, cancel_r)] {
            match action {
                WakeExitAction::EndHold => {
                    tracing::info!(
                        side = side.as_str(),
                        "Bed exit during thermal wake hold; ending wake & alarm"
                    );
                    self.state.end_thermal_wake(side, true, true).await;
                }
                WakeExitAction::PauseRamp => {
                    tracing::info!(
                        side = side.as_str(),
                        "Extended bed exit (15m) during thermal wake ramp; pausing heat (alarm stays armed)"
                    );
                    self.state.pause_thermal_wake_ramp(side).await;
                }
                WakeExitAction::None => {}
            }
        }
        force_broadcast
    }

    async fn handle_piezo(&mut self, batch: PiezoBatch) {
        let is_piezo34 = batch.tag == 0x34;
        let is_lps35 = batch.tag == 0x35;
        if is_piezo34 {
            self.saw_piezo34 = true;
        }
        let ts = (is_piezo34 || is_lps35).then_some(batch.timestamp_ms);
        if is_lps35 {
            self.presence
                .update_piezo(&batch.left, &batch.right, batch.nominal_freq_hz);
        }

        if self.state.raw_tx.receiver_count() > 0 {
            let raw_ev = if is_piezo34 {
                self.decimator.decimate_piezo34(&batch)
            } else if is_lps35 {
                self.decimator.decimate_lps35(&batch)
            } else {
                let l_out: Vec<i32> = batch.left.iter().map(|v| v.round() as i32).collect();
                let r_out: Vec<i32> = batch.right.iter().map(|v| v.round() as i32).collect();
                (!l_out.is_empty()).then(|| RawSensorEvent::Piezo {
                    ts: chrono::Utc::now().timestamp_millis(),
                    fw_ts: batch.timestamp_ms,
                    hz: batch.nominal_freq_hz.max(1),
                    l: l_out,
                    r: r_out,
                })
            };
            if let Some(ev) = raw_ev {
                let _ = self.state.raw_tx.send(ev);
            }
        }

        let feed_hr = is_piezo34 || !is_lps35 || !self.saw_piezo34;
        let feed_br_motion = !is_piezo34;

        if feed_hr && batch.nominal_freq_hz > 0 && batch.nominal_freq_hz != self.last_hr_hz {
            self.last_hr_hz = batch.nominal_freq_hz;
            let fs = f64::from(batch.nominal_freq_hz);
            for s in &mut self.sides {
                s.hr.set_nominal_fs(fs);
            }
        }
        if feed_br_motion && batch.nominal_freq_hz > 0 && batch.nominal_freq_hz != self.last_lps_hz {
            self.last_lps_hz = batch.nominal_freq_hz;
            let fs = f64::from(batch.nominal_freq_hz);
            for s in &mut self.sides {
                s.br.set_nominal_fs(fs);
            }
        }

        let present = {
            let g = self.state.inner.read().await;
            [g.left.present, g.right.present]
        };
        let slices = [&batch.left[..], &batch.right[..]];

        let mut hr_updates: [Option<HeartMetrics>; 2] = [None, None];
        let mut bm_updates: [Option<BrMotionUpdate>; 2] = [None, None];

        for i in 0..2 {
            if !present[i] {
                continue;
            }
            if feed_hr {
                hr_updates[i] = Some(self.sides[i].hr.push_batch(slices[i], ts));
            }
            if feed_br_motion {
                if is_lps35 {
                    self.sides[i]
                        .motion
                        .push_with_partner(slices[i], slices[1 - i], batch.nominal_freq_hz);
                }
                bm_updates[i] = Some(BrMotionUpdate {
                    br: self.sides[i].br.push_batch(slices[i]),
                    motion_15s: self.sides[i].motion.motion_15s(),
                    restlessness_5m: self.sides[i].motion.restlessness_5m(),
                    mature_5m: self.sides[i].motion.is_mature_5m(),
                });
            }
        }

        if hr_updates.iter().any(Option::is_some) || bm_updates.iter().any(Option::is_some) {
            let mut g = self.state.inner.write().await;
            if let Some(m) = hr_updates[0] {
                SideBiometrics::apply_hr(&mut g.left, m);
            }
            if let Some(m) = hr_updates[1] {
                SideBiometrics::apply_hr(&mut g.right, m);
            }
            if let Some(u) = bm_updates[0].take() {
                SideBiometrics::apply_br_motion(&mut g.left, u);
            }
            if let Some(u) = bm_updates[1].take() {
                SideBiometrics::apply_br_motion(&mut g.right, u);
            }
        }
    }
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
    tracing::info!("Shutting down Nocturne gracefully");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconcile_presence_distinguishes_ramp_pee_break_from_hold_exit() {
        let mut bio = SideBiometrics::new();
        let mut rt = SideRuntime {
            present: true,
            thermal_wake_active: true,
            thermal_wake_phase: Some("ramp".into()),
            ..SideRuntime::default()
        };
        let t0 = Instant::now();

        // Exit bed during pre-alarm ramp -> 60s and even 10m bathroom trip must NOT cancel!
        assert_eq!(bio.reconcile_presence_at(&mut rt, false, t0).1, WakeExitAction::None);
        assert_eq!(
            bio.reconcile_presence_at(&mut rt, false, t0 + Duration::from_secs(65)).1,
            WakeExitAction::None
        );
        assert_eq!(
            bio.reconcile_presence_at(&mut rt, false, t0 + Duration::from_secs(10 * 60)).1,
            WakeExitAction::None
        );

        // After 15m continuous empty bed during ramp -> pause heat (do NOT dismiss alarm!)
        assert_eq!(
            bio.reconcile_presence_at(&mut rt, false, t0 + Duration::from_secs(15 * 60)).1,
            WakeExitAction::PauseRamp
        );

        // During post-alarm hold -> 60s bed exit ends wake & alarm cleanly.
        let t1 = t0 + Duration::from_secs(20 * 60);
        rt.thermal_wake_active = true;
        rt.thermal_wake_phase = Some("hold".into());
        assert_eq!(bio.reconcile_presence_at(&mut rt, true, t1).1, WakeExitAction::None);
        assert_eq!(
            bio.reconcile_presence_at(&mut rt, false, t1 + Duration::from_secs(1)).1,
            WakeExitAction::None
        );
        assert_eq!(
            bio.reconcile_presence_at(&mut rt, false, t1 + Duration::from_secs(61)).1,
            WakeExitAction::EndHold
        );
    }
}
