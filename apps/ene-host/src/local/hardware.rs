//! What the host machine can run: memory, disk, CPU and accelerators.
//!
//! Detection only reads: system counters, the display adapters the system
//! lists (sysfs on Linux, the registry on Windows), the presence of the Vulkan
//! and HIP runtimes and what `nvidia-smi` reports. Once a llama.cpp server is
//! installed its own `--list-devices` report refines the accelerator memory.
use serde::{Deserialize, Serialize};
use std::{path::Path, time::Duration};

/// The llama.cpp build a machine runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Backend {
    Cpu,
    Vulkan,
    Cuda,
    Metal,
    /// AMD's HIP, for Radeon cards.
    Rocm,
    /// Intel's oneAPI, for Arc and Core Ultra graphics.
    Sycl,
}

impl Backend {
    const ALL: [Self; 6] = [
        Self::Cpu,
        Self::Vulkan,
        Self::Cuda,
        Self::Metal,
        Self::Rocm,
        Self::Sycl,
    ];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Cpu => "cpu",
            Self::Vulkan => "vulkan",
            Self::Cuda => "cuda",
            Self::Metal => "metal",
            Self::Rocm => "rocm",
            Self::Sycl => "sycl",
        }
    }

    pub(crate) fn parse(text: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|backend| backend.name() == text.trim().to_ascii_lowercase())
    }

    /// The name people know the backend by.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Cpu => "CPU",
            Self::Vulkan => "Vulkan",
            Self::Cuda => "CUDA",
            Self::Metal => "Metal",
            Self::Rocm => "ROCm",
            Self::Sycl => "SYCL",
        }
    }

    /// The prefix llama.cpp's `--list-devices` gives this backend's devices.
    pub(crate) fn device_prefix(self) -> Option<&'static str> {
        match self {
            Self::Cpu => None,
            Self::Vulkan => Some("Vulkan"),
            Self::Cuda => Some("CUDA"),
            Self::Metal => Some("MTL"),
            Self::Rocm => Some("ROCm"),
            Self::Sycl => Some("SYCL"),
        }
    }
}

/// Who made a GPU.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Vendor {
    Nvidia,
    Amd,
    Intel,
    Apple,
    #[default]
    Other,
}

