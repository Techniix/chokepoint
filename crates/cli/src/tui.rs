//! ratatui dashboard — 4 views: Overview (banner + gauges + sparklines),
//! GPUs + PCIe lanes, Memory + CPU + Net, Processes.
//! Keys: q quit · t/Tab next view · 1-4 direct · u °F/°C · l toggle JSONL logging.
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

use chokepoint_core::types::Snapshot;
use chokepoint_core::units::{fmt_bytes, fmt_mbs, fmt_temp, TempUnit};
use chokepoint_core::SharedState;

const VIEWS: [&str; 4] = ["Overview", "GPUs + PCIe", "Memory + CPU + Net", "Processes"];
const HIST: usize = 120;

pub struct App {
    view: usize,
    unit: TempUnit,
    status: String,
}

pub fn run(shared: &Arc<SharedState>) -> io::Result<()> {
    let mut app = App {
        view: 0,
        unit: TempUnit::Fahrenheit,
        status: "q quit · t view · u °F/°C · l log · 1-4 jump".to_string(),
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
        terminal.draw(|f| draw(f, app, latest.as_ref(), &hist))?;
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
                            app.status = "logging stopped".to_string();
                        } else {
                            let ts = SystemTime::now()
                                .duration_since(UNIX_EPOCH)
                                .map(|d| d.as_secs())
                                .unwrap_or(0);
                            let p = format!("./chokepoint-{ts}.jsonl");
                            match shared.start_logging(Some(&p), None) {
                                Ok(()) => app.status = format!("logging → {p}"),
                                Err(e) => app.status = format!("log open failed: {e}"),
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

fn draw(f: &mut ratatui::Frame, app: &mut App, latest: Option<&Snapshot>, hist: &[Snapshot]) {
    let area = f.area();
    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3), // banner
            Constraint::Length(1), // tabs
            Constraint::Min(0),    // body
            Constraint::Length(1), // status
        ])
        .split(area);

    draw_banner(f, root[0], latest);
    let tabs = Tabs::new(VIEWS.iter().map(|s| Line::from(*s)).collect::<Vec<_>>())
        .select(app.view)
        .highlight_style(
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        );
    f.render_widget(tabs, root[1]);

    match app.view {
        0 => view_overview(f, root[2], latest, hist, app.unit),
        1 => view_gpus(f, root[2], latest, app.unit),
        2 => view_mem_cpu_net(f, root[2], latest, hist, app.unit),
        _ => view_procs(f, root[2], latest, app.unit),
    }

    let degraded = latest
        .map(|s| {
            if s.degraded.is_empty() {
                String::new()
            } else {
                format!(" ⚠ {}", s.degraded.join(" · "))
            }
        })
        .unwrap_or_default();
    let status = format!("{}{degraded}", app.status);
    f.render_widget(
        Paragraph::new(status).style(Style::default().fg(Color::DarkGray)),
        root[3],
    );
}

fn draw_banner(f: &mut ratatui::Frame, area: Rect, latest: Option<&Snapshot>) {
    let (text, color) = match latest {
        None => ("warming up…".to_string(), Color::DarkGray),
        Some(s) if s.bottlenecks.is_empty() => (s.banner.clone(), Color::Green),
        Some(s) => (s.banner.clone(), Color::Red),
    };
    let w = Paragraph::new(Line::from(vec![
        Span::styled(" ⚡ BOTTLENECK ", Style::default().fg(Color::Black).bg(color).add_modifier(Modifier::BOLD)),
        Span::styled(format!(" {text} "), Style::default().fg(color).add_modifier(Modifier::BOLD)),
    ]))
    .block(Block::default().borders(Borders::ALL).title("Chokepoint"));
    f.render_widget(w, area);
}

fn gpu_gauge<'a>(g: &'a chokepoint_core::types::GpuSample, unit: TempUnit) -> Gauge<'a> {
    let label = format!(
        "GPU{} {} {}% · VRAM {} · {}",
        g.index,
        g.name,
        g.sm_util_pct,
        fmt_bytes(g.vram_used),
        fmt_temp(g.temp_c, unit)
    );
    Gauge::default()
        .ratio(g.sm_util_pct as f64 / 100.0)
        .label(label)
        .gauge_style(Style::default().fg(if g.sm_util_pct > 85 {
            Color::Red
        } else {
            Color::Cyan
        }))
}

