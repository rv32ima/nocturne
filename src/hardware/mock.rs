//! Realistic Pod 4 hardware simulator for local macOS development & UI testing (`--mock`).
//! Simulates thermal loop inertia, 200Hz BCG piezo heartbeats, 6-zone capacitance, fans,
//! condensation/dew point, `[capwater]` raw readings, priming, and cover tap gestures.
//! SPDX-License-Identifier: GPL-3.0-only

use std::f64::consts::PI;
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::time;

use crate::config::{f_to_c, Side};
use crate::hardware::{HardwareCmd, HardwareEvent};
use crate::protocol::frozen::{CapWaterReading, FrozenTemperatures, HubCondensation};
use crate::protocol::sensor::{AmbientReading, CapacitanceZones, CoverTap, PiezoBatch};

pub fn spawn(mut cmd_rx: mpsc::Receiver<HardwareCmd>, evt_tx: mpsc::Sender<HardwareEvent>) {
    tokio::spawn(async move {
        let _ = evt_tx.send(HardwareEvent::FrozenLink(true)).await;
        let _ = evt_tx.send(HardwareEvent::SensorLink(true)).await;
        let _ = evt_tx.send(HardwareEvent::WaterTankPresent(true)).await;
        let _ = evt_tx
            .send(HardwareEvent::CapWater(CapWaterReading {
                raw: 0.794,
                calibrated: true,
                empty: Some(0.84),
                full: Some(0.81),
            }))
            .await;
        let _ = evt_tx
            .send(HardwareEvent::Condensation(HubCondensation {
                temp_c: 34.2,
                humidity_pct: 22.4,
                dew_point_c: 9.8,
            }))
            .await;
        let _ = evt_tx
            .send(HardwareEvent::Ambient(AmbientReading {
                temp_c: 20.6,
                humidity_pct: 46.5,
            }))
            .await;
        let _ = evt_tx
            .send(HardwareEvent::McuLog {
                source: "frozen",
                line: "FW: [mock] Pod 4 simulator online — thermal + 200Hz BCG active".into(),
            })
            .await;

        let mut left_on = true;
        let mut right_on = true;
        let mut left_target_c = f_to_c(69.0);
        let mut right_target_c = f_to_c(70.0);
        let mut left_curr_c = f_to_c(72.5);
        let mut right_curr_c = f_to_c(74.0);
        let mut heatsink_c = 26.8f32;
        let mut left_present = true;
        let mut right_present = true;
        let mut priming_ticks = 0u32;
        let mut seq = 0u32;
        let mut sim_ms = 0u32;
        let mut phase_t = 0.0f64;
        let mut phase_l = 0.0f64;
        let mut phase_r = 0.0f64;

        let mut piezo_tick = time::interval(Duration::from_millis(55));
        let mut telemetry_tick = time::interval(Duration::from_secs(1));

        loop {
            tokio::select! {
                Some(cmd) = cmd_rx.recv() => {
                    match cmd {
                        HardwareCmd::SetTargetTemp { side, enabled, temp_f } => {
                            let c = f_to_c(temp_f);
                            match side {
                                Side::Left => {
                                    left_on = enabled;
                                    left_target_c = c;
                                }
                                Side::Right => {
                                    right_on = enabled;
                                    right_target_c = c;
                                }
                            }
                            let _ = evt_tx.try_send(HardwareEvent::McuLog {
                                source: "frozen",
                                line: format!("FW: target[{}] enabled={} {:.2}C", side.as_str(), enabled, c),
                            });
                        }
                        HardwareCmd::SetFrozenFastMode(fast) => {
                            let _ = evt_tx.try_send(HardwareEvent::McuLog {
                                source: "frozen",
                                line: format!(
                                    "FW: [cmd] modes: pid normal/fast {}",
                                    if fast { "enabled" } else { "disabled" }
                                ),
                            });
                        }
                        HardwareCmd::Prime => {
                            priming_ticks = 12;
                            let _ = evt_tx.try_send(HardwareEvent::PrimingState(true));
                            let _ = evt_tx.try_send(HardwareEvent::McuLog {
                                source: "frozen",
                                line: "FW: [priming] purge.empty, both pumps at 12v".into(),
                            });
                        }
                        HardwareCmd::RequestTemperatures => {
                            let _ = evt_tx.try_send(HardwareEvent::Temperatures(FrozenTemperatures {
                                left_c: left_curr_c,
                                right_c: right_curr_c,
                                heatsink_c,
                                hub_ambient_c: Some(22.5),
                            }));
                        }
                        HardwareCmd::Vibrate { side, intensity_pct, pattern, duration_secs } => {
                            let _ = evt_tx.try_send(HardwareEvent::McuLog {
                                source: "sensor",
                                line: format!("FW: [alarm] side={} intensity={}% pattern={:?} {}s", side.as_str(), intensity_pct, pattern, duration_secs),
                            });
                        }
                        HardwareCmd::CancelVibration { side } => {
                            let _ = evt_tx.try_send(HardwareEvent::McuLog {
                                source: "sensor",
                                line: format!("FW: [alarm] side={} cancelled", side.as_str()),
                            });
                        }
                        HardwareCmd::TapFeedback { side, taps } => {
                            let _ = evt_tx.try_send(HardwareEvent::McuLog {
                                source: "sensor",
                                line: format!("FW: [cmd] side={} pow=30 patt={} pcnt={}", side.wire_byte(), taps.clamp(2, 4), taps.clamp(1, 4)),
                            });
                        }
                        HardwareCmd::SetLed { enabled, rgb, brightness } => {
                            let _ = evt_tx.try_send(HardwareEvent::McuLog {
                                source: "led",
                                line: format!("IS31FL3194 enabled={} rgb=({},{},{}) br={}", enabled, rgb[0], rgb[1], rgb[2], brightness),
                            });
                        }
                        HardwareCmd::SimulateTap { side, taps } => {
                            let _ = evt_tx.try_send(HardwareEvent::Tap(CoverTap { side, count: taps }));
                        }
                        HardwareCmd::SimulatePresence { side, present } => {
                            match side {
                                Side::Left => left_present = present,
                                Side::Right => right_present = present,
                            }
                        }
                    }
                }
                _ = piezo_tick.tick() => {
                    // Emit 11 samples (~200Hz) of realistic BCG piezo waveform.
                    sim_ms = sim_ms.wrapping_add(55);
                    let mut left = Vec::with_capacity(11);
                    let mut right = Vec::with_capacity(11);
                    for _ in 0..11 {
                        let dt = 1.0 / 200.0;
                        let jwave = |ph: f64| -> f64 {
                            let u = (ph.rem_euclid(2.0 * PI)) / (2.0 * PI) - 0.25;
                            (-(u / 0.075).powi(2)).exp() * (2.0 * PI * 9.0 * u).cos()
                        };
                        let l_sig = if left_present {
                            let f = (58.0 / 60.0) + 0.025 * (2.0 * PI * 0.18 * phase_t).sin();
                            phase_l += 2.0 * PI * f * dt;
                            4.5 * jwave(phase_l)
                        } else {
                            0.05 * (phase_t * 7.0).sin()
                        };
                        let r_sig = if right_present {
                            let f = (64.0 / 60.0) + 0.03 * (2.0 * PI * 0.22 * phase_t).sin();
                            phase_r += 2.0 * PI * f * dt;
                            4.8 * jwave(phase_r)
                        } else {
                            0.05 * (phase_t * 9.0).cos()
                        };
                        left.push(32740.0 + l_sig);
                        right.push(32742.0 + r_sig);
                        phase_t += dt;
                    }
                    let _ = evt_tx.try_send(HardwareEvent::Piezo(PiezoBatch {
                        tag: 0x35,
                        timestamp_ms: sim_ms,
                        nominal_freq_hz: 200,
                        left,
                        right,
                    }));
                }
                _ = telemetry_tick.tick() => {
                    seq = seq.wrapping_add(1);
                    let ambient_c = 20.6 + 0.15 * (seq as f32 * 0.03).sin();
                    let l_goal = if left_on { left_target_c } else { ambient_c + 2.0 };
                    let r_goal = if right_on { right_target_c } else { ambient_c + 2.0 };
                    left_curr_c += (l_goal - left_curr_c) * 0.08;
                    right_curr_c += (r_goal - right_curr_c) * 0.08;

                    let load = ((l_goal - left_curr_c).abs() + (r_goal - right_curr_c).abs()).min(15.0);
                    heatsink_c = 25.0 + load * 0.9;

                    let _ = evt_tx.try_send(HardwareEvent::Temperatures(FrozenTemperatures {
                        left_c: (left_curr_c * 100.0).round() / 100.0,
                        right_c: (right_curr_c * 100.0).round() / 100.0,
                        heatsink_c: (heatsink_c * 100.0).round() / 100.0,
                        hub_ambient_c: Some((ambient_c * 100.0).round() / 100.0),
                    }));

                    let top_rpm = if left_on || right_on { (420.0 + load * 110.0) as u16 } else { 0 };
                    let bot_rpm = if load > 2.5 { (380.0 + load * 95.0) as u16 } else { 0 };
                    let _ = evt_tx.try_send(HardwareEvent::TopFanRpm(top_rpm));
                    let _ = evt_tx.try_send(HardwareEvent::BottomFanRpm(bot_rpm));
                    let _ = evt_tx.try_send(HardwareEvent::SolenoidAmps(0.0025 + 0.0001 * (seq as f32).sin()));

                    let cap_base = [1012u16, 1008, 1015, 1004, 1011, 1009];
                    let jitter = ((seq % 5) as u16) * 2;
                    let zones = [
                        cap_base[0] + if left_present { 165 + jitter } else { jitter },
                        cap_base[1] + if left_present { 210 + jitter } else { jitter },
                        cap_base[2] + if left_present { 140 + jitter } else { jitter },
                        cap_base[3] + if right_present { 155 + jitter } else { jitter },
                        cap_base[4] + if right_present { 230 + jitter } else { jitter },
                        cap_base[5] + if right_present { 175 + jitter } else { jitter },
                    ];
                    let _ = evt_tx.try_send(HardwareEvent::Capacitance(CapacitanceZones { sequence: seq, zones }));

                    if seq % 5 == 0 {
                        let raw_cw = 0.794 + 0.008 * (seq as f32 * 0.1).sin();
                        let _ = evt_tx.try_send(HardwareEvent::CapWater(CapWaterReading {
                            raw: (raw_cw * 10000.0).round() / 10000.0,
                            calibrated: true,
                            empty: Some(0.84),
                            full: Some(0.81),
                        }));
                    }

                    if priming_ticks > 0 {
                        priming_ticks -= 1;
                        if priming_ticks == 0 {
                            let _ = evt_tx.try_send(HardwareEvent::PrimingState(false));
                            let _ = evt_tx.try_send(HardwareEvent::McuLog {
                                source: "frozen",
                                line: "FW: [priming] done".into(),
                            });
                        }
                    }
                }
            }
        }
    });
}
