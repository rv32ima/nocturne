//! Pod 3/4 I2C bus (`/dev/i2c-1`) drivers:
//! - IS31FL3194 3-channel RGB LED at `0x53` (BRG channel wiring).
//! - PCAL6416A 16-bit GPIO expander at `0x20` (`Port 1 Pin 1` = `SensorPower` rail).
//! SPDX-License-Identifier: GPL-3.0-only

use std::path::Path;

pub fn set_rgb(bus_path: &Path, enabled: bool, rgb: [u8; 3], brightness: u8) -> Result<(), String> {
    let scale = f32::from(brightness) / 255.0;
    let r = (f32::from(rgb[0]) * scale).round() as u8;
    let g = (f32::from(rgb[1]) * scale).round() as u8;
    let b = (f32::from(rgb[2]) * scale).round() as u8;
    set_rgb_impl(bus_path, enabled, r, g, b)
}

/// Control the cover Sensor MCU power rail via PCAL6416A (`0x20`, Port 1 Pin 1, active-high).
/// Leaves all other expander pins (including Frozen reset/comm) completely untouched.
pub fn set_sensor_power(bus_path: &Path, enabled: bool) -> Result<(), String> {
    set_sensor_power_impl(bus_path, enabled)
}

#[cfg(target_os = "linux")]
fn set_rgb_impl(bus_path: &Path, enabled: bool, r: u8, g: u8, b: u8) -> Result<(), String> {
    use i2cdev::core::I2CDevice;
    use i2cdev::linux::LinuxI2CDevice;

    const I2C_ADDR: u16 = 0x53;
    const REG_OP_CONFIG: u8 = 0x01;
    const REG_OUT_CONFIG: u8 = 0x02;
    const REG_CURRENT_BAND: u8 = 0x03;
    const REG_B_LEVEL: u8 = 0x10;
    const REG_R_LEVEL: u8 = 0x21;
    const REG_G_LEVEL: u8 = 0x32;
    const REG_UPDATE: u8 = 0x40;

    let mut dev = LinuxI2CDevice::new(bus_path, I2C_ADDR).map_err(|e| e.to_string())?;
    let mut write_reg = |reg: u8, val: u8| -> Result<(), String> {
        dev.write(&[reg, val]).map_err(|e| e.to_string())
    };

    write_reg(REG_OP_CONFIG, 0x01)?;
    let band = 0b10u8; // 30 mA max band
    write_reg(REG_CURRENT_BAND, (band << 4) | (band << 2) | band)?;
    let out_mask = if enabled { 0b111 } else { 0 };
    write_reg(REG_OUT_CONFIG, out_mask)?;

    if enabled {
        write_reg(REG_R_LEVEL, r)?;
        write_reg(REG_G_LEVEL, g)?;
        write_reg(REG_B_LEVEL, b)?;
    } else {
        write_reg(REG_R_LEVEL, 0)?;
        write_reg(REG_G_LEVEL, 0)?;
        write_reg(REG_B_LEVEL, 0)?;
    }
    write_reg(REG_UPDATE, 0xC5)?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn set_sensor_power_impl(bus_path: &Path, enabled: bool) -> Result<(), String> {
    use i2cdev::core::I2CDevice;
    use i2cdev::linux::LinuxI2CDevice;

    const PCAL6416A_ADDR: u16 = 0x20;
    const REG_OUTPUT_PORT_1: u8 = 0x03;
    const REG_CONFIG_PORT_1: u8 = 0x07;
    const SENSOR_POWER_BIT: u8 = 1 << 1;

    let mut dev = LinuxI2CDevice::new(bus_path, PCAL6416A_ADDR).map_err(|e| e.to_string())?;
    // Ensure Port 1 Pin 1 is configured as output (0 = output).
    let cfg = dev
        .smbus_read_byte_data(REG_CONFIG_PORT_1)
        .map_err(|e| e.to_string())?;
    if cfg & SENSOR_POWER_BIT != 0 {
        dev.smbus_write_byte_data(REG_CONFIG_PORT_1, cfg & !SENSOR_POWER_BIT)
            .map_err(|e| e.to_string())?;
    }
    let out = dev
        .smbus_read_byte_data(REG_OUTPUT_PORT_1)
        .map_err(|e| e.to_string())?;
    let next = if enabled {
        out | SENSOR_POWER_BIT
    } else {
        out & !SENSOR_POWER_BIT
    };
    dev.smbus_write_byte_data(REG_OUTPUT_PORT_1, next)
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn set_rgb_impl(bus_path: &Path, enabled: bool, r: u8, g: u8, b: u8) -> Result<(), String> {
    tracing::debug!(
        path = %bus_path.display(),
        enabled,
        r,
        g,
        b,
        "I2C LED stub (non-Linux host)"
    );
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn set_sensor_power_impl(bus_path: &Path, enabled: bool) -> Result<(), String> {
    tracing::debug!(
        path = %bus_path.display(),
        enabled,
        "I2C SensorPower stub (non-Linux host)"
    );
    Ok(())
}
