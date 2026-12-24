CHOKEPOINT - find out what is holding your Linux machine back
=============================================================

QUICK START
  ./run.sh                        terminal dashboard (press ? for keys)
  ./run.sh --gui                  desktop window (X11 or Wayland)
  ./run.sh -- make -j8            run a command, then report what limited it
  ./run.sh --headless --log out.jsonl --duration 60
                                  60 s of JSONL snapshots
  ./run.sh --snapshot report      writes report.md + report.json, exits
  ./run.sh --once                 one JSON snapshot to stdout
  ./run.sh --help                 every flag

  ./install-desktop.sh            optional: add it to your application menu
  ./install-desktop.sh --remove   undo that

FILES
  chokepoint        terminal, headless and command profiling. No X11 needed.
  chokepoint-gui    desktop window.

REQUIREMENTS
  x86-64 Linux with glibc 2.29 or newer (Ubuntu 20.04, Debian 11 and later).
  No root, no installation. GPU data needs the NVIDIA driver or amdgpu.
  Anything a machine cannot provide is listed as a note instead of failing.

KNOWN GAPS
  No Intel GPU support, no DDR bandwidth measurement, no replay of old logs.
  Other users' per-process disk I/O is visible only to root.

https://github.com/drewrechis/chokepoint
