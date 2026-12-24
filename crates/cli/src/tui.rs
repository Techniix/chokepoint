//! ratatui dashboard — midnight-slate engineering instrument (style lock 12-11).
//! 4 views: Overview · GPUs + PCIe · Memory + CPU + Net · Processes.
//! Keys: q quit · t/Tab view · 1-4 jump · u °F/°C · l toggle JSONL logging.
//!
//! All colors come from chokepoint_core::theme — never hardcoded here.
//! Lane semantics (Drew 12-11): below-max links are informational (BIFURCATED
//! muted / BELOW-MAX amber); crimson strictly for active AER deltas, link
//! saturation, or throttle. Block chars ▁▂▃▄▅▆▇█ stay; no emojis anywhere.
use std::io;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crossterm::event::{self, Event, KeyCode, KeyEventKind};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Cell, Gauge, Paragraph, Row, Sparkline, Table, Tabs};
use ratatui::Terminal;

use chokepoint_core::theme;
use chokepoint_core::types::{GpuSample, Snapshot};
use chokepoint_core::units::{fmt_bytes, fmt_mbs, fmt_temp, TempUnit};
use chokepoint_core::SharedState;

const VIEWS: [&str; 4] = ["Overview", "GPUs + PCIe", "Memory + CPU + Net", "Processes"];
const HIST: usize = 120;

// ---------- theme translation (single point: theme::Rgb -> ratatui) ----------

fn rgb(c: theme::Rgb) -> Color {
    Color::Rgb(c.0, c.1, c.2)
}
fn fg(c: theme::Rgb) -> Style {
    Style::default().fg(rgb(c))
}
fn muted() -> Style {
    fg(theme::TEXT_MUTED)
}
fn panel(title: &str) -> Block<'static> {
    Block::default()
        .borders(Borders::ALL)
        .border_style(fg(theme::BORDER_MUTED))
        .title(Span::styled(format!(" {title} "), fg(theme::TEXT)))
}
fn header(cells: &[&str]) -> Row<'static> {
    Row::new(
        cells
            .iter()
            .map(|c| Cell::from(Span::styled((*c).to_string(), muted().add_modifier(Modifier::BOLD)))),
    )
}
/// Right-aligned fixed-width numeric cell — digits never jitter.
fn num(v: impl std::fmt::Display, width: usize) -> Cell<'static> {
    Cell::from(Span::styled(format!("{v:>width$}"), fg(theme::TEXT)))
}
fn txt(s: impl std::fmt::Display) -> Cell<'static> {
    Cell::from(Span::styled(s.to_string(), fg(theme::TEXT)))
}
fn cellc(s: impl std::fmt::Display, c: theme::Rgb) -> Cell<'static> {
    Cell::from(Span::styled(s.to_string(), fg(c)))
}
fn util_color(pct: u32) -> theme::Rgb {
    if pct >= 95 {
        theme::CRITICAL
    } else if pct >= 80 {
        theme::WARN
    } else {
        theme::ACCENT_PRIMARY
    }
}
fn throttled(g: &GpuSample) -> bool {
    // Single source: theme::is_real_throttle (Fix #3, 12-11). Semantics unchanged.
    theme::is_real_throttle(&g.throttle)
}

// ---------- app + terminal lifecycle ----------

pub struct App {
    view: usize,
    unit: TempUnit,
    note: String,
}

pub fn run(shared: &Arc<SharedState>) -> io::Result<()> {
    let mut app = App {
        view: 0,
        unit: shared.cfg.lock().map(|c| c.temp_unit).unwrap_or_default(),
        note: String::new(),
    };
    crossterm::terminal::enable_raw_mode()?;
    let mut stdout = io::stdout();
    crossterm::execute!(stdout, crossterm::terminal::EnterAlternateScreen)?;
    // Panic safety: never leave the user's terminal in raw/alt-screen mode.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = crossterm::execute!(io::stdout(), crossterm::terminal::LeaveAlternateScreen);
        let _ = crossterm::terminal::disable_raw_mode();
        default_hook(info);
    }));
    let result = draw_loop(shared, &mut app, &mut stdout);
    crossterm::execute!(stdout, crossterm::terminal::LeaveAlternateScreen)?;
    crossterm::terminal::disable_raw_mode()?;
    result
}

