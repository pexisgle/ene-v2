//! What the host machine can run: memory, disk, CPU and accelerators.
//!
//! Detection only reads: system counters, the presence of a Vulkan loader and
//! what `nvidia-smi` reports. Once a llama.cpp server is installed its own
//! `--list-devices` report refines the accelerator memory.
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
}

impl Backend {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Cpu => "cpu",
            Self::Vulkan => "vulkan",
            Self::Cuda => "cuda",
            Self::Metal => "metal",
        }
    }

    pub(crate) fn parse(text: &str) -> Option<Self> {
        [Self::Cpu, Self::Vulkan, Self::Cuda, Self::Metal]
            .into_iter()
            .find(|backend| backend.name() == text.trim().to_ascii_lowercase())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Gpu {
    pub name: String,
    pub nvidia: bool,
    pub memory_mb: u64,
    pub free_mb: u64,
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
            let (gpus, cuda) = nvidia().await;
            hardware.gpus = gpus;
            hardware.cuda = cuda;
        }
        hardware
    }

    /// Replaces the accelerator list with the server's own report, which
    /// knows every GPU its backend can use and how much memory is free.
    pub(crate) fn refine(&mut self, devices: Vec<Gpu>) {
        if devices.is_empty() {
            return;
        }
        let nvidia = self.gpus.iter().any(|gpu| gpu.nvidia);
        self.gpus = devices
            .into_iter()
            .map(|mut gpu| {
                gpu.nvidia |= nvidia && gpu.name.to_ascii_lowercase().contains("nvidia");
                gpu
            })
            .collect();
    }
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
                nvidia: false,
                memory_mb: memory_mb * 2 / 3,
                free_mb: memory_mb * 2 / 3,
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

/// Runs a probe program and returns its standard output when it succeeds.
pub(crate) async fn probe(program: &Path, args: &[&str]) -> Option<String> {
    let mut command = ene_workspace::process::prepare(program, program.parent());
    command.args(args);
    // A prebuilt server loads its backends from its own folder.
    #[cfg(target_os = "linux")]
    if let Some(dir) = program.parent() {
        command.env("LD_LIBRARY_PATH", dir);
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
                nvidia: true,
                memory_mb,
                free_mb,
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
/// `  Vulkan0: NVIDIA GeForce RTX 3060 (12288 MiB, 11000 MiB free)`.
pub(crate) fn parse_devices(text: &str) -> Vec<Gpu> {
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
                nvidia: name.to_ascii_lowercase().contains("nvidia"),
                memory_mb,
                free_mb,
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
        assert!(gpus[0].nvidia);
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
        assert!(devices[1].nvidia);
    }
}
