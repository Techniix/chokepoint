<div align="center">
  <img src="assets/chokepoint-icon-512.png" alt="Chokepoint" width="96" />

  # Chokepoint

  **Find out what is holding your Linux machine back.**
  Live GPU, CPU, memory, storage, network and PCIe telemetry, with a plain-language
  answer to one question: *what is the bottleneck?*

  [![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)
  ![Platform](https://img.shields.io/badge/platform-linux--x86__64-lightgrey)
  ![Deps](https://img.shields.io/badge/runtime%20deps-libc%20only-success)

</div>

![Desktop window, overview tab](docs/images/gui-overview.png)

- [What it does](#what-it-does)
- [Quick start](#quick-start)
- [Profile a command](#profile-a-command)
- [Desktop window](#desktop-window)
- [Terminal dashboard](#terminal-dashboard)
- [Command-line reference](#command-line-reference)
- [What it detects](#what-it-detects)
- [Hardware support](#hardware-support)
- [Logs and reports](#logs-and-reports)
- [Building from source](#building-from-source)

## What it does

Most monitors show you numbers. Chokepoint compares them with what the hardware can
do, names the limit, explains what it means, and points at the process behind it. It
also keeps score over time, so you can see what limited a whole build, game or
training run and not only the last half second.

- **One portable folder.** No install, no package manager, no root.
- **Three ways to use it:** a desktop window, a terminal dashboard, and
  headless/scripted modes. All three share one detection engine.
- **Degrades cleanly.** Whatever a machine cannot provide is listed as a note, not an
  error.
- **Light.** The headless collector uses about 0.5% of one CPU core at the default
  500 ms interval (measured on a 2-thread VM without a GPU).

## Quick start

Download the release tarball, or [build it](#building-from-source), then:

```sh
tar xzf chokepoint-linux-x86_64.tar.gz
cd chokepoint-linux-x86_64
./run.sh           # terminal dashboard
./run.sh --gui     # desktop window (X11 or Wayland)
```

To add the window to your application menu, run `./install-desktop.sh`
(`--remove` undoes it).

## Profile a command

Put any command after `--`. Chokepoint watches the machine while it runs, then says
what limited it:

```console
$ ./run.sh --celsius -- cargo build --release

Chokepoint session: 32.5 s, 65 samples
Main limit: CPU, 86% of the time.
Every core is busy. Fewer parallel jobs or a faster CPU will help; a faster disk or GPU will not.

   86%  CPU                          worst: CPU saturated (96% of 2 threads, PSI some 1%)
                                     top process: rustc [7681] 196% CPU
   14%  unconstrained

Peaks: CPU 100% (avg 93%)  RAM 809 MiB  disk 413 MB/s  net 0.0 MB/s
```

The summary goes to stderr and the command's exit status is passed through, so this
works inside scripts. Add `--report FILE` to keep a copy.

## Desktop window

| Tab | Shows |
|-----|-------|
| Overview | Load meters, the current limit explained, this session so far, all main tables |
| GPU | Utilization, VRAM, temperature, power and PCIe traffic over time |
| CPU + Memory | Total and busiest core, per-core bars, RAM and swap |
| Storage, Network | Per-device tables and throughput plots |
| Processes | Sortable, filterable process list with disk and GPU use |
| Session | How long each limit was active, worst case, top process, peaks |
| Log | Start and stop recording to a file |

**Pause** freezes the display while collecting continues. The interval and °F/°C can
be changed at any time.

![GPU tab](docs/images/gui-gpu.png)

![CPU and memory tab](docs/images/gui-cpu.png)

![Processes tab](docs/images/gui-processes.png)

![Session tab](docs/images/gui-session.png)

<sub>Screenshots were taken in a virtual machine during a real compile. The GPU shown
is simulated with <a href="tools/mock-nvml.c">tools/mock-nvml.c</a>; everything else
is measured.</sub>

## Terminal dashboard

![Terminal dashboard](docs/images/tui-overview.png)

Works over SSH and fits an 80x24 terminal.

| Key | Action |
|-----|--------|
| `1`–`6`, `Tab`, arrows | Switch view |
| `p`, `Space` | Pause the display |
| `+` / `-` | Longer / shorter sample interval |
| `s` | Sort processes by CPU, memory, disk or GPU |
| `l` | Start / stop JSONL logging |
| `r` | Reset session statistics |
| `u` | Switch °F / °C |
| `?` | Help |
| `q`, `Esc`, `Ctrl-C` | Quit and print the session summary |

## Command-line reference

`chokepoint` (also what `run.sh` starts without `--gui`):

| Flag | Description |
|------|-------------|
| `-- COMMAND` | Run a command and report what limited it |
| `--tui` | Terminal dashboard (default on a terminal) |
| `--headless` | Collect and log without a UI |
| `--log FILE` | Write JSONL snapshots to `FILE` |
| `--csv FILE` | Write CSV summary rows to `FILE` |
| `--report FILE` | Also write the end-of-run summary to `FILE` |
| `--duration SECS` | Stop a headless run after *N* seconds |
| `--interval MS` | Sample interval, 100–2000 ms (default 500) |
| `--snapshot BASE` | Write one hardware report to `BASE.md` and `BASE.json`, then exit |
| `--once` | Print one JSON snapshot, then exit (default when piped) |
| `--no-nvml` | Behave as if there were no NVIDIA GPU |
| `--celsius` | Temperatures in °C (default °F) |
| `--max-log-mb MB` | Size cap per log file (default 256, `0` = unlimited) |

`chokepoint-gui` accepts `--celsius`, `--no-nvml`, `--interval MS`, `--jsonl PATH`
and `--tab NAME`.

## What it detects

| Limit | Reported when |
|-------|---------------|
| CPU | 90% of all threads busy, or 80% with tasks waiting for a core |
| Single CPU core | One thread flat out for 2 s while the CPU as a whole is not busy |
| Memory | Tasks stalled waiting for memory (kernel PSI) |
| I/O wait | All tasks stalled waiting for storage (kernel PSI) |
| Disk bandwidth | An NVMe drive near the practical limit of its PCIe link |
| Disk latency | A drive 90% busy with requests taking 25 ms or more |
| Network link | A link with a known speed at 90% in one direction |
| GPU compute | GPU at 95% or more |
| GPU memory bandwidth | GPU and its memory controller both near maximum |
| GPU power limit | GPU under load and held at its power limit. Normal at full load |
| GPU throttling | Thermal, hardware-slowdown or power-brake reasons active |
| GPU PCIe link | 80% of the slot's bandwidth in one direction |
| PCIe errors | New uncorrectable errors since the last sample |

Several limits can be active at once. The banner names the two most severe.

## Hardware support

| | Source | Notes |
|---|---|---|
| NVIDIA GPUs | `libnvidia-ml`, loaded at runtime | Needs the NVIDIA kernel driver, not nouveau |
| AMD GPUs | `amdgpu` sysfs files | No PCIe rates, throttle reasons or per-process VRAM. Tested against a simulated sysfs tree only; reports from real cards are welcome |
| Intel GPUs | not supported yet | |
| Everything else | `/proc` and `/sys` | Linux with PSI (4.20 or newer) for the stall-based limits |

Disk I/O of other users' processes is visible only to root. Wi-Fi has no fixed link
speed, so it cannot be reported as saturated. DDR bandwidth is not measured yet.

Release builds run on x86-64 distributions with glibc 2.29 or newer (Ubuntu 20.04,
Debian 11 and later).

## Logs and reports

```sh
./run.sh --headless --log run.jsonl --csv run.csv --duration 60
./run.sh --once | jq .banner
./run.sh --snapshot report
```

- **JSONL** has one complete snapshot per line, including every active limit with a
  stable `kind`, its `resource`, `culprit` and `advice`.
- **CSV** has one summary row per sample.
- When a file reaches `--max-log-mb` it is renamed to `FILE.1` and a new one starts.
- `Ctrl-C` ends a headless run cleanly and prints the session summary.

## Building from source

Requires a stable Rust toolchain. The GUI needs X11/Wayland development headers; the
CLI does not.

```sh
cargo build --release
cargo test --workspace
# binaries: target/release/chokepoint  and  target/release/chokepoint-gui
```

A plain build only runs on systems with the same or a newer glibc than yours. For a
tarball to share, use the script, which targets an old glibc and checks the result:

```sh
pip install ziglang && cargo install cargo-zigbuild
scripts/build-dist.sh
```

To work on the GPU screens without an NVIDIA card, see
[`tools/mock-nvml.c`](tools/mock-nvml.c).

```
crates/
  core/   chokepoint-core    collectors, bottleneck engine, session statistics, loggers
  cli/    chokepoint         terminal dashboard, headless mode, command profiling
  gui/    chokepoint-gui     desktop window (eframe / egui)
dist/     files that go into the tarball
scripts/  release build
tools/    simulated NVIDIA library for development
```

## License

MIT — see [LICENSE](LICENSE).
