//! chokepoint-gui — M2 tabbed window (midnight-slate style lock 12-11).
//!
//! M1 screen is preserved VERBATIM as the Overview tab (Drew 12-11: "keep
//! every existing table and readout — do not remove anything"). Added
//! alongside: GPU PCIe graphs, Storage throughput (table + graphs), Network
//! throughput (table + graphs), and Start/Stop JSONL logging.
//!
//! Repaints are EVENT-DRIVEN: the collector's on_data hook calls
//! ctx.request_repaint() exactly when a new snapshot lands (M1's continuous
//! request_repaint_after(500ms) loop burned ~24-28% CPU). User input repaints
//! as usual. All colors come from chokepoint_core::theme — never hardcoded.
//! Lane semantics (Drew 12-11): BIFURCATED muted / BELOW-MAX amber; crimson
//! strictly for active AER deltas, link saturation, or throttle. No emojis.
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use chokepoint_core::meters::{meters, Meter};
use chokepoint_core::session::{self, Session};
use chokepoint_core::theme;
use chokepoint_core::types::{GpuSample, ProcSample, Snapshot};
use chokepoint_core::units::{fmt_bytes, fmt_mbs, fmt_numa, fmt_temp, TempUnit};
use chokepoint_core::{logfmt, spawn, Config, SharedState};
use eframe::egui;
use egui_plot::{Line, Plot, PlotPoints};

fn rgb(t: (u8, u8, u8)) -> egui::Color32 {
    egui::Color32::from_rgb(t.0, t.1, t.2)
}

/// Monospace cell text in a theme color — the only text style the tables use.
fn cell(t: impl Into<String>, c: (u8, u8, u8)) -> egui::RichText {
    egui::RichText::new(t.into()).monospace().color(rgb(c))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Overview,
    Gpu,
    Cpu,
    Storage,
    Net,
    Procs,
    Session,
    Log,
}

const TABS: [(Tab, &str); 8] = [
    (Tab::Overview, "Overview"),
    (Tab::Gpu, "GPU"),
    (Tab::Cpu, "CPU + Memory"),
    (Tab::Storage, "Storage"),
    (Tab::Net, "Network"),
    (Tab::Procs, "Processes"),
    (Tab::Session, "Session"),
    (Tab::Log, "Log"),
];

/// Column the process table is sorted by.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Sort {
    Pid,
    Name,
    Cpu,
    Rss,
    Read,
    Write,
    Gpu,
}

/// Plot history window: 30 minutes (also the hard cap at 500 ms sampling).
const HIST_WINDOW_S: f64 = 1800.0;
const HIST_CAP: usize = 7200;

/// Two time series (x = seconds since first snapshot, y = MB/s or %).
#[derive(Default, Clone)]
struct TwoSeries {
    a: Vec<(f64, f64)>,
    b: Vec<(f64, f64)>,
}

fn prune2(e: &mut TwoSeries, cutoff: f64) {
    e.a.retain(|p| p.0 >= cutoff);
    e.b.retain(|p| p.0 >= cutoff);
}

fn cap2(e: &mut TwoSeries) {
    if e.a.len() > HIST_CAP {
        let n = e.a.len() - HIST_CAP;
        e.a.drain(..n);
    }
    if e.b.len() > HIST_CAP {
        let n = e.b.len() - HIST_CAP;
        e.b.drain(..n);
    }
}

/// Plot points with x = seconds before the newest sample (0 = now).
fn to_points(v: &[(f64, f64)], now: f64) -> PlotPoints {
    PlotPoints::from(v.iter().map(|&(x, y)| [x - now, y]).collect::<Vec<[f64; 2]>>())
}

/// GUI-local ring of plot history, appended once per collector snapshot
/// (deduped on ts_ms so input-triggered repaints never duplicate points).
#[derive(Default)]
struct Hist {
    t0_ms: u128,
    last_ts: u128,
    gpu_total: TwoSeries,
    cpu: TwoSeries, // a = total %, b = busiest core %
    mem: TwoSeries, // a = RAM used %, b = swap used %
    /// indexed by NVML GPU index
    gpus: Vec<TwoSeries>,
    /// a = utilization %, b = VRAM used %
    gpu_load: Vec<TwoSeries>,
    /// a = temperature °C, b = power W
    gpu_temp: Vec<TwoSeries>,
    disk_total: TwoSeries, // a = read, b = write
    disks: Vec<(String, TwoSeries)>,
    net_total: TwoSeries,
    /// (iface, kind, series)
    nets: Vec<(String, String, TwoSeries)>,
}

impl Hist {
    fn push(&mut self, s: &Snapshot) {
        if self.t0_ms == 0 {
            self.t0_ms = s.ts_ms;
        }
        self.last_ts = s.ts_ms;
        let t = (s.ts_ms.saturating_sub(self.t0_ms)) as f64 / 1000.0;

        // --- GPUs: PCIe RX/TX per device + fleet total ---
        let max_idx = s.gpus.iter().map(|g| g.index as usize + 1).max().unwrap_or(0);
        while self.gpus.len() < max_idx {
            self.gpus.push(TwoSeries::default());
            self.gpu_load.push(TwoSeries::default());
            self.gpu_temp.push(TwoSeries::default());
        }
        let busiest = s.cpu.per_core_pct.iter().copied().fold(0.0f32, f32::max);
        self.cpu.a.push((t, s.cpu.total_pct()));
        self.cpu.b.push((t, busiest as f64));
        let pct = |used: u64, total: u64| used as f64 / total.max(1) as f64 * 100.0;
        let m = &s.memory;
        self.mem.a.push((t, pct(m.total.saturating_sub(m.available), m.total)));
        self.mem.b.push((t, pct(m.swap_total.saturating_sub(m.swap_free), m.swap_total)));
        let (mut trx, mut ttx) = (0.0, 0.0);
        for g in &s.gpus {
            trx += g.pcie_rx_mbs;
            ttx += g.pcie_tx_mbs;
            let e = &mut self.gpus[g.index as usize];
            e.a.push((t, g.pcie_rx_mbs));
            e.b.push((t, g.pcie_tx_mbs));
            let e = &mut self.gpu_load[g.index as usize];
            e.a.push((t, g.sm_util_pct as f64));
            e.b.push((t, pct(g.vram_used, g.vram_total)));
            let e = &mut self.gpu_temp[g.index as usize];
            if g.temp_c > chokepoint_core::units::TEMP_NA {
                e.a.push((t, g.temp_c as f64));
            }
            if g.power_w >= 0.0 {
                e.b.push((t, g.power_w as f64));
            }
        }
        self.gpu_total.a.push((t, trx));
        self.gpu_total.b.push((t, ttx));

        // --- Disks: read/write per device + physical total ---
        let (tr, tw) = s.disk_totals();
        for d in &s.disks {
            match self.disks.iter_mut().find(|(n, _)| *n == d.dev) {
                Some((_, e)) => {
                    e.a.push((t, d.read_mbs));
                    e.b.push((t, d.write_mbs));
                }
                None => {
                    let mut e = TwoSeries::default();
                    e.a.push((t, d.read_mbs));
                    e.b.push((t, d.write_mbs));
                    self.disks.push((d.dev.clone(), e));
                }
            }
        }
        self.disk_total.a.push((t, tr));
        self.disk_total.b.push((t, tw));

        // --- Nets: per-iface + physical total (lo excluded at the collector) ---
        let (nrx, ntx) = s.net_totals();
        for n in &s.nets {
            match self.nets.iter_mut().find(|(i, _, _)| *i == n.iface) {
                Some((_, _, e)) => {
                    e.a.push((t, n.rx_mbs));
                    e.b.push((t, n.tx_mbs));
                }
                None => {
                    let mut e = TwoSeries::default();
                    e.a.push((t, n.rx_mbs));
                    e.b.push((t, n.tx_mbs));
                    self.nets.push((n.iface.clone(), n.kind.clone(), e));
                }
            }
        }
        self.net_total.a.push((t, nrx));
        self.net_total.b.push((t, ntx));

        // --- prune to the rolling window + hard cap ---
        let cutoff = t - HIST_WINDOW_S;
        let all = [&mut self.gpu_total, &mut self.disk_total, &mut self.net_total, &mut self.cpu, &mut self.mem]
            .into_iter()
            .chain(self.gpus.iter_mut())
            .chain(self.gpu_load.iter_mut())
            .chain(self.gpu_temp.iter_mut())
            .chain(self.disks.iter_mut().map(|(_, e)| e))
            .chain(self.nets.iter_mut().map(|(_, _, e)| e));
        for e in all {
            prune2(e, cutoff);
            cap2(e);
        }
    }
}