impl Vendor {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Nvidia => "nvidia",
            Self::Amd => "amd",
            Self::Intel => "intel",
            Self::Apple => "apple",
            Self::Other => "other",
        }
    }

    /// By PCI vendor ID.
    fn of_pci(id: u32) -> Self {
        match id {
            0x10de => Self::Nvidia,
            0x1002 | 0x1022 => Self::Amd,
            0x8086 => Self::Intel,
            _ => Self::Other,
        }
    }

    /// By the name a driver or llama.cpp reports.
    pub(crate) fn of_name(name: &str) -> Self {
        let name = name.to_ascii_lowercase();
        if ["nvidia", "geforce", "quadro", "tesla"]
            .iter()
            .any(|word| name.contains(word))
        {
            Self::Nvidia
        } else if ["amd", "radeon", "ati "]
            .iter()
            .any(|word| name.contains(word))
        {
            Self::Amd
        } else if name.contains("intel") || name.contains("arc(tm)") || name.starts_with("arc ") {
            Self::Intel
        } else if name.contains("apple") {
            Self::Apple
        } else {
            Self::Other
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Gpu {
    pub name: String,
    pub vendor: Vendor,
    pub memory_mb: u64,
    pub free_mb: u64,
    /// Built into the processor, sharing system memory.
    pub integrated: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Hardware {
    pub os: String,
    pub arch: String,
    pub memory_mb: u64,
    pub available_mb: u64,
    pub cpus: u32,
    pub gpus: Vec<Gpu>,
    /// A Vulkan loader is installed.
    pub vulkan: bool,
    /// The newest CUDA version, major and minor, the NVIDIA driver supports.
    pub cuda: Option<(u32, u32)>,
    /// The GPU shares system memory (Apple silicon).
    pub unified: bool,
    /// AMD's HIP runtime is installed, which the ROCm build needs.
    pub hip: bool,
    pub disk_free_mb: u64,
}

impl Hardware {
    /// Detects the machine. `storage` is the folder downloads go to.
    pub(crate) async fn detect(storage: &Path) -> Self {
        let storage = storage.to_owned();
        let mut hardware = tokio::task::spawn_blocking(move || system(&storage))
            .await
            .unwrap_or_default();
        if hardware.os != "macos" {
            let (nvidia, cuda) = nvidia().await;
            let adapters = display_adapters(&hardware.os).await;
            hardware.gpus = merge(nvidia, adapters, hardware.memory_mb);
            hardware.cuda = cuda;
        }
        hardware
    }

    /// Replaces the accelerator list with the server's own report, which
    /// knows every GPU its backend can use and how much memory is free. A
    /// device keeps the integrated mark the system gave its vendor's GPU.
    pub(crate) fn refine(&mut self, devices: Vec<Gpu>) {
        if devices.is_empty() {
            return;
        }
        let previous = std::mem::take(&mut self.gpus);
        self.gpus = devices
            .into_iter()
            .map(|mut gpu| {
                let mut same = previous.iter().filter(|old| old.vendor == gpu.vendor);
                let first = same.next();
                gpu.integrated |=
                    first.is_some_and(|first| first.integrated) && same.all(|old| old.integrated);
                gpu
            })
            .collect();
    }

    /// The GPU models run on: the discrete one with the most memory, or
    /// else the integrated one.
    pub(crate) fn primary_gpu(&self) -> Option<&Gpu> {
        self.gpus
            .iter()
            .max_by_key(|gpu| (!gpu.integrated, gpu.memory_mb))
    }

    /// The GPU draws from system memory, so both share one budget.
    pub(crate) fn shared_memory(&self) -> bool {
        self.unified || self.primary_gpu().is_some_and(|gpu| gpu.integrated)
    }
}

/// A card with less dedicated memory than this is integrated graphics with
/// a small carve-out.
const INTEGRATED_BELOW_MB: u64 = 2048;

/// The NVIDIA cards `nvidia-smi` knows, then the other adapters the system
/// lists. An integrated GPU may use up to half of system memory.
fn merge(nvidia: Vec<Gpu>, adapters: Vec<Gpu>, memory_mb: u64) -> Vec<Gpu> {
    let skip_nvidia = !nvidia.is_empty();
    nvidia
        .into_iter()
        .chain(
            adapters
                .into_iter()
                .filter(|gpu| !(skip_nvidia && gpu.vendor == Vendor::Nvidia)),
        )
        .map(|mut gpu| {
            if gpu.integrated {
                gpu.memory_mb = gpu.memory_mb.max(memory_mb / 2);
                gpu.free_mb = gpu.free_mb.max(gpu.memory_mb);
            }
            gpu
        })
        .collect()
}

/// The display adapters the operating system lists.
async fn display_adapters(os: &str) -> Vec<Gpu> {
    match os {
        "linux" => tokio::task::spawn_blocking(|| linux_adapters(Path::new("/sys/class/drm")))
            .await
            .unwrap_or_default(),
        "windows" => {
            let Some(root) = std::env::var_os("SystemRoot") else {
                return Vec::new();
            };
            let reg = Path::new(&root).join("System32").join("reg.exe");
            probe(&reg, &["query", DISPLAY_CLASS, "/s"])
                .await
                .map_or_else(Vec::new, |text| parse_registry_adapters(&text))
        }
        _ => Vec::new(),
    }
}

/// The registry class that holds every display adapter's driver settings.
const DISPLAY_CLASS: &str =
    r"HKLM\SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}";

/// Reads `/sys/class/drm/card*/device`: the PCI vendor and device, and for
/// AMD the dedicated memory the driver reports.
pub(crate) fn linux_adapters(drm: &Path) -> Vec<Gpu> {
    let Ok(entries) = std::fs::read_dir(drm) else {
        return Vec::new();
    };
    let read = |path: &Path| std::fs::read_to_string(path).ok();
    let hex = |text: Option<String>| {
        text.and_then(|text| u32::from_str_radix(text.trim().trim_start_matches("0x"), 16).ok())
    };
    let mut cards: Vec<_> = entries
        .flatten()
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.strip_prefix("card")
                .is_some_and(|index| !index.is_empty() && index.bytes().all(|b| b.is_ascii_digit()))
        })
        .map(|entry| entry.path())
        .collect();
    cards.sort();
    let mut seen = Vec::new();
    cards
        .into_iter()
        .filter_map(|card| {
            let device = card.join("device");
            let real = std::fs::canonicalize(&device).unwrap_or_else(|_| device.clone());
            if seen.contains(&real) {
                return None;
            }
            seen.push(real);
            let vendor = Vendor::of_pci(hex(read(&device.join("vendor")))?);
            let id = hex(read(&device.join("device"))).unwrap_or(0);
            let mib = |name: &str| {
                read(&device.join(name))
                    .and_then(|text| text.trim().parse::<u64>().ok())
                    .map(|bytes| bytes / MIB)
            };
            let (memory_mb, integrated) = match vendor {
                Vendor::Amd => {
                    let memory = mib("mem_info_vram_total").unwrap_or(0);
                    (memory, memory < INTEGRATED_BELOW_MB)
                }
                Vendor::Intel => (0, !intel_discrete(id)),
                Vendor::Nvidia => (0, false),
                _ => return None,
            };
            let used = mib("mem_info_vram_used").unwrap_or(0);
            Some(Gpu {
                name: format!("{} GPU", vendor_label(vendor)),
                vendor,
                memory_mb,
                free_mb: memory_mb.saturating_sub(used),
                integrated,
            })
        })
        .collect()
}

/// Intel's discrete Arc cards: Alchemist (0x56xx) and Battlemage (0xe2xx).
fn intel_discrete(device: u32) -> bool {
    matches!(device >> 8, 0x56 | 0xe2)
}

fn vendor_label(vendor: Vendor) -> &'static str {
    match vendor {
        Vendor::Nvidia => "NVIDIA",
        Vendor::Amd => "AMD",
        Vendor::Intel => "Intel",
        Vendor::Apple => "Apple",
        Vendor::Other => "Other",
    }
}

