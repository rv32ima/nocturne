//! Embedded OLED bedside UI + REST API + live WebSocket state stream (`axum`).
//! SPDX-License-Identifier: GPL-3.0-only

use std::collections::HashSet;

use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde::Deserialize;

use crate::config::{
    AdaptiveConfig, AlarmPattern, DaySchedule, LedMode, PrimeConfig, ScheduleMode, Side,
    SideOverride, TapBindings, TempUnit,
};
use crate::hardware::HardwareCmd;
use crate::state::AppState;

const INDEX_HTML: &str = include_str!(concat!(env!("NOCTURNE_UI_DIR"), "/index.html"));
const STYLES_CSS: &str = include_str!(concat!(env!("NOCTURNE_UI_DIR"), "/styles.css"));
const APP_JS: &str = include_str!(concat!(env!("NOCTURNE_UI_DIR"), "/app.js"));
const MANIFEST_JSON: &str = include_str!(concat!(env!("NOCTURNE_UI_DIR"), "/manifest.json"));
const ICON_PNG: &[u8] = include_bytes!(concat!(env!("NOCTURNE_UI_DIR"), "/icon.png"));

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/", get(serve_index))
        .route("/styles.css", get(serve_css))
        .route("/app.js", get(serve_js))
        .route("/manifest.json", get(serve_manifest))
        .route("/icon.png", get(serve_icon))
        .route("/favicon.ico", get(serve_icon))
        .route("/ws", get(ws_handler))
        .route("/ws/raw", get(ws_raw_handler))
        .route("/api/state", get(get_state))
        .route("/api/sessions", get(get_sessions))
        .route("/metrics", get(get_metrics))
        .route("/api/brain/status", post(set_brain_status))
        .route("/api/side/{side}/thermal", post(set_side_thermal))
        .route("/api/side/{side}/away", post(set_side_away))
        .route("/api/side/{side}/vibrate", post(vibrate_side))
        .route("/api/side/{side}/alarm/dismiss", post(dismiss_alarm))
        .route("/api/side/{side}/override", put(update_override))
        .route("/api/side/{side}/schedule/{day}", put(update_day_schedule))
        .route("/api/side/{side}/schedule/copy", post(copy_schedule))
        .route("/api/side/{side}/adaptive", put(update_adaptive))
        .route(
            "/api/side/{side}/adaptive/nudge",
            post(set_external_nudge).delete(clear_external_nudge),
        )
        // Legacy route alias so existing companion brain builds keep working seamlessly.
        .route(
            "/api/side/{side}/autopilot",
            post(set_external_nudge).delete(clear_external_nudge),
        )
        .route("/api/side/{side}/taps", put(update_taps))
        .route("/api/unit", post(set_unit))
        .route("/api/prime", post(trigger_prime))
        .route("/api/prime/config", put(update_prime_config))
        .route("/api/led", post(update_led))
        .route("/api/calibrate-presence", post(calibrate_presence))
        .route("/api/benchmark/start", post(start_benchmark))
        .route("/api/benchmark/stop", post(stop_benchmark))
        .route("/api/audio/status", get(get_audio_status))
        .route("/api/audio/scan", post(scan_audio_devices))
        .route("/api/audio/pair", post(pair_audio_device))
        .route("/api/audio/config", put(update_audio_config))
        .route("/api/audio/test", post(test_audio_chime))
        .route("/api/audio/stop", post(stop_audio_chime))
        .route(
            "/api/audio/tracks/{name}",
            put(upload_audio_track)
                .delete(delete_audio_track)
                .layer(DefaultBodyLimit::max(42 * 1024 * 1024)),
        )
        .route("/api/mock/tap", post(mock_tap))
        .route("/api/mock/presence", post(mock_presence))
        .with_state(state)
}

async fn serve_index() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        INDEX_HTML,
    )
        .into_response()
}

async fn serve_css() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/css; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        STYLES_CSS,
    )
        .into_response()
}

