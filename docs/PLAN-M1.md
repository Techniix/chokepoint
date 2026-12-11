# Chokepoint — M1 Plan (approved by Drew 2026-12-11)

Portable native Linux telemetry + bottleneck finder. Rust, zero web wrappers, zero runtime deps beyond ubiquitous libs. USB-tarball portable.

## Architecture (Drew-approved fixes)
- Cargo workspace, **two binaries**:
  - `chokepoint` (crates/cli) — **zero X11/GL/NVML hard links**: CLI + TUI (ratatui) + headless JSONL/CSV logger + `--snapshot`. NVML via `dlopen` (libloading), degrades cleanly; `--no-nvml` simulation flag.
  - `chokepoint-gui` (crates/gui) — eframe/egui desktop GUI (dark, °F default, °F/°C toggle). Full 5-tab layout + plots = M2; M1 ships a working minimal window so the P620 launch+screenshot gate can run.
- `crates/core` — shared lib: collectors, ring buffer, bottleneck engine, loggers. No GL/X11.
- Tarball-primary (`dist/chokepoint-linux-x86_64/` + `run.sh` + `README.txt`); AppImage skipped for now.

## Box safety (standing)
- Builds: `nice -n 10` + `ionice -c3`. Never touch :8080, :8082, ergo-pull.service, staged gateway update.

## M1 scope (this milestone)
1. Core collector thread, configurable interval (default 500 ms, clamp 100–2000), ring-buffer snapshots.
2. Collectors (all non-root-first, graceful badges for gated items):
   - GPU via dlopen'd NVML: SM%/mem-controller%, VRAM, temp °F, power vs limit, clocks, throttle reasons, PCIe RX/TX MB/s, NVLink link state/count (throughput N/A on this driver — honest badge), per-GPU process VRAM, BDF join to sysfs.
   - Storage: /proc/diskstats deltas → MB/s, IOPS, await, queue depth, util%; NVMe current-vs-max link + hwmon temp; mounts; mdstat presence.
   - Memory: meminfo (total/avail/buffer/cache/Shmem/swap/dirty), vmstat pgpgin/out churn, PSI mem, NUMA node count.
   - CPU: per-core % (48), avg MHz, k10temp pkg temp, loadavg, ctxt/s, PSI cpu+io.
   - Network: per-iface MB/s + Gbps, link speed, drops/errors, phys vs virtual classification; IB presence badge.
   - PCIe lane map: auto-discovered high-bandwidth endpoints (GPU/NVMe/NIC classes) w/ NUMA, current-vs-max Gen×Width, below-max flag, AER counter deltas.
   - Processes: top table w/ per-proc CPU%, RSS, disk R/W MB/s (/proc/pid/io — own-user without sudo, badged), GPU VRAM join.
3. Bottleneck engine: live-vs-ceiling rules (PCIe saturation %, NVMe link/latency bound, PSI stalls, GPU throttle/compute bound) → top-2 plain-English banner or "Idle / Unconstrained". DDR-PMU rule disabled on this box (no amd_df PMU + paranoid=4 → badged); STREAM measured ceiling arrives in M2.
4. Logging: JSONL (one snapshot/line) + flat CSV summary, rolling size cap, `--duration`, `--snapshot FILE` (Markdown+JSON hardware report).
5. Units: °F default, --celsius / 'u' toggle.
6. Verification gates (§4 of spec, M1 subset):
   - `ldd target/release/chokepoint` → only libc/libm/libdl/libpthread/libgcc_s (NO X11/GL/NVML).
   - Live collector reads 7 GPUs, PCIe links, NVMe, RAM/Shmem, net cleanly.
   - `--headless --log /tmp/chokepoint_test.jsonl --duration 5` → valid JSONL.
   - `--no-nvml` clean degradation.
   - Parser unit tests (diskstats/psi/link-speed/bottleneck rules) via `cargo test`.
   - GUI gate (when wired): launch on :0/P620 + scrot screenshot verify.

## M2 (next milestone, not now)
STREAM + storage on-demand benchmarks (read-only default, inference-contention warning), DIMM/NUMA panel (dmidecode gated), replay scrubber, AMD DRM fallback, RDMA counters, egui_plot graphs, full 5-tab GUI, measured-DDR ceiling wiring.

## Commits per milestone; repo stays clean.
