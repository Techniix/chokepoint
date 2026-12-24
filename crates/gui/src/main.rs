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

use chokepoint_core::theme;
use chokepoint_core::types::{GpuSample, Snapshot};
use chokepoint_core::units::{fmt_bytes, fmt_mbs, fmt_numa, fmt_temp, TempUnit};
use chokepoint_core::{logfmt, spawn, Config, SharedState};
use eframe::egui;
use egui_plot::{Line, Legend, Plot, PlotPoints};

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
    Storage,
    Net,
    Log,
}

const TABS: [(Tab, &str); 5] = [
    (Tab::Overview, "Overview"),
    (Tab::Gpu, "GPU"),
    (Tab::Storage, "Storage"),
    (Tab::Net, "Network"),
    (Tab::Log, "Log"),
];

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

fn to_points(v: &[(f64, f64)]) -> PlotPoints {
    PlotPoints::from(v.iter().map(|&(x, y)| [x, y]).collect::<Vec<[f64; 2]>>())
}

/// GUI-local ring of plot history, appended once per collector snapshot
/// (deduped on ts_ms so input-triggered repaints never duplicate points).
#[derive(Default)]
struct Hist {
    t0_ms: u128,
    last_ts: u128,
    gpu_total: TwoSeries,
    /// indexed by NVML GPU index
    gpus: Vec<TwoSeries>,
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
        }
        let (mut trx, mut ttx) = (0.0, 0.0);
        for g in &s.gpus {
            trx += g.pcie_rx_mbs;
            ttx += g.pcie_tx_mbs;
            let e = &mut self.gpus[g.index as usize];
            e.a.push((t, g.pcie_rx_mbs));
            e.b.push((t, g.pcie_tx_mbs));
        }
        self.gpu_total.a.push((t, trx));
        self.gpu_total.b.push((t, ttx));

        // --- Disks: read/write per device + fleet total ---
        let (mut tr, mut tw) = (0.0, 0.0);
        for d in &s.disks {
            tr += d.read_mbs;
            tw += d.write_mbs;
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

        // --- Nets: per-iface + total (lo excluded at the collector) ---
        let (mut nrx, mut ntx) = (0.0, 0.0);
        for n in &s.nets {
            nrx += n.rx_mbs;
            ntx += n.tx_mbs;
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
        prune2(&mut self.gpu_total, cutoff);
        cap2(&mut self.gpu_total);
        for e in &mut self.gpus {
            prune2(e, cutoff);
            cap2(e);
        }
        prune2(&mut self.disk_total, cutoff);
        cap2(&mut self.disk_total);
        for (_, e) in &mut self.disks {
            prune2(e, cutoff);
            cap2(e);
        }
        prune2(&mut self.net_total, cutoff);
        cap2(&mut self.net_total);
        for (_, _, e) in &mut self.nets {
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
        let snap = self.shared.latest.lock().ok().and_then(|g| g.clone());
        let u = self.unit();

        // Append plot history once per collector snapshot (ts dedupe: input
        // repaints must not duplicate points).
        if let Some(s) = &snap {
            if s.ts_ms != self.hist.last_ts {
                self.hist.push(s);
            }
        }

        // ---- header: host · banner · logging chip · unit toggle ----
        egui::TopBottomPanel::top("header")
            .frame(
                egui::Frame::none()
                    .fill(rgb(theme::PANEL))
                    .inner_margin(10.0)
                    .stroke(egui::Stroke::new(1.0_f32, rgb(theme::HAIRLINE))),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let (banner, color) = match &snap {
                        None => ("warming up collectors...", theme::TEXT_MUTED),
                        Some(s) => {
                            let score =
                                s.bottlenecks.iter().map(|h| h.score).fold(0.0f64, f64::max);
                            // Fix #3: informational throttles (gpu-idle & co)
                            // must not paint the banner crimson on an idle box.
                            let saturated = score >= 0.95
                                || s.gpus.iter().any(|g| theme::is_real_throttle(&g.throttle));
                            (s.banner.as_str(), theme::state_color(score, saturated))
                        }
                    };
                    if let Some(s) = &snap {
                        ui.label(cell(
                            format!("{}  ·  poll {}ms", s.host.hostname, s.interval_ms),
                            theme::TEXT_MUTED,
                        ));
                        ui.separator();
                    }
                    ui.label(cell(banner, color));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button(if self.celsius { "°C" } else { "°F" }).clicked() {
                            self.celsius = !self.celsius;
                        }
                        ui.separator();
                        let logging = self.shared.logging();
                        ui.label(cell(
                            if logging { "JSONL on" } else { "JSONL off" },
                            if logging { theme::TEXT } else { theme::TEXT_MUTED },
                        ));
                    });
                });
            });

        // ---- tab bar (restrained, style lock) ----
        egui::TopBottomPanel::top("tabs")
            .frame(
                egui::Frame::none()
                    .fill(rgb(theme::PANEL))
                    .inner_margin(egui::Margin::symmetric(8.0, 2.0))
                    .stroke(egui::Stroke::new(1.0_f32, rgb(theme::HAIRLINE))),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    for (tab, label) in TABS {
                        if ui.selectable_label(self.tab == tab, label).clicked() {
                            self.tab = tab;
                        }
                    }
                });
            });

        egui::TopBottomPanel::bottom("status")
            .frame(
                egui::Frame::none()
                    .fill(rgb(theme::PANEL))
                    .inner_margin(6.0)
                    .stroke(egui::Stroke::new(1.0_f32, rgb(theme::HAIRLINE))),
            )
            .show(ctx, |ui| {
                let badges = snap.as_ref().map(|s| s.degraded.len()).unwrap_or(0);
                let logging = self.shared.logging();
                let mut status = format!(
                    "chokepoint v{}  ·  {} badges",
                    env!("CARGO_PKG_VERSION"),
                    badges
                );
                if logging {
                    status.push_str("  ·  JSONL logging");
                }
                ui.label(cell(status, theme::TEXT_MUTED));
            });

        egui::CentralPanel::default().show(ctx, |ui| {
            match self.tab {
                Tab::Overview => {
                    let Some(s) = &snap else { return };
                    egui::ScrollArea::vertical().auto_shrink([false; 2]).show(ui, |ui| {
                        section(ui, "GPUs", |ui| gpu_table(ui, s, u));
                        section(ui, "Memory / CPU", |ui| {
                            ui.horizontal(|ui| {
                                ui.vertical(|ui| mem_block(ui, s));
                                ui.separator();
                                ui.vertical(|ui| cpu_block(ui, s, u));
                            });
                        });
                        section(ui, "PCIe lanes", |ui| lane_table(ui, s));
                        section(ui, "Top processes", |ui| proc_table(ui, s));
                        if !s.degraded.is_empty() {
                            section(ui, "Degraded / gated", |ui| {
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
                            ui.label(cell("no NVIDIA GPUs (NVML off or absent)", theme::TEXT_MUTED));
                            return;
                        }
                        section(ui, "GPU PCIe throughput — all GPUs (MB/s)", |ui| {
                            rate_plot(
                                ui,
                                "gpu_total",
                                &self.hist.gpu_total,
                                "RX",
                                "TX",
                            );
                        });
                        for g in &s.gpus {
                            let idx = g.index as usize;
                            let hist = self.hist.gpus.get(idx).cloned().unwrap_or_default();
                            section(
                                ui,
                                &format!("GPU{} {} — PCIe (MB/s)", g.index, trunc(&g.name, 24)),
                                |ui| {
                                    rate_plot(ui, &format!("gpu_{}", g.index), &hist, "RX", "TX");
                                },
                            );
                        }
                    });
                }
                Tab::Storage => {
                    let Some(s) = &snap else { return };
                    egui::ScrollArea::vertical().auto_shrink([false; 2]).show(ui, |ui| {
                        section(ui, "Disks", |ui| disk_table(ui, s, u));
                        section(ui, "Disk throughput — all disks (MB/s, R/W)", |ui| {
                            rate_plot(
                                ui,
                                "disk_total",
                                &self.hist.disk_total,
                                "read",
                                "write",
                            );
                        });
                        for (dev, hist) in self.hist.disks.clone() {
                            section(ui, &format!("{dev} (MB/s, R/W)"), |ui| {
                                rate_plot(ui, &format!("disk_{dev}"), &hist, "read", "write");
                            });
                        }
                    });
                }
                Tab::Net => {
                    let Some(s) = &snap else { return };
                    egui::ScrollArea::vertical().auto_shrink([false; 2]).show(ui, |ui| {
                        section(ui, "Interfaces", |ui| net_table(ui, s));
                        section(ui, "Network throughput — all ifaces (MB/s)", |ui| {
                            rate_plot(ui, "net_total", &self.hist.net_total, "RX", "TX");
                        });
                        let now_t = self.hist.net_total.a.last().map(|p| p.0).unwrap_or(0.0);
                        for (iface, kind, hist) in self.hist.nets.clone() {
                            // Plot phys/vpn always; virtual only when active
                            // recently (docker/veth noise otherwise).
                            let active = hist
                                .a
                                .last()
                                .or(hist.b.last())
                                .map(|p| now_t - p.0 < 60.0)
                                .unwrap_or(false);
                            if kind == "phys" || kind == "vpn" || active {
                                section(ui, &format!("{iface} [{kind}] (MB/s)"), |ui| {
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

fn section(ui: &mut egui::Ui, title: &str, add: impl FnOnce(&mut egui::Ui)) {
    ui.add_space(6.0);
    ui.label(cell(format!("{}  ", title.to_uppercase()), theme::TEXT_MUTED).small());
    add(ui);
}

/// Time-series plot: series A (steel blue) + B (slate teal), MB/s, rolling
/// window. Latest values ride in the section title row via the caller; here we
/// keep the plot itself clean per the style lock (grid on RECESSED, hairlines).
fn rate_plot(ui: &mut egui::Ui, id: &str, hist: &TwoSeries, a_name: &str, b_name: &str) {
    let la = hist.a.last().map(|p| p.1).unwrap_or(0.0);
    let lb = hist.b.last().map(|p| p.1).unwrap_or(0.0);
    ui.horizontal(|ui| {
        ui.label(cell(format!("{a_name} {}", fmt_mbs(la)), theme::ACCENT_PRIMARY).small());
        ui.label(cell(format!("  {b_name} {}", fmt_mbs(lb)), theme::ACCENT_SECONDARY).small());
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let span = hist
                .a
                .last()
                .zip(hist.a.first())
                .map(|(l, f)| l.0 - f.0)
                .unwrap_or(0.0);
            ui.label(
                cell(format!("{:>5.0}s window", span), theme::TEXT_MUTED).small(),
            );
        });
    });
    let plot = Plot::new(id)
        .height(120.0)
        .show_grid([true, true])
        .legend(Legend::default().position(egui_plot::Corner::LeftTop))
        .x_axis_formatter(|m, _| format!("{:.0}", m.value))
        .y_axis_formatter(|m, _| format!("{:.0}", m.value))
        .y_axis_label("MB/s");
    plot.show(ui, |plot_ui| {
        if hist.a.len() > 1 {
            plot_ui.line(
                Line::new(to_points(&hist.a))
                    .color(rgb(theme::ACCENT_PRIMARY))
                    .width(1.5_f32)
                    .name(a_name),
            );
        }
        if hist.b.len() > 1 {
            plot_ui.line(
                Line::new(to_points(&hist.b))
                    .color(rgb(theme::ACCENT_SECONDARY))
                    .width(1.5_f32)
                    .name(b_name),
            );
        }
    });
}

fn gpu_table(ui: &mut egui::Ui, s: &Snapshot, u: TempUnit) {
    if s.gpus.is_empty() {
        ui.label(cell("no NVIDIA GPUs (NVML off or absent)", theme::TEXT_MUTED));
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
            ("cores", format!("{} @ {:>5.0} MHz", c.per_core_pct.len(), c.avg_mhz)),
            ("pkg temp", fmt_temp(c.pkg_temp_c, u)),
            ("load 1/5/15", format!("{:.2} / {:.2} / {:.2}", c.load_1, c.load_5, c.load_15)),
            ("ctxt/s", format!("{:.0}", c.ctxt_ps)),
            ("PSI cpu some/full", format!("{:.1}% / {:.1}%", c.psi_some_avg10, c.psi_full_avg10)),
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

fn proc_table(ui: &mut egui::Ui, s: &Snapshot) {
    egui::Grid::new("procs").num_columns(7).spacing([12.0, 2.0]).striped(true).show(ui, |ui| {
        for c in ["PID", "NAME", "CPU%", "RSS", "READ", "WRITE", "GPU"] {
            ui.label(cell(c, theme::TEXT_MUTED));
        }
        ui.end_row();
        for p in s.procs.iter().take(10) {
            let gpu = if p.gpu_vram_bytes > 0 {
                format!("{} [{}]", fmt_bytes(p.gpu_vram_bytes), p.gpu_indices)
            } else {
                String::new()
            };
            ui.label(cell(format!("{:<7}", p.pid), theme::TEXT_MUTED));
            ui.label(cell(trunc(&p.name, 24), theme::TEXT));
            ui.label(cell(format!("{:>5.1}", p.cpu_pct), theme::TEXT));
            ui.label(cell(fmt_bytes(p.rss_kb * 1024), theme::TEXT));
            ui.label(cell(fmt_mbs(p.read_mbs), theme::TEXT));
            ui.label(cell(fmt_mbs(p.write_mbs), theme::TEXT));
            ui.label(cell(gpu, theme::TEXT_MUTED));
            ui.end_row();
        }
    });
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
                let util_c = if d.util_pct >= 90.0 { theme::WARN } else { theme::TEXT };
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
    section(ui, "JSONL logging", |ui| {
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
    // CLI-style overrides for the GUI binary.
    let mut argv = std::env::args().skip(1);
    while let Some(a) = argv.next() {
        match a.as_str() {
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
            "--help" | "-h" => {
                println!("chokepoint-gui [--celsius] [--no-nvml] [--interval MS] [--jsonl PATH]");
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
            cc.egui_ctx.set_visuals(v);
            let mut app = App::new(cfg, cc.egui_ctx.clone());
            if let Some(p) = preset_log {
                app.log_path = p;
            }
            Ok(Box::new(app))
        }),
    )
}