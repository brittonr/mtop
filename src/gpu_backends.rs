//! Optional vendor GPU sources alongside the existing AMD sysfs sampler.

#[cfg(not(target_os = "linux"))]
pub(crate) struct ExtraGpus;

#[cfg(not(target_os = "linux"))]
impl ExtraGpus {
    pub(crate) fn discover() -> Self {
        Self
    }

    pub(crate) fn sample(&self) -> Vec<crate::model::GpuUsage> {
        Vec::new()
    }
}

#[cfg(target_os = "linux")]
pub(crate) use linux::ExtraGpus;

#[cfg(target_os = "linux")]
mod linux {
    use std::{
        fs::{self, File},
        io::{self, Read},
        os::fd::AsRawFd,
        path::{Path, PathBuf},
        process::{Command, Stdio},
        thread,
        time::{Duration, Instant},
    };

    use crate::model::GpuUsage;

    const DRM_ROOT: &str = "/sys/class/drm";
    const MAX_GPUS: usize = 8;
    const MAX_DRM_ENTRIES: usize = 128;
    const MAX_OUTPUT: usize = 32 * 1024;
    const NVIDIA_QUERY: &str = "index,name,utilization.gpu,memory.used,memory.total,temperature.gpu,clocks.current.graphics";

    struct NvidiaGpu {
        index: u32,
        label: String,
    }

    struct IntelGpu {
        card: u16,
        label: String,
        memory_used: PathBuf,
        memory_total: PathBuf,
        xe_vram_total: Vec<PathBuf>,
        clocks: Vec<PathBuf>,
        temperature: Option<PathBuf>,
    }

    pub(crate) struct ExtraGpus {
        nvidia: Vec<NvidiaGpu>,
        intel: Vec<IntelGpu>,
        nvidia_smi: Option<PathBuf>,
        intel_gpu_top: Option<PathBuf>,
    }

    impl ExtraGpus {
        pub(crate) fn discover() -> Self {
            let intel = discover_intel(Path::new(DRM_ROOT));
            let nvidia_smi = executable_on_path("nvidia-smi");
            let nvidia = nvidia_smi
                .as_deref()
                .and_then(|program| nvidia_rows(program, Duration::from_millis(1300)))
                .map(|rows| {
                    rows.into_iter()
                        .take(MAX_GPUS.saturating_sub(intel.len()))
                        .map(|row| NvidiaGpu {
                            index: row.index,
                            label: row.usage.label,
                        })
                        .collect()
                })
                .unwrap_or_default();
            let intel_gpu_top = (!intel.is_empty())
                .then(|| executable_on_path("intel_gpu_top"))
                .flatten();
            Self {
                nvidia,
                intel,
                nvidia_smi,
                intel_gpu_top,
            }
        }

        pub(crate) fn sample(&self) -> Vec<GpuUsage> {
            let mut result = Vec::with_capacity(self.intel.len() + self.nvidia.len());
            let deadline = Instant::now() + Duration::from_millis(950);
            if !self.nvidia.is_empty() {
                let current = self.nvidia_smi.as_deref().and_then(|program| {
                    nvidia_rows(
                        program,
                        deadline.saturating_duration_since(Instant::now()).min(
                            Duration::from_millis(if self.intel_gpu_top.is_some() {
                                550
                            } else {
                                850
                            }),
                        ),
                    )
                });
                for device in &self.nvidia {
                    let usage = current
                        .as_ref()
                        .and_then(|rows| rows.iter().find(|row| row.index == device.index))
                        .map(|row| {
                            let mut usage = row.usage.clone();
                            usage.label.clone_from(&device.label);
                            usage
                        })
                        .unwrap_or_else(|| empty_usage(device.label.clone()));
                    result.push(usage);
                }
            }
            for device in &self.intel {
                let mut usage = device.sample();
                if let Some(program) = &self.intel_gpu_top {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining >= Duration::from_millis(200) {
                        usage.utilization_percent = intel_utilization(
                            program,
                            device.card,
                            remaining.min(Duration::from_millis(850)),
                        );
                    }
                }
                result.push(usage);
            }
            result
        }
    }

