use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    fmt::Write as _,
    fs, io,
    path::PathBuf,
    time::{Duration, Instant},
};

use anyhow::Result;
use chrono::{NaiveDate, Utc};
use crossterm::{
    event::{
        self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEventKind, MouseButton,
        MouseEventKind,
    },
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use ratatui::{
    Frame, Terminal,
    backend::CrosstermBackend,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, Paragraph, Sparkline, Wrap},
};
use tokio::sync::{
    mpsc::{self, Receiver},
    watch,
};

use crate::{
    accounts::AccountUsage,
    mesh::{MeshModel, MeshStatus},
    model::{DiskUsage, GpuUsage, ProcessUsage, Snapshot},
    subscription::SubscriptionUsage,
};

const STALE_AFTER: Duration = Duration::from_secs(10);
const HISTORY_LEN: usize = 48;
const TOP_PROCESSES: usize = 8;
const MIN_CARD_WIDTH: u16 = 38;
const MIN_CARD_HEIGHT: u16 = 14;
const CARD_GAP: u16 = 1;
const BACKGROUND: Color = Color::Rgb(13, 18, 29);
const PANEL: Color = Color::Rgb(24, 32, 47);
const BORDER: Color = Color::Rgb(68, 84, 109);
const TEXT: Color = Color::Rgb(229, 237, 249);
const MUTED: Color = Color::Rgb(148, 164, 190);
const CYAN: Color = Color::Rgb(102, 218, 242);
const PURPLE: Color = Color::Rgb(196, 155, 246);
const GREEN: Color = Color::Rgb(132, 225, 163);
const YELLOW: Color = Color::Rgb(249, 199, 111);
const RED: Color = Color::Rgb(255, 114, 130);
const FILLED: &str = "████████████████████████";
const EMPTY: &str = "░░░░░░░░░░░░░░░░░░░░░░░░";

pub struct Update {
    pub host_index: usize,
    pub result: Result<Snapshot, String>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Provider {
    OpenAi,
    Anthropic,
    ChatGpt,
    Claude,
}

impl Provider {
    pub fn label(self) -> &'static str {
        match self {
            Self::OpenAi => "OpenAI API",
            Self::Anthropic => "Anthropic API",
            Self::ChatGpt => "ChatGPT / Codex",
            Self::Claude => "Claude",
        }
    }
}

pub enum AccountReport {
    Api(AccountUsage),
    Subscription(SubscriptionUsage),
}