struct App {
    shared: Arc<SharedState>,
    handle: Option<std::thread::JoinHandle<()>>,
    celsius: bool,
    tab: Tab,
    hist: Hist,
    log_path: String,
    log_err: Option<String>,
    /// Display frozen; collecting and logging go on.
    paused: bool,
    shown: Option<Snapshot>,
    session: Session,
    sort: Sort,
    sort_desc: bool,
    filter: String,
}

impl App {
    fn new(cfg: Config, ctx: egui::Context) -> Self {
        let shared = SharedState::new(&cfg);
        let celsius = cfg.temp_unit == TempUnit::Celsius;
        // Event-driven repaints: the collector thread calls this exactly when
        // a new snapshot lands. No continuous repaint loop.
        let ctx2 = ctx.clone();
        shared.set_on_data(Arc::new(move || ctx2.request_repaint()));
        let handle = Some(spawn(shared.clone()));
        Self {
            shared,
            handle,
            celsius,
            tab: Tab::Overview,
            hist: Hist::default(),
            log_path: default_log_path(),
            log_err: None,
            paused: false,
            shown: None,
            session: Session::default(),
            sort: Sort::Cpu,
            sort_desc: true,
            filter: String::new(),
        }
    }
    fn unit(&self) -> TempUnit {
        if self.celsius {
            TempUnit::Celsius
        } else {
            TempUnit::Fahrenheit
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let newest = self.shared.latest.lock().ok().and_then(|g| g.clone());
        let u = self.unit();

        // Append plot history once per collector snapshot (ts dedupe: input
        // repaints must not duplicate points). While paused the plots are fed
        // too, so resuming shows no gap.
        if let Some(s) = &newest {
            if s.ts_ms != self.hist.last_ts {
                self.hist.push(s);
            }
        }
        if !self.paused {
            self.shown = newest;
            self.session = self.shared.session.lock().map(|s| s.clone()).unwrap_or_default();
        }
        let snap = self.shown.clone();
        if let Some(e) = self.shared.log_error.lock().ok().and_then(|mut e| e.take()) {
            self.log_err = Some(e);
        }

        // ---- header: host · banner · controls ----
        egui::TopBottomPanel::top("header")
            .frame(bar_frame(egui::Margin::symmetric(12.0, 9.0)))
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    if let Some(s) = &snap {
                        ui.label(cell(s.host.hostname.clone(), theme::TEXT_MUTED));
                        ui.separator();
                    }
                    // Controls first (right to left), so a long banner is cut
                    // short instead of pushing the buttons out of the window.
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let unit = if self.celsius { "°C" } else { "°F" };
                        if ui.button(unit).on_hover_text("Switch temperature unit").clicked() {
                            self.celsius = !self.celsius;
                        }
                        let pause = if self.paused { "Resume" } else { "Pause" };
                        if ui.button(pause).on_hover_text("Freeze the display; collecting goes on").clicked() {
                            self.paused = !self.paused;
                        }
                        let mut ms = self.shared.interval_ms();
                        egui::ComboBox::from_id_salt("interval")
                            .selected_text(format!("{ms} ms"))
                            .width(84.0)
                            .show_ui(ui, |ui| {
                                for v in [100, 250, 500, 1000, 2000] {
                                    ui.selectable_value(&mut ms, v, format!("{v} ms"));
                                }
                            })
                            .response
                            .on_hover_text("Time between samples");
                        if ms != self.shared.interval_ms() {
                            self.shared.set_interval(ms);
                        }
                        if self.shared.logging() {
                            ui.label(cell("logging", theme::ACCENT_SECONDARY));
                        }
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            let (banner, color) = match &snap {
                                None => ("warming up collectors...", theme::TEXT_MUTED),
                                Some(s) => (s.banner.as_str(), theme::banner_color(&s.bottlenecks)),
                            };
                            if self.paused {
                                ui.label(cell("PAUSED", theme::WARN).strong());
                            }
                            ui.add(egui::Label::new(cell(banner, color).size(15.0).strong()).truncate());
                        });
                    });
                });
            });

        // ---- tab bar (restrained, style lock) ----
        egui::TopBottomPanel::top("tabs")
            .frame(bar_frame(egui::Margin::symmetric(8.0, 4.0)))
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    for (tab, label) in TABS {
                        let on = self.tab == tab;
                        let text = egui::RichText::new(label)
                            .size(14.0)
                            .color(rgb(if on { theme::TEXT } else { theme::TEXT_MUTED }));
                        if ui.selectable_label(on, text).clicked() {
                            self.tab = tab;
                        }
                    }
                });
            });

        egui::TopBottomPanel::bottom("status")
            .frame(bar_frame(egui::Margin::symmetric(12.0, 5.0)))
            .show(ctx, |ui| {
                let mut status = format!("chokepoint v{}", env!("CARGO_PKG_VERSION"));
                if let Some(s) = &snap {
                    status.push_str(&format!("  ·  {}  ·  {}", s.host.cpu_model, s.host.kernel));
                    if !s.host.nvml_driver_version.is_empty() {
                        status.push_str(&format!("  ·  NVIDIA {}", s.host.nvml_driver_version));
                    }
                }
                ui.add(egui::Label::new(cell(status, theme::TEXT_MUTED).small()).truncate());
            });

        egui::CentralPanel::default().show(ctx, |ui| {
            match self.tab {
                Tab::Overview => {
                    let Some(s) = &snap else { return };
                    egui::ScrollArea::vertical().auto_shrink([false; 2]).show(ui, |ui| {
                        ui.columns(2, |c| {
                            section(&mut c[0], "Load", |ui| meter_list(ui, &meters(s, u)));
                            section(&mut c[1], "What this means", |ui| diagnosis(ui, s));
                            section(&mut c[1], "This session", |ui| {
                                limit_list(ui, &self.session, false)
                            });
                        });
                        section(ui, "GPUs", |ui| gpu_table(ui, s, u));
                        section(ui, "Memory / CPU", |ui| {
                            ui.horizontal(|ui| {
                                ui.vertical(|ui| mem_block(ui, s));
                                ui.separator();
                                ui.vertical(|ui| cpu_block(ui, s, u));
                            });
                        });
                        section(ui, "PCIe lanes", |ui| lane_table(ui, s));
                        section(ui, "Top processes", |ui| {
                            let rows: Vec<&ProcSample> = s.procs.iter().take(10).collect();
                            proc_table(ui, &rows, None);
                        });
                        if !s.degraded.is_empty() {
                            section(ui, "Notes for this machine", |ui| {
                                for d in &s.degraded {
                                    ui.label(cell(format!("· {d}"), theme::TEXT_MUTED));
                                }
                            });
                        }
                    });
                }
                Tab::Gpu => {
                    egui::ScrollArea::vertical().auto_shrink([false; 2]).show(ui, |ui| {
                        let Some(s) = &snap else {
                            ui.label(cell("warming up collectors...", theme::TEXT_MUTED));
                            return;
                        };
                        if s.gpus.is_empty() {
                            ui.label(cell(NO_GPU, theme::TEXT_MUTED));
                            return;
                        }
                        section(ui, "GPUs", |ui| gpu_table(ui, s, u));
                        // One GPU: the total would only repeat its own plot.
                        if s.gpus.len() > 1 {
                            section(ui, "PCIe throughput, all GPUs", |ui| {
                                rate_plot(ui, "gpu_total", &self.hist.gpu_total, "RX", "TX");
                            });
                        }
                        for g in &s.gpus {
                            let idx = g.index as usize;
                            let hist = self.hist.gpus.get(idx).cloned().unwrap_or_default();
                            let load = self.hist.gpu_load.get(idx).cloned().unwrap_or_default();
                            let temp = self.hist.gpu_temp.get(idx).cloned().unwrap_or_default();
                            section(ui, &format!("GPU{} {}", g.index, trunc(&g.name, 32)), |ui| {
                                plot2(ui, &format!("gload_{idx}"), &load, ["GPU", "VRAM"], PCT);
                                ui.columns(2, |c| {
                                    // History is kept in °C; convert to what is displayed.
                                    let mut temp = temp;
                                    if u == TempUnit::Fahrenheit {
                                        temp.a.iter_mut().for_each(|p| p.1 = p.1 * 1.8 + 32.0);
                                    }
                                    let name = format!("temp {}", u.label());
                                    plot2(&mut c[0], &format!("gtemp_{idx}"), &temp, [&name, "power W"], PLAIN);
                                    if g.vendor == "AMD" {
                                        c[1].label(cell("PCIe rates are not available for AMD GPUs", theme::TEXT_MUTED));
                                    } else {
                                        rate_plot(&mut c[1], &format!("gpu_{idx}"), &hist, "PCIe RX", "PCIe TX");
                                    }
                                });
                            });
                        }
                    });
                }
                Tab::Cpu => {
                    let Some(s) = &snap else { return };
                    egui::ScrollArea::vertical().auto_shrink([false; 2]).show(ui, |ui| {
                        section(ui, "CPU", |ui| {
                            plot2(ui, "cpu", &self.hist.cpu, ["all cores", "busiest core"], PCT);
                        });
                        section(ui, "Cores", |ui| core_grid(ui, &s.cpu.per_core_pct));
                        section(ui, "Memory", |ui| {
                            plot2(ui, "mem", &self.hist.mem, ["RAM", "swap"], PCT);
                        });
                        ui.columns(2, |c| {
                            section(&mut c[0], "CPU details", |ui| cpu_block(ui, s, u));
                            section(&mut c[1], "Memory details", |ui| mem_block(ui, s));
                        });
                    });
                }
                Tab::Procs => {
                    let Some(s) = &snap else { return };
                    ui.horizontal(|ui| {
                        ui.label(cell("Filter", theme::TEXT_MUTED));
                        ui.add(
                            egui::TextEdit::singleline(&mut self.filter)
                                .hint_text("name or PID")
                                .desired_width(220.0),
                        );
                        if !self.filter.is_empty() && ui.button("Clear").clicked() {
                            self.filter.clear();
                        }
                        ui.label(cell("Click a column to sort. Other users' disk I/O needs root.", theme::TEXT_MUTED).small());
                    });
                    let f = self.filter.to_lowercase();
                    let mut rows: Vec<&ProcSample> = s
                        .procs
                        .iter()
                        .filter(|p| f.is_empty() || p.name.to_lowercase().contains(&f) || p.pid.to_string().contains(&f))
                        .collect();
                    sort_procs(&mut rows, self.sort, self.sort_desc);
                    egui::ScrollArea::vertical().auto_shrink([false; 2]).show(ui, |ui| {
                        section(ui, "Processes", |ui| {
                            if let Some(c) = proc_table(ui, &rows, Some((self.sort, self.sort_desc))) {
                                // Same column again reverses; a new one starts with
                                // the useful end first.
                                self.sort_desc = if c == self.sort {
                                    !self.sort_desc
                                } else {
                                    !matches!(c, Sort::Pid | Sort::Name)
                                };
                                self.sort = c;
                            }
                        });
                    });
                }
                Tab::Session => {
                    egui::ScrollArea::vertical().auto_shrink([false; 2]).show(ui, |ui| {
                        session_tab(ui, self, u);
                    });
                }
                Tab::Storage => {
                    let Some(s) = &snap else { return };
                    egui::ScrollArea::vertical().auto_shrink([false; 2]).show(ui, |ui| {
                        section(ui, "Disks", |ui| disk_table(ui, s, u));
                        section(ui, "Throughput, all physical disks", |ui| {
                            rate_plot(
                                ui,
                                "disk_total",
                                &self.hist.disk_total,
                                "read",
                                "write",
                            );
                        });
                        for (dev, hist) in self.hist.disks.clone() {
                            section(ui, &dev, |ui| {
                                rate_plot(ui, &format!("disk_{dev}"), &hist, "read", "write");
                            });
                        }
                    });
                }
                Tab::Net => {
                    let Some(s) = &snap else { return };
                    egui::ScrollArea::vertical().auto_shrink([false; 2]).show(ui, |ui| {
                        section(ui, "Interfaces", |ui| net_table(ui, s));
                        section(ui, "Throughput, all physical interfaces", |ui| {
                            rate_plot(ui, "net_total", &self.hist.net_total, "RX", "TX");
                        });
                        let now_t = self.hist.net_total.a.last().map(|p| p.0).unwrap_or(0.0);
                        for (iface, kind, hist) in self.hist.nets.clone() {
                            // Plot phys/vpn always; virtual only when active
                            // recently (docker/veth noise otherwise).
                            // (Points arrive for idle interfaces too, so test the
                            // traffic, not just the timestamps.)
                            let active = hist
                                .a
                                .iter()
                                .chain(hist.b.iter())
                                .any(|p| now_t - p.0 < 60.0 && p.1 > 0.0);
                            if kind == "phys" || kind == "vpn" || active {
                                section(ui, &format!("{iface} ({kind})"), |ui| {
                                    rate_plot(
                                        ui,
                                        &format!("net_{iface}"),
                                        &hist,
                                        "RX",
                                        "TX",
                                    );
                                });
                            }
                        }
                    });
                }
                Tab::Log => {
                    egui::ScrollArea::vertical().auto_shrink([false; 2]).show(ui, |ui| {
                        log_tab(ui, self);
                    });
                }
            }
        });
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.shared.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