async fn serve_js() -> Response {
    (
        [
            (
                header::CONTENT_TYPE,
                "application/javascript; charset=utf-8",
            ),
            (header::CACHE_CONTROL, "no-store"),
        ],
        APP_JS,
    )
        .into_response()
}

async fn serve_manifest() -> Response {
    (
        [
            (
                header::CONTENT_TYPE,
                "application/manifest+json; charset=utf-8",
            ),
            (header::CACHE_CONTROL, "no-store"),
        ],
        MANIFEST_JSON,
    )
        .into_response()
}

async fn serve_icon() -> Response {
    (
        [
            (header::CONTENT_TYPE, "image/png"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        ICON_PNG,
    )
        .into_response()
}

async fn get_state(State(state): State<AppState>) -> impl IntoResponse {
    Json(state.snapshot().await)
}

async fn get_metrics(State(state): State<AppState>) -> Response {
    let snap = state.snapshot().await;
    let meta = crate::metrics::RuntimeMetricsMeta::from_state(&state);
    let body = crate::metrics::render(&snap, meta);
    (
        [
            (header::CONTENT_TYPE, crate::metrics::CONTENT_TYPE),
            (header::CACHE_CONTROL, "no-store"),
        ],
        body,
    )
        .into_response()
}

async fn get_sessions(State(state): State<AppState>) -> impl IntoResponse {
    let dir = state.sessions_dir().await;
    let sessions = crate::sessions::list_recent_sessions(&dir, 14);
    Json(serde_json::json!({ "sessions": sessions }))
}

async fn set_brain_status(
    State(state): State<AppState>,
    Json(payload): Json<serde_json::Value>,
) -> Result<impl IntoResponse, StatusCode> {
    if !payload.is_object() {
        return Err(StatusCode::BAD_REQUEST);
    }
    state.set_brain_status(payload).await;
    Ok(StatusCode::NO_CONTENT)
}

async fn ws_handler(ws: WebSocketUpgrade, State(state): State<AppState>) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_ws(socket, state))
}

#[derive(Deserialize)]
struct WsRawQuery {
    since_ts: Option<i64>,
}

async fn ws_raw_handler(
    ws: WebSocketUpgrade,
    Query(q): Query<WsRawQuery>,
    State(state): State<AppState>,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_ws_raw(socket, state, q.since_ts))
}

async fn replay_spool_since(
    socket: &mut WebSocket,
    spool: &crate::spool::RawSpool,
    since_ts: i64,
    last_replayed_ts: &mut i64,
    sent_at_last_ts: &mut HashSet<String>,
) -> Result<usize, ()> {
    let segs = spool.segments_since(since_ts);
    let mut sent = 0usize;
    for seg in segs {
        let items = tokio::task::spawn_blocking(move || crate::spool::read_segment_since(&seg, since_ts))
            .await
            .unwrap_or_default();
        for (ts, line) in items {
            if ts < *last_replayed_ts {
                continue;
            }
            if ts == *last_replayed_ts && sent_at_last_ts.contains(&line) {
                continue;
            }
            if socket.send(Message::Text(line.clone().into())).await.is_err() {
                return Err(());
            }
            if ts > *last_replayed_ts {
                *last_replayed_ts = ts;
                sent_at_last_ts.clear();
            }
            sent_at_last_ts.insert(line);
            sent += 1;
        }
    }
    Ok(sent)
}

