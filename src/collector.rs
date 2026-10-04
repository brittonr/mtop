use std::time::Instant;

use anyhow::{Context, Result};
use sysinfo::{Disks, Networks, ProcessRefreshKind, ProcessesToUpdate, System};

use crate::model::{DiskUsage, ProcessUsage, Snapshot};

const MAX_HOST_BYTES: usize = 128;
const MAX_MOUNT_BYTES: usize = 160;
const MAX_PROCESS_NAME_BYTES: usize = 96;
const MAX_CORES: usize = 256;
const MAX_DISKS: usize = 32;
const MAX_PROCESSES: usize = 64;

/// Keep counters across requests: sysinfo's CPU and process percentages need two refreshes.
pub(crate) struct Collector {
    host: String,
    system: System,
    disks: Disks,
    networks: Networks,
    last_network_refresh: Option<Instant>,
}

impl Collector {
    pub(crate) fn new(host_name: Option<String>) -> Result<Self> {
        let host = host_name
            .or_else(System::host_name)
            .context("cannot determine host name")?;
        let host = sanitize_label(host, MAX_HOST_BYTES);
        let mut system = System::new();
        system.refresh_cpu_usage();
        system.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing()
                .with_cpu()
                .with_memory()
                .without_tasks(),
        );
        Ok(Self {
            host,
            system,
            disks: Disks::new_with_refreshed_list(),
            networks: Networks::new_with_refreshed_list(),
            last_network_refresh: None,
        })
    }

    pub(crate) fn sample(&mut self) -> Snapshot {
        self.system.refresh_cpu_usage();
        self.system.refresh_memory();
        self.system.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing()
                .with_cpu()
                .with_memory()
                .without_tasks(),
        );
        self.disks.refresh(true);
        self.networks.refresh(true);
        let now = Instant::now();
        let interval = self
            .last_network_refresh
            .replace(now)
            .map(|then| now.duration_since(then));
        let rx = self
            .networks
            .iter()
            .fold(0u64, |sum, (_, net)| sum.saturating_add(net.received()));
        let tx = self
            .networks
            .iter()
            .fold(0u64, |sum, (_, net)| sum.saturating_add(net.transmitted()));
        let (rx_bytes_per_second, tx_bytes_per_second) = match interval {
            Some(elapsed) => (
                bytes_per_second(rx, elapsed.as_secs_f64()),
                bytes_per_second(tx, elapsed.as_secs_f64()),
            ),
            None => (0, 0),
        };

        let mut disks: Vec<DiskUsage> = self
            .disks
            .iter()
            .filter(|disk| disk.total_space() > 0)
            .map(|disk| DiskUsage {
                mount: sanitize_label(
                    disk.mount_point().to_string_lossy().into_owned(),
                    MAX_MOUNT_BYTES,
                ),
                used: disk.total_space().saturating_sub(disk.available_space()),
                total: disk.total_space(),
            })
            .collect();
        disks.sort_unstable_by(|a, b| a.mount.cmp(&b.mount));
        disks.truncate(MAX_DISKS);

        // Keep just the best references: no per-process names or full process list allocated.
        let mut top = Vec::with_capacity(MAX_PROCESSES);
        for process in self.system.processes().values() {
            let score = (
                finite_percent(process.cpu_usage()),
                process.memory(),
                process.pid().as_u32(),
            );
            let position = top.partition_point(|candidate: &&sysinfo::Process| {
                let other = (
                    finite_percent(candidate.cpu_usage()),
                    candidate.memory(),
                    candidate.pid().as_u32(),
                );
                process_before(other, score)
            });
            if position < MAX_PROCESSES {
                top.insert(position, process);
                if top.len() > MAX_PROCESSES {
                    top.pop();
                }
            }
        }
        let processes = top
            .into_iter()
            .map(|process| ProcessUsage {
                pid: process.pid().as_u32(),
                name: sanitize_label(
                    process.name().to_string_lossy().into_owned(),
                    MAX_PROCESS_NAME_BYTES,
                ),
                cpu_percent: finite_percent(process.cpu_usage()),
                memory_bytes: process.memory(),
            })
            .collect();

        let load = System::load_average();
        Snapshot {
            host: self.host.clone(),
            uptime_seconds: System::uptime(),
            cpu_percent: finite_percent(self.system.global_cpu_usage()),
            cores_percent: self
                .system
                .cpus()
                .iter()
                .take(MAX_CORES)
                .map(|cpu| finite_percent(cpu.cpu_usage()))
                .collect(),
            load_average: [load.one, load.five, load.fifteen],
            memory_used: self.system.used_memory(),
            memory_total: self.system.total_memory(),
            swap_used: self.system.used_swap(),
            swap_total: self.system.total_swap(),
            rx_bytes_per_second,
            tx_bytes_per_second,
            disks,
            processes,
        }
    }
}