// ---------- sections ----------

const NO_GPU: &str = "No supported GPU found (NVIDIA through NVML, AMD through amdgpu).";

fn bar_frame(margin: egui::Margin) -> egui::Frame {
    egui::Frame::none()
        .fill(rgb(theme::PANEL))
        .inner_margin(margin)
        .stroke(egui::Stroke::new(1.0_f32, rgb(theme::HAIRLINE)))
}

/// A titled card spanning the available width.
fn section(ui: &mut egui::Ui, title: &str, add: impl FnOnce(&mut egui::Ui)) {
    ui.add_space(4.0);
    egui::Frame::none()
        .fill(rgb(theme::PANEL))
        .stroke(egui::Stroke::new(1.0_f32, rgb(theme::HAIRLINE)))
        .rounding(6.0)
        .inner_margin(10.0)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(egui::RichText::new(title).size(13.0).strong().color(rgb(theme::TEXT_MUTED)));
            ui.add_space(2.0);
            // Wide tables scroll inside their card instead of being cut off.
            egui::ScrollArea::horizontal().id_salt(title).auto_shrink([false, true]).show(ui, add);
        });
}

fn bar(ui: &mut egui::Ui, frac: f64, size: egui::Vec2, color: theme::Rgb) {
    let (r, _) = ui.allocate_exact_size(size, egui::Sense::hover());
    let p = ui.painter();
    p.rect_filled(r, 3.0, rgb(theme::RECESSED));
    let mut on = r;
    on.set_width(r.width() * frac.clamp(0.0, 1.0) as f32);
    if on.width() >= 1.0 {
        p.rect_filled(on, 3.0, rgb(color));
    }
}