fn view_overview(
    f: &mut ratatui::Frame,
    area: Rect,
    latest: Option<&Snapshot>,
    hist: &[Snapshot],
    unit: TempUnit,
) {
    let Some(s) = latest else {
        f.render_widget(Paragraph::new("waiting for first sample…"), area);
        return;
    };
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(55), Constraint::Percentage(45)])
        .split(area);

    // Left: GPU gauges + disk gauges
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
    let g = Gauge::default()
        .ratio((disk_total / 4000.0).min(1.0))
        .label(format!("Disk aggregate {}", fmt_mbs(disk_total)))
        .gauge_style(Style::default().fg(Color::Magenta));
    f.render_widget(g, left[s.gpus.len()]);

    // Right: sparklines
    let sm_hist: Vec<u64> = hist
        .iter()
        .map(|h| h.gpus.iter().map(|g| g.sm_util_pct as u64).sum::<u64>() / h.gpus.len().max(1) as u64)
        .collect();
    let disk_hist: Vec<u64> = hist
        .iter()
        .map(|h| (h.disks.iter().map(|d| d.read_mbs + d.write_mbs).sum::<f64>()) as u64)
        .collect();
    let mem_hist: Vec<u64> = hist.iter().map(|h| h.memory.available / 1_000_000_000).collect();
    let net_hist: Vec<u64> = hist
        .iter()
        .map(|h| (h.nets.iter().map(|n| n.rx_mbs + n.tx_mbs).sum::<f64>()) as u64)
        .collect();
    let right = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(4); 4])
        .split(cols[1]);
    let sparks = [
        ("GPU SM avg %", sm_hist, Color::Cyan),
        ("Disk MB/s", disk_hist, Color::Magenta),
        ("RAM avail GB", mem_hist, Color::Green),
        ("Net MB/s", net_hist, Color::Yellow),
    ];
    for (i, (title, data, color)) in sparks.into_iter().enumerate() {
        let w = Sparkline::default()
            .data(&data)
            .style(Style::default().fg(color))
            .block(Block::default().borders(Borders::ALL).title(title));
        f.render_widget(w, right[i]);
    }
}

