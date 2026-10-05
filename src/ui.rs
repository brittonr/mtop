use std::{
    fmt::Write as _,
    io,
    time::{Duration, Instant},
};

use anyhow::Result;
use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind},
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use ratatui::{
    Frame, Terminal,
    backend::CrosstermBackend,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::Line,
    widgets::{Block, Borders, Paragraph, Sparkline, Wrap},
};
use tokio::sync::mpsc::{self, Receiver};

use crate::model::Snapshot;

const STALE_AFTER: Duration = Duration::from_secs(10);
const HISTORY_LEN: usize = 48;
const TOP_PROCESSES: usize = 8;
const MIN_CARD_WIDTH: u16 = 38;
const MIN_CARD_HEIGHT: u16 = 14;

pub struct Update {
    pub host_index: usize,
    pub result: Result<Snapshot, String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Status {
    Waiting,
    Online,
    Stale,
    Offline,
}

struct Host {
    label: String,
    snapshot: Option<Snapshot>,
    last_update: Option<Instant>,
    error: Option<String>,
    history: Vec<u64>,
    top_processes: [Option<usize>; TOP_PROCESSES],
}

impl Host {
    fn status(&self, now: Instant) -> Status {
        if self.error.is_some() {
            Status::Offline
        } else if let Some(last) = self.last_update {
            if now.duration_since(last) > STALE_AFTER {
                Status::Stale
            } else {
                Status::Online
            }
        } else {
            Status::Waiting
        }
    }

    fn age(&self, now: Instant) -> String {
        self.last_update
            .map(|last| format!("{}s ago", now.duration_since(last).as_secs()))
            .unwrap_or_else(|| "never".to_owned())
    }
}

struct Dashboard {
    hosts: Vec<Host>,
    scroll_row: usize,
}

impl Dashboard {
    fn new(labels: Vec<String>) -> Self {
        Self {
            hosts: labels
                .into_iter()
                .map(|label| Host {
                    label,
                    snapshot: None,
                    last_update: None,
                    error: None,
                    history: Vec::with_capacity(HISTORY_LEN),
                    top_processes: [None; TOP_PROCESSES],
                })
                .collect(),
            scroll_row: 0,
        }
    }

    fn update(&mut self, update: Update, now: Instant) {
        let Some(host) = self.hosts.get_mut(update.host_index) else {
            return;
        };
        match update.result {
            Ok(snapshot) => {
                if host.history.len() == HISTORY_LEN {
                    host.history.rotate_left(1);
                    host.history.pop();
                }
                host.history.push(if snapshot.cpu_percent.is_finite() {
                    snapshot.cpu_percent.clamp(0.0, 100.0) as u64
                } else {
                    0
                });
                host.top_processes = top_process_indices(&snapshot);
                host.snapshot = Some(snapshot);
                host.last_update = Some(now);
                host.error = None;
            }
            Err(error) => host.error = Some(error),
        }
    }

    fn scroll(&mut self, delta: isize, area: Rect) {
        let (columns, visible_rows) = grid_size(area, self.hosts.len());
        let max_row = self
            .hosts
            .len()
            .div_ceil(columns)
            .saturating_sub(visible_rows);
        self.scroll_row = self
            .scroll_row
            .min(max_row)
            .saturating_add_signed(delta)
            .min(max_row);
    }
}

/// Restores the user's screen and input mode even when drawing or event handling unwinds.
struct ScreenGuard;

impl ScreenGuard {
    fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        if let Err(error) = execute!(io::stdout(), EnterAlternateScreen) {
            let _ = disable_raw_mode();
            return Err(error);
        }
        Ok(Self)
    }
}

impl Drop for ScreenGuard {
    fn drop(&mut self) {
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
        let _ = disable_raw_mode();
    }
}

