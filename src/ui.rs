use std::{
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
    text::{Line, Span},
    widgets::{Block, Borders, List, ListItem, ListState, Paragraph, Sparkline, Wrap},
};
use tokio::sync::mpsc::{self, Receiver};

use crate::model::Snapshot;

const STALE_AFTER: Duration = Duration::from_secs(10);
const HISTORY_LEN: usize = 48;
const TOP_PROCESSES: usize = 8;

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
    selected: usize,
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
            selected: 0,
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

    fn move_selection(&mut self, delta: isize) {
        if !self.hosts.is_empty() {
            self.selected = self
                .selected
                .saturating_add_signed(delta)
                .min(self.hosts.len() - 1);
        }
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
            match key.code {
                KeyCode::Char('q') | KeyCode::Esc => break,
                KeyCode::Char('j') | KeyCode::Down => {
                    state.move_selection(1);
                    dirty = true;
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    state.move_selection(-1);
                    dirty = true;
                }
                KeyCode::Tab if !state.hosts.is_empty() => {
                    state.selected = (state.selected + 1) % state.hosts.len();
                    dirty = true;
                }
                _ => {}
            }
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
        frame.render_widget(Paragraph::new("meshtop  q: quit  j/k: select"), area);
        return;
    }
    let rows = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(1),
    ])
    .split(area);
    frame.render_widget(
        Paragraph::new(format!("meshtop  •  {} hosts", state.hosts.len())).style(
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        rows[0],
    );
    frame.render_widget(
        Paragraph::new("↑/↓ or j/k: select   Tab: next   q/Esc: quit")
            .style(Style::default().fg(Color::DarkGray)),
        rows[2],
    );

    let (list_area, detail_area) = if rows[1].width >= 58 {
        let columns =
            Layout::horizontal([Constraint::Length(30), Constraint::Min(1)]).split(rows[1]);
        (columns[0], columns[1])
    } else {
        let list_height = (state.hosts.len().saturating_add(2).min(6) as u16)
            .min(rows[1].height.saturating_sub(1))
            .max(1);
        let columns =
            Layout::vertical([Constraint::Length(list_height), Constraint::Min(0)]).split(rows[1]);
        (columns[0], columns[1])
    };
    draw_hosts(frame, list_area, state, now);
    if detail_area.height > 0 && detail_area.width > 0 {
        draw_detail(frame, detail_area, state.hosts.get(state.selected), now);
    }
}

fn status_label(status: Status) -> (&'static str, Color) {
    match status {
        Status::Waiting => ("WAIT", Color::DarkGray),
        Status::Online => ("ON", Color::Green),
        Status::Stale => ("STALE", Color::Yellow),
        Status::Offline => ("OFF", Color::Red),
    }
}

fn draw_hosts(frame: &mut Frame<'_>, area: Rect, state: &Dashboard, now: Instant) {
    let items: Vec<_> = state
        .hosts
        .iter()
        .map(|host| {
            let (status, color) = status_label(host.status(now));
            ListItem::new(Line::from(vec![
                Span::styled(format!("{status:<5}"), Style::default().fg(color)),
                Span::raw(format!(" {}", host.label)),
            ]))
        })
        .collect();
    let list = List::new(items)
        .block(Block::default().title("Hosts").borders(Borders::ALL))
        .highlight_style(
            Style::default()
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        );
    let mut selected =
        ListState::default().with_selected(state.hosts.get(state.selected).map(|_| state.selected));
    frame.render_stateful_widget(list, area, &mut selected);
}

fn draw_detail(frame: &mut Frame<'_>, area: Rect, host: Option<&Host>, now: Instant) {
    let Some(host) = host else {
        frame.render_widget(
            Paragraph::new("No hosts configured")
                .block(Block::default().title("Details").borders(Borders::ALL)),
            area,
        );
        return;
    };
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
    if inner.height < 15 || inner.width < 50 {
        draw_compact(frame, inner, host, snapshot);
    } else {
        draw_full(frame, inner, host, snapshot);
    }
}

fn draw_compact(frame: &mut Frame<'_>, area: Rect, host: &Host, snapshot: &Snapshot) {
    let mut lines = Vec::with_capacity(8);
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
    let cores = snapshot
        .cores_percent
        .iter()
        .enumerate()
        .map(|(i, percent)| format!("{i}:{percent:.0}%"))
        .collect::<Vec<_>>()
        .join("  ");
    lines.push(Line::raw(format!("Cores {cores}")));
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
    let cores = snapshot
        .cores_percent
        .iter()
        .enumerate()
        .map(|(i, percent)| format!("{i}:{percent:.0}%"))
        .collect::<Vec<_>>()
        .join("  ");
    frame.render_widget(
        Paragraph::new(vec![
            Line::raw(format!(
                "CPU {:.1}%   Load {:.2} / {:.2} / {:.2}",
                snapshot.cpu_percent,
                snapshot.load_average[0],
                snapshot.load_average[1],
                snapshot.load_average[2]
            )),
            Line::raw(format!("Cores {cores}")),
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
}
