//! Native Home Assistant MQTT auto-discovery bridge (pure-Rust TCP via rumqttc, zero OpenSSL).
//! SPDX-License-Identifier: GPL-3.0-only

use std::collections::HashMap;
use std::time::Duration;

use rumqttc::{AsyncClient, Event, Incoming, LastWill, MqttOptions, QoS};
use serde_json::json;
use tokio::sync::broadcast::error::RecvError;
use tokio::time;

use crate::config::{AlarmPattern, LedMode, MqttConfig, ScheduleMode, Side};
use crate::state::{AppState, StateSnapshot};

pub fn spawn(state: AppState, cfg: MqttConfig) {
    if !cfg.enabled {
        tracing::info!("MQTT bridge disabled in config");
        return;
    }

    tokio::spawn(async move {
        let avail_topic = format!("{}/status", cfg.topic_prefix);
        let ha_birth_topic = format!("{}/status", cfg.discovery_prefix);
        let mut opts = MqttOptions::new(&cfg.device_id, &cfg.host, cfg.port);
        opts.set_keep_alive(Duration::from_secs(30));
        opts.set_last_will(LastWill::new(
            avail_topic.clone(),
            "offline",
            QoS::AtLeastOnce,
            true,
        ));
        if let Some(user) = &cfg.username {
            opts.set_credentials(user, cfg.resolved_password().unwrap_or_default());
        }

        let (client, mut eventloop) = AsyncClient::new(opts, 128);
        let mut rx = state.events_tx.subscribe();

        // Publisher task: publishes changed values immediately and refreshes all every 60s.
        let pub_client = client.clone();
        let pub_cfg = cfg.clone();
        let pub_state = state.clone();
        tokio::spawn(async move {
            let mut periodic = time::interval(Duration::from_secs(60));
            let mut last_sent: HashMap<String, String> = HashMap::new();
            loop {
                tokio::select! {
                    res = rx.recv() => {
                        match res {
                            Ok(snap) => {
                                if snap.hardware.mqtt_connected {
                                    publish_states(&pub_client, &pub_cfg, &snap, &mut last_sent, false).await;
                                }
                            }
                            Err(RecvError::Lagged(_)) => continue,
                            Err(RecvError::Closed) => break,
                        }
                    }
                    _ = periodic.tick() => {
                        let snap = pub_state.snapshot().await;
                        if snap.hardware.mqtt_connected {
                            publish_states(&pub_client, &pub_cfg, &snap, &mut last_sent, true).await;
                        }
                    }
                }
            }
        });

        // Eventloop + incoming command handler
        let mut forced_cache: HashMap<String, String> = HashMap::new();
        loop {
            match eventloop.poll().await {
                Ok(Event::Incoming(Incoming::ConnAck(_))) => {
                    tracing::info!(host = %cfg.host, port = cfg.port, "MQTT connected");
                    {
                        let mut g = state.inner.write().await;
                        g.hardware.mqtt_connected = true;
                    }
                    let _ = client
                        .publish(&avail_topic, QoS::AtLeastOnce, true, "online")
                        .await;
                    subscribe_commands(&client, &cfg).await;
                    let snap = state.snapshot().await;
                    publish_discovery(&client, &cfg, &snap).await;
                    publish_states(&client, &cfg, &snap, &mut forced_cache, true).await;
                }
                Ok(Event::Incoming(Incoming::Publish(p))) => {
                    let payload = String::from_utf8_lossy(&p.payload).trim().to_string();
                    if p.topic == ha_birth_topic && payload.eq_ignore_ascii_case("online") {
                        tracing::info!("Home Assistant birth message received; republishing MQTT discovery");
                        let _ = client
                            .publish(&avail_topic, QoS::AtLeastOnce, true, "online")
                            .await;
                        let snap = state.snapshot().await;
                        publish_discovery(&client, &cfg, &snap).await;
                        publish_states(&client, &cfg, &snap, &mut forced_cache, true).await;
                    } else {
                        handle_command(&state, &cfg, &p.topic, &payload).await;
                    }
                }
                Ok(_) => {}
                Err(e) => {
                    tracing::warn!(error = %e, "MQTT connection error, backing off");
                    {
                        let mut g = state.inner.write().await;
                        g.hardware.mqtt_connected = false;
                    }
                    time::sleep(Duration::from_secs(5)).await;
                }
            }
        }
    });
}