pub fn run(hosts: Vec<String>, mut updates: Receiver<Update>) -> Result<()> {
    let _screen = ScreenGuard::enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    let mut state = Dashboard::new(hosts);
    let mut closed = false;
    let mut dirty = true;
    let mut last_draw = Instant::now();
    loop {
        // A busy producer must not starve keyboard events or screen refreshes.
        for _ in 0..256 {
            match updates.try_recv() {
                Ok(update) => {
                    state.update(update, Instant::now());
                    dirty = true;
                }
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    if !closed {
                        for host in &mut state.hosts {
                            host.error
                                .get_or_insert_with(|| "update channel closed".to_owned());
                        }
                        closed = true;
                        dirty = true;
                    }
                    break;
                }
            }
        }
        let now = Instant::now();
        if dirty || now.duration_since(last_draw) >= Duration::from_secs(1) {
            terminal.draw(|frame| draw(frame, &state, now))?;
            last_draw = now;
            dirty = false;
        }
        if event::poll(Duration::from_millis(200))?
            && let Event::Key(key) = event::read()?
        {
            if key.kind != KeyEventKind::Press && key.kind != KeyEventKind::Repeat {
                continue;
            }
            let (direction, page) = match key.code {
                KeyCode::Char('q') | KeyCode::Esc => break,
                KeyCode::Char('j') | KeyCode::Down => (1, false),
                KeyCode::Char('k') | KeyCode::Up => (-1, false),
                KeyCode::Tab | KeyCode::PageDown => (1, true),
                KeyCode::BackTab | KeyCode::PageUp => (-1, true),
                _ => continue,
            };
            let size = terminal.size()?;
            let body = Rect::new(0, 0, size.width, size.height.saturating_sub(2));
            let (_, visible_rows) = grid_size(body, state.hosts.len());
            state.scroll(
                if page {
                    direction * visible_rows as isize
                } else {
                    direction
                },
                body,
            );
            dirty = true;
        }
    }
    Ok(())
}

fn draw(frame: &mut Frame<'_>, state: &Dashboard, now: Instant) {
    let area = frame.area();
    if area.width == 0 || area.height == 0 {
        return;
    }
    if area.height < 3 {
        frame.render_widget(Paragraph::new("meshtop  q: quit"), area);
        return;
    }
    let rows = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(1),
    ])
    .split(area);
    let body = rows[1];
    let (columns, visible_rows) = grid_size(body, state.hosts.len());
    let total_rows = state.hosts.len().div_ceil(columns);
    let first_row = state
        .scroll_row
        .min(total_rows.saturating_sub(visible_rows));
    let start = first_row * columns;
    let end = ((first_row + visible_rows) * columns).min(state.hosts.len());
    let title = if total_rows > visible_rows {
        format!(
            "meshtop  •  {} hosts  •  showing {}–{}",
            state.hosts.len(),
            start + 1,
            end
        )
    } else {
        format!("meshtop  •  {} hosts", state.hosts.len())
    };
    frame.render_widget(
        Paragraph::new(title).style(
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        rows[0],
    );
    frame.render_widget(
        Paragraph::new("q/Esc: quit   ↑/↓ or j/k: scroll   Tab/PgDn: next page   PgUp: previous")
            .style(Style::default().fg(Color::DarkGray)),
        rows[2],
    );
    if state.hosts.is_empty() {
        frame.render_widget(Paragraph::new("No hosts configured"), body);
        return;
    }
    let card_width = body.width / columns as u16;
    let card_height = body.height / visible_rows as u16;
    for (index, host) in state.hosts[start..end].iter().enumerate() {
        let row = index / columns;
        let column = index % columns;
        let x = body.x + column as u16 * card_width;
        let y = body.y + row as u16 * card_height;
        let width = if column + 1 == columns {
            body.width - column as u16 * card_width
        } else {
            card_width
        };
        let height = if row + 1 == visible_rows {
            body.height - row as u16 * card_height
        } else {
            card_height
        };
        draw_detail(frame, Rect::new(x, y, width, height), host, now);
    }
}

fn grid_size(area: Rect, host_count: usize) -> (usize, usize) {
    let columns = usize::from((area.width / MIN_CARD_WIDTH).max(1)).min(host_count.max(1));
    let visible_rows = usize::from((area.height / MIN_CARD_HEIGHT).max(1))
        .min(host_count.div_ceil(columns).max(1));
    (columns, visible_rows)
}

fn status_label(status: Status) -> (&'static str, Color) {
    match status {
        Status::Waiting => ("WAIT", Color::DarkGray),
        Status::Online => ("ON", Color::Green),
        Status::Stale => ("STALE", Color::Yellow),
        Status::Offline => ("OFF", Color::Red),
    }
}