pub struct AccountUpdate {
    pub provider: Provider,
    pub day: Option<NaiveDate>,
    pub result: Result<AccountReport, String>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Status {
    Waiting,
    Online,
    Partial,
    Stale,
    Offline,
}

struct Host {
    label: String,
    snapshot: Option<Snapshot>,
    last_update: Option<Instant>,
    error: Option<String>,
    history: Vec<u64>,
    memory_history: Vec<u64>,
    rx_history: Vec<u64>,
    tx_history: Vec<u64>,
    disk_read_history: Vec<u64>,
    disk_write_history: Vec<u64>,
    interfaces_history: HashMap<String, (Vec<u64>, Vec<u64>)>,
    disks_history: HashMap<String, (Vec<u64>, Vec<u64>)>,
    gpus_history: Vec<(String, Vec<u64>)>,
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
struct AccountState {
    provider: Provider,
    report: Option<AccountReport>,
    day: Option<NaiveDate>,
    last_update: Option<Instant>,
    error: Option<String>,
}

impl AccountState {
    fn status(&self, now: Instant) -> Status {
        if self.error.is_some() {
            Status::Offline
        } else if self
            .last_update
            .is_some_and(|last| now.duration_since(last) > Duration::from_secs(120))
            || self.day.is_some_and(|day| day != Utc::now().date_naive())
        {
            Status::Stale
        } else if matches!(&self.report, Some(AccountReport::Subscription(report)) if report.windows.is_empty())
        {
            Status::Partial
        } else if self.report.is_some() {
            Status::Online
        } else {
            Status::Waiting
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProcessSort {
    Cpu,
    Memory,
    Pid,
    Name,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GraphStyle {
    Bars,
    Braille,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InputMode {
    Normal,
    Filter,
    Confirm(i32),
    SignalInput(u8),
    Options,
    ProcessDetail,
    Help,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Panel {
    Cpu,
    Memory,
    Network,
    Disk,
    Gpu,
    Processes,
}

impl Panel {
    fn index(self) -> usize {
        match self {
            Self::Cpu => 0,
            Self::Memory => 1,
            Self::Network => 2,
            Self::Disk => 3,
            Self::Gpu => 4,
            Self::Processes => 5,
        }
    }
}

struct Dashboard {
    hosts: Vec<Host>,
    accounts: Vec<AccountState>,
    scroll_row: usize,
    selected_host: Option<usize>,
    process_scroll: usize,
    selected_process: Option<(u32, Option<u64>)>,
    sort: ProcessSort,
    filter: String,
    tree: bool,
    paused: bool,
    frozen_processes: Vec<ProcessUsage>,
    interface: usize,
    disk: usize,
    gpu: usize,
    panels: [bool; 6],
    theme: usize,
    graph: GraphStyle,
    interval: Duration,
    mode: InputMode,
    local: bool,
    notice: Option<String>,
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
                    memory_history: Vec::with_capacity(HISTORY_LEN),
                    rx_history: Vec::with_capacity(HISTORY_LEN),
                    tx_history: Vec::with_capacity(HISTORY_LEN),
                    disk_read_history: Vec::with_capacity(HISTORY_LEN),
                    disk_write_history: Vec::with_capacity(HISTORY_LEN),
                    interfaces_history: HashMap::new(),
                    disks_history: HashMap::new(),
                    gpus_history: Vec::new(),
                    top_processes: [None; TOP_PROCESSES],
                })
                .collect(),
            scroll_row: 0,
            accounts: Vec::new(),
            selected_host: None,
            process_scroll: 0,
            selected_process: None,
            sort: ProcessSort::Cpu,
            filter: String::new(),
            tree: false,
            paused: false,
            frozen_processes: Vec::new(),
            interface: 0,
            disk: 0,
            gpu: 0,
            panels: [true; 6],
            theme: 0,
            graph: GraphStyle::Bars,
            interval: Duration::from_secs(2),
            mode: InputMode::Normal,
            notice: None,
            local: false,
        }
    }

    fn set_accounts(&mut self, providers: Vec<Provider>) {
        self.accounts = providers
            .into_iter()
            .map(|provider| AccountState {
                provider,
                report: None,
                day: None,
                last_update: None,
                error: None,
            })
            .collect();
    }

    fn update_account(&mut self, update: AccountUpdate, now: Instant) {
        let Some(account) = self
            .accounts
            .iter_mut()
            .find(|account| account.provider == update.provider)
        else {
            return;
        };
        match update.result {
            Ok(report) => {
                account.report = Some(report);
                account.day = update.day;
                account.last_update = Some(now);
                account.error = None;
            }
            Err(error) => account.error = Some(error),
        }
    }

    fn update(&mut self, update: Update, now: Instant) {
        let Some(host) = self.hosts.get_mut(update.host_index) else {
            return;
        };
        match update.result {
            Ok(snapshot) => {
                push_history(
                    &mut host.history,
                    if snapshot.cpu_percent.is_finite() {
                        snapshot.cpu_percent.clamp(0.0, 100.0) as u64
                    } else {
                        0
                    },
                );
                push_history(
                    &mut host.memory_history,
                    ratio(snapshot.memory_used, snapshot.memory_total) as u64,
                );
                push_history(&mut host.rx_history, snapshot.rx_bytes_per_second);
                push_history(&mut host.tx_history, snapshot.tx_bytes_per_second);
                push_history(
                    &mut host.disk_read_history,
                    snapshot.disks.iter().fold(0u64, |total, disk| {
                        total.saturating_add(disk.read_bytes_per_second)
                    }),
                );
                push_history(
                    &mut host.disk_write_history,
                    snapshot.disks.iter().fold(0u64, |total, disk| {
                        total.saturating_add(disk.write_bytes_per_second)
                    }),
                );
                host.interfaces_history.retain(|name, _| {
                    snapshot
                        .interfaces
                        .iter()
                        .take(32)
                        .any(|nic| nic.name == *name)
                });
                for nic in snapshot.interfaces.iter().take(32) {
                    let entry = host.interfaces_history.entry(nic.name.clone()).or_default();
                    push_history(&mut entry.0, nic.rx_bytes_per_second);
                    push_history(&mut entry.1, nic.tx_bytes_per_second);
                }
                host.disks_history.retain(|mount, _| {
                    snapshot
                        .disks
                        .iter()
                        .take(32)
                        .any(|disk| disk.mount == *mount)
                });
                for disk in snapshot.disks.iter().take(32) {
                    let entry = host.disks_history.entry(disk.mount.clone()).or_default();
                    push_history(&mut entry.0, disk.read_bytes_per_second);
                    push_history(&mut entry.1, disk.write_bytes_per_second);
                }
                let gpus = snapshot.gpus.as_deref().unwrap_or(&[]);
                host.gpus_history.truncate(gpus.len().min(8));
                for (index, gpu) in gpus.iter().take(8).enumerate() {
                    if index == host.gpus_history.len() {
                        host.gpus_history
                            .push((gpu.label.clone(), Vec::with_capacity(HISTORY_LEN)));
                    }
                    let (name, history) = &mut host.gpus_history[index];
                    if name != &gpu.label {
                        name.clone_from(&gpu.label);
                        history.clear();
                    }
                    if let Some(percent) = gpu.utilization_percent.filter(|value| value.is_finite())
                    {
                        push_history(history, percent.clamp(0.0, 100.0) as u64);
                    } else {
                        history.clear();
                    }
                }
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

    fn processes(&self) -> &[ProcessUsage] {
        if self.paused {
            &self.frozen_processes
        } else {
            self.selected_host
                .and_then(|index| self.hosts.get(index))
                .and_then(|host| host.snapshot.as_ref())
                .map_or(&[], |snapshot| snapshot.processes.as_slice())
        }
    }

    fn process_indices(&self) -> Vec<(usize, usize)> {
        let processes = self.processes();
        let filter = self.filter.to_lowercase();
        let mut indices: Vec<usize> = processes
            .iter()
            .enumerate()
            .filter(|(_, process)| {
                filter.is_empty()
                    || process.name.to_lowercase().contains(&filter)
                    || process.pid.to_string().contains(&filter)
            })
            .map(|(index, _)| index)
            .collect();
        indices.sort_by(|&a, &b| {
            let (a, b) = (&processes[a], &processes[b]);
            let primary = match self.sort {
                ProcessSort::Cpu => b.cpu_percent.total_cmp(&a.cpu_percent),
                ProcessSort::Memory => b.memory_bytes.cmp(&a.memory_bytes),
                ProcessSort::Pid => a.pid.cmp(&b.pid),
                ProcessSort::Name => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
            };
            primary.then_with(|| a.pid.cmp(&b.pid))
        });
        if !self.tree {
            return indices.into_iter().map(|index| (index, 0)).collect();
        }
        let by_pid: HashMap<u32, usize> = indices
            .iter()
            .map(|&index| (processes[index].pid, index))
            .collect();
        let mut children: HashMap<u32, Vec<usize>> = HashMap::new();
        let mut roots = Vec::new();
        for &index in &indices {
            let process = &processes[index];
            match process
                .parent_pid
                .filter(|parent| *parent != process.pid && by_pid.contains_key(parent))
            {
                Some(parent) => children.entry(parent).or_default().push(index),
                None => roots.push(index),
            }
        }
        let mut seen = HashSet::new();
        let mut result = Vec::with_capacity(indices.len());
        let mut stack: Vec<_> = roots
            .into_iter()
            .rev()
            .map(|index| (index, 0usize))
            .collect();
        while let Some((index, depth)) = stack.pop() {
            if !seen.insert(index) {
                continue;
            }
            result.push((index, depth));
            if let Some(kids) = children.get(&processes[index].pid) {
                stack.extend(
                    kids.iter()
                        .rev()
                        .map(|&child| (child, depth.saturating_add(1))),
                );
            }
        }
        // Parent cycles must not hide processes.
        for index in indices {
            if seen.insert(index) {
                result.push((index, 0));
            }
        }
        result
    }

    fn focused_position(&self, rows: &[(usize, usize)]) -> usize {
        rows.iter()
            .position(|(index, _)| {
                let process = &self.processes()[*index];
                self.selected_process == Some((process.pid, process.start_time))
            })
            .unwrap_or(0)
    }

    fn move_process(&mut self, delta: isize, visible: usize) {
        let rows = self.process_indices();
        if rows.is_empty() {
            self.selected_process = None;
            return;
        }
        let position = self
            .focused_position(&rows)
            .saturating_add_signed(delta)
            .min(rows.len() - 1);
        let process = &self.processes()[rows[position].0];
        self.selected_process = Some((process.pid, process.start_time));
        self.process_scroll = self.process_scroll.min(position);
        if position >= self.process_scroll + visible.max(1) {
            self.process_scroll = position + 1 - visible.max(1);
        }
    }

    fn select_host(&mut self, index: usize) {
        if index >= self.hosts.len() {
            return;
        }
        self.selected_host = Some(index);
        self.process_scroll = 0;
        self.selected_process = None;
        self.interface = 0;
        self.disk = 0;
        self.gpu = 0;
        self.paused = false;
        self.frozen_processes.clear();
    }

    fn toggle_pause(&mut self) {
        if self.paused {
            self.frozen_processes.clear();
            self.paused = false;
        } else {
            self.frozen_processes = self.processes().to_vec();
            self.paused = true;
        }
    }
}
fn push_history(history: &mut Vec<u64>, value: u64) {
    if history.len() == HISTORY_LEN {
        history.rotate_left(1);
        history.pop();
    }
    history.push(value);
}

fn config_path() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .map(|root| root.join("meshtop").join("ui.conf"))
}

impl Dashboard {
    fn load_options(&mut self) {
        if let Some(path) = config_path() {
            self.load_options_at(&path);
        }
    }

    fn load_options_at(&mut self, path: &std::path::Path) {
        let Ok(contents) = fs::read_to_string(path) else {
            return;
        };
        for line in contents.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            match key {
                "panels"
                    if value.len() == 6
                        && value.bytes().all(|byte| byte == b'0' || byte == b'1') =>
                {
                    for (index, value) in value.bytes().enumerate() {
                        self.panels[index] = value == b'1';
                    }
                }
                "theme" => self.theme = value.parse::<usize>().unwrap_or(0).min(2),
                "graph" => {
                    self.graph = if value == "braille" {
                        GraphStyle::Braille
                    } else {
                        GraphStyle::Bars
                    }
                }
                "interval_ms" => {
                    if let Ok(ms) = value.parse::<u64>() {
                        self.interval = Duration::from_millis(ms.clamp(500, 10_000));
                    }
                }
                _ => {}
            }
        }
    }

    fn save_options(&mut self) {
        let Some(path) = config_path() else {
            return;
        };
        if let Err(error) = self.save_options_at(&path) {
            self.notice = Some(format!("Options not saved: {error}"));
        }
    }

    fn save_options_at(&self, path: &std::path::Path) -> io::Result<()> {
        let contents = format!(
            "panels={}\ntheme={}\ngraph={}\ninterval_ms={}\n",
            self.panels
                .iter()
                .map(|visible| if *visible { '1' } else { '0' })
                .collect::<String>(),
            self.theme,
            if self.graph == GraphStyle::Bars {
                "bars"
            } else {
                "braille"
            },
            self.interval.as_millis()
        );
        fs::create_dir_all(path.parent().expect("config path has parent"))?;
        let temp = path.with_extension("tmp");
        fs::write(&temp, contents)?;
        fs::rename(temp, path)
    }

    fn set_interval(&mut self, interval: Duration, rate: &watch::Sender<Duration>) {
        let interval = interval.clamp(Duration::from_millis(500), Duration::from_secs(10));
        if rate.send(interval).is_ok() {
            self.interval = interval;
            self.save_options();
        } else {
            self.notice = Some("Sampling controller unavailable".into());
        }
    }

    fn request_signal(&mut self, signal: i32, local: bool) {
        if !local || self.selected_host != Some(0) {
            self.notice = Some("Signals disabled for remote hosts".into());
            return;
        }
        if self.paused || self.hosts[0].status(Instant::now()) != Status::Online {
            self.notice =
                Some("Resume process list and wait for fresh telemetry before signaling".into());
            return;
        }
        let Some((pid, Some(start))) = self.selected_process else {
            self.notice = Some("Select a process with a verified start time".into());
            return;
        };
        if !self
            .processes()
            .iter()
            .any(|process| process.pid == pid && process.start_time == Some(start))
        {
            self.notice = Some("Process changed; select it again".into());
            return;
        }
        self.mode = InputMode::Confirm(signal);
    }

    fn confirm_signal(&mut self, signal: i32, local: bool) {
        self.mode = InputMode::Normal;
        if !local
            || self.selected_host != Some(0)
            || self.paused
            || self.hosts[0].status(Instant::now()) != Status::Online
        {
            self.notice = Some("Signal cancelled: host is not fresh and local".into());
            return;
        }
        let Some((pid, Some(start))) = self.selected_process else {
            self.notice = Some("Signal cancelled: process identity unavailable".into());
            return;
        };
        if !self
            .processes()
            .iter()
            .any(|process| process.pid == pid && process.start_time == Some(start))
        {
            self.notice = Some("Signal cancelled: process identity changed".into());
            return;
        }
        self.notice = Some(
            match crate::process_action::send_signal(pid, start, signal) {
                Ok(()) => format!("Signal {signal} sent to PID {pid}"),
                Err(error) => format!("Signal failed: {error}"),
            },
        );
    }

    fn handle_key(
        &mut self,
        key: KeyCode,
        area: Rect,
        local: bool,
        rate: &watch::Sender<Duration>,
    ) -> bool {
        match self.mode {
            InputMode::Confirm(signal) => {
                if matches!(key, KeyCode::Char('y') | KeyCode::Char('Y')) {
                    self.confirm_signal(signal, local);
                } else {
                    self.mode = InputMode::Normal;
                    self.notice = Some("Signal cancelled".into());
                }
                return false;
            }
            InputMode::Filter => {
                match key {
                    KeyCode::Esc | KeyCode::Enter => self.mode = InputMode::Normal,
                    KeyCode::Backspace => {
                        self.filter.pop();
                        self.process_scroll = 0;
                        self.selected_process = None;
                    }
                    KeyCode::Char(ch) if !ch.is_control() && self.filter.len() < 80 => {
                        self.filter.push(ch);
                        self.process_scroll = 0;
                        self.selected_process = None;
                    }
                    _ => {}
                }
                return false;
            }
            InputMode::SignalInput(current) => {
                match key {
                    KeyCode::Esc => self.mode = InputMode::Normal,
                    KeyCode::Backspace => self.mode = InputMode::SignalInput(current / 10),
                    KeyCode::Enter => {
                        if (1..=64).contains(&current) {
                            self.request_signal(i32::from(current), local);
                        } else {
                            self.notice = Some("Enter a signal number from 1 to 64".into());
                        }
                    }
                    KeyCode::Char(ch @ '0'..='9') => {
                        let next = u16::from(current) * 10 + u16::from(ch as u8 - b'0');
                        if next <= 64 {
                            self.mode = InputMode::SignalInput(next as u8);
                            self.notice = None;
                        } else {
                            self.notice = Some("Signal must be 1..64".into());
                        }
                    }
                    _ => {}
                }
                return false;
            }
            InputMode::ProcessDetail => {
                if matches!(key, KeyCode::Esc | KeyCode::Enter | KeyCode::Char('d')) {
                    self.mode = InputMode::Normal;
                }
                return false;
            }
            InputMode::Options => {
                match key {
                    KeyCode::Esc | KeyCode::Char('o') | KeyCode::Enter => {
                        self.mode = InputMode::Normal
                    }
                    KeyCode::Char(ch @ '1'..='6') => {
                        let index = (ch as u8 - b'1') as usize;
                        self.panels[index] = !self.panels[index];
                        self.save_options();
                    }
                    KeyCode::Char('p') => {
                        self.panels = if self.panels == [true; 6] {
                            [true, true, false, false, true, true]
                        } else if self.panels == [true, true, false, false, true, true] {
                            [false, false, true, true, false, true]
                        } else {
                            [true; 6]
                        };
                        self.save_options();
                    }
                    KeyCode::Char('t') => {
                        self.theme = (self.theme + 1) % 3;
                        self.save_options();
                    }
                    KeyCode::Char('g') => {
                        self.graph = if self.graph == GraphStyle::Bars {
                            GraphStyle::Braille
                        } else {
                            GraphStyle::Bars
                        };
                        self.save_options();
                    }
                    KeyCode::Char('+') | KeyCode::Char('=') => self.set_interval(
                        self.interval.saturating_sub(Duration::from_millis(500)),
                        rate,
                    ),
                    KeyCode::Char('-') => {
                        self.set_interval(self.interval + Duration::from_millis(500), rate)
                    }
                    _ => {}
                }
                return false;
            }
            InputMode::Help => {
                if matches!(key, KeyCode::Esc | KeyCode::Enter | KeyCode::Char('?')) {
                    self.mode = InputMode::Normal;
                }
                return false;
            }
            InputMode::Normal => {}
        }
        self.notice = None;
        if key == KeyCode::Char('q') {
            return true;
        }
        if key == KeyCode::Char('o') {
            self.mode = InputMode::Options;
            return false;
        }
        if key == KeyCode::Char('?') {
            self.mode = InputMode::Help;
            return false;
        }
        if self.selected_host.is_some() {
            match key {
                KeyCode::Esc | KeyCode::Backspace => {
                    self.selected_host = None;
                    self.paused = false;
                    self.frozen_processes.clear();
                }
                KeyCode::Tab | KeyCode::BackTab => {
                    let len = self.hosts.len();
                    if len > 0 {
                        let next = if key == KeyCode::Tab {
                            (self.selected_host.unwrap() + 1) % len
                        } else {
                            (self.selected_host.unwrap() + len - 1) % len
                        };
                        self.select_host(next);
                    }
                }
                KeyCode::Char('j') | KeyCode::Down => {
                    self.move_process(1, area.height.saturating_sub(18) as usize)
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    self.move_process(-1, area.height.saturating_sub(18) as usize)
                }
                KeyCode::PageDown => self.move_process(
                    area.height.saturating_sub(18).max(1) as isize,
                    area.height.saturating_sub(18) as usize,
                ),
                KeyCode::PageUp => self.move_process(
                    -(area.height.saturating_sub(18).max(1) as isize),
                    area.height.saturating_sub(18) as usize,
                ),
                KeyCode::Char('c') => self.sort = ProcessSort::Cpu,
                KeyCode::Char('m') => self.sort = ProcessSort::Memory,
                KeyCode::Char('i') => self.sort = ProcessSort::Pid,
                KeyCode::Char('n') => self.sort = ProcessSort::Name,
                KeyCode::Char('/') => self.mode = InputMode::Filter,
                KeyCode::Char('x') => {
                    self.filter.clear();
                    self.process_scroll = 0;
                    self.selected_process = None;
                }
                KeyCode::Char('T') => {
                    self.tree = !self.tree;
                    self.process_scroll = 0;
                }
                KeyCode::Char(' ') => self.toggle_pause(),
                KeyCode::Char('N') => {
                    let count = self
                        .selected_host
                        .and_then(|index| self.hosts[index].snapshot.as_ref())
                        .map_or(0, |snapshot| snapshot.interfaces.len().min(32));
                    self.interface = if count == 0 {
                        0
                    } else {
                        (self.interface + 1) % (count + 1)
                    };
                }
                KeyCode::Char('D') => {
                    let count = self
                        .selected_host
                        .and_then(|index| self.hosts[index].snapshot.as_ref())
                        .map_or(0, |snapshot| snapshot.disks.len().min(32));
                    self.disk = if count == 0 {
                        0
                    } else {
                        (self.disk + 1) % (count + 1)
                    };
                }
                KeyCode::Char('G') => {
                    let count = self
                        .selected_host
                        .and_then(|index| self.hosts[index].snapshot.as_ref())
                        .and_then(|snapshot| snapshot.gpus.as_ref())
                        .map_or(0, |gpus| gpus.len().min(8));
                    self.gpu = if count == 0 {
                        0
                    } else {
                        (self.gpu + 1) % count
                    };
                }
                KeyCode::Char('d') | KeyCode::Enter => self.mode = InputMode::ProcessDetail,
                KeyCode::Char('S') => {
                    self.request_signal(15, local);
                    if self.mode == InputMode::Confirm(15) {
                        self.mode = InputMode::SignalInput(0);
                    }
                }
                KeyCode::Char('s') => self.request_signal(15, local),
                KeyCode::Char('K') => self.request_signal(9, local),
                _ => {}
            }
        } else {
            let body = body_area(area, self);
            let (columns, rows) = grid_size(body, self.hosts.len());
            match key {
                KeyCode::Esc => return true,
                KeyCode::Enter if !self.hosts.is_empty() => {
                    self.select_host((self.scroll_row * columns).min(self.hosts.len() - 1))
                }
                KeyCode::Char(ch @ '1'..='9') => self.select_host((ch as u8 - b'1') as usize),
                KeyCode::Char('j') | KeyCode::Down => self.scroll(1, body),
                KeyCode::Char('k') | KeyCode::Up => self.scroll(-1, body),
                KeyCode::Tab | KeyCode::PageDown => self.scroll(rows as isize, body),
                KeyCode::BackTab | KeyCode::PageUp => self.scroll(-(rows as isize), body),
                _ => {}
            }
        }
        false
    }

    fn handle_mouse(
        &mut self,
        mouse: event::MouseEvent,
        area: Rect,
        rate: &watch::Sender<Duration>,
    ) {
        if self.mode == InputMode::Options {
            if let MouseEventKind::Down(MouseButton::Left) = mouse.kind {
                let popup = options_area(area);
                if mouse.row >= popup.y
                    && mouse.row < popup.bottom()
                    && mouse.column >= popup.x
                    && mouse.column < popup.right()
                {
                    let row = mouse.row - popup.y;
                    let key = match row {
                        1..=6 => Some(KeyCode::Char((b'0' + row as u8) as char)),
                        7 => Some(KeyCode::Char('p')),
                        8 => Some(KeyCode::Char('t')),
                        9 => Some(KeyCode::Char('g')),
                        10 => Some(KeyCode::Char(if mouse.column < popup.x + popup.width / 2 {
                            '+'
                        } else {
                            '-'
                        })),
                        _ => None,
                    };
                    if let Some(key) = key {
                        self.handle_key(key, area, false, rate);
                    }
                } else {
                    self.mode = InputMode::Normal;
                }
            }
            return;
        }
        if matches!(self.mode, InputMode::Help | InputMode::ProcessDetail) {
            if let MouseEventKind::Down(MouseButton::Left) = mouse.kind {
                self.mode = InputMode::Normal;
            }
            return;
        }
        match mouse.kind {
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
                let delta = if mouse.kind == MouseEventKind::ScrollDown {
                    3
                } else {
                    -3
                };
                if self.selected_host.is_some() {
                    self.move_process(delta, area.height.saturating_sub(18) as usize);
                } else {
                    let body = body_area(area, self);
                    self.scroll(delta, body);
                }
            }
            MouseEventKind::Down(MouseButton::Left) if self.selected_host.is_none() => {
                let body = body_area(area, self);
                if mouse.row < body.y || mouse.row >= body.bottom() || mouse.column >= body.right()
                {
                    return;
                }
                let (columns, visible_rows) = grid_size(body, self.hosts.len());
                let width =
                    (body.width.saturating_sub((columns as u16 - 1) * CARD_GAP)) / columns as u16;
                let height = (body
                    .height
                    .saturating_sub((visible_rows as u16 - 1) * CARD_GAP))
                    / visible_rows as u16;
                let column = usize::from((mouse.column - body.x) / (width + CARD_GAP).max(1));
                let row = usize::from((mouse.row - body.y) / (height + CARD_GAP).max(1));
                if column < columns && row < visible_rows {
                    self.select_host((self.scroll_row + row) * columns + column);
                }
            }
            MouseEventKind::Down(MouseButton::Left) if self.selected_host.is_some() => {
                if mouse.row == 0 && mouse.column < 10 {
                    self.selected_host = None;
                    return;
                }
                let layout = detail_layout(area, self);
                let list = layout[6];
                let offset = if list.height < 3 { 0 } else { 1 };
                if mouse.row >= list.y + offset && mouse.row < list.bottom().saturating_sub(offset)
                {
                    let rows = self.process_indices();
                    let visible = usize::from(list.height.saturating_sub(2 * offset));
                    let selected = self.focused_position(&rows);
                    let start = self
                        .process_scroll
                        .min(selected)
                        .max(selected.saturating_sub(visible.saturating_sub(1)))
                        .min(rows.len().saturating_sub(visible));
                    if let Some((index, _)) =
                        rows.get(start + usize::from(mouse.row - list.y - offset))
                    {
                        let process = &self.processes()[*index];
                        self.selected_process = Some((process.pid, process.start_time));
                    }
                }
            }
            _ => {}
        }
    }
}

/// Restores the user's screen and input mode even when drawing or event handling unwinds.
struct ScreenGuard;

impl ScreenGuard {
    fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        if let Err(error) = execute!(io::stdout(), EnterAlternateScreen, EnableMouseCapture) {
            let _ = execute!(io::stdout(), DisableMouseCapture, LeaveAlternateScreen);
            let _ = disable_raw_mode();
            return Err(error);
        }
        Ok(Self)
    }
}

impl Drop for ScreenGuard {
    fn drop(&mut self) {
        let _ = execute!(io::stdout(), DisableMouseCapture, LeaveAlternateScreen);
        let _ = disable_raw_mode();
    }
}

pub fn run(
    hosts: Vec<String>,
    mut updates: Receiver<Update>,
    providers: Vec<Provider>,
    mut account_updates: Receiver<AccountUpdate>,
    local: bool,
    rate: watch::Sender<Duration>,
) -> Result<()> {
    let _screen = ScreenGuard::enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    let mut state = Dashboard::new(hosts);
    state.local = local;
    let initial_rate = *rate.borrow();
    state.interval = initial_rate;
    state.load_options();
    if state.interval != initial_rate {
        let _ = rate.send(state.interval);
    }
    state.set_accounts(providers);
    let mut closed = false;
    let mut accounts_closed = false;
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
        for _ in 0..16 {
            match account_updates.try_recv() {
                Ok(update) => {
                    state.update_account(update, Instant::now());
                    dirty = true;
                }
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    if !accounts_closed {
                        for account in &mut state.accounts {
                            account
                                .error
                                .get_or_insert_with(|| "account update channel closed".to_owned());
                        }
                        accounts_closed = true;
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
        if event::poll(Duration::from_millis(200))? {
            let size = terminal.size()?;
            let area = Rect::new(0, 0, size.width, size.height);
            match event::read()? {
                Event::Key(key)
                    if key.kind == KeyEventKind::Press || key.kind == KeyEventKind::Repeat =>
                {
                    if state.handle_key(key.code, area, local, &rate) {
                        break;
                    }
                    dirty = true;
                }
                Event::Mouse(mouse) => {
                    state.handle_mouse(mouse, area, &rate);
                    dirty = true;
                }
                Event::Resize(_, _) => dirty = true,
                _ => {}
            }
        }
    }
    Ok(())
}

fn options_area(area: Rect) -> Rect {
    let width = area.width.min(60);
    let height = area.height.saturating_sub(2).min(12);
    Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    )
}

fn draw_options(frame: &mut Frame<'_>, area: Rect, state: &Dashboard) {
    if state.mode != InputMode::Options {
        return;
    }
    let popup = options_area(area);
    frame.render_widget(Clear, popup);
    let options = ["CPU", "MEMORY", "NETWORK", "DISKS", "GPUS", "PROCESSES"];
    let mut lines = Vec::with_capacity(11);
    for (index, name) in options.iter().enumerate() {
        lines.push(Line::raw(format!(
            " {}  {:<13} {}",
            index + 1,
            name,
            if state.panels[index] {
                "visible"
            } else {
                "hidden"
            }
        )));
    }
    lines.push(Line::raw(" p  preset: all / compute / traffic"));
    lines.push(Line::raw(format!(
        " t  theme: {}",
        ["Ocean", "Forest", "Violet"][state.theme]
    )));
    lines.push(Line::raw(format!(" g  graph: {:?}", state.graph)));
    lines.push(Line::raw(format!(
        " + faster    - slower: {} ms",
        state.interval.as_millis()
    )));
    frame.render_widget(
        Paragraph::new(lines).block(detail_block(
            " OPTIONS  •  click or press key; Esc to close ",
            CYAN,
        )),
        popup,
    );
}

fn draw_information(frame: &mut Frame<'_>, area: Rect, state: &Dashboard) {
    if !matches!(state.mode, InputMode::Help | InputMode::ProcessDetail) {
        return;
    }
    let width = area.width.min(90);
    let height = area.height.saturating_sub(2).min(17);
    let popup = Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    );
    frame.render_widget(Clear, popup);
    if state.mode == InputMode::Help {
        let help = [
            "OVERVIEW  Enter / 1-9 inspect host; j/k rows; Tab/PgDn next; PgUp previous",
            "DETAIL    Esc overview; Tab/Shift-Tab switch hosts; j/k or arrows move process",
            "PROCESS   PgUp/PgDn scroll; c CPU  m RAM  i PID  n name sort",
            "          / name or PID filter; x clear; T tree; Space pause process list",
            "          d/Enter show complete selected process details",
            "METRICS   N network interface; D disk mount; G GPU",
            if state.local && state.selected_host == Some(0) {
                "LOCAL     s TERM  K KILL  S choose signal 1..64; y confirm; other key cancel"
            } else {
                "REMOTE    Process signals unavailable"
            },
            "OPTIONS   o menu; 1-6 panels; p presets; t theme; g graph",
            "          +/- sampling interval (0.5-10s); settings saved automatically",
            "MOUSE     click host/process/options; wheel scroll cards or processes",
            "GLOBAL    ? help; q quit; Esc closes menu or detail",
        ];
        frame.render_widget(
            Paragraph::new(help.join("\n"))
                .block(detail_block(" KEYBOARD HELP  •  Esc close ", CYAN))
                .wrap(Wrap { trim: false }),
            popup,
        );
    } else {
        let rows = state.process_indices();
        let process = rows
            .get(state.focused_position(&rows))
            .map(|(index, _)| &state.processes()[*index]);
        let detail = if let Some(process) = process {
            let mut detail = format!(
                "NAME     {}\nPID      {}\nPPID     {}\nCPU      {:.1}%\nMEMORY   {}\nTHREADS  {}\nSTATUS   {}\nSTART    {}",
                process.name,
                process.pid,
                process
                    .parent_pid
                    .map_or("n/a".into(), |value| value.to_string()),
                process.cpu_percent,
                bytes(process.memory_bytes),
                process
                    .threads
                    .map_or("n/a".into(), |value| value.to_string()),
                process.status.as_deref().unwrap_or("n/a"),
                process
                    .start_time
                    .map_or("n/a".into(), |value| value.to_string())
            );
            if state.local && state.selected_host == Some(0) {
                detail.push_str(&format!(
                    "\nUSER     {}\nCOMMAND  {}",
                    process.user.as_deref().unwrap_or("n/a"),
                    process.command.as_deref().unwrap_or("n/a")
                ));
            }
            detail
        } else {
            "No process selected".into()
        };
        frame.render_widget(
            Paragraph::new(detail)
                .wrap(Wrap { trim: false })
                .block(detail_block(" PROCESS DETAILS  •  Esc close ", PURPLE)),
            popup,
        );
    }
}

fn detail_layout(area: Rect, state: &Dashboard) -> [Rect; 8] {
    let compact = area.height < 23;
    let lengths = [
        1,
        2,
        if state.panels[Panel::Cpu.index()] {
            if compact { 1 } else { 4 }
        } else {
            0
        },
        if state.panels[Panel::Memory.index()] {
            if compact { 1 } else { 4 }
        } else {
            0
        },
        if state.panels[Panel::Network.index()] {
            if compact { 1 } else { 4 }
        } else {
            0
        },
        if state.panels[Panel::Disk.index()] || state.panels[Panel::Gpu.index()] {
            if compact { 1 } else { 7 }
        } else {
            0
        },
        0,
        2,
    ];
    let parts = Layout::vertical([
        Constraint::Length(lengths[0]),
        Constraint::Length(lengths[1]),
        Constraint::Length(lengths[2]),
        Constraint::Length(lengths[3]),
        Constraint::Length(lengths[4]),
        Constraint::Length(lengths[5]),
        Constraint::Min(1),
        Constraint::Length(lengths[7]),
    ])
    .split(area);
    std::array::from_fn(|index| parts[index])
}

fn graph_line(
    label: &str,
    history: &[u64],
    percent: bool,
    style: GraphStyle,
    width: usize,
) -> String {
    let chars: &[char] = if style == GraphStyle::Bars {
        &['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█']
    } else {
        &['⣀', '⣄', '⣤', '⣦', '⣶', '⣷', '⣿', '⣿']
    };
    let max = if percent {
        100
    } else {
        history.iter().copied().max().unwrap_or(1).max(1)
    };
    let mut result = String::from(label);
    result.push(' ');
    for &value in history.iter().skip(
        history
            .len()
            .saturating_sub(width.saturating_sub(label.len() + 1)),
    ) {
        result.push(chars[(value.min(max) as u128 * 7 / max as u128) as usize]);
    }
    result
}

fn detail_block(title: &str, color: Color) -> Block<'_> {
    Block::default()
        .title(title.to_owned())
        .borders(Borders::ALL)
        .border_style(Style::default().fg(color))
        .style(Style::default().bg(PANEL).fg(TEXT))
}

fn compact_block(area: Rect, title: &str, color: Color) -> Block<'_> {
    if area.height < 3 {
        Block::default()
    } else {
        detail_block(title, color)
    }
}

fn draw_host_diagnosis(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &Dashboard,
    index: usize,
    now: Instant,
) {
    let host = &state.hosts[index];
    let status = host.status(now);
    let (label, color) = status_label(status);
    let theme_color = match state.theme {
        1 => GREEN,
        2 => PURPLE,
        _ => CYAN,
    };
    let rows = detail_layout(area, state);
    frame.render_widget(
        Paragraph::new(format!(
            " ‹ OVERVIEW   HOST {}/{}: {} [{label}] {}   ACCOUNTS {}",
            index + 1,
            state.hosts.len(),
            host.label,
            host.age(now),
            state
                .accounts
                .iter()
                .map(|account| {
                    let (status, _) = status_label(account.status(now));
                    format!("{}:{status}", account.provider.label())
                })
                .collect::<Vec<_>>()
                .join("  ")
        ))
        .style(Style::default().fg(color)),
        rows[0],
    );
    let warning = match status {
        Status::Online => format!(
            "LIVE  •  sample age {}  •  interval {}ms",
            host.age(now),
            state.interval.as_millis()
        ),
        Status::Waiting => "WAITING FOR FIRST SAMPLE".into(),
        Status::Stale => format!(
            "STALE: LAST SAMPLE {}, counters below are historical",
            host.age(now)
        ),
        Status::Offline => format!(
            "OFFLINE: {}  •  LAST SAMPLE {} (historical)",
            host.error.as_deref().unwrap_or("disconnected"),
            host.age(now)
        ),
        Status::Partial => "PARTIAL".into(),
    };
    frame.render_widget(
        Paragraph::new(warning)
            .style(Style::default().fg(color))
            .wrap(Wrap { trim: true }),
        rows[1],
    );
    let Some(snapshot) = &host.snapshot else {
        frame.render_widget(
            Paragraph::new("No telemetry received").style(Style::default().fg(MUTED)),
            rows[6],
        );
        draw_detail_footer(frame, rows[7], state);
        return;
    };
    let width = usize::from(area.width);
    if rows[2].height > 0 {
        let mut cpu = vec![format!(
            "CPU {:.1}%  load {:.2}/{:.2}/{:.2}  {}",
            snapshot.cpu_percent,
            snapshot.load_average[0],
            snapshot.load_average[1],
            snapshot.load_average[2],
            snapshot.cpu_model.as_deref().unwrap_or("model unavailable")
        )];
        cpu.push(format!(
            "temp {}  freq {}  {}",
            snapshot
                .cpu_temperature_celsius
                .map_or("n/a".into(), |value| format!("{value:.1}°C")),
            snapshot
                .cpu_frequency_mhz
                .map_or("n/a".into(), |value| format!("{value} MHz")),
            graph_line(
                "CPU",
                &host.history,
                true,
                state.graph,
                width.saturating_sub(18)
            )
        ));
        frame.render_widget(
            Paragraph::new(cpu.join("\n")).block(compact_block(
                rows[2],
                " CPU / LOAD ",
                theme_color,
            )),
            rows[2],
        );
    }
    if rows[3].height > 0 {
        let battery = snapshot
            .battery
            .as_ref()
            .map_or("battery n/a".into(), |battery| {
                format!(
                    "battery {:.0}% {} {}",
                    battery.percent,
                    battery.status,
                    battery
                        .power_watts
                        .map_or("".into(), |watts| format!("{watts:.1}W"))
                )
            });
        let memory = format!(
            "RAM {}/{} ({:.0}%)  SWAP {}/{}  {battery}\n{}",
            bytes(snapshot.memory_used),
            bytes(snapshot.memory_total),
            ratio(snapshot.memory_used, snapshot.memory_total),
            bytes(snapshot.swap_used),
            bytes(snapshot.swap_total),
            graph_line(
                "RAM",
                &host.memory_history,
                true,
                state.graph,
                width.saturating_sub(8)
            )
        );
        frame.render_widget(
            Paragraph::new(memory).block(compact_block(rows[3], " MEMORY / BATTERY ", PURPLE)),
            rows[3],
        );
    }
    if rows[4].height > 0 {
        let interface = if self_interface_valid(state.interface, snapshot.interfaces.len()) {
            snapshot.interfaces.get(state.interface - 1)
        } else {
            None
        };
        let (name, rx, tx, rx_history, tx_history) = if let Some(interface) = interface {
            let (rx_history, tx_history) = host
                .interfaces_history
                .get(&interface.name)
                .map_or((&[][..], &[][..]), |(rx, tx)| {
                    (rx.as_slice(), tx.as_slice())
                });
            (
                interface.name.as_str(),
                interface.rx_bytes_per_second,
                interface.tx_bytes_per_second,
                rx_history,
                tx_history,
            )
        } else {
            (
                "all interfaces",
                snapshot.rx_bytes_per_second,
                snapshot.tx_bytes_per_second,
                host.rx_history.as_slice(),
                host.tx_history.as_slice(),
            )
        };
        let text = format!(
            "{name}  RX {}/s  TX {}/s  [N next]\n{}  {}",
            bytes(rx),
            bytes(tx),
            graph_line("RX", rx_history, false, state.graph, width / 2),
            graph_line("TX", tx_history, false, state.graph, width / 2)
        );
        frame.render_widget(
            Paragraph::new(text).block(compact_block(rows[4], " NETWORK / RX + TX ", theme_color)),
            rows[4],
        );
    }
    if rows[5].height > 0 {
        let mut lines = Vec::new();
        if state.panels[Panel::Disk.index()] {
            let selected_disk = state
                .disk
                .checked_sub(1)
                .and_then(|index| snapshot.disks.get(index));
            let disks =
                selected_disk
                    .into_iter()
                    .chain(snapshot.disks.iter().filter(|disk| {
                        selected_disk.is_none_or(|selected| selected.mount != disk.mount)
                    }));
            for disk in disks {
                lines.push(format!(
                    "{} {}/{}  R {}/s W {}/s busy {}",
                    disk.mount,
                    bytes(disk.used),
                    bytes(disk.total),
                    bytes(disk.read_bytes_per_second),
                    bytes(disk.write_bytes_per_second),
                    disk.io_busy_percent
                        .map_or("n/a".into(), |percent| format!("{percent:.0}%"))
                ));
                if lines.len() >= usize::from(rows[5].height.saturating_sub(3)).max(1) / 2 {
                    break;
                }
            }
            if lines.is_empty() {
                lines.push("disks unavailable".into());
            }
        }
        if state.panels[Panel::Gpu.index()] {
            match &snapshot.gpus {
                Some(gpus) if !gpus.is_empty() => {
                    for gpu in gpus
                        .iter()
                        .cycle()
                        .skip(state.gpu % gpus.len())
                        .take(gpus.len().min(3))
                    {
                        lines.push(format!(
                            "{}  GPU {}  VRAM {} / {}  temp {}  clock {}",
                            gpu.label,
                            gpu.utilization_percent
                                .filter(|value| value.is_finite())
                                .map_or("n/a".into(), |value| format!("{value:.0}%")),
                            gpu.memory_used.map_or("n/a".into(), bytes),
                            gpu.memory_total.map_or("n/a".into(), bytes),
                            gpu.temperature_celsius
                                .map_or("n/a".into(), |value| format!("{value:.0}°C")),
                            gpu.clock_mhz
                                .map_or("n/a".into(), |value| format!("{value}MHz"))
                        ));
                    }
                }
                _ => lines.push("GPU telemetry unavailable".into()),
            }
        }
        let disk_history = state
            .disk
            .checked_sub(1)
            .and_then(|index| snapshot.disks.get(index))
            .and_then(|disk| host.disks_history.get(&disk.mount));
        let (reads, writes) = disk_history.map_or(
            (
                host.disk_read_history.as_slice(),
                host.disk_write_history.as_slice(),
            ),
            |(reads, writes)| (reads.as_slice(), writes.as_slice()),
        );
        let gpu_history = snapshot
            .gpus
            .as_ref()
            .filter(|gpus| !gpus.is_empty())
            .and_then(|gpus| {
                let index = state.gpu % gpus.len();
                host.gpus_history
                    .get(index)
                    .filter(|(name, _)| *name == gpus[index].label)
            })
            .map_or(&[][..], |(_, history)| history.as_slice());
        let mut graphs = Vec::new();
        if state.panels[Panel::Disk.index()] {
            graphs.push(graph_line("READ", reads, false, state.graph, width / 3));
            graphs.push(graph_line("WRITE", writes, false, state.graph, width / 3));
        }
        if state.panels[Panel::Gpu.index()] {
            graphs.push(if gpu_history.is_empty() {
                "GPU --".into()
            } else {
                graph_line("GPU", gpu_history, true, state.graph, width / 3)
            });
        }
        lines.push(graphs.join("  "));
        frame.render_widget(
            Paragraph::new(lines.join("\n")).block(compact_block(
                rows[5],
                " DISKS [D mount] / GPUS [G device] ",
                PURPLE,
            )),
            rows[5],
        );
    }
    if rows[6].height > 0 && state.panels[Panel::Processes.index()] {
        let indices = state.process_indices();
        let selected = state.focused_position(&indices);
        let visible = usize::from(if rows[6].height < 3 {
            rows[6].height
        } else {
            rows[6].height - 2
        });
        let start = state
            .process_scroll
            .min(selected)
            .max(selected.saturating_sub(visible.saturating_sub(1)))
            .min(indices.len().saturating_sub(visible));
        let mut lines = Vec::with_capacity(visible + 1);
        for (position, &(process_index, depth)) in
            indices.iter().enumerate().skip(start).take(visible)
        {
            let process = &state.processes()[process_index];
            let indent = if state.tree {
                format!("{}↳ ", " ".repeat(depth.min(12) * 2))
            } else {
                String::new()
            };
            let marker = if position == selected { "▶" } else { " " };
            lines.push(Line::styled(
                format!(
                    "{marker} {:>6} {:>5.1}% {:>9} {}{}",
                    process.pid,
                    process.cpu_percent,
                    bytes(process.memory_bytes),
                    indent,
                    clipped(&process.name, width.saturating_sub(32))
                ),
                Style::default()
                    .fg(if position == selected {
                        theme_color
                    } else {
                        TEXT
                    })
                    .add_modifier(if position == selected {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
            ));
        }
        if indices.is_empty() {
            lines.push(Line::raw("No processes match the filter"));
        }
        let sort = match state.sort {
            ProcessSort::Cpu => "CPU",
            ProcessSort::Memory => "RAM",
            ProcessSort::Pid => "PID",
            ProcessSort::Name => "NAME",
        };
        let freshness = if status == Status::Online {
            if state.paused {
                "PAUSED SNAPSHOT"
            } else {
                "LIVE"
            }
        } else {
            "LAST SAMPLE (HISTORICAL)"
        };
        let title = format!(
            " PROCESSES {freshness} [{sort}] {}{}/{}  FILTER: {} ",
            if state.tree { "TREE " } else { "" },
            indices.len(),
            state.processes().len(),
            state.filter
        );
        frame.render_widget(
            Paragraph::new(lines).block(compact_block(rows[6], &title, theme_color)),
            rows[6],
        );
        if let Some(&(process_index, _)) = indices.get(selected) {
            let process = &state.processes()[process_index];
            let info = format!(
                "PID {}  PPID {}  threads {}  state {}  started {}  CPU {:.1}%  RAM {}{}",
                process.pid,
                process.parent_pid.map_or("-".into(), |v| v.to_string()),
                process.threads.map_or("-".into(), |v| v.to_string()),
                process.status.as_deref().unwrap_or("-"),
                process.start_time.map_or("-".into(), |v| v.to_string()),
                process.cpu_percent,
                bytes(process.memory_bytes),
                if state.local && index == 0 {
                    format!(
                        "  user {}  cmd {}",
                        process.user.as_deref().unwrap_or("-"),
                        process.command.as_deref().unwrap_or("-")
                    )
                } else {
                    String::new()
                }
            );
            // The selected process details are shown on the footer's first row.
            let summary = Rect::new(rows[7].x, rows[7].y, rows[7].width, 1);
            frame.render_widget(
                Paragraph::new(info).style(Style::default().fg(MUTED)),
                summary,
            );
        }
    }
    draw_detail_footer(frame, rows[7], state);
}

fn self_interface_valid(selected: usize, count: usize) -> bool {
    selected > 0 && selected <= count
}

fn draw_detail_footer(frame: &mut Frame<'_>, area: Rect, state: &Dashboard) {
    if area.height == 0 {
        return;
    }
    let help = match state.mode {
        InputMode::Confirm(signal) => format!(
            "CONFIRM signal {signal} to {:?}? y: send   any other key: cancel",
            state.selected_process
        ),
        InputMode::SignalInput(value) => format!(
            "SIGNAL {}  type 1..64, Enter to review, Esc to cancel",
            if value == 0 {
                String::new()
            } else {
                value.to_string()
            }
        ),
        InputMode::Filter => format!(
            "/{}  type name/PID; Enter/Esc finish; Backspace delete",
            state.filter
        ),
        InputMode::Options => format!(
            "OPTIONS 1-6 panels [CPU RAM NET DISK GPU PROC] p presets t theme({}) g graph({:?}) +/- sampling({}ms) Esc close",
            state.theme,
            state.graph,
            state.interval.as_millis()
        ),
        InputMode::Help | InputMode::ProcessDetail => "Esc close".into(),
        InputMode::Normal => format!(
            "Esc back  ? help  o options  j/k process{}  / filter  c/m/i/n sort  d details  q quit",
            if state.local && state.selected_host == Some(0) {
                "  s TERM K KILL S signal"
            } else {
                ""
            }
        ),
    };
    let footer = Rect::new(area.x, area.bottom().saturating_sub(1), area.width, 1);
    frame.render_widget(
        Paragraph::new(state.notice.as_deref().unwrap_or(&help))
            .style(Style::default().fg(if state.notice.is_some() { YELLOW } else { CYAN })),
        footer,
    );
}

fn account_columns(area: Rect, state: &Dashboard) -> usize {
    ((area.width as usize) / 38)
        .max(1)
        .min(state.accounts.len().max(1))
}

fn account_height(area: Rect, state: &Dashboard) -> u16 {
    if state.accounts.is_empty() {
        0
    } else if state.hosts.is_empty() {
        area.height.saturating_sub(2)
    } else {
        let rows = state.accounts.len().div_ceil(account_columns(area, state));
        (rows as u16 * 7 + 1).min(area.height.saturating_sub(5))
    }
}

fn body_area(area: Rect, state: &Dashboard) -> Rect {
    let accounts = account_height(area, state);
    Rect::new(
        area.x,
        area.y.saturating_add(1 + accounts),
        area.width,
        area.height.saturating_sub(2 + accounts),
    )
}

fn theme_color(color: Color, colors: &[Color; 7]) -> Color {
    if color == BACKGROUND {
        colors[0]
    } else if color == PANEL {
        colors[1]
    } else if color == BORDER {
        colors[2]
    } else if color == TEXT {
        colors[3]
    } else if color == MUTED {
        colors[4]
    } else if color == CYAN {
        colors[5]
    } else if color == PURPLE {
        colors[6]
    } else {
        color
    }
}

fn draw(frame: &mut Frame<'_>, state: &Dashboard, now: Instant) {
    draw_content(frame, state, now);
    let colors = match state.theme {
        1 => [
            Color::Rgb(7, 22, 18),
            Color::Rgb(16, 39, 32),
            Color::Rgb(55, 105, 80),
            Color::Rgb(226, 247, 232),
            Color::Rgb(138, 175, 151),
            Color::Rgb(111, 222, 153),
            Color::Rgb(157, 206, 114),
        ],
        2 => [
            Color::Rgb(31, 18, 21),
            Color::Rgb(47, 30, 32),
            Color::Rgb(118, 72, 79),
            Color::Rgb(255, 234, 222),
            Color::Rgb(193, 150, 147),
            Color::Rgb(255, 173, 126),
            Color::Rgb(234, 143, 173),
        ],
        _ => return,
    };
    for cell in &mut frame.buffer_mut().content {
        cell.fg = theme_color(cell.fg, &colors);
        cell.bg = theme_color(cell.bg, &colors);
    }
}

fn draw_content(frame: &mut Frame<'_>, state: &Dashboard, now: Instant) {
    let area = frame.area();
    if area.width == 0 || area.height == 0 {
        return;
    }
    if area.height < 3 {
        frame.render_widget(Paragraph::new("meshtop  q: quit"), area);
        return;
    }
    frame.render_widget(
        Block::default().style(Style::default().bg(BACKGROUND)),
        area,
    );
    if let Some(index) = state.selected_host {
        draw_host_diagnosis(frame, area, state, index, now);
        draw_options(frame, area, state);
        draw_information(frame, area, state);
        return;
    }
    let rows = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(account_height(area, state)),
        Constraint::Min(1),
        Constraint::Length(1),
    ])
    .split(area);
    let body = rows[2];
    let (columns, visible_rows) = grid_size(body, state.hosts.len());
    let total_rows = state.hosts.len().div_ceil(columns);
    let first_row = state
        .scroll_row
        .min(total_rows.saturating_sub(visible_rows));
    let start = first_row * columns;
    let end = ((first_row + visible_rows) * columns).min(state.hosts.len());
    let online = state
        .hosts
        .iter()
        .filter(|host| host.status(now) == Status::Online)
        .count();
    let page = if total_rows > visible_rows {
        format!("   {}–{} / {}", start + 1, end, state.hosts.len())
    } else {
        String::new()
    };
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(
                " ◢ MESHTOP ",
                Style::default().fg(CYAN).add_modifier(Modifier::BOLD),
            ),
            Span::styled("  SYSTEM MONITOR  ", Style::default().fg(MUTED)),
            Span::styled(
                format!("● {online}/{} hosts live", state.hosts.len()),
                Style::default().fg(if online == state.hosts.len() {
                    GREEN
                } else {
                    YELLOW
                }),
            ),
            Span::styled(page, Style::default().fg(MUTED)),
        ])),
        rows[0],
    );
    frame.render_widget(
        Paragraph::new(" q quit   Enter/1-9 inspect host   j/k rows   Tab/PgDn next   PgUp previous   o options"),
        rows[3],
    );
    if !state.accounts.is_empty() && rows[1].height >= 3 {
        let columns = account_columns(rows[1], state);
        let count_rows = state.accounts.len().div_ceil(columns);
        for (index, account) in state.accounts.iter().enumerate() {
            let column = index % columns;
            let row = index / columns;
            let x = rows[1].x + rows[1].width * column as u16 / columns as u16;
            let end = rows[1].x + rows[1].width * (column + 1) as u16 / columns as u16;
            let y = rows[1].y + rows[1].height * row as u16 / count_rows as u16;
            let bottom = rows[1].y + rows[1].height * (row + 1) as u16 / count_rows as u16;
            draw_account(frame, Rect::new(x, y, end - x, bottom - y), account, now);
        }
    }
    if state.hosts.is_empty() {
        if state.accounts.is_empty() {
            frame.render_widget(Paragraph::new("No hosts configured"), body);
        }
        draw_options(frame, area, state);
        draw_information(frame, area, state);
        return;
    }
    let card_width = (body.width - (columns as u16 - 1) * CARD_GAP) / columns as u16;
    let card_height = (body.height - (visible_rows as u16 - 1) * CARD_GAP) / visible_rows as u16;
    for (index, host) in state.hosts[start..end].iter().enumerate() {
        let row = index / columns;
        let column = index % columns;
        let x = body.x + column as u16 * card_width + column as u16 * CARD_GAP;
        let y = body.y + row as u16 * card_height + row as u16 * CARD_GAP;
        let width = if column + 1 == columns {
            body.width - column as u16 * card_width - column as u16 * CARD_GAP
        } else {
            card_width
        };
        let height = if row + 1 == visible_rows {
            body.height - row as u16 * card_height - row as u16 * CARD_GAP
        } else {
            card_height
        };
        draw_detail(frame, Rect::new(x, y, width, height), host, now);
    }
    draw_options(frame, area, state);
    draw_information(frame, area, state);
}

