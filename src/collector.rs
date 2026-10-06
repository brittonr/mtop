use std::{
    collections::HashSet,
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
    time::Instant,
};

use anyhow::{Context, Result};
use sysinfo::{Disks, Networks, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind, Users};

use crate::model::{
    BatteryUsage, DiskUsage, GpuUsage, NetworkInterfaceUsage, ProcessUsage, Snapshot,
};

const MAX_HOST_BYTES: usize = 128;
const MAX_HARDWARE_BYTES: usize = 96;
const MAX_MOUNT_BYTES: usize = 160;
const MAX_PROCESS_NAME_BYTES: usize = 96;
const MAX_PROCESS_COMMAND_BYTES: usize = 128;
const MAX_USER_BYTES: usize = 64;
const MAX_INTERFACE_BYTES: usize = 64;
const MAX_CORES: usize = 256;
const MAX_DISKS: usize = 32;
const MAX_INTERFACES: usize = 128;
const MAX_PROCESSES: usize = 1024;
const MAX_DRM_ENTRIES: usize = 128;
const MAX_GPUS: usize = 8;
const DRM_ROOT: &str = "/sys/class/drm";
const UDEV_DATA_ROOT: &str = "/run/udev/data";

struct GpuDevice {
    index: u16,
    label: String,
    busy: PathBuf,
    memory_used: PathBuf,
    memory_total: PathBuf,
    temperature: Option<PathBuf>,
    clock: Option<PathBuf>,
}

impl GpuDevice {
    fn sample(&self) -> GpuUsage {
        GpuUsage {
            label: self.label.clone(),
            utilization_percent: read_field(&self.busy, |value| value.parse::<u32>().ok())
                .filter(|percent| *percent <= 100)
                .map(|percent| percent as f32),
            memory_used: read_field(&self.memory_used, |value| value.parse().ok()),
            memory_total: read_field(&self.memory_total, |value| value.parse().ok())
                .filter(|total| *total > 0),
            temperature_celsius: self
                .temperature
                .as_ref()
                .and_then(|path| read_field(path, |value| value.parse::<i64>().ok()))
                .map(|millidegrees| millidegrees as f32 / 1_000.0)
                .filter(|degrees| (-50.0..=150.0).contains(degrees)),
            clock_mhz: self
                .clock
                .as_ref()
                .and_then(|path| read_field(path, |value| value.parse::<u64>().ok()))
                .and_then(|hertz| u32::try_from(hertz / 1_000_000).ok()),
        }
    }
}

#[derive(Clone, Copy)]
struct DiskCounters {
    read_bytes: u64,
    write_bytes: u64,
    busy_millis: u64,
}

fn parse_disk_stat(value: &str) -> Option<DiskCounters> {
    let mut numbers = value.split_whitespace();
    let read_bytes = numbers.nth(2)?.parse::<u64>().ok()?.saturating_mul(512);
    let write_bytes = numbers.nth(3)?.parse::<u64>().ok()?.saturating_mul(512);
    let busy_millis = numbers.nth(2)?.parse().ok()?;
    Some(DiskCounters {
        read_bytes,
        write_bytes,
        busy_millis,
    })
}

#[cfg(target_os = "linux")]
fn disk_counters(mount: &Path) -> Option<(u64, DiskCounters)> {
    use std::os::unix::fs::MetadataExt;
    let device = fs::metadata(mount).ok()?.dev();
    let path = format!(
        "/sys/dev/block/{}:{}/stat",
        libc::major(device),
        libc::minor(device)
    );
    let mut buffer = [0; 256];
    let count = File::open(path).ok()?.read(&mut buffer).ok()?;
    if count == buffer.len() {
        return None;
    }
    Some((
        device,
        parse_disk_stat(std::str::from_utf8(&buffer[..count]).ok()?)?,
    ))
}

#[cfg(not(target_os = "linux"))]
fn disk_counters(_mount: &Path) -> Option<(u64, DiskCounters)> {
    None
}