fn draw_detail(frame: &mut Frame<'_>, area: Rect, host: &Host, now: Instant) {
    let (status, color) = status_label(host.status(now));
    let title = format!("{}  [{status}]  {}", host.label, host.age(now));
    let block = Block::default()
        .title(title)
        .title_style(Style::default().fg(color))
        .borders(Borders::ALL);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let Some(snapshot) = &host.snapshot else {
        frame.render_widget(
            Paragraph::new(host.error.as_deref().unwrap_or("Waiting for first sample"))
                .wrap(Wrap { trim: true }),
            inner,
        );
        return;
    };
    if inner.width < 50 || inner.height < if host.error.is_some() { 19 } else { 17 } {
        draw_compact(frame, inner, host, snapshot);
    } else {
        draw_full(frame, inner, host, snapshot);
    }
}

fn draw_compact(frame: &mut Frame<'_>, area: Rect, host: &Host, snapshot: &Snapshot) {
    let mut lines = Vec::with_capacity(11);
    if let Some(error) = &host.error {
        lines.push(Line::styled(
            format!("Error: {error}"),
            Style::default().fg(Color::Red),
        ));
    }
    lines.push(Line::raw(format!(
        "CPU {:.1}%  load {:.2} {:.2} {:.2}",
        snapshot.cpu_percent,
        snapshot.load_average[0],
        snapshot.load_average[1],
        snapshot.load_average[2]
    )));
    lines.push(Line::raw(core_line(snapshot, area.width)));
    lines.push(Line::raw(format!(
        "RAM {} / {}",
        bytes(snapshot.memory_used),
        bytes(snapshot.memory_total)
    )));
    lines.push(Line::raw(format!(
        "Swap {} / {}",
        bytes(snapshot.swap_used),
        bytes(snapshot.swap_total)
    )));
    lines.push(Line::raw(format!(
        "↓ {}/s  ↑ {}/s",
        bytes(snapshot.rx_bytes_per_second),
        bytes(snapshot.tx_bytes_per_second)
    )));
    lines.push(Line::raw(format!(
        "Uptime {}",
        uptime(snapshot.uptime_seconds)
    )));
    for disk in snapshot.disks.iter().take(2) {
        lines.push(Line::raw(format!(
            "{}  {} / {}",
            disk.mount,
            bytes(disk.used),
            bytes(disk.total)
        )));
    }
    for process in host
        .top_processes
        .iter()
        .flatten()
        .take(2)
        .map(|index| &snapshot.processes[*index])
    {
        lines.push(Line::raw(format!(
            "{} {}  {:.1}%  {}",
            process.pid,
            process.name,
            process.cpu_percent,
            bytes(process.memory_bytes)
        )));
    }
    frame.render_widget(Paragraph::new(lines), area);
}

fn core_line(snapshot: &Snapshot, width: u16) -> String {
    let mut cores = String::from("Cores");
    for (index, percent) in snapshot.cores_percent.iter().enumerate() {
        let previous_len = cores.len();
        write!(cores, "  {index}:{percent:.0}%").expect("writing to String");
        if cores.len() > usize::from(width) {
            cores.truncate(previous_len);
            break;
        }
    }
    cores
}