    fn empty_usage(label: String) -> GpuUsage {
        GpuUsage {
            label,
            utilization_percent: None,
            memory_used: None,
            memory_total: None,
            temperature_celsius: None,
            clock_mhz: None,
        }
    }

    fn read_field<T>(path: &Path, parse: impl FnOnce(&str) -> Option<T>) -> Option<T> {
        let mut buffer = [0; 64];
        let len = File::open(path).ok()?.read(&mut buffer).ok()?;
        parse(std::str::from_utf8(&buffer[..len]).ok()?.trim())
    }

    fn discover_intel(root: &Path) -> Vec<IntelGpu> {
        let mut devices = Vec::new();
        if let Ok(entries) = fs::read_dir(root) {
            for entry in entries.take(MAX_DRM_ENTRIES).flatten() {
                let name = entry.file_name();
                let Some(card) = name
                    .to_str()
                    .and_then(|name| name.strip_prefix("card"))
                    .and_then(|digits| digits.parse::<u16>().ok())
                else {
                    continue;
                };
                let card_path = entry.path();
                let device = card_path.join("device");
                if read_field(&device.join("vendor"), |vendor| Some(vendor == "0x8086"))
                    != Some(true)
                {
                    continue;
                }
                let label = read_field(&device.join("device"), |id| {
                    u16::from_str_radix(id.trim_start_matches("0x"), 16).ok()
                })
                .map_or_else(
                    || format!("Intel GPU (card{card})"),
                    |id| format!("Intel PCI 8086:{id:04X} (card{card})"),
                );
                let hwmon = fs::read_dir(device.join("hwmon"))
                    .ok()
                    .and_then(|entries| {
                        entries
                            .take(16)
                            .flatten()
                            .filter_map(|entry| {
                                let name = entry.file_name();
                                name.to_str()
                                    .and_then(|name| name.strip_prefix("hwmon"))
                                    .and_then(|digits| digits.parse::<u16>().ok())
                                    .map(|index| (index, entry.path().join("temp1_input")))
                            })
                            .min_by_key(|(index, _)| *index)
                    })
                    .map(|(_, path)| path);
                let clocks = [
                    card_path.join("gt/gt0/rps_cur_freq_mhz"),
                    device.join("gt/gt0/freq0/act_freq"),
                    device.join("gt/gt0/rps_cur_freq_mhz"),
                    device.join("gt_act_freq_mhz"),
                    device.join("gt_cur_freq_mhz"),
                ]
                .into_iter()
                .filter(|path| path.is_file())
                .collect();
                let xe_vram_total = (0..8)
                    .map(|tile| device.join(format!("tile{tile}/vram0/total_bytes")))
                    .filter(|path| path.is_file())
                    .collect();
                devices.push(IntelGpu {
                    card,
                    label,
                    memory_used: device.join("mem_info_vram_used"),
                    memory_total: device.join("mem_info_vram_total"),
                    xe_vram_total,
                    clocks,
                    temperature: hwmon,
                });
            }
        }
        devices.sort_unstable_by_key(|device| device.card);
        devices.truncate(MAX_GPUS);
        devices
    }