/// Parses `reg query <display class> /s`: each adapter's description, PCI
/// vendor and dedicated memory.
pub(crate) fn parse_registry_adapters(text: &str) -> Vec<Gpu> {
    #[derive(Default)]
    struct Entry {
        name: String,
        vendor: Option<Vendor>,
        memory: Option<u64>,
        legacy_memory: Option<u64>,
    }
    let mut entries: Vec<Entry> = Vec::new();
    let mut current = false;
    for line in text.lines() {
        if line.starts_with("HKEY_") {
            let leaf = line.trim_end().rsplit('\\').next().unwrap_or_default();
            current = leaf.len() == 4 && leaf.bytes().all(|b| b.is_ascii_digit());
            if current {
                entries.push(Entry::default());
            }
            continue;
        }
        let Some(entry) = entries.last_mut().filter(|_| current) else {
            continue;
        };
        let mut fields = line.trim().splitn(3, "    ").map(str::trim);
        let (Some(name), Some(kind), Some(data)) = (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let number = |data: &str| u64::from_str_radix(data.trim_start_matches("0x"), 16).ok();
        match (name, kind) {
            ("DriverDesc", _) => data.clone_into(&mut entry.name),
            ("MatchingDeviceId", _) => {
                let lower = data.to_ascii_lowercase();
                entry.vendor = lower
                    .split_once("ven_")
                    .and_then(|(_, rest)| u32::from_str_radix(rest.get(..4)?, 16).ok())
                    .map(Vendor::of_pci);
            }
            ("HardwareInformation.qwMemorySize", "REG_QWORD") => entry.memory = number(data),
            ("HardwareInformation.MemorySize", "REG_DWORD") => entry.legacy_memory = number(data),
            ("HardwareInformation.MemorySize", "REG_BINARY") => {
                // Little-endian bytes.
                let bytes: Vec<u8> = (0..data.len() / 2)
                    .filter_map(|index| {
                        u8::from_str_radix(data.get(index * 2..index * 2 + 2)?, 16).ok()
                    })
                    .collect();
                entry.legacy_memory = Some(
                    bytes
                        .iter()
                        .rev()
                        .fold(0, |total, byte| (total << 8) | u64::from(*byte)),
                );
            }
            _ => {}
        }
    }
    entries
        .into_iter()
        .filter_map(|entry| {
            let vendor = entry.vendor.filter(|vendor| *vendor != Vendor::Other)?;
            let memory_mb = entry.memory.or(entry.legacy_memory).unwrap_or(0) / MIB;
            Some(Gpu {
                name: if entry.name.is_empty() {
                    format!("{} GPU", vendor_label(vendor))
                } else {
                    entry.name
                },
                vendor,
                memory_mb,
                free_mb: memory_mb,
                integrated: memory_mb < INTEGRATED_BELOW_MB,
            })
        })
        .collect()
}

fn system(storage: &Path) -> Hardware {
    use sysinfo::{Disks, MemoryRefreshKind, System};
    let mut system = System::new().ok();
    if let Some(system) = &mut system {
        system.refresh_memory_specifics(MemoryRefreshKind::nothing().with_ram());
    }
    let disks = Disks::new_with_refreshed_list().ok();
    // The disk is the one whose mount point is the longest prefix of the folder.
    let storage = std::fs::canonicalize(storage)
        .or_else(|_| {
            storage
                .parent()
                .map_or(Ok(storage.to_owned()), std::fs::canonicalize)
        })
        .unwrap_or_else(|_| storage.to_owned());
    let disk_free_mb = disks
        .as_deref()
        .unwrap_or_default()
        .iter()
        .filter(|disk| storage.starts_with(disk.mount_point()))
        .max_by_key(|disk| disk.mount_point().as_os_str().len())
        .map_or(0, |disk| disk.available_space() / MIB);
    let os = std::env::consts::OS.to_owned();
    let arch = std::env::consts::ARCH.to_owned();
    let unified = os == "macos" && arch == "aarch64";
    let memory_mb = system.as_ref().map_or(0, System::total_memory) / MIB;
    Hardware {
        unified,
        gpus: if unified {
            // Metal may wire about two thirds of unified memory.
            vec![Gpu {
                name: "Apple GPU".into(),
                vendor: Vendor::Apple,
                memory_mb: memory_mb * 2 / 3,
                free_mb: memory_mb * 2 / 3,
                integrated: false,
            }]
        } else {
            Vec::new()
        },
        memory_mb,
        available_mb: system.as_ref().map_or(0, System::available_memory) / MIB,
        cpus: u32::try_from(
            std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get),
        )
        .unwrap_or(1),
        vulkan: vulkan_loader(),
        hip: hip_runtime(),
        cuda: None,
        disk_free_mb,
        os,
        arch,
    }
}