#[cfg(target_os = "linux")]
fn discover_cpu_temperature() -> Option<PathBuf> {
    let entries = fs::read_dir("/sys/class/hwmon").ok()?;
    let mut paths = Vec::new();
    for entry in entries.take(128).flatten() {
        let path = entry.path();
        let is_cpu = read_field(&path.join("name"), |name| {
            Some(matches!(
                name,
                "k10temp" | "coretemp" | "zenpower" | "cpu_thermal" | "peci_cputemp"
            ))
        }) == Some(true);
        if is_cpu {
            paths.push(path.join("temp1_input"));
        }
    }
    paths.sort_unstable();
    paths
        .into_iter()
        .find(|path| cpu_temperature(path).is_some())
}

#[cfg(not(target_os = "linux"))]
fn discover_cpu_temperature() -> Option<PathBuf> {
    None
}

fn cpu_temperature(path: &Path) -> Option<f32> {
    read_field(path, |value| value.parse::<i64>().ok())
        .map(|millidegrees| millidegrees as f32 / 1000.0)
        .filter(|degrees| (-50.0..=150.0).contains(degrees))
}

#[cfg(target_os = "linux")]
fn discover_battery() -> Option<PathBuf> {
    let mut batteries = Vec::new();
    for entry in fs::read_dir("/sys/class/power_supply")
        .ok()?
        .take(64)
        .flatten()
    {
        let path = entry.path();
        if read_field(&path.join("type"), |kind| Some(kind == "Battery")) == Some(true) {
            batteries.push(path);
        }
    }
    batteries.sort_unstable();
    batteries.into_iter().next()
}

#[cfg(not(target_os = "linux"))]
fn discover_battery() -> Option<PathBuf> {
    None
}

fn sample_battery(path: &Path) -> Option<BatteryUsage> {
    let percent = read_field(&path.join("capacity"), |value| value.parse::<f32>().ok())
        .or_else(|| {
            let now = read_field(&path.join("energy_now"), |value| value.parse::<f32>().ok())
                .or_else(|| read_field(&path.join("charge_now"), |value| value.parse().ok()))?;
            let full = read_field(&path.join("energy_full"), |value| value.parse::<f32>().ok())
                .or_else(|| read_field(&path.join("charge_full"), |value| value.parse().ok()))?;
            (full > 0.0).then_some(now / full * 100.0)
        })?
        .clamp(0.0, 100.0);
    if !percent.is_finite() {
        return None;
    }
    let status = read_field(&path.join("status"), |status| {
        Some(sanitize_label(status.to_owned(), 32))
    })
    .unwrap_or_else(|| "Unknown".to_owned());
    let power_watts = read_field(&path.join("power_now"), |value| value.parse::<u64>().ok())
        .map(|microwatts| microwatts as f32 / 1_000_000.0)
        .or_else(|| {
            let microamps =
                read_field(&path.join("current_now"), |value| value.parse::<u64>().ok())?;
            let microvolts =
                read_field(&path.join("voltage_now"), |value| value.parse::<u64>().ok())?;
            Some(microamps as f64 * microvolts as f64 / 1_000_000_000_000.0)
                .map(|watts| watts as f32)
        });
    Some(BatteryUsage {
        percent,
        status,
        power_watts,
    })
}

#[cfg(target_os = "linux")]
fn process_threads(pid: u32) -> Option<u32> {
    let mut bytes = Vec::with_capacity(4096);
    File::open(format!("/proc/{pid}/status"))
        .ok()?
        .take(4096)
        .read_to_end(&mut bytes)
        .ok()?;
    String::from_utf8_lossy(&bytes)
        .lines()
        .find_map(|line| line.strip_prefix("Threads:"))
        .and_then(|threads| threads.trim().parse().ok())
}

#[cfg(not(target_os = "linux"))]
fn process_threads(_pid: u32) -> Option<u32> {
    None
}

