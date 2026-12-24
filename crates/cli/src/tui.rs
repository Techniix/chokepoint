//! ratatui dashboard — midnight-slate engineering instrument (style lock 12-11).
//! 6 views: Overview · GPUs + PCIe · Storage + Net · Memory + CPU · Processes · Session.
//! Press ? for the keys.
//!
//! All colors come from chokepoint_core::theme — never hardcoded here.
//! Lane semantics (Drew 12-11): below-max links are informational (BIFURCATED
//! muted / BELOW-MAX amber); crimson strictly for active AER deltas, link
//! saturation, or throttle. Block chars ▁▂▃▄▅▆▇█ stay; no emojis anywhere.
use std::io;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Cell, Clear, Paragraph, Row, Sparkline, Table, Tabs, Wrap};
use ratatui::Terminal;

use chokepoint_core::meters::meters;
use chokepoint_core::session::{self, Session};
use chokepoint_core::theme;
use chokepoint_core::types::{GpuSample, ProcSample, Snapshot};
use chokepoint_core::units::{fmt_bytes, fmt_mbs, fmt_numa, fmt_temp, TempUnit};
use chokepoint_core::SharedState;

const VIEWS: [&str; 6] = ["Overview", "GPUs + PCIe", "Storage + Net", "Memory + CPU", "Processes", "Session"];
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
fn throttled(g: &GpuSample) -> bool {
    // Single source: theme::is_real_throttle (Fix #3, 12-11). Semantics unchanged.
    theme::is_real_throttle(&g.throttle)
}

// ---------- app + terminal lifecycle ----------

#[derive(Clone, Copy, PartialEq)]
enum Sort {
    Cpu,
    Memory,
    Io,
    Gpu,
}

impl Sort {
    const ALL: [Sort; 4] = [Sort::Cpu, Sort::Memory, Sort::Io, Sort::Gpu];
    fn next(self) -> Sort {
        Self::ALL[(self as usize + 1) % Self::ALL.len()]
    }
    fn label(self) -> &'static str {
        ["CPU", "memory", "disk I/O", "GPU VRAM"][self as usize]
    }
    fn key(self, p: &ProcSample) -> f64 {
        match self {
            Sort::Cpu => p.cpu_pct as f64,
            Sort::Memory => p.rss_kb as f64,
            Sort::Io => p.read_mbs + p.write_mbs,
            Sort::Gpu => p.gpu_vram_bytes as f64,
        }
    }
}

/// What the views draw. Frozen while paused; collection and logging go on.
#[derive(Default)]
struct Frame {
    latest: Option<Snapshot>,
    hist: Vec<Snapshot>,
    session: Session,
}

pub struct App {
    view: usize,
    unit: TempUnit,
    note: String,
    sort: Sort,
    paused: bool,
    help: bool,
    data: Frame,
}

/// Intervals offered by + and -.
const INTERVALS: [u64; 5] = [100, 250, 500, 1000, 2000];

pub fn run(shared: &Arc<SharedState>) -> io::Result<()> {
    let mut app = App {
        view: 0,
        unit: shared.cfg.lock().map(|c| c.temp_unit).unwrap_or_default(),
        note: String::new(),
        sort: Sort::Cpu,
        paused: false,
        help: false,
        data: Frame::default(),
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
    crossterm::execute!(stdout, crossterm::terminal::LeaveAlternateScreen, crossterm::cursor::Show)?;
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
        // Copy history only when a new sample landed, not on every redraw.
        let newest = shared.latest.lock().ok().and_then(|l| l.as_ref().map(|s| s.ts_ms));
        if !app.paused && newest != app.data.latest.as_ref().map(|s| s.ts_ms) {
            app.data = Frame {
                latest: shared.latest.lock().ok().and_then(|l| l.clone()),
                hist: shared.ring.last(HIST),
                session: shared.session.lock().map(|s| s.clone()).unwrap_or_default(),
            };
        }
        if let Some(e) = shared.log_error.lock().ok().and_then(|mut e| e.take()) {
            app.note = e;
        }
        terminal.draw(|f| draw(f, shared, app))?;
        if event::poll(Duration::from_millis(100))? {
            if let Event::Key(k) = event::read()? {
                if k.kind == KeyEventKind::Press && on_key(k.code, k.modifiers, shared, app) {
                    return Ok(());
                }
            }
        }
    }
}

