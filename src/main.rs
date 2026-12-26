use std::path::PathBuf;
use std::time::{Duration, Instant};

use clap::Parser;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tracing_subscriber::EnvFilter;

use nocturne::biometrics::breathing::BreathingTracker;
use nocturne::biometrics::heart_rate::BcgTracker;
use nocturne::biometrics::motion::MotionTracker;
use nocturne::biometrics::presence::PresenceDetector;
use nocturne::config::{c_to_f, Config, LedMode};
use nocturne::hardware::{HardwareCmd, HardwareEvent};
use nocturne::state::{AppState, PersistedState, RawSensorEvent};
use nocturne::{hardware, mqtt, scheduler, web};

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
        let mut presence = PresenceDetector::new(persisted.presence_baseline);
        if let Some(bl) = presence.baseline().cloned() {
            evt_state.inner.write().await.hardware.cap_baseline = Some(bl);
        }
        let mut hr_left = BcgTracker::new(500.0);
        let mut hr_right = BcgTracker::new(500.0);
        let mut br_left = BreathingTracker::new(200.0);
        let mut br_right = BreathingTracker::new(200.0);
        let mut motion_left = MotionTracker::new(200);
        let mut motion_right = MotionTracker::new(200);
        let mut last_hr_hz: u32 = 500;
        let mut last_lps_hz: u32 = 200;
        let mut saw_piezo34 = false;
        let mut piezo34_acc: (f64, f64, usize) = (0.0, 0.0, 0);
        let mut lps_decim_idx: usize = 0;
        let mut last_broadcast = Instant::now() - Duration::from_secs(10);
        let mut wake_empty_since: [Option<Instant>; 2] = [None, None];

        loop {
            tokio::select! {
                Some(_) = cal_rx.recv() => {
                    tracing::info!("Starting 10s empty-bed capacitance presence calibration");
                    presence.start_calibration();
                    {
                        let mut g = evt_state.inner.write().await;
                        g.hardware.cap_calibrating = true;
                    }
                    evt_state.broadcast().await;
                }
                Some(ev) = evt_rx.recv() => {
                    let mut force_broadcast = false;
                    match ev {
                        HardwareEvent::FrozenLink(up) => {
                            evt_state.inner.write().await.hardware.frozen_link = up;
                            force_broadcast = true;
                        }
                        HardwareEvent::SensorLink(up) => {
                            evt_state.inner.write().await.hardware.sensor_link = up;
                            force_broadcast = true;
                        }
                        HardwareEvent::Temperatures(t) => {
                            let mut g = evt_state.inner.write().await;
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
                            if g.left.return_temp_c.is_none() && (g.left.is_on || mock_mode) {
                                g.left.current_temp_c = Some(t.left_c);
                                g.left.current_temp_f = Some((c_to_f(t.left_c) * 10.0).round() / 10.0);
                            }
                            if g.right.return_temp_c.is_none() && (g.right.is_on || mock_mode) {
                                g.right.current_temp_c = Some(t.right_c);
                                g.right.current_temp_f = Some((c_to_f(t.right_c) * 10.0).round() / 10.0);
                            }
                            if g.left.return_temp_c.is_none()
                                && g.right.return_temp_c.is_none()
                                && evt_state.raw_tx.receiver_count() > 0
                            {
                                let _ = evt_state.raw_tx.send(RawSensorEvent::Thermal {
                                    ts: chrono::Utc::now().timestamp_millis(),
                                    left_on: g.left.is_on,
                                    left_target_f: g.left.target_temp_f,
                                    left_temp_f: g.left.current_temp_f,
                                    left_wire_f: g.left.wire_target_f,
                                    left_supply_f: g.left.supply_temp_c.map(|c| (c_to_f(c) * 10.0).round() / 10.0),
                                    right_on: g.right.is_on,
                                    right_target_f: g.right.target_temp_f,
                                    right_temp_f: g.right.current_temp_f,
                                    right_wire_f: g.right.wire_target_f,
                                    right_supply_f: g.right.supply_temp_c.map(|c| (c_to_f(c) * 10.0).round() / 10.0),
                                    heatsink_c: g.hardware.heatsink_c.map(|c| (c * 10.0).round() / 10.0),
                                    top_fan_rpm: g.hardware.top_fan_rpm,
                                    bottom_fan_rpm: g.hardware.bottom_fan_rpm,
                                });
                            }
                        }
                        HardwareEvent::FlowrateTemps { left_c, right_c } => {
                            {
                                let mut g = evt_state.inner.write().await;
                                g.left.return_temp_c = Some(left_c);
                                g.left.current_temp_c = Some(left_c);
                                g.left.current_temp_f = Some((c_to_f(left_c) * 10.0).round() / 10.0);
                                g.right.return_temp_c = Some(right_c);
                                g.right.current_temp_c = Some(right_c);
                                g.right.current_temp_f = Some((c_to_f(right_c) * 10.0).round() / 10.0);
                            }
                            evt_state.step_thermal_cascade(left_c, right_c).await;
                            if evt_state.raw_tx.receiver_count() > 0 {
                                let g = evt_state.inner.read().await;
                                let _ = evt_state.raw_tx.send(RawSensorEvent::Thermal {
                                    ts: chrono::Utc::now().timestamp_millis(),
                                    left_on: g.left.is_on,
                                    left_target_f: g.left.target_temp_f,
                                    left_temp_f: g.left.current_temp_f,
                                    left_wire_f: g.left.wire_target_f,
                                    left_supply_f: g.left.supply_temp_c.map(|c| (c_to_f(c) * 10.0).round() / 10.0),
                                    right_on: g.right.is_on,
                                    right_target_f: g.right.target_temp_f,
                                    right_temp_f: g.right.current_temp_f,
                                    right_wire_f: g.right.wire_target_f,
                                    right_supply_f: g.right.supply_temp_c.map(|c| (c_to_f(c) * 10.0).round() / 10.0),
                                    heatsink_c: g.hardware.heatsink_c.map(|c| (c * 10.0).round() / 10.0),
                                    top_fan_rpm: g.hardware.top_fan_rpm,
                                    bottom_fan_rpm: g.hardware.bottom_fan_rpm,
                                });
                            }
                        }
                        HardwareEvent::WaterTankPresent(v) => {
                            let changed = {
                                let mut g = evt_state.inner.write().await;
                                let prev = g.hardware.water_tank_present;
                                g.hardware.water_tank_present = Some(v);
                                if prev != Some(v) {
                                    Some(g.to_persisted())
                                } else {
                                    None
                                }
                            };
                            if let Some(ps) = changed {
                                ps.save_atomic(&state_path);
                                force_broadcast = true;
                            }
                        }
                        HardwareEvent::CapWater(cw) => {
                            let snap: nocturne::state::CapWaterSnapshot = cw.into();
                            let ps = {
                                let mut g = evt_state.inner.write().await;
                                g.hardware.capwater = Some(snap);
                                g.to_persisted()
                            };
                            ps.save_atomic(&state_path);
                            force_broadcast = true;
                        }
                        HardwareEvent::Condensation(c) => {
                            evt_state.inner.write().await.hardware.condensation = Some(c.into());
                        }
                        HardwareEvent::TopFanRpm(rpm) => {
                            evt_state.inner.write().await.hardware.top_fan_rpm = Some(rpm);
                        }
                        HardwareEvent::BottomFanRpm(rpm) => {
                            evt_state.inner.write().await.hardware.bottom_fan_rpm = Some(rpm);
                        }
                        HardwareEvent::SolenoidAmps(a) => {
                            evt_state.inner.write().await.hardware.solenoid_amps = Some(a);
                        }
                        HardwareEvent::PrimingState(p) => {
                            evt_state.inner.write().await.hardware.priming = p;
                            force_broadcast = true;
                        }
                        HardwareEvent::RawFrozenTemps(raw) => {
                            evt_state.inner.write().await.hardware.raw_temps_c = Some(raw);
                        }
                        HardwareEvent::Ambient(a) => {
                            if evt_state.raw_tx.receiver_count() > 0 {
                                let _ = evt_state.raw_tx.send(RawSensorEvent::Ambient {
                                    ts: chrono::Utc::now().timestamp_millis(),
                                    temp_c: a.temp_c,
                                    humidity_pct: a.humidity_pct,
                                });
                            }
                            evt_state.inner.write().await.hardware.ambient = Some(a.into());
                        }
                        HardwareEvent::Capacitance(c) => {
                            let (pstate, new_bl) = if mock_mode && presence.baseline().is_none() {
                                let l = c.zones[0..3].iter().any(|&z| z > 1080);
                                let r = c.zones[3..6].iter().any(|&z| z > 1080);
                                (presence.force_state(l, r, c.zones), None)
                            } else {
                                presence.update(c.zones)
                            };
                            if let Some(bl) = new_bl {
                                tracing::info!(zones = ?bl.zones, "Presence calibration complete");
                                let ps = {
                                    let mut g = evt_state.inner.write().await;
                                    g.hardware.cap_baseline = Some(bl);
                                    g.to_persisted()
                                };
                                ps.save_atomic(&state_path);
                                force_broadcast = true;
                            }
                            let (cancel_left_wake, cancel_right_wake) = {
                                let mut g = evt_state.inner.write().await;
                                g.hardware.cap_zones = pstate.zones;
                                g.hardware.cap_calibrating = pstate.calibrating;
                                g.hardware.piezo_ptp = presence.piezo_ptps();
                                let mut cancel_l = false;
                                let mut cancel_r = false;
                                if g.left.present != pstate.left {
                                    g.left.present = pstate.left;
                                    if !pstate.left {
                                        hr_left.reset();
                                        br_left.reset();
                                        motion_left.reset();
                                        g.left.heart_rate_bpm = None;
                                        g.left.hrv_rmssd_ms = None;
                                        g.left.breathing_rate_rpm = None;
                                        g.left.motion_index = None;
                                        g.left.restlessness_5m = None;
                                        g.left.motion_mature_5m = false;
                                        g.left.fresh_hr_bpm = None;
                                        g.left.fresh_br_rpm = None;
                                        g.left.fresh_br_r = None;
                                        if g.left.thermal_wake_active {
                                            wake_empty_since[0].get_or_insert_with(Instant::now);
                                        }
                                    } else {
                                        wake_empty_since[0] = None;
                                    }
                                    force_broadcast = true;
                                }
                                if g.right.present != pstate.right {
                                    g.right.present = pstate.right;
                                    if !pstate.right {
                                        hr_right.reset();
                                        br_right.reset();
                                        motion_right.reset();
                                        g.right.heart_rate_bpm = None;
                                        g.right.hrv_rmssd_ms = None;
                                        g.right.breathing_rate_rpm = None;
                                        g.right.motion_index = None;
                                        g.right.restlessness_5m = None;
                                        g.right.motion_mature_5m = false;
                                        g.right.fresh_hr_bpm = None;
                                        g.right.fresh_br_rpm = None;
                                        g.right.fresh_br_r = None;
                                        if g.right.thermal_wake_active {
                                            wake_empty_since[1].get_or_insert_with(Instant::now);
                                        }
                                    } else {
                                        wake_empty_since[1] = None;
                                    }
                                    force_broadcast = true;
                                }
                                // Debounce thermal-wake bed-exit auto-cancel by 60s so a brief roll-over
                                // presence blip during the pre-alarm ramp never aborts thermal wake.
                                if !g.left.thermal_wake_active || g.left.present {
                                    wake_empty_since[0] = None;
                                } else if let Some(since) = wake_empty_since[0] {
                                    if since.elapsed() >= Duration::from_secs(60) {
                                        wake_empty_since[0] = None;
                                        cancel_l = true;
                                    }
                                }
                                if !g.right.thermal_wake_active || g.right.present {
                                    wake_empty_since[1] = None;
                                } else if let Some(since) = wake_empty_since[1] {
                                    if since.elapsed() >= Duration::from_secs(60) {
                                        wake_empty_since[1] = None;
                                        cancel_r = true;
                                    }
                                }
                                if evt_state.raw_tx.receiver_count() > 0 {
                                    let _ = evt_state.raw_tx.send(RawSensorEvent::Cap {
                                        ts: chrono::Utc::now().timestamp_millis(),
                                        z: pstate.zones,
                                        lp: g.left.present,
                                        rp: g.right.present,
                                        lhr: g.left.heart_rate_bpm,
                                        rhr: g.right.heart_rate_bpm,
                                        lhrv: g.left.hrv_rmssd_ms,
                                        rhrv: g.right.hrv_rmssd_ms,
                                        lbr: g.left.breathing_rate_rpm,
                                        rbr: g.right.breathing_rate_rpm,
                                        lbr_r: g.left.fresh_br_r,
                                        rbr_r: g.right.fresh_br_r,
                                        lrest: g.left.restlessness_5m,
                                        rrest: g.right.restlessness_5m,
                                        lstage: g.left.adaptive_phase.clone(),
                                        rstage: g.right.adaptive_phase.clone(),
                                        ptp: g.hardware.piezo_ptp,
                                    });
                                }
                                (cancel_l, cancel_r)
                            };
                            if cancel_left_wake {
                                tracing::info!("Left bed exit during thermal wake; ending heat hold");
                                evt_state.end_thermal_wake(nocturne::config::Side::Left, true, true).await;
                            }
                            if cancel_right_wake {
                                tracing::info!("Right bed exit during thermal wake; ending heat hold");
                                evt_state.end_thermal_wake(nocturne::config::Side::Right, true, true).await;
                            }
                        }
                        HardwareEvent::Piezo(batch) => {
                            let is_piezo34 = batch.tag == 0x34;
                            let is_lps35 = batch.tag == 0x35;
                            if is_piezo34 {
                                saw_piezo34 = true;
                            }
                            let ts = if is_piezo34 || is_lps35 {
                                Some(batch.timestamp_ms)
                            } else {
                                None
                            };
                            if is_lps35 {
                                presence.update_piezo(&batch.left, &batch.right, batch.nominal_freq_hz);
                            }
                            if evt_state.raw_tx.receiver_count() > 0 {
                                if is_piezo34 {
                                    // Pod 4 0x34 true 500 Hz piezo-dual BCG: 5x block-average to 100 Hz
                                    // anti-aliased archive (preserves full 5-40 Hz J-wave harmonics).
                                    let stride: usize = if batch.nominal_freq_hz >= 400 { 5 } else { 1 };
                                    let mut l_out = Vec::with_capacity(batch.left.len() / stride + 1);
                                    let mut r_out = Vec::with_capacity(batch.right.len() / stride + 1);
                                    for (&lv, &rv) in batch.left.iter().zip(batch.right.iter()) {
                                        piezo34_acc.0 += lv;
                                        piezo34_acc.1 += rv;
                                        piezo34_acc.2 += 1;
                                        if piezo34_acc.2 >= stride {
                                            let d = piezo34_acc.2 as f64;
                                            l_out.push((piezo34_acc.0 / d).round() as i32);
                                            r_out.push((piezo34_acc.1 / d).round() as i32);
                                            piezo34_acc = (0.0, 0.0, 0);
                                        }
                                    }
                                    if !l_out.is_empty() {
                                        let hz = (batch.nominal_freq_hz / stride as u32).max(1);
                                        let _ = evt_state.raw_tx.send(RawSensorEvent::Piezo {
                                            ts: chrono::Utc::now().timestamp_millis(),
                                            fw_ts: batch.timestamp_ms,
                                            hz,
                                            l: l_out,
                                            r: r_out,
                                        });
                                    }
                                } else if is_lps35 {
                                    // Pod 4 0x35 `lps` barometric pressure repeats each 50 Hz sample 4x
                                    // inside the 200 Hz frame; decimate by 4x (~50 Hz).
                                    let stride = if batch.nominal_freq_hz >= 180 { 4 } else { 1 };
                                    let mut l_out = Vec::with_capacity(batch.left.len() / stride + 1);
                                    let mut r_out = Vec::with_capacity(batch.right.len() / stride + 1);
                                    for (&lv, &rv) in batch.left.iter().zip(batch.right.iter()) {
                                        if lps_decim_idx % stride == 0 {
                                            l_out.push(lv.round() as i32);
                                            r_out.push(rv.round() as i32);
                                        }
                                        lps_decim_idx = lps_decim_idx.wrapping_add(1);
                                    }
                                    if !l_out.is_empty() {
                                        let hz = (batch.nominal_freq_hz / stride as u32).max(1);
                                        let _ = evt_state.raw_tx.send(RawSensorEvent::Lps {
                                            ts: chrono::Utc::now().timestamp_millis(),
                                            fw_ts: batch.timestamp_ms,
                                            hz,
                                            l: l_out,
                                            r: r_out,
                                        });
                                    }
                                } else {
                                    let l_out: Vec<i32> = batch.left.iter().map(|v| v.round() as i32).collect();
                                    let r_out: Vec<i32> = batch.right.iter().map(|v| v.round() as i32).collect();
                                    if !l_out.is_empty() {
                                        let _ = evt_state.raw_tx.send(RawSensorEvent::Piezo {
                                            ts: chrono::Utc::now().timestamp_millis(),
                                            fw_ts: batch.timestamp_ms,
                                            hz: batch.nominal_freq_hz.max(1),
                                            l: l_out,
                                            r: r_out,
                                        });
                                    }
                                }
                            }

                            let feed_hr = is_piezo34 || !is_lps35 || !saw_piezo34;
                            let feed_br_motion = !is_piezo34;

                            if feed_hr && batch.nominal_freq_hz > 0 && batch.nominal_freq_hz != last_hr_hz {
                                last_hr_hz = batch.nominal_freq_hz;
                                let fs = f64::from(batch.nominal_freq_hz);
                                hr_left.set_nominal_fs(fs);
                                hr_right.set_nominal_fs(fs);
                            }
                            if feed_br_motion && batch.nominal_freq_hz > 0 && batch.nominal_freq_hz != last_lps_hz {
                                last_lps_hz = batch.nominal_freq_hz;
                                let fs = f64::from(batch.nominal_freq_hz);
                                br_left.set_nominal_fs(fs);
                                br_right.set_nominal_fs(fs);
                            }

                            let (left_present, right_present) = {
                                let g = evt_state.inner.read().await;
                                (g.left.present, g.right.present)
                            };

                            let hr_l = (left_present && feed_hr)
                                .then(|| hr_left.push_batch(&batch.left, ts));
                            let hr_r = (right_present && feed_hr)
                                .then(|| hr_right.push_batch(&batch.right, ts));

                            let bm_l = if left_present && feed_br_motion {
                                if is_lps35 {
                                    motion_left.push_with_partner(
                                        &batch.left,
                                        &batch.right,
                                        batch.nominal_freq_hz,
                                    );
                                }
                                Some((
                                    br_left.push_batch(&batch.left),
                                    motion_left.motion_15s(),
                                    motion_left.restlessness_5m(),
                                    motion_left.is_mature_5m(),
                                ))
                            } else {
                                None
                            };
                            let bm_r = if right_present && feed_br_motion {
                                if is_lps35 {
                                    motion_right.push_with_partner(
                                        &batch.right,
                                        &batch.left,
                                        batch.nominal_freq_hz,
                                    );
                                }
                                Some((
                                    br_right.push_batch(&batch.right),
                                    motion_right.motion_15s(),
                                    motion_right.restlessness_5m(),
                                    motion_right.is_mature_5m(),
                                ))
                            } else {
                                None
                            };

                            if hr_l.is_some() || hr_r.is_some() || bm_l.is_some() || bm_r.is_some() {
                                let mut g = evt_state.inner.write().await;
                                if let Some(m) = hr_l {
                                    if g.left.present {
                                        g.left.heart_rate_bpm = m.bpm;
                                        g.left.hrv_rmssd_ms = m.rmssd_ms;
                                        g.left.fresh_hr_bpm = m.fresh_bpm;
                                        g.left.fresh_hr_seq = m.fresh_seq;
                                    }
                                }
                                if let Some(m) = hr_r {
                                    if g.right.present {
                                        g.right.heart_rate_bpm = m.bpm;
                                        g.right.hrv_rmssd_ms = m.rmssd_ms;
                                        g.right.fresh_hr_bpm = m.fresh_bpm;
                                        g.right.fresh_hr_seq = m.fresh_seq;
                                    }
                                }
                                if let Some((br, mot, rest, mature)) = bm_l {
                                    if g.left.present {
                                        g.left.breathing_rate_rpm = br.rpm;
                                        g.left.fresh_br_rpm = br.fresh_rpm;
                                        g.left.fresh_br_r = br.fresh_r;
                                        g.left.fresh_br_seq = br.fresh_seq;
                                        g.left.motion_index = Some(mot);
                                        g.left.restlessness_5m = Some(rest);
                                        g.left.motion_mature_5m = mature;
                                    }
                                }
                                if let Some((br, mot, rest, mature)) = bm_r {
                                    if g.right.present {
                                        g.right.breathing_rate_rpm = br.rpm;
                                        g.right.fresh_br_rpm = br.fresh_rpm;
                                        g.right.fresh_br_r = br.fresh_r;
                                        g.right.fresh_br_seq = br.fresh_seq;
                                        g.right.motion_index = Some(mot);
                                        g.right.restlessness_5m = Some(rest);
                                        g.right.motion_mature_5m = mature;
                                    }
                                }
                            }
                        }
                        HardwareEvent::Tap(tap) => {
                            tracing::info!(side = tap.side.as_str(), count = tap.count, "Cover tap gesture");
                            if evt_state.raw_tx.receiver_count() > 0 {
                                let _ = evt_state.raw_tx.send(RawSensorEvent::Tap {
                                    ts: chrono::Utc::now().timestamp_millis(),
                                    side: tap.side.as_str(),
                                    count: tap.count,
                                });
                            }
                            evt_state.handle_cover_tap(tap.side, tap.count).await;
                            continue;
                        }
                        HardwareEvent::McuLog { source, line } => {
                            evt_state.push_log(source, line).await;
                        }
                    }

                    if force_broadcast || last_broadcast.elapsed() >= Duration::from_secs(1) {
                        last_broadcast = Instant::now();
                        evt_state.broadcast().await;
                    }
                }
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

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
    tracing::info!("Shutting down Nocturne gracefully");
}
