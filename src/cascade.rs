//! Outer-loop cascade PI controller compensating for Frozen MCU's supply-only
//! proportional droop, body heat load across the mattress cover, and shared
//! Pod 4 heatsink saturation (Frozen's `pid[heatsink]` clamps at 50 °C).
//!
//! SPDX-License-Identifier: GPL-3.0-only

use std::time::Instant;

#[derive(Debug, Clone, Copy)]
pub struct CascadeInputs {
    pub now: Instant,
    pub enabled: bool,
    pub target_f: f32,
    pub return_f: f32,
    pub supply_f: Option<f32>,
    pub dew_point_f: Option<f32>,
    pub present: bool,
    pub partner_cooling: bool,
    pub partner_present: bool,
    pub partner_cooling_err_f: f32,
    pub heatsink_c: Option<f32>,
}

#[derive(Debug, Clone, Default)]
pub struct ThermalCascade {
    integral_f: f32,
    last_target_f: Option<f32>,
    last_tick: Option<Instant>,
    last_wire_target_f: Option<f32>,
    yielding: bool,
}

impl ThermalCascade {
    const DEADBAND_F: f32 = 0.25;
    const KP: f32 = 0.75;
    const KI_PER_SEC: f32 = 0.004;
    const SOLO_MIN_TRIM_F: f32 = -3.5;
    const DUAL_MIN_TRIM_F: f32 = -1.5;
    const MAX_TRIM_F: f32 = 4.0;
    const HEATSINK_TAPER_START_C: f32 = 42.0;
    const HEATSINK_TAPER_ZERO_C: f32 = 49.0;
    const YIELD_START_C: f32 = 47.0;
    const YIELD_FULL_C: f32 = 50.0;
    const MAX_YIELD_F: f32 = 3.0;
    const DEW_MARGIN_F: f32 = 3.0;
    const SEND_HYSTERESIS_F: f32 = 0.25;

    pub fn reset(&mut self) {
        self.integral_f = 0.0;
        self.last_target_f = None;
        self.last_tick = None;
        self.last_wire_target_f = None;
        self.yielding = false;
    }

    pub fn is_yielding(&self) -> bool {
        self.yielding
    }

    fn safe_floor(dew_point_f: Option<f32>) -> f32 {
        dew_point_f
            .map(|dp| (dp + Self::DEW_MARGIN_F).clamp(55.0, 75.0))
            .unwrap_or(55.0)
    }

    fn cooling_trim_limit(partner_cooling: bool, heatsink_c: Option<f32>) -> f32 {
        let base = if partner_cooling {
            Self::DUAL_MIN_TRIM_F
        } else {
            Self::SOLO_MIN_TRIM_F
        };
        let hs_scale = match heatsink_c {
            Some(hs) if hs > Self::HEATSINK_TAPER_START_C => {
                ((Self::HEATSINK_TAPER_ZERO_C - hs)
                    / (Self::HEATSINK_TAPER_ZERO_C - Self::HEATSINK_TAPER_START_C))
                    .clamp(0.0, 1.0)
            }
            _ => 1.0,
        };
        base * hs_scale
    }

    /// Empty-side heatsink yield: if this side is unoccupied and cooling while the
    /// occupied partner side is still >=1.0 °F above target and the shared heatsink is
    /// approaching Frozen's 50 °C throttle knee, smoothly raise this side's wire setpoint
    /// (never above its current return temp, so it eases cooling without ever heating).
    fn compute_heatsink_yield(inp: &CascadeInputs) -> f32 {
        if inp.present
            || !inp.partner_present
            || !inp.partner_cooling
            || inp.partner_cooling_err_f < 1.0
            || inp.return_f <= inp.target_f - 0.5
        {
            return 0.0;
        }
        let Some(hs) = inp.heatsink_c else {
            return 0.0;
        };
        if hs <= Self::YIELD_START_C {
            return 0.0;
        }
        let frac = ((hs - Self::YIELD_START_C) / (Self::YIELD_FULL_C - Self::YIELD_START_C))
            .clamp(0.0, 1.0);
        frac * Self::MAX_YIELD_F
    }

    pub fn on_user_target(
        &mut self,
        enabled: bool,
        target_f: f32,
        dew_point_f: Option<f32>,
        partner_cooling: bool,
        heatsink_c: Option<f32>,
    ) -> f32 {
        if !enabled {
            self.reset();
            return target_f;
        }
        if let Some(prev) = self.last_target_f {
            if (target_f - prev).abs() >= 2.0 {
                self.integral_f *= 0.5;
            }
        }
        self.last_target_f = Some(target_f);
        self.yielding = false;
        let floor_f = Self::safe_floor(dew_point_f);
        let min_trim_f = Self::cooling_trim_limit(partner_cooling, heatsink_c);
        if self.integral_f < min_trim_f {
            self.integral_f = min_trim_f;
        }
        let trim = self.integral_f.clamp(min_trim_f, Self::MAX_TRIM_F);
        let wire = ((target_f + trim).clamp(floor_f, 110.0) * 10.0).round() / 10.0;
        self.last_wire_target_f = Some(wire);
        wire
    }