fn meter_list(ui: &mut egui::Ui, ms: &[Meter]) {
    let bar_w = (ui.available_width() - 330.0).clamp(60.0, 520.0);
    egui::Grid::new("meters").num_columns(4).spacing([10.0, 7.0]).show(ui, |ui| {
        for m in ms {
            let pct = m.pct.unwrap_or(0.0);
            ui.label(cell(format!("{:<6}", m.label), theme::TEXT));
            bar(ui, pct / 100.0, egui::vec2(bar_w, 13.0), theme::util_color(pct));
            ui.label(cell(m.pct.map(|p| format!("{p:>3.0}%")).unwrap_or_else(|| "   -".into()), theme::TEXT));
            ui.label(cell(m.detail.clone(), theme::TEXT_MUTED));
            ui.end_row();
        }
    });
}

/// The current limits in plain words. Fixed minimum height, so the tables below
/// do not jump around as limits come and go.
fn diagnosis(ui: &mut egui::Ui, s: &Snapshot) {
    ui.set_min_height(84.0);
    if s.bottlenecks.is_empty() {
        ui.label(cell("Nothing is holding this machine back right now.", theme::TEXT_MUTED));
        return;
    }
    for h in s.bottlenecks.iter().take(3) {
        ui.label(cell(h.text.clone(), theme::hit_color(h)).strong());
        if !h.culprit.is_empty() {
            ui.label(cell(format!("Top process: {}", h.culprit), theme::TEXT));
        }
        ui.add(egui::Label::new(egui::RichText::new(h.advice).color(rgb(theme::TEXT_MUTED))).wrap());
        ui.add_space(4.0);
    }
}

fn limit_list(ui: &mut egui::Ui, ses: &Session, detail: bool) {
    let bar_w = (ui.available_width() - 290.0).clamp(40.0, 420.0);
    let row = |ui: &mut egui::Ui, name: String, ms: u64, c: theme::Rgb| {
        ui.label(cell(format!("{:>3.0}%", ses.share(ms)), theme::TEXT));
        ui.label(cell(trunc(&name, 28), theme::TEXT));
        bar(ui, ses.share(ms) / 100.0, egui::vec2(bar_w, 11.0), c);
    };
    egui::Grid::new(("limits", detail)).num_columns(4).spacing([10.0, 5.0]).show(ui, |ui| {
        for l in ses.ranked().into_iter().take(if detail { usize::MAX } else { 4 }) {
            row(ui, session::title(l), l.ms, theme::WARN);
            if detail {
                ui.vertical(|ui| {
                    ui.label(cell(format!("worst: {}", l.worst), theme::TEXT_MUTED).small());
                    if !l.culprit.is_empty() {
                        ui.label(cell(format!("top process: {}", l.culprit), theme::TEXT_MUTED).small());
                    }
                });
            }
            ui.end_row();
        }
        row(ui, "unconstrained".into(), ses.free_ms, theme::ACCENT_SECONDARY);
        ui.end_row();
    });
}

