//! CLI runner for Nocturne's hand-rolled ARMv6-M (Cortex-M0) STM32F0 Frozen MCU emulator.
//!
//! Loads a local `firmware-frozen.bbin` binary supplied via `--firmware` (never committed to git),
//! boots it on our pure-Rust Cortex-M0 core, prints decoded `FW:` logs and binary replies, and
//! optionally injects host commands (`ping`, `get_temperatures`, `set_pid_mode`, `set_side`).
//!
//! SPDX-License-Identifier: GPL-3.0-only

use std::path::PathBuf;
use std::time::Instant;

use clap::Parser;
use nocturne::config::Side;
use nocturne::emu::FrozenEmulator;
use nocturne::protocol::frozen::{self, FrozenPacket};

#[derive(Parser, Debug)]
#[command(name = "nocturne-frozen-emu", about = "Pure-Rust Cortex-M0 / STM32F0 Frozen MCU emulator")]
struct Args {
    /// Path to Pod 4 `firmware-frozen.bbin` binary
    #[arg(long)]
    firmware: PathBuf,

    /// Total CPU instructions to execute (default: 5_000_000)
    #[arg(long, default_value_t = 5_000_000)]
    steps: u64,

    /// Send a host ping + get_temperatures + fast mode probe after boot
    #[arg(long)]
    probe: bool,
}

fn main() {
    let args = Args::parse();
    let bbin = std::fs::read(&args.firmware).unwrap_or_else(|e| {
        eprintln!("Failed to read firmware {:?}: {e}", args.firmware);
        std::process::exit(1);
    });

    let mut emu = FrozenEmulator::from_bbin(&bbin);
    println!(
        "Loaded {:?} ({} bytes): SP=0x{:08X} PC=0x{:08X}",
        args.firmware, bbin.len(), emu.cpu.r[13], emu.cpu.r[15]
    );

    let t0 = Instant::now();
    let chunk = 50_000u64;
    let mut done = 0u64;
    let mut probed = false;

    while done < args.steps {
        let n = chunk.min(args.steps - done);
        if let Err(e) = emu.run_steps(n) {
            eprintln!("CPU halt at step {done}: {e:?}");
            eprintln!(
                "  PC=0x{:08X} LR=0x{:08X} SP=0x{:08X} r0..r3={:08X?}",
                emu.cpu.r[15],
                emu.cpu.r[14],
                emu.cpu.r[13],
                &emu.cpu.r[0..4]
            );
            break;
        }
        done += n;

        for (port, pkt) in emu.drain_packets() {
            match pkt {
                FrozenPacket::Message { raw, .. } => println!("[{port}] {raw}"),
                other => println!("[{port}] PKT: {other:?}"),
            }
        }

        if args.probe && !probed && done >= 500_000 {
            probed = true;
            println!("--- Injecting host ping + get_temperatures + set_pid_mode(fast=true) + set_side(right, 55°F) ---");
            emu.send_host_frame(&frozen::ping());
            emu.send_host_frame(&frozen::get_temperatures());
            emu.send_host_frame(&frozen::set_pid_mode(true));
            emu.send_host_frame(&frozen::set_target_temperature(Side::Right, true, 1278));
        }
    }

    let dt = t0.elapsed().as_secs_f64();
    let mips = (emu.cpu.instructions as f64 / 1e6) / dt.max(1e-6);
    println!(
        "\nDone: {} insns ({} cycles, {} SysTicks) in {:.3}s ({:.1} MIPS)",
        emu.cpu.instructions, emu.cpu.cycles, emu.bus.systick_count, dt, mips
    );
    println!(
        "Final PC=0x{:08X} LR=0x{:08X} SP=0x{:08X} NVIC_ISER=0x{:08X} SYSCFG=0x{:08X}",
        emu.cpu.r[15], emu.cpu.r[14], emu.cpu.r[13], emu.bus.nvic_iser, emu.bus.syscfg_cfgr1
    );
    println!("  r0..r7={:08X?}", &emu.cpu.r[0..8]);
    if !emu.bus.i2c1.seen_addrs.is_empty() || !emu.bus.i2c2.seen_addrs.is_empty() {
        let mut addrs: Vec<String> = emu
            .bus
            .i2c1
            .seen_addrs
            .iter()
            .chain(emu.bus.i2c2.seen_addrs.iter())
            .map(|(b, a, ack)| format!("i2c{b}:0x{a:02X}({})", if *ack { "ACK" } else { "NACK" }))
            .collect();
        addrs.sort();
        println!("I2C devices probed: {}", addrs.join(", "));
    }
    if !emu.bus.unmodeled_bases.is_empty() {
        let bases: Vec<String> = emu
            .bus
            .unmodeled_bases
            .iter()
            .map(|b| format!("0x{b:08X}"))
            .collect();
        println!("Unmodeled MMIO bases touched: {}", bases.join(", "));
    }
}