/// Returns true to quit.
fn on_key(code: KeyCode, mods: KeyModifiers, shared: &Arc<SharedState>, app: &mut App) -> bool {
    // Raw mode delivers Ctrl-C as a key press instead of a signal.
    if code == KeyCode::Char('c') && mods.contains(KeyModifiers::CONTROL) {
        return true;
    }
    if app.help {
        app.help = false;
        return code == KeyCode::Char('q');
    }
    let n = VIEWS.len();
    match code {
        KeyCode::Char('q') | KeyCode::Esc => return true,
        KeyCode::Char('t') | KeyCode::Tab | KeyCode::Right => app.view = (app.view + 1) % n,
        KeyCode::BackTab | KeyCode::Left => app.view = (app.view + n - 1) % n,
        KeyCode::Char(c @ '1'..='6') => app.view = (c as u8 - b'1') as usize,
        KeyCode::Char('u') => app.unit = app.unit.toggle(),
        KeyCode::Char('p') | KeyCode::Char(' ') => app.paused = !app.paused,
        KeyCode::Char('?') | KeyCode::Char('h') => app.help = true,
        KeyCode::Char('s') => {
            app.sort = app.sort.next();
            app.note = format!("processes sorted by {}", app.sort.label());
        }
        KeyCode::Char('r') => {
            if let Ok(mut s) = shared.session.lock() {
                *s = Session::default();
            }
            app.note = "session statistics reset".to_string();
        }
        KeyCode::Char(c @ ('+' | '=' | '-')) => {
            let cur = shared.interval_ms();
            let next = if c == '-' {
                INTERVALS.iter().rev().find(|i| **i < cur)
            } else {
                INTERVALS.iter().find(|i| **i > cur)
            };
            if let Some(ms) = next {
                shared.set_interval(*ms);
            }
        }
        KeyCode::Char('l') => toggle_logging(shared, app),
        _ => {}
    }
    false
}

fn toggle_logging(shared: &Arc<SharedState>, app: &mut App) {
    if shared.logging() {
        shared.stop_logging();
        app.note = "logging stopped".to_string();
        return;
    }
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

// ---------- frame ----------

fn draw(f: &mut ratatui::Frame, shared: &Arc<SharedState>, app: &App) {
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
    let d = &app.data;
    draw_banner(f, root[0], d.latest.as_ref(), app.paused);
    // Numbered so the 1-6 keys explain themselves; short names when narrow.
    let narrow = area.width < 100;
    let tabs = Tabs::new(
        VIEWS
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let s = if narrow { s.split(' ').next().unwrap_or(s) } else { s };
                Line::from(format!("{} {s}", i + 1))
            })
            .collect::<Vec<_>>(),
    )
    .select(app.view)
    .divider(" ")
    .style(muted())
    .highlight_style(fg(theme::ACCENT_PRIMARY).add_modifier(Modifier::BOLD | Modifier::UNDERLINED));
    f.render_widget(tabs, root[1]);
    match &d.latest {
        None => f.render_widget(
            Paragraph::new(Span::styled(" waiting for the first sample...", muted())),
            root[2],
        ),
        Some(s) => match app.view {
            0 => view_overview(f, root[2], s, &d.hist, &d.session, app.unit),
            1 => view_gpus(f, root[2], s, app.unit),
            2 => view_storage_net(f, root[2], s, app.unit),
            3 => view_mem_cpu(f, root[2], s, &d.hist, app.unit),
            4 => view_procs(f, root[2], s, app.sort),
            _ => view_session(f, root[2], &d.session, s, app.unit),
        },
    }
    draw_status(f, root[3], shared, app, d.latest.as_ref());
    if app.help {
        draw_help(f, area);
    }
}

fn draw_help(f: &mut ratatui::Frame, area: Rect) {
    const KEYS: [(&str, &str); 10] = [
        ("1-6, Tab, arrows", "switch view"),
        ("p, space", "pause the display (collecting goes on)"),
        ("+ / -", "slower / faster sampling"),
        ("s", "sort processes: CPU, memory, disk, GPU"),
        ("l", "start / stop JSONL logging"),
        ("r", "reset session statistics"),
        ("u", "switch \u{b0}F / \u{b0}C"),
        ("?", "this help"),
        ("q, Esc, Ctrl-C", "quit and print the session summary"),
        ("", "any key closes this"),
    ];
    let (w, h) = (64.min(area.width), (KEYS.len() as u16 + 2).min(area.height));
    let r = Rect::new(area.x + (area.width - w) / 2, area.y + (area.height - h) / 2, w, h);
    let lines: Vec<Line> = KEYS
        .iter()
        .map(|(k, what)| {
            Line::from(vec![
                Span::styled(format!(" {k:<18}"), fg(theme::ACCENT_PRIMARY)),
                Span::styled(*what, fg(if k.is_empty() { theme::TEXT_MUTED } else { theme::TEXT })),
            ])
        })
        .collect();
    f.render_widget(Clear, r);
    f.render_widget(Paragraph::new(lines).block(panel("Keys")), r);
}

fn draw_banner(f: &mut ratatui::Frame, area: Rect, latest: Option<&Snapshot>, paused: bool) {
    let (text, col) = match latest {
        None => ("warming up", theme::TEXT_MUTED),
        // Idle is muted text — never bright green (not in the palette).
        Some(s) => (s.banner.as_str(), theme::banner_color(&s.bottlenecks)),
    };
    let mut spans = vec![
        Span::styled(" BOTTLENECK  ", muted()),
        Span::styled(text, fg(col).add_modifier(Modifier::BOLD)),
    ];
    if paused {
        spans.insert(0, Span::styled(" PAUSED ", fg(theme::WARN).add_modifier(Modifier::BOLD)));
    }
    f.render_widget(
        Paragraph::new(Line::from(spans)).block(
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
    let log = if shared.logging() { "logging: on" } else { "logging: off" };
    let badges = latest.map(|s| s.degraded.len()).unwrap_or(0);
    // The note is the answer to the last key press, so it goes first and stays
    // visible on narrow terminals.
    let mut line = String::from(" ");
    if !app.note.is_empty() {
        line.push_str(&format!("{}  ·  ", app.note));
    }
    line.push_str(&format!(
        "? keys  ·  {host}  ·  every {} ms  ·  {log}  ·  {}  ·  {badges} badges",
        shared.interval_ms(),
        app.unit.label()
    ));
    f.render_widget(Paragraph::new(Line::from(Span::styled(line, muted()))), area);
}

// ---------- view 0: overview ----------

/// `label  ████████░░░░  45%  detail` — one line, any width.
fn meter_line(m: &chokepoint_core::meters::Meter, width: u16) -> Line<'static> {
    let detail_w = 26usize;
    let bar_w = (width as usize).saturating_sub(7 + 6 + detail_w).clamp(4, 60);
    let pct = m.pct.unwrap_or(0.0);
    let on = ((pct / 100.0 * bar_w as f64).round() as usize).min(bar_w);
    let value = m.pct.map(|p| format!("{p:>4.0}% ")).unwrap_or_else(|| "   -  ".into());
    Line::from(vec![
        Span::styled(format!(" {:<6}", m.label), fg(theme::TEXT)),
        Span::styled("█".repeat(on), fg(theme::util_color(pct))),
        Span::styled("░".repeat(bar_w - on), fg(theme::BORDER_MUTED)),
        Span::styled(value, fg(theme::TEXT)),
        Span::styled(m.detail.clone(), muted()),
    ])
}

/// Newest samples that fit. (Sparkline draws from the left and would otherwise
/// show the OLDEST part of the history and drop the live edge.)
fn trace(f: &mut ratatui::Frame, area: Rect, title: &str, data: &[f64], unit: &str, max: Option<f64>, c: theme::Rgb) {
    let now = data.last().copied().unwrap_or(0.0);
    let peak = data.iter().copied().fold(0.0, f64::max);
    let w = area.width.saturating_sub(2) as usize;
    let tail = &data[data.len().saturating_sub(w)..];
    // x10 keeps sub-1 MB/s traffic visible in the integer-only widget.
    let v: Vec<u64> = tail.iter().map(|x| (x * 10.0) as u64).collect();
    let mut s = Sparkline::default()
        .data(&v)
        .style(fg(c))
        .block(panel(&format!("{title}  {now:.0}{unit}  peak {peak:.0}{unit}")));
    if let Some(m) = max {
        s = s.max((m * 10.0) as u64);
    }
    f.render_widget(s, area);
}

fn view_overview(
    f: &mut ratatui::Frame,
    area: Rect,
    s: &Snapshot,
    hist: &[Snapshot],
    session: &Session,
    unit: TempUnit,
) {
    let ms = meters(s, unit);
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(6), Constraint::Length(8)])
        .split(area);
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(58), Constraint::Percentage(42)])
        .split(rows[0]);
    let lines: Vec<Line> = ms.iter().map(|m| meter_line(m, cols[0].width.saturating_sub(2))).collect();
    f.render_widget(Paragraph::new(lines).block(panel("Load")), cols[0]);

    // Right: as many traces as fit at 3+ lines each.
    let series = |g: &dyn Fn(&Snapshot) -> f64| hist.iter().map(g).collect::<Vec<f64>>();
    let mut traces: Vec<(&str, Vec<f64>, &str, Option<f64>)> = Vec::new();
    traces.push(("CPU", series(&|h| h.cpu.total_pct()), "%", Some(100.0)));
    if !s.gpus.is_empty() {
        let avg = |h: &Snapshot| {
            h.gpus.iter().map(|g| g.sm_util_pct as f64).sum::<f64>() / h.gpus.len().max(1) as f64
        };
        traces.push(("GPU avg", series(&avg), "%", Some(100.0)));
    }
    traces.push(("Disk", series(&|h| { let (r, w) = h.disk_totals(); r + w }), " MB/s", None));
    traces.push(("Net", series(&|h| { let (r, t) = h.net_totals(); r + t }), " MB/s", None));
    traces.push(("RAM free", series(&|h| h.memory.available as f64 / (1u64 << 30) as f64), " GiB", None));
    traces.truncate((cols[1].height as usize / 3).max(1));
    let slots = Layout::default()
        .direction(Direction::Vertical)
        .constraints(vec![Constraint::Ratio(1, traces.len() as u32); traces.len()])
        .split(cols[1]);
    for (i, (title, data, u, max)) in traces.iter().enumerate() {
        let c = if i % 2 == 0 { theme::ACCENT_PRIMARY } else { theme::ACCENT_SECONDARY };
        trace(f, slots[i], title, data, u, *max, c);
    }

    // Bottom: what the current limit means, and the run so far.
    let bottom = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(58), Constraint::Percentage(42)])
        .split(rows[1]);
    let mut d: Vec<Line> = Vec::new();
    if s.bottlenecks.is_empty() {
        d.push(Line::from(Span::styled("Nothing is holding this machine back right now.", muted())));
    }
    for h in s.bottlenecks.iter().take(3) {
        d.push(Line::from(Span::styled(
            h.text.clone(),
            fg(theme::hit_color(h)).add_modifier(Modifier::BOLD),
        )));
        if !h.culprit.is_empty() {
            d.push(Line::from(Span::styled(format!("Top process: {}", h.culprit), fg(theme::TEXT))));
        }
        d.push(Line::from(Span::styled(h.advice, muted())));
    }
    f.render_widget(Paragraph::new(d).wrap(Wrap { trim: true }).block(panel("What this means")), bottom[0]);
    f.render_widget(
        Paragraph::new(session_lines(session, bottom[1].width.saturating_sub(2), false)).block(panel("This session")),
        bottom[1],
    );
}

