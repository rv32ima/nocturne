//! Bluetooth A2DP audio alarm controller & pure-Rust harmonic chime synthesizer.
//!
//! Drives the Pod 4's stock BlueZ (`bluetoothctl`) + system PulseAudio (`pactl` / `paplay`)
//! stack directly so paired plug-in Bluetooth speakers can play fade-in wake chimes synced
//! with thermal & vibration alarms (with zero external audio files or extra eMMC wear).
//!
//! SPDX-License-Identifier: GPL-3.0-only

use std::f64::consts::TAU;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::Duration;

use serde::{Deserialize, Serialize};

const SAMPLE_RATE: u32 = 44_100;
const CHUNK_MS: u32 = 100;
const CHUNK_FRAMES: usize = (SAMPLE_RATE / 1000 * CHUNK_MS) as usize;
const MAX_TRACK_BYTES: usize = 40 * 1024 * 1024;
const ALLOWED_AUDIO_EXTS: &[&str] = &["flac", "mp3", "wav", "ogg", "opus", "m4a", "aac"];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BtDevice {
    pub mac: String,
    pub name: String,
    pub paired: bool,
    pub trusted: bool,
    pub connected: bool,
    pub has_audio_sink: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioStatus {
    pub playing: bool,
    pub configured_mac: Option<String>,
    pub configured_name: Option<String>,
    pub volume_pct: u8,
    pub chime: String,
    pub devices: Vec<BtDevice>,
    pub tracks: Vec<String>,
}

pub fn sounds_dir_for(state_path: &Path) -> PathBuf {
    state_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .join("sounds")
}

/// Strictly validate a custom track filename (no path traversal, audio extension required).
pub fn sanitize_track_name(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 160 {
        return Err("track filename must be 1..=160 characters".to_string());
    }
    if trimmed.contains('/') || trimmed.contains('\\') || trimmed.contains("..") || trimmed.starts_with('.') {
        return Err("invalid track filename".to_string());
    }
    let ext = Path::new(trimmed)
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    if !ALLOWED_AUDIO_EXTS.contains(&ext.as_str()) {
        return Err(format!(
            "unsupported audio format '.{ext}' (use flac, mp3, wav, ogg, opus, m4a, or aac)"
        ));
    }
    Ok(trimmed.to_string())
}

pub fn list_custom_tracks(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<String> = entries
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| sanitize_track_name(name).is_ok())
        .collect();
    out.sort_by_key(|s| s.to_ascii_lowercase());
    out
}

pub fn save_custom_track(dir: &Path, raw_name: &str, bytes: &[u8]) -> Result<String, String> {
    let name = sanitize_track_name(raw_name)?;
    if bytes.is_empty() {
        return Err("empty audio file".to_string());
    }
    if bytes.len() > MAX_TRACK_BYTES {
        return Err(format!(
            "audio file exceeds {} MiB limit",
            MAX_TRACK_BYTES / (1024 * 1024)
        ));
    }
    std::fs::create_dir_all(dir).map_err(|e| format!("failed to create sounds dir: {e}"))?;
    let path = dir.join(&name);
    let tmp = dir.join(format!(".{name}.tmp"));
    std::fs::write(&tmp, bytes).map_err(|e| format!("failed to write track: {e}"))?;
    std::fs::rename(&tmp, &path).map_err(|e| format!("failed to save track: {e}"))?;
    Ok(name)
}

pub fn delete_custom_track(dir: &Path, raw_name: &str) -> Result<(), String> {
    let name = sanitize_track_name(raw_name)?;
    let path = dir.join(&name);
    if path.exists() {
        std::fs::remove_file(&path).map_err(|e| format!("failed to delete track: {e}"))?;
    }
    Ok(())
}