fn draw_loop(
    shared: &Arc<SharedState>,
    app: &mut App,
    stdout: &mut impl io::Write,
) -> io::Result<()> {
    let mut terminal = Terminal::new(CrosstermBackend::new(&mut *stdout))?;
    loop {
        let hist = shared.ring.last(HIST);
        let latest = shared.latest.lock().ok().and_then(|l| l.clone());
        terminal.draw(|f| draw(f, shared, app, latest.as_ref(), &hist))?;
        if event::poll(Duration::from_millis(250))? {
            if let Event::Key(k) = event::read()? {
                if k.kind != KeyEventKind::Press {
                    continue;
                }
                match k.code {
                    KeyCode::Char('q') => break,
                    KeyCode::Char('t') | KeyCode::Tab => {
                        app.view = (app.view + 1) % VIEWS.len()
                    }
                    KeyCode::Char('u') => app.unit = app.unit.toggle(),
                    KeyCode::Char(c @ '1'..='4') => {
                        app.view = (c as u8 - b'1') as usize
                    }
                    KeyCode::Char('l') => {
                        if shared.logging() {
                            shared.stop_logging();
                            app.note = "logging stopped".to_string();
                        } else {
                            let ts = SystemTime::now()
                                .duration_since(UNIX_EPOCH)
                                .map(|d| d.as_secs())
                                .unwrap_or(0);
                            let p = format!("./chokepoint-{ts}.jsonl");
                            match shared.start_logging(Some(&p), None) {
                                Ok(()) => app.note = format!("logging -> {p}"),
                                Err(e) => app.note = format!("log open failed: {e}"),
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    Ok(())
}

// ---------- frame ----------

fn draw(
    f: &mut ratatui::Frame,
    shared: &Arc<SharedState>,
    app: &mut App,
    latest: Option<&Snapshot>,
    hist: &[Snapshot],
) {
    let area = f.area();
    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3), // banner
            Constraint::Length(1), // tabs
            Constraint::Min(0),    // body
            Constraint::Length(1), // status strip
        ])
        .split(area);
    draw_banner(f, root[0], latest);
    let tabs = Tabs::new(VIEWS.iter().map(|s| Line::from(*s)).collect::<Vec<_>>())
        .select(app.view)
        .divider("   ")
        .style(muted())
        .highlight_style(
            fg(theme::ACCENT_PRIMARY).add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
        );
    f.render_widget(tabs, root[1]);
    match app.view {
        0 => view_overview(f, root[2], latest, hist, app.unit),
        1 => view_gpus(f, root[2], latest, app.unit),
        2 => view_mem_cpu_net(f, root[2], latest, hist, app.unit),
        _ => view_procs(f, root[2], latest),
    }
    draw_status(f, root[3], shared, app, latest);
}

fn draw_banner(f: &mut ratatui::Frame, area: Rect, latest: Option<&Snapshot>) {
    let (text, col) = match latest {
        None => ("warming up".to_string(), theme::TEXT_MUTED),
        // Idle is muted text — never bright green (not in the palette).
        Some(s) if s.bottlenecks.is_empty() => (s.banner.clone(), theme::TEXT_MUTED),
        Some(s) => {
            let score = s.bottlenecks.iter().map(|h| h.score).fold(0.0f64, f64::max);
            let saturated = score >= 0.95 || s.gpus.iter().any(throttled);
            (s.banner.clone(), theme::state_color(score, saturated))
        }
    };
    f.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(" BOTTLENECK  ", muted()),
            Span::styled(text, fg(col).add_modifier(Modifier::BOLD)),
        ]))
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(fg(theme::HAIRLINE))
                .title(Span::styled(" Chokepoint ", fg(theme::TEXT))),
        ),
        area,
    );
}