fn session_lines(ses: &Session, width: u16, detail: bool) -> Vec<Line<'static>> {
    let bar = |name: String, ms: u64, c: theme::Rgb| {
        let bar_w = (width as usize).saturating_sub(26 + 6).min(40);
        let pct = ses.share(ms);
        let on = ((pct / 100.0 * bar_w as f64).round() as usize).min(bar_w);
        Line::from(vec![
            Span::styled(format!("{:>4.0}% ", pct), fg(theme::TEXT)),
            Span::styled(format!("{:<25.25} ", name), fg(theme::TEXT)),
            Span::styled("█".repeat(on), fg(c)),
        ])
    };
    let mut out = Vec::new();
    for l in ses.ranked() {
        out.push(bar(session::title(l), l.ms, theme::WARN));
        if detail {
            out.push(Line::from(Span::styled(format!("      worst: {}", l.worst), muted())));
            if !l.culprit.is_empty() {
                out.push(Line::from(Span::styled(format!("      top process: {}", l.culprit), muted())));
            }
        }
    }
    out.push(bar("unconstrained".into(), ses.free_ms, theme::ACCENT_SECONDARY));
    out
}

fn view_session(f: &mut ratatui::Frame, area: Rect, ses: &Session, s: &Snapshot, unit: TempUnit) {
    let split = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(5),
            Constraint::Length(4 + ses.gpus.len() as u16),
            Constraint::Length(s.degraded.len() as u16 + 2),
        ])
        .split(area);
    let mut lines = vec![
        Line::from(Span::styled(ses.verdict(), fg(theme::TEXT).add_modifier(Modifier::BOLD))),
        Line::from(""),
    ];
    lines.extend(session_lines(ses, area.width.saturating_sub(2), true));
    f.render_widget(
        Paragraph::new(lines).block(panel(&format!(
            "Limits over {:.0} s  (r resets; shares can overlap)",
            ses.total_ms as f64 / 1000.0
        ))),
        split[0],
    );
    let mut peaks = vec![
        Line::from(Span::styled(
            format!(
                "CPU {:.0}% (avg {:.0}%)   RAM {} of {}",
                ses.cpu_peak,
                ses.cpu_avg(),
                fmt_bytes(ses.ram_peak),
                fmt_bytes(s.memory.total)
            ),
            fg(theme::TEXT),
        )),
        Line::from(Span::styled(
            format!("Disk {}   Net {}", fmt_mbs(ses.disk_peak), fmt_mbs(ses.net_peak)),
            fg(theme::TEXT),
        )),
    ];
    for g in &ses.gpus {
        peaks.push(Line::from(Span::styled(
            format!("GPU{} {}%   {}   {}   {:.0} W", g.index, g.util, fmt_bytes(g.vram), fmt_temp(g.temp_c, unit), g.power_w.max(0.0)),
            fg(theme::TEXT),
        )));
    }
    f.render_widget(Paragraph::new(peaks).block(panel("Peaks")), split[1]);
    let badges: Vec<Line> = s.degraded.iter().map(|d| Line::from(Span::styled(format!("· {d}"), muted()))).collect();
    f.render_widget(Paragraph::new(badges).block(panel("Notes for this machine")), split[2]);
}

// ---------- view 1: GPUs + PCIe lanes ----------

