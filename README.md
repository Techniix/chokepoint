<div align="center">
  <img src="assets/chokepoint-icon-512.png" alt="Chokepoint" width="96" />

  # Chokepoint

  **Portable hardware bottleneck finder for Linux.**
  GPU · storage · PCIe · memory · CPU telemetry with live bottleneck detection —
  a native Rust CLI/TUI and a desktop GUI, zero runtime dependencies.

  [![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)
  ![Platform](https://img.shields.io/badge/platform-linux--x86__64-lightgrey)
  ![Deps](https://img.shields.io/badge/runtime%20deps-libc%20only-success)

</div>

---

## What is Chokepoint?

Chokepoint is a self-contained hardware telemetry and bottleneck-detection tool.
It samples your GPUs (via `dlopen`'d NVML), storage, PCIe lanes, memory, and CPU,
runs a bottleneck engine that flags what is constraining the system *right now*,
and presents the result as a live terminal dashboard, a desktop window, or a
one-shot JSON / Markdown snapshot.

It is built to be **thrown at a bare-metal box over a USB stick**: no install, no
package manager, no runtime dependencies beyond `libc`. NVML is loaded at runtime
with `dlopen`, so the binary degrades cleanly on machines with no NVIDIA GPU
instead of failing to start.

## Features

- **GPU telemetry** — SM & memory-controller utilization, VRAM, temperature, power
  draw vs. limit, clocks, throttle reasons, PCIe RX/TX, NVLink link state, and
  per-process VRAM.
- **Storage** — per-device MB/s, IOPS, await, queue depth, and utilization; NVMe
  current-vs-max link speed and temperature.
- **PCIe** — current vs. maximum link width/speed per lane, AER correctable /
  uncorrectable error counters, and below-max flagging.
- **Memory & CPU** — total / available / cached / shmem, swap, PSI pressure, NUMA
  topology, and aggregate + per-core CPU.
- **Bottleneck engine** — classifies the active constraint (GPU, storage, PCIe,
  memory, or DDR bandwidth) and surfaces a plain-language banner.
- **Three interfaces** — `chokepoint` (CLI / TUI / headless logger),
  `chokepoint-gui` (eframe desktop window), and `--snapshot` / `--once` for
  one-shot reports.
- **Portable & unprivileged** — runs as any user; root-only sources degrade to
  honest badges instead of errors.

## Quick start

Grab the latest release tarball, extract it, and run:

```sh
tar xzf chokepoint-linux-x86_64.tar.gz
cd chokepoint-linux-x86_64
./run.sh
```

`./run.sh` opens the TUI dashboard. Other modes:

```sh
./run.sh --gui                                        # desktop window (X11 / Wayland)
./run.sh --snapshot report                            # one-shot report.md + report.json
./run.sh --once                                       # single JSON snapshot to stdout
./run.sh --headless --log out.jsonl --duration 60     # 60 s of JSONL logging
```

> **Bare-metal test:** if `./run.sh` paints a dashboard, it works. There is no setup.

## Command-line flags

`chokepoint` (the CLI/TUI/headless binary):

| Flag | Description |
|------|-------------|
| `--tui` | Terminal dashboard (default when stdout is a TTY) |
| `--headless` | Headless collector + logger (no UI) |
| `--log <FILE>` | Write JSONL snapshots to `FILE` |
| `--csv <FILE>` | Write CSV summary rows to `FILE` |
| `--duration <SECS>` | Auto-stop headless after *N* seconds |
| `--interval <MS>` | Sample interval, 100–2000 ms (default 500) |
| `--snapshot <BASE>` | One-shot snapshot → `BASE.md` + `BASE.json`, then exit |
| `--once` | One JSON snapshot to stdout, then exit |
| `--no-nvml` | Simulate a machine with no NVIDIA GPUs |
| `--celsius` | Temperatures in °C (default °F; `u` toggles in the TUI) |
| `--max-log-mb <MB>` | Rolling log cap (default 256, `0` = unlimited) |

The desktop GUI is a separate binary (`chokepoint-gui`), launched with
`./run.sh --gui`.

**TUI keys:** `1`–`4` or `Tab`/`t` switch views · `u` toggles °F/°C · `l` toggles
logging · `q` quits.

## Building from source

Requires a stable Rust toolchain (edition 2021). The GUI needs X11/Wayland
development headers; the CLI/TUI does not.

```sh
cargo build --release
# binaries: target/release/chokepoint  and  target/release/chokepoint-gui
```

Workspace layout:

```
crates/
  core/   chokepoint-core    shared collectors, ring buffer, bottleneck engine, loggers
  cli/    chokepoint         CLI / TUI / headless binary (ratatui + crossterm)
  gui/    chokepoint-gui     desktop GUI (eframe / egui)
```

## Portability

- **Runs on** any x86-64 glibc Linux, unprivileged, with no installation step.
- **Dependencies:** `libc`, `libm`, `libdl`, `libpthread`, `libgcc_s` only. NVML is
  `dlopen`'d at runtime, never linked.
- **Degrades gracefully:** root-only sources (other-user process I/O, PMU DDR
  counters) and machines without NVIDIA GPUs show honest badges rather than errors.

## License

MIT — see [LICENSE](LICENSE).