/// Validate strict `AA:BB:CC:DD:EE:FF` Bluetooth MAC format before passing to CLI tools.
pub fn is_valid_mac(mac: &str) -> bool {
    let bytes = mac.as_bytes();
    if bytes.len() != 17 {
        return false;
    }
    for (i, &b) in bytes.iter().enumerate() {
        if i % 3 == 2 {
            if b != b':' {
                return false;
            }
        } else if !b.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

/// Normalize a valid Bluetooth MAC to uppercase `AA:BB:CC:DD:EE:FF`.
pub fn normalize_mac(mac: &str) -> Result<String, String> {
    let trimmed = mac.trim().to_ascii_uppercase();
    if !is_valid_mac(&trimmed) {
        return Err(format!("invalid Bluetooth MAC address: {mac}"));
    }
    Ok(trimmed)
}

/// Convert `34:19:4D:4A:EE:7A` into its expected PulseAudio BlueZ sink prefix `bluez_sink.34_19_4D_4A_EE_7A`.
pub fn mac_to_sink_prefix(mac: &str) -> String {
    format!("bluez_sink.{}", mac.trim().to_ascii_uppercase().replace(':', "_"))
}

fn parse_device_list(stdout: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix("Device ") else {
            continue;
        };
        let mut parts = rest.splitn(2, ' ');
        let Some(mac) = parts.next() else {
            continue;
        };
        if !is_valid_mac(mac) {
            continue;
        }
        let name = parts.next().unwrap_or(mac).trim().to_string();
        out.push((mac.to_ascii_uppercase(), name));
    }
    out
}

fn is_anonymous_mac_name(mac: &str, name: &str) -> bool {
    let norm = name.trim().to_ascii_uppercase().replace('-', ":");
    norm == mac.to_ascii_uppercase()
}

async fn run_cmd_stdout(bin: &str, args: &[&str], timeout_secs: u64) -> Result<String, String> {
    let bin_s = bin.to_string();
    let args_s: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
    let fut = tokio::task::spawn_blocking(move || {
        Command::new(&bin_s)
            .args(&args_s)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
    });
    let out = tokio::time::timeout(Duration::from_secs(timeout_secs), fut)
        .await
        .map_err(|_| format!("{bin} timed out after {timeout_secs}s"))?
        .map_err(|e| format!("failed to join {bin}: {e}"))?
        .map_err(|e| format!("failed to run {bin}: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    if !out.status.success() && stdout.trim().is_empty() {
        return Err(format!(
            "{bin} exited with {}: {}",
            out.status,
            stderr.trim()
        ));
    }
    Ok(stdout)
}

async fn list_pulse_sinks() -> Vec<String> {
    let Ok(out) = run_cmd_stdout("pactl", &["list", "sinks", "short"], 5).await else {
        return Vec::new();
    };
    out.lines()
        .filter_map(|line| line.split_whitespace().nth(1).map(|s| s.to_string()))
        .collect()
}

fn find_sink_for_mac<'a>(sinks: &'a [String], mac: &str) -> Option<&'a str> {
    let prefix = mac_to_sink_prefix(mac);
    sinks
        .iter()
        .find(|s| s.starts_with(&prefix))
        .map(|s| s.as_str())
}

/// True if `bluetoothctl info <mac>` advertises classic audio capability (A2DP sink UUID,
/// `Icon: audio-*`, or BR/EDR Class of Device with Audio/Video major class or Audio/Rendering bits).
/// Filters out random BLE-only sensors (Aranet4, Govee lights, etc.) during speaker discovery.
fn is_audio_candidate_info(info: &str) -> bool {
    for line in info.lines() {
        let t = line.trim();
        if let Some(icon) = t.strip_prefix("Icon:") {
            if icon.trim().starts_with("audio-") {
                return true;
            }
        } else if t.starts_with("UUID:") {
            let lower = t.to_ascii_lowercase();
            if lower.contains("0000110b-") || lower.contains("audio sink") {
                return true;
            }
        } else if let Some(raw) = t.strip_prefix("Class:") {
            let hex = raw.trim().trim_start_matches("0x").trim_start_matches("0X");
            if let Ok(cod) = u32::from_str_radix(hex, 16) {
                let major_device = (cod >> 8) & 0x1f;
                let has_audio_service = (cod & 0x20_0000) != 0; // Bit 21: Audio
                if major_device == 0x04 || has_audio_service {
                    return true;
                }
            }
        }
    }
    false
}