fn view_gpus(
    f: &mut ratatui::Frame,
    area: Rect,
    s: &Snapshot,
    unit: TempUnit,
) {
    let split = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(52), Constraint::Percentage(48)])
        .split(area);
    if s.gpus.is_empty() {
        f.render_widget(
            Paragraph::new(vec![
                Line::from(Span::styled("No supported GPU found.", fg(theme::TEXT))),
                Line::from(Span::styled(
                    "NVIDIA needs the proprietary or open kernel driver with libnvidia-ml; AMD needs amdgpu.",
                    muted(),
                )),
            ])
            .wrap(Wrap { trim: true })
            .block(panel("GPUs")),
            split[0],
        );
    }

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
                txt(if g.power_w >= 0.0 && g.power_limit_w <= 0.0 {
                    format!("{:.0}W", g.power_w)
                } else if g.power_w >= 0.0 {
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
    let gpu_table = Table::new(
            rows,
            [
                Constraint::Length(2),
                Constraint::Min(18),
                Constraint::Length(4),
                Constraint::Length(4),
                Constraint::Length(18),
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
        .block(panel("GPUs"));
    if !s.gpus.is_empty() {
        f.render_widget(gpu_table, split[0]);
    }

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
                num(fmt_numa(l.numa as i64), 4),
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

// ---------- view 3: memory + CPU ----------

fn view_mem_cpu(
    f: &mut ratatui::Frame,
    area: Rect,
    s: &Snapshot,
    hist: &[Snapshot],
    unit: TempUnit,
) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(5), Constraint::Min(6)])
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
                "Swap {} used of {}   disk in {} out {}   NUMA nodes {}",
                fmt_bytes(m.swap_total.saturating_sub(m.swap_free)),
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
                "   DDR bandwidth: not measured yet",
                fg(theme::TEXT_MUTED),
            ),
        ]),
    ];
    let mem_area = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(70), Constraint::Percentage(30)])
        .split(rows[0]);
    f.render_widget(Paragraph::new(mem_lines).block(panel("Memory")), mem_area[0]);
    let used: Vec<f64> = hist
        .iter()
        .map(|h| 100.0 - h.memory.available as f64 / h.memory.total.max(1) as f64 * 100.0)
        .collect();
    trace(f, mem_area[1], "RAM used", &used, "%", Some(100.0), theme::ACCENT_PRIMARY);

    // CPU
    let c = &s.cpu;
    let cpu_col = if c.io_psi_full_avg10 >= 10.0 {
        theme::CRITICAL
    } else if c.psi_some_avg10 >= 25.0 {
        theme::WARN
    } else {
        theme::TEXT
    };
    let mut cpu_lines = vec![
        Line::from(Span::styled(
            format!(
                "Total {:.0}%    load {:.2}  {:.2}  {:.2}    avg {:.0} MHz    pkg {}    ctxt/s {:.0}",
                c.total_pct(),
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
                "PSI cpu some {:.2}%   io some/full {:.2}/{:.2}%",
                c.psi_some_avg10,
                c.io_psi_some_avg10,
                c.io_psi_full_avg10
            ),
            fg(cpu_col),
        )),
    ];
    let cpu_area = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(5), Constraint::Length(6)])
        .split(rows[1]);
    cpu_lines.push(Line::from(""));
    let w = cpu_area[0].width.saturating_sub(2);
    let left = cpu_area[0].height.saturating_sub(2 + cpu_lines.len() as u16);
    cpu_lines.extend(core_bars(&c.per_core_pct, w, left));
    f.render_widget(Paragraph::new(cpu_lines).block(panel("CPU")), cpu_area[0]);
    let total: Vec<f64> = hist.iter().map(|h| h.cpu.total_pct()).collect();
    trace(f, cpu_area[1], "CPU", &total, "%", Some(100.0), theme::ACCENT_PRIMARY);
}

// ---------- view 2: storage + network ----------

