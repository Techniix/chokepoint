//! chokepoint — portable native telemetry + bottleneck finder.
//! Zero-X11 binary: NVML is dlopen'd by the core crate; headless/TUI/snapshot modes.
use std::io::{IsTerminal, Write};
use std::os::unix::process::ExitStatusExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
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
    about = "Shows what is holding this machine back right now, or during a command",
    after_help = "Examples:\n  chokepoint                         live dashboard\n  chokepoint -- make -j8             run a command, then report what limited it\n  chokepoint --headless --log a.jsonl --duration 60\n  chokepoint --once | jq .banner"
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
    /// Also write the end-of-run summary to FILE
    #[arg(long, value_name = "FILE")]
    report: Option<String>,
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
    /// Run COMMAND, watch the machine meanwhile, report what limited it
    #[arg(last = true, value_name = "COMMAND")]
    command: Vec<String>,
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

/// Set by Ctrl-C / SIGTERM so headless runs end cleanly and print their summary.
static INTERRUPTED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    INTERRUPTED.store(true, Ordering::Relaxed);
}

fn catch_signals() {
    let handler = on_signal as extern "C" fn(libc::c_int);
    // SAFETY: the handler only stores to an atomic.
    unsafe {
        libc::signal(libc::SIGINT, handler as libc::sighandler_t);
        libc::signal(libc::SIGTERM, handler as libc::sighandler_t);
    }
}

fn fail(msg: impl std::fmt::Display) -> ! {
    eprintln!("chokepoint: {msg}");
    std::process::exit(1);
}

/// Session summary to stderr (stdout may belong to a pipe or to the profiled
/// command) and, with --report, to a file.
fn finish(shared: &SharedState, cfg: &Config, report: Option<&str>) {
    let Ok(session) = shared.session.lock() else { return };
    let text = session.render(cfg.temp_unit);
    eprintln!("\n{text}");
    if let Some(e) = shared.log_error.lock().ok().and_then(|e| e.clone()) {
        eprintln!("{e}");
    }
    if let Some(p) = report {
        match std::fs::write(p, &text) {
            Ok(()) => eprintln!("report written: {p}"),
            Err(e) => fail(format!("cannot write {p}: {e}")),
        }
    }
}

/// `chokepoint -- make -j8`: sample while the command runs, then say what
/// limited it. Exits with the command's own status.
fn profile_command(cmd: &[String], shared: &Arc<SharedState>) -> i32 {
    // The child shares our process group, so Ctrl-C reaches it directly; we only
    // have to outlive it.
    let mut child = match std::process::Command::new(&cmd[0]).args(&cmd[1..]).spawn() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("chokepoint: cannot run {}: {e}", cmd[0]);
            return 127;
        }
    };
    let collector = spawn(shared.clone());
    let status = child.wait();
    shared.stop.store(true, Ordering::Relaxed);
    let _ = collector.join();
    match status {
        Ok(s) => s.code().unwrap_or_else(|| 128 + s.signal().unwrap_or(0)),
        Err(e) => fail(format!("lost track of {}: {e}", cmd[0])),
    }
}

fn main() {
    let args = Args::parse();
    let cfg = build_cfg(&args);

    // One-shot modes.
    if cfg.snapshot.is_some() || args.once {
        let mut col = Collector::new(&cfg);
        let _ = col.sample_once(); // delta baseline
        std::thread::sleep(Duration::from_millis(cfg.interval_ms));
        let snap = col.sample_once();
        if let Some(base) = &cfg.snapshot {
            if let Err(e) = logfmt::write_snapshot_md(&snap, base, cfg.temp_unit) {
                fail(format!("snapshot write failed: {e}"));
            }
            println!("snapshot written: {base}.md + {base}.json");
        } else {
            print_json(&snap);
        }
        return;
    }

    let tty = std::io::stdout().is_terminal();
    let profiling = !args.command.is_empty();
    // Piped with nothing else asked for: behave like --once.
    if !profiling && !args.tui && !args.headless && args.log.is_none() && args.csv.is_none() && !tty {
        let mut col = Collector::new(&cfg);
        let _ = col.sample_once();
        std::thread::sleep(Duration::from_millis(cfg.interval_ms));
        print_json(&col.sample_once());
        return;
    }

    // Everything else runs the collector thread, with optional logging.
    let shared = SharedState::new(&cfg);
    if cfg.log_jsonl.is_some() || cfg.log_csv.is_some() {
        if let Err(e) = shared.start_logging(cfg.log_jsonl.as_deref(), cfg.log_csv.as_deref()) {
            fail(format!("log open failed: {e}"));
        }
    }

    if profiling {
        catch_signals();
        let code = profile_command(&args.command, &shared);
        if code != 127 {
            finish(&shared, &cfg, args.report.as_deref());
        }
        std::process::exit(code);
    }

    // --headless wins even on a terminal; it used to open the dashboard there.
    let headless = args.headless || (!args.tui && !tty);
    let handle = spawn(shared.clone());
    if headless {
        catch_signals();
        while !handle.is_finished() {
            if INTERRUPTED.load(Ordering::Relaxed) {
                shared.stop.store(true, Ordering::Relaxed);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    } else if let Err(e) = tui::run(&shared) {
        eprintln!("tui error: {e}");
    }
    shared.stop.store(true, Ordering::Relaxed);
    let _ = handle.join();
    finish(&shared, &cfg, args.report.as_deref());
}

fn print_json(snap: &chokepoint_core::types::Snapshot) {
    // Ignore a closed pipe (`chokepoint --once | head`) instead of panicking.
    let text = serde_json::to_string_pretty(snap).unwrap_or_else(|_| "{}".to_string());
    let _ = writeln!(std::io::stdout(), "{text}");
}