fn draw_account(frame: &mut Frame<'_>, area: Rect, account: &AccountState, now: Instant) {
    if area.width < 2 || area.height < 2 {
        return;
    }
    let status = account.status(now);
    let (label, color) = status_label(status);
    let title = Line::from(vec![
        Span::styled(
            format!(" {} ", account.provider.label()),
            Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!(" {label} "), Style::default().fg(color)),
    ]);
    let block = Block::default()
        .title(title)
        .border_type(BorderType::Rounded)
        .borders(Borders::ALL)
        .border_style(Style::default().fg(if status == Status::Online {
            BORDER
        } else {
            color
        }))
        .style(Style::default().bg(PANEL).fg(TEXT));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let age = account
        .last_update
        .map(|last| format!("{}s ago", now.duration_since(last).as_secs()))
        .unwrap_or_else(|| "never".to_owned());
    let context = match &account.report {
        Some(AccountReport::Subscription(report)) => format!("{} · {age}", report.source),
        _ if matches!(account.provider, Provider::ChatGpt | Provider::Claude) => {
            format!("Subscription · {age}")
        }
        _ => format!(
            "{} UTC · {age}",
            account
                .day
                .map_or_else(|| "not sampled".into(), |d| d.to_string())
        ),
    };
    let mut lines = vec![Line::styled(context, Style::default().fg(MUTED))];
    if let Some(error) = &account.error {
        lines.push(Line::styled(
            format!("Last poll failed: {error}"),
            Style::default().fg(RED),
        ));
    }
    match &account.report {
        Some(AccountReport::Api(usage)) => {
            lines.push(Line::from(format!(
                "Input {:>12}  Output {:>12}",
                usage.input_tokens, usage.output_tokens
            )));
            lines.push(Line::from(format!(
                "Cached input {:>12}",
                usage.cached_input_tokens
            )));
            if let Some(requests) = usage.requests {
                lines.push(Line::from(format!("Completions {:>12}", requests)));
            }
            if let Some(cost) = usage.cost_usd {
                lines.push(Line::styled(
                    format!("Reported cost  ${cost:.2} USD"),
                    Style::default().fg(GREEN),
                ));
            } else {
                lines.push(Line::styled(
                    format!(
                        "Cost unavailable: {}",
                        usage.cost_error.as_deref().unwrap_or("no report")
                    ),
                    Style::default().fg(YELLOW),
                ));
            }
        }
        Some(AccountReport::Subscription(report)) => {
            lines.push(Line::from(format!(
                "Plan: {}",
                report.plan.as_deref().unwrap_or("not reported")
            )));
            let available = usize::from(inner.height)
                .saturating_sub(lines.len() + usize::from(report.note.is_some()));
            let visible = if report.windows.len() > available {
                available.saturating_sub(1)
            } else {
                available
            };
            for window in report.windows.iter().take(visible) {
                // Keep every visible quota on one row in narrow terminals.
                let reset = if inner.width >= 56 {
                    window
                        .resets_at
                        .and_then(|seconds| chrono::DateTime::<Utc>::from_timestamp(seconds, 0))
                        .map(|time| format!(" · reset {}", time.format("%m-%d %H:%MZ")))
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                lines.push(Line::from(format!(
                    "{}: {:.1}% used{reset}",
                    window.name, window.used_percent
                )));
            }
            if report.windows.len() > visible && available > 0 {
                lines.push(Line::styled(
                    format!(
                        "+{} more quotas (watch --once)",
                        report.windows.len() - visible
                    ),
                    Style::default().fg(YELLOW),
                ));
            }
            if let Some(note) = &report.note {
                lines.push(Line::styled(note.as_str(), Style::default().fg(YELLOW)));
            }
        }
        None if account.error.is_none() => {
            lines.push(Line::styled(
                "Waiting for first report",
                Style::default().fg(MUTED),
            ));
        }
        None => {}
    }
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), inner);
}