fn view_storage_net(f: &mut ratatui::Frame, area: Rect, s: &Snapshot, unit: TempUnit) {
    let split = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(55), Constraint::Percentage(45)])
        .split(area);
    let drows: Vec<Row> = s
        .disks
        .iter()
        .map(|d| {
            Row::new(vec![
                txt(&d.dev),
                cellc(if d.mount.is_empty() { "-" } else { &d.mount }, theme::TEXT_MUTED),
                txt(format!("{:>10}", fmt_mbs(d.read_mbs))),
                txt(format!("{:>10}", fmt_mbs(d.write_mbs))),
                txt(format!("{:>6.0}/{:<6.0}", d.read_iops, d.write_iops)),
                num(format!("{:.1}", d.await_ms), 6),
                num(d.queue_depth, 3),
                cellc(format!("{:>4.0}%", d.util_pct), if d.util_pct >= 80.0 { theme::util_color(d.util_pct) } else { theme::TEXT }),
                txt(fmt_temp(d.temp_c, unit)),
                cellc(
                    if !d.link_max.is_empty() && d.link != d.link_max {
                        format!("{} (max {})", d.link, d.link_max)
                    } else {
                        d.link.clone()
                    },
                    theme::TEXT_MUTED,
                ),
            ])
        })
        .collect();
    f.render_widget(
        Table::new(
            drows,
            [
                Constraint::Length(10),
                Constraint::Min(8),
                Constraint::Length(10),
                Constraint::Length(10),
                Constraint::Length(13),
                Constraint::Length(6),
                Constraint::Length(3),
                Constraint::Length(5),
                Constraint::Length(6),
                Constraint::Max(22),
            ],
        )
        .header(header(&["Device", "Mount", "      Read", "     Write", "  IOPS R/W", " Await", " QD", " Util", "Temp", "Link"]))
        .block(panel("Storage")),
        split[0],
    );
    view_net(f, split[1], s);
}

fn view_net(f: &mut ratatui::Frame, area: Rect, s: &Snapshot) {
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
        area,
    );
}

/// One bar per logical CPU, in as many columns as fit. With more CPUs than
/// room, falls back to one block character per CPU.
fn core_bars(pcts: &[f32], width: u16, height: u16) -> Vec<Line<'static>> {
    const CELL: usize = 20; // "123 ##########  45% "
    let cols = (width as usize / CELL).max(1);
    let rows = pcts.len().div_ceil(cols);
    if rows > height as usize {
        return pcts.chunks((width as usize).max(1)).map(core_strip).collect();
    }
    (0..rows)
        .map(|r| {
            let mut spans = Vec::new();
            for c in 0..cols {
                // column-major, so neighbouring CPUs stay together
                let Some(p) = pcts.get(c * rows + r) else { continue };
                let on = ((*p / 10.0).round() as usize).min(10);
                spans.push(Span::styled(format!("{:>3} ", c * rows + r), muted()));
                spans.push(Span::styled("█".repeat(on), fg(theme::util_color(*p as f64))));
                spans.push(Span::styled("░".repeat(10 - on), fg(theme::BORDER_MUTED)));
                spans.push(Span::styled(format!("{p:>4.0}% "), fg(theme::TEXT)));
            }
            Line::from(spans)
        })
        .collect()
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

// ---------- view 4: processes ----------

