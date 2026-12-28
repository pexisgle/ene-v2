//! What of this machine matters to the models: its memory, its processors and
//! its GPU.

use ene_sidecar::process;
use std::{path::Path, time::Duration};
use sysinfo::PCI;

pub(super) const MIB: u64 = 1024 * 1024;

#[derive(Clone, Debug, Default)]
pub(crate) struct Machine {
    pub memory_mb: u64,
    pub cpus: u32,
    /// The GPU with the most memory of its own.
    pub gpu: Option<Gpu>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Gpu {
    /// What a model may use of it.
    pub memory_mb: u64,
    /// Built into the processor: it uses the machine's memory.
    pub integrated: bool,
    /// The newest CUDA version its driver runs.
    pub cuda: Option<(u32, u32)>,
}

/// The makers whose GPUs the engines run on, as the PCI registry names them. A
/// virtual machine's display adapter is none of theirs.
const MAKERS: [&str; 4] = ["NVIDIA", "AMD", "Intel", "Apple"];

/// A GPU with less memory than this is built into the processor.
const INTEGRATED_BELOW_MB: u64 = 2048;

/// Where the GPU of every Intel processor is. Linux says a share of the machine's
/// memory is its own.
const INTEL_INTEGRATED: PCI = PCI {
    domain: 0,
    bus: 0,
    device: 2,
    function: 0,
};

impl Machine {
    pub(crate) async fn look() -> Self {
        let (mut machine, nvidia) = tokio::task::spawn_blocking(read).await.unwrap_or_default();
        if nvidia && let Some(gpu) = &mut machine.gpu {
            gpu.cuda = cuda().await;
        }
        tracing::info!(?machine, "looked at the machine for its models");
        machine
    }
}

/// The machine, and whether its GPU is an NVIDIA card.
fn read() -> (Machine, bool) {
    let memory_mb = memory().map_or(0, |system| system.total_memory() / MIB);
    let gpus = sysinfo::Gpus::new_with_refreshed_list();
    let listed = gpus.iter().flat_map(|gpus| gpus.iter());
    let best = listed
        .filter_map(|gpu| {
            let maker = MAKERS.iter().find(|maker| {
                let vendor = gpu.vendor().unwrap_or_default();
                vendor.contains(**maker)
            })?;
            let reported_mb = gpu.total_memory().unwrap_or(0) / MIB;
            Some((own_memory_mb(maker, gpu.pci(), reported_mb), *maker))
        })
        .max();
    let gpu = best.map(|(own_mb, _)| Gpu {
        memory_mb: own_mb.unwrap_or(memory_mb / 2),
        integrated: own_mb.is_none(),
        cuda: None,
    });
    let cpus = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
    let machine = Machine {
        memory_mb,
        cpus: u32::try_from(cpus).unwrap_or(1),
        gpu,
    };
    (machine, best.is_some_and(|(_, maker)| maker == "NVIDIA"))
}

/// The memory a GPU at `place` has to itself, which one that is built into the
/// processor does not.
fn own_memory_mb(maker: &str, place: &PCI, reported_mb: u64) -> Option<u64> {
    let integrated =
        reported_mb < INTEGRATED_BELOW_MB || (maker == "Intel" && *place == INTEL_INTEGRATED);
    (!integrated).then_some(reported_mb)
}

fn memory() -> Option<sysinfo::System> {
    let mut system = sysinfo::System::new().ok()?;
    system.refresh_memory_specifics(sysinfo::MemoryRefreshKind::nothing().with_ram());
    Some(system)
}

/// Memory free on the machine right now.
pub(super) fn free_memory_mb() -> Option<u64> {
    memory().map(|system| system.available_memory() / MIB)
}

/// Space free right now on the disk that holds `folder`.
pub(super) fn free_disk_mb(folder: &Path) -> Option<u64> {
    // The folder may not exist yet, and its disk is the one whose mount point
    // is the longest prefix of the path.
    let folder = folder
        .ancestors()
        .find_map(|folder| dunce::canonicalize(folder).ok())?;
    sysinfo::Disks::new_with_refreshed_list()
        .ok()?
        .iter()
        .filter(|disk| folder.starts_with(disk.mount_point()))
        .max_by_key(|disk| disk.mount_point().as_os_str().len())
        .map(|disk| disk.available_space() / MIB)
}

async fn cuda() -> Option<(u32, u32)> {
    cuda_version(&answer(process::prepare("nvidia-smi", None)).await?)
}

/// The version in `nvidia-smi`'s "CUDA Version: 12.4" banner.
fn cuda_version(banner: &str) -> Option<(u32, u32)> {
    let (_, rest) = banner.split_once("CUDA Version:")?;
    let (major, minor) = rest.split_whitespace().next()?.split_once('.')?;
    Some((major.parse().ok()?, minor.parse().ok()?))
}

/// What a program that answers at once prints, when it succeeds.
pub(super) async fn answer(command: tokio::process::Command) -> Option<String> {
    let output = process::output(command, b"", 64 * 1024, Duration::from_secs(20));
    let output = output.await.ok()?;
    output.status.success().then(|| output.stdout_text())
}

/// A machine of 16 processors with `memory_gb` and, when given, a card with as
/// much memory of its own.
#[cfg(test)]
pub(super) fn machine(memory_gb: u64, card_gb: Option<u64>) -> Machine {
    Machine {
        memory_mb: memory_gb * 1024,
        cpus: 16,
        gpu: card_gb.map(|card_gb| Gpu {
            memory_mb: card_gb * 1024,
            ..Gpu::default()
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_driver_names_the_cuda_version_it_runs() {
        let banner = "| NVIDIA-SMI 550.54   Driver Version: 550.54   CUDA Version: 12.4     |";
        assert_eq!(cuda_version(banner), Some((12, 4)));
        assert_eq!(cuda_version("CUDA Version: N/A |"), None);
        assert_eq!(cuda_version("no driver"), None);
    }

    #[test]
    fn a_card_comes_before_the_gpu_of_the_processor() {
        let card = PCI {
            bus: 1,
            device: 0,
            ..INTEL_INTEGRATED
        };
        let built_in = own_memory_mb("Intel", &INTEL_INTEGRATED, 24_000);
        assert_eq!((built_in, own_memory_mb("AMD", &card, 512)), (None, None));
        assert!(own_memory_mb("Intel", &card, 8192) > built_in);
        // A virtual machine may put a card it was handed in the same place.
        assert_eq!(own_memory_mb("NVIDIA", &INTEL_INTEGRATED, 8192), Some(8192));
    }

    /// Whatever machine this runs on has memory, processors and a disk, and a GPU
    /// it has can hold something.
    #[tokio::test]
    async fn this_machine_can_be_looked_at() {
        let machine = Machine::look().await;
        assert!(machine.memory_mb > 0 && machine.cpus > 0, "{machine:?}");
        assert!(machine.gpu.is_none_or(|gpu| gpu.memory_mb > 0));
        assert!(free_memory_mb().is_some_and(|free| free <= machine.memory_mb));
        assert!(free_disk_mb(&std::env::temp_dir()).is_some());
    }
}