const MIB: u64 = 1024 * 1024;

fn vulkan_loader() -> bool {
    #[cfg(windows)]
    {
        std::env::var_os("SystemRoot")
            .map(std::path::PathBuf::from)
            .is_some_and(|root| root.join("System32").join("vulkan-1.dll").is_file())
    }
    #[cfg(target_os = "macos")]
    {
        false
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let mut dirs: Vec<std::path::PathBuf> = [
            "/usr/lib",
            "/usr/lib64",
            "/usr/local/lib",
            "/usr/lib/x86_64-linux-gnu",
            "/usr/lib/aarch64-linux-gnu",
            "/run/opengl-driver/lib",
        ]
        .into_iter()
        .map(Into::into)
        .collect();
        if let Some(paths) = std::env::var_os("LD_LIBRARY_PATH") {
            dirs.extend(std::env::split_paths(&paths));
        }
        dirs.iter().any(|dir| dir.join("libvulkan.so.1").is_file())
    }
}

/// Whether AMD's HIP runtime is installed: the driver's `amdhip64` on
/// Windows, `libamdhip64` from a ROCm install on Linux.
fn hip_runtime() -> bool {
    #[cfg(windows)]
    {
        std::env::var_os("SystemRoot")
            .map(|root| std::path::PathBuf::from(root).join("System32"))
            .is_some_and(|dir| {
                ["amdhip64_7.dll", "amdhip64_6.dll"]
                    .iter()
                    .any(|name| dir.join(name).is_file())
            })
    }
    #[cfg(target_os = "macos")]
    {
        false
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        [
            "/opt/rocm/lib",
            "/opt/rocm/lib64",
            "/usr/lib",
            "/usr/lib64",
            "/usr/lib/x86_64-linux-gnu",
        ]
        .iter()
        .any(|dir| {
            std::fs::read_dir(dir).is_ok_and(|entries| {
                entries.flatten().any(|entry| {
                    entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with("libamdhip64.so")
                })
            })
        })
    }
}

