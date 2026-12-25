//! Native Home Assistant MQTT auto-discovery bridge (pure-Rust TCP via rumqttc, zero OpenSSL).
//! SPDX-License-Identifier: GPL-3.0-only

use std::time::Duration;

use rumqttc::{AsyncClient, Event, Incoming, LastWill, MqttOptions, QoS};
use serde_json::json;
use tokio::time;

use crate::config::{AlarmPattern, LedMode, MqttConfig, Side};
use crate::state::{AppState, StateSnapshot};

pub fn spawn(state: AppState, cfg: MqttConfig) {
    if !cfg.enabled {
        tracing::info!("MQTT bridge disabled in config");
        return;
    }

    tokio::spawn(async move {
        let avail_topic = format!("{}/status", cfg.topic_prefix);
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

        // Publisher task
        let pub_client = client.clone();
        let pub_cfg = cfg.clone();
        let pub_state = state.clone();
        tokio::spawn(async move {
            let mut periodic = time::interval(Duration::from_secs(15));
            loop {
                tokio::select! {
                    Ok(snap) = rx.recv() => {
                        publish_states(&pub_client, &pub_cfg, &snap).await;
                    }
                    _ = periodic.tick() => {
                        let snap = pub_state.snapshot().await;
                        publish_states(&pub_client, &pub_cfg, &snap).await;
                    }
                }
            }
        });

        // Eventloop + incoming command handler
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
                    publish_states(&client, &cfg, &snap).await;
                }
                Ok(Event::Incoming(Incoming::Publish(p))) => {
                    let payload = String::from_utf8_lossy(&p.payload).trim().to_string();
                    handle_command(&state, &cfg, &p.topic, &payload).await;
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
    let topics = [
        format!("{p}/left/mode/set"),
        format!("{p}/left/target_temp/set"),
        format!("{p}/right/mode/set"),
        format!("{p}/right/target_temp/set"),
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
        "prime/press" => state.trigger_prime().await,
        "left/vibrate/press" => {
            state
                .trigger_vibrate(Side::Left, 80, AlarmPattern::Double, 5, false)
                .await;
        }
        "right/vibrate/press" => {
            state
                .trigger_vibrate(Side::Right, 80, AlarmPattern::Double, 5, false)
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

        // Vibrate button
        let vib = json!({
            "name": format!("Vibrate {side_name}"),
            "unique_id": format!("{id}_vibrate_{side_key}"),
            "device": dev,
            "availability_topic": avail,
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
    }

    // Water tank, priming, prime button, hub LED, capwater raw, dew point, fans
    let simple_sensors = [
        ("binary_sensor", "water_tank", "Water Tank", Some("moisture"), None, None, format!("{tp}/water_tank")),
        ("binary_sensor", "priming", "Priming", Some("running"), None, None, format!("{tp}/priming")),
        ("sensor", "heatsink_temp", "Heatsink Temperature", Some("temperature"), Some("°C"), Some("measurement"), format!("{tp}/heatsink_c")),
        ("sensor", "dew_point", "Hub Dew Point", Some("temperature"), Some("°C"), Some("measurement"), format!("{tp}/dew_point_c")),
        ("sensor", "capwater_raw", "Capwater Raw", None, None, Some("measurement"), format!("{tp}/capwater_raw")),
        ("sensor", "top_fan_rpm", "Top Fan RPM", None, Some("RPM"), Some("measurement"), format!("{tp}/top_fan_rpm")),
        ("sensor", "ambient_temp", "Ambient Temperature", Some("temperature"), Some("°F"), Some("measurement"), format!("{tp}/ambient_f")),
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

async fn publish_states(client: &AsyncClient, cfg: &MqttConfig, snap: &StateSnapshot) {
    let tp = &cfg.topic_prefix;
    for (key, rt) in [("left", &snap.left), ("right", &snap.right)] {
        let mode = if rt.is_on { "heat_cool" } else { "off" };
        let _ = client.publish(format!("{tp}/{key}/mode"), QoS::AtMostOnce, false, mode).await;
        let _ = client
            .publish(
                format!("{tp}/{key}/target_temp"),
                QoS::AtMostOnce,
                false,
                format!("{:.1}", rt.target_temp_f),
            )
            .await;
        if let Some(curr) = rt.current_temp_f {
            let _ = client
                .publish(
                    format!("{tp}/{key}/current_temp"),
                    QoS::AtMostOnce,
                    false,
                    format!("{curr:.1}"),
                )
                .await;
        }
        let pres = if rt.present { "ON" } else { "OFF" };
        let _ = client
            .publish(format!("{tp}/{key}/presence"), QoS::AtMostOnce, false, pres)
            .await;
        let hr = if rt.present {
            rt.heart_rate_bpm.map(|b| format!("{b:.0}")).unwrap_or_default()
        } else {
            String::new()
        };
        let _ = client
            .publish(format!("{tp}/{key}/heart_rate"), QoS::AtMostOnce, false, hr)
            .await;
    }

    if let Some(wt) = snap.hardware.water_tank_present {
        let _ = client
            .publish(
                format!("{tp}/water_tank"),
                QoS::AtMostOnce,
                false,
                if wt { "ON" } else { "OFF" },
            )
            .await;
    }
    let _ = client
        .publish(
            format!("{tp}/priming"),
            QoS::AtMostOnce,
            false,
            if snap.hardware.priming { "ON" } else { "OFF" },
        )
        .await;
    if let Some(hs) = snap.hardware.heatsink_c {
        let _ = client
            .publish(format!("{tp}/heatsink_c"), QoS::AtMostOnce, false, format!("{hs:.2}"))
            .await;
    }
    if let Some(cond) = &snap.hardware.condensation {
        let _ = client
            .publish(
                format!("{tp}/dew_point_c"),
                QoS::AtMostOnce,
                false,
                format!("{:.2}", cond.dew_point_c),
            )
            .await;
    }
    if let Some(cw) = &snap.hardware.capwater {
        let _ = client
            .publish(
                format!("{tp}/capwater_raw"),
                QoS::AtMostOnce,
                false,
                format!("{:.4}", cw.raw),
            )
            .await;
    }
    if let Some(rpm) = snap.hardware.top_fan_rpm {
        let _ = client
            .publish(format!("{tp}/top_fan_rpm"), QoS::AtMostOnce, false, rpm.to_string())
            .await;
    }
    if let Some(amb) = &snap.hardware.ambient {
        let _ = client
            .publish(
                format!("{tp}/ambient_f"),
                QoS::AtMostOnce,
                false,
                format!("{:.1}", amb.temp_f),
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
    let _ = client
        .publish(
            format!("{tp}/led/state"),
            QoS::AtMostOnce,
            false,
            led_payload.to_string(),
        )
        .await;
}
