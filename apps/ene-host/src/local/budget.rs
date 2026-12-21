//! How much of the machine the local models may hold.
//!
//! ene stays running beside everything else the person does, so its models
//! should weigh about as much as an ordinary application. Uses that run
//! whenever their feature is on (embeddings, the eye) share a small resident
//! budget; the rest load when asked, share a larger one and unload soon after.
use super::hardware::Hardware;
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// How generously the local models may use the machine.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Level {
    /// Like an ordinary application: resident models stay on the CPU and
    /// small, and nothing holds the GPU while idle.
    #[default]
    Light,
    Standard,
    Generous,
}

impl Level {
    pub(crate) const ALL: [Self; 3] = [Self::Light, Self::Standard, Self::Generous];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Light => "light",
            Self::Standard => "standard",
            Self::Generous => "generous",
        }
    }

    pub(crate) fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|level| level.name() == text)
    }
}

/// Memory, in MiB, each kind of model may hold together.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Budget {
    pub resident_cpu_mb: u64,
    pub resident_gpu_mb: u64,
    pub on_demand_cpu_mb: u64,
    pub on_demand_gpu_mb: u64,
    /// The GPU memory llama.cpp leaves free when it fits a model.
    pub gpu_margin_mb: u64,
    /// Host memory an interactive chat server may keep its prompt cache in, so
    /// a prefix shared by consecutive turns is not evaluated again.
    pub cache_ram_mb: u32,
    /// How long an on-demand model stays loaded after its last use.
    pub idle: Duration,
    /// Threads an on-demand model computes with; resident ones use fewer.
    pub threads: u32,
}

/// Resident models stay loaded through this much idleness, so a feature
/// turned off releases its model eventually.
pub(crate) const RESIDENT_IDLE: Duration = Duration::from_secs(30 * 60);
/// Threads a resident model computes with.
pub(crate) const RESIDENT_THREADS: u32 = 2;

fn share(total: u64, percent: u64) -> u64 {
    total * percent / 100
}

impl Budget {
    pub(crate) fn of(hardware: &Hardware, level: Level) -> Self {
        let memory = hardware.memory_mb;
        let gpu = hardware.primary_gpu().map_or(0, |gpu| gpu.memory_mb);
        // What the desktop keeps for itself out of the memory free right now.
        let available = |reserve: u64| {
            if hardware.available_mb == 0 {
                u64::MAX
            } else {
                hardware.available_mb.saturating_sub(reserve)
            }
        };
        let half_cores = (hardware.cpus / 2).max(1);
        let mut budget = match level {
            Level::Light => Self {
                resident_cpu_mb: share(memory, 10).clamp(1024, 2048),
                resident_gpu_mb: 0,
                on_demand_cpu_mb: share(memory, 25).min(available(2048)),
                on_demand_gpu_mb: share(gpu, 50),
                gpu_margin_mb: share(gpu, 50).max(1024),
                cache_ram_mb: 256,
                idle: Duration::from_secs(3 * 60),
                threads: half_cores.min(4),
            },
            Level::Standard => Self {
                resident_cpu_mb: share(memory, 15).clamp(1536, 4096),
                resident_gpu_mb: share(gpu, 20),
                on_demand_cpu_mb: share(memory, 35).min(available(2048)),
                on_demand_gpu_mb: share(gpu, 65),
                gpu_margin_mb: share(gpu, 35).max(1024),
                cache_ram_mb: 512,
                idle: Duration::from_secs(10 * 60),
                threads: half_cores.min(6),
            },
            Level::Generous => Self {
                resident_cpu_mb: share(memory, 20),
                resident_gpu_mb: share(gpu, 35),
                on_demand_cpu_mb: share(memory, 50).min(available(1024)),
                on_demand_gpu_mb: share(gpu, 85),
                gpu_margin_mb: share(gpu, 15).max(1024),
                cache_ram_mb: 1024,
                idle: Duration::from_secs(30 * 60),
                threads: half_cores,
            },
        };
        // Unified memory and integrated graphics draw from one pool: the GPU
        // share comes out of the CPU's.
        if hardware.shared_memory() {
            budget.resident_gpu_mb = budget.resident_gpu_mb.min(budget.resident_cpu_mb);
            budget.on_demand_gpu_mb = budget.on_demand_gpu_mb.min(budget.on_demand_cpu_mb);
        }
        budget
    }

