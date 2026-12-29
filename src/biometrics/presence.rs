//! Sensor-fusion presence detector combining 6-zone FDC1004 capacitance and 24-bit piezo energy.
//!
//! Capacitance alone drifts ±300–500 counts from blankets, pillows, humidity, and water-loop
//! temperature; piezo alone can rattle the empty side during heavy movement. Fusing both gives
//! instant side discrimination with zero false occupancy from thermal/blanket drift.
//! SPDX-License-Identifier: GPL-3.0-only

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

const CALIBRATION_WINDOW: Duration = Duration::from_secs(10);
const ENTRY_HOLD: Duration = Duration::from_secs(3);
const EXIT_HOLD: Duration = Duration::from_secs(6);

/// Fallback capacitance-only threshold (used when 24-bit `0x35` piezo isn't available, e.g. mock mode).
const DEFAULT_DELTA_THRESHOLD: f32 = 260.0;
/// Empirical empty-side capacitive bleed is ~6% median (~12% upper); cap subtraction so a
/// high-capacitance partner (+3500 counts) cannot erase a quieter sleeper on the opposite side.
const CROSSTALK_RATIO: f32 = 0.12;
const MAX_CAP_CROSSTALK_SUB: f32 = 300.0;

/// Fused Pod 4 thresholds (verified against live `eight-pod` empty vs occupied captures):
/// - Empty side piezo 1s ptp: ~55k–125k; occupied side: ~270k–2.3M.
/// - Fused entry requires both piezo activity AND positive cross-talk-corrected capacitance rise.
/// - Solo capacitance fallback handles an ultra-still deep sleeper whose piezo briefly dips.
const PIEZO_ENTER_PTP: f64 = 200_000.0;
const PIEZO_HOLD_PTP: f64 = 130_000.0;
/// Empty Pod 4 piezo sits around 15k–70k; any living sleeper keeps raw piezo >= 100k.
const PIEZO_ALIVE_RAW_PTP: f64 = 100_000.0;
const PIEZO_QUIET_EMPTY_PTP: f64 = 80_000.0;
/// Live Pod 4 captures show 35–60% mechanical piezo coupling into the empty side when one
/// sleeper shifts near the centerline. Subtract 45% opposite-side energy and require multi-zone
/// capacitance support on the weaker side so centerline spill + rattle never false-triggers.
const PIEZO_CROSSTALK_RATIO: f64 = 0.45;
/// Strong crosstalk-cancelled piezo thresholds: empty Pod 4 piezo is ~2k-5k, so 300k+ after
/// subtracting 45% opposite-side rattle is unmistakably a live sleeper even if moving daytime
/// blankets/pillows pulled capacitance below the adapted daytime baseline.
const PIEZO_STRONG_ENTER_PTP: f64 = 300_000.0;
const PIEZO_STRONG_HOLD_PTP: f64 = 200_000.0;
const CAP_FUSED_ENTER: f32 = 240.0;
const CAP_FUSED_HOLD: f32 = 175.0;
const CAP_SOLO_ENTER: f32 = 1100.0;
const CAP_SOLO_HOLD: f32 = 900.0;
const SECOND_ZONE_ENTER: f32 = 120.0;
const SECOND_ZONE_HOLD: f32 = 85.0;
const CAP_SINGLE_ZONE_MASS: f32 = 750.0;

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

/// Rolling 3-second peak-to-peak envelope of a 24-bit piezo channel (1s buckets @ 200 Hz).
struct PiezoWindow {
    bucket_samples: usize,
    cur_count: usize,
    cur_min: f64,
    cur_max: f64,
    recent_ptps: VecDeque<f64>,
    seen_samples: bool,
}

impl PiezoWindow {
    fn new(fs_hz: usize) -> Self {
        Self {
            bucket_samples: fs_hz.clamp(50, 2000),
            cur_count: 0,
            cur_min: f64::INFINITY,
            cur_max: f64::NEG_INFINITY,
            recent_ptps: VecDeque::with_capacity(4),
            seen_samples: false,
        }
    }

