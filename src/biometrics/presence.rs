//! Six-zone capacitance presence detector with 10s empty-bed baseline calibration & hysteresis.
//! SPDX-License-Identifier: GPL-3.0-only

use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

const CALIBRATION_WINDOW: Duration = Duration::from_secs(10);
const ENTRY_HOLD: Duration = Duration::from_secs(3);
const EXIT_HOLD: Duration = Duration::from_secs(5);
const DEFAULT_DELTA_THRESHOLD: f32 = 140.0;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PresenceBaseline {
    pub zones: [f32; 6],
    pub delta_threshold: f32,
}

impl Default for PresenceBaseline {
    fn default() -> Self {
        Self {
            zones: [1000.0; 6],
            delta_threshold: DEFAULT_DELTA_THRESHOLD,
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
            .map(|b| b.delta_threshold.max(DEFAULT_DELTA_THRESHOLD))
            .unwrap_or(DEFAULT_DELTA_THRESHOLD);
        let baseline = baseline.map(|mut b| {
            b.delta_threshold = b.delta_threshold.max(DEFAULT_DELTA_THRESHOLD);
            b
        });
        Self {
            baseline,
            delta_threshold: delta,
            raw_threshold: 1350,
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
                // Bed was just calibrated empty — clear any stale occupancy immediately.
                self.left_present = false;
                self.right_present = false;
                self.left_candidate_since = None;
                self.right_candidate_since = None;
                completed_baseline = Some(bl);
            }
        }

        let (raw_left, raw_right) = if let Some(bl) = &mut self.baseline {
            let enter = bl.delta_threshold;
            let exit = enter * 0.65;
            // Body presence INCREASES capacitive sensor counts; cooling/humidity drift can lower
            // empty-bed readings, so only positive rise above baseline counts as occupancy.
            let l_max = (0..3)
                .map(|i| (f32::from(zones[i]) - bl.zones[i]).max(0.0))
                .fold(0.0f32, f32::max);
            let r_max = (3..6)
                .map(|i| (f32::from(zones[i]) - bl.zones[i]).max(0.0))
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

            // Gently track slow empty-bed thermal/humidity drift in memory when unoccupied.
            if self.calibrating_since.is_none() {
                const DRIFT_ALPHA: f32 = 0.002;
                if !self.left_present && !l {
                    for i in 0..3 {
                        let diff = f32::from(zones[i]) - bl.zones[i];
                        if (-200.0..=60.0).contains(&diff) {
                            bl.zones[i] += DRIFT_ALPHA * diff;
                        }
                    }
                }
                if !self.right_present && !r {
                    for i in 3..6 {
                        let diff = f32::from(zones[i]) - bl.zones[i];
                        if (-200.0..=60.0).contains(&diff) {
                            bl.zones[i] += DRIFT_ALPHA * diff;
                        }
                    }
                }
            }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negative_thermal_drift_never_triggers_presence() {
        // Real Pod 4 baseline & empty-bed cooling drift (-133 on R1, +41 on L3)
        let bl = PresenceBaseline {
            zones: [997.2, 795.8, 1094.7, 1775.1, 1211.6, 1044.5],
            delta_threshold: 45.0, // legacy saved threshold should clamp up to 75.0
        };
        let mut det = PresenceDetector::new(Some(bl));
        let empty_drifted = [975, 791, 1136, 1642, 1209, 998];
        let (st, _) = det.update(empty_drifted);
        assert!(!st.left && !st.right);
        assert!(det.left_candidate_since.is_none());
        assert!(det.right_candidate_since.is_none());

        // Positive rise >= 140 starts entry candidate and transitions once ENTRY_HOLD elapses.
        let occupied_right = [975, 791, 1136, 1775, 1450, 998];
        let _ = det.update(occupied_right);
        det.right_candidate_since = Some((true, Instant::now() - ENTRY_HOLD - Duration::from_secs(1)));
        let (st, _) = det.update(occupied_right);
        assert!(!st.left);
        assert!(st.right);

        // Moving from right side to left side leaves +73 cross-talk on R2 (< 91 exit threshold),
        // so right clears after EXIT_HOLD while left enters.
        let moved_to_left = [812, 1131, 1211, 1109, 1285, 1019];
        let _ = det.update(moved_to_left);
        det.left_candidate_since = Some((true, Instant::now() - ENTRY_HOLD - Duration::from_secs(1)));
        det.right_candidate_since = Some((false, Instant::now() - EXIT_HOLD - Duration::from_secs(1)));
        let (st, _) = det.update(moved_to_left);
        assert!(st.left);
        assert!(!st.right);
    }

    #[test]
    fn calibration_completion_clears_stale_occupancy_immediately() {
        let mut det = PresenceDetector::new(None);
        det.force_state(true, true, [1500; 6]);
        det.start_calibration();
        let _ = det.update([980, 790, 1130, 1640, 1210, 1000]);
        det.calibrating_since = Some(Instant::now() - CALIBRATION_WINDOW - Duration::from_secs(1));
        let (st, completed) = det.update([980, 790, 1130, 1640, 1210, 1000]);
        assert!(completed.is_some());
        assert!(!st.calibrating);
        assert!(!st.left && !st.right);
    }
}
