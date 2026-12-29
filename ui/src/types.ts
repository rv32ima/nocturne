export type Side = "left" | "right";
export type TempUnit = "fahrenheit" | "celsius";
export type ScheduleMode = "fixed" | "adaptive";
export type AlarmPattern = "single" | "double";
export type ViewId = "bedside" | "schedules" | "nights" | "hardware";

export const DAYS = [
  "monday",
  "tuesday",
  "wednesday",
  "thursday",
  "friday",
  "saturday",
  "sunday",
] as const;

export type DayKey = (typeof DAYS)[number];

export const DAY_SHORT: Record<DayKey, string> = {
  monday: "Mon",
  tuesday: "Tue",
  wednesday: "Wed",
  thursday: "Thu",
  friday: "Fri",
  saturday: "Sat",
  sunday: "Sun",
};

export interface TempPoint {
  time: string;
  temp_f: number;
}

export interface AlarmConfig {
  enabled: boolean;
  time: string;
  intensity: number;
  pattern: AlarmPattern;
  duration_secs: number;
  thermal_wake: boolean;
  temp_f?: number | null;
  ramp_minutes: number;
  hold_minutes: number;
  repeat_count: number;
  repeat_interval_minutes: number;
  audio_alarm?: boolean;
  audio_sound?: string | null;
}

export interface DaySchedule {
  enabled: boolean;
  power_on: string;
  power_off: string;
  on_temp_f: number;
  points: TempPoint[];
  alarm: AlarmConfig;
}

export interface AdaptiveConfig {
  prep_time: string;
  prep_timeout_minutes: number;
  entry_temp_f: number;
  deep_temp_f: number;
  late_temp_f: number;
  empty_off_minutes: number;
  min_sleep_minutes: number;
  ambient_comp: boolean;
  restlessness_guard: boolean;
}

export type TapAction =
  | { action: "none" }
  | { action: "temp_delta"; delta_f: number }
  | { action: "dismiss_or_toggle_power"; snooze_minutes?: number }
  | { action: "toggle_power" }
  | { action: "dismiss_alarm" };

export interface TapBindings {
  double_tap: TapAction;
  triple_tap: TapAction;
  quad_tap: TapAction;
}

export interface SideOverride {
  skip_schedule_until?: string | null;
  skip_alarm_until?: string | null;
  alarm_time_override?: string | null;
  alarm_override_expires?: string | null;
}

export interface SideConfig {
  name: string;
  away: boolean;
  tap_feedback: boolean;
  schedule_mode: ScheduleMode;
  adaptive: AdaptiveConfig;
  taps: TapBindings;
  schedules: Record<DayKey, DaySchedule>;
  overrides: SideOverride;
}

export interface PrimeConfig {
  enabled: boolean;
  time: string;
}

export interface AudioConfig {
  bt_speaker_mac?: string | null;
  bt_speaker_name?: string | null;
  volume_pct: number;
  chime: string;
}

export interface BtDevice {
  mac: string;
  name: string;
  paired: boolean;
  trusted: boolean;
  connected: boolean;
  has_audio_sink: boolean;
}

export interface AudioStatus {
  playing: boolean;
  configured_mac?: string | null;
  configured_name?: string | null;
  volume_pct: number;
  chime: string;
  devices: BtDevice[];
  tracks: string[];
}

export interface Config {
  timezone: string;
  temperature_unit: TempUnit;
  prime: PrimeConfig;
  audio?: AudioConfig;
  left: SideConfig;
  right: SideConfig;
}

export interface ExternalNudge {
  offset_f: number;
  stage?: string | null;
  confidence?: number | null;
  reason?: string | null;
  expires_at: string;
}

export interface SideRuntime {
  is_on: boolean;
  target_temp_f: number;
  current_temp_f?: number | null;
  current_temp_c?: number | null;
  supply_temp_c?: number | null;
  return_temp_c?: number | null;
  wire_target_f?: number | null;
  heatsink_yielding?: boolean;
  present: boolean;
  heart_rate_bpm?: number | null;
  hrv_rmssd_ms?: number | null;
  breathing_rate_rpm?: number | null;
  motion_index?: number | null;
  restlessness_5m?: number | null;
  alarm_ringing: boolean;
  thermal_wake_active: boolean;
  thermal_wake_phase?: string | null;
  adaptive_phase?: string | null;
  adaptive_reason?: string | null;
  bed_entry_at?: string | null;
  external_nudge?: ExternalNudge | null;
}

export interface CapWaterSnapshot {
  raw: number;
  calibrated: boolean;
  empty?: number | null;
  full?: number | null;
  updated_at?: string | null;
}

export interface CondensationSnapshot {
  temp_c: number;
  humidity_pct: number;
  dew_point_c: number;
}

export interface AmbientSnapshot {
  temp_c: number;
  temp_f: number;
  humidity_pct: number;
}

export interface HardwareTelemetry {
  frozen_link: boolean;
  sensor_link: boolean;
  mqtt_connected: boolean;
  heatsink_c?: number | null;
  raw_temps_c?: [number, number, number, number] | null;
  water_tank_present?: boolean | null;
  capwater?: CapWaterSnapshot | null;
  condensation?: CondensationSnapshot | null;
  ambient?: AmbientSnapshot | null;
  top_fan_rpm?: number | null;
  bottom_fan_rpm?: number | null;
  solenoid_amps?: number | null;
  priming: boolean;
  cap_zones: number[];
  cap_calibrating: boolean;
  piezo_ptp: [number, number];
  led_enabled: boolean;
  led_rgb: [number, number, number];
  led_brightness: number;
}

export interface BenchmarkSample {
  t_s: number;
  phase: string;
  l_f?: number | null;
  r_f?: number | null;
  hs_c?: number | null;
  fan_rpm?: number | null;
}