async fn subscribe_commands(client: &AsyncClient, cfg: &MqttConfig) {
    let p = &cfg.topic_prefix;
    let dp = &cfg.discovery_prefix;
    let topics = [
        format!("{dp}/status"),
        format!("{p}/left/mode/set"),
        format!("{p}/left/target_temp/set"),
        format!("{p}/right/mode/set"),
        format!("{p}/right/target_temp/set"),
        format!("{p}/left/away/set"),
        format!("{p}/right/away/set"),
        format!("{p}/left/skip_alarm/set"),
        format!("{p}/right/skip_alarm/set"),
        format!("{p}/left/thermal_wake/set"),
        format!("{p}/right/thermal_wake/set"),
        format!("{p}/left/thermal_wake_temp/set"),
        format!("{p}/right/thermal_wake_temp/set"),
        format!("{p}/left/schedule_mode/set"),
        format!("{p}/right/schedule_mode/set"),
        format!("{p}/prime/press"),
        format!("{p}/left/vibrate/press"),
        format!("{p}/right/vibrate/press"),
        format!("{p}/calibrate_presence/press"),
        format!("{p}/led/set"),
    ];
    for t in topics {
        let _ = client.subscribe(t, QoS::AtLeastOnce).await;
    }
}

async fn handle_command(state: &AppState, cfg: &MqttConfig, topic: &str, payload: &str) {
    let Some(sub) = topic.strip_prefix(&format!("{}/", cfg.topic_prefix)) else {
        return;
    };
    match sub {
        "left/mode/set" => {
            state
                .set_side_thermal(Side::Left, Some(!payload.eq_ignore_ascii_case("off")), None)
                .await;
        }
        "right/mode/set" => {
            state
                .set_side_thermal(Side::Right, Some(!payload.eq_ignore_ascii_case("off")), None)
                .await;
        }
        "left/target_temp/set" => {
            if let Ok(t) = payload.parse::<f32>() {
                state.set_side_thermal(Side::Left, Some(true), Some(t)).await;
            }
        }
        "right/target_temp/set" => {
            if let Ok(t) = payload.parse::<f32>() {
                state.set_side_thermal(Side::Right, Some(true), Some(t)).await;
            }
        }
        "left/away/set" => {
            state
                .set_side_away(Side::Left, payload.eq_ignore_ascii_case("ON"))
                .await;
        }
        "right/away/set" => {
            state
                .set_side_away(Side::Right, payload.eq_ignore_ascii_case("ON"))
                .await;
        }
        "left/skip_alarm/set" => {
            state
                .set_side_skip_alarm(Side::Left, payload.eq_ignore_ascii_case("ON"))
                .await;
        }
        "right/skip_alarm/set" => {
            state
                .set_side_skip_alarm(Side::Right, payload.eq_ignore_ascii_case("ON"))
                .await;
        }
        "left/thermal_wake/set" => {
            state
                .set_side_thermal_wake(Side::Left, payload.eq_ignore_ascii_case("ON"))
                .await;
        }
        "right/thermal_wake/set" => {
            state
                .set_side_thermal_wake(Side::Right, payload.eq_ignore_ascii_case("ON"))
                .await;
        }
        "left/thermal_wake_temp/set" => {
            if let Ok(t) = payload.parse::<f32>() {
                state.set_side_thermal_wake_temp(Side::Left, t).await;
            }
        }
        "right/thermal_wake_temp/set" => {
            if let Ok(t) = payload.parse::<f32>() {
                state.set_side_thermal_wake_temp(Side::Right, t).await;
            }
        }
        "left/schedule_mode/set" => {
            let mode = if payload.eq_ignore_ascii_case("adaptive") {
                ScheduleMode::Adaptive
            } else {
                ScheduleMode::Fixed
            };
            state.set_side_schedule_mode(Side::Left, mode).await;
        }
        "right/schedule_mode/set" => {
            let mode = if payload.eq_ignore_ascii_case("adaptive") {
                ScheduleMode::Adaptive
            } else {
                ScheduleMode::Fixed
            };
            state.set_side_schedule_mode(Side::Right, mode).await;
        }
        "prime/press" => state.trigger_prime().await,
        "left/vibrate/press" => {
            state
                .trigger_vibrate(Side::Left, 85, AlarmPattern::Double, 2, false)
                .await;
        }
        "right/vibrate/press" => {
            state
                .trigger_vibrate(Side::Right, 85, AlarmPattern::Double, 2, false)
                .await;
        }
        "calibrate_presence/press" => {
            let _ = state.cal_tx.send(()).await;
        }
        "led/set" => {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(payload) {
                let snap = state.snapshot().await;
                let enabled = v
                    .get("state")
                    .and_then(|s| s.as_str())
                    .map(|s| s.eq_ignore_ascii_case("ON"))
                    .unwrap_or(snap.hardware.led_enabled);
                let brightness = v
                    .get("brightness")
                    .and_then(|b| b.as_u64())
                    .map(|b| b.min(255) as u8)
                    .unwrap_or(snap.hardware.led_brightness);
                let rgb = v
                    .get("color")
                    .map(|c| {
                        [
                            c.get("r").and_then(|x| x.as_u64()).unwrap_or(0) as u8,
                            c.get("g").and_then(|x| x.as_u64()).unwrap_or(180) as u8,
                            c.get("b").and_then(|x| x.as_u64()).unwrap_or(216) as u8,
                        ]
                    })
                    .unwrap_or(snap.hardware.led_rgb);
                state
                    .set_led(Some(LedMode::Manual), enabled, rgb, brightness)
                    .await;
            }
        }
        _ => {}
    }
}