fn draw_full(frame: &mut Frame<'_>, area: Rect, host: &Host, snapshot: &Snapshot) {
    let sections = Layout::vertical([
        Constraint::Length(if host.error.is_some() { 2 } else { 0 }),
        Constraint::Length(5),
        Constraint::Length(3),
        Constraint::Length(3),
        Constraint::Length(4),
        Constraint::Min(1),
    ])
    .split(area);
    if let Some(error) = &host.error {
        frame.render_widget(
            Paragraph::new(format!("Last poll failed: {error}"))
                .style(Style::default().fg(Color::Red))
                .wrap(Wrap { trim: true }),
            sections[0],
        );
    }
    let cpu = Layout::vertical([Constraint::Length(2), Constraint::Length(3)]).split(sections[1]);
    let cores = core_line(snapshot, cpu[0].width);
    frame.render_widget(
        Paragraph::new(vec![
            Line::raw(format!(
                "CPU {:.1}%   Load {:.2} / {:.2} / {:.2}",
                snapshot.cpu_percent,
                snapshot.load_average[0],
                snapshot.load_average[1],
                snapshot.load_average[2]
            )),
            Line::raw(cores),
        ]),
        cpu[0],
    );
    frame.render_widget(
        Sparkline::default()
            .block(Block::default().title("CPU history"))
            .data(&host.history)
            .max(100)
            .style(Style::default().fg(Color::Cyan)),
        cpu[1],
    );
    frame.render_widget(
        Paragraph::new(vec![
            Line::raw(format!(
                "Memory {} / {}  ({:.0}%)",
                bytes(snapshot.memory_used),
                bytes(snapshot.memory_total),
                ratio(snapshot.memory_used, snapshot.memory_total)
            )),
            Line::raw(format!(
                "Swap   {} / {}  ({:.0}%)",
                bytes(snapshot.swap_used),
                bytes(snapshot.swap_total),
                ratio(snapshot.swap_used, snapshot.swap_total)
            )),
        ])
        .block(Block::default().title("Memory").borders(Borders::TOP)),
        sections[2],
    );
    frame.render_widget(
        Paragraph::new(vec![
            Line::raw(format!(
                "RX ↓ {}/s    TX ↑ {}/s",
                bytes(snapshot.rx_bytes_per_second),
                bytes(snapshot.tx_bytes_per_second)
            )),
            Line::raw(format!("Uptime {}", uptime(snapshot.uptime_seconds))),
        ])
        .block(Block::default().title("Network").borders(Borders::TOP)),
        sections[3],
    );
    let disks: Vec<_> = snapshot
        .disks
        .iter()
        .take(sections[4].height.saturating_sub(1) as usize)
        .map(|disk| {
            Line::raw(format!(
                "{}  {} / {}  ({:.0}%)",
                disk.mount,
                bytes(disk.used),
                bytes(disk.total),
                ratio(disk.used, disk.total)
            ))
        })
        .collect();
    frame.render_widget(
        Paragraph::new(disks).block(Block::default().title("Disks").borders(Borders::TOP)),
        sections[4],
    );
    let processes: Vec<_> = host
        .top_processes
        .iter()
        .flatten()
        .take(sections[5].height.saturating_sub(1) as usize)
        .map(|index| &snapshot.processes[*index])
        .map(|process| {
            Line::raw(format!(
                "{:>6}  {:<25} CPU {:>5.1}%  MEM {}",
                process.pid,
                process.name,
                process.cpu_percent,
                bytes(process.memory_bytes)
            ))
        })
        .collect();
    frame.render_widget(
        Paragraph::new(processes).block(
            Block::default()
                .title("Top processes (PID / name / CPU / memory)")
                .borders(Borders::TOP),
        ),
        sections[5],
    );
}

fn top_process_indices(snapshot: &Snapshot) -> [Option<usize>; TOP_PROCESSES] {
    let mut top = [None; TOP_PROCESSES];
    for (process_index, process) in snapshot.processes.iter().enumerate() {
        let mut index = 0;
        while index < TOP_PROCESSES
            && top[index].is_some_and(|prior_index: usize| {
                let prior = &snapshot.processes[prior_index];
                prior.cpu_percent.total_cmp(&process.cpu_percent).is_gt()
                    || (prior.cpu_percent == process.cpu_percent && prior.pid < process.pid)
            })
        {
            index += 1;
        }
        if index < TOP_PROCESSES {
            top.copy_within(index..TOP_PROCESSES - 1, index + 1);
            top[index] = Some(process_index);
        }
    }
    top
}

fn ratio(used: u64, total: u64) -> f64 {
    if total == 0 {
        0.0
    } else {
        used as f64 / total as f64 * 100.0
    }
}

fn bytes(value: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut n = value as f64;
    let mut unit = 0;
    while n >= 1024.0 && unit < UNITS.len() - 1 {
        n /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{value} B")
    } else {
        format!("{n:.1} {}", UNITS[unit])
    }
}