fn process_before(a: (f32, u64, u32), b: (f32, u64, u32)) -> bool {
    a.0 > b.0 || (a.0 == b.0 && (a.1 > b.1 || (a.1 == b.1 && a.2 < b.2)))
}

fn finite_percent(percent: f32) -> f32 {
    if percent.is_finite() {
        percent.max(0.0)
    } else {
        0.0
    }
}

fn sanitize_label(mut value: String, max_bytes: usize) -> String {
    let mut end = value.len().min(max_bytes);
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    value.truncate(end);
    value.retain(|character| !character.is_control());
    value
}

fn bytes_per_second(bytes: u64, seconds: f64) -> u64 {
    if seconds > 0.0 {
        (bytes as f64 / seconds) as u64
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn displayed_labels_are_bounded_and_cannot_emit_control_sequences() {
        assert_eq!(sanitize_label("aé🦀b".into(), 4), "aé");
        assert_eq!(sanitize_label("é".into(), 1), "");
        assert_eq!(sanitize_label("a\x1b[31m\nb".into(), 32), "a[31mb");
    }

    #[test]
    fn process_ranking_breaks_ties_by_memory_then_pid() {
        assert!(process_before((4.0, 8, 10), (4.0, 7, 1)));
        assert!(process_before((4.0, 8, 1), (4.0, 8, 2)));
        assert!(!process_before((3.0, 200, 1), (4.0, 1, 2)));
    }

    #[test]
    fn network_rate_needs_positive_interval() {
        assert_eq!(bytes_per_second(20, 2.0), 10);
        assert_eq!(bytes_per_second(20, 0.0), 0);
    }

    #[test]
    fn sampler_caps_each_wire_collection() {
        let mut sampler = Collector::new(Some("é".repeat(130))).unwrap();
        let first = sampler.sample();
        let second = sampler.sample();
        assert!(first.host.len() <= MAX_HOST_BYTES);
        assert_eq!(first.rx_bytes_per_second, 0);
        assert_eq!(first.tx_bytes_per_second, 0);
        for snapshot in [&first, &second] {
            assert!(snapshot.cores_percent.len() <= MAX_CORES);
            assert!(snapshot.disks.len() <= MAX_DISKS);
            assert!(snapshot.processes.len() <= MAX_PROCESSES);
            assert!(
                snapshot
                    .disks
                    .iter()
                    .all(|disk| disk.mount.len() <= MAX_MOUNT_BYTES)
            );
            assert!(
                snapshot
                    .processes
                    .iter()
                    .all(|proc| proc.name.len() <= MAX_PROCESS_NAME_BYTES)
            );
            assert!(
                snapshot
                    .disks
                    .windows(2)
                    .all(|pair| pair[0].mount <= pair[1].mount)
            );
            assert!(snapshot.processes.windows(2).all(|pair| process_before(
                (pair[0].cpu_percent, pair[0].memory_bytes, pair[0].pid),
                (pair[1].cpu_percent, pair[1].memory_bytes, pair[1].pid),
            )));
        }
    }
}