/// The library path a prebuilt Linux server runs with: its own folder first,
/// then ROCm's and whatever the host itself was given, so a ROCm build finds
/// the HIP runtime.
#[cfg(target_os = "linux")]
pub(crate) fn library_path(dir: &Path) -> std::ffi::OsString {
    let mut dirs = vec![dir.to_owned()];
    dirs.extend(
        ["/opt/rocm/lib", "/opt/rocm/lib64"]
            .iter()
            .map(std::path::PathBuf::from)
            .filter(|dir| dir.is_dir()),
    );
    if let Some(paths) = std::env::var_os("LD_LIBRARY_PATH") {
        dirs.extend(std::env::split_paths(&paths));
    }
    std::env::join_paths(dirs).unwrap_or_else(|_| dir.as_os_str().to_owned())
}

/// Runs a probe program and returns its standard output when it succeeds.
pub(crate) async fn probe(program: &Path, args: &[&str]) -> Option<String> {
    let mut command = ene_workspace::process::prepare(program, program.parent());
    command.args(args);
    // A prebuilt server loads its backends from its own folder.
    #[cfg(target_os = "linux")]
    if let Some(dir) = program.parent() {
        command.env("LD_LIBRARY_PATH", library_path(dir));
    }
    let output = tokio::time::timeout(
        Duration::from_secs(20),
        ene_workspace::process::output_bounded(command, 64 * 1024),
    )
    .await
    .ok()?
    .ok()?;
    output.status.success().then(|| {
        // llama.cpp prints its device list on stderr.
        let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
        text.push('\n');
        text.push_str(&String::from_utf8_lossy(&output.stderr));
        text
    })
}

async fn nvidia() -> (Vec<Gpu>, Option<(u32, u32)>) {
    let Ok(program) = which::which("nvidia-smi") else {
        return (Vec::new(), None);
    };
    let gpus = probe(
        &program,
        &[
            "--query-gpu=name,memory.total,memory.free",
            "--format=csv,noheader,nounits",
        ],
    )
    .await
    .as_deref()
    .map_or_else(Vec::new, parse_nvidia_gpus);
    let cuda = if gpus.is_empty() {
        None
    } else {
        probe(&program, &[])
            .await
            .and_then(|text| parse_cuda(&text))
    };
    (gpus, cuda)
}

pub(crate) fn parse_nvidia_gpus(text: &str) -> Vec<Gpu> {
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split(',').map(str::trim);
            let name = fields.next().filter(|name| !name.is_empty())?;
            let memory_mb = fields.next()?.parse().ok()?;
            let free_mb = fields.next()?.parse().ok()?;
            Some(Gpu {
                name: name.to_owned(),
                vendor: Vendor::Nvidia,
                memory_mb,
                free_mb,
                integrated: false,
            })
        })
        .collect()
}

/// The version in `nvidia-smi`'s "CUDA Version: 12.4" banner.
pub(crate) fn parse_cuda(text: &str) -> Option<(u32, u32)> {
    let (_, rest) = text.split_once("CUDA Version:")?;
    let version = rest
        .trim_start()
        .split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .next()?;
    parse_version(version)
}

/// `13.5` or `12.4.0` as major and minor.
pub(crate) fn parse_version(text: &str) -> Option<(u32, u32)> {
    let mut parts = text.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().map_or(Some(0), |minor| minor.parse().ok())?;
    Some((major, minor))
}

/// Memory free on the machine right now.
pub(crate) fn available_memory_mb() -> Option<u64> {
    use sysinfo::{MemoryRefreshKind, System};
    let mut system = System::new().ok()?;
    system.refresh_memory_specifics(MemoryRefreshKind::nothing().with_ram());
    Some(system.available_memory() / MIB)
}