fn grid_size(area: Rect, host_count: usize) -> (usize, usize) {
    let columns = ((usize::from(area.width) + usize::from(CARD_GAP))
        / usize::from(MIN_CARD_WIDTH + CARD_GAP))
    .max(1)
    .min(host_count.max(1));
    let visible_rows = ((usize::from(area.height) + usize::from(CARD_GAP))
        / usize::from(MIN_CARD_HEIGHT + CARD_GAP))
    .max(1)
    .min(host_count.div_ceil(columns).max(1));
    (columns, visible_rows)
}

fn status_label(status: Status) -> (&'static str, Color) {
    match status {
        Status::Waiting => ("WAIT", MUTED),
        Status::Online => ("ON", GREEN),
        Status::Partial => ("NO QUOTA", YELLOW),
        Status::Stale => ("STALE", YELLOW),
        Status::Offline => ("OFF", RED),
    }
}

fn draw_detail(frame: &mut Frame<'_>, area: Rect, host: &Host, now: Instant) {
    let status_kind = host.status(now);
    let (status, color) = status_label(status_kind);
    let title = Line::from(vec![
        Span::styled(
            format!(" {} ", host.label),
            Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(" {status} "),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!("  {} ", host.age(now)), Style::default().fg(MUTED)),
    ]);
    let block = Block::default()
        .title(title)
        .title_style(Style::default().fg(TEXT))
        .border_type(BorderType::Rounded)
        .borders(Borders::ALL)
        .border_style(Style::default().fg(if status_kind == Status::Online {
            BORDER
        } else {
            color
        }))
        .style(Style::default().bg(PANEL).fg(TEXT));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let Some(snapshot) = &host.snapshot else {
        frame.render_widget(
            Paragraph::new(host.error.as_deref().unwrap_or("Waiting for first sample"))
                .style(Style::default().fg(if host.error.is_some() { RED } else { MUTED }))
                .wrap(Wrap { trim: true }),
            inner,
        );
        return;
    };
    if inner.width < 50
        || inner.height
            < if snapshot.mesh.is_some() {
                28
            } else if host.error.is_some() {
                23
            } else {
                21
            }
    {
        draw_compact(frame, inner, host, snapshot);
    } else {
        draw_full(frame, inner, host, snapshot);
    }
}