fn view_gpus(f: &mut ratatui::Frame, area: Rect, latest: Option<&Snapshot>, unit: TempUnit) {
    let Some(s) = latest else { return };
    let split = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(area);

    // GPU table
    let header = Row::new(
        ["#", "Name", "SM%", "Mem%", "VRAM", "Temp", "Pwr/Lim", "SM/Mem MHz", "Throttle", "NVLink", "PCIe RX", "PCIe TX", "Link"]
            .iter()
            .map(|c| Cell::from(*c).style(Style::default().add_modifier(Modifier::BOLD))),
    );
    let rows: Vec<Row> = s
        .gpus
        .iter()
        .map(|g| {
            Row::new(vec![
                Cell::from(g.index.to_string()),
                Cell::from(g.name.clone()),
                Cell::from(format!("{}", g.sm_util_pct)),
                Cell::from(format!("{}", g.mem_util_pct)),
                Cell::from(format!("{}/{}", fmt_bytes(g.vram_used), fmt_bytes(g.vram_total))),
                Cell::from(fmt_temp(g.temp_c, unit)),
                Cell::from(if g.power_w >= 0.0 {
                    format!("{:.0}/{:.0}W", g.power_w, g.power_limit_w)
                } else {
                    "n/a".into()
                }),
                Cell::from(format!("{}/{}", g.sm_clock_mhz, g.mem_clock_mhz)),
                Cell::from(if g.throttle.is_empty() { "-".into() } else { g.throttle.clone() }),
                Cell::from(format!("{}/{}", g.nvlink_active, g.nvlink_total)),
                Cell::from(fmt_mbs(g.pcie_rx_mbs)),
                Cell::from(fmt_mbs(g.pcie_tx_mbs)),
                Cell::from(if g.pcie_link.is_empty() { "-".into() } else { g.pcie_link.clone() }),
            ])
        })
        .collect();
    let t = Table::new(
        rows,
        [
            Constraint::Length(2),
            Constraint::Min(18),
            Constraint::Length(4),
            Constraint::Length(4),
            Constraint::Length(16),
            Constraint::Length(6),
            Constraint::Length(10),
            Constraint::Length(12),
            Constraint::Min(10),
            Constraint::Length(6),
            Constraint::Length(9),
            Constraint::Length(9),
            Constraint::Length(8),
        ],
    )
    .header(header)
    .block(Block::default().borders(Borders::ALL).title("GPUs (NVML dlopen)"));
    f.render_widget(t, split[0]);

    // PCIe lane table
    let lheader = Row::new(
        ["BDF", "Kind", "Device", "NUMA", "Current", "Max", "Below max", "AER corr", "AER unc"]
            .iter()
            .map(|c| Cell::from(*c).style(Style::default().add_modifier(Modifier::BOLD))),
    );
    let lrows: Vec<Row> = s
        .lanes
        .iter()
        .map(|l| {
            Row::new(vec![
                Cell::from(l.bdf.clone()),
                Cell::from(l.kind.clone()),
                Cell::from(l.device.clone()),
                Cell::from(l.numa.to_string()),
                Cell::from(format!("Gen{} x{}", l.cur_gen, l.cur_width)),
                Cell::from(format!("Gen{} x{}", l.max_gen, l.max_width)),
                Cell::from(if l.below_max {
                    Span::styled("YES", Style::default().fg(Color::Red).add_modifier(Modifier::BOLD))
                } else {
                    Span::raw("no")
                }),
                Cell::from(l.aer_correctable.to_string()),
                Cell::from(l.aer_uncorrectable.to_string()),
            ])
        })
        .collect();
    let lt = Table::new(
        lrows,
        [
            Constraint::Length(12),
            Constraint::Length(5),
            Constraint::Min(20),
            Constraint::Length(5),
            Constraint::Length(8),
            Constraint::Length(8),
            Constraint::Length(9),
            Constraint::Length(8),
            Constraint::Length(8),
        ],
    )
    .header(lheader)
    .block(
        Block::default()
            .borders(Borders::ALL)
            .title("PCIe lanes (current vs max — below-max flagged)"),
    );
    f.render_widget(lt, split[1]);
}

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
        .constraints([Constraint::Percentage(40), Constraint::Percentage(35), Constraint::Min(0)])
        .split(area);

    // Memory
    let m = &s.memory;
    let mem_text = format!(
        "Total {} · Available {} · Buffers {} · Cached {} · Shmem {} · Swap {}/{} · Dirty {}\n\
         Page churn: in {} out {} · PSI mem some/full {:.2}/{:.2}% · NUMA nodes {}\n\
         DDR bandwidth via uncore PMU: see badges (M2 = STREAM-measured ceiling)",
        fmt_bytes(m.total),
        fmt_bytes(m.available),
        fmt_bytes(m.buffers),
        fmt_bytes(m.cached),
        fmt_bytes(m.shmem),
        fmt_bytes(m.swap_total - m.swap_free),
        fmt_bytes(m.swap_total),
        fmt_bytes(m.dirty_kb * 1024),
        fmt_mbs(m.pgpgin_kbs / 1000.0),
        fmt_mbs(m.pgpgout_kbs / 1000.0),
        m.psi_some_avg10,
        m.psi_full_avg10,
        m.numa_nodes
    );
    let ram_hist: Vec<u64> = hist.iter().map(|h| h.memory.available / 1_000_000_000).collect();
    let mem_area = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(70), Constraint::Percentage(30)])
        .split(rows[0]);
    f.render_widget(
        Paragraph::new(mem_text).block(Block::default().borders(Borders::ALL).title("Memory")),
        mem_area[0],
    );
    f.render_widget(
        Sparkline::default()
            .data(&ram_hist)
            .style(Style::default().fg(Color::Green))
            .block(Block::default().borders(Borders::ALL).title("RAM avail GB")),
        mem_area[1],
    );

    // CPU: load + per-core strip + PSI
    let c = &s.cpu;
    let core_line = core_strip(&c.per_core_pct);
    let cpu_text = format!(
        "Load {:.2} {:.2} {:.2} · avg {} MHz · pkg {} · ctxt/s {:.0}\n\
         PSI cpu some/full {:.2}/{:.2}% · io some/full {:.2}/{:.2}%",
        c.load_1,
        c.load_5,
        c.load_15,
        c.avg_mhz,
        fmt_temp(c.pkg_temp_c, unit),
        c.ctxt_ps,
        c.psi_some_avg10,
        c.psi_full_avg10,
        c.io_psi_some_avg10,
        c.io_psi_full_avg10
    );
    let cpu_p = Paragraph::new(vec![Line::from(cpu_text), core_line]).block(
        Block::default()
            .borders(Borders::ALL)
            .title("CPU (per-core: ▁<5 ▄<20 ▅<40 ▆<60 ▇<80 █≥80)"),
    );
    f.render_widget(cpu_p, rows[1]);

    // Net table
    let nheader = Row::new(
        ["Iface", "Kind", "Up", "Speed", "RX", "TX", "Drops R/T", "Errs R/T"]
            .iter()
            .map(|x| Cell::from(*x).style(Style::default().add_modifier(Modifier::BOLD))),
    );
    let nrows: Vec<Row> = s
        .nets
        .iter()
        .map(|n| {
            Row::new(vec![
                Cell::from(n.iface.clone()),
                Cell::from(n.kind.clone()),
                Cell::from(if n.up { "up" } else { "down" }),
                Cell::from(if n.speed_mbps > 0 {
                    format!("{}M", n.speed_mbps)
                } else {
                    "-".into()
                }),
                Cell::from(fmt_mbs(n.rx_mbs)),
                Cell::from(fmt_mbs(n.tx_mbs)),
                Cell::from(format!("{}/{}", n.rx_dropped, n.tx_dropped)),
                Cell::from(format!("{}/{}", n.rx_errors, n.tx_errors)),
            ])
        })
        .collect();
    let nt = Table::new(
        nrows,
        [
            Constraint::Min(10),
            Constraint::Length(7),
            Constraint::Length(4),
            Constraint::Length(6),
            Constraint::Length(10),
            Constraint::Length(10),
            Constraint::Length(10),
            Constraint::Length(10),
        ],
    )
    .header(nheader)
    .block(Block::default().borders(Borders::ALL).title("Network"));
    f.render_widget(nt, rows[2]);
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
            let color = if *p >= 80.0 {
                Color::Red
            } else if *p >= 50.0 {
                Color::Yellow
            } else {
                Color::Green
            };
            Span::styled(ch.to_string(), Style::default().fg(color))
        })
        .collect();
    Line::from(spans)
}