    impl IntelGpu {
        fn sample(&self) -> GpuUsage {
            let mut usage = empty_usage(self.label.clone());
            usage.memory_used = read_field(&self.memory_used, |value| value.parse::<u64>().ok());
            usage.memory_total = read_field(&self.memory_total, |value| value.parse::<u64>().ok())
                .filter(|total| *total > 0)
                .or_else(|| {
                    // xe exposes discrete VRAM per tile; integrated GPUs have no VRAM region.
                    let mut total: Option<u64> = None;
                    for path in &self.xe_vram_total {
                        if let Some(bytes) = read_field(path, |value| value.parse::<u64>().ok())
                            .filter(|bytes| *bytes > 0)
                        {
                            total = Some(total.unwrap_or(0).checked_add(bytes)?);
                        }
                    }
                    total
                });
            usage.clock_mhz = self
                .clocks
                .iter()
                .find_map(|path| read_field(path, |value| value.parse::<u32>().ok()))
                .filter(|mhz| *mhz > 0 && *mhz <= 20_000);
            usage.temperature_celsius = self
                .temperature
                .as_deref()
                .and_then(|path| read_field(path, |value| value.parse::<i64>().ok()))
                .map(|millidegrees| millidegrees as f32 / 1000.0)
                .filter(|degrees| (-50.0..=150.0).contains(degrees));
            usage
        }
    }

    struct NvidiaRow {
        index: u32,
        usage: GpuUsage,
    }

    fn nvidia_rows(program: &Path, timeout: Duration) -> Option<Vec<NvidiaRow>> {
        let output = command_output(
            program,
            &[
                format!("--query-gpu={NVIDIA_QUERY}"),
                "--format=csv,noheader,nounits".into(),
            ],
            timeout,
            |_| false,
        )?;
        parse_nvidia_csv(std::str::from_utf8(&output).ok()?)
    }

    fn parse_nvidia_csv(output: &str) -> Option<Vec<NvidiaRow>> {
        let mut rows = Vec::new();
        for line in output.lines().take(64) {
            let columns = csv_columns(line)?;
            if columns.len() != 7 {
                return None;
            }
            let Some(index) = columns[0].trim().parse::<u32>().ok() else {
                continue;
            };
            if rows.iter().any(|row: &NvidiaRow| row.index == index) {
                continue;
            }
            let name = sanitize_label(&columns[1]);
            let label = if name.is_empty() || name == "N/A" {
                format!("NVIDIA GPU {index}")
            } else {
                format!("NVIDIA {name}")
            };
            rows.push(NvidiaRow {
                index,
                usage: GpuUsage {
                    label: sanitize_label(&label),
                    utilization_percent: columns[2]
                        .trim()
                        .parse::<f32>()
                        .ok()
                        .filter(|percent| percent.is_finite() && (0.0..=100.0).contains(percent)),
                    memory_used: mib_to_bytes(&columns[3]),
                    memory_total: mib_to_bytes(&columns[4]).filter(|total| *total > 0),
                    temperature_celsius: columns[5]
                        .trim()
                        .parse::<f32>()
                        .ok()
                        .filter(|degrees| degrees.is_finite() && (-50.0..=150.0).contains(degrees)),
                    clock_mhz: columns[6]
                        .trim()
                        .parse::<u32>()
                        .ok()
                        .filter(|mhz| *mhz > 0 && *mhz <= 20_000),
                },
            });
        }
        rows.sort_unstable_by_key(|row| row.index);
        rows.truncate(MAX_GPUS);
        Some(rows)
    }

    fn mib_to_bytes(value: &str) -> Option<u64> {
        value.trim().parse::<u64>().ok()?.checked_mul(1024 * 1024)
    }

    fn sanitize_label(value: &str) -> String {
        let mut result = String::new();
        for ch in value.trim().chars().filter(|ch| !ch.is_control()) {
            if result.len() + ch.len_utf8() > 96 {
                break;
            }
            result.push(ch);
        }
        result.trim().to_owned()
    }

    // intel_gpu_top emits a streaming JSON array. One complete sample is sufficient; its
    // engine busy percentages are measured by the driver over the requested interval.
    fn intel_utilization(program: &Path, card: u16, timeout: Duration) -> Option<f32> {
        let output = command_output(
            program,
            &[
                "-J".into(),
                "-s".into(),
                "200".into(),
                "-o".into(),
                "-".into(),
                "-d".into(),
                format!("drm:/dev/dri/card{card}"),
            ],
            timeout,
            |bytes| first_json_object(bytes).is_some(),
        )?;
        parse_intel_utilization(&output)
    }