fn session_tab(ui: &mut egui::Ui, app: &mut App, u: TempUnit) {
    let ses = app.session.clone();
    ui.horizontal(|ui| {
        ui.label(cell(ses.verdict(), theme::TEXT).size(15.0).strong());
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui.button("Reset").on_hover_text("Start counting again from now").clicked() {
                if let Ok(mut s) = app.shared.session.lock() {
                    *s = Session::default();
                }
                app.session = Session::default();
            }
            if ui.button("Copy as text").clicked() {
                ui.output_mut(|o| o.copied_text = ses.render(u));
            }
        });
    });
    section(ui, &format!("Limits over {:.0} s (shares can overlap)", ses.total_ms as f64 / 1000.0), |ui| {
        limit_list(ui, &ses, true)
    });
    section(ui, "Peaks", |ui| {
        let mut rows = vec![
            ("CPU".to_string(), format!("{:.0}% (average {:.0}%)", ses.cpu_peak, ses.cpu_avg())),
            ("RAM".to_string(), fmt_bytes(ses.ram_peak)),
            ("disk".to_string(), fmt_mbs(ses.disk_peak)),
            ("network".to_string(), fmt_mbs(ses.net_peak)),
        ];
        for g in &ses.gpus {
            let mut v = format!("{}%   {}   {}", g.util, fmt_bytes(g.vram), fmt_temp(g.temp_c, u));
            if g.power_w > 0.0 {
                v.push_str(&format!("   {:.0} W", g.power_w));
            }
            rows.push((format!("GPU{}", g.index), v));
        }
        let rows: Vec<(&str, String)> = rows.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
        kv_list(ui, "peaks", &rows);
    });
}

fn core_grid(ui: &mut egui::Ui, pcts: &[f32]) {
    const CELL: f32 = 170.0;
    let cols = ((ui.available_width() / CELL) as usize).clamp(1, pcts.len().max(1));
    let rows = pcts.len().div_ceil(cols);
    egui::Grid::new("cores").spacing([14.0, 4.0]).show(ui, |ui| {
        for r in 0..rows {
            for c in 0..cols {
                // column-major, so neighbouring CPUs stay together
                if let Some(p) = pcts.get(c * rows + r) {
                    ui.horizontal(|ui| {
                        ui.label(cell(format!("{:>3}", c * rows + r), theme::TEXT_MUTED));
                        bar(ui, *p as f64 / 100.0, egui::vec2(76.0, 10.0), theme::util_color(*p as f64));
                        ui.label(cell(format!("{p:>3.0}%"), theme::TEXT));
                    });
                }
            }
            ui.end_row();
        }
    });
}

/// How a plot's values are printed.
#[derive(Clone, Copy)]
struct Scale {
    max: Option<f64>,
    fmt: fn(f64) -> String,
}
const RATE: Scale = Scale { max: None, fmt: fmt_mbs };
const PCT: Scale = Scale { max: Some(100.0), fmt: |v| format!("{v:.0}%") };
const PLAIN: Scale = Scale { max: None, fmt: |v| format!("{v:.0}") };

fn rate_plot(ui: &mut egui::Ui, id: &str, hist: &TwoSeries, a_name: &str, b_name: &str) {
    plot2(ui, id, hist, [a_name, b_name], RATE);
}

fn ago(x: f64) -> String {
    let s = (-x).max(0.0).round();
    if s == 0.0 {
        "now".into()
    } else if s >= 120.0 && s % 60.0 == 0.0 {
        format!("-{:.0} min", s / 60.0)
    } else {
        format!("-{s:.0} s")
    }
}

/// Time-series plot: series A (steel blue) + B (slate teal) over the rolling
/// window. The colored latest values above it double as the legend.
fn plot2(ui: &mut egui::Ui, id: &str, hist: &TwoSeries, names: [&str; 2], scale: Scale) {
    let ab = [(&hist.a, theme::ACCENT_PRIMARY), (&hist.b, theme::ACCENT_SECONDARY)];
    ui.horizontal(|ui| {
        for ((v, c), name) in ab.iter().zip(names) {
            if let Some(last) = v.last() {
                let peak = v.iter().map(|p| p.1).fold(0.0, f64::max);
                ui.label(cell(format!("{name} {}", (scale.fmt)(last.1)), *c));
                ui.label(cell(format!("peak {}", (scale.fmt)(peak)), theme::TEXT_MUTED).small());
                ui.add_space(8.0);
            }
        }
    });
    let now = hist.a.last().or(hist.b.last()).map(|p| p.0).unwrap_or(0.0);
    let first = hist.a.first().or(hist.b.first()).map(|p| p.0).unwrap_or(0.0);
    // Start with a one-minute axis, then grow with the history.
    let span = (now - first).max(60.0);
    let fmt = scale.fmt;
    let mut plot = Plot::new(id)
        .height(130.0)
        .include_x(-span)
        .include_x(0.0)
        .include_y(0.0)
        .set_margin_fraction(egui::vec2(0.0, 0.08))
        // The page scrolls under the pointer; plots must not swallow the wheel.
        .allow_scroll(false)
        .allow_zoom(false)
        .allow_drag(false)
        .allow_boxed_zoom(false)
        .show_background(false)
        .grid_spacing(36.0..=300.0)
        .y_axis_min_width(64.0)
        .x_axis_formatter(|m, _| ago(m.value))
        .y_axis_formatter(move |m, _| fmt(m.value))
        .label_formatter(move |name, p| {
            if name.is_empty() {
                String::new()
            } else {
                format!("{name}\n{}\n{}", fmt(p.y), ago(p.x))
            }
        });
    plot = match scale.max {
        Some(m) => plot.include_y(m),
        // Keep an idle graph flat instead of magnifying noise.
        None => plot.include_y(1.0),
    };
    egui::Frame::none().fill(rgb(theme::RECESSED)).rounding(4.0).inner_margin(4.0).show(ui, |ui| {
        // egui_plot derives grid and axis colors from the text color; at full
        // strength the grid outshines the data.
        ui.visuals_mut().override_text_color = Some(rgb(theme::TEXT_MUTED));
        plot.show(ui, |p| {
            for ((v, c), name) in ab.iter().zip(names) {
                if v.len() > 1 {
                    p.line(Line::new(to_points(v, now)).color(rgb(*c)).width(1.5_f32).name(name));
                }
            }
        })
    });
}

