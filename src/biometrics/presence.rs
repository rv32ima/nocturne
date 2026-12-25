//! Six-zone capacitance presence detector with 10s empty-bed baseline calibration & hysteresis.
//! SPDX-License-Identifier: GPL-3.0-only

use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

const CALIBRATION_WINDOW: Duration = Duration::from_secs(10);
const ENTRY_HOLD: Duration = Duration::from_secs(4);
const EXIT_HOLD: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PresenceBaseline {
    pub zones: [f32; 6],
    pub delta_threshold: f32,
}

impl Default for PresenceBaseline {
    fn default() -> Self {
        Self {
            zones: [1000.0; 6],
            delta_threshold: 45.0,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct PresenceState {
    pub left: bool,
    pub right: bool,
    pub calibrating: bool,
    pub zones: [u16; 6],
}

pub struct PresenceDetector {
    baseline: Option<PresenceBaseline>,
    delta_threshold: f32,
    raw_threshold: u16,
    calibrating_since: Option<Instant>,
    cal_sum: [f64; 6],
    cal_count: u64,
    left_present: bool,
    right_present: bool,
    left_candidate_since: Option<(bool, Instant)>,
    right_candidate_since: Option<(bool, Instant)>,
    last_zones: [u16; 6],
}

impl PresenceDetector {
    pub fn new(baseline: Option<PresenceBaseline>) -> Self {
        let delta = baseline
            .as_ref()
            .map(|b| b.delta_threshold)
            .unwrap_or(45.0);
        Self {
            baseline,
            delta_threshold: delta,
            raw_threshold: 1200,
            calibrating_since: None,
            cal_sum: [0.0; 6],
            cal_count: 0,
            left_present: false,
            right_present: false,
            left_candidate_since: None,
            right_candidate_since: None,
            last_zones: [0; 6],
        }
    }

    pub fn baseline(&self) -> Option<&PresenceBaseline> {
        self.baseline.as_ref()
    }

    pub fn start_calibration(&mut self) {
        self.calibrating_since = Some(Instant::now());
        self.cal_sum = [0.0; 6];
        self.cal_count = 0;
    }

    /// Feed a 6-zone capacitance frame; returns `(PresenceState, Option<new_baseline>)`.
    pub fn update(&mut self, zones: [u16; 6]) -> (PresenceState, Option<PresenceBaseline>) {
        self.last_zones = zones;
        let now = Instant::now();
        let mut completed_baseline = None;

        if let Some(started) = self.calibrating_since {
            for (i, &z) in zones.iter().enumerate() {
                self.cal_sum[i] += f64::from(z);
            }
            self.cal_count += 1;
            if now.duration_since(started) >= CALIBRATION_WINDOW && self.cal_count > 0 {
                let mut avg = [0.0f32; 6];
                for i in 0..6 {
                    avg[i] = (self.cal_sum[i] / self.cal_count as f64) as f32;
                }
                let bl = PresenceBaseline {
                    zones: avg,
                    delta_threshold: self.delta_threshold,
                };
                self.baseline = Some(bl.clone());
                self.calibrating_since = None;
                completed_baseline = Some(bl);
            }
        }

        let (raw_left, raw_right) = if let Some(bl) = &self.baseline {
            let enter = bl.delta_threshold;
            let exit = enter * 0.65;
            let l_max = (0..3)
                .map(|i| (f32::from(zones[i]) - bl.zones[i]).abs())
                .fold(0.0f32, f32::max);
            let r_max = (3..6)
                .map(|i| (f32::from(zones[i]) - bl.zones[i]).abs())
                .fold(0.0f32, f32::max);
            let l = if self.left_present {
                l_max >= exit
            } else {
                l_max >= enter
            };
            let r = if self.right_present {
                r_max >= exit
            } else {
                r_max >= enter
            };
            (l, r)
        } else {
            let l = (0..3).any(|i| zones[i] >= self.raw_threshold);
            let r = (3..6).any(|i| zones[i] >= self.raw_threshold);
            (l, r)
        };

        debounce(
            &mut self.left_present,
            &mut self.left_candidate_since,
            raw_left,
            now,
        );
        debounce(
            &mut self.right_present,
            &mut self.right_candidate_since,
            raw_right,
            now,
        );

        (
            PresenceState {
                left: self.left_present,
                right: self.right_present,
                calibrating: self.calibrating_since.is_some(),
                zones,
            },
            completed_baseline,
        )
    }

    /// Immediate override for mock/testing without waiting for debounce timers.
    pub fn force_state(&mut self, left: bool, right: bool, zones: [u16; 6]) -> PresenceState {
        self.left_present = left;
        self.right_present = right;
        self.last_zones = zones;
        PresenceState {
            left,
            right,
            calibrating: self.calibrating_since.is_some(),
            zones,
        }
    }
}

fn debounce(
    current: &mut bool,
    candidate: &mut Option<(bool, Instant)>,
    raw: bool,
    now: Instant,
) {
    if raw == *current {
        *candidate = None;
        return;
    }
    let hold = if raw { ENTRY_HOLD } else { EXIT_HOLD };
    match *candidate {
        Some((val, since)) if val == raw => {
            if now.duration_since(since) >= hold {
                *current = raw;
                *candidate = None;
            }
        }
        _ => {
            *candidate = Some((raw, now));
        }
    }
}