fn draw_status(
    f: &mut ratatui::Frame,
    area: Rect,
    shared: &Arc<SharedState>,
    app: &App,
    latest: Option<&Snapshot>,
) {
    let host = latest.map(|s| s.host.hostname.as_str()).unwrap_or("-");
    let poll = shared.cfg.lock().map(|c| c.interval_ms).unwrap_or(0);
    let log = if shared.logging() {
        "logging: on"
    } else {
        "logging: off"
    };
    let state = match latest {
        None => "-",
        Some(s) if s.bottlenecks.is_empty() => "clear",
        Some(_) => "LIMITER",
    };
    let badges = latest.map(|s| s.degraded.len()).unwrap_or(0);
    let mut line = format!(
        "{host}  ·  poll {poll}ms  ·  {log}  ·  bottleneck: {state}  ·  {}  ·  {badges} badges",
        app.unit.label()
    );
    if !app.note.is_empty() {
        line.push_str(&format!("  ·  {}", app.note));
    }
    f.render_widget(Paragraph::new(Line::from(Span::styled(line, muted()))), area);
}

// ---------- view 0: overview ----------

fn view_overview(
    f: &mut ratatui::Frame,
    area: Rect,
    latest: Option<&Snapshot>,
    hist: &[Snapshot],
    unit: TempUnit,
) {
    let Some(s) = latest else {
        f.render_widget(
            Paragraph::new(Span::styled("waiting for first sample...", muted())),
            area,
        );
        return;
    };
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(55), Constraint::Percentage(45)])
        .split(area);

    // Left: per-GPU utilization gauges + disk aggregate
    let mut constraints: Vec<Constraint> = s.gpus.iter().map(|_| Constraint::Length(3)).collect();
    constraints.push(Constraint::Length(3));
    constraints.push(Constraint::Min(0));
    let left = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(cols[0]);
    for (i, g) in s.gpus.iter().enumerate() {
        f.render_widget(gpu_gauge(g, unit), left[i]);
    }
    let disk_total: f64 = s.disks.iter().map(|d| d.read_mbs + d.write_mbs).sum();
    f.render_widget(
        Gauge::default()
            .ratio((disk_total / 4000.0).clamp(0.0, 1.0))
            .label(format!(" Disk aggregate  {}", fmt_mbs(disk_total)))
            .gauge_style(fg(util_color((disk_total / 40.0).min(100.0) as u32)))
            .block(panel("Storage")),
        left[s.gpus.len()],
    );

    // Right: scrolling traces — primary steel blue / secondary slate teal
    let sm_hist: Vec<u64> = hist
        .iter()
        .map(|h| {
            h.gpus
                .iter()
                .map(|g| g.sm_util_pct as u64)
                .sum::<u64>()
                / h.gpus.len().max(1) as u64
        })
        .collect();
    let disk_hist: Vec<u64> = hist
        .iter()
        .map(|h| (h.disks.iter().map(|d| d.read_mbs + d.write_mbs).sum::<f64>()) as u64)
        .collect();
    let mem_hist: Vec<u64> = hist
        .iter()
        .map(|h| h.memory.available / 1_000_000_000)
        .collect();
    let net_hist: Vec<u64> = hist
        .iter()
        .map(|h| (h.nets.iter().map(|n| n.rx_mbs + n.tx_mbs).sum::<f64>()) as u64)
        .collect();
    let right = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(4); 4])
        .split(cols[1]);
    let sparks = [
        ("GPU SM avg %", sm_hist, theme::ACCENT_PRIMARY),
        ("Disk MB/s", disk_hist, theme::ACCENT_SECONDARY),
        ("RAM avail GB", mem_hist, theme::ACCENT_PRIMARY),
        ("Net MB/s", net_hist, theme::ACCENT_SECONDARY),
    ];
    for (i, (title, data, color)) in sparks.into_iter().enumerate() {
        f.render_widget(
            Sparkline::default()
                .data(&data)
                .style(fg(color))
                .block(panel(title)),
            right[i],
        );
    }
}