fn gpu_table(ui: &mut egui::Ui, s: &Snapshot, u: TempUnit) {
    if s.gpus.is_empty() {
        ui.label(cell(NO_GPU, theme::TEXT_MUTED));
        return;
    }
    egui::Grid::new("gpus")
        .num_columns(11)
        .spacing([12.0, 2.0])
        .striped(true)
        .show(ui, |ui| {
            for c in ["#", "GPU", "SM%", "MEM%", "VRAM", "TEMP", "POWER", "CLK", "PCIe RX/TX", "LINK", "THROTTLE"] {
                ui.label(cell(c, theme::TEXT_MUTED));
            }
            ui.end_row();
            for gp in &s.gpus {
                // Fix #3: crimson only for real throttles; gpu-idle shows muted.
                let real_throttle = theme::is_real_throttle(&gp.throttle);
                let link = if !gp.pcie_link_max.is_empty() && gp.pcie_link_max != gp.pcie_link {
                    format!("{} (max {})", gp.pcie_link, gp.pcie_link_max)
                } else {
                    gp.pcie_link.clone()
                };
                ui.label(cell(gp.index.to_string(), theme::TEXT_MUTED));
                ui.label(cell(trunc(&gp.name, 28), theme::TEXT));
                ui.label(cell(format!("{:>3}%", gp.sm_util_pct), theme::ACCENT_PRIMARY));
                ui.label(cell(format!("{:>3}%", gp.mem_util_pct), theme::ACCENT_SECONDARY));
                ui.label(cell(
                    format!("{}/{}", fmt_bytes(gp.vram_used), fmt_bytes(gp.vram_total)),
                    theme::TEXT,
                ));
                ui.label(cell(format!("{:>5}", fmt_temp(gp.temp_c, u)), theme::TEXT));
                ui.label(cell(power_str(gp), theme::TEXT));
                ui.label(cell(format!("{:>5} MHz", gp.sm_clock_mhz), theme::TEXT));
                ui.label(cell(
                    format!("{}/{}", fmt_mbs(gp.pcie_rx_mbs), fmt_mbs(gp.pcie_tx_mbs)),
                    theme::TEXT,
                ));
                ui.label(cell(link, theme::TEXT_MUTED));
                let th = if gp.throttle.is_empty() { "-" } else { gp.throttle.as_str() };
                let tc = if real_throttle { theme::CRITICAL } else { theme::TEXT_MUTED };
                ui.label(cell(th, tc));
                ui.end_row();
            }
        });
}

fn power_str(g: &GpuSample) -> String {
    if g.power_w < 0.0 {
        "n/a".to_string()
    } else if g.power_limit_w <= 0.0 {
        format!("{:>3.0} W", g.power_w)
    } else {
        format!("{:>3.0}/{:.0} W", g.power_w, g.power_limit_w)
    }
}

fn mem_block(ui: &mut egui::Ui, s: &Snapshot) {
    let m = &s.memory;
    kv_list(
        ui,
        "mem",
        &[
            ("total", fmt_bytes(m.total)),
            ("avail", fmt_bytes(m.available)),
            ("buffers+cache", format!("{} + {}", fmt_bytes(m.buffers), fmt_bytes(m.cached))),
            ("shmem", fmt_bytes(m.shmem)),
            (
                "swap used",
                format!(
                    "{} / {}",
                    fmt_bytes(m.swap_total.saturating_sub(m.swap_free)),
                    fmt_bytes(m.swap_total)
                ),
            ),
            (
                "pgpgin/out",
                format!("{} / {}", fmt_mbs(m.pgpgin_kbs * 1024.0 / 1e6), fmt_mbs(m.pgpgout_kbs * 1024.0 / 1e6)),
            ),
            ("PSI mem some/full", format!("{:.1}% / {:.1}%", m.psi_some_avg10, m.psi_full_avg10)),
            ("NUMA nodes", m.numa_nodes.to_string()),
        ],
    );
}

fn cpu_block(ui: &mut egui::Ui, s: &Snapshot, u: TempUnit) {
    let c = &s.cpu;
    kv_list(
        ui,
        "cpu",
        &[
            ("threads", format!("{} at {:.0} MHz", c.per_core_pct.len(), c.avg_mhz)),
            ("pkg temp", fmt_temp(c.pkg_temp_c, u)),
            ("load 1/5/15", format!("{:.2} / {:.2} / {:.2}", c.load_1, c.load_5, c.load_15)),
            ("ctxt/s", format!("{:.0}", c.ctxt_ps)),
            ("PSI cpu some", format!("{:.1}%", c.psi_some_avg10)),
            ("PSI io some/full", format!("{:.1}% / {:.1}%", c.io_psi_some_avg10, c.io_psi_full_avg10)),
        ],
    );
}

fn kv_list(ui: &mut egui::Ui, id: &str, rows: &[(&str, String)]) {
    egui::Grid::new(id).num_columns(2).spacing([12.0, 2.0]).striped(true).show(ui, |ui| {
        for (k, v) in rows {
            ui.label(cell(format!("{k:<18}"), theme::TEXT_MUTED));
            ui.label(cell(v.clone(), theme::TEXT));
            ui.end_row();
        }
    });
}

fn lane_table(ui: &mut egui::Ui, s: &Snapshot) {
    if s.lanes.is_empty() {
        ui.label(cell("no GPU, NVMe drive or network card reports a PCIe link", theme::TEXT_MUTED));
        return;
    }
    egui::Grid::new("lanes").num_columns(9).spacing([12.0, 2.0]).striped(true).show(ui, |ui| {
        for c in ["BDF", "KIND", "DEVICE", "NUMA", "CURRENT", "MAX", "STATE", "AER C", "AER U"] {
            ui.label(cell(c, theme::TEXT_MUTED));
        }
        ui.end_row();
        for l in &s.lanes {
            // Drew lane semantics (12-11): crimson strictly for ACTIVE AER deltas;
            // below-max is informational (BIFURCATED muted / BELOW-MAX amber).
            let aer_active = l.aer_correctable + l.aer_uncorrectable > 0;
            let (state, scol) = if aer_active {
                ("AER", theme::CRITICAL)
            } else if l.below_max {
                if l.kind == "GPU" && l.max_width > 0 && l.cur_width * 2 == l.max_width {
                    ("BIFURCATED", theme::TEXT_MUTED)
                } else {
                    ("BELOW-MAX", theme::WARN)
                }
            } else {
                ("", theme::TEXT_MUTED)
            };
            ui.label(cell(l.bdf.clone(), theme::TEXT_MUTED));
            ui.label(cell(format!("{:<5}", l.kind), theme::TEXT));
            ui.label(cell(trunc(&l.device, 30), theme::TEXT));
            ui.label(cell(format!("{:>4}", fmt_numa(l.numa as i64)), theme::TEXT));
            ui.label(cell(format!("Gen{} x{}", l.cur_gen, l.cur_width), theme::TEXT));
            ui.label(cell(format!("Gen{} x{}", l.max_gen, l.max_width), theme::TEXT_MUTED));
            ui.label(cell(format!("{:<11}", state), scol));
            ui.label(cell(format!("{:>5}", l.aer_correctable), theme::TEXT));
            ui.label(cell(format!("{:>5}", l.aer_uncorrectable), theme::TEXT));
            ui.end_row();
        }
    });
}