fn draw_compact(frame: &mut Frame<'_>, area: Rect, host: &Host, snapshot: &Snapshot) {
    let gpu_rows = if snapshot.gpus.as_ref().is_some_and(|gpus| !gpus.is_empty()) {
        2
    } else {
        1
    };
    let headings = area.height >= 17 + gpu_rows + u16::from(host.error.is_some());
    let mut lines = Vec::with_capacity(20);
    if let Some(error) = &host.error {
        lines.push(Line::styled(
            format!("Last poll failed: {error}"),
            Style::default().fg(RED).add_modifier(Modifier::BOLD),
        ));
    }
    if headings {
        lines.push(hardware_heading(
            " ── CPU: ",
            snapshot.cpu_model.as_deref().unwrap_or("model unavailable"),
            area.width,
            CYAN,
        ));
    }
    lines.push(cpu_line(
        snapshot,
        8,
        false,
        (!headings).then_some(area.width),
    ));
    lines.push(Line::styled(
        core_line(snapshot, area.width),
        Style::default().fg(MUTED),
    ));
    if area.height >= 14 {
        lines.push(Line::from(vec![
            Span::styled("LOAD ", Style::default().fg(MUTED)),
            Span::styled(
                format!(
                    "{:.2}  {:.2}  {:.2}",
                    snapshot.load_average[0], snapshot.load_average[1], snapshot.load_average[2]
                ),
                Style::default().fg(TEXT),
            ),
        ]));
    }
    if headings {
        lines.push(Line::styled(" ── MEMORY", Style::default().fg(PURPLE)));
    }
    lines.push(usage_line(
        "RAM",
        snapshot.memory_used,
        snapshot.memory_total,
        6,
    ));
    lines.push(usage_line(
        "SWAP",
        snapshot.swap_used,
        snapshot.swap_total,
        6,
    ));
    if headings {
        if let Some(gpu) = snapshot.gpus.as_ref().and_then(|gpus| gpus.first()) {
            lines.push(hardware_heading(
                " ── GPU: ",
                &gpu.label,
                area.width,
                PURPLE,
            ));
        } else {
            lines.push(Line::styled(" ── GRAPHICS", Style::default().fg(PURPLE)));
        }
    }
    if let Some(gpu) = snapshot.gpus.as_ref().and_then(|gpus| gpus.first()) {
        lines.extend(gpu_lines(
            gpu,
            true,
            !headings,
            (!headings).then_some(area.width),
        ));
    } else {
        lines.push(gpu_unavailable(snapshot));
    }
    if headings {
        lines.push(Line::styled(" ── NETWORK", Style::default().fg(CYAN)));
    }
    lines.push(network_line(snapshot));
    lines.push(Line::styled(
        format!("UP   {}", uptime(snapshot.uptime_seconds)),
        Style::default().fg(MUTED),
    ));
    if let Some(mesh) = &snapshot.mesh {
        let remaining = usize::from(area.height).saturating_sub(lines.len());
        lines.extend(mesh_lines(mesh, area.width, remaining));
    }
    if headings && !snapshot.disks.is_empty() {
        lines.push(Line::styled(" ── FILESYSTEMS", Style::default().fg(PURPLE)));
    }
    for disk in snapshot.disks.iter().take(2) {
        lines.push(disk_line(disk, true));
    }
    if headings && !snapshot.processes.is_empty() {
        lines.push(Line::styled(" ── PROCESSES", Style::default().fg(CYAN)));
    }
    for process in host
        .top_processes
        .iter()
        .flatten()
        .take(if area.height < 14 + u16::from(host.error.is_some()) {
            1
        } else {
            2
        })
        .map(|index| &snapshot.processes[*index])
    {
        lines.push(process_line(process, true));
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
fn cpu_color(percent: f64) -> Color {
    if percent >= 90.0 {
        RED
    } else if percent >= 70.0 {
        YELLOW
    } else {
        CYAN
    }
}

fn usage_color(percent: f64) -> Color {
    if percent >= 90.0 {
        RED
    } else if percent >= 75.0 {
        YELLOW
    } else {
        GREEN
    }
}

fn meter(percent: f64, width: usize, color: Color) -> [Span<'static>; 2] {
    let bounded = if percent.is_finite() {
        percent.clamp(0.0, 100.0)
    } else {
        0.0
    };
    let filled = ((bounded * width as f64 / 100.0).round() as usize).min(width);
    [
        Span::styled(&FILLED[..filled * 3], Style::default().fg(color)),
        Span::styled(&EMPTY[..(width - filled) * 3], Style::default().fg(BORDER)),
    ]
}

fn cpu_line(
    snapshot: &Snapshot,
    width: usize,
    with_load: bool,
    compact_width: Option<u16>,
) -> Line<'static> {
    let [filled, empty] = meter(
        f64::from(snapshot.cpu_percent),
        width,
        cpu_color(f64::from(snapshot.cpu_percent)),
    );
    let percentage = format!("{:>5.1}% ", snapshot.cpu_percent);
    let label = if let Some(area_width) = compact_width {
        let model = snapshot.cpu_model.as_deref().unwrap_or("model unavailable");
        let available =
            usize::from(area_width).saturating_sub("CPU ".len() + percentage.len() + width + 1);
        Span::styled(
            format!("CPU {} ", clipped_model(model, available)),
            Style::default().fg(MUTED),
        )
    } else {
        Span::styled("CPU ", Style::default().fg(MUTED))
    };
    let mut spans = vec![
        label,
        Span::styled(
            percentage,
            Style::default()
                .fg(cpu_color(f64::from(snapshot.cpu_percent)))
                .add_modifier(Modifier::BOLD),
        ),
        filled,
        empty,
    ];
    if with_load {
        spans.push(Span::styled(
            format!(
                "   LOAD {:.1} / {:.1} / {:.1}",
                snapshot.load_average[0], snapshot.load_average[1], snapshot.load_average[2]
            ),
            Style::default().fg(MUTED),
        ));
    }
    Line::from(spans)
}

fn usage_line(label: &'static str, used: u64, total: u64, width: usize) -> Line<'static> {
    let percent = ratio(used, total);
    let [filled, empty] = meter(percent, width, usage_color(percent));
    let values = if width <= 6 {
        format!(" {} / {}", bytes(used), bytes(total))
    } else {
        format!(" {} / {}  {:.0}%", bytes(used), bytes(total), percent)
    };
    Line::from(vec![
        Span::styled(format!("{label:<5}"), Style::default().fg(MUTED)),
        filled,
        empty,
        Span::styled(values, Style::default().fg(TEXT)),
    ])
}

fn network_line(snapshot: &Snapshot) -> Line<'static> {
    Line::from(vec![
        Span::styled(
            format!("↓ {}/s", bytes(snapshot.rx_bytes_per_second)),
            Style::default().fg(CYAN),
        ),
        Span::styled("    ", Style::default().fg(MUTED)),
        Span::styled(
            format!("↑ {}/s", bytes(snapshot.tx_bytes_per_second)),
            Style::default().fg(PURPLE),
        ),
    ])
}

fn clipped(value: &str, chars: usize) -> &str {
    value
        .char_indices()
        .nth(chars)
        .map_or(value, |(end, _)| &value[..end])
}

fn clipped_model(model: &str, available: usize) -> Cow<'_, str> {
    let short = clipped(model, available);
    if short.len() < model.len() && available > 0 {
        Cow::Owned(format!("{}…", clipped(model, available - 1)))
    } else {
        Cow::Borrowed(short)
    }
}

