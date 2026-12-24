//! chokepoint — portable native telemetry + bottleneck finder.
//! Zero-X11 binary: NVML is dlopen'd by the core crate; headless/TUI/snapshot modes.
use std::io::IsTerminal;
use std::sync::atomic::Ordering;
use std::time::Duration;

use clap::Parser;
use chokepoint_core::config::Config;
use chokepoint_core::units::TempUnit;
use chokepoint_core::{logfmt, spawn, Collector, SharedState};

mod tui;

#[derive(Parser, Debug)]
#[command(
    name = "chokepoint",
    version,
    about = "Portable hardware bottleneck telemetry (CLI/TUI/headless, zero-X11)"
)]
struct Args {
    /// Terminal dashboard (default when stdout is a TTY)
    #[arg(long)]
    tui: bool,
    /// Headless collector + logger (no UI)
    #[arg(long)]
    headless: bool,
    /// Write JSONL snapshots to FILE
    #[arg(long, value_name = "FILE")]
    log: Option<String>,
    /// Write CSV summary rows to FILE
    #[arg(long, value_name = "FILE")]
    csv: Option<String>,
    /// Auto-stop headless after N seconds
    #[arg(long, value_name = "SECS")]
    duration: Option<u64>,
    /// Sample interval ms (100-2000, default 500)
    #[arg(long, value_name = "MS", default_value_t = 500)]
    interval: u64,
    /// Simulate a machine without NVIDIA (skip NVML entirely)
    #[arg(long)]
    no_nvml: bool,
    /// Display temps in °C (default °F)
    #[arg(long)]
    celsius: bool,
    /// Rolling log cap in MB (0 = unlimited, default 256)
    #[arg(long, value_name = "MB", default_value_t = 256)]
    max_log_mb: u64,
    /// One-shot hardware snapshot: writes BASE.md + BASE.json then exits
    #[arg(long, value_name = "BASE")]
    snapshot: Option<String>,
    /// One JSON snapshot to stdout then exit
    #[arg(long)]
    once: bool,
}

fn build_cfg(a: &Args) -> Config {
    let mut cfg = Config::new();
    cfg.interval_ms = a.interval;
    cfg.clamp_interval();
    cfg.no_nvml = a.no_nvml;
    cfg.temp_unit = if a.celsius {
        TempUnit::Celsius
    } else {
        TempUnit::Fahrenheit
    };
    cfg.log_jsonl = a.log.clone();
    cfg.log_csv = a.csv.clone();
    cfg.max_log_mb = a.max_log_mb;
    cfg.duration_s = a.duration;
    cfg.snapshot = a.snapshot.clone();
    cfg
}

fn main() {
    let args = Args::parse();
    let cfg = build_cfg(&args);

    // One-shot Markdown+JSON hardware snapshot.
    if let Some(base) = &cfg.snapshot {
        let mut col = Collector::new(&cfg);
        let _ = col.sample_once(); // delta baseline
        std::thread::sleep(Duration::from_millis(cfg.interval_ms));
        let snap = col.sample_once();
        if let Err(e) = logfmt::write_snapshot_md(&snap, base, cfg.temp_unit) {
            eprintln!("snapshot write failed: {e}");
            std::process::exit(1);
        }
        println!("snapshot written: {base}.md + {base}.json");
        return;
    }

    // One JSON snapshot to stdout (also the default when not a TTY).
    if args.once
        || (!args.tui && !args.headless && args.log.is_none() && !std::io::stdout().is_terminal())
    {
        let mut col = Collector::new(&cfg);
        let _ = col.sample_once(); // delta baseline
        std::thread::sleep(Duration::from_millis(cfg.interval_ms));
        let snap = col.sample_once();
        println!(
            "{}",
            serde_json::to_string_pretty(&snap).unwrap_or_else(|_| "{}".to_string())
        );
        return;
    }

    // TUI or headless: shared collector thread + optional logger.
    let shared = SharedState::new(&cfg);
    if cfg.log_jsonl.is_some() || cfg.log_csv.is_some() {
        if let Err(e) = shared.start_logging(cfg.log_jsonl.as_deref(), cfg.log_csv.as_deref()) {
            eprintln!("log open failed: {e}");
            std::process::exit(1);
        }
    }
    let handle = spawn(shared.clone());

    if args.tui || std::io::stdout().is_terminal() {
        if let Err(e) = tui::run(&shared) {
            eprintln!("tui error: {e}");
        }
        shared.stop.store(true, Ordering::Relaxed);
        let _ = handle.join();
    } else {
        // headless: run until --duration (or forever; SIGINT ends it, ≤8 KB buffered)
        let _ = handle.join();
    }
}
