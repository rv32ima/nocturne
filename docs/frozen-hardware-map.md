# Pod 4 Frozen MCU Hardware Map (STM32F091)

Clean-room hardware reference for the Eight Sleep Pod 4 **Frozen** thermal-control MCU, verified against live hardware telemetry and Nocturne's STM32F091 emulator (`nocturne-frozen-emu`).

## 1. Silicon & Memory Map

- **MCU**: STM32F091xC (ARMv6-M Cortex-M0, 48 MHz, 256 KB Flash, 32 KB SRAM, `SP = 0x2000_8000`)
- **Flash Layout**:
  - `0x0800_0000 .. 0x0800_9FFF` (40 KB): Stock serial bootloader (**NEVER erase or overwrite** — guarantees unbrickable UART recovery via `/dev/ttyS1` + `PCAL6416A` hard reset).
  - `0x0800_A000 .. 0x0800_A07F` (128 B): Unsigned `.bbin` image header:
    - `0x00..0x04`: Magic `0x88888888`
    - `0x0C..0x10`: Body length (`file_len - 0x80`, big-endian)
    - `0x10..0x14`: Plain zlib `CRC32(body[0x80..])` (no cryptographic signature)
    - `0x14..0x2B`: TLV metadata (semver, 4-byte git SHA, load address `0x0800_A000`)
    - `0x2C..0x7F`: `0xFF` padding
  - `0x0800_A080 .. 0x0803_EFFF` (~212 KB): Application vector table & code (vectors copied to SRAM `0x2000_0000` and remapped via `SYSCFG->CFGR1 = 3`).
  - `0x0803_F000 .. 0x0803_F7FF` (2 KB): Factory `cal_info` TinyCBOR map (`tempLeft`, `tempRight`, `tempHeatsink`, `tempAmbient` 8-byte DS18B20 ROM IDs + `cwEmpty`/`cwFull` float32 — **NEVER erase**).
  - `0x0803_F800 .. 0x0803_FFFF` (2 KB): Factory `HWINFO` metadata (`devicesn`, `pn`, `sku`, `hwrev`, `factoryline`, `datecode` — **NEVER erase**).

## 2. Serial, 1-Wire & I2C Buses

| Peripheral | Pins | Parameters | Attached Devices |
| --- | --- | --- | --- |
| `USART1` (`0x4001_3800`, IRQ 27) | `PA9` TX, `PA10` RX (`AF1`) | `38400 8N1` | Host control link (`/dev/ttyS1`, HDLC-framed binary + `FW:` logs) |
| `USART2` (`0x4000_4400`, IRQ 28) | `PA2` TX, `PA3` RX | `9600 8N1` | Auxiliary UART (idle on Pod 4) |
| Bit-banged 1-Wire | `PB15` (open-drain) | Standard 1-Wire (`482 µs` reset) | 4x DS18B20 (`tempLeft`, `tempRight`, `tempHeatsink`, `tempAmbient`) |
| Hardware `I2C2` (`0x4000_5800`) | `PB10` / `PB11` (`AF1`) | Standard/Fast I2C | `AD5121` pump buck digipots: `0x2C` (Left), `0x2F` (Right) |
| Bit-banged SW-I2C (`bus 0`) | `PB11` SCL, `PB10` SDA | Open-drain bit-bang | TI `FDC1004` (`0x50`, capwater), `SHT3x` (`0x44`), flowrate probes |

## 3. TEC H-Bridges, Pumps, Fans & Safety GPIOs

### TEC H-Bridges (25 kHz PWM + `INA`/`INB` Full Bridge)

Each zone uses a single 25 kHz PWM pin plus `INA`/`INB` bridge-direction GPIOs (`(1, 0)` = heat, `(0, 1)` = cool, `(1, 1)` = brake, `(0, 0)` = coast — zero shoot-through state), with a mandatory **100 ms zero-PWM dead-time** when reversing between heating and cooling:

| Zone | PWM (`arr = 1919`, 25 kHz) | `INA` GPIO | `INB` GPIO | Current Sense (`ADC1`) |
| --- | --- | --- | --- | --- |
| Left | `TIM3_CH1` (`PB4`, `AF1`) | `PB3` | `PB8` | `ADC_CH4` (`PA4`, bidirectional, `Vref/2 = 0 A`) |
| Right | `TIM3_CH2` (`PB5`, `AF1`) | `PB2` | `PB9` | `ADC_CH5` (`PA5`, bidirectional, `Vref/2 = 0 A`) |