    /// Everything on-demand models may hold at once. Each placement is held to
    /// its own ceiling, so the servers weigh the two halves separately.
    #[cfg_attr(
        not(test),
        allow(dead_code, reason = "the servers weigh each placement separately")
    )]
    pub(crate) fn on_demand_mb(&self) -> u64 {
        self.on_demand_cpu_mb + self.on_demand_gpu_mb
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local::hardware::Gpu;

    fn machine(memory_gb: u64, gpu_gb: u64) -> Hardware {
        Hardware {
            os: "windows".into(),
            arch: "x86_64".into(),
            memory_mb: memory_gb * 1024,
            available_mb: memory_gb * 1024 / 2,
            cpus: 16,
            gpus: vec![Gpu {
                name: "GPU".into(),
                vendor: crate::local::hardware::Vendor::Nvidia,
                memory_mb: gpu_gb * 1024,
                free_mb: gpu_gb * 1024,
                integrated: false,
            }],
            ..Hardware::default()
        }
    }

    #[test]
    fn the_light_level_weighs_like_an_ordinary_application() {
        let budget = Budget::of(&machine(16, 8), Level::Light);
        assert_eq!(budget.resident_gpu_mb, 0);
        assert!(budget.resident_cpu_mb <= 2048);
        assert_eq!(budget.on_demand_cpu_mb, 4096);
        assert_eq!(budget.on_demand_gpu_mb, 4096);
        assert_eq!(budget.threads, 4);
        assert_eq!(budget.cache_ram_mb, 256);
        // A large machine does not raise the resident ceiling.
        assert_eq!(
            Budget::of(&machine(128, 24), Level::Light).resident_cpu_mb,
            2048
        );
    }

    #[test]
    fn higher_levels_allow_more_and_keep_models_longer() {
        let hardware = machine(32, 24);
        let budgets: Vec<_> = Level::ALL
            .into_iter()
            .map(|level| Budget::of(&hardware, level))
            .collect();
        for pair in budgets.windows(2) {
            assert!(pair[0].resident_cpu_mb <= pair[1].resident_cpu_mb);
            assert!(pair[0].on_demand_gpu_mb < pair[1].on_demand_gpu_mb);
            assert!(pair[0].idle < pair[1].idle);
            assert!(pair[0].gpu_margin_mb > pair[1].gpu_margin_mb);
            assert!(pair[0].cache_ram_mb < pair[1].cache_ram_mb);
        }
        // Free memory caps what on-demand models may take.
        assert_eq!(budgets[2].on_demand_cpu_mb, 16 * 1024 - 1024);
        assert_eq!(
            budgets[0].on_demand_mb(),
            budgets[0].on_demand_cpu_mb + budgets[0].on_demand_gpu_mb
        );
    }

    #[test]
    fn integrated_graphics_share_the_memory_budget() {
        let mut hardware = machine(16, 8);
        hardware.gpus[0].integrated = true;
        for level in Level::ALL {
            let budget = Budget::of(&hardware, level);
            assert!(budget.resident_gpu_mb <= budget.resident_cpu_mb);
            assert!(budget.on_demand_gpu_mb <= budget.on_demand_cpu_mb);
        }
    }

    #[test]
    fn levels_round_trip_by_name() {
        for level in Level::ALL {
            assert_eq!(Level::parse(level.name()), Some(level));
        }
        assert_eq!(Level::parse("max"), None);
    }
}