fn gpu_gauge(g: &GpuSample, unit: TempUnit) -> Gauge<'static> {
    let col = if throttled(g) {
        theme::CRITICAL
    } else {
        util_color(g.sm_util_pct)
    };
    Gauge::default()
        .ratio((g.sm_util_pct as f64 / 100.0).clamp(0.0, 1.0))
        .label(format!(
            " GPU{}  {}  {}%  {}  {}",
            g.index,
            g.name,
            g.sm_util_pct,
            fmt_bytes(g.vram_used),
            fmt_temp(g.temp_c, unit)
        ))
        .gauge_style(fg(col))
}

// ---------- view 1: GPUs + PCIe lanes ----------

fn view_gpus(
    f: &mut ratatui::Frame,
    area: Rect,
    latest: Option<&Snapshot>,
    unit: TempUnit,
) {
    let Some(s) = latest else { return };
    let split = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(52), Constraint::Percentage(48)])
        .split(area);

    let gpu_hdr = header(&[
        "#", "Name", "SM%", "Mem%", "VRAM", "Temp", "Pwr/Lim", "SM/MHz", "Mem/MHz", "Throttle",
        "NVLink", "PCIe RX", "PCIe TX", "Link",
    ]);
    let rows: Vec<Row> = s
        .gpus
        .iter()
        .map(|g| {
            let throttle_cell = if throttled(g) {
                cellc(g.throttle.clone(), theme::CRITICAL)
            } else if g.throttle.is_empty() {
                txt("")
            } else {
                cellc(g.throttle.clone(), theme::TEXT_MUTED)
            };
            Row::new(vec![
                num(g.index, 2),
                txt(g.name.clone()),
                num(g.sm_util_pct, 4),
                num(g.mem_util_pct, 4),
                txt(format!(
                    "{}/{}",
                    fmt_bytes(g.vram_used),
                    fmt_bytes(g.vram_total)
                )),
                txt(fmt_temp(g.temp_c, unit)),
                txt(if g.power_w >= 0.0 {
                    format!("{:.0}/{:.0}W", g.power_w, g.power_limit_w)
                } else {
                    "n/a".to_string()
                }),
                num(g.sm_clock_mhz, 5),
                num(g.mem_clock_mhz, 5),
                throttle_cell,
                txt(format!("{}/{}", g.nvlink_active, g.nvlink_total)),
                txt(fmt_mbs(g.pcie_rx_mbs)),
                txt(fmt_mbs(g.pcie_tx_mbs)),
                txt(if g.pcie_link.is_empty() {
                    "-"
                } else {
                    g.pcie_link.as_str()
                }),
            ])
        })
        .collect();
    f.render_widget(
        Table::new(
            rows,
            [
                Constraint::Length(2),
                Constraint::Min(18),
                Constraint::Length(4),
                Constraint::Length(4),
                Constraint::Length(16),
                Constraint::Length(6),
                Constraint::Length(10),
                Constraint::Length(6),
                Constraint::Length(7),
                Constraint::Min(10),
                Constraint::Length(6),
                Constraint::Length(9),
                Constraint::Length(9),
                Constraint::Length(8),
            ],
        )
        .header(gpu_hdr)
        .block(panel("GPUs (NVML via dlopen)")),
        split[0],
    );

    // Lane semantics (Drew 12-11): AER delta active -> crimson; below-max ->
    // informational only (BIFURCATED muted / BELOW-MAX amber); healthy -> blank.
    let lane_hdr = header(&[
        "BDF", "Kind", "Device", "NUMA", "Current", "Max", "Link state", "AER corr", "AER unc",
    ]);
    let lrows: Vec<Row> = s
        .lanes
        .iter()
        .map(|l| {
            let aer = l.aer_correctable + l.aer_uncorrectable;
            let (state_txt, state_col) = if aer > 0 {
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
            Row::new(vec![
                txt(l.bdf.clone()),
                txt(l.kind.clone()),
                txt(l.device.clone()),
                num(l.numa, 4),
                txt(format!("Gen{} x{}", l.cur_gen, l.cur_width)),
                txt(format!("Gen{} x{}", l.max_gen, l.max_width)),
                cellc(state_txt, state_col),
                num(l.aer_correctable, 8),
                num(l.aer_uncorrectable, 8),
            ])
        })
        .collect();
    f.render_widget(
        Table::new(
            lrows,
            [
                Constraint::Length(12),
                Constraint::Length(5),
                Constraint::Min(20),
                Constraint::Length(5),
                Constraint::Length(9),
                Constraint::Length(9),
                Constraint::Length(11),
                Constraint::Length(8),
                Constraint::Length(8),
            ],
        )
        .header(lane_hdr)
        .block(panel("PCIe lanes (crimson = active AER only; below-max informational)")),
        split[1],
    );
}