fn view_procs(f: &mut ratatui::Frame, area: Rect, latest: Option<&Snapshot>, _unit: TempUnit) {
    let Some(s) = latest else { return };
    let header = Row::new(
        ["PID", "Name", "CPU%", "RSS", "Read", "Write", "GPU VRAM", "GPUs"]
            .iter()
            .map(|c| Cell::from(*c).style(Style::default().add_modifier(Modifier::BOLD))),
    );
    let rows: Vec<Row> = s
        .procs
        .iter()
        .take(20)
        .map(|p| {
            Row::new(vec![
                Cell::from(p.pid.to_string()),
                Cell::from(p.name.clone()),
                Cell::from(format!("{:.1}", p.cpu_pct)),
                Cell::from(fmt_bytes(p.rss_kb * 1024)),
                Cell::from(fmt_mbs(p.read_mbs)),
                Cell::from(fmt_mbs(p.write_mbs)),
                Cell::from(if p.gpu_vram_bytes > 0 {
                    fmt_bytes(p.gpu_vram_bytes)
                } else {
                    "-".into()
                }),
                Cell::from(if p.gpu_indices.is_empty() { "-".into() } else { p.gpu_indices.clone() }),
            ])
        })
        .collect();
    let t = Table::new(
        rows,
        [
            Constraint::Length(7),
            Constraint::Min(16),
            Constraint::Length(6),
            Constraint::Length(9),
            Constraint::Length(10),
            Constraint::Length(10),
            Constraint::Length(10),
            Constraint::Length(6),
        ],
    )
    .header(header)
    .block(
        Block::default()
            .borders(Borders::ALL)
            .title("Top processes (disk R/W own-user without sudo; GPU VRAM via NVML)"),
    );
    f.render_widget(t, area);
}