export interface BenchmarkResult {
  started_at: string;
  finished_at: string;
  status: string;
  heat_secs: number;
  cool_secs: number;
  ambient_f?: number | null;
  peak_left_f?: number | null;
  peak_right_f?: number | null;
  min_left_f?: number | null;
  min_right_f?: number | null;
  heat_rate_left_f_per_min?: number | null;
  heat_rate_right_f_per_min?: number | null;
  cool_rate_left_f_per_min?: number | null;
  cool_rate_right_f_per_min?: number | null;
  delta_below_ambient_left_f?: number | null;
  delta_below_ambient_right_f?: number | null;
  asymmetry_f?: number | null;
  peak_heatsink_c?: number | null;
  peak_top_fan_rpm?: number | null;
  grade: string;
  notes: string[];
  samples: BenchmarkSample[];
}

export interface BenchmarkStatus {
  active: boolean;
  phase?: string | null;
  elapsed_secs: number;
  total_secs: number;
  phase_elapsed_secs: number;
  phase_total_secs: number;
  live_samples: BenchmarkSample[];
  history: BenchmarkResult[];
}

export interface McuLogEntry {
  seq?: number;
  ts: string;
  source: string;
  line: string;
}

export interface BrainNightEntry {
  date: string;
  occupied_hours: number;
  labeled_hours: number;
  labeled_epochs: number;
  piezo34_pct: number;
  stages_present: string[];
  status: string;
}

export interface BrainCvMetrics {
  n_epochs: number;
  acc_4class: number;
  macro_f1: number;
  acc_sleep_wake: number;
  coverage?: number;
}

export interface BrainModelRun {
  trained_at?: string;
  cv_mode?: string;
  nights_used: number;
  night_dates?: string[];
  param_count?: number;
  cv_metrics?: BrainCvMetrics;
  heuristic_metrics?: BrainCvMetrics;
  promoted?: boolean;
  reason?: string;
}

export interface BrainStagerStatus {
  side: Side;
  raw_dir_configured: boolean;
  raw_dir_available: boolean;
  enabled: boolean;
  auto_train: boolean;
  target_nights: number;
  scanning: boolean;
  training: boolean;
  model_loaded: boolean;
  last_scan_at?: string | null;
  last_error?: string | null;
  inventory?: {
    archive_count: number;
    label_segments: number;
    ready_count: number;
    target_nights: number;
    nights: BrainNightEntry[];
  } | null;
  active_model?: BrainModelRun | null;
  previous_model?: BrainModelRun | null;
  last_run?: BrainModelRun | null;
  live_prediction?: {
    stage: string;
    confidence: number;
    epoch_ts_ms: number;
  } | null;
}

export interface BrainHealthStatus {
  side: Side;
  connected: boolean;
  has_token: boolean;
  syncing?: boolean;
  last_sync_at?: string | null;
  last_error?: string | null;
  sleep_segments: number;
  hr_samples: number;
  activity?: {
    day_strain?: number;
    late_workout?: number;
    active_zone_mins_24h?: number;
    steps_24h?: number;
    total_workout_mins_24h?: number;
  } | null;
}

export interface BrainSideStatus {
  present?: boolean;
  last_stage?: string | null;
  last_pushed_offset?: number;
  n_explicit?: number;
  n_implicit?: number;
  n_nights?: number;
  health?: BrainHealthStatus | null;
  stager?: BrainStagerStatus | null;
}

export interface BrainStatus {
  public_url?: string;
  updated_at?: string;
  default_side?: Side;
  health?: BrainHealthStatus | null;
  stager?: BrainStagerStatus | null;
  sides?: Partial<Record<Side, BrainSideStatus>>;
}

export interface StateSnapshot {
  version: string;
  mock_mode: boolean;
  uptime_secs: number;
  server_time: string;
  config: Config;
  left: SideRuntime;
  right: SideRuntime;
  hardware: HardwareTelemetry;
  benchmark: BenchmarkStatus;
  logs: McuLogEntry[];
  log_total?: number;
  brain?: BrainStatus | null;
}

export interface SessionTracePoint {
  t: string;
  target_f: number;
  water_f?: number | null;
  phase?: string | null;
  hr_bpm?: number | null;
  br_rpm?: number | null;
  motion?: number | null;
}

export interface SleepScorePart {
  score: number;
  max: number;
  detail: string;
}

export interface SleepScore {
  total: number;
  tier: "great" | "good" | "fair";
  label: string;
  duration: SleepScorePart;
  stillness: SleepScorePart;
  stages: SleepScorePart;
  recovery: SleepScorePart;
}

export interface ThermalDiagnostic {
  kind: "warm_room" | "heatsink" | "condensation" | "headroom" | string;
  message: string;
  avg_water_f: number;
  avg_target_f: number;
  ambient_avg_f?: number | null;
  heatsink_max_c?: number | null;
  missed_pct: number;
}

export interface SleepSessionSummary {
  date: string;
  side: Side;
  name: string;
  started_at?: string;
  ended_at?: string;
  duration_minutes?: number;
  in_bed_minutes: number;
  schedule_mode: string;
  hr_avg_bpm?: number | null;
  hr_min_bpm?: number | null;
  hr_max_bpm?: number | null;
  hrv_avg_ms?: number | null;
  breathing_avg_rpm?: number | null;
  motion_avg?: number | null;
  ambient_avg_f?: number | null;
  ambient_rh_avg?: number | null;
  heatsink_max_c?: number | null;
  trace?: SessionTracePoint[];
  sleep_score?: SleepScore | null;
  thermal_diagnostic?: ThermalDiagnostic | null;
}