async fn handle_ws_raw(mut socket: WebSocket, state: AppState, since_ts: Option<i64>) {
    // Emit initial thermal + baseline metadata frame so archived files are self-describing.
    let init = state.snapshot().await;
    let (spool_oldest_ts, spool_newest_ts) = state.raw_spool.bounds();
    let hello = serde_json::json!({
        "t": "hello",
        "ts": chrono::Utc::now().timestamp_millis(),
        "version": init.version,
        "left_name": init.config.left.name,
        "right_name": init.config.right.name,
        "cap_baseline": init.hardware.cap_baseline,
        "spool_oldest_ts": spool_oldest_ts,
        "spool_newest_ts": spool_newest_ts,
        "resuming_since_ts": since_ts,
    });
    if let Ok(txt) = serde_json::to_string(&hello) {
        if socket.send(Message::Text(txt.into())).await.is_err() {
            return;
        }
    }

    // Subscribe BEFORE reading spool segments so no live frame can slip through
    // the replay-to-live handoff window.
    let mut rx = state.raw_tx.subscribe();
    let mut dedup_boundary_ts: i64 = since_ts.unwrap_or(0);
    let mut sent_at_boundary: HashSet<String> = HashSet::new();
    let mut last_sent_ts: i64 = since_ts.unwrap_or(0);

    if let Some(cursor) = since_ts {
        match replay_spool_since(
            &mut socket,
            &state.raw_spool,
            cursor,
            &mut dedup_boundary_ts,
            &mut sent_at_boundary,
        )
        .await
        {
            Ok(replayed) => {
                last_sent_ts = last_sent_ts.max(dedup_boundary_ts);
                if replayed > 0 {
                    tracing::info!(since_ts = cursor, replayed, "Replayed buffered raw telemetry");
                }
            }
            Err(()) => return,
        }
    }

    loop {
        tokio::select! {
            res = rx.recv() => {
                match res {
                    Ok(ev) => {
                        let ts = ev.ts();
                        if dedup_boundary_ts > 0 && ts < dedup_boundary_ts {
                            continue;
                        }
                        if let Ok(txt) = serde_json::to_string(&ev) {
                            if dedup_boundary_ts > 0
                                && ts == dedup_boundary_ts
                                && (sent_at_boundary.is_empty() || sent_at_boundary.contains(&txt))
                            {
                                continue;
                            }
                            if socket.send(Message::Text(txt.into())).await.is_err() {
                                break;
                            }
                            if ts > dedup_boundary_ts {
                                dedup_boundary_ts = 0;
                                sent_at_boundary.clear();
                            }
                            last_sent_ts = last_sent_ts.max(ts);
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::warn!(skipped, last_sent_ts, "Raw WS client lagged; catching up from spool");
                        rx = state.raw_tx.subscribe();
                        if last_sent_ts > 0 {
                            dedup_boundary_ts = last_sent_ts;
                            sent_at_boundary.clear();
                            if replay_spool_since(
                                &mut socket,
                                &state.raw_spool,
                                last_sent_ts,
                                &mut dedup_boundary_ts,
                                &mut sent_at_boundary,
                            )
                            .await
                            .is_err()
                            {
                                break;
                            }
                            last_sent_ts = last_sent_ts.max(dedup_boundary_ts);
                        }
                    }
                    Err(_) => break,
                }
            }
            msg = socket.recv() => {
                match msg {
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(Message::Ping(p))) => {
                        let _ = socket.send(Message::Pong(p)).await;
                    }
                    _ => {}
                }
            }
        }
    }
}