    /// Advance the cascade PI loop using the latest mattress return water temp.
    /// Returns `Some(wire_target_f)` when the `0x40` wire setpoint shifted enough to re-send.
    pub fn step(&mut self, inp: CascadeInputs) -> Option<f32> {
        if !inp.enabled {
            self.reset();
            return None;
        }
        if let Some(prev) = self.last_target_f {
            if (inp.target_f - prev).abs() >= 2.0 {
                self.integral_f *= 0.5;
            }
        }
        self.last_target_f = Some(inp.target_f);

        let dt = self
            .last_tick
            .map(|t| inp.now.saturating_duration_since(t).as_secs_f32().clamp(1.0, 30.0))
            .unwrap_or(10.0);
        self.last_tick = Some(inp.now);

        let raw_err = inp.return_f - inp.target_f;
        let err = if raw_err.abs() <= Self::DEADBAND_F {
            0.0
        } else {
            raw_err
        };

        let floor_f = Self::safe_floor(inp.dew_point_f);
        let yield_f = Self::compute_heatsink_yield(&inp);

        let wire = if yield_f >= 0.25 {
            self.yielding = true;
            if self.integral_f < 0.0 {
                self.integral_f = 0.0;
            }
            // Ease cooling up to `target + yield_f`, never exceeding current return water temp.
            let max_coast = inp.return_f.max(inp.target_f);
            let yielded = (inp.target_f + yield_f).min(max_coast);
            ((yielded.clamp(floor_f, 110.0)) * 10.0).round() / 10.0
        } else {
            self.yielding = false;
            let min_trim_f = Self::cooling_trim_limit(inp.partner_cooling, inp.heatsink_c);
            // Unwind any stored cooling integral smoothly if heatsink heats up or partner starts cooling.
            if self.integral_f < min_trim_f {
                self.integral_f = min_trim_f;
            }

            let p_term = -Self::KP * err;
            let prelim_trim = p_term + self.integral_f;
            let prelim_wire = inp.target_f + prelim_trim;

            let cooling_sat = prelim_trim <= min_trim_f
                || prelim_wire <= floor_f
                || inp
                    .supply_f
                    .zip(self.last_wire_target_f)
                    .map(|(sup, wire)| sup > wire + 3.0)
                    .unwrap_or(false);
            let heating_sat = prelim_trim >= Self::MAX_TRIM_F
                || prelim_wire >= 110.0
                || inp
                    .supply_f
                    .zip(self.last_wire_target_f)
                    .map(|(sup, wire)| sup < wire - 3.0)
                    .unwrap_or(false);

            // Conditional anti-windup: only integrate when not pushing deeper into saturation.
            if (err > 0.0 && !cooling_sat) || (err < 0.0 && !heating_sat) {
                self.integral_f = (self.integral_f - Self::KI_PER_SEC * err * dt)
                    .clamp(min_trim_f, Self::MAX_TRIM_F);
            }

            let trim = (p_term + self.integral_f).clamp(min_trim_f, Self::MAX_TRIM_F);
            ((inp.target_f + trim).clamp(floor_f, 110.0) * 10.0).round() / 10.0
        };

        let should_send = self
            .last_wire_target_f
            .map(|prev| (wire - prev).abs() >= Self::SEND_HYSTERESIS_F)
            .unwrap_or(true);
        if should_send {
            self.last_wire_target_f = Some(wire);
            Some(wire)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn base_cascade(now: Instant, target_f: f32, return_f: f32) -> CascadeInputs {
        CascadeInputs {
            now,
            enabled: true,
            target_f,
            return_f,
            supply_f: Some(target_f + 1.0),
            dew_point_f: Some(52.5),
            present: true,
            partner_cooling: false,
            partner_present: false,
            partner_cooling_err_f: 0.0,
            heatsink_c: Some(29.0),
        }
    }

    #[test]
    fn cascade_compensates_body_heat_load_and_respects_dew_point_and_anti_windup() {
        let mut c = ThermalCascade::default();
        let t0 = Instant::now();

        // Solo cooling on body load: return 72.1 F on 69.0 F target (cool heatsink 29 C).
        let w0 = c
            .step(CascadeInputs {
                supply_f: Some(70.4),
                ..base_cascade(t0, 69.0, 72.1)
            })
            .expect("initial trim command");
        assert!(
            (65.5..67.2).contains(&w0),
            "expected immediate downward bias, got {w0}"
        );

        // Sustained solo load accumulates cleanly to -3.5 F clamp (65.5 F).
        let mut last_w = w0;
        for i in 1..=30 {
            if let Some(w) = c.step(CascadeInputs {
                supply_f: Some(last_w + 1.0),
                heatsink_c: Some(30.0),
                ..base_cascade(t0 + Duration::from_secs(i * 10), 69.0, 71.5)
            }) {
                last_w = w;
            }
        }
        assert!(
            (last_w - 65.5).abs() <= ThermalCascade::SEND_HYSTERESIS_F,
            "expected solo -3.5F cooling trim near 65.5 F, got {last_w}"
        );

        // Dual cooling immediately caps cooling trim to -1.5 F (67.5 F) to protect shared heatsink.
        let w_dual = c
            .step(CascadeInputs {
                supply_f: Some(68.5),
                partner_cooling: true,
                partner_present: true,
                partner_cooling_err_f: 2.0,
                heatsink_c: Some(31.0),
                ..base_cascade(t0 + Duration::from_secs(310), 69.0, 72.5)
            })
            .expect("dual-cooling cap update");
        assert!(
            (w_dual - 67.5).abs() <= 0.1,
            "expected dual-cooling cap at 67.5 F, got {w_dual}"
        );

        // Hot heatsink (49 C — just below Frozen's 50 C throttle knee) backs off cooling trim to 0 F.
        let w_hot = c
            .step(CascadeInputs {
                supply_f: Some(70.0),
                heatsink_c: Some(49.0),
                ..base_cascade(t0 + Duration::from_secs(320), 69.0, 73.0)
            })
            .expect("heatsink backoff update");
        assert!(
            (w_hot - 69.0).abs() <= 0.1,
            "expected 49C heatsink backoff to 69.0 F, got {w_hot}"
        );

        // Dew point floor: if dew point is 64.5 F, floor is 67.5 F (64.5 + 3 F margin).
        let w_dew = c
            .step(CascadeInputs {
                supply_f: Some(68.0),
                dew_point_f: Some(64.5),
                ..base_cascade(t0 + Duration::from_secs(330), 69.0, 72.5)
            })
            .expect("dew-clamped update");
        assert!(w_dew >= 67.5, "must never command below dew_point + 3F, got {w_dew}");

        // Powering off resets integrator completely.
        assert!(c
            .step(CascadeInputs {
                enabled: false,
                supply_f: None,
                dew_point_f: None,
                heatsink_c: None,
                ..base_cascade(t0 + Duration::from_secs(340), 69.0, 72.0)
            })
            .is_none());
        let w_fresh = c.on_user_target(true, 69.0, Some(52.5), false, Some(29.0));
        assert!((w_fresh - 69.0).abs() < 0.05);

        // TEC saturation anti-windup: when supply lags >3.0F behind wire target, integrator holds.
        let mut c2 = ThermalCascade::default();
        let w_init = c2
            .step(CascadeInputs {
                supply_f: Some(71.0),
                ..base_cascade(t0, 69.0, 72.0)
            })
            .unwrap();
        let i_after_first = c2.integral_f;
        let _ = c2.step(CascadeInputs {
            supply_f: Some(w_init + 4.0),
            ..base_cascade(t0 + Duration::from_secs(10), 69.0, 72.0)
        });
        assert!(
            (c2.integral_f - i_after_first).abs() < 1e-6,
            "integrator should freeze when TEC supply lags >3.0F behind wire setpoint"
        );
    }

    #[test]
    fn empty_side_yields_shared_heatsink_to_occupied_cooling_partner_without_heating() {
        let mut empty = ThermalCascade::default();
        let t0 = Instant::now();

        let w_yield = empty
            .step(CascadeInputs {
                present: false,
                partner_cooling: true,
                partner_present: true,
                partner_cooling_err_f: 2.5,
                heatsink_c: Some(49.5),
                ..base_cascade(t0, 69.0, 71.0)
            })
            .expect("empty side should yield heatsink");
        assert!(empty.is_yielding());
        assert!(
            (w_yield - 71.0).abs() <= 0.1,
            "expected coast yield clamped at return 71.0 F, got {w_yield}"
        );

        let w_occ = empty
            .step(CascadeInputs {
                present: true,
                partner_cooling: true,
                partner_present: true,
                partner_cooling_err_f: 2.5,
                heatsink_c: Some(49.5),
                ..base_cascade(t0 + Duration::from_secs(10), 69.0, 71.0)
            })
            .expect("occupied side should stop yielding");
        assert!(!empty.is_yielding());
        assert!((w_occ - 69.0).abs() <= 0.1);

        let w_cool = empty
            .step(CascadeInputs {
                present: false,
                partner_cooling: true,
                partner_present: true,
                partner_cooling_err_f: 2.5,
                heatsink_c: Some(46.5),
                ..base_cascade(t0 + Duration::from_secs(20), 69.0, 71.0)
            })
            .expect("cool heatsink should resume normal dual cooling");
        assert!(!empty.is_yielding());
        assert!(w_cool < 69.0);
    }
}