// ---------- view 2: memory + CPU + net ----------

fn view_mem_cpu_net(
    f: &mut ratatui::Frame,
    area: Rect,
    latest: Option<&Snapshot>,
    hist: &[Snapshot],
    unit: TempUnit,
) {
    let Some(s) = latest else { return };
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage(40),
            Constraint::Percentage(35),
            Constraint::Min(0),
        ])
        .split(area);

    // Memory
    let m = &s.memory;
    let psi_col = if m.psi_full_avg10 >= 5.0 {
        theme::CRITICAL
    } else if m.psi_some_avg10 >= 25.0 {
        theme::WARN
    } else {
        theme::TEXT
    };
    let mem_lines = vec![
        Line::from(Span::styled(
            format!(
                "Total {}   Available {}   Cached {}   Shmem {}   Dirty {}",
                fmt_bytes(m.total),
                fmt_bytes(m.available),
                fmt_bytes(m.cached),
                fmt_bytes(m.shmem),
                fmt_bytes(m.dirty_kb * 1024)
            ),
            fg(theme::TEXT),
        )),
        Line::from(Span::styled(
            format!(
                "Swap {} used of {}   churn in {} out {}   NUMA nodes {}",
                fmt_bytes(m.swap_total - m.swap_free),
                fmt_bytes(m.swap_total),
                fmt_mbs(m.pgpgin_kbs * 1024.0 / 1e6),
                fmt_mbs(m.pgpgout_kbs * 1024.0 / 1e6),
                m.numa_nodes
            ),
            fg(theme::TEXT_MUTED),
        )),
        Line::from(vec![
            Span::styled(
                format!("PSI mem some/full {:.2}/{:.2}%", m.psi_some_avg10, m.psi_full_avg10),
                fg(psi_col),
            ),
            Span::styled(
                "   DDR via uncore PMU: gated (M2 = STREAM-measured ceiling)",
                fg(theme::TEXT_MUTED),
            ),
        ]),
    ];
    let mem_area = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(70), Constraint::Percentage(30)])
        .split(rows[0]);
    f.render_widget(Paragraph::new(mem_lines).block(panel("Memory")), mem_area[0]);
    let ram_hist: Vec<u64> = hist
        .iter()
        .map(|h| h.memory.available / 1_000_000_000)
        .collect();
    f.render_widget(
        Sparkline::default()
            .data(&ram_hist)
            .style(fg(theme::ACCENT_PRIMARY))
            .block(panel("RAM avail GB")),
        mem_area[1],
    );

    // CPU
    let c = &s.cpu;
    let cpu_col = if c.psi_full_avg10 >= 10.0 || c.io_psi_full_avg10 >= 10.0 {
        theme::CRITICAL
    } else {
        theme::TEXT
    };
    let cpu_lines = vec![
        Line::from(Span::styled(
            format!(
                "Load {:.2}  {:.2}  {:.2}    avg {} MHz    pkg {}    ctxt/s {:.0}",
                c.load_1,
                c.load_5,
                c.load_15,
                c.avg_mhz,
                fmt_temp(c.pkg_temp_c, unit),
                c.ctxt_ps
            ),
            fg(theme::TEXT),
        )),
        Line::from(Span::styled(
            format!(
                "PSI cpu {:.2}/{:.2}%   io {:.2}/{:.2}%",
                c.psi_some_avg10,
                c.psi_full_avg10,
                c.io_psi_some_avg10,
                c.io_psi_full_avg10
            ),
            fg(cpu_col),
        )),
        core_strip(&c.per_core_pct),
    ];
    f.render_widget(
        Paragraph::new(cpu_lines)
            .block(panel("CPU  (per-core: <5 <20 <40 <60 <80 >=80)")),
        rows[1],
    );

    // Network
    let nheader = header(&[
        "Iface", "Kind", "State", "Speed", "RX", "TX", "Drops R/T", "Errs R/T",
    ]);
    let nrows: Vec<Row> = s
        .nets
        .iter()
        .map(|n| {
            Row::new(vec![
                txt(n.iface.clone()),
                txt(n.kind.clone()),
                if n.up {
                    cellc("up", theme::ACCENT_SECONDARY)
                } else {
                    cellc("down", theme::TEXT_MUTED)
                },
                txt(if n.speed_mbps > 0 {
                    format!("{}M", n.speed_mbps)
                } else {
                    "-".to_string()
                }),
                txt(fmt_mbs(n.rx_mbs)),
                txt(fmt_mbs(n.tx_mbs)),
                txt(format!("{}/{}", n.rx_dropped, n.tx_dropped)),
                txt(format!("{}/{}", n.rx_errors, n.tx_errors)),
            ])
        })
        .collect();
    f.render_widget(
        Table::new(
            nrows,
            [
                Constraint::Min(10),
                Constraint::Length(7),
                Constraint::Length(5),
                Constraint::Length(6),
                Constraint::Length(10),
                Constraint::Length(10),
                Constraint::Length(10),
                Constraint::Length(10),
            ],
        )
        .header(nheader)
        .block(panel("Network")),
        rows[2],
    );
}