async fn handle_ws(mut socket: WebSocket, state: AppState) {
    let initial = state.snapshot().await;
    if let Ok(txt) = serde_json::to_string(&initial) {
        if socket.send(Message::Text(txt.into())).await.is_err() {
            return;
        }
    }
    let mut rx = state.events_tx.subscribe();
    loop {
        tokio::select! {
            res = rx.recv() => {
                match res {
                    Ok(snap) => {
                        if let Ok(txt) = serde_json::to_string(&snap) {
                            if socket.send(Message::Text(txt.into())).await.is_err() {
                                break;
                            }
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => break,
                }
            }
            msg = socket.recv() => {
                match msg {
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(Message::Ping(p))) => {
                        let _ = socket.send(Message::Pong(p)).await;
                    }
                    _ => {}
                }
            }
        }
    }
}

fn parse_side(raw: &str) -> Result<Side, StatusCode> {
    match raw {
        "left" => Ok(Side::Left),
        "right" => Ok(Side::Right),
        _ => Err(StatusCode::BAD_REQUEST),
    }
}

#[derive(Deserialize)]
struct ThermalReq {
    is_on: Option<bool>,
    target_temp_f: Option<f32>,
}

async fn set_side_thermal(
    State(state): State<AppState>,
    Path(side): Path<String>,
    Json(req): Json<ThermalReq>,
) -> Result<impl IntoResponse, StatusCode> {
    let side = parse_side(&side)?;
    let prev_f = {
        let g = state.inner.read().await;
        match side {
            Side::Left => g.left.target_temp_f,
            Side::Right => g.right.target_temp_f,
        }
    };
    if req.is_on == Some(false) {
        state.mark_manual_off(side).await;
    }
    state
        .set_side_thermal(side, req.is_on, req.target_temp_f)
        .await;
    if let Some(new_f) = req.target_temp_f {
        let clamped = new_f.clamp(55.0, 110.0);
        state
            .record_manual_temp_delta(side, clamped - prev_f)
            .await;
        state
            .emit_thermal_feedback(side, "ui", prev_f, clamped)
            .await;
    }
    Ok(Json(state.snapshot().await))
}

#[derive(Deserialize)]
struct AwayReq {
    away: bool,
}

async fn set_side_away(
    State(state): State<AppState>,
    Path(side): Path<String>,
    Json(req): Json<AwayReq>,
) -> Result<impl IntoResponse, StatusCode> {
    let side = parse_side(&side)?;
    state.set_side_away(side, req.away).await;
    Ok(Json(state.snapshot().await))
}

#[derive(Deserialize)]
struct VibrateReq {
    #[serde(default = "default_intensity")]
    intensity: u8,
    #[serde(default)]
    pattern: AlarmPattern,
    #[serde(default = "default_dur")]
    duration_secs: u32,
}

fn default_intensity() -> u8 {
    70
}
fn default_dur() -> u32 {
    3
}

async fn vibrate_side(
    State(state): State<AppState>,
    Path(side): Path<String>,
    Json(req): Json<VibrateReq>,
) -> Result<impl IntoResponse, StatusCode> {
    let side = parse_side(&side)?;
    state
        .trigger_vibrate(side, req.intensity, req.pattern, req.duration_secs, false)
        .await;
    Ok(StatusCode::NO_CONTENT)
}

async fn dismiss_alarm(
    State(state): State<AppState>,
    Path(side): Path<String>,
) -> Result<impl IntoResponse, StatusCode> {
    let side = parse_side(&side)?;
    state.dismiss_alarm(side).await;
    Ok(Json(state.snapshot().await))
}

async fn update_override(
    State(state): State<AppState>,
    Path(side): Path<String>,
    Json(ov): Json<SideOverride>,
) -> Result<impl IntoResponse, StatusCode> {
    let side = parse_side(&side)?;
    let skipped = ov
        .skip_alarm_until
        .map(|u| chrono::Utc::now() < u)
        .unwrap_or(false);
    {
        let mut g = state.inner.write().await;
        g.config.side_mut(side).overrides = ov;
        let _ = g.config.save_atomic(&g.config_path);
    }
    if skipped {
        state.end_thermal_wake(side, true, true).await;
    }
    state.broadcast().await;
    Ok(Json(state.snapshot().await))
}

async fn update_day_schedule(
    State(state): State<AppState>,
    Path((side, day)): Path<(String, String)>,
    Json(mut sched): Json<DaySchedule>,
) -> Result<impl IntoResponse, StatusCode> {
    let side = parse_side(&side)?;
    sched.on_temp_f = sched.on_temp_f.clamp(55.0, 110.0);
    for pt in &mut sched.points {
        pt.temp_f = pt.temp_f.clamp(55.0, 110.0);
    }
    if let Some(t) = sched.alarm.temp_f {
        sched.alarm.temp_f = Some(t.clamp(55.0, 110.0));
    }
    sched.alarm.intensity = sched.alarm.intensity.min(100);
    sched.alarm.ramp_minutes = sched.alarm.ramp_minutes.min(120);
    sched.alarm.hold_minutes = sched.alarm.hold_minutes.min(120);
    {
        let mut g = state.inner.write().await;
        g.config.side_mut(side).schedules.insert(day, sched);
        let _ = g.config.save_atomic(&g.config_path);
    }
    state.broadcast().await;
    Ok(Json(state.snapshot().await))
}

#[derive(Deserialize)]
struct AdaptiveReq {
    schedule_mode: ScheduleMode,
    adaptive: AdaptiveConfig,
}

async fn update_adaptive(
    State(state): State<AppState>,
    Path(side): Path<String>,
    Json(req): Json<AdaptiveReq>,
) -> Result<impl IntoResponse, StatusCode> {
    let side = parse_side(&side)?;
    state
        .update_side_adaptive(side, req.schedule_mode, req.adaptive)
        .await;
    Ok(Json(state.snapshot().await))
}

#[derive(Deserialize)]
struct ExternalNudgeReq {
    #[serde(default)]
    offset_f: f32,
    #[serde(default)]
    stage: Option<String>,
    #[serde(default = "default_nudge_ttl")]
    ttl_secs: u32,
    #[serde(default)]
    confidence: Option<f32>,
    #[serde(default)]
    reason: Option<String>,
}

fn default_nudge_ttl() -> u32 {
    900
}

async fn set_external_nudge(
    State(state): State<AppState>,
    Path(side): Path<String>,
    Json(req): Json<ExternalNudgeReq>,
) -> Result<impl IntoResponse, StatusCode> {
    let side = parse_side(&side)?;
    state
        .set_external_nudge(
            side,
            req.offset_f,
            req.stage,
            req.ttl_secs,
            req.confidence,
            req.reason,
        )
        .await;
    Ok(Json(state.snapshot().await))
}

async fn clear_external_nudge(
    State(state): State<AppState>,
    Path(side): Path<String>,
) -> Result<impl IntoResponse, StatusCode> {
    let side = parse_side(&side)?;
    state.clear_external_nudge(side).await;
    Ok(Json(state.snapshot().await))
}

#[derive(Deserialize)]
struct CopyScheduleReq {
    source_day: String,
    target_days: Vec<String>,
}

async fn copy_schedule(
    State(state): State<AppState>,
    Path(side): Path<String>,
    Json(req): Json<CopyScheduleReq>,
) -> Result<impl IntoResponse, StatusCode> {
    let side = parse_side(&side)?;
    {
        let mut g = state.inner.write().await;
        let src = g
            .config
            .side(side)
            .schedules
            .get(&req.source_day)
            .cloned()
            .ok_or(StatusCode::NOT_FOUND)?;
        for d in req.target_days {
            g.config.side_mut(side).schedules.insert(d, src.clone());
        }
        let _ = g.config.save_atomic(&g.config_path);
    }
    state.broadcast().await;
    Ok(Json(state.snapshot().await))
}

#[derive(Deserialize)]
struct TapsReq {
    tap_feedback: bool,
    taps: TapBindings,
}

async fn update_taps(
    State(state): State<AppState>,
    Path(side): Path<String>,
    Json(req): Json<TapsReq>,
) -> Result<impl IntoResponse, StatusCode> {
    let side = parse_side(&side)?;
    {
        let mut g = state.inner.write().await;
        let s = g.config.side_mut(side);
        s.tap_feedback = req.tap_feedback;
        s.taps = req.taps;
        let _ = g.config.save_atomic(&g.config_path);
    }
    state.broadcast().await;
    Ok(Json(state.snapshot().await))
}

#[derive(Deserialize)]
struct UnitReq {
    unit: TempUnit,
}

async fn set_unit(
    State(state): State<AppState>,
    Json(req): Json<UnitReq>,
) -> impl IntoResponse {
    {
        let mut g = state.inner.write().await;
        g.config.temperature_unit = req.unit;
        let _ = g.config.save_atomic(&g.config_path);
    }
    state.broadcast().await;
    Json(state.snapshot().await)
}

async fn trigger_prime(State(state): State<AppState>) -> impl IntoResponse {
    state.trigger_prime().await;
    Json(state.snapshot().await)
}

async fn update_prime_config(
    State(state): State<AppState>,
    Json(req): Json<PrimeConfig>,
) -> impl IntoResponse {
    {
        let mut g = state.inner.write().await;
        g.config.prime = req;
        let _ = g.config.save_atomic(&g.config_path);
    }
    state.broadcast().await;
    Json(state.snapshot().await)
}

#[derive(Deserialize)]
struct LedReq {
    mode: Option<LedMode>,
    enabled: bool,
    rgb: [u8; 3],
    brightness: u8,
}

async fn update_led(State(state): State<AppState>, Json(req): Json<LedReq>) -> impl IntoResponse {
    state
        .set_led(req.mode, req.enabled, req.rgb, req.brightness)
        .await;
    Json(state.snapshot().await)
}

async fn calibrate_presence(State(state): State<AppState>) -> impl IntoResponse {
    let _ = state.cal_tx.send(()).await;
    StatusCode::ACCEPTED
}

#[derive(Deserialize, Default)]
struct BenchmarkStartReq {
    heat_secs: Option<u64>,
    cool_secs: Option<u64>,
}

async fn start_benchmark(
    State(state): State<AppState>,
    body: Option<Json<BenchmarkStartReq>>,
) -> Response {
    let req = body.map(|b| b.0).unwrap_or_default();
    match state.start_benchmark(req.heat_secs, req.cool_secs).await {
        Ok(()) => (StatusCode::ACCEPTED, Json(serde_json::json!({ "ok": true }))).into_response(),
        Err(msg) => (StatusCode::CONFLICT, Json(serde_json::json!({ "error": msg }))).into_response(),
    }
}

async fn stop_benchmark(State(state): State<AppState>) -> impl IntoResponse {
    let stopped = state.stop_benchmark().await;
    Json(serde_json::json!({ "stopped": stopped }))
}

#[derive(Deserialize)]
struct MockTapReq {
    side: Side,
    taps: u8,
}

async fn mock_tap(
    State(state): State<AppState>,
    Json(req): Json<MockTapReq>,
) -> Result<StatusCode, StatusCode> {
    if !state.inner.read().await.mock_mode {
        return Err(StatusCode::FORBIDDEN);
    }
    let _ = state
        .hw_tx
        .send(HardwareCmd::SimulateTap {
            side: req.side,
            taps: req.taps,
        })
        .await;
    Ok(StatusCode::ACCEPTED)
}

#[derive(Deserialize)]
struct MockPresenceReq {
    side: Side,
    present: bool,
}

async fn mock_presence(
    State(state): State<AppState>,
    Json(req): Json<MockPresenceReq>,
) -> Result<StatusCode, StatusCode> {
    if !state.inner.read().await.mock_mode {
        return Err(StatusCode::FORBIDDEN);
    }
    let _ = state
        .hw_tx
        .send(HardwareCmd::SimulatePresence {
            side: req.side,
            present: req.present,
        })
        .await;
    Ok(StatusCode::ACCEPTED)
}

async fn get_audio_status(State(state): State<AppState>) -> impl IntoResponse {
    let (cfg, sounds_dir) = {
        let g = state.inner.read().await;
        (
            g.config.audio.clone(),
            crate::audio::sounds_dir_for(&g.config.state_path),
        )
    };
    let devices = crate::audio::list_paired_devices().await;
    let tracks = crate::audio::list_custom_tracks(&sounds_dir);
    Json(crate::audio::AudioStatus {
        playing: state.audio.is_playing(),
        configured_mac: cfg.bt_speaker_mac,
        configured_name: cfg.bt_speaker_name,
        volume_pct: cfg.volume_pct,
        chime: cfg.chime,
        devices,
        tracks,
    })
}

async fn scan_audio_devices() -> impl IntoResponse {
    match crate::audio::scan_bt_devices(8).await {
        Ok(devices) => (StatusCode::OK, Json(serde_json::json!({ "devices": devices }))).into_response(),
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({ "error": e })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct PairAudioReq {
    mac: String,
}

async fn pair_audio_device(
    State(state): State<AppState>,
    Json(req): Json<PairAudioReq>,
) -> impl IntoResponse {
    match crate::audio::pair_and_connect(&req.mac).await {
        Ok(dev) => {
            if let Err(e) = state
                .update_audio_config(
                    Some(Some(dev.mac.clone())),
                    Some(Some(dev.name.clone())),
                    None,
                    None,
                )
                .await
            {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({ "error": e })),
                )
                    .into_response();
            }
            (StatusCode::OK, Json(serde_json::json!({ "device": dev }))).into_response()
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": e })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct UpdateAudioConfigReq {
    bt_speaker_mac: Option<Option<String>>,
    bt_speaker_name: Option<Option<String>>,
    volume_pct: Option<u8>,
    chime: Option<String>,
}

async fn update_audio_config(
    State(state): State<AppState>,
    Json(req): Json<UpdateAudioConfigReq>,
) -> impl IntoResponse {
    match state
        .update_audio_config(
            req.bt_speaker_mac,
            req.bt_speaker_name,
            req.volume_pct,
            req.chime,
        )
        .await
    {
        Ok(audio) => (StatusCode::OK, Json(serde_json::json!({ "audio": audio }))).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": e })),
        )
            .into_response(),
    }
}

#[derive(Deserialize, Default)]
struct TestAudioReq {
    chime: Option<String>,
    volume_pct: Option<u8>,
}

async fn test_audio_chime(
    State(state): State<AppState>,
    body: Option<Json<TestAudioReq>>,
) -> impl IntoResponse {
    let req = body.map(|b| b.0).unwrap_or_default();
    let (cfg, sounds_dir) = {
        let g = state.inner.read().await;
        (
            g.config.audio.clone(),
            crate::audio::sounds_dir_for(&g.config.state_path),
        )
    };
    let Some(mac) = cfg.bt_speaker_mac else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "No Bluetooth speaker configured yet" })),
        )
            .into_response();
    };
    let chime = req.chime.unwrap_or(cfg.chime);
    let volume = req.volume_pct.unwrap_or(cfg.volume_pct);
    state
        .audio
        .play_test(mac, chime, volume, Some(sounds_dir));
    (StatusCode::ACCEPTED, Json(serde_json::json!({ "playing": true }))).into_response()
}

async fn stop_audio_chime(State(state): State<AppState>) -> impl IntoResponse {
    state.audio.stop();
    (StatusCode::OK, Json(serde_json::json!({ "playing": false }))).into_response()
}

async fn upload_audio_track(
    State(state): State<AppState>,
    Path(name): Path<String>,
    body: Bytes,
) -> impl IntoResponse {
    let dir = state.sounds_dir().await;
    match crate::audio::save_custom_track(&dir, &name, &body) {
        Ok(saved) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "track": saved,
                "tracks": crate::audio::list_custom_tracks(&dir),
            })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": e })),
        )
            .into_response(),
    }
}

async fn delete_audio_track(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> impl IntoResponse {
    let dir = state.sounds_dir().await;
    match crate::audio::delete_custom_track(&dir, &name) {
        Ok(()) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "tracks": crate::audio::list_custom_tracks(&dir),
            })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": e })),
        )
            .into_response(),
    }
}