fn hardware_heading(prefix: &str, model: &str, width: u16, color: Color) -> Line<'static> {
    let available = usize::from(width).saturating_sub(prefix.len());
    Line::styled(
        format!("{prefix}{}", clipped_model(model, available)),
        Style::default().fg(color),
    )
}

fn disk_line(disk: &DiskUsage, compact: bool) -> Line<'static> {
    let percent = ratio(disk.used, disk.total);
    let mount = if compact {
        let short = clipped(&disk.mount, 7);
        format!(
            "{}{} ",
            short,
            if short.len() < disk.mount.len() {
                "…"
            } else {
                ""
            }
        )
    } else {
        format!("{:<9} ", clipped(&disk.mount, 9))
    };
    let mut spans = vec![Span::styled(mount, Style::default().fg(TEXT))];
    if !compact {
        let [filled, empty] = meter(percent, 6, usage_color(percent));
        spans.push(filled);
        spans.push(empty);
    }
    let values = if compact {
        format!(
            "{:>3.0}%  {}/{}",
            percent,
            bytes(disk.used),
            bytes(disk.total)
        )
    } else {
        format!(
            " {:>3.0}%  {} / {}",
            percent,
            bytes(disk.used),
            bytes(disk.total)
        )
    };
    spans.push(Span::styled(
        values,
        Style::default().fg(usage_color(percent)),
    ));
    Line::from(spans)
}

fn process_line(process: &ProcessUsage, compact: bool) -> Line<'static> {
    let name_width = if compact { 10 } else { 18 };
    Line::from(vec![
        Span::styled(format!("{:>6} ", process.pid), Style::default().fg(MUTED)),
        Span::styled(
            format!("{:<name_width$} ", clipped(&process.name, name_width)),
            Style::default().fg(TEXT),
        ),
        Span::styled(
            format!("{:>5.1}% ", process.cpu_percent),
            Style::default().fg(cpu_color(f64::from(process.cpu_percent))),
        ),
        Span::styled(bytes(process.memory_bytes), Style::default().fg(PURPLE)),
    ])
}

fn gpu_unavailable(snapshot: &Snapshot) -> Line<'static> {
    Line::styled(
        if snapshot.gpus.is_some() {
            "GPU counters unavailable"
        } else {
            "GPU telemetry not reported"
        },
        Style::default().fg(MUTED),
    )
}

fn gpu_lines<'a>(
    gpu: &'a GpuUsage,
    compact: bool,
    show_label: bool,
    compact_width: Option<u16>,
) -> [Line<'a>; 2] {
    let percent_label = gpu
        .utilization_percent
        .map(|percent| format!("{percent:.0}% "));
    let busy_width = percent_label.as_ref().map_or(" busy n/a".len(), |label| {
        label.len() + if compact { 4 } else { 8 }
    });
    let model = match (show_label, compact_width) {
        (true, Some(area_width)) => clipped_model(
            &gpu.label,
            usize::from(area_width).saturating_sub(1 + busy_width),
        ),
        (true, None) => Cow::Borrowed(gpu.label.as_str()),
        (false, _) => Cow::Borrowed("GPU"),
    };
    let mut activity = vec![
        Span::styled(
            model,
            Style::default().fg(PURPLE).add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
    ];
    if let (Some(percent), Some(label)) = (gpu.utilization_percent, percent_label) {
        activity.push(Span::styled(
            label,
            Style::default().fg(cpu_color(f64::from(percent))),
        ));
        let [filled, empty] = meter(f64::from(percent), if compact { 4 } else { 8 }, PURPLE);
        activity.push(filled);
        activity.push(empty);
    } else {
        activity.push(Span::styled(" busy n/a", Style::default().fg(MUTED)));
    }
    if let Some(temp) = gpu.temperature_celsius {
        activity.push(Span::styled(
            format!("  {temp:.0}°C"),
            Style::default().fg(YELLOW),
        ));
    }
    if let Some(clock) = gpu.clock_mhz {
        activity.push(Span::styled(
            format!("  {clock}MHz"),
            Style::default().fg(MUTED),
        ));
    }
    let vram = if let (Some(used), Some(total)) = (gpu.memory_used, gpu.memory_total) {
        usage_line("VRAM", used, total, if compact { 6 } else { 10 })
    } else {
        Line::styled("VRAM unavailable", Style::default().fg(MUTED))
    };
    [Line::from(activity), vram]
}

fn section(title: &'static str) -> Block<'static> {
    Block::default()
        .title(title)
        .title_style(Style::default().fg(CYAN).add_modifier(Modifier::BOLD))
        .borders(Borders::TOP)
        .border_style(Style::default().fg(BORDER))
}

fn mesh_lines(mesh: &MeshStatus, width: u16, max_lines: usize) -> Vec<Line<'static>> {
    if max_lines == 0 {
        return Vec::new();
    }
    let Some(error) = mesh.error.as_deref() else {
        let state = mesh.daemon_state.as_deref().unwrap_or("unknown");
        let inflight = mesh
            .inflight
            .map_or_else(|| "?".to_owned(), |value| value.to_string());
        let mut rows = vec![Line::styled(
            format!(
                "MESH {state}  {inflight} local inflight  {} models",
                mesh.model_count
            ),
            Style::default().fg(CYAN),
        )];
        if mesh.model_count == 0 && max_lines > 1 {
            rows.push(Line::styled(
                "No models advertised",
                Style::default().fg(MUTED),
            ));
        } else if max_lines > 1 {
            let visible = mesh.models.len().min(max_lines - 1);
            let visible = if mesh.model_count > visible && visible > 1 {
                visible - 1
            } else {
                visible
            };
            rows.extend(
                mesh.models
                    .iter()
                    .take(visible)
                    .map(|model| mesh_model_line(model, width)),
            );
            if mesh.model_count > visible && rows.len() < max_lines {
                rows.push(Line::styled(
                    format!(
                        "+{} more (watch --once for inventory)",
                        mesh.model_count - visible
                    ),
                    Style::default().fg(MUTED),
                ));
            }
        }
        return rows;
    };
    vec![Line::styled(
        format!("MESH unavailable: {error}"),
        Style::default().fg(RED),
    )]
}

fn mesh_model_line(model: &MeshModel, width: u16) -> Line<'static> {
    let nodes = model
        .active_nodes
        .map_or_else(|| "?".to_owned(), |n| n.to_string());
    let total = model
        .node_count
        .map_or_else(|| "?".to_owned(), |n| n.to_string());
    let slots = model.local_slots_busy.zip(model.local_slots_total);
    let status = match model.state.as_deref() {
        Some(state @ ("warm" | "ready")) => (state, GREEN),
        Some(state @ ("cold" | "loading" | "degraded")) => (state, YELLOW),
        Some(state) => (state, MUTED),
        None => match model.active_nodes {
            Some(0) => ("0 active", YELLOW),
            Some(_) => ("active", GREEN),
            None => ("?", MUTED),
        },
    };
    let mut metrics = format!(" {nodes}/{total} nodes");
    if let Some((busy, total)) = slots {
        let _ = write!(metrics, " {busy}/{total} slots");
    }
    if let Some(demand) = model.active_demand
        && (slots.is_none() || width >= 55)
    {
        let _ = write!(metrics, " d:{demand}");
    }
    let mut detail = String::new();
    if width >= 72 {
        if let Some(requests) = model.request_count {
            let _ = write!(detail, " req:{requests}");
        }
        if let Some(tps) = model.tokens_per_second {
            let _ = write!(detail, " {tps:.1}t/s");
        }
        if let Some(queue) = model.queue_ms {
            let _ = write!(detail, " {queue:.0}ms q");
        }
    }
    if width >= 110
        && let Some(age) = model.last_active_secs_ago
    {
        let _ = write!(detail, " last:{age}s");
    }
    let max_name = usize::from(width)
        .saturating_sub(metrics.chars().count() + detail.len() + status.0.len() + 3);
    let parts = vec![
        Span::styled(format!("{} ", status.0), Style::default().fg(status.1)),
        Span::styled(
            clipped_model(&model.name, max_name).into_owned(),
            Style::default().fg(TEXT),
        ),
        Span::styled(metrics, Style::default().fg(MUTED)),
        Span::styled(detail, Style::default().fg(CYAN)),
    ];
    Line::from(parts)
}