fn uptime(seconds: u64) -> String {
    format!(
        "{}d {:02}h {:02}m",
        seconds / 86_400,
        seconds / 3_600 % 24,
        seconds / 60 % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{DiskUsage, ProcessUsage};
    use ratatui::backend::TestBackend;

    fn screen(state: &Dashboard, now: Instant, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| draw(frame, state, now)).unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .chunks(width as usize)
            .map(|line| line.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn snapshot() -> Snapshot {
        Snapshot {
            host: "untrusted-reported-name".to_owned(),
            uptime_seconds: 60,
            cpu_percent: 42.0,
            cores_percent: vec![42.0],
            load_average: [0.1, 0.2, 0.3],
            memory_used: 1,
            memory_total: 2,
            swap_used: 0,
            swap_total: 0,
            rx_bytes_per_second: 3,
            tx_bytes_per_second: 4,
            disks: Vec::new(),
            processes: Vec::new(),
        }
    }

    #[test]
    fn success_error_recovery_and_age() {
        let start = Instant::now();
        let mut state = Dashboard::new(vec!["pinned-name".into()]);
        assert_eq!(state.hosts[0].status(start), Status::Waiting);
        state.update(
            Update {
                host_index: 0,
                result: Ok(snapshot()),
            },
            start,
        );
        assert_eq!(state.hosts[0].status(start), Status::Online);
        assert_eq!(
            state.hosts[0].status(start + STALE_AFTER + Duration::from_secs(1)),
            Status::Stale
        );
        state.update(
            Update {
                host_index: 0,
                result: Err("unreachable".into()),
            },
            start + STALE_AFTER,
        );
        assert_eq!(state.hosts[0].status(start + STALE_AFTER), Status::Offline);
        assert_eq!(state.hosts[0].age(start + STALE_AFTER), "10s ago");
        assert_eq!(
            state.hosts[0].snapshot.as_ref().unwrap().host,
            "untrusted-reported-name"
        );
        assert_eq!(state.hosts[0].label, "pinned-name");
        state.update(
            Update {
                host_index: 0,
                result: Ok(snapshot()),
            },
            start + STALE_AFTER,
        );
        assert_eq!(state.hosts[0].status(start + STALE_AFTER), Status::Online);
        assert!(state.hosts[0].error.is_none());
    }
    #[test]
    fn both_hosts_show_live_metrics_and_independent_failure_on_one_screen() {
        let now = Instant::now();
        let mut state = Dashboard::new(vec!["aspen3".into(), "britton-desktop".into()]);
        let mut desktop = snapshot();
        desktop.cpu_percent = 84.0;
        desktop.disks.push(DiskUsage {
            mount: "/home".into(),
            used: 1024,
            total: 2048,
        });
        desktop.processes.push(ProcessUsage {
            pid: 1234,
            name: "desktop-task".into(),
            cpu_percent: 12.0,
            memory_bytes: 4096,
        });
        state.update(
            Update {
                host_index: 0,
                result: Ok(snapshot()),
            },
            now,
        );
        state.update(
            Update {
                host_index: 1,
                result: Ok(desktop),
            },
            now,
        );

        for (width, height) in [(120, 30), (80, 24)] {
            let view = screen(&state, now, width, height);
            assert!(view.contains("aspen3  [ON]"), "{view}");
            assert!(view.contains("britton-desktop  [ON]"), "{view}");
            assert!(view.contains("CPU 42.0%"), "{view}");
            assert!(view.contains("CPU 84.0%"), "{view}");
            assert!(view.contains("/home"), "{view}");
            assert!(view.contains("desktop-task"), "{view}");
            assert!(!view.contains("untrusted-reported-name"), "{view}");
        }

        state.update(
            Update {
                host_index: 1,
                result: Err("unreachable".into()),
            },
            now,
        );
        let view = screen(&state, now, 80, 24);
        assert!(view.contains("aspen3  [ON]"), "{view}");
        assert!(view.contains("britton-desktop  [OFF]"), "{view}");
        assert!(view.contains("Error: unreachable"), "{view}");
        assert!(view.contains("CPU 84.0%"), "{view}");
    }

    #[test]
    fn extra_hosts_scroll_by_rows_when_the_terminal_cannot_fit_them() {
        let now = Instant::now();
        let mut state = Dashboard::new(vec!["first".into(), "second".into(), "third".into()]);
        for index in 0..3 {
            let mut sample = snapshot();
            sample.cpu_percent = 10.0 * (index + 1) as f32;
            state.update(
                Update {
                    host_index: index,
                    result: Ok(sample),
                },
                now,
            );
        }
        let viewport = Rect::new(0, 0, 80, 22);
        let first = screen(&state, now, 80, 24);
        assert!(
            first.contains("first  [ON]") && first.contains("second  [ON]"),
            "{first}"
        );
        assert!(!first.contains("third  [ON]"), "{first}");

        state.scroll(1, viewport);
        let next = screen(&state, now, 80, 24);
        assert!(next.contains("third  [ON]"), "{next}");
        assert!(next.contains("CPU 30.0%"), "{next}");
        assert!(!next.contains("first  [ON]"), "{next}");

        state.scroll(-1, viewport);
        assert!(screen(&state, now, 80, 24).contains("first  [ON]"));
        let narrow = Rect::new(0, 0, 40, 22);
        state.scroll(1, narrow);
        let next = screen(&state, now, 40, 24);
        assert!(next.contains("second  [ON]"), "{next}");
        assert!(!next.contains("first  [ON]"), "{next}");
    }
}
