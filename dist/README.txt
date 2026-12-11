CHOKEPOINT — portable hardware bottleneck finder (M1)
======================================================

WHAT IT IS
  Native Linux telemetry + live bottleneck detection. Two binaries:
    chokepoint        CLI/TUI/headless logger. Zero X11/GL/NVML hard links
                      (NVML is dlopen'd; degrades cleanly on any box).
    chokepoint-gui    Dark desktop window (needs X11 or Wayland).

QUICK START
  ./run.sh                        TUI dashboard (in a terminal)
  ./run.sh --headless --log out.jsonl --duration 60
                                  60 s of JSONL snapshots
  ./run.sh --snapshot report      writes report.md + report.json, exits
  ./run.sh --once                 one JSON snapshot to stdout
  ./run.sh --gui                  desktop window

CLI FLAGS (chokepoint --help for all)
  --interval MS      sample rate 100-2000 ms (default 500)
  --csv FILE         flat CSV summary rows alongside JSONL
  --no-nvml          simulate a machine with no NVIDIA GPUs
  --celsius          temps in C (default F; 'u' toggles in TUI)
  --max-log-mb N     rolling JSONL/CSV cap (default 256, 0 = unlimited)

TUI KEYS
  1-4 views · Tab/t cycle views · q quit · u F/C toggle · l toggle logging

PORTABILITY
  Runs unprivileged on any x86_64 glibc Linux. Root-only sources degrade to
  badges instead of failing (other-user proc IO, PMU DDR counters).
  No install, no runtime deps beyond libc/libm/libdl/libpthread/libgcc_s.

BOX SAFETY (where it was built)
  Never competes with inference: run builds under nice/ionice; the app itself
  samples /proc + sysfs + dlopen'd NVML only.

M1 KNOWN GAPS (M2 list)
  No plots/graphs yet, no on-demand STREAM/storage benchmarks, no DIMM panel,
  no replay scrubber. NVLink throughput counters are N/A on this driver
  (link state shown instead). DDR ceiling is spec-based until M2 STREAM.