async fn inspect_bt_device_with_info(
    mac: &str,
    fallback_name: &str,
    sinks: &[String],
) -> (BtDevice, bool) {
    let info = run_cmd_stdout("bluetoothctl", &["info", mac], 4)
        .await
        .unwrap_or_default();
    let audio_candidate = is_audio_candidate_info(&info);
    let mut name = fallback_name.to_string();
    let mut paired = false;
    let mut trusted = false;
    let mut connected = false;
    for line in info.lines() {
        let t = line.trim();
        if let Some(v) = t.strip_prefix("Name:") {
            let v = v.trim();
            if !v.is_empty() {
                name = v.to_string();
            }
        } else if let Some(v) = t.strip_prefix("Alias:") {
            let v = v.trim();
            if name == fallback_name && !v.is_empty() {
                name = v.to_string();
            }
        } else if t == "Paired: yes" {
            paired = true;
        } else if t == "Trusted: yes" {
            trusted = true;
        } else if t == "Connected: yes" {
            connected = true;
        }
    }
    (
        BtDevice {
            mac: mac.to_string(),
            name,
            paired,
            trusted,
            connected,
            has_audio_sink: find_sink_for_mac(sinks, mac).is_some(),
        },
        audio_candidate,
    )
}

async fn inspect_bt_device(mac: &str, fallback_name: &str, sinks: &[String]) -> BtDevice {
    inspect_bt_device_with_info(mac, fallback_name, sinks).await.0
}

/// List all paired Bluetooth devices with live connection & PulseAudio A2DP sink status.
pub async fn list_paired_devices() -> Vec<BtDevice> {
    let sinks = list_pulse_sinks().await;
    let Ok(stdout) = run_cmd_stdout("bluetoothctl", &["paired-devices"], 5).await else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (mac, name) in parse_device_list(&stdout) {
        out.push(inspect_bt_device(&mac, &name, &sinks).await);
    }
    out
}

/// Run a bounded Bluetooth discovery scan (`secs` seconds) and return named + paired devices.
pub async fn scan_bt_devices(secs: u64) -> Result<Vec<BtDevice>, String> {
    let secs = secs.clamp(3, 15);
    let _ = run_cmd_stdout(
        "bluetoothctl",
        &["--timeout", &secs.to_string(), "scan", "on"],
        secs + 5,
    )
    .await;
    let sinks = list_pulse_sinks().await;
    let stdout = run_cmd_stdout("bluetoothctl", &["devices"], 5).await?;
    let mut out = Vec::new();
    for (mac, name) in parse_device_list(&stdout) {
        let (dev, audio_candidate) = inspect_bt_device_with_info(&mac, &name, &sinks).await;
        if dev.paired
            || dev.connected
            || (audio_candidate && !is_anonymous_mac_name(&dev.mac, &dev.name))
        {
            out.push(dev);
        }
    }
    // Sort paired/connected speakers first, then alphabetically by name.
    out.sort_by(|a, b| {
        b.has_audio_sink
            .cmp(&a.has_audio_sink)
            .then_with(|| b.connected.cmp(&a.connected))
            .then_with(|| b.paired.cmp(&a.paired))
            .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
    });
    Ok(out)
}

/// Pair (using NoInputNoOutput SSP), trust, connect, and wait for the PulseAudio A2DP sink.
pub async fn pair_and_connect(mac: &str) -> Result<BtDevice, String> {
    let mac = normalize_mac(mac)?;
    let sinks = list_pulse_sinks().await;
    let before = inspect_bt_device(&mac, &mac, &sinks).await;
    if !before.paired {
        let _ = run_cmd_stdout(
            "bluetoothctl",
            &["--agent", "NoInputNoOutput", "pair", &mac],
            20,
        )
        .await?;
    }
    let _ = run_cmd_stdout("bluetoothctl", &["trust", &mac], 8).await;
    let _ = ensure_connected_sink(&mac).await?;
    let sinks = list_pulse_sinks().await;
    Ok(inspect_bt_device(&mac, &before.name, &sinks).await)
}

