use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc, Weekday};
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("TOML parse error: {0}")]
    TomlDe(#[from] toml::de::Error),
    #[error("TOML serialize error: {0}")]
    TomlSer(#[from] toml::ser::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    Left,
    Right,
}

impl Side {
    pub fn as_str(self) -> &'static str {
        match self {
            Side::Left => "left",
            Side::Right => "right",
        }
    }

    pub fn wire_byte(self) -> u8 {
        match self {
            Side::Left => 0x00,
            Side::Right => 0x01,
        }
    }

    pub fn from_wire(b: u8) -> Option<Self> {
        match b {
            0x00 => Some(Side::Left),
            0x01 => Some(Side::Right),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PodModel {
    Pod3,
    #[default]
    Pod4,
    Pod5,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TempUnit {
    #[default]
    Fahrenheit,
    Celsius,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AlarmPattern {
    Single,
    #[default]
    Double,
}

impl AlarmPattern {
    pub fn wire_byte(self) -> u8 {
        match self {
            AlarmPattern::Single => 0,
            AlarmPattern::Double => 1,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LedMode {
    #[default]
    Off,
    Manual,
    Status,
    Startup,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HardwareConfig {
    #[serde(default = "default_frozen_port")]
    pub frozen_port: String,
    #[serde(default = "default_sensor_port")]
    pub sensor_port: String,
    #[serde(default = "default_i2c_led_bus")]
    pub i2c_led_bus: String,
    #[serde(default = "default_frozen_baud")]
    pub frozen_baud: u32,
    #[serde(default = "default_sensor_baud")]
    pub sensor_baud: u32,
    #[serde(default = "default_piezo_freq")]
    pub piezo_freq_hz: u32,
    #[serde(default = "default_piezo_gain")]
    pub piezo_gain: u16,
}

fn default_frozen_port() -> String {
    "/dev/ttyS1".into()
}
fn default_sensor_port() -> String {
    "/dev/ttyS2".into()
}
fn default_i2c_led_bus() -> String {
    "/dev/i2c-1".into()
}
fn default_frozen_baud() -> u32 {
    38_400
}
fn default_sensor_baud() -> u32 {
    921_600
}
fn default_piezo_freq() -> u32 {
    500
}
fn default_piezo_gain() -> u16 {
    400
}

impl Default for HardwareConfig {
    fn default() -> Self {
        Self {
            frozen_port: default_frozen_port(),
            sensor_port: default_sensor_port(),
            i2c_led_bus: default_i2c_led_bus(),
            frozen_baud: default_frozen_baud(),
            sensor_baud: default_sensor_baud(),
            piezo_freq_hz: default_piezo_freq(),
            piezo_gain: default_piezo_gain(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LedConfig {
    #[serde(default)]
    pub mode: LedMode,
    #[serde(default = "default_led_color")]
    pub color: [u8; 3],
    #[serde(default = "default_led_brightness")]
    pub brightness: u8,
}

fn default_led_color() -> [u8; 3] {
    [0, 180, 216]
}
fn default_led_brightness() -> u8 {
    24
}

impl Default for LedConfig {
    fn default() -> Self {
        Self {
            mode: LedMode::Off,
            color: default_led_color(),
            brightness: default_led_brightness(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrimeConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_prime_time")]
    pub time: String,
}

fn default_true() -> bool {
    true
}
fn default_prime_time() -> String {
    "14:00".into()
}

impl Default for PrimeConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            time: default_prime_time(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MqttConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_mqtt_host")]
    pub host: String,
    #[serde(default = "default_mqtt_port")]
    pub port: u16,
    #[serde(default = "default_discovery_prefix")]
    pub discovery_prefix: String,
    #[serde(default = "default_topic_prefix")]
    pub topic_prefix: String,
    #[serde(default = "default_device_id")]
    pub device_id: String,
    #[serde(default = "default_device_name")]
    pub device_name: String,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default)]
    pub password_file: Option<PathBuf>,
}

fn default_mqtt_host() -> String {
    "127.0.0.1".into()
}
fn default_mqtt_port() -> u16 {
    1883
}
fn default_discovery_prefix() -> String {
    "homeassistant".into()
}
fn default_topic_prefix() -> String {
    "nocturne/pod4".into()
}
fn default_device_id() -> String {
    "nocturne_pod4".into()
}
fn default_device_name() -> String {
    "Eight Sleep Pod 4".into()
}

impl Default for MqttConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            host: default_mqtt_host(),
            port: default_mqtt_port(),
            discovery_prefix: default_discovery_prefix(),
            topic_prefix: default_topic_prefix(),
            device_id: default_device_id(),
            device_name: default_device_name(),
            username: None,
            password: None,
            password_file: None,
        }
    }
}

impl MqttConfig {
    pub fn resolved_password(&self) -> Option<String> {
        if let Some(path) = &self.password_file {
            if let Ok(contents) = std::fs::read_to_string(path) {
                let trimmed = contents.trim().to_string();
                if !trimmed.is_empty() {
                    return Some(trimmed);
                }
            }
        }
        self.password.clone()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum TapAction {
    None,
    TempDelta { delta_f: i16 },
    DismissOrTogglePower { #[serde(default = "default_snooze")] snooze_minutes: u16 },
    TogglePower,
    DismissAlarm,
}

fn default_snooze() -> u16 {
    10
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TapBindings {
    pub double_tap: TapAction,
    pub triple_tap: TapAction,
    pub quad_tap: TapAction,
}

impl Default for TapBindings {
    fn default() -> Self {
        Self {
            double_tap: TapAction::TempDelta { delta_f: -1 },
            triple_tap: TapAction::TempDelta { delta_f: 1 },
            quad_tap: TapAction::DismissOrTogglePower { snooze_minutes: 10 },
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TempPoint {
    /// "HH:MM" in configured local timezone
    pub time: String,
    /// Target temperature in °F (55..=110)
    pub temp_f: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlarmConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_alarm_time")]
    pub time: String,
    #[serde(default = "default_alarm_intensity")]
    pub intensity: u8,
    #[serde(default)]
    pub pattern: AlarmPattern,
    #[serde(default = "default_alarm_duration")]
    pub duration_secs: u32,
    #[serde(default)]
    pub thermal_wake: bool,
    #[serde(default)]
    pub temp_f: Option<f32>,
    #[serde(default = "default_ramp_minutes")]
    pub ramp_minutes: u16,
    #[serde(default = "default_hold_minutes")]
    pub hold_minutes: u16,
    /// Number of vibration waves to fire until dismissed or bed exit (default 3, 1 = single buzz).
    #[serde(default = "default_alarm_repeat_count")]
    pub repeat_count: u8,
    /// Minutes between repeat vibration waves (default 5).
    #[serde(default = "default_alarm_repeat_interval")]
    pub repeat_interval_minutes: u16,
    /// Play a fade-in chime on the paired Bluetooth speaker when this alarm rings.
    #[serde(default)]
    pub audio_alarm: bool,
    /// Optional per-day alarm sound override (`"sunrise"`, `"marimba"`, `"gentle"`, or `"file:<name>"`).
    /// When `None`, falls back to `config.audio.chime`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_sound: Option<String>,
}

fn default_alarm_time() -> String {
    "07:30".into()
}
fn default_alarm_intensity() -> u8 {
    100
}
fn default_alarm_duration() -> u32 {
    60
}
fn default_ramp_minutes() -> u16 {
    30
}
fn default_hold_minutes() -> u16 {
    15
}
fn default_alarm_repeat_count() -> u8 {
    3
}
fn default_alarm_repeat_interval() -> u16 {
    5
}

impl Default for AlarmConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            time: default_alarm_time(),
            intensity: default_alarm_intensity(),
            pattern: AlarmPattern::Double,
            duration_secs: default_alarm_duration(),
            thermal_wake: false,
            temp_f: Some(105.0),
            ramp_minutes: default_ramp_minutes(),
            hold_minutes: default_hold_minutes(),
            repeat_count: default_alarm_repeat_count(),
            repeat_interval_minutes: default_alarm_repeat_interval(),
            audio_alarm: false,
            audio_sound: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaySchedule {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_power_on")]
    pub power_on: String,
    #[serde(default = "default_power_off")]
    pub power_off: String,
    #[serde(default = "default_on_temp_f")]
    pub on_temp_f: f32,
    #[serde(default)]
    pub points: Vec<TempPoint>,
    #[serde(default)]
    pub alarm: AlarmConfig,
}

fn default_power_on() -> String {
    "22:00".into()
}
fn default_power_off() -> String {
    "10:00".into()
}
fn default_on_temp_f() -> f32 {
    70.0
}

impl Default for DaySchedule {
    fn default() -> Self {
        Self {
            enabled: true,
            power_on: default_power_on(),
            power_off: default_power_off(),
            on_temp_f: default_on_temp_f(),
            points: vec![
                TempPoint {
                    time: "06:30".into(),
                    temp_f: 82.0,
                },
                TempPoint {
                    time: "08:00".into(),
                    temp_f: 108.0,
                },
            ],
            alarm: AlarmConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SideOverride {
    #[serde(default)]
    pub skip_schedule_until: Option<DateTime<Utc>>,
    #[serde(default)]
    pub skip_alarm_until: Option<DateTime<Utc>>,
    #[serde(default)]
    pub alarm_time_override: Option<String>,
    #[serde(default)]
    pub alarm_override_expires: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScheduleMode {
    #[default]
    Fixed,
    Adaptive,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdaptiveConfig {
    /// Bedtime prep start time ("HH:MM" local) when pre-cool/pre-warm begins.
    #[serde(default = "default_prep_time")]
    pub prep_time: String,
    /// Max minutes to hold prep temp if nobody gets into bed (default 120m = 2h).
    #[serde(default = "default_prep_timeout_minutes")]
    pub prep_timeout_minutes: u16,
    /// Target temperature for bedtime prep, awake/onset, and light sleep (°F).
    #[serde(default = "default_entry_temp_f")]
    pub entry_temp_f: f32,
    /// Deep-sleep (slow-wave) target temperature (°F), entered automatically on calm cycles.
    #[serde(default = "default_deep_temp_f")]
    pub deep_temp_f: f32,
    /// REM / late-night target temperature (°F), entered automatically on REM cycles.
    #[serde(default = "default_late_temp_f")]
    pub late_temp_f: f32,
    /// Morning auto-off: turn off after this many minutes of empty bed once past min_sleep_minutes.
    #[serde(default = "default_empty_off_minutes")]
    pub empty_off_minutes: u16,
    /// Minimum minutes since bed entry before morning auto-off activates (default 180m = 3h).
    #[serde(default = "default_min_sleep_minutes")]
    pub min_sleep_minutes: u16,
    /// Bounded +/- 2 °F ambient room temperature/humidity compensation.
    #[serde(default = "default_true")]
    pub ambient_comp: bool,
    /// Bounded +/- 2 °F restlessness nudge toward neutral (rate-limited 0.5 °F / 15m).
    #[serde(default = "default_true")]
    pub restlessness_guard: bool,
}

fn default_prep_time() -> String {
    "22:00".into()
}
fn default_prep_timeout_minutes() -> u16 {
    120
}
fn default_entry_temp_f() -> f32 {
    70.0
}
fn default_deep_temp_f() -> f32 {
    67.0
}
fn default_late_temp_f() -> f32 {
    73.0
}
fn default_empty_off_minutes() -> u16 {
    20
}
fn default_min_sleep_minutes() -> u16 {
    180
}

impl Default for AdaptiveConfig {
    fn default() -> Self {
        Self {
            prep_time: default_prep_time(),
            prep_timeout_minutes: default_prep_timeout_minutes(),
            entry_temp_f: default_entry_temp_f(),
            deep_temp_f: default_deep_temp_f(),
            late_temp_f: default_late_temp_f(),
            empty_off_minutes: default_empty_off_minutes(),
            min_sleep_minutes: default_min_sleep_minutes(),
            ambient_comp: true,
            restlessness_guard: true,
        }
    }
}

impl AdaptiveConfig {
    pub fn clamp_in_place(&mut self) {
        self.entry_temp_f = self.entry_temp_f.clamp(55.0, 110.0);
        self.deep_temp_f = self.deep_temp_f.clamp(55.0, 110.0);
        self.late_temp_f = self.late_temp_f.clamp(55.0, 110.0);
        self.prep_timeout_minutes = self.prep_timeout_minutes.clamp(15, 360);
        self.empty_off_minutes = self.empty_off_minutes.clamp(5, 120);
        self.min_sleep_minutes = self.min_sleep_minutes.clamp(30, 480);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SideConfig {
    pub name: String,
    #[serde(default)]
    pub away: bool,
    #[serde(default = "default_true")]
    pub tap_feedback: bool,
    #[serde(default)]
    pub schedule_mode: ScheduleMode,
    #[serde(default)]
    pub adaptive: AdaptiveConfig,
    #[serde(default)]
    pub taps: TapBindings,
    #[serde(default)]
    pub schedules: BTreeMap<String, DaySchedule>,
    #[serde(default)]
    pub overrides: SideOverride,
}

impl SideConfig {
    pub fn schedule_for(&self, weekday: Weekday) -> Option<&DaySchedule> {
        let key = weekday_key(weekday);
        self.schedules.get(key)
    }
}

pub fn weekday_key(w: Weekday) -> &'static str {
    match w {
        Weekday::Mon => "monday",
        Weekday::Tue => "tuesday",
        Weekday::Wed => "wednesday",
        Weekday::Thu => "thursday",
        Weekday::Fri => "friday",
        Weekday::Sat => "saturday",
        Weekday::Sun => "sunday",
    }
}

pub const WEEKDAY_KEYS: [&str; 7] = [
    "monday",
    "tuesday",
    "wednesday",
    "thursday",
    "friday",
    "saturday",
    "sunday",
];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct AudioConfig {
    pub bt_speaker_mac: Option<String>,
    pub bt_speaker_name: Option<String>,
    pub volume_pct: u8,
    /// Built-in chime voice: `"sunrise"`, `"marimba"`, or `"gentle"`.
    pub chime: String,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            bt_speaker_mac: None,
            bt_speaker_name: None,
            volume_pct: 60,
            chime: "sunrise".into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub pod_model: PodModel,
    #[serde(default = "default_timezone")]
    pub timezone: String,
    #[serde(default)]
    pub temperature_unit: TempUnit,
    #[serde(default = "default_http_listen")]
    pub http_listen: String,
    #[serde(default = "default_state_path")]
    pub state_path: PathBuf,
    #[serde(default)]
    pub hardware: HardwareConfig,
    #[serde(default)]
    pub led: LedConfig,
    #[serde(default)]
    pub prime: PrimeConfig,
    #[serde(default)]
    pub mqtt: MqttConfig,
    #[serde(default)]
    pub audio: AudioConfig,
    pub left: SideConfig,
    pub right: SideConfig,
}

fn default_timezone() -> String {
    "America/Los_Angeles".into()
}
fn default_http_listen() -> String {
    "0.0.0.0:3000".into()
}
fn default_state_path() -> PathBuf {
    PathBuf::from("./state.local.json")
}

impl Default for Config {
    fn default() -> Self {
        let mut left_sched = BTreeMap::new();
        let mut right_sched = BTreeMap::new();
        for &day in &WEEKDAY_KEYS {
            let is_sat = day == "saturday";
            left_sched.insert(
                day.to_string(),
                DaySchedule {
                    enabled: true,
                    power_on: "22:00".into(),
                    power_off: "10:30".into(),
                    on_temp_f: 69.0,
                    points: vec![
                        TempPoint {
                            time: "06:00".into(),
                            temp_f: 85.0,
                        },
                        TempPoint {
                            time: if is_sat { "08:30" } else { "07:30" }.into(),
                            temp_f: 109.0,
                        },
                    ],
                    alarm: AlarmConfig {
                        enabled: true,
                        time: if is_sat { "08:30" } else { "07:30" }.into(),
                        intensity: 100,
                        pattern: AlarmPattern::Double,
                        duration_secs: 60,
                        thermal_wake: false,
                        temp_f: Some(108.0),
                        ramp_minutes: default_ramp_minutes(),
                        hold_minutes: default_hold_minutes(),
                        repeat_count: default_alarm_repeat_count(),
                        repeat_interval_minutes: default_alarm_repeat_interval(),
                        audio_alarm: false,
                        audio_sound: None,
                    },
                },
            );
            right_sched.insert(
                day.to_string(),
                DaySchedule {
                    enabled: true,
                    power_on: "22:00".into(),
                    power_off: "10:00".into(),
                    on_temp_f: 70.0,
                    points: vec![
                        TempPoint {
                            time: "06:30".into(),
                            temp_f: 80.0,
                        },
                        TempPoint {
                            time: if is_sat { "09:00" } else { "08:00" }.into(),
                            temp_f: 110.0,
                        },
                    ],
                    alarm: AlarmConfig {
                        enabled: true,
                        time: if is_sat { "09:00" } else { "08:00" }.into(),
                        intensity: 100,
                        pattern: AlarmPattern::Double,
                        duration_secs: 60,
                        thermal_wake: false,
                        temp_f: Some(110.0),
                        ramp_minutes: default_ramp_minutes(),
                        hold_minutes: default_hold_minutes(),
                        repeat_count: default_alarm_repeat_count(),
                        repeat_interval_minutes: default_alarm_repeat_interval(),
                        audio_alarm: false,
                        audio_sound: None,
                    },
                },
            );
        }

        Self {
            pod_model: PodModel::Pod4,
            timezone: default_timezone(),
            temperature_unit: TempUnit::Fahrenheit,
            http_listen: default_http_listen(),
            state_path: default_state_path(),
            hardware: HardwareConfig::default(),
            led: LedConfig::default(),
            prime: PrimeConfig::default(),
            mqtt: MqttConfig::default(),
            audio: AudioConfig::default(),
            left: SideConfig {
                name: "Left".into(),
                away: false,
                tap_feedback: true,
                schedule_mode: ScheduleMode::Fixed,
                adaptive: AdaptiveConfig::default(),
                taps: TapBindings::default(),
                schedules: left_sched,
                overrides: SideOverride::default(),
            },
            right: SideConfig {
                name: "Right".into(),
                away: false,
                tap_feedback: true,
                schedule_mode: ScheduleMode::Fixed,
                adaptive: AdaptiveConfig::default(),
                taps: TapBindings::default(),
                schedules: right_sched,
                overrides: SideOverride::default(),
            },
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let raw = std::fs::read_to_string(path)?;
        let cfg = toml::from_str(&raw)?;
        Ok(cfg)
    }

    pub fn save_atomic(&self, path: &Path) -> Result<(), ConfigError> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let body = toml::to_string_pretty(self)?;
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, body)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    pub fn side(&self, side: Side) -> &SideConfig {
        match side {
            Side::Left => &self.left,
            Side::Right => &self.right,
        }
    }

    pub fn side_mut(&mut self, side: Side) -> &mut SideConfig {
        match side {
            Side::Left => &mut self.left,
            Side::Right => &mut self.right,
        }
    }

    pub fn tz(&self) -> chrono_tz::Tz {
        self.timezone
            .parse::<chrono_tz::Tz>()
            .unwrap_or(chrono_tz::America::Los_Angeles)
    }
}

pub fn f_to_c(f: f32) -> f32 {
    (f - 32.0) * 5.0 / 9.0
}

pub fn c_to_f(c: f32) -> f32 {
    c * 9.0 / 5.0 + 32.0
}

pub fn c_to_centi(c: f32) -> u16 {
    (c.clamp(10.0, 46.0) * 100.0).round() as u16
}

pub fn f_to_centi(f: f32) -> u16 {
    c_to_centi(f_to_c(f.clamp(55.0, 110.0)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_roundtrips_toml() {
        let cfg = Config::default();
        let encoded = toml::to_string_pretty(&cfg).unwrap();
        let decoded: Config = toml::from_str(&encoded).unwrap();
        assert_eq!(decoded.left.name, "Left");
        assert_eq!(decoded.right.name, "Right");
        assert_eq!(decoded.left.schedules.len(), 7);
    }

    #[test]
    fn temp_conversions_are_sane() {
        assert_eq!(c_to_centi(36.0), 3600);
        assert!((c_to_f(f_to_c(69.0)) - 69.0).abs() < 0.01);
        assert_eq!(f_to_centi(110.0), 4333);
    }
}