/// The resident memory of each process in `pids` that still runs.
pub(crate) fn process_memory_mb(pids: &[u32]) -> Vec<(u32, u64)> {
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
    let Ok(mut system) = System::new() else {
        return Vec::new();
    };
    let wanted: Vec<Pid> = pids.iter().copied().map(Pid::from_u32).collect();
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&wanted),
        true,
        ProcessRefreshKind::nothing().with_memory(),
    );
    pids.iter()
        .filter_map(|pid| {
            system
                .process(Pid::from_u32(*pid))
                .map(|process| (*pid, process.memory() / MIB))
        })
        .collect()
}

/// Parses `llama-server --list-devices`, whose lines read
/// `  Vulkan0: NVIDIA GeForce RTX 3060 (12288 MiB, 11000 MiB free)`. Vulkan's
/// start-up lines (`ggml_vulkan: 0 = ... | uma: 1 | ...`) mark integrated GPUs.
pub(crate) fn parse_devices(text: &str) -> Vec<Gpu> {
    let shared: Vec<String> = text
        .lines()
        .filter_map(|line| {
            let rest = line.trim().strip_prefix("ggml_vulkan: ")?;
            let (index, rest) = rest.split_once(" = ")?;
            rest.contains("| uma: 1")
                .then(|| format!("Vulkan{}", index.trim()))
        })
        .collect();
    text.lines()
        .filter_map(|line| {
            let (device, rest) = line.trim().split_once(": ")?;
            if device.is_empty() || device.contains(' ') {
                return None;
            }
            let (name, sizes) = rest.rsplit_once(" (")?;
            let sizes = sizes.strip_suffix(')')?;
            let (total, free) = sizes.split_once(", ")?;
            let memory_mb = total.strip_suffix(" MiB")?.trim().parse().ok()?;
            let free_mb = free.strip_suffix(" MiB free")?.trim().parse().ok()?;
            Some(Gpu {
                name: name.trim().to_owned(),
                vendor: Vendor::of_name(name),
                memory_mb,
                free_mb,
                integrated: shared.iter().any(|index| index == device),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nvidia_reports_parse() {
        let gpus = parse_nvidia_gpus("NVIDIA GeForce RTX 4070, 12282, 11020\n\n");
        assert_eq!(gpus.len(), 1);
        assert_eq!(gpus[0].memory_mb, 12282);
        assert_eq!(gpus[0].vendor, Vendor::Nvidia);
        let banner = "| NVIDIA-SMI 550.54   Driver Version: 550.54   CUDA Version: 12.4     |";
        assert_eq!(parse_cuda(banner), Some((12, 4)));
        assert_eq!(parse_cuda("CUDA Version: 13.0  |"), Some((13, 0)));
        assert_eq!(parse_version("12.4.0"), Some((12, 4)));
        assert_eq!(parse_cuda("no driver"), None);
    }

    #[test]
    fn llama_device_lists_parse() {
        let text = "ggml_vulkan: Found 1 Vulkan devices:\nAvailable devices:\n  Vulkan0: AMD Radeon RX 7600 (RADV NAVI33) (8176 MiB, 7900 MiB free)\n  CUDA0: NVIDIA GeForce RTX 3060 (12288 MiB, 11000 MiB free)\n";
        let devices = parse_devices(text);
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0].name, "AMD Radeon RX 7600 (RADV NAVI33)");
        assert_eq!((devices[0].memory_mb, devices[0].free_mb), (8176, 7900));
        assert_eq!(devices[0].vendor, Vendor::Amd);
        assert_eq!(devices[1].vendor, Vendor::Nvidia);
        assert!(!devices[0].integrated);
        let apu = "ggml_vulkan: 0 = AMD Radeon 780M Graphics (RADV GFX1103_R1) | uma: 1 | fp16: 1 |\nAvailable devices:\n  Vulkan0: AMD Radeon 780M Graphics (RADV GFX1103_R1) (16384 MiB, 15000 MiB free)\n  ROCm0: AMD Radeon RX 7900 XTX (24560 MiB, 24000 MiB free)\n  SYCL0: Intel(R) Arc(TM) B580 Graphics (12216 MiB, 12000 MiB free)\n";
        let devices = parse_devices(apu);
        assert!(devices[0].integrated);
        assert!(!devices[1].integrated);
        assert_eq!(devices[2].vendor, Vendor::Intel);
    }

    #[test]
    fn windows_registry_adapters_parse() {
        let text = r"
HKEY_LOCAL_MACHINE\SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}\0000
    DriverDesc    REG_SZ    AMD Radeon RX 7800 XT
    MatchingDeviceId    REG_SZ    pci\ven_1002&dev_747e
    HardwareInformation.qwMemorySize    REG_QWORD    0x400000000

HKEY_LOCAL_MACHINE\SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}\0000\Settings
    DriverDesc    REG_SZ    not an adapter

HKEY_LOCAL_MACHINE\SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}\0001
    DriverDesc    REG_SZ    Intel(R) UHD Graphics 770
    MatchingDeviceId    REG_SZ    PCI\VEN_8086&DEV_4680
    HardwareInformation.MemorySize    REG_BINARY    00000008

HKEY_LOCAL_MACHINE\SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}\0002
    DriverDesc    REG_SZ    Microsoft Basic Display Adapter
    MatchingDeviceId    REG_SZ    BasicDisplay