#[cfg(target_os = "linux")]
fn process_command(pid: u32) -> Option<String> {
    let mut bytes = Vec::with_capacity(MAX_PROCESS_COMMAND_BYTES);
    File::open(format!("/proc/{pid}/cmdline"))
        .ok()?
        .take((MAX_PROCESS_COMMAND_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.is_empty() {
        return None;
    }
    bytes.truncate(MAX_PROCESS_COMMAND_BYTES);
    for byte in &mut bytes {
        if *byte == 0 {
            *byte = b' ';
        }
    }
    let value = sanitize_label(
        String::from_utf8_lossy(&bytes).into_owned(),
        MAX_PROCESS_COMMAND_BYTES,
    );
    (!value.trim().is_empty()).then_some(value)
}

#[cfg(not(target_os = "linux"))]
fn process_command(_pid: u32) -> Option<String> {
    None
}
fn read_field<T>(path: &Path, parse: impl FnOnce(&str) -> Option<T>) -> Option<T> {
    let mut buffer = [0; 64];
    let count = File::open(path).ok()?.read(&mut buffer).ok()?;
    parse(std::str::from_utf8(&buffer[..count]).ok()?.trim())
}

fn gpu_model(device: &Path, udev_root: &Path) -> Option<String> {
    let canonical = fs::canonicalize(device).ok()?;
    let slot = canonical.file_name()?.to_str()?;
    if slot.len() > 16
        || !slot.contains(':')
        || !slot
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || matches!(byte, b':' | b'.'))
    {
        return None;
    }
    let mut data = String::new();
    File::open(udev_root.join(format!("+pci:{slot}")))
        .ok()?
        .take(4097)
        .read_to_string(&mut data)
        .ok()?;
    if data.len() > 4096 {
        return None;
    }
    data.lines()
        .find_map(|line| line.strip_prefix("E:ID_MODEL_FROM_DATABASE="))
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .map(|model| sanitize_label(format!("AMD {model}"), MAX_HARDWARE_BYTES))
}

fn discover_gpus(root: &Path, udev_root: &Path) -> Option<Vec<GpuDevice>> {
    let mut devices = Vec::new();
    for entry in fs::read_dir(root).ok()?.take(MAX_DRM_ENTRIES).flatten() {
        let name = entry.file_name();
        let Some(index) = name
            .to_str()
            .and_then(|name| name.strip_prefix("card"))
            .and_then(|digits| digits.parse::<u16>().ok())
        else {
            continue;
        };
        let device = entry.path().join("device");
        if read_field(&device.join("vendor"), |vendor| Some(vendor == "0x1002")) != Some(true) {
            continue;
        }
        let hwmon = fs::read_dir(device.join("hwmon")).ok().and_then(|entries| {
            entries
                .take(16)
                .flatten()
                .filter(|entry| {
                    let name = entry.file_name();
                    name.to_str().is_some_and(|name| {
                        name.strip_prefix("hwmon")
                            .is_some_and(|digits| digits.parse::<u16>().is_ok())
                    })
                })
                .map(|entry| entry.path())
                .min()
        });
        devices.push(GpuDevice {
            index,
            label: gpu_model(&device, udev_root).unwrap_or_else(|| {
                read_field(&device.join("device"), |id| {
                    u16::from_str_radix(id.trim_start_matches("0x"), 16).ok()
                })
                .map_or_else(
                    || format!("AMD GPU (card{index}; model unavailable)"),
                    |id| format!("AMD PCI 1002:{id:04X} (card{index})"),
                )
            }),
            busy: device.join("gpu_busy_percent"),
            memory_used: device.join("mem_info_vram_used"),
            memory_total: device.join("mem_info_vram_total"),
            temperature: hwmon.as_ref().map(|path| path.join("temp1_input")),
            clock: hwmon.map(|path| path.join("freq1_input")),
        });
    }
    devices.sort_unstable_by_key(|device| device.index);
    devices.truncate(MAX_GPUS);
    Some(devices)
}

/// Keep counters across requests: sysinfo's CPU and process percentages need two refreshes.
pub(crate) struct Collector {
    host: String,
    cpu_model: Option<String>,
    system: System,
    disks: Disks,
    networks: Networks,
    users: Option<Users>,
    gpu_devices: Option<Vec<GpuDevice>>,
    extra_gpus: crate::gpu_backends::ExtraGpus,
    cpu_temperature: Option<PathBuf>,
    battery_path: Option<PathBuf>,
    disk_counters: Vec<(PathBuf, u64, DiskCounters)>,
    last_network_refresh: Option<Instant>,
}

fn process_refresh(private_details: bool) -> ProcessRefreshKind {
    let kind = ProcessRefreshKind::nothing()
        .with_cpu()
        .with_memory()
        .without_tasks();
    if private_details {
        kind.with_user(UpdateKind::OnlyIfNotSet)
    } else {
        kind
    }
}

impl Collector {
    pub(crate) fn new(host_name: Option<String>, private_details: bool) -> Result<Self> {
        let host = host_name
            .or_else(System::host_name)
            .context("cannot determine host name")?;
        let host = sanitize_label(host, MAX_HOST_BYTES);
        let mut system = System::new();
        system.refresh_cpu_usage();
        let cpu_model = system
            .cpus()
            .first()
            .map(|cpu| sanitize_label(cpu.brand().trim().to_owned(), MAX_HARDWARE_BYTES))
            .filter(|model| !model.is_empty());
        system.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            process_refresh(private_details),
        );
        Ok(Self {
            host,
            cpu_model,
            system,
            disks: Disks::new_with_refreshed_list(),
            networks: Networks::new_with_refreshed_list(),
            users: private_details.then(Users::new_with_refreshed_list),
            gpu_devices: discover_gpus(Path::new(DRM_ROOT), Path::new(UDEV_DATA_ROOT)),
            extra_gpus: crate::gpu_backends::ExtraGpus::discover(),
            cpu_temperature: discover_cpu_temperature(),
            battery_path: discover_battery(),
            disk_counters: Vec::new(),
            last_network_refresh: None,
        })
    }

    pub(crate) fn sample(&mut self) -> Snapshot {
        self.system.refresh_cpu_usage();
        self.system.refresh_memory();
        self.system.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            process_refresh(self.users.is_some()),
        );
        self.disks.refresh(true);
        self.networks.refresh(true);
        let now = Instant::now();
        let interval = self
            .last_network_refresh
            .replace(now)
            .map(|then| now.duration_since(then));
        let mut rx = 0u64;
        let mut tx = 0u64;
        let mut interfaces: Vec<_> = self
            .networks
            .iter()
            .map(|(name, net)| {
                rx = rx.saturating_add(net.received());
                tx = tx.saturating_add(net.transmitted());
                NetworkInterfaceUsage {
                    name: sanitize_label(name.clone(), MAX_INTERFACE_BYTES),
                    rx_bytes_per_second: interval.map_or(0, |elapsed| {
                        bytes_per_second(net.received(), elapsed.as_secs_f64())
                    }),
                    tx_bytes_per_second: interval.map_or(0, |elapsed| {
                        bytes_per_second(net.transmitted(), elapsed.as_secs_f64())
                    }),
                }
            })
            .collect();
        interfaces.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        interfaces.truncate(MAX_INTERFACES);
        let (rx_bytes_per_second, tx_bytes_per_second) = match interval {
            Some(elapsed) => (
                bytes_per_second(rx, elapsed.as_secs_f64()),
                bytes_per_second(tx, elapsed.as_secs_f64()),
            ),
            None => (0, 0),
        };

        let mut mounted: Vec<_> = self
            .disks
            .iter()
            .filter(|disk| disk.total_space() > 0)
            .collect();
        mounted.sort_unstable_by(|a, b| a.mount_point().cmp(b.mount_point()));
        mounted.truncate(MAX_DISKS);
        let mut next_counters = Vec::with_capacity(mounted.len());
        let disks = mounted
            .into_iter()
            .map(|disk| {
                let mount_path = disk.mount_point();
                let current = disk_counters(mount_path);
                let previous = current.and_then(|(device, _)| {
                    self.disk_counters
                        .iter()
                        .find(|(path, prior_device, _)| {
                            path == mount_path && *prior_device == device
                        })
                        .map(|(_, _, counters)| *counters)
                });
                let seconds = interval.map(|elapsed| elapsed.as_secs_f64());
                let (read_bytes_per_second, write_bytes_per_second, io_busy_percent) =
                    match (current, previous, seconds) {
                        (Some((_, current)), Some(previous), Some(seconds))
                            if seconds > 0.0
                                && current.read_bytes >= previous.read_bytes
                                && current.write_bytes >= previous.write_bytes
                                && current.busy_millis >= previous.busy_millis =>
                        {
                            (
                                bytes_per_second(current.read_bytes - previous.read_bytes, seconds),
                                bytes_per_second(
                                    current.write_bytes - previous.write_bytes,
                                    seconds,
                                ),
                                Some(
                                    (((current.busy_millis - previous.busy_millis) as f64
                                        / (seconds * 10.0))
                                        as f32)
                                        .clamp(0.0, 100.0),
                                ),
                            )
                        }
                        _ => (0, 0, None),
                    };
                if let Some((device, counters)) = current {
                    next_counters.push((mount_path.to_path_buf(), device, counters));
                }
                DiskUsage {
                    mount: sanitize_label(
                        mount_path.to_string_lossy().into_owned(),
                        MAX_MOUNT_BYTES,
                    ),
                    used: disk.total_space().saturating_sub(disk.available_space()),
                    total: disk.total_space(),
                    read_bytes_per_second,
                    write_bytes_per_second,
                    io_busy_percent,
                }
            })
            .collect();
        self.disk_counters = next_counters;

        // Small hosts include every process. On large hosts, keep CPU-heavy,
        // memory-heavy, and low-PID processes within the bounded wire sample.
        let mut candidates: Vec<_> = self.system.processes().values().collect();
        let cpu_first = |a: &&sysinfo::Process, b: &&sysinfo::Process| {
            let a = (finite_percent(a.cpu_usage()), a.memory(), a.pid().as_u32());
            let b = (finite_percent(b.cpu_usage()), b.memory(), b.pid().as_u32());
            if process_before(a, b) {
                std::cmp::Ordering::Less
            } else if process_before(b, a) {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Equal
            }
        };
        if candidates.len() > MAX_PROCESSES {
            candidates.sort_unstable_by(cpu_first);
            let mut selected: Vec<_> = candidates
                .iter()
                .take(MAX_PROCESSES * 3 / 8)
                .copied()
                .collect();
            let mut seen: HashSet<_> = selected.iter().map(|process| process.pid()).collect();
            candidates.sort_unstable_by(|a, b| {
                b.memory()
                    .cmp(&a.memory())
                    .then_with(|| a.pid().as_u32().cmp(&b.pid().as_u32()))
            });
            for process in &candidates {
                if selected.len() >= MAX_PROCESSES * 3 / 4 {
                    break;
                }
                if seen.insert(process.pid()) {
                    selected.push(*process);
                }
            }
            if selected.len() < MAX_PROCESSES {
                candidates.sort_unstable_by_key(|process| process.pid().as_u32());
                for process in &candidates {
                    if selected.len() >= MAX_PROCESSES {
                        break;
                    }
                    if seen.insert(process.pid()) {
                        selected.push(*process);
                    }
                }
            }
            candidates = selected;
        }
        candidates.sort_unstable_by(cpu_first);
        let processes = candidates
            .into_iter()
            .map(|process| {
                let pid = process.pid().as_u32();
                ProcessUsage {
                    pid,
                    name: sanitize_label(
                        process.name().to_string_lossy().into_owned(),
                        MAX_PROCESS_NAME_BYTES,
                    ),
                    cpu_percent: finite_percent(process.cpu_usage()),
                    memory_bytes: process.memory(),
                    parent_pid: process.parent().map(|parent| parent.as_u32()),
                    threads: process_threads(pid),
                    user: self.users.as_ref().and_then(|users| {
                        process.user_id().and_then(|uid| {
                            users
                                .iter()
                                .find(|user| user.id() == uid)
                                .map(|user| sanitize_label(user.name().to_owned(), MAX_USER_BYTES))
                        })
                    }),
                    command: self.users.as_ref().and_then(|_| process_command(pid)),
                    status: Some(sanitize_label(process.status().to_string(), 32)),
                    start_time: (process.start_time() > 0).then_some(process.start_time()),
                }
            })
            .collect();

        let load = System::load_average();
        Snapshot {
            host: self.host.clone(),
            cpu_model: self.cpu_model.clone(),
            cpu_temperature_celsius: self.cpu_temperature.as_deref().and_then(cpu_temperature),
            cpu_frequency_mhz: read_field(
                Path::new("/sys/devices/system/cpu/cpu0/cpufreq/scaling_cur_freq"),
                |value| value.parse::<u32>().ok().map(|khz| khz / 1000),
            )
            .filter(|mhz| *mhz > 0)
            .or_else(|| {
                read_field(
                    Path::new("/sys/devices/system/cpu/cpu0/cpufreq/cpuinfo_cur_freq"),
                    |value| value.parse::<u32>().ok().map(|khz| khz / 1000),
                )
                .filter(|mhz| *mhz > 0)
            })
            .or_else(|| {
                self.system
                    .cpus()
                    .first()
                    .and_then(|cpu| u32::try_from(cpu.frequency()).ok())
                    .filter(|mhz| *mhz > 0)
            }),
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
            battery: self.battery_path.as_deref().and_then(sample_battery),
            interfaces,
            disks,
            gpus: {
                let mut gpus: Vec<_> = self
                    .gpu_devices
                    .as_ref()
                    .into_iter()
                    .flat_map(|devices| devices.iter().map(GpuDevice::sample))
                    .collect();
                gpus.extend(self.extra_gpus.sample());
                gpus.truncate(MAX_GPUS);
                Some(gpus)
            },
            mesh: None,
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
    fn disk_stat_sectors_and_busy_millis_use_the_correct_fields() {
        let sample = parse_disk_stat("2 4 10 30 5 8 20 40 1 50 60").unwrap();
        assert_eq!(sample.read_bytes, 5120);
        assert_eq!(sample.write_bytes, 10240);
        assert_eq!(sample.busy_millis, 50);
        assert!(parse_disk_stat("2 4 10 30 5 8 20").is_none());
        assert!(parse_disk_stat("2 4 bogus 30 5 8 20 40 1 50").is_none());
    }

    #[test]
    fn battery_sample_preserves_missing_power_and_rejects_bad_capacity() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::write(root.join("status"), "Discharging\n").unwrap();
        fs::write(root.join("energy_now"), "2500\n").unwrap();
        fs::write(root.join("energy_full"), "10000\n").unwrap();
        let battery = sample_battery(root).unwrap();
        assert_eq!(battery.percent, 25.0);
        assert_eq!(battery.status, "Discharging");
        assert_eq!(battery.power_watts, None);
        fs::write(root.join("power_now"), "3000000\n").unwrap();
        assert_eq!(sample_battery(root).unwrap().power_watts, Some(3.0));
        fs::write(root.join("energy_full"), "0\n").unwrap();
        assert!(sample_battery(root).is_none());
    }

    #[test]
    fn sampler_caps_each_wire_collection() {
        let mut sampler = Collector::new(Some("é".repeat(130)), true).unwrap();
        let first = sampler.sample();
        let second = sampler.sample();
        assert!(first.host.len() <= MAX_HOST_BYTES);
        assert!(
            first
                .cpu_model
                .as_ref()
                .is_none_or(|model| model.len() <= MAX_HARDWARE_BYTES)
        );
        assert_eq!(first.rx_bytes_per_second, 0);
        assert_eq!(first.tx_bytes_per_second, 0);
        for snapshot in [&first, &second] {
            assert!(snapshot.cores_percent.len() <= MAX_CORES);
            assert!(snapshot.disks.len() <= MAX_DISKS);
            assert!(snapshot.interfaces.len() <= MAX_INTERFACES);
            assert!(
                snapshot
                    .interfaces
                    .iter()
                    .all(|interface| interface.name.len() <= MAX_INTERFACE_BYTES)
            );
            assert!(snapshot.processes.len() <= MAX_PROCESSES);
            assert!(
                snapshot
                    .gpus
                    .as_ref()
                    .is_none_or(|gpus| gpus.len() <= MAX_GPUS)
            );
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
            assert!(snapshot.processes.iter().all(|proc| {
                proc.command
                    .as_ref()
                    .is_none_or(|command| command.len() <= MAX_PROCESS_COMMAND_BYTES)
                    && proc
                        .user
                        .as_ref()
                        .is_none_or(|user| user.len() <= MAX_USER_BYTES)
            }));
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

    #[test]
    fn older_snapshot_json_defaults_all_new_nested_telemetry() {
        let old = serde_json::json!({
            "host": "old-agent", "uptime_seconds": 10, "cpu_percent": 1.0,
            "cores_percent": [], "load_average": [0.0, 0.0, 0.0],
            "memory_used": 1, "memory_total": 2, "swap_used": 0, "swap_total": 0,
            "rx_bytes_per_second": 0, "tx_bytes_per_second": 0,
            "disks": [{"mount": "/", "used": 1, "total": 2}],
            "processes": [{"pid": 1, "name": "init", "cpu_percent": 0.0, "memory_bytes": 1}]
        });
        let snapshot: Snapshot = serde_json::from_value(old).unwrap();
        assert!(snapshot.cpu_frequency_mhz.is_none());
        assert!(snapshot.cpu_temperature_celsius.is_none());
        assert!(snapshot.battery.is_none());
        assert!(snapshot.interfaces.is_empty());
        assert_eq!(snapshot.disks[0].read_bytes_per_second, 0);
        assert!(snapshot.disks[0].io_busy_percent.is_none());
        assert!(snapshot.processes[0].parent_pid.is_none());
        assert!(snapshot.processes[0].command.is_none());
    }
    #[test]
    fn amdgpu_sysfs_sample_distinguishes_missing_from_zero_and_ignores_other_devices() {
        let root = tempfile::tempdir().unwrap();
        let drm = root.path();
        let amd = drm.join("card7/device");
        let sensors = amd.join("hwmon/hwmon3");
        fs::create_dir_all(&sensors).unwrap();
        fs::write(amd.join("vendor"), "0x1002\n").unwrap();
        fs::write(amd.join("device"), "0x1586\n").unwrap();
        fs::write(amd.join("gpu_busy_percent"), "42\n").unwrap();
        fs::write(amd.join("mem_info_vram_used"), "536870912\n").unwrap();
        fs::write(amd.join("mem_info_vram_total"), "2147483648\n").unwrap();
        fs::write(sensors.join("temp1_input"), "68000\n").unwrap();
        fs::write(sensors.join("freq1_input"), "2200000000\n").unwrap();

        let other = drm.join("card2/device");
        fs::create_dir_all(&other).unwrap();
        fs::write(other.join("vendor"), "0x8086\n").unwrap();
        let connector = drm.join("card1-HDMI-A-1/device");
        fs::create_dir_all(&connector).unwrap();
        fs::write(connector.join("vendor"), "0x1002\n").unwrap();

        let devices = discover_gpus(drm, &drm.join("udev")).unwrap();
        assert_eq!(devices.len(), 1);
        let gpu = devices[0].sample();
        assert_eq!(gpu.label, "AMD PCI 1002:1586 (card7)");
        assert_eq!(gpu.utilization_percent, Some(42.0));
        assert_eq!(gpu.memory_used, Some(536_870_912));
        assert_eq!(gpu.memory_total, Some(2_147_483_648));
        assert_eq!(gpu.temperature_celsius, Some(68.0));
        assert_eq!(gpu.clock_mhz, Some(2200));

        fs::write(amd.join("gpu_busy_percent"), "0\n").unwrap();
        assert_eq!(devices[0].sample().utilization_percent, Some(0.0));
        fs::write(amd.join("gpu_busy_percent"), "not a number\n").unwrap();
        fs::write(amd.join("mem_info_vram_total"), "0\n").unwrap();
        fs::remove_file(sensors.join("temp1_input")).unwrap();
        let missing = devices[0].sample();
        assert_eq!(missing.utilization_percent, None);
        assert_eq!(missing.memory_total, None);
        assert_eq!(missing.temperature_celsius, None);
        assert!(discover_gpus(&drm.join("missing"), &drm.join("udev")).is_none());
        assert!(
            discover_gpus(drm.join("card2").as_path(), &drm.join("udev"))
                .unwrap()
                .is_empty()
        );
    }

    #[cfg(unix)]
    #[test]
    fn gpu_model_uses_udev_pci_name_and_falls_back_when_missing_or_oversized() {
        let root = tempfile::tempdir().unwrap();
        let drm = root.path().join("drm");
        let card = drm.join("card3");
        let pci = root.path().join("0000:c5:00.0");
        let udev = root.path().join("udev");
        fs::create_dir_all(&card).unwrap();
        fs::create_dir_all(&pci).unwrap();
        fs::create_dir_all(&udev).unwrap();
        std::os::unix::fs::symlink(&pci, card.join("device")).unwrap();
        fs::write(pci.join("vendor"), "0x1002\n").unwrap();
        fs::write(pci.join("device"), "0x150e\n").unwrap();
        let entry = udev.join("+pci:0000:c5:00.0");
        fs::write(
            &entry,
            "E:ID_MODEL_FROM_DATABASE=Strix [Radeon 880M / 890M]\n",
        )
        .unwrap();
        let named = discover_gpus(&drm, &udev).unwrap();
        assert_eq!(named[0].label, "AMD Strix [Radeon 880M / 890M]");

        fs::write(&entry, "E:ID_MODEL_FROM_DATABASE=\n").unwrap();
        assert_eq!(
            discover_gpus(&drm, &udev).unwrap()[0].label,
            "AMD PCI 1002:150E (card3)"
        );
        fs::write(&entry, "x".repeat(4097)).unwrap();
        assert_eq!(
            discover_gpus(&drm, &udev).unwrap()[0].label,
            "AMD PCI 1002:150E (card3)"
        );
    }

    #[test]
    fn gpu_admission_is_sorted_and_capped() {
        let root = tempfile::tempdir().unwrap();
        for index in (0..MAX_GPUS + 2).rev() {
            let device = root.path().join(format!("card{index}/device"));
            fs::create_dir_all(&device).unwrap();
            fs::write(device.join("vendor"), "0x1002\n").unwrap();
        }
        let devices = discover_gpus(root.path(), &root.path().join("udev")).unwrap();
        assert_eq!(devices.len(), MAX_GPUS);
        assert_eq!(devices[0].label, "AMD GPU (card0; model unavailable)");
        assert_eq!(
            devices[MAX_GPUS - 1].label,
            "AMD GPU (card7; model unavailable)"
        );
        assert_eq!(devices[0].sample().utilization_percent, None);
    }
}