    fn parse_intel_utilization(output: &[u8]) -> Option<f32> {
        let value: serde_json::Value = serde_json::from_slice(first_json_object(output)?).ok()?;
        let engines = value.get("engines")?.as_object()?;
        engines
            .values()
            .filter_map(|engine| engine.get("busy")?.as_f64())
            .filter(|percent| percent.is_finite() && (0.0..=100.0).contains(percent))
            .map(|percent| percent as f32)
            .reduce(f32::max)
    }

    fn first_json_object(bytes: &[u8]) -> Option<&[u8]> {
        let start = bytes.iter().position(|byte| *byte == b'{')?;
        let mut depth = 0usize;
        let mut quoted = false;
        let mut escaped = false;
        for (offset, byte) in bytes[start..].iter().enumerate() {
            if quoted {
                if escaped {
                    escaped = false;
                } else if *byte == b'\\' {
                    escaped = true;
                } else if *byte == b'"' {
                    quoted = false;
                }
            } else {
                match byte {
                    b'"' => quoted = true,
                    b'{' => depth += 1,
                    b'}' => {
                        depth -= 1;
                        if depth == 0 {
                            return Some(&bytes[start..=start + offset]);
                        }
                    }
                    _ => {}
                }
            }
        }
        None
    }

    fn csv_columns(line: &str) -> Option<Vec<String>> {
        let mut fields = Vec::with_capacity(7);
        let mut current = String::new();
        let mut quoted = false;
        let mut chars = line.chars().peekable();
        while let Some(ch) = chars.next() {
            match ch {
                '"' if quoted && chars.peek() == Some(&'"') => {
                    current.push('"');
                    chars.next();
                }
                '"' => quoted = !quoted,
                ',' if !quoted => {
                    fields.push(std::mem::take(&mut current));
                    if fields.len() > 7 {
                        return None;
                    }
                }
                _ => current.push(ch),
            }
        }
        if quoted {
            return None;
        }
        fields.push(current);
        Some(fields)
    }

    fn executable_on_path(name: &str) -> Option<PathBuf> {
        std::env::split_paths(&std::env::var_os("PATH")?)
            .map(|dir| dir.join(name))
            .find(|path| path.is_file())
    }