";
        let gpus = parse_registry_adapters(text);
        assert_eq!(gpus.len(), 2, "{gpus:?}");
        assert_eq!(gpus[0].name, "AMD Radeon RX 7800 XT");
        assert_eq!((gpus[0].vendor, gpus[0].memory_mb), (Vendor::Amd, 16384));
        assert!(!gpus[0].integrated);
        assert_eq!((gpus[1].vendor, gpus[1].memory_mb), (Vendor::Intel, 128));
        assert!(gpus[1].integrated);
    }

    #[test]
    fn linux_adapters_read_sysfs() -> anyhow::Result<()> {
        let drm = tempfile::tempdir()?;
        let card =
            |name: &str, vendor: &str, device: &str, vram: Option<u64>| -> anyhow::Result<()> {
                let dir = drm.path().join(name).join("device");
                std::fs::create_dir_all(&dir)?;
                std::fs::write(dir.join("vendor"), format!("{vendor}\n"))?;
                std::fs::write(dir.join("device"), format!("{device}\n"))?;
                if let Some(vram) = vram {
                    std::fs::write(dir.join("mem_info_vram_total"), (vram * MIB).to_string())?;
                    std::fs::write(dir.join("mem_info_vram_used"), (512 * MIB).to_string())?;
                }
                Ok(())
            };
        card("card0", "0x1002", "0x744c", Some(24_560))?;
        card("card1", "0x8086", "0xa780", None)?;
        card("card2", "0x8086", "0xe20b", None)?;
        std::fs::create_dir_all(drm.path().join("card0-DP-1"))?;
        let gpus = linux_adapters(drm.path());
        assert_eq!(gpus.len(), 3, "{gpus:?}");
        assert_eq!(
            (gpus[0].vendor, gpus[0].memory_mb, gpus[0].free_mb),
            (Vendor::Amd, 24_560, 24_048)
        );
        assert!(!gpus[0].integrated);
        assert!(gpus[1].integrated);
        assert!(!gpus[2].integrated);
        // An integrated GPU may take half of system memory.
        let merged = merge(Vec::new(), gpus, 32_768);
        assert_eq!(merged[1].memory_mb, 16_384);
        let hardware = Hardware {
            gpus: merged,
            ..Hardware::default()
        };
        assert_eq!(
            hardware.primary_gpu().map(|gpu| gpu.vendor),
            Some(Vendor::Amd)
        );
        assert!(!hardware.shared_memory());
        Ok(())
    }

    #[test]
    fn a_refined_device_keeps_the_integrated_mark() {
        let mut hardware = Hardware {
            gpus: vec![Gpu {
                name: "Intel GPU".into(),
                vendor: Vendor::Intel,
                memory_mb: 8192,
                free_mb: 8192,
                integrated: true,
            }],
            ..Hardware::default()
        };
        hardware.refine(parse_devices(
            "  SYCL0: Intel(R) Arc(TM) Graphics (14000 MiB, 13000 MiB free)\n",
        ));
        assert!(hardware.gpus[0].integrated);
        assert!(hardware.shared_memory());
    }
}