fn sort_procs(rows: &mut [&ProcSample], by: Sort, desc: bool) {
    rows.sort_by(|a, b| {
        let o = match by {
            Sort::Pid => a.pid.cmp(&b.pid),
            Sort::Name => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
            Sort::Cpu => a.cpu_pct.total_cmp(&b.cpu_pct),
            Sort::Rss => a.rss_kb.cmp(&b.rss_kb),
            Sort::Read => a.read_mbs.total_cmp(&b.read_mbs),
            Sort::Write => a.write_mbs.total_cmp(&b.write_mbs),
            Sort::Gpu => a.gpu_vram_bytes.cmp(&b.gpu_vram_bytes),
        };
        if desc {
            o.reverse()
        } else {
            o
        }
    });
}

/// With `sort`, the headings are clickable; returns the clicked column.
fn proc_table(ui: &mut egui::Ui, rows: &[&ProcSample], sort: Option<(Sort, bool)>) -> Option<Sort> {
    const COLS: [(&str, Sort); 7] = [
        ("PID", Sort::Pid),
        ("NAME", Sort::Name),
        ("CPU%", Sort::Cpu),
        ("RSS", Sort::Rss),
        ("READ", Sort::Read),
        ("WRITE", Sort::Write),
        ("GPU", Sort::Gpu),
    ];
    let mut clicked = None;
    egui::Grid::new("procs").num_columns(7).spacing([16.0, 2.0]).striped(true).show(ui, |ui| {
        for (name, col) in COLS {
            match sort {
                None => {
                    ui.label(cell(name, theme::TEXT_MUTED));
                }
                Some((by, desc)) => {
                    let on = by == col;
                    let text = match (on, desc) {
                        (true, true) => format!("{name} ⏷"),
                        (true, false) => format!("{name} ⏶"),
                        _ => name.to_string(),
                    };
                    let color = if on { theme::TEXT } else { theme::TEXT_MUTED };
                    if ui.add(egui::Button::new(cell(text, color)).frame(false)).clicked() {
                        clicked = Some(col);
                    }
                }
            }
        }
        ui.end_row();
        for p in rows {
            let gpu = if p.gpu_vram_bytes > 0 {
                format!("{} [{}]", fmt_bytes(p.gpu_vram_bytes), p.gpu_indices)
            } else {
                String::new()
            };
            ui.label(cell(format!("{:<7}", p.pid), theme::TEXT_MUTED));
            ui.label(cell(trunc(&p.name, 24), theme::TEXT));
            ui.label(cell(format!("{:>5.1}", p.cpu_pct), theme::TEXT));
            ui.label(cell(format!("{:>9}", fmt_bytes(p.rss_kb * 1024)), theme::TEXT));
            ui.label(cell(format!("{:>9}", fmt_mbs(p.read_mbs)), theme::TEXT));
            ui.label(cell(format!("{:>9}", fmt_mbs(p.write_mbs)), theme::TEXT));
            ui.label(cell(gpu, theme::TEXT_MUTED));
            ui.end_row();
        }
    });
    clicked
}

fn disk_table(ui: &mut egui::Ui, s: &Snapshot, u: TempUnit) {
    if s.disks.is_empty() {
        ui.label(cell("no disks", theme::TEXT_MUTED));
        return;
    }
    egui::Grid::new("disks")
        .num_columns(10)
        .spacing([12.0, 2.0])
        .striped(true)
        .show(ui, |ui| {
            for c in ["DEV", "MOUNT", "R MB/s", "W MB/s", "IOPS R/W", "AWAIT", "QD", "UTIL", "LINK", "TEMP"] {
                ui.label(cell(c, theme::TEXT_MUTED));
            }
            ui.end_row();
            for d in &s.disks {
                ui.label(cell(d.dev.clone(), theme::TEXT));
                ui.label(cell(
                    if d.mount.is_empty() { "-".to_string() } else { trunc(&d.mount, 18) },
                    theme::TEXT_MUTED,
                ));
                ui.label(cell(format!("{:>8.1}", d.read_mbs), theme::ACCENT_PRIMARY));
                ui.label(cell(format!("{:>8.1}", d.write_mbs), theme::ACCENT_SECONDARY));
                ui.label(cell(
                    format!("{:>6.0}/{:<6.0}", d.read_iops, d.write_iops),
                    theme::TEXT,
                ));
                ui.label(cell(format!("{:>5.1}", d.await_ms), theme::TEXT));
                ui.label(cell(format!("{:>3}", d.queue_depth), theme::TEXT));
                let util_c = if d.util_pct >= 80.0 { theme::util_color(d.util_pct) } else { theme::TEXT };
                ui.label(cell(format!("{:>3.0}%", d.util_pct), util_c));
                let link = if !d.link_max.is_empty() && d.link_max != d.link {
                    format!("{} (max {})", d.link, d.link_max)
                } else {
                    d.link.clone()
                };
                ui.label(cell(link, theme::TEXT_MUTED));
                ui.label(cell(fmt_temp(d.temp_c, u), theme::TEXT));
                ui.end_row();
            }
        });
}

fn net_table(ui: &mut egui::Ui, s: &Snapshot) {
    if s.nets.is_empty() {
        ui.label(cell("no interfaces", theme::TEXT_MUTED));
        return;
    }
    egui::Grid::new("nets")
        .num_columns(8)
        .spacing([12.0, 2.0])
        .striped(true)
        .show(ui, |ui| {
            for c in ["IFACE", "KIND", "UP", "SPEED", "RX MB/s", "TX MB/s", "DROP R/T", "ERR R/T"] {
                ui.label(cell(c, theme::TEXT_MUTED));
            }
            ui.end_row();
            for n in &s.nets {
                ui.label(cell(trunc(&n.iface, 18), theme::TEXT));
                ui.label(cell(format!("{:<7}", n.kind), theme::TEXT_MUTED));
                let (up_s, up_c) = if n.up {
                    ("up", theme::TEXT)
                } else {
                    ("down", theme::TEXT_MUTED)
                };
                ui.label(cell(up_s, up_c));
                ui.label(cell(
                    if n.speed_mbps > 0 {
                        format!("{} Mb/s", n.speed_mbps)
                    } else {
                        "-".to_string()
                    },
                    theme::TEXT_MUTED,
                ));
                ui.label(cell(format!("{:>8.2}", n.rx_mbs), theme::ACCENT_PRIMARY));
                ui.label(cell(format!("{:>8.2}", n.tx_mbs), theme::ACCENT_SECONDARY));
                ui.label(cell(
                    format!("{:>6}/{:<6}", n.rx_dropped, n.tx_dropped),
                    theme::TEXT,
                ));
                ui.label(cell(
                    format!("{:>5}/{:<5}", n.rx_errors, n.tx_errors),
                    theme::TEXT,
                ));
                ui.end_row();
            }
        });
}