fn draw_full(frame: &mut Frame<'_>, area: Rect, host: &Host, snapshot: &Snapshot) {
    let gpu_height = if snapshot.gpus.as_ref().is_some_and(|gpus| !gpus.is_empty()) {
        4
    } else {
        2
    };
    let mesh_height = snapshot
        .mesh
        .as_ref()
        .map_or(0, |mesh| (mesh.model_count.min(5) + 2).max(3) as u16);
    let sections = Layout::vertical([
        Constraint::Length(if host.error.is_some() { 2 } else { 0 }),
        Constraint::Length(6),
        Constraint::Length(3),
        Constraint::Length(gpu_height),
        Constraint::Length(3),
        Constraint::Length(4),
        Constraint::Length(mesh_height),
        Constraint::Min(1),
    ])
    .split(area);
    if let Some(error) = &host.error {
        frame.render_widget(
            Paragraph::new(format!("LAST POLL FAILED  {error}"))
                .style(Style::default().fg(RED))
                .wrap(Wrap { trim: true }),
            sections[0],
        );
    }
    let cpu = Layout::vertical([Constraint::Length(3), Constraint::Length(3)]).split(sections[1]);
    frame.render_widget(
        Paragraph::new(vec![
            Line::styled(
                format!(
                    "CPU  {}",
                    snapshot.cpu_model.as_deref().unwrap_or("model unavailable")
                ),
                Style::default().fg(CYAN).add_modifier(Modifier::BOLD),
            ),
            cpu_line(snapshot, 10, true, None),
            Line::styled(
                core_line(snapshot, cpu[0].width),
                Style::default().fg(MUTED),
            ),
        ]),
        cpu[0],
    );
    frame.render_widget(
        Sparkline::default()
            .block(section(" CPU HISTORY "))
            .data(&host.history)
            .max(100)
            .style(Style::default().fg(CYAN)),
        cpu[1],
    );
    frame.render_widget(
        Paragraph::new(vec![
            usage_line("RAM", snapshot.memory_used, snapshot.memory_total, 10),
            usage_line("SWAP", snapshot.swap_used, snapshot.swap_total, 10),
        ])
        .block(section(" MEMORY / SWAP ")),
        sections[2],
    );
    let graphics = if let Some(gpu) = snapshot.gpus.as_ref().and_then(|gpus| gpus.first()) {
        let [activity, vram] = gpu_lines(gpu, false, false, None);
        vec![
            Line::styled(gpu.label.as_str(), Style::default().fg(PURPLE)),
            activity,
            vram,
        ]
    } else {
        vec![gpu_unavailable(snapshot)]
    };
    frame.render_widget(
        Paragraph::new(graphics).block(section(" GRAPHICS ")),
        sections[3],
    );
    frame.render_widget(
        Paragraph::new(vec![
            network_line(snapshot),
            Line::styled(
                format!("UPTIME  {}", uptime(snapshot.uptime_seconds)),
                Style::default().fg(MUTED),
            ),
        ])
        .block(section(" NETWORK ")),
        sections[4],
    );
    let disks: Vec<_> = snapshot
        .disks
        .iter()
        .take(sections[5].height.saturating_sub(1) as usize)
        .map(|disk| disk_line(disk, false))
        .collect();
    frame.render_widget(
        Paragraph::new(disks).block(section(" FILESYSTEMS ")),
        sections[5],
    );
    if let Some(mesh) = &snapshot.mesh {
        frame.render_widget(
            Paragraph::new(mesh_lines(
                mesh,
                sections[6].width,
                usize::from(sections[6].height.saturating_sub(1)),
            ))
            .block(section(
                " MESH-LLM   MODEL / NODES / DEMAND   (ROUTING METRICS LOCAL) ",
            )),
            sections[6],
        );
    }
    let processes: Vec<_> = host
        .top_processes
        .iter()
        .flatten()
        .take(sections[7].height.saturating_sub(1) as usize)
        .map(|index| process_line(&snapshot.processes[*index], false))
        .collect();
    frame.render_widget(
        Paragraph::new(processes).block(section(" PROCESSES    PID / NAME / CPU / RAM ")),
        sections[7],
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
    use crate::model::{DiskUsage, GpuUsage, ProcessUsage};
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
            cpu_model: Some("AMD Ryzen 9 9950X".into()),
            cpu_temperature_celsius: None,
            cpu_frequency_mhz: None,
            battery: None,
            interfaces: Vec::new(),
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
            gpus: Some(vec![GpuUsage {
                label: "AMD Granite Ridge [Radeon Graphics]".into(),
                utilization_percent: Some(50.0),
                memory_used: Some(1),
                memory_total: Some(2),
                temperature_celsius: Some(65.0),
                clock_mhz: Some(2200),
            }]),
            processes: Vec::new(),
            mesh: None,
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
        desktop.cpu_model = Some("AMD Ryzen AI Max+ 395".into());
        if let Some(gpu) = desktop.gpus.as_mut().and_then(|gpus| gpus.first_mut()) {
            gpu.label =
                "AMD Strix Halo [Radeon Graphics / Radeon 8050S Graphics / Radeon 8060S Graphics]"
                    .into();
            gpu.utilization_percent = Some(87.0);
        }
        desktop.disks.push(DiskUsage {
            mount: "/home".into(),
            used: 1024,
            total: 2048,
            read_bytes_per_second: 0,
            write_bytes_per_second: 0,
            io_busy_percent: None,
        });
        desktop.disks.push(DiskUsage {
            mount: "/very-long-mount-path".into(),
            used: 536_870_912,
            total: 1_073_741_824,
            read_bytes_per_second: 0,
            write_bytes_per_second: 0,
            io_busy_percent: None,
        });
        desktop.processes.push(ProcessUsage {
            pid: 1234,
            name: "desktop-task".into(),
            cpu_percent: 12.0,
            memory_bytes: 4096,
            parent_pid: None,
            threads: None,
            user: None,
            command: None,
            status: None,
            start_time: None,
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
            let titles = view.lines().nth(1).unwrap();
            assert!(
                titles.contains("aspen3") && titles.contains("britton-desktop"),
                "{view}"
            );
            assert_eq!(titles.matches(" ON ").count(), 2, "{view}");
            assert!(view.contains("42.0%") && view.contains("84.0%"), "{view}");
            assert!(view.contains("AMD Ryzen 9 9950X"), "{view}");
            assert!(view.contains("AMD Ryzen AI Max+ 395"), "{view}");
            assert!(view.contains("AMD Granite Ridge"), "{view}");
            assert!(view.contains("AMD Strix Halo"), "{view}");
            assert!(view.contains("50%") && view.contains("87%"), "{view}");
            assert!(view.contains("VRAM") && view.contains("/home"), "{view}");
            if width == 80 {
                assert!(view.contains("512.0 MiB/1.0 GiB"), "{view}");
                assert!(view.contains("/very-") && view.contains("…"), "{view}");
            }
            assert!(view.contains("1234") && view.contains("desktop-"), "{view}");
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
        let titles = view.lines().nth(1).unwrap();
        assert!(
            titles.contains("aspen3") && titles.contains("britton-desktop"),
            "{view}"
        );
        assert!(
            titles.contains(" ON ") && titles.contains(" OFF "),
            "{view}"
        );
        assert!(view.contains("Last poll failed: unreachable"), "{view}");
        assert!(
            view.contains("84.0%") && view.contains("AMD Strix Halo"),
            "{view}"
        );
    }

    #[test]
    fn short_cards_keep_hardware_models_and_utilization_visible() {
        let now = Instant::now();
        let mut state = Dashboard::new(vec!["aspen3".into(), "britton-desktop".into()]);
        for index in 0..2 {
            let mut sample = snapshot();
            if index == 0 {
                let gpu = sample.gpus.as_mut().unwrap().first_mut().unwrap();
                gpu.label =
                    "AMD Strix Halo [Radeon Graphics / Radeon 8050S Graphics / Radeon 8060S Graphics]"
                        .into();
                gpu.utilization_percent = Some(0.0);
            } else {
                sample.cpu_model = Some("AMD Ryzen AI 9 HX 370 w/ Radeon 890M".into());
                sample.cpu_percent = 84.0;
            }
            state.update(
                Update {
                    host_index: index,
                    result: Ok(sample),
                },
                now,
            );
        }
        let view = screen(&state, now, 74, 38);
        assert!(
            view.lines()
                .any(|line| line.contains("AMD Ryzen 9 9950X") && line.contains("42.0%")),
            "{view}"
        );
        assert!(
            view.lines()
                .any(|line| line.contains("AMD Ryzen AI 9 HX 370 w/ Radeon 890M")
                    && line.contains("84.0%")),
            "{view}"
        );
        assert!(
            view.lines().any(|line| line.contains("AMD Strix Halo")
                && line.contains("0% ")
                && line.contains("░░░░")),
            "{view}"
        );
        assert!(view.contains("AMD Granite Ridge"), "{view}");
    }

    #[test]
    fn older_agent_without_cpu_model_has_an_explicit_unknown_label() {
        let mut old_wire_sample = serde_json::to_value(snapshot()).unwrap();
        old_wire_sample.as_object_mut().unwrap().remove("cpu_model");
        let legacy: Snapshot = serde_json::from_value(old_wire_sample).unwrap();
        let now = Instant::now();
        let mut state = Dashboard::new(vec!["older-agent".into()]);
        state.update(
            Update {
                host_index: 0,
                result: Ok(legacy),
            },
            now,
        );
        let view = screen(&state, now, 40, 24);
        assert!(view.contains("CPU: model unavailable"), "{view}");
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
            first.contains("first") && first.contains("second"),
            "{first}"
        );
        assert!(!first.contains("third"), "{first}");

        state.scroll(1, viewport);
        let next = screen(&state, now, 80, 24);
        assert!(next.contains("third") && next.contains("30.0%"), "{next}");
        assert!(!next.contains("first"), "{next}");

        state.scroll(-1, viewport);
        assert!(screen(&state, now, 80, 24).contains("first"));
        let narrow = Rect::new(0, 0, 40, 22);
        state.scroll(1, narrow);
        let next = screen(&state, now, 40, 24);
        assert!(next.contains("second"), "{next}");
        assert!(!next.contains("first"), "{next}");
    }
    #[test]
    fn missing_gpu_telemetry_is_distinct_from_a_reported_zero() {
        let now = Instant::now();
        let mut old = serde_json::to_value(snapshot()).unwrap();
        old.as_object_mut().unwrap().remove("gpus");
        let old: Snapshot = serde_json::from_value(old).unwrap();
        assert!(old.gpus.is_none());
        let mut state = Dashboard::new(vec!["old-agent".into()]);
        state.update(
            Update {
                host_index: 0,
                result: Ok(old),
            },
            now,
        );
        let view = screen(&state, now, 80, 24);
        assert!(view.contains("GPU telemetry not reported"), "{view}");

        let mut no_gpu = snapshot();
        no_gpu.gpus = Some(Vec::new());
        state.update(
            Update {
                host_index: 0,
                result: Ok(no_gpu),
            },
            now,
        );
        let view = screen(&state, now, 80, 24);
        assert!(view.contains("GPU counters unavailable"), "{view}");

        let mut idle = snapshot();
        idle.gpus.as_mut().unwrap()[0].utilization_percent = Some(0.0);
        state.update(
            Update {
                host_index: 0,
                result: Ok(idle),
            },
            now,
        );
        let view = screen(&state, now, 80, 24);
        assert!(
            view.contains("AMD Granite Ridge") && view.contains("GPU 0%"),
            "{view}"
        );
        assert!(
            !view.contains("unavailable") && !view.contains("not reported"),
            "{view}"
        );
    }
    #[test]
    fn mesh_model_load_and_query_failure_are_distinct_from_host_reachability() {
        let now = Instant::now();
        let mut sample = snapshot();
        sample.mesh = Some(MeshStatus {
            daemon_state: Some("ready_serving".into()),
            inflight: Some(2),
            model_count: 2,
            models: vec![
                MeshModel {
                    name: "qwen-local".into(),
                    state: Some("warm".into()),
                    active_nodes: Some(1),
                    node_count: Some(2),
                    active_demand: Some(3),
                    request_count: Some(9),
                    last_active_secs_ago: Some(12),
                    local_slots_busy: Some(2),
                    local_slots_total: Some(4),
                    queue_ms: Some(3.0),
                    tokens_per_second: Some(42.0),
                },
                MeshModel {
                    name: "llama-remote".into(),
                    state: Some("cold".into()),
                    active_nodes: Some(0),
                    node_count: Some(1),
                    active_demand: None,
                    request_count: None,
                    last_active_secs_ago: None,
                    local_slots_busy: None,
                    local_slots_total: None,
                    queue_ms: None,
                    tokens_per_second: None,
                },
            ],
            error: None,
        });
        let mut state = Dashboard::new(vec!["mesh-node".into()]);
        state.update(
            Update {
                host_index: 0,
                result: Ok(sample),
            },
            now,
        );
        let view = screen(&state, now, 90, 29);
        assert!(
            view.contains("MESH ready_serving") && view.contains("2 local inflight"),
            "{view}"
        );
        assert!(
            view.contains("warm qwen-local") && view.contains("1/2 nodes 2/4 slots d:3"),
            "{view}"
        );
        assert!(
            view.contains("cold llama-remote") && view.contains("0/1 nodes"),
            "{view}"
        );
        assert_eq!(state.hosts[0].status(now), Status::Online);

        let mut sample = snapshot();
        sample.mesh = Some(MeshStatus {
            daemon_state: None,
            inflight: None,
            model_count: 0,
            models: Vec::new(),
            error: Some("request failed for /api/models".into()),
        });
        state.update(
            Update {
                host_index: 0,
                result: Ok(sample),
            },
            now,
        );
        let view = screen(&state, now, 90, 29);
        assert!(view.contains("MESH unavailable: request failed"), "{view}");
        assert_eq!(state.hosts[0].status(now), Status::Online);
    }

    #[test]
    fn account_usage_keeps_last_report_with_error_and_marks_old_day_stale() {
        let now = Instant::now();
        let today = Utc::now().date_naive();
        let mut state = Dashboard::new(Vec::new());
        state.set_accounts(vec![Provider::OpenAi]);
        state.update_account(
            AccountUpdate {
                provider: Provider::OpenAi,
                day: Some(today),
                result: Ok(AccountReport::Api(AccountUsage {
                    input_tokens: 1200,
                    output_tokens: 300,
                    cached_input_tokens: 400,
                    requests: Some(7),
                    cost_usd: Some(1.23),
                    cost_error: None,
                })),
            },
            now,
        );
        let view = screen(&state, now, 80, 24);
        assert!(
            view.contains("OpenAI") && view.contains("1200") && view.contains("300"),
            "{view}"
        );
        assert!(view.contains("1.23") && view.contains("7"), "{view}");
        state.update_account(
            AccountUpdate {
                provider: Provider::OpenAi,
                day: Some(today),
                result: Err("HTTP 403 from usage".into()),
            },
            now,
        );
        let view = screen(&state, now, 80, 24);
        assert!(
            view.contains("Last poll failed") && view.contains("1200"),
            "{view}"
        );
        assert_eq!(state.accounts[0].status(now), Status::Offline);
        state.update_account(
            AccountUpdate {
                provider: Provider::OpenAi,
                day: Some(today.pred_opt().unwrap()),
                result: Ok(AccountReport::Api(AccountUsage {
                    input_tokens: 5,
                    output_tokens: 4,
                    cached_input_tokens: 0,
                    requests: Some(1),
                    cost_usd: None,
                    cost_error: Some("HTTP 503 from cost".into()),
                })),
            },
            now,
        );
        assert_eq!(state.accounts[0].status(now), Status::Stale);
        assert!(screen(&state, now, 80, 24).contains("Cost unavailable"));
    }

    #[test]
    fn subscription_windows_and_missing_quota_are_distinct_from_api_usage() {
        let now = Instant::now();
        let mut state = Dashboard::new(vec!["local".into()]);
        state.set_accounts(vec![Provider::ChatGpt, Provider::Claude]);
        state.update_account(
            AccountUpdate {
                provider: Provider::ChatGpt,
                day: None,
                result: Ok(AccountReport::Subscription(SubscriptionUsage {
                    plan: Some("plus".into()),
                    windows: vec![crate::subscription::QuotaWindow {
                        name: "Codex 5h".into(),
                        used_percent: 37.5,
                        resets_at: None,
                        window_minutes: Some(300),
                    }],
                    source: "Codex app-server".into(),
                    note: None,
                })),
            },
            now,
        );
        state.update_account(
            AccountUpdate {
                provider: Provider::Claude,
                day: None,
                result: Ok(AccountReport::Subscription(SubscriptionUsage {
                    plan: Some("Max".into()),
                    windows: vec![],
                    source: "Claude Code statusLine (local)".into(),
                    note: Some("Quota unavailable until first response".into()),
                })),
            },
            now,
        );
        let view = screen(&state, now, 100, 34);
        assert!(
            view.contains("ChatGPT / Codex") && view.contains("37.5% used"),
            "{view}"
        );
        assert!(
            view.contains("NO QUOTA") && view.contains("Quota unavailable"),
            "{view}"
        );
        assert!(!view.contains("Input "), "{view}");
        assert_eq!(state.accounts[1].status(now), Status::Partial);
        assert_eq!(
            state.accounts[0].status(now + Duration::from_secs(121)),
            Status::Stale
        );
    }
    #[test]
    fn multiple_subscription_accounts_and_mesh_fit_a_standard_terminal() {
        let now = Instant::now();
        let mut state = Dashboard::new(vec!["local".into()]);
        let mut local = snapshot();
        local.mesh = Some(MeshStatus {
            daemon_state: Some("serving".into()),
            inflight: Some(0),
            models: vec![],
            model_count: 7,
            error: None,
        });
        state.update(
            Update {
                host_index: 0,
                result: Ok(local),
            },
            now,
        );
        state.set_accounts(vec![Provider::ChatGpt, Provider::Claude]);
        for (provider, quotas) in [
            (Provider::ChatGpt, vec![12.0, 34.0]),
            (Provider::Claude, vec![45.0, 56.0, 67.0]),
        ] {
            let windows = quotas
                .into_iter()
                .enumerate()
                .map(|(index, used_percent)| crate::subscription::QuotaWindow {
                    name: format!("{}: 7d", index + 1),
                    used_percent,
                    resets_at: Some(1_900_000_000),
                    window_minutes: Some(10_080),
                })
                .collect();
            state.update_account(
                AccountUpdate {
                    provider,
                    day: None,
                    result: Ok(AccountReport::Subscription(SubscriptionUsage {
                        plan: (provider == Provider::ChatGpt).then(|| "Pro".into()),
                        windows,
                        source: "omp usage".into(),
                        note: None,
                    })),
                },
                now,
            );
        }
        let view = screen(&state, now, 80, 24);
        for percent in [
            "12.0% used",
            "34.0% used",
            "45.0% used",
            "56.0% used",
            "67.0% used",
        ] {
            assert!(view.contains(percent), "{percent} missing from {view}");
        }
        assert!(view.contains("MESH serving"), "{view}");
    }
    #[test]
    fn process_filter_tree_sort_and_paused_list_keep_telemetry_live() {
        let now = Instant::now();
        let mut state = Dashboard::new(vec!["local".into(), "remote".into()]);
        let mut sample = snapshot();
        for (pid, parent, name, cpu, ram) in [
            (10, None, "root", 2.0, 200),
            (11, Some(10), "child", 90.0, 100),
            (12, Some(11), "grandchild", 10.0, 300),
            (20, None, "other", 20.0, 400),
        ] {
            sample.processes.push(ProcessUsage {
                pid,
                parent_pid: parent,
                name: name.into(),
                cpu_percent: cpu,
                memory_bytes: ram,
                threads: None,
                user: None,
                command: None,
                status: None,
                start_time: Some(u64::from(pid)),
            });
        }
        state.update(
            Update {
                host_index: 0,
                result: Ok(sample.clone()),
            },
            now,
        );
        state.select_host(0);
        assert_eq!(
            state
                .process_indices()
                .iter()
                .map(|(i, _)| state.processes()[*i].pid)
                .collect::<Vec<_>>(),
            vec![11, 20, 12, 10]
        );
        state.sort = ProcessSort::Memory;
        assert_eq!(state.processes()[state.process_indices()[0].0].pid, 20);
        state.sort = ProcessSort::Pid;
        state.tree = true;
        assert_eq!(
            state
                .process_indices()
                .iter()
                .map(|(i, depth)| (state.processes()[*i].pid, *depth))
                .collect::<Vec<_>>(),
            vec![(10, 0), (11, 1), (12, 2), (20, 0)]
        );
        state.filter = "11".into();
        assert_eq!(state.processes()[state.process_indices()[0].0].pid, 11);
        state.filter.clear();
        state.toggle_pause();
        sample.processes.clear();
        sample.cpu_percent = 77.0;
        state.update(
            Update {
                host_index: 0,
                result: Ok(sample),
            },
            now,
        );
        assert_eq!(state.processes().len(), 4);
        assert_eq!(state.hosts[0].history.last(), Some(&77));
        state.toggle_pause();
        assert!(state.processes().is_empty());
    }

    #[test]
    fn remote_and_unverified_processes_cannot_enter_signal_confirmation() {
        let now = Instant::now();
        let mut state = Dashboard::new(vec!["local".into(), "remote".into()]);
        let mut sample = snapshot();
        sample.processes.push(ProcessUsage {
            pid: 123,
            parent_pid: None,
            name: "worker".into(),
            cpu_percent: 1.0,
            memory_bytes: 42,
            threads: None,
            user: None,
            command: None,
            status: None,
            start_time: Some(999),
        });
        state.update(
            Update {
                host_index: 0,
                result: Ok(sample.clone()),
            },
            now,
        );
        state.update(
            Update {
                host_index: 1,
                result: Ok(sample.clone()),
            },
            now,
        );
        state.select_host(1);
        state.selected_process = Some((123, Some(999)));
        state.request_signal(15, true);
        assert_eq!(state.mode, InputMode::Normal);
        state.select_host(0);
        state.selected_process = Some((123, Some(999)));
        state.request_signal(15, false);
        assert_eq!(state.mode, InputMode::Normal);
        state.request_signal(15, true);
        assert_eq!(state.mode, InputMode::Confirm(15));
        state.handle_key(
            KeyCode::Char('n'),
            Rect::new(0, 0, 80, 30),
            true,
            &watch::channel(Duration::from_secs(1)).0,
        );
        assert_eq!(state.mode, InputMode::Normal);
        let (rate, _watcher) = watch::channel(Duration::from_secs(1));
        state.handle_key(KeyCode::Char('S'), Rect::new(0, 0, 80, 30), true, &rate);
        assert_eq!(state.mode, InputMode::SignalInput(0));
        state.handle_key(KeyCode::Char('6'), Rect::new(0, 0, 80, 30), true, &rate);
        state.handle_key(KeyCode::Char('4'), Rect::new(0, 0, 80, 30), true, &rate);
        state.handle_key(KeyCode::Enter, Rect::new(0, 0, 80, 30), true, &rate);
        assert_eq!(state.mode, InputMode::Confirm(64));
        state.handle_key(KeyCode::Char('n'), Rect::new(0, 0, 80, 30), true, &rate);
        assert_eq!(state.mode, InputMode::Normal);
        state.selected_process = Some((123, Some(998)));
        state.request_signal(15, true);
        assert_eq!(state.mode, InputMode::Normal);
        state.select_host(1);
        state.selected_process = Some((123, Some(999)));
        state.handle_key(KeyCode::Char('S'), Rect::new(0, 0, 80, 30), true, &rate);
        assert_eq!(state.mode, InputMode::Normal);
    }

    #[test]
    fn selected_host_shows_stale_as_historical_and_fits_narrow_terminal() {
        let now = Instant::now();
        let mut state = Dashboard::new(vec!["local".into()]);
        state.update(
            Update {
                host_index: 0,
                result: Ok(snapshot()),
            },
            now,
        );
        state.select_host(0);
        let view = screen(&state, now + STALE_AFTER + Duration::from_secs(1), 80, 30);
        assert!(
            view.contains("STALE") && view.contains("historical"),
            "{view}"
        );
        let small = screen(&state, now, 40, 14);
        assert!(
            small.contains("OVERVIEW") && small.contains("CPU"),
            "{small}"
        );
        for iteration in 0..HISTORY_LEN + 3 {
            let mut sample = snapshot();
            sample.rx_bytes_per_second = iteration as u64;
            state.update(
                Update {
                    host_index: 0,
                    result: Ok(sample),
                },
                now,
            );
        }
        assert_eq!(state.hosts[0].rx_history.len(), HISTORY_LEN);
        assert_eq!(state.hosts[0].rx_history[0], 3);
    }
    #[test]
    fn per_device_histories_follow_selected_interface_mount_and_gpu() {
        let now = Instant::now();
        let mut state = Dashboard::new(vec!["local".into()]);
        let mut first = snapshot();
        first.interfaces = vec![
            crate::model::NetworkInterfaceUsage {
                name: "eth0".into(),
                rx_bytes_per_second: 10,
                tx_bytes_per_second: 11,
            },
            crate::model::NetworkInterfaceUsage {
                name: "eth1".into(),
                rx_bytes_per_second: 20,
                tx_bytes_per_second: 21,
            },
        ];
        first.disks = vec![DiskUsage {
            mount: "/".into(),
            used: 10,
            total: 100,
            read_bytes_per_second: 30,
            write_bytes_per_second: 40,
            io_busy_percent: Some(30.0),
        }];
        let mut second_gpu = first.gpus.as_ref().unwrap()[0].clone();
        second_gpu.label = "GPU B".into();
        second_gpu.utilization_percent = Some(70.0);
        first.gpus.as_mut().unwrap().push(second_gpu);
        state.update(
            Update {
                host_index: 0,
                result: Ok(first.clone()),
            },
            now,
        );
        let mut second = first;
        second.interfaces[1].rx_bytes_per_second = 40;
        second.disks[0].read_bytes_per_second = 60;
        second.gpus.as_mut().unwrap()[1].utilization_percent = Some(80.0);
        state.update(
            Update {
                host_index: 0,
                result: Ok(second),
            },
            now,
        );
        state.select_host(0);
        state.interface = 2;
        state.disk = 1;
        state.gpu = 1;
        let host = &state.hosts[0];
        assert_eq!(host.interfaces_history["eth1"].0, vec![20, 40]);
        assert_eq!(host.disks_history["/"].0, vec![30, 60]);
        assert_eq!(host.gpus_history[1].1, vec![70, 80]);
        let rendered = screen(&state, now, 120, 45);
        assert!(rendered.contains("eth1  RX 40 B/s"), "{rendered}");
        assert!(rendered.contains("R 60 B/s W 40 B/s"), "{rendered}");
        assert!(rendered.contains("GPU B  GPU 80%"), "{rendered}");
        state.graph = GraphStyle::Braille;
        assert_ne!(rendered, screen(&state, now, 120, 45));
        let mut unavailable = snapshot();
        let mut gpu = unavailable.gpus.as_ref().unwrap()[0].clone();
        gpu.label = "GPU B".into();
        gpu.utilization_percent = None;
        unavailable.gpus.as_mut().unwrap().push(gpu);
        state.update(
            Update {
                host_index: 0,
                result: Ok(unavailable),
            },
            now,
        );
        assert!(state.hosts[0].gpus_history[1].1.is_empty());
    }

    #[test]
    fn theme_switch_recolors_overview_background_and_cards() {
        let now = Instant::now();
        let mut state = Dashboard::new(vec!["local".into()]);
        state.update(
            Update {
                host_index: 0,
                result: Ok(snapshot()),
            },
            now,
        );
        let mut terminal = Terminal::new(TestBackend::new(100, 35)).unwrap();
        terminal.draw(|frame| draw(frame, &state, now)).unwrap();
        assert!(
            terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .any(|cell| cell.bg == BACKGROUND)
        );
        assert!(
            terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .any(|cell| cell.bg == PANEL)
        );

        state.theme = 1;
        terminal.draw(|frame| draw(frame, &state, now)).unwrap();
        let forest = terminal.backend().buffer();
        assert!(
            forest
                .content()
                .iter()
                .any(|cell| cell.bg == Color::Rgb(7, 22, 18))
        );
        assert!(
            forest
                .content()
                .iter()
                .any(|cell| cell.bg == Color::Rgb(16, 39, 32))
        );
        assert!(
            forest
                .content()
                .iter()
                .any(|cell| cell.fg == Color::Rgb(111, 222, 153))
        );
    }

    #[test]
    fn saved_options_are_read_by_a_new_dashboard() {
        let path = std::env::temp_dir().join(format!("meshtop-ui-{}.conf", std::process::id()));
        let mut before = Dashboard::new(vec!["local".into()]);
        before.panels = [true, false, true, true, false, true];
        before.theme = 2;
        before.graph = GraphStyle::Braille;
        before.interval = Duration::from_millis(1500);
        before.save_options_at(&path).unwrap();
        let mut after = Dashboard::new(vec!["local".into()]);
        after.load_options_at(&path);
        assert_eq!(after.panels, before.panels);
        assert_eq!(after.theme, before.theme);
        assert_eq!(after.graph, before.graph);
        assert_eq!(after.interval, before.interval);
        fs::remove_file(&path).unwrap();
    }
}