async fn publish_discovery(client: &AsyncClient, cfg: &MqttConfig, snap: &StateSnapshot) {
    let dp = &cfg.discovery_prefix;
    let tp = &cfg.topic_prefix;
    let id = &cfg.device_id;
    let avail = format!("{tp}/status");
    let dev = json!({
        "identifiers": [id],
        "name": cfg.device_name,
        "manufacturer": "Eight Sleep (Nocturne)",
        "model": "Pod 4",
        "sw_version": snap.version,
    });

    for (side_key, side_name) in [("left", &snap.config.left.name), ("right", &snap.config.right.name)] {
        // Climate entity
        let climate = json!({
            "name": format!("{side_name} Side"),
            "unique_id": format!("{id}_climate_{side_key}"),
            "device": dev,
            "availability_topic": avail,
            "modes": ["off", "heat_cool"],
            "mode_state_topic": format!("{tp}/{side_key}/mode"),
            "mode_command_topic": format!("{tp}/{side_key}/mode/set"),
            "current_temperature_topic": format!("{tp}/{side_key}/current_temp"),
            "temperature_state_topic": format!("{tp}/{side_key}/target_temp"),
            "temperature_command_topic": format!("{tp}/{side_key}/target_temp/set"),
            "temperature_unit": "F",
            "min_temp": 55,
            "max_temp": 110,
            "temp_step": 1.0,
        });
        let _ = client
            .publish(
                format!("{dp}/climate/{id}/{side_key}/config"),
                QoS::AtLeastOnce,
                true,
                climate.to_string(),
            )
            .await;

        // Presence binary sensor
        let pres = json!({
            "name": format!("{side_name} Presence"),
            "unique_id": format!("{id}_presence_{side_key}"),
            "device": dev,
            "availability_topic": avail,
            "device_class": "occupancy",
            "state_topic": format!("{tp}/{side_key}/presence"),
        });
        let _ = client
            .publish(
                format!("{dp}/binary_sensor/{id}/presence_{side_key}/config"),
                QoS::AtLeastOnce,
                true,
                pres.to_string(),
            )
            .await;

        // Heart rate sensor
        let hr = json!({
            "name": format!("{side_name} Heart Rate"),
            "unique_id": format!("{id}_hr_{side_key}"),
            "device": dev,
            "availability_topic": avail,
            "unit_of_measurement": "bpm",
            "state_class": "measurement",
            "icon": "mdi:heart-pulse",
            "value_template": "{{ None if value == 'null' else value }}",
            "state_topic": format!("{tp}/{side_key}/heart_rate"),
        });
        let _ = client
            .publish(
                format!("{dp}/sensor/{id}/hr_{side_key}/config"),
                QoS::AtLeastOnce,
                true,
                hr.to_string(),
            )
            .await;

        // HRV RMSSD sensor
        let hrv = json!({
            "name": format!("{side_name} HRV"),
            "unique_id": format!("{id}_hrv_{side_key}"),
            "device": dev,
            "availability_topic": avail,
            "unit_of_measurement": "ms",
            "state_class": "measurement",
            "icon": "mdi:pulse",
            "value_template": "{{ None if value == 'null' else value }}",
            "state_topic": format!("{tp}/{side_key}/hrv_ms"),
        });
        let _ = client
            .publish(
                format!("{dp}/sensor/{id}/hrv_{side_key}/config"),
                QoS::AtLeastOnce,
                true,
                hrv.to_string(),
            )
            .await;

        // Breathing rate sensor
        let br = json!({
            "name": format!("{side_name} Breathing Rate"),
            "unique_id": format!("{id}_br_{side_key}"),
            "device": dev,
            "availability_topic": avail,
            "unit_of_measurement": "breaths/min",
            "state_class": "measurement",
            "icon": "mdi:lungs",
            "value_template": "{{ None if value == 'null' else value }}",
            "state_topic": format!("{tp}/{side_key}/breathing_rate"),
        });
        let _ = client
            .publish(
                format!("{dp}/sensor/{id}/br_{side_key}/config"),
                QoS::AtLeastOnce,
                true,
                br.to_string(),
            )
            .await;

        // Vibrate button
        let vib = json!({
            "name": format!("Vibrate {side_name}"),
            "unique_id": format!("{id}_vibrate_{side_key}"),
            "device": dev,
            "availability_topic": avail,
            "icon": "mdi:vibrate",
            "command_topic": format!("{tp}/{side_key}/vibrate/press"),
        });
        let _ = client
            .publish(
                format!("{dp}/button/{id}/vibrate_{side_key}/config"),
                QoS::AtLeastOnce,
                true,
                vib.to_string(),
            )
            .await;

        // Away switch
        let away_sw = json!({
            "name": format!("{side_name} Away"),
            "unique_id": format!("{id}_away_{side_key}"),
            "device": dev,
            "availability_topic": avail,
            "icon": "mdi:airplane",
            "state_topic": format!("{tp}/{side_key}/away"),
            "command_topic": format!("{tp}/{side_key}/away/set"),
        });
        let _ = client
            .publish(
                format!("{dp}/switch/{id}/away_{side_key}/config"),
                QoS::AtLeastOnce,
                true,
                away_sw.to_string(),
            )
            .await;

        // Skip next alarm switch (cancels both vibration and thermal wake)
        let skip_sw = json!({
            "name": format!("{side_name} Skip Alarm"),
            "unique_id": format!("{id}_skip_alarm_{side_key}"),
            "device": dev,
            "availability_topic": avail,
            "icon": "mdi:alarm-off",
            "state_topic": format!("{tp}/{side_key}/skip_alarm"),
            "command_topic": format!("{tp}/{side_key}/skip_alarm/set"),
        });
        let _ = client
            .publish(
                format!("{dp}/switch/{id}/skip_alarm_{side_key}/config"),
                QoS::AtLeastOnce,
                true,
                skip_sw.to_string(),
            )
            .await;

        // Thermal wake switch
        let tw_sw = json!({
            "name": format!("{side_name} Thermal Wake"),
            "unique_id": format!("{id}_thermal_wake_{side_key}"),
            "device": dev,
            "availability_topic": avail,
            "icon": "mdi:weather-sunset-up",
            "state_topic": format!("{tp}/{side_key}/thermal_wake"),
            "command_topic": format!("{tp}/{side_key}/thermal_wake/set"),
        });
        let _ = client
            .publish(
                format!("{dp}/switch/{id}/thermal_wake_{side_key}/config"),
                QoS::AtLeastOnce,
                true,
                tw_sw.to_string(),
            )
            .await;

        // Thermal wake target temperature number
        let tw_num = json!({
            "name": format!("{side_name} Thermal Wake Temp"),
            "unique_id": format!("{id}_thermal_wake_temp_{side_key}"),
            "device": dev,
            "availability_topic": avail,
            "icon": "mdi:thermometer-chevron-up",
            "unit_of_measurement": "°F",
            "min": 55,
            "max": 110,
            "step": 1,
            "state_topic": format!("{tp}/{side_key}/thermal_wake_temp"),
            "command_topic": format!("{tp}/{side_key}/thermal_wake_temp/set"),
        });
        let _ = client
            .publish(
                format!("{dp}/number/{id}/thermal_wake_temp_{side_key}/config"),
                QoS::AtLeastOnce,
                true,
                tw_num.to_string(),
            )
            .await;

        // Thermal wake active binary sensor
        let tw_act = json!({
            "name": format!("{side_name} Thermal Wake Active"),
            "unique_id": format!("{id}_thermal_wake_active_{side_key}"),
            "device": dev,
            "availability_topic": avail,
            "device_class": "running",
            "icon": "mdi:fire",
            "state_topic": format!("{tp}/{side_key}/thermal_wake_active"),
        });
        let _ = client
            .publish(
                format!("{dp}/binary_sensor/{id}/thermal_wake_active_{side_key}/config"),
                QoS::AtLeastOnce,
                true,
                tw_act.to_string(),
            )
            .await;

        // Schedule mode select (fixed / adaptive)
        let sched_sel = json!({
            "name": format!("{side_name} Schedule Mode"),
            "unique_id": format!("{id}_schedule_mode_{side_key}"),
            "device": dev,
            "availability_topic": avail,
            "icon": "mdi:auto-fix",
            "options": ["fixed", "adaptive"],
            "state_topic": format!("{tp}/{side_key}/schedule_mode"),
            "command_topic": format!("{tp}/{side_key}/schedule_mode/set"),
        });
        let _ = client
            .publish(
                format!("{dp}/select/{id}/schedule_mode_{side_key}/config"),
                QoS::AtLeastOnce,
                true,
                sched_sel.to_string(),
            )
            .await;

        // Motion / restlessness sensor (0-100)
        let mot = json!({
            "name": format!("{side_name} Motion Index"),
            "unique_id": format!("{id}_motion_{side_key}"),
            "device": dev,
            "availability_topic": avail,
            "state_class": "measurement",
            "icon": "mdi:motion-sensor",
            "value_template": "{{ None if value == 'null' else value }}",
            "state_topic": format!("{tp}/{side_key}/motion_index"),
        });
        let _ = client
            .publish(
                format!("{dp}/sensor/{id}/motion_{side_key}/config"),
                QoS::AtLeastOnce,
                true,
                mot.to_string(),
            )
            .await;

        // Adaptive thermal reason sensor
        let reason_s = json!({
            "name": format!("{side_name} Adaptive"),
            "unique_id": format!("{id}_adaptive_{side_key}"),
            "device": dev,
            "availability_topic": avail,
            "icon": "mdi:bed-clock",
            "state_topic": format!("{tp}/{side_key}/adaptive_reason"),
        });
        let _ = client
            .publish(
                format!("{dp}/sensor/{id}/adaptive_{side_key}/config"),
                QoS::AtLeastOnce,
                true,
                reason_s.to_string(),
            )
            .await;
    }

    // Water tank, priming, prime button, hub LED, capwater raw, dew point, fans, ambient
    let simple_sensors = [
        ("binary_sensor", "water_tank", "Water Tank", Some("moisture"), None, None, format!("{tp}/water_tank")),
        ("binary_sensor", "priming", "Priming", Some("running"), None, None, format!("{tp}/priming")),
        ("sensor", "heatsink_temp", "Heatsink Temperature", Some("temperature"), Some("°C"), Some("measurement"), format!("{tp}/heatsink_c")),
        ("sensor", "dew_point", "Hub Dew Point", Some("temperature"), Some("°C"), Some("measurement"), format!("{tp}/dew_point_c")),
        ("sensor", "capwater_raw", "Capwater Raw", None, None, Some("measurement"), format!("{tp}/capwater_raw")),
        ("sensor", "top_fan_rpm", "Top Fan RPM", None, Some("RPM"), Some("measurement"), format!("{tp}/top_fan_rpm")),
        ("sensor", "bottom_fan_rpm", "Bottom Fan RPM", None, Some("RPM"), Some("measurement"), format!("{tp}/bottom_fan_rpm")),
        ("sensor", "ambient_temp", "Ambient Temperature", Some("temperature"), Some("°F"), Some("measurement"), format!("{tp}/ambient_f")),
        ("sensor", "ambient_humidity", "Ambient Humidity", Some("humidity"), Some("%"), Some("measurement"), format!("{tp}/ambient_humidity")),
    ];
    for (kind, key, name, dc, unit, sc, state_topic) in simple_sensors {
        let mut obj = json!({
            "name": name,
            "unique_id": format!("{id}_{key}"),
            "device": dev,
            "availability_topic": avail,
            "state_topic": state_topic,
        });
        if let Some(v) = dc {
            obj["device_class"] = json!(v);
        }
        if let Some(v) = unit {
            obj["unit_of_measurement"] = json!(v);
        }
        if let Some(v) = sc {
            obj["state_class"] = json!(v);
        }
        let _ = client
            .publish(
                format!("{dp}/{kind}/{id}/{key}/config"),
                QoS::AtLeastOnce,
                true,
                obj.to_string(),
            )
            .await;
    }

    let prime_btn = json!({
        "name": "Prime Pod",
        "unique_id": format!("{id}_prime"),
        "device": dev,
        "availability_topic": avail,
        "icon": "mdi:water-pump",
        "command_topic": format!("{tp}/prime/press"),
    });
    let _ = client
        .publish(
            format!("{dp}/button/{id}/prime/config"),
            QoS::AtLeastOnce,
            true,
            prime_btn.to_string(),
        )
        .await;

    let cal_btn = json!({
        "name": "Calibrate Presence",
        "unique_id": format!("{id}_calibrate_presence"),
        "device": dev,
        "availability_topic": avail,
        "icon": "mdi:scale-balance",
        "command_topic": format!("{tp}/calibrate_presence/press"),
    });
    let _ = client
        .publish(
            format!("{dp}/button/{id}/calibrate_presence/config"),
            QoS::AtLeastOnce,
            true,
            cal_btn.to_string(),
        )
        .await;

    let led = json!({
        "name": "Hub LED",
        "unique_id": format!("{id}_led"),
        "device": dev,
        "availability_topic": avail,
        "schema": "json",
        "supported_color_modes": ["rgb"],
        "brightness": true,
        "state_topic": format!("{tp}/led/state"),
        "command_topic": format!("{tp}/led/set"),
    });
    let _ = client
        .publish(
            format!("{dp}/light/{id}/led/config"),
            QoS::AtLeastOnce,
            true,
            led.to_string(),
        )
        .await;
}