    // Drain while the process runs: a full stdout pipe must not block the vendor tool.
    // O_NONBLOCK also prevents inherited pipe handles from hanging after its direct child exits.
    fn command_output(
        program: &Path,
        args: &[String],
        timeout: Duration,
        stop_when: impl Fn(&[u8]) -> bool,
    ) -> Option<Vec<u8>> {
        if timeout.is_zero() {
            return None;
        }
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let Some(mut stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        };
        let fd = stdout.as_raw_fd();
        // SAFETY: fd is an open pipe owned by stdout; F_GETFL and F_SETFL do not
        // borrow or outlive that descriptor.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        let deadline = Instant::now() + timeout;
        let mut output = Vec::new();
        let mut buf = [0; 4096];
        loop {
            loop {
                match stdout.read(&mut buf) {
                    Ok(0) => break,
                    Ok(count) => {
                        if count > MAX_OUTPUT - output.len() {
                            let _ = child.kill();
                            let _ = child.wait();
                            return None;
                        }
                        output.extend_from_slice(&buf[..count]);
                        if stop_when(&output) {
                            let _ = child.kill();
                            let _ = child.wait();
                            return Some(output);
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        return None;
                    }
                }
            }
            let status = match child.try_wait() {
                Ok(status) => status,
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
            };
            if let Some(status) = status {
                return status.success().then_some(output);
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn nvidia_csv_parses_quoted_labels_and_unavailable_metrics() {
            let rows = parse_nvidia_csv(
                "0, \"RTX, Model\", 31, 512, 1024, 65, 1850\n1, Intel? GPU, N/A, N/A, N/A, N/A, N/A\n",
            )
            .unwrap();
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0].usage.label, "NVIDIA RTX, Model");
            assert_eq!(rows[0].usage.utilization_percent, Some(31.0));
            assert_eq!(rows[0].usage.memory_used, Some(512 * 1024 * 1024));
            assert_eq!(rows[0].usage.temperature_celsius, Some(65.0));
            assert_eq!(rows[1].usage.utilization_percent, None);
            assert_eq!(rows[1].usage.memory_total, None);
            assert!(parse_nvidia_csv("0, GPU, 1, 2, 3\n").is_none());
        }

        #[test]
        fn intel_sysfs_reads_partial_data_without_fabricating_utilization() {
            let root = tempfile::tempdir().unwrap();
            let drm = root.path();
            let device = drm.join("card3/device");
            fs::create_dir_all(device.join("hwmon/hwmon2")).unwrap();
            fs::create_dir_all(drm.join("card3/gt/gt0")).unwrap();
            fs::write(device.join("vendor"), "0x8086\n").unwrap();
            fs::write(device.join("device"), "0x56a0\n").unwrap();
            fs::write(device.join("mem_info_vram_total"), "8589934592\n").unwrap();
            fs::write(device.join("hwmon/hwmon2/temp1_input"), "71000\n").unwrap();
            fs::write(drm.join("card3/gt/gt0/rps_cur_freq_mhz"), "1450\n").unwrap();
            let gpus = discover_intel(drm);
            assert_eq!(gpus.len(), 1);
            let gpu = gpus[0].sample();
            assert_eq!(gpu.label, "Intel PCI 8086:56A0 (card3)");
            assert_eq!(gpu.memory_total, Some(8_589_934_592));
            assert_eq!(gpu.memory_used, None);
            assert_eq!(gpu.temperature_celsius, Some(71.0));
            assert_eq!(gpu.clock_mhz, Some(1450));
            assert_eq!(gpu.utilization_percent, None);
            let xe = drm.join("card4/device");
            fs::create_dir_all(xe.join("tile0/vram0")).unwrap();
            fs::create_dir_all(xe.join("tile1/vram0")).unwrap();
            fs::create_dir_all(xe.join("gt/gt0/freq0")).unwrap();
            fs::write(xe.join("vendor"), "0x8086\n").unwrap();
            fs::write(xe.join("tile0/vram0/total_bytes"), "1024\n").unwrap();
            fs::write(xe.join("tile1/vram0/total_bytes"), "2048\n").unwrap();
            fs::write(xe.join("gt/gt0/freq0/act_freq"), "1800\n").unwrap();
            let gpus = discover_intel(drm);
            assert_eq!(gpus.len(), 2);
            let xe_usage = gpus[1].sample();
            assert_eq!(xe_usage.memory_total, Some(3072));
            assert_eq!(xe_usage.clock_mhz, Some(1800));
            assert_eq!(xe_usage.temperature_celsius, None);
        }

        #[test]
        fn intel_stream_extracts_first_complete_sample_only() {
            let data = br#"[
                {"engines":{"Render/3D/0":{"busy": 34.5},"Copy/0":{"busy": 2.0}},"name":"brace } in string"},
                {"engines":{"Render/3D/0":{"busy": 60}}}
            ]"#;
            let first = first_json_object(data).unwrap();
            let json: serde_json::Value = serde_json::from_slice(first).unwrap();
            assert_eq!(json["engines"]["Render/3D/0"]["busy"], 34.5);
            assert_eq!(parse_intel_utilization(data), Some(34.5));
            assert_eq!(
                parse_intel_utilization(br#"[{"engines":{"Render/3D/0":{"busy":"-"}}}]"#),
                None
            );
            assert!(first_json_object(b"[{\"engines\":{").is_none());
        }
    }
}
