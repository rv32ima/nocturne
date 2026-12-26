pub mod led;
pub mod mock;
pub mod uart;

use crate::config::{AlarmPattern, Side};
use crate::protocol::frozen::{CapWaterReading, FrozenTemperatures, HubCondensation};
use crate::protocol::sensor::{AmbientReading, CapacitanceZones, CoverTap, PiezoBatch};

/// Commands sent from daemon/scheduler/API/MQTT down to the Pod hardware backend.
#[derive(Debug, Clone)]
pub enum HardwareCmd {
    SetTargetTemp {
        side: Side,
        enabled: bool,
        temp_f: f32,
    },
    SetFrozenFastMode(bool),
    Prime,
    #[allow(dead_code)]
    RequestTemperatures,
    Vibrate {
        side: Side,
        intensity_pct: u8,
        pattern: AlarmPattern,
        duration_secs: u32,
    },
    CancelVibration {
        side: Side,
    },
    TapFeedback {
        side: Side,
        taps: u8,
    },
    SetLed {
        enabled: bool,
        rgb: [u8; 3],
        brightness: u8,
    },
    /// Mock-only helpers for interactive UI development on macOS.
    SimulateTap {
        side: Side,
        taps: u8,
    },
    SimulatePresence {
        side: Side,
        present: bool,
    },
}

/// Asynchronous events emitted up from the Pod hardware (real UART or Mock).
#[derive(Debug, Clone)]
pub enum HardwareEvent {
    FrozenLink(bool),
    SensorLink(bool),
    Temperatures(FrozenTemperatures),
    WaterTankPresent(bool),
    CapWater(CapWaterReading),
    Condensation(HubCondensation),
    TopFanRpm(u16),
    BottomFanRpm(u16),
    SolenoidAmps(f32),
    PrimingState(bool),
    RawFrozenTemps([f32; 4]),
    FlowrateTemps {
        left_c: f32,
        right_c: f32,
    },
    Ambient(AmbientReading),
    Capacitance(CapacitanceZones),
    Piezo(PiezoBatch),
    Tap(CoverTap),
    McuLog {
        source: &'static str,
        line: String,
    },
}