fn log_tab(ui: &mut egui::Ui, app: &mut App) {
    section(ui, "Record every sample to a file", |ui| {
        ui.horizontal(|ui| {
            ui.label(cell(format!("{:<10}", "path"), theme::TEXT_MUTED));
            let resp = ui.add(
                egui::TextEdit::singleline(&mut app.log_path)
                    .desired_width(560.0)
                    .font(egui::FontId::monospace(12.0)),
            );
            let _ = resp;
        });
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            let logging = app.shared.logging();
            if ui.add_enabled(!logging, egui::Button::new("Start")).clicked() {
                match app.shared.start_logging(Some(app.log_path.as_str()), None) {
                    Ok(()) => app.log_err = None,
                    Err(e) => app.log_err = Some(e.to_string()),
                }
            }
            if ui.add_enabled(logging, egui::Button::new("Stop")).clicked() {
                app.shared.stop_logging();
                app.log_err = None;
            }
            let logging = app.shared.logging();
            ui.label(cell(
                if logging { "logging" } else { "stopped" },
                if logging { theme::TEXT } else { theme::TEXT_MUTED },
            ));
        });
        if let Some(err) = &app.log_err {
            ui.label(cell(format!("log open failed: {err}"), theme::CRITICAL));
        }
        let max_mb = app.shared.cfg.lock().map(|c| c.max_log_mb).unwrap_or(0);
        ui.add_space(4.0);
        ui.label(cell(
            format!(
                "one snapshot per line · rolling cap {} MB (rolls to <name>.1) · CLI: chokepoint --headless --log FILE",
                if max_mb == 0 { "off".to_string() } else { max_mb.to_string() }
            ),
            theme::TEXT_MUTED,
        ).small());
    });
}

fn trunc(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        let t: String = s.chars().take(n - 1).collect();
        format!("{t}…")
    }
}

/// Default log destination: ~/chokepoint-logs/chokepoint-YYYYMMDD-HHMMSS.jsonl
fn default_log_path() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let ts = (now as u128) * 1000;
    let (y, m, d) = logfmt::epoch_ymd(ts);
    let (hh, mm, ss) = logfmt::epoch_hms(ts);
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    format!("{home}/chokepoint-logs/chokepoint-{y:04}{m:02}{d:02}-{hh:02}{mm:02}{ss:02}.jsonl")
}

fn main() -> eframe::Result {
    let mut cfg = Config::new();
    let mut preset_log: Option<String> = None;
    let mut tab = Tab::Overview;
    // CLI-style overrides for the GUI binary.
    let mut argv = std::env::args().skip(1);
    while let Some(a) = argv.next() {
        match a.as_str() {
            "--gui" => {} // run.sh passes its own switch along
            "--celsius" => cfg.temp_unit = TempUnit::Celsius,
            "--no-nvml" => cfg.no_nvml = true,
            "--interval" => {
                if let Some(ms) = argv.next().and_then(|v| v.parse::<u64>().ok()) {
                    cfg.interval_ms = ms;
                }
                cfg.clamp_interval();
            }
            "--jsonl" => {
                // Preset the log path; logging still requires the Start button.
                if let Some(p) = argv.next() {
                    preset_log = Some(p);
                }
            }
            "--tab" => {
                let want = argv.next().unwrap_or_default().to_lowercase();
                match TABS.iter().find(|(_, n)| n.to_lowercase().starts_with(&want)) {
                    Some((t, _)) => tab = *t,
                    None => eprintln!("unknown tab: {want}"),
                }
            }
            "--help" | "-h" => {
                println!("chokepoint-gui [--celsius] [--no-nvml] [--interval MS] [--jsonl PATH] [--tab NAME]");
                return Ok(());
            }
            _ => eprintln!("ignoring arg: {a}"),
        }
    }

    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1220.0, 800.0])
            .with_min_inner_size([820.0, 520.0])
            .with_title("Chokepoint — hardware bottleneck finder"),
        ..Default::default()
    };
    eframe::run_native(
        "Chokepoint",
        opts,
        Box::new(move |cc| {
            let mut v = egui::Visuals::dark();
            v.panel_fill = rgb(theme::CANVAS);
            v.faint_bg_color = rgb(theme::PANEL);
            v.extreme_bg_color = rgb(theme::RECESSED);
            v.override_text_color = Some(rgb(theme::TEXT));
            v.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0_f32, rgb(theme::HAIRLINE));
            v.selection.bg_fill = rgb(theme::HAIRLINE);
            v.selection.stroke = egui::Stroke::new(1.0_f32, rgb(theme::ACCENT_PRIMARY));
            cc.egui_ctx.set_visuals(v);
            cc.egui_ctx.style_mut(|s| {
                if let Some(f) = s.text_styles.get_mut(&egui::TextStyle::Small) {
                    f.size = 11.0; // default 9 is hard to read
                }
            });
            let mut app = App::new(cfg, cc.egui_ctx.clone());
            app.tab = tab;
            if let Some(p) = preset_log {
                app.log_path = p;
            }
            Ok(Box::new(app))
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_sorting() {
        let p = |pid, name: &str, cpu| ProcSample { pid, name: name.into(), cpu_pct: cpu, ..Default::default() };
        let (a, b, c) = (p(3, "zsh", 1.0), p(1, "Xorg", 9.0), p(2, "bash", 5.0));
        let mut v = vec![&a, &b, &c];
        let pids = |v: &[&ProcSample]| v.iter().map(|p| p.pid).collect::<Vec<_>>();
        sort_procs(&mut v, Sort::Cpu, true);
        assert_eq!(pids(&v), vec![1, 2, 3]);
        sort_procs(&mut v, Sort::Name, false);
        assert_eq!(pids(&v), vec![2, 1, 3]);
    }

    #[test]
    fn axis_labels() {
        assert_eq!((ago(0.0), ago(-30.0), ago(-600.0)), ("now".into(), "-30 s".into(), "-10 min".into()));
    }
}