fn core_strip(pcts: &[f32]) -> Line<'static> {
    let spans: Vec<Span> = pcts
        .iter()
        .map(|p| {
            let ch = match p {
                x if *x >= 80.0 => '█',
                x if *x >= 60.0 => '▇',
                x if *x >= 40.0 => '▆',
                x if *x >= 20.0 => '▅',
                x if *x >= 5.0 => '▄',
                _ => '▁',
            };
            let col = if *p >= 80.0 {
                theme::CRITICAL
            } else if *p >= 50.0 {
                theme::WARN
            } else {
                theme::ACCENT_SECONDARY
            };
            Span::styled(ch.to_string(), fg(col))
        })
        .collect();
    Line::from(spans)
}

// ---------- view 3: processes ----------

fn view_procs(f: &mut ratatui::Frame, area: Rect, latest: Option<&Snapshot>) {
    let Some(s) = latest else { return };
    let header = header(&[
        "PID", "Name", "CPU%", "RSS", "Read", "Write", "GPU VRAM", "GPUs",
    ]);
    let rows: Vec<Row> = s
        .procs
        .iter()
        .take(24)
        .map(|p| {
            Row::new(vec![
                num(p.pid, 7),
                txt(p.name.clone()),
                num(format!("{:.1}", p.cpu_pct), 5),
                txt(fmt_bytes(p.rss_kb * 1024)),
                txt(fmt_mbs(p.read_mbs)),
                txt(fmt_mbs(p.write_mbs)),
                if p.gpu_vram_bytes > 0 {
                    cellc(fmt_bytes(p.gpu_vram_bytes), theme::ACCENT_PRIMARY)
                } else {
                    txt("-")
                },
                txt(if p.gpu_indices.is_empty() {
                    "-"
                } else {
                    p.gpu_indices.as_str()
                }),
            ])
        })
        .collect();
    f.render_widget(
        Table::new(
            rows,
            [
                Constraint::Length(7),
                Constraint::Min(16),
                Constraint::Length(5),
                Constraint::Length(9),
                Constraint::Length(10),
                Constraint::Length(10),
                Constraint::Length(10),
                Constraint::Length(6),
            ],
        )
        .header(header)
        .block(panel("Top processes (GPU VRAM join via NVML; disk io own-user without sudo)")),
        area,
    );
}