### Pumps

| Zone | Enable GPIO | Buck Trim (`I2C2`) | Voltage Sense | Current Sense (healthy `0.10–1.50 A`) |
| --- | --- | --- | --- | --- |
| Left | `PB6` | `AD5121` @ `0x2C` | `ADC_CH9` (`PB1`) | `ADC_CH8` (`PB0`) |
| Right | `PB7` | `AD5121` @ `0x2F` | `ADC_CH6` (`PA6`) | `ADC_CH7` (`PA7`) |

### Fans, Valves & Interlocks

| Subsystem | Control / Input Pin | Details |
| --- | --- | --- |
| Bottom Fan PWM | `TIM1_CH1` (`PA8`, `AF2`, `arr = 47999`, `1 kHz`) | 2 pulses/rev tach via `EXTI` (`IRQ 7`) |
| Top Fan PWM | `TIM1_CH4` (`PA11`, `AF2`, `arr = 47999`, `1 kHz`) | 2 pulses/rev tach via `EXTI13` (`PB13`, `IRQ 7`) |
| Auxiliary PWM | `TIM14_CH1` (`PA7`, `AF4`, `1 kHz`), `TIM15_CH1` (`PB14`, `AF1`, `25 kHz`) | Configured in PWM table (`0x0801_B118`) |
| Float Valve | `PA12` (GPIO out) | Current sense on `ADC_CH3` (`PA3`) |
| Priming Solenoid | `PA1` (GPIO out) | Current sense on `ADC_CH0` (`PA0`) |
| Water Tank Level Switch | `PC15` (GPIO in) | Reservoir full/empty reed switch |
| Hub Leak Detector | `PC14` (GPIO in) | Triggers `[hub-leaks]` safety lockout |

## 4. `ADC1` Circular DMA Map (`0x4001_2400`, `DMA1_Ch1 -> 0x2000_0784`)

`ADC1->CHSELR = 0x303FF` (`CONT=1`, `DMAEN=1`, `DMACFG=1`), 12 half-word slots continuously scanned:

| DMA Slot | ADC Channel | Pin | Signal |
| --- | --- | --- | --- |
| 0 | `CH0` | `PA0` | Priming solenoid current |
| 1 | `CH1` | `PA1` | Auxiliary / board ID |
| 2 | `CH2` | `PA2` | Unused on Pod 4 (`USART2_TX`) |
| 3 | `CH3` | `PA3` | Float valve current |
| 4 | `CH4` | `PA4` | Left TEC bidirectional current (`Vref/2 = 0 A`) |
| 5 | `CH5` | `PA5` | Right TEC bidirectional current (`Vref/2 = 0 A`) |
| 6 | `CH6` | `PA6` | Right pump rail voltage |
| 7 | `CH7` | `PA7` | Right pump current |
| 8 | `CH8` | `PB0` | Left pump current |
| 9 | `CH9` | `PB1` | Left pump rail voltage |
| 10 | `CH16` | internal | STM32F091 die temperature (`TS_CAL1/2`) |
| 11 | `CH17` | internal | `VREFINT` (`3.3 V` calibrated via `0x1FFF_F7BA`) |

## 5. Mandatory Safety Invariants for Custom Firmware

1. **Zero bootloader / calibration writes**: Never unlock or erase `0x0800_0000..0x0800_9FFF` or `0x0803_F000..0x0803_FFFF`.
2. **H-bridge direction-reversal dead-time**: Always force PWM to `0` (`(1, 1)` brake or `(0, 0)` coast) and wait `>= 100 ms` before flipping `INA`/`INB` (`PB3`/`PB8`, `PB2`/`PB9`).
3. **Pump-before-TEC interlock**: TEC PWM must stay `0` (brake/coast) whenever pump current is outside `0.10–1.50 A`, any DS18B20 read is invalid/stale, leak sensor (`PC14`) trips, or host heartbeat times out.
4. **Heatsink & COP protection**: Pre-ramp fans on demand, enforce optimal-COP current limiting as `ΔT` grows, and hard-cut TEC drive above `~55–60 °C` heatsink sensor (`~65–75 °C` TEC hot junction).
5. **Hardware watchdog (`IWDG`)**: Kick `IWDG` only from the healthy main control loop; reset defaults must immediately de-energize both TECs, pumps, and solenoids.
