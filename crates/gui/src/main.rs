//! chokepoint-gui — M1 minimal eframe window (midnight-slate style lock 12-11).
//!
//! Scope: working dark window that proves the P620 launch gate — banner, GPU
//! table, memory/CPU summary, PCIe lane map, top procs, degraded badges,
//! °F/°C toggle. Plots + full 5-tab layout arrive in M2. All colors come from
//! chokepoint_core::theme — never hardcoded here. Lane semantics (Drew 12-11):
//! BIFURCATED muted / BELOW-MAX amber; crimson strictly for active AER deltas,
//! link saturation, or throttle. No emojis anywhere.
use std::sync::atomic::Ordering;
use std::sync::Arc;

use chokepoint_core::theme;
use chokepoint_core::types::{GpuSample, Snapshot};
use chokepoint_core::units::{fmt_bytes, fmt_mbs, fmt_temp, TempUnit};
use chokepoint_core::{spawn, Config, SharedState};
use eframe::egui;

fn rgb(t: (u8, u8, u8)) -> egui::Color32 {
    egui::Color32::from_rgb(t.0, t.1, t.2)
}

/// Monospace cell text in a theme color — the only text style the tables use.
fn cell(t: impl Into<String>, c: (u8, u8, u8)) -> egui::RichText {
    egui::RichText::new(t.into()).monospace().color(rgb(c))
}

struct App {
    shared: Arc<SharedState>,
    handle: Option<std::thread::JoinHandle<()>>,
    celsius: bool,
}

impl App {
    fn new(cfg: Config) -> Self {
        let shared = SharedState::new(&cfg);
        let handle = Some(spawn(shared.clone()));
        Self { shared, handle, celsius: false }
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
        ctx.request_repaint_after(std::time::Duration::from_millis(500));
        let snap = self.shared.latest.lock().ok().and_then(|g| g.clone());
        let u = self.unit();

        // ---- header: host · banner · unit toggle ----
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
                            let saturated =
                                score >= 0.95 || s.gpus.iter().any(|g| !g.throttle.is_empty());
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
                    });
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
                ui.label(cell(
                    format!("chokepoint v{}  ·  {} badges", env!("CARGO_PKG_VERSION"), badges),
                    theme::TEXT_MUTED,
                ));
            });

        egui::CentralPanel::default().show(ctx, |ui| {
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
                let throttled = !gp.throttle.is_empty();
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
                let th = if throttled { gp.throttle.as_str() } else { "-" };
                let tc = if throttled { theme::CRITICAL } else { theme::TEXT_MUTED };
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
                format!("{} / {}", fmt_mbs(m.pgpgin_kbs / 1024.0), fmt_mbs(m.pgpgout_kbs / 1024.0)),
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
            ui.label(cell(format!("{:>4}", l.numa), theme::TEXT));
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

fn trunc(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        let t: String = s.chars().take(n - 1).collect();
        format!("{t}…")
    }
}

fn main() -> eframe::Result {
    let mut cfg = Config::new();
    // CLI-style overrides for the GUI binary (kept tiny in M1).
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
            "--help" | "-h" => {
                println!("chokepoint-gui [--celsius] [--no-nvml] [--interval MS]");
                return Ok(());
            }
            _ => eprintln!("ignoring arg: {a}"),
        }
    }

    let app = App::new(cfg);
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
        Box::new(|cc| {
            let mut v = egui::Visuals::dark();
            v.panel_fill = rgb(theme::CANVAS);
            v.faint_bg_color = rgb(theme::PANEL);
            v.extreme_bg_color = rgb(theme::RECESSED);
            v.override_text_color = Some(rgb(theme::TEXT));
            v.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0_f32, rgb(theme::HAIRLINE));
            cc.egui_ctx.set_visuals(v);
            Ok(Box::new(app))
        }),
    )
}