/// Ensure the configured Bluetooth speaker is connected and return its PulseAudio sink name.
pub async fn ensure_connected_sink(mac: &str) -> Result<String, String> {
    let mac = normalize_mac(mac)?;
    let sinks = list_pulse_sinks().await;
    if let Some(sink) = find_sink_for_mac(&sinks, &mac) {
        return Ok(sink.to_string());
    }
    let _ = run_cmd_stdout("bluetoothctl", &["connect", &mac], 12).await?;
    for _ in 0..12 {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let sinks = list_pulse_sinks().await;
        if let Some(sink) = find_sink_for_mac(&sinks, &mac) {
            return Ok(sink.to_string());
        }
    }
    Err(format!(
        "connected to {mac} but no PulseAudio A2DP sink appeared"
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChimeKind {
    Sunrise,
    Marimba,
    Gentle,
}

impl ChimeKind {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "marimba" => Self::Marimba,
            "gentle" => Self::Gentle,
            _ => Self::Sunrise,
        }
    }
}

/// Synthesize a 100ms stereo `s16le` PCM chunk of the requested chime at `start_frame`.
pub fn render_chime_chunk(
    kind: ChimeKind,
    start_frame: u64,
    num_frames: usize,
    volume_pct: u8,
    fade_in_secs: f64,
    out: &mut Vec<u8>,
) {
    out.clear();
    out.reserve(num_frames * 4);
    let vol = f64::from(volume_pct.clamp(1, 100)) / 100.0;
    // Keep peak headroom clean (~0.36 max linear) so bedside speakers never clip harshly.
    let gain = vol * 0.36;
    let (period, notes, attack, decay, overtone_mix): (f64, &[(f64, f64)], f64, f64, f64) =
        match kind {
            ChimeKind::Sunrise => (
                4.5,
                &[
                    (0.00, 261.63), // C4
                    (0.35, 329.63), // E4
                    (0.70, 392.00), // G4
                    (1.05, 493.88), // B4
                    (1.40, 587.33), // D5
                ],
                45.0,
                1.9,
                0.22,
            ),
            ChimeKind::Marimba => (
                3.4,
                &[
                    (0.00, 349.23), // F4
                    (0.24, 440.00), // A4
                    (0.48, 523.25), // C5
                    (0.72, 659.25), // E5
                    (1.02, 523.25), // C5
                    (1.26, 440.00), // A4
                ],
                85.0,
                3.4,
                0.15,
            ),
            ChimeKind::Gentle => (
                5.5,
                &[
                    (0.00, 220.00), // A3
                    (0.60, 329.63), // E4
                    (1.20, 440.00), // A4
                ],
                12.0,
                1.1,
                0.12,
            ),
        };

    let sr = f64::from(SAMPLE_RATE);
    for i in 0..num_frames {
        let t_total = (start_frame + i as u64) as f64 / sr;
        let fade = if fade_in_secs <= 0.05 {
            1.0
        } else {
            (t_total / fade_in_secs).clamp(0.0, 1.0)
        };
        let t_loop = t_total % period;
        let mut v = 0.0;
        for &(t0, freq) in notes {
            let dt = t_loop - t0;
            if dt >= 0.0 {
                let env = (1.0 - (-dt * attack).exp()) * (-dt * decay).exp();
                v += env
                    * ((1.0 - overtone_mix) * (TAU * freq * dt).sin()
                        + overtone_mix * (TAU * freq * 2.0 * dt).sin());
            }
        }
        let sample = (v * gain * fade * 32767.0).clamp(-32767.0, 32767.0) as i16;
        let bytes = sample.to_le_bytes();
        out.extend_from_slice(&bytes);
        out.extend_from_slice(&bytes);
    }
}

struct ActivePlayback {
    stop: Arc<AtomicBool>,
}

/// Thread-safe handle managing active Bluetooth alarm playback.
#[derive(Default)]
pub struct AudioAlarmController {
    active: Mutex<Option<ActivePlayback>>,
    playing: Arc<AtomicBool>,
}

impl AudioAlarmController {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn is_playing(&self) -> bool {
        self.playing.load(Ordering::Relaxed)
    }

    /// Immediately stop any active chime playback (called on alarm dismiss, cover tap, or bed exit).
    pub fn stop(&self) {
        if let Ok(mut g) = self.active.lock() {
            if let Some(act) = g.take() {
                act.stop.store(true, Ordering::Relaxed);
            }
        }
        self.playing.store(false, Ordering::Relaxed);
    }

    /// Fire-and-forget pre-connect ~60s before `alarm.time` so the speaker wakes in time.
    pub fn preconnect(&self, mac: String) {
        tokio::spawn(async move {
            match ensure_connected_sink(&mac).await {
                Ok(sink) => tracing::info!(mac = %mac, sink = %sink, "Bluetooth speaker pre-connected for alarm"),
                Err(e) => tracing::warn!(mac = %mac, err = %e, "Bluetooth speaker pre-connect failed (will fall back to vibration/thermal)"),
            }
        });
    }

    /// Play a short preview chime/track (8s for custom files, 4s for built-in chimes).
    pub fn play_test(
        &self,
        mac: String,
        sound: String,
        volume_pct: u8,
        sounds_dir: Option<PathBuf>,
    ) {
        let dur = if sound.starts_with("file:") { 8 } else { 4 };
        self.start_playback(mac, sound, volume_pct, dur, 0.25, sounds_dir);
    }

    /// Start a fade-in alarm chime or custom audio file for up to `duration_secs` (stops instantly on `stop()`).
    pub fn start_alarm(
        &self,
        mac: String,
        sound: String,
        volume_pct: u8,
        duration_secs: u32,
        sounds_dir: Option<PathBuf>,
    ) {
        let dur = duration_secs.clamp(5, 300);
        let fade = f64::from(dur.min(25));
        self.start_playback(mac, sound, volume_pct, dur, fade, sounds_dir);
    }

    fn start_playback(
        &self,
        mac: String,
        sound: String,
        volume_pct: u8,
        duration_secs: u32,
        fade_in_secs: f64,
        sounds_dir: Option<PathBuf>,
    ) {
        self.stop();
        let stop = Arc::new(AtomicBool::new(false));
        if let Ok(mut g) = self.active.lock() {
            *g = Some(ActivePlayback {
                stop: Arc::clone(&stop),
            });
        }
        let playing = Arc::clone(&self.playing);
        playing.store(true, Ordering::Relaxed);

        tokio::spawn(async move {
            let sink = match ensure_connected_sink(&mac).await {
                Ok(s) => s,
                Err(e) => {
                    tracing::warn!(mac = %mac, err = %e, "Bluetooth alarm audio unavailable");
                    playing.store(false, Ordering::Relaxed);
                    return;
                }
            };
            if stop.load(Ordering::Relaxed) {
                playing.store(false, Ordering::Relaxed);
                return;
            }

            let custom_file = sound
                .strip_prefix("file:")
                .and_then(|raw| sanitize_track_name(raw).ok())
                .and_then(|name| {
                    let p = sounds_dir.as_ref()?.join(name);
                    p.is_file().then_some(p)
                });
            if sound.starts_with("file:") && custom_file.is_none() {
                tracing::warn!(sound = %sound, "Custom audio track missing; falling back to built-in sunrise chime");
            }

            let playing_bg = Arc::clone(&playing);
            let _ = tokio::task::spawn_blocking(move || {
                let mut child = match Command::new("paplay")
                    .args([
                        "--raw",
                        "--rate=44100",
                        "--channels=2",
                        "--format=s16le",
                        &format!("--device={sink}"),
                    ])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                {
                    Ok(c) => c,
                    Err(e) => {
                        tracing::warn!(sink = %sink, err = %e, "Failed to spawn paplay");
                        playing_bg.store(false, Ordering::Relaxed);
                        return;
                    }
                };

                let Some(mut stdin) = child.stdin.take() else {
                    let _ = child.kill();
                    let _ = child.wait();
                    playing_bg.store(false, Ordering::Relaxed);
                    return;
                };

                if let Some(track_path) = custom_file {
                    let vol = f64::from(volume_pct.clamp(1, 100)) / 100.0;
                    let af = if fade_in_secs > 0.05 {
                        format!("volume={vol:.3},afade=t=in:st=0:d={fade_in_secs:.2}")
                    } else {
                        format!("volume={vol:.3}")
                    };
                    let ff = Command::new("ffmpeg")
                        .args([
                            "-hide_banner",
                            "-loglevel",
                            "error",
                            "-stream_loop",
                            "-1",
                            "-i",
                        ])
                        .arg(&track_path)
                        .args([
                            "-t",
                            &duration_secs.to_string(),
                            "-af",
                            &af,
                            "-f",
                            "s16le",
                            "-ac",
                            "2",
                            "-ar",
                            "44100",
                            "pipe:1",
                        ])
                        .stdin(Stdio::null())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::null())
                        .spawn();
                    match ff {
                        Ok(mut ff_child) => {
                            if let Some(mut ff_out) = ff_child.stdout.take() {
                                let mut buf = [0u8; CHUNK_FRAMES * 4];
                                loop {
                                    if stop.load(Ordering::Relaxed) {
                                        break;
                                    }
                                    match ff_out.read(&mut buf) {
                                        Ok(0) => break,
                                        Ok(n) => {
                                            if stdin.write_all(&buf[..n]).is_err() {
                                                break;
                                            }
                                        }
                                        Err(_) => break,
                                    }
                                }
                            }
                            let _ = ff_child.kill();
                            let _ = ff_child.wait();
                        }
                        Err(e) => {
                            tracing::warn!(path = %track_path.display(), err = %e, "Failed to spawn ffmpeg");
                        }
                    }
                } else {
                    let kind = ChimeKind::parse(&sound);
                    let total_frames = u64::from(duration_secs) * u64::from(SAMPLE_RATE);
                    let mut frame: u64 = 0;
                    let mut pcm = Vec::with_capacity(CHUNK_FRAMES * 4);

                    while frame < total_frames {
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                        let n = ((total_frames - frame) as usize).min(CHUNK_FRAMES);
                        render_chime_chunk(kind, frame, n, volume_pct, fade_in_secs, &mut pcm);
                        if stdin.write_all(&pcm).is_err() {
                            break;
                        }
                        frame += n as u64;
                    }
                }

                drop(stdin);
                if stop.load(Ordering::Relaxed) {
                    let _ = child.kill();
                }
                let _ = child.wait();
                playing_bg.store(false, Ordering::Relaxed);
            })
            .await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mac_validation_and_sink_prefix() {
        assert!(is_valid_mac("34:19:4D:4A:EE:7A"));
        assert!(is_valid_mac("aa:bb:cc:dd:ee:ff"));
        assert!(!is_valid_mac("34:19:4D:4A:EE"));
        assert!(!is_valid_mac("34:19:4D:4A:EE:7A; rm -rf /"));
        assert_eq!(
            mac_to_sink_prefix("34:19:4d:4a:ee:7a"),
            "bluez_sink.34_19_4D_4A_EE_7A"
        );
    }

    #[test]
    fn chime_synthesizer_produces_bounded_nonzero_stereo_pcm() {
        for kind in [ChimeKind::Sunrise, ChimeKind::Marimba, ChimeKind::Gentle] {
            let mut buf = Vec::new();
            render_chime_chunk(kind, 2000, CHUNK_FRAMES, 70, 0.1, &mut buf);
            assert_eq!(buf.len(), CHUNK_FRAMES * 4);
            let mut max_abs = 0i32;
            for pair in buf.chunks_exact(4) {
                let l = i16::from_le_bytes([pair[0], pair[1]]);
                let r = i16::from_le_bytes([pair[2], pair[3]]);
                assert_eq!(l, r);
                max_abs = max_abs.max(i32::from(l).abs());
            }
            assert!(max_abs > 500, "chime {:?} should be audible, max={max_abs}", kind);
            assert!(max_abs <= 32767);
        }
    }

    #[test]
    fn track_filename_validation_blocks_traversal_and_non_audio() {
        assert_eq!(sanitize_track_name("morning.flac").unwrap(), "morning.flac");
        assert_eq!(sanitize_track_name("01 - Song.MP3").unwrap(), "01 - Song.MP3");
        assert!(sanitize_track_name("../etc/passwd.flac").is_err());
        assert!(sanitize_track_name("sub/dir.mp3").is_err());
        assert!(sanitize_track_name(".hidden.wav").is_err());
        assert!(sanitize_track_name("evil.sh").is_err());
    }

    #[test]
    fn audio_candidate_filter_keeps_speakers_and_drops_ble_sensors() {
        let eris = "\
Device 23:C8:70:43:09:9F (public)
\tName: Eris Accent BT
\tClass: 0x00240404
\tIcon: audio-headset
\tUUID: Audio Sink                (0000110b-0000-1000-8000-00805f9b34fb)
";
        let unpaired_speaker_cod_only = "\
Device 11:22:33:44:55:66 (public)
\tName: Studio Speaker
\tClass: 0x00240414
";
        let aranet = "\
Device F9:B2:AA:C3:95:74 (random)
\tName: Aranet4 07AA2
\tPaired: no
\tManufacturerData Key: 0x0702
";
        let keyboard = "\
Device AA:BB:CC:DD:EE:FF (public)
\tName: Keychron K2
\tClass: 0x00002540
\tIcon: input-keyboard
";
        assert!(is_audio_candidate_info(eris));
        assert!(is_audio_candidate_info(unpaired_speaker_cod_only));
        assert!(!is_audio_candidate_info(aranet));
        assert!(!is_audio_candidate_info(keyboard));
    }
}