fn view_procs(f: &mut ratatui::Frame, area: Rect, s: &Snapshot, sort: Sort) {
    let mut procs: Vec<&ProcSample> = s.procs.iter().collect();
    // Stable sort: ties keep the collector's own ranking.
    procs.sort_by(|a, b| sort.key(b).total_cmp(&sort.key(a)));
    let header = header(&[
        "PID", "Name", "CPU%", "RSS", "Read", "Write", "GPU VRAM", "GPUs",
    ]);
    let rows: Vec<Row> = procs
        .into_iter()
        .take(area.height.saturating_sub(3) as usize)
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
        .block(panel(&format!("Processes by {} (s changes the order; other users' disk I/O needs root)", sort.label()))),
        area,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use chokepoint_core::bottleneck::evaluate;
    use chokepoint_core::types::*;
    use ratatui::backend::TestBackend;

    fn sample(cores: usize, gpus: u32) -> Snapshot {
        let mut s = Snapshot { ts_ms: 1, interval_ms: 500, ..Default::default() };
        s.host.hostname = "box".into();
        s.cpu.per_core_pct = vec![100.0; cores];
        s.memory.total = 32 << 30;
        s.memory.available = 20 << 30;
        for i in 0..gpus {
            s.gpus.push(GpuSample { index: i, name: "GeForce RTX 5070".into(), sm_util_pct: 99, vram_total: 12 << 30, temp_c: 60, ..Default::default() });
        }
        s.disks.push(DiskSample { dev: "nvme0n1".into(), mount: "/".into(), util_pct: 200.0, temp_c: 40, ..Default::default() });
        s.nets.push(NetSample { iface: "eth0".into(), kind: "phys".into(), up: true, speed_mbps: 1000, rx_mbs: 120.0, ..Default::default() });
        s.procs.push(ProcSample { pid: 1, name: "cc1plus".into(), cpu_pct: 750.0, rss_kb: 1000, ..Default::default() });
        s.procs.push(ProcSample { pid: 2, name: "browser".into(), cpu_pct: 3.0, rss_kb: 900_000, ..Default::default() });
        s.degraded.push("a badge".into());
        let (h, b) = evaluate(&s);
        s.bottlenecks = h;
        s.banner = b;
        s
    }

    fn render(app: &App, w: u16, h: u16) -> String {
        let shared = SharedState::new(&chokepoint_core::Config::new());
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| draw(f, &shared, app)).unwrap();
        let b = t.backend().buffer().clone();
        (0..h).map(|y| (0..w).map(|x| b[(x, y)].symbol()).collect::<String>() + "\n").collect()
    }

    fn app(s: Option<Snapshot>) -> App {
        let mut session = Session::default();
        s.iter().for_each(|s| session.push(s));
        App {
            view: 0,
            unit: TempUnit::Celsius,
            note: String::new(),
            sort: Sort::Cpu,
            paused: false,
            help: false,
            data: Frame { hist: s.iter().cloned().collect(), latest: s, session },
        }
    }

    /// Every view at every size, from absurdly small to a wall display.
    #[test]
    fn no_size_panics() {
        for (cores, gpus) in [(1, 0), (12, 1), (256, 8)] {
            for data in [None, Some(sample(cores, gpus))] {
                let mut a = app(data);
                for view in 0..VIEWS.len() {
                    a.view = view;
                    a.help = view == 0;
                    for (w, h) in [(1, 1), (5, 3), (20, 8), (80, 24), (120, 40), (300, 90)] {
                        render(&a, w, h);
                    }
                }
            }
        }
    }

    #[test]
    fn overview_explains_the_limit_at_80x24() {
        let out = render(&app(Some(sample(12, 1))), 80, 24);
        assert!(out.contains("CPU saturated"), "{out}");
        assert!(out.contains("Top process: cc1plus"), "{out}");
        assert!(out.contains("GPU0"), "{out}");
        assert!(out.contains("6 Session"), "{out}");
    }

    #[test]
    fn process_sort_order() {
        let mut a = app(Some(sample(4, 0)));
        a.view = 4;
        let pos = |o: &str, n: &str| o.find(n).unwrap();
        let o = render(&a, 100, 20);
        assert!(pos(&o, "cc1plus") < pos(&o, "browser"));
        a.sort = Sort::Memory;
        let o = render(&a, 100, 20);
        assert!(pos(&o, "browser") < pos(&o, "cc1plus"));
    }

    #[test]
    fn keys() {
        let shared = SharedState::new(&chokepoint_core::Config::new());
        let mut a = app(None);
        let mut press = |c| on_key(c, KeyModifiers::NONE, &shared, &mut a);
        assert!(!press(KeyCode::Char('+')));
        assert_eq!(shared.interval_ms(), 1000);
        press(KeyCode::Char('-'));
        press(KeyCode::Char('-'));
        assert_eq!(shared.interval_ms(), 250);
        press(KeyCode::Left);
        assert!(press(KeyCode::Char('q')));
        assert_eq!(a.view, VIEWS.len() - 1);
        assert!(on_key(KeyCode::Char('c'), KeyModifiers::CONTROL, &shared, &mut a));
    }
}