    fn push(&mut self, samples: &[f64]) {
        for &v in samples {
            self.seen_samples = true;
            if v < self.cur_min {
                self.cur_min = v;
            }
            if v > self.cur_max {
                self.cur_max = v;
            }
            self.cur_count += 1;
            if self.cur_count >= self.bucket_samples {
                let ptp = (self.cur_max - self.cur_min).max(0.0);
                self.recent_ptps.push_back(ptp);
                if self.recent_ptps.len() > 3 {
                    self.recent_ptps.pop_front();
                }
                self.cur_count = 0;
                self.cur_min = f64::INFINITY;
                self.cur_max = f64::NEG_INFINITY;
            }
        }
    }

    fn ptp_3s(&self) -> f64 {
        let cur = if self.cur_count >= 20 {
            (self.cur_max - self.cur_min).max(0.0)
        } else {
            0.0
        };
        self.recent_ptps
            .iter()
            .copied()
            .fold(cur, f64::max)
    }

    fn has_data(&self) -> bool {
        self.seen_samples
    }
}

pub struct PresenceDetector {
    epoch: Instant,
    baseline: Option<PresenceBaseline>,
    delta_threshold: f32,
    raw_threshold: u16,
    calibrating_since: Option<Duration>,
    cal_sum: [f64; 6],
    cal_count: u64,
    left_present: bool,
    right_present: bool,
    left_candidate_since: Option<(bool, Duration)>,
    right_candidate_since: Option<(bool, Duration)>,
    last_zones: [u16; 6],
    piezo_left: PiezoWindow,
    piezo_right: PiezoWindow,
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
            epoch: Instant::now(),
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
            piezo_left: PiezoWindow::new(200),
            piezo_right: PiezoWindow::new(200),
        }
    }

    pub fn baseline(&self) -> Option<&PresenceBaseline> {
        self.baseline.as_ref()
    }

    pub fn piezo_ptps(&self) -> [f64; 2] {
        [self.piezo_left.ptp_3s(), self.piezo_right.ptp_3s()]
    }

    pub fn start_calibration(&mut self) {
        self.calibrating_since = Some(self.epoch.elapsed());
        self.cal_sum = [0.0; 6];
        self.cal_count = 0;
    }

    /// Feed a 24-bit Pod 4/5 `0x35` piezo batch so presence fuses piezo activity with capacitance.
    pub fn update_piezo(&mut self, left: &[f64], right: &[f64], fs_hz: u32) {
        if (50..=2000).contains(&fs_hz) {
            self.piezo_left.bucket_samples = fs_hz as usize;
            self.piezo_right.bucket_samples = fs_hz as usize;
        }
        self.piezo_left.push(left);
        self.piezo_right.push(right);
    }

    /// Feed a 6-zone capacitance frame using wall-clock monotonic time.
    pub fn update(&mut self, zones: [u16; 6]) -> (PresenceState, Option<PresenceBaseline>) {
        self.update_at(zones, self.epoch.elapsed())
    }

    /// Deterministic version of `update` using an explicit monotonic timestamp (for offline replay).
    pub fn update_at(
        &mut self,
        zones: [u16; 6],
        now: Duration,
    ) -> (PresenceState, Option<PresenceBaseline>) {
        self.last_zones = zones;
        let mut completed_baseline = None;

        if let Some(started) = self.calibrating_since {
            for (i, &z) in zones.iter().enumerate() {
                self.cal_sum[i] += f64::from(z);
            }
            self.cal_count += 1;
            if now.saturating_sub(started) >= CALIBRATION_WINDOW && self.cal_count > 0 {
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

        let use_piezo = self.piezo_left.has_data() && self.piezo_right.has_data();
        let l_ptp_raw = self.piezo_left.ptp_3s();
        let r_ptp_raw = self.piezo_right.ptp_3s();
        // Subtract 25% opposite-side piezo energy to cancel mechanical mattress rattle when one
        // person shifts or breathes heavily while the other side is empty.
        let l_ptp = (l_ptp_raw - PIEZO_CROSSTALK_RATIO * r_ptp_raw).max(0.0);
        let r_ptp = (r_ptp_raw - PIEZO_CROSSTALK_RATIO * l_ptp_raw).max(0.0);

        let (raw_left, raw_right) = if let Some(bl) = &mut self.baseline {
            // Sum positive rises across the 3 zones per side, then subtract 18% of the opposite
            // side's rise to cancel capacitive bleed across the mattress centerline.
            let l_deltas = [
                (f32::from(zones[0]) - bl.zones[0]).max(0.0),
                (f32::from(zones[1]) - bl.zones[1]).max(0.0),
                (f32::from(zones[2]) - bl.zones[2]).max(0.0),
            ];
            let r_deltas = [
                (f32::from(zones[3]) - bl.zones[3]).max(0.0),
                (f32::from(zones[4]) - bl.zones[4]).max(0.0),
                (f32::from(zones[5]) - bl.zones[5]).max(0.0),
            ];
            let l_sum: f32 = l_deltas.iter().sum();
            let r_sum: f32 = r_deltas.iter().sum();
            let l_abs_sum: f32 = (0..3)
                .map(|i| (f32::from(zones[i]) - bl.zones[i]).abs())
                .sum();
            let r_abs_sum: f32 = (3..6)
                .map(|i| (f32::from(zones[i]) - bl.zones[i]).abs())
                .sum();
            let l_second = second_largest(l_deltas);
            let r_second = second_largest(r_deltas);
            let l_eff =
                (l_sum - (CROSSTALK_RATIO * r_sum).min(MAX_CAP_CROSSTALK_SUB)).max(0.0);
            let r_eff =
                (r_sum - (CROSSTALK_RATIO * l_sum).min(MAX_CAP_CROSSTALK_SUB)).max(0.0);

            let (l, r) = if use_piezo {
                let eval_side = |currently_present: bool,
                                 cap_eff: f32,
                                 cap_abs_sum: f32,
                                 cap_sum: f32,
                                 other_cap_sum: f32,
                                 second_zone: f32,
                                 ptp: f64,
                                 ptp_raw: f64,
                                 other_ptp_raw: f64|
                 -> bool {
                    let alive = ptp_raw >= PIEZO_ALIVE_RAW_PTP;
                    // When the opposite side dominates both piezo and capacitance, a single
                    // lit centerline zone (e.g. +570 on one edge while the other two zones are
                    // flat empty) is centerline spill + mattress rattle, not a second sleeper.
                    let weaker_side = other_ptp_raw > ptp_raw && other_cap_sum > cap_sum;
                    let has_body_support = if currently_present {
                        !weaker_side
                            || second_zone >= SECOND_ZONE_HOLD
                            || cap_eff >= CAP_SINGLE_ZONE_MASS
                    } else {
                        !weaker_side
                            || second_zone >= SECOND_ZONE_ENTER
                            || cap_eff >= CAP_SINGLE_ZONE_MASS
                    };
                    if currently_present {
                        // During HOLD, if the opposite sleeper is actively shifting (high piezo),
                        // don't let 45% crosstalk subtraction falsely evict a quiet sleeper whose
                        // body is still clearly on the capacitance pad.
                        let partner_spiking = other_ptp_raw >= 500_000.0;
                        (has_body_support && ptp >= PIEZO_HOLD_PTP && cap_eff >= CAP_FUSED_HOLD)
                            || (ptp >= PIEZO_STRONG_HOLD_PTP && cap_abs_sum >= CAP_FUSED_HOLD)
                            || (has_body_support && partner_spiking && alive && cap_eff >= CAP_FUSED_HOLD)
                            || (alive
                                && (cap_eff >= CAP_SOLO_HOLD
                                    || (second_zone >= SECOND_ZONE_ENTER && cap_eff >= 550.0)))
                    } else {
                        (has_body_support && ptp >= PIEZO_ENTER_PTP && cap_eff >= CAP_FUSED_ENTER)
                            || (ptp >= PIEZO_STRONG_ENTER_PTP && cap_abs_sum >= CAP_FUSED_ENTER)
                            || (alive
                                && (cap_eff >= CAP_SOLO_ENTER
                                    || (second_zone >= 150.0 && cap_eff >= 700.0)))
                    }
                };
                (
                    eval_side(
                        self.left_present,
                        l_eff,
                        l_abs_sum,
                        l_sum,
                        r_sum,
                        l_second,
                        l_ptp,
                        l_ptp_raw,
                        r_ptp_raw,
                    ),
                    eval_side(
                        self.right_present,
                        r_eff,
                        r_abs_sum,
                        r_sum,
                        l_sum,
                        r_second,
                        r_ptp,
                        r_ptp_raw,
                        l_ptp_raw,
                    ),
                )
            } else {
                let enter = bl.delta_threshold;
                let exit = enter * 0.65;
                let l = if self.left_present {
                    l_eff >= exit
                } else {
                    l_eff >= enter
                };
                let r = if self.right_present {
                    r_eff >= exit
                } else {
                    r_eff >= enter
                };
                (l, r)
            };

            // Gently adapt baseline to slow thermal/blanket drift only when the entire bed is
            // truly empty (both occupancy flags false AND both piezos dead-quiet < 80k).
            let piezos_quiet = !use_piezo
                || (l_ptp_raw < PIEZO_QUIET_EMPTY_PTP && r_ptp_raw < PIEZO_QUIET_EMPTY_PTP);
            if self.calibrating_since.is_none()
                && !self.left_present
                && !self.right_present
                && !l
                && !r
                && piezos_quiet
            {
                const DRIFT_ALPHA: f32 = 0.002;
                for i in 0..6 {
                    let diff = f32::from(zones[i]) - bl.zones[i];
                    if (-250.0..=250.0).contains(&diff) {
                        bl.zones[i] += DRIFT_ALPHA * diff;
                    }
                }
            }
            (l, r)
        } else if use_piezo {
            let l = if self.left_present {
                l_ptp >= PIEZO_HOLD_PTP
            } else {
                l_ptp >= PIEZO_ENTER_PTP
            };
            let r = if self.right_present {
                r_ptp >= PIEZO_HOLD_PTP
            } else {
                r_ptp >= PIEZO_ENTER_PTP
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

fn second_largest(mut v: [f32; 3]) -> f32 {
    v.sort_by(|a, b| a.total_cmp(b));
    v[1]
}

fn debounce(
    current: &mut bool,
    candidate: &mut Option<(bool, Duration)>,
    raw: bool,
    now: Duration,
) {
    if raw == *current {
        *candidate = None;
        return;
    }
    let hold = if raw { ENTRY_HOLD } else { EXIT_HOLD };
    match *candidate {
        Some((val, since)) if val == raw => {
            if now.saturating_sub(since) >= hold {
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

    fn feed_piezo_ptp(det: &mut PresenceDetector, l_ptp: f64, r_ptp: f64) {
        let mut l = vec![0.0; 200];
        let mut r = vec![0.0; 200];
        l[0] = l_ptp;
        r[0] = r_ptp;
        // Flush all 3 buckets so the rolling 3s window reflects the exact new levels.
        for _ in 0..3 {
            det.update_piezo(&l, &r, 200);
        }
    }

    #[test]
    fn negative_thermal_drift_never_triggers_presence() {
        let bl = PresenceBaseline {
            zones: [997.2, 795.8, 1094.7, 1775.1, 1211.6, 1044.5],
            delta_threshold: 45.0,
        };
        let mut det = PresenceDetector::new(Some(bl));
        let empty_drifted = [975, 791, 1136, 1642, 1209, 998];
        let (st, _) = det.update(empty_drifted);
        assert!(!st.left && !st.right);
        assert!(det.left_candidate_since.is_none());
        assert!(det.right_candidate_since.is_none());
    }

    #[test]
    fn sensor_fusion_rejects_cap_blanket_drift_and_piezo_rattle() {
        let bl = PresenceBaseline {
            zones: [997.2, 795.8, 1094.7, 1775.1, 1211.6, 1044.5],
            delta_threshold: 260.0,
        };
        let mut det = PresenceDetector::new(Some(bl));

        // Real capture: user on Right (cap +367, piezo 408k) while empty Left has +285 blanket drift
        // but quiet piezo (108k). Only Right should trigger.
        let mut t = Duration::from_secs(0);
        feed_piezo_ptp(&mut det, 108_000.0, 408_000.0);
        let drifted_zones = [1070, 1073, 1108, 1243, 1567, 1122];
        let _ = det.update_at(drifted_zones, t);
        t += ENTRY_HOLD + Duration::from_secs(1);
        let (st, _) = det.update_at(drifted_zones, t);
        assert!(!st.left, "empty left with quiet piezo must stay empty despite cap drift");
        assert!(st.right, "occupied right with active piezo + cap rise must trigger");

        // Heavy movement on Right rattles Left piezo (921k), but cross-talk subtraction zeroes
        // Left cap_eff (0 < 150), so Left stays empty.
        feed_piezo_ptp(&mut det, 921_000.0, 2_300_000.0);
        let heavy_right = [1006, 1012, 1092, 1453, 2659, 1453];
        t += Duration::from_secs(1);
        let (st, _) = det.update_at(heavy_right, t);
        assert!(!st.left);
        assert!(st.right);

        // User switches from Right to Left: Left jumps (+1024 cap, 4.04M piezo), while empty Right
        // retains +123 cap drift and 492k mechanical rattle from Left — Right must clear!
        feed_piezo_ptp(&mut det, 4_041_000.0, 492_000.0);
        let moved_to_left = [1311, 1501, 1157, 1202, 1506, 1068];
        t += Duration::from_secs(1);
        let _ = det.update_at(moved_to_left, t);
        t += EXIT_HOLD + Duration::from_secs(1);
        let (st, _) = det.update_at(moved_to_left, t);
        assert!(st.left, "left should enter when user switches to left");
        assert!(!st.right, "right must clear despite +123 cap drift and 492k piezo rattle");

        // User leaves bed completely: piezo drops dead-quiet (20k) even if stale cap baseline
        // leaves +630 on Left, so both sides clear after EXIT_HOLD.
        feed_piezo_ptp(&mut det, 20_000.0, 25_000.0);
        let stale_empty = [1164, 1242, 1130, 1062, 1296, 1064];
        t += Duration::from_secs(1);
        let _ = det.update_at(stale_empty, t);
        t += EXIT_HOLD + Duration::from_secs(1);
        let (st, _) = det.update_at(stale_empty, t);
        assert!(!st.left && !st.right);
    }

    #[test]
    fn rejects_single_zone_centerline_spill_with_heavy_piezo_coupling() {
        // Exact live capture from eight-pod (2026-12-25 21:23): Ellie on Right while Haven's
        // Left side is empty, with +573 on a single centerline zone (z2) and 61% piezo coupling.
        let bl = PresenceBaseline {
            zones: [1157.3, 1235.1, 1128.1, 1112.6, 1286.7, 1055.6],
            delta_threshold: 260.0,
        };
        let mut det = PresenceDetector::new(Some(bl));
        let zones = [1209, 1305, 1708, 1443, 2165, 1336];
        let mut t = Duration::from_secs(0);

        // Moderate movement: 61% mechanical coupling into empty Left piezo.
        feed_piezo_ptp(&mut det, 419_735.0, 690_119.0);
        let _ = det.update_at(zones, t);
        t += ENTRY_HOLD + Duration::from_secs(1);
        let (st, _) = det.update_at(zones, t);
        assert!(!st.left, "single-zone centerline spill must not trigger empty left");
        assert!(st.right, "right sleeper must trigger cleanly");

        // Violent shift on Right rattling Left piezo to 900k: Left STILL must stay empty!
        feed_piezo_ptp(&mut det, 900_000.0, 1_500_000.0);
        t += Duration::from_secs(1);
        let _ = det.update_at(zones, t);
        assert!(
            det.left_candidate_since.is_none(),
            "heavy rattle + single-zone spill must not even start left entry debounce"
        );

        // Now Haven ACTUALLY gets into bed on Left (multi-zone body mass) while Ellie is still
        // shifting on Right: BOTH sides must detect occupied!
        let both_in_bed = [1420, 1950, 1450, 1443, 2165, 1336];
        feed_piezo_ptp(&mut det, 350_000.0, 1_500_000.0);
        t += Duration::from_secs(1);
        let _ = det.update_at(both_in_bed, t);
        t += ENTRY_HOLD + Duration::from_secs(1);
        let (st, _) = det.update_at(both_in_bed, t);
        assert!(st.left && st.right, "both real sleepers must register occupied");
    }

    #[test]
    fn calibration_completion_clears_stale_occupancy_immediately() {
        let mut det = PresenceDetector::new(None);
        det.force_state(true, true, [1500; 6]);
        det.start_calibration();
        let start = det.calibrating_since.unwrap();
        let _ = det.update_at([980, 790, 1130, 1640, 1210, 1000], start);
        let (st, completed) = det.update_at(
            [980, 790, 1130, 1640, 1210, 1000],
            start + CALIBRATION_WINDOW + Duration::from_secs(1),
        );
        assert!(completed.is_some());
        assert!(!st.calibrating);
        assert!(!st.left && !st.right);
    }

    #[test]
    fn holds_sleeper_under_high_partner_capacitance_while_detecting_real_exit() {
        // Exact Night #2 capture (2026-12-27 09:15 PST): Haven at Lsum=+3690 / 5.5M piezo while
        // Ellie is asleep on Right with two active zones (+330, +354) and 444k piezo.
        let bl = PresenceBaseline {
            zones: [1157.3, 1235.1, 1128.1, 1112.6, 1286.7, 1055.6],
            delta_threshold: 260.0,
        };
        let mut det = PresenceDetector::new(Some(bl));
        let mut t = Duration::from_secs(0);

        // Both start clearly in bed
        let both = [2100, 2900, 1500, 2600, 1700, 1150];
        feed_piezo_ptp(&mut det, 2_500_000.0, 1_500_000.0);
        let _ = det.update_at(both, t);
        t += ENTRY_HOLD + Duration::from_secs(1);
        let (st, _) = det.update_at(both, t);
        assert!(st.left && st.right);

        // Partner surges to Lsum=+3700 / 5.56M piezo while Right settles to two-zone Rsum=+766 / 444k
        let high_partner = [2203, 3456, 1605, 1443, 1641, 1137];
        feed_piezo_ptp(&mut det, 5_563_142.0, 444_273.0);
        t += Duration::from_secs(1);
        let _ = det.update_at(high_partner, t);
        t += EXIT_HOLD + Duration::from_secs(5);
        let (st, _) = det.update_at(high_partner, t);
        assert!(
            st.left && st.right,
            "high partner capacitance must not erase a two-zone sleeper on the opposite side"
        );

        // Real bathroom exit on Right (02:58 AM capture: Rsum~100, R2=0, partner rattle 586k)
        let real_exit = [2200, 2500, 1400, 1160, 1340, 1055];
        feed_piezo_ptp(&mut det, 2_349_000.0, 586_000.0);
        t += Duration::from_secs(1);
        let _ = det.update_at(real_exit, t);
        t += EXIT_HOLD + Duration::from_secs(1);
        let (st, _) = det.update_at(real_exit, t);
        assert!(st.left, "partner still in bed");
        assert!(!st.right, "real bathroom exit must still clear right presence cleanly");
    }

    #[test]
    fn detects_sleeper_when_moving_daytime_blankets_pulls_capacitance_negative() {
        // Exact Night #4 capture (2026-12-28 23:53 PST): daytime duvet adapted baseline to
        // [990, 1265, 1605, 1625, 1197, 1000]; climbing into bed pulled z[1]/z[2]/z[3] below
        // baseline while piezo clearly showed 1.5M-2.5M live activity on both sides.
        let bl = PresenceBaseline {
            zones: [990.0, 1265.0, 1605.0, 1625.0, 1197.0, 1000.0],
            delta_threshold: 260.0,
        };
        let mut det = PresenceDetector::new(Some(bl));
        let mut t = Duration::from_secs(0);

        // Haven on Left (z1=-366, z2=-102) with 2.51M piezo while Ellie is on Right (369k piezo)
        let cap_1 = [1153, 899, 1503, 755, 3176, 3399];
        feed_piezo_ptp(&mut det, 2_514_792.0, 369_294.0);
        let _ = det.update_at(cap_1, t);
        t += ENTRY_HOLD + Duration::from_secs(1);
        let (st, _) = det.update_at(cap_1, t);
        assert!(st.left && st.right, "both sleepers must register despite negative cap delta");

        // Ellie shifts so z[3] drops -919 below daytime duvet baseline while her piezo is 1.05M
        let cap_2 = [1191, 1117, 2098, 706, 1317, 1028];
        feed_piezo_ptp(&mut det, 1_551_983.0, 1_049_415.0);
        t += Duration::from_secs(1);
        let _ = det.update_at(cap_2, t);
        t += EXIT_HOLD + Duration::from_secs(2);
        let (st, _) = det.update_at(cap_2, t);
        assert!(st.left && st.right, "right sleeper must stay present with 350k+ net piezo and -919 cap shift");
    }
}