async fn publish_if_changed(
    client: &AsyncClient,
    cache: &mut HashMap<String, String>,
    topic: String,
    payload: String,
    force: bool,
) {
    if !force && cache.get(&topic).map(String::as_str) == Some(payload.as_str()) {
        return;
    }
    cache.insert(topic.clone(), payload.clone());
    let _ = client.publish(topic, QoS::AtMostOnce, false, payload).await;
}

async fn publish_states(
    client: &AsyncClient,
    cfg: &MqttConfig,
    snap: &StateSnapshot,
    cache: &mut HashMap<String, String>,
    force: bool,
) {
    let tp = &cfg.topic_prefix;
    let now_utc = chrono::Utc::now();
    let tz = snap.config.tz();
    let today_wd = chrono::Datelike::weekday(&now_utc.with_timezone(&tz));
    for (key, rt, scfg) in [
        ("left", &snap.left, &snap.config.left),
        ("right", &snap.right, &snap.config.right),
    ] {
        let mode = if rt.is_on { "heat_cool" } else { "off" };
        publish_if_changed(client, cache, format!("{tp}/{key}/mode"), mode.into(), force).await;
        publish_if_changed(
            client,
            cache,
            format!("{tp}/{key}/target_temp"),
            format!("{:.1}", rt.target_temp_f),
            force,
        )
        .await;
        if let Some(curr) = rt.current_temp_f {
            publish_if_changed(
                client,
                cache,
                format!("{tp}/{key}/current_temp"),
                format!("{curr:.1}"),
                force,
            )
            .await;
        }
        let pres = if rt.present { "ON" } else { "OFF" };
        publish_if_changed(client, cache, format!("{tp}/{key}/presence"), pres.into(), force).await;
        let hr = if rt.present {
            rt.heart_rate_bpm
                .map(|b| format!("{b:.0}"))
                .unwrap_or_else(|| "null".into())
        } else {
            "null".into()
        };
        publish_if_changed(client, cache, format!("{tp}/{key}/heart_rate"), hr, force).await;
        let hrv = if rt.present {
            rt.hrv_rmssd_ms
                .map(|v| format!("{v:.0}"))
                .unwrap_or_else(|| "null".into())
        } else {
            "null".into()
        };
        publish_if_changed(client, cache, format!("{tp}/{key}/hrv_ms"), hrv, force).await;
        let br = if rt.present {
            rt.breathing_rate_rpm
                .map(|v| format!("{v:.1}"))
                .unwrap_or_else(|| "null".into())
        } else {
            "null".into()
        };
        publish_if_changed(client, cache, format!("{tp}/{key}/breathing_rate"), br, force).await;

        publish_if_changed(
            client,
            cache,
            format!("{tp}/{key}/away"),
            if scfg.away { "ON" } else { "OFF" }.into(),
            force,
        )
        .await;
        let skip_on = scfg
            .overrides
            .skip_alarm_until
            .map(|u| now_utc < u)
            .unwrap_or(false);
        publish_if_changed(
            client,
            cache,
            format!("{tp}/{key}/skip_alarm"),
            if skip_on { "ON" } else { "OFF" }.into(),
            force,
        )
        .await;
        let today_alarm = scfg.schedule_for(today_wd).map(|d| &d.alarm);
        let tw_on = today_alarm.map(|a| a.thermal_wake).unwrap_or(false);
        publish_if_changed(
            client,
            cache,
            format!("{tp}/{key}/thermal_wake"),
            if tw_on { "ON" } else { "OFF" }.into(),
            force,
        )
        .await;
        let tw_temp = today_alarm
            .and_then(|a| a.temp_f)
            .unwrap_or(105.0)
            .clamp(55.0, 110.0);
        publish_if_changed(
            client,
            cache,
            format!("{tp}/{key}/thermal_wake_temp"),
            format!("{tw_temp:.0}"),
            force,
        )
        .await;
        publish_if_changed(
            client,
            cache,
            format!("{tp}/{key}/thermal_wake_active"),
            if rt.thermal_wake_active { "ON" } else { "OFF" }.into(),
            force,
        )
        .await;
        let smode = match scfg.schedule_mode {
            ScheduleMode::Fixed => "fixed",
            ScheduleMode::Adaptive => "adaptive",
        };
        publish_if_changed(
            client,
            cache,
            format!("{tp}/{key}/schedule_mode"),
            smode.into(),
            force,
        )
        .await;
        let mot_val = if rt.present {
            rt.motion_index
                .map(|v| format!("{v:.0}"))
                .unwrap_or_else(|| "null".into())
        } else {
            "null".into()
        };
        publish_if_changed(client, cache, format!("{tp}/{key}/motion_index"), mot_val, force).await;
        let ap_reason = rt
            .adaptive_reason
            .clone()
            .unwrap_or_else(|| if scfg.schedule_mode == ScheduleMode::Adaptive { "Idle".into() } else { "Fixed schedule".into() });
        publish_if_changed(
            client,
            cache,
            format!("{tp}/{key}/adaptive_reason"),
            ap_reason,
            force,
        )
        .await;
    }

    if let Some(wt) = snap.hardware.water_tank_present {
        publish_if_changed(
            client,
            cache,
            format!("{tp}/water_tank"),
            if wt { "ON" } else { "OFF" }.into(),
            force,
        )
        .await;
    }
    publish_if_changed(
        client,
        cache,
        format!("{tp}/priming"),
        if snap.hardware.priming { "ON" } else { "OFF" }.into(),
        force,
    )
    .await;
    if let Some(hs) = snap.hardware.heatsink_c {
        publish_if_changed(client, cache, format!("{tp}/heatsink_c"), format!("{hs:.2}"), force).await;
    }
    if let Some(cond) = &snap.hardware.condensation {
        publish_if_changed(
            client,
            cache,
            format!("{tp}/dew_point_c"),
            format!("{:.2}", cond.dew_point_c),
            force,
        )
        .await;
    }
    if let Some(cw) = &snap.hardware.capwater {
        publish_if_changed(
            client,
            cache,
            format!("{tp}/capwater_raw"),
            format!("{:.4}", cw.raw),
            force,
        )
        .await;
    }
    if let Some(rpm) = snap.hardware.top_fan_rpm {
        publish_if_changed(client, cache, format!("{tp}/top_fan_rpm"), rpm.to_string(), force).await;
    }
    if let Some(rpm) = snap.hardware.bottom_fan_rpm {
        publish_if_changed(client, cache, format!("{tp}/bottom_fan_rpm"), rpm.to_string(), force).await;
    }
    if let Some(amb) = &snap.hardware.ambient {
        publish_if_changed(
            client,
            cache,
            format!("{tp}/ambient_f"),
            format!("{:.1}", amb.temp_f),
            force,
        )
        .await;
        publish_if_changed(
            client,
            cache,
            format!("{tp}/ambient_humidity"),
            format!("{:.1}", amb.humidity_pct),
            force,
        )
        .await;
    }
    let led_payload = json!({
        "state": if snap.hardware.led_enabled { "ON" } else { "OFF" },
        "brightness": snap.hardware.led_brightness,
        "color": {
            "r": snap.hardware.led_rgb[0],
            "g": snap.hardware.led_rgb[1],
            "b": snap.hardware.led_rgb[2],
        }
    });
    publish_if_changed(client, cache, format!("{tp}/led/state"), led_payload.to_string(), force).await;
}
