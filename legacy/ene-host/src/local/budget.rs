//! How much of the machine the local models may hold.
//!
//! ene stays running beside everything else the person does, so its models
//! should weigh about as much as an ordinary application. Uses that run
//! whenever their feature is on (embeddings, the eye) share a small resident
//! allowance; the rest load when asked, share a larger one and unload soon
//! after.

use super::machine::Machine;
use ene_rpc::ResourceLevel;
use std::time::Duration;

/// What the models of one kind may take.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Allowance {
    /// Memory, in MiB, they may hold together on the CPU.
    pub cpu_mb: u64,
    /// Memory, in MiB, they may hold together on the GPU.
    pub gpu_mb: u64,
    /// Threads each computes with.
    pub threads: u32,
    /// How long each stays loaded after its last use.
    pub idle: Duration,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Budget {
    /// For models that stay loaded while their feature is on.
    pub resident: Allowance,
    /// For models that load when asked.
    pub on_demand: Allowance,
    /// The GPU memory, in MiB, llama.cpp leaves free when it fits a model.
    pub gpu_margin_mb: u64,
    /// Host memory, in MiB, a chat server may keep its prompt cache in, so a
    /// prefix shared by consecutive turns is not evaluated again.
    pub cache_ram_mb: u32,
}

impl Budget {
    pub(crate) fn of(machine: &Machine, level: ResourceLevel) -> Self {
        let memory = |percent: u64| machine.memory_mb * percent / 100;
        let gpu_mb = machine.gpu.as_ref().map_or(0, |gpu| gpu.memory_mb);
        let integrated = machine.gpu.as_ref().is_some_and(|gpu| gpu.integrated);
        let gpu = |percent: u64| gpu_mb * percent / 100;
        let half_cores = (machine.cpus / 2).max(1);
        let allowance = |cpu_mb: u64, gpu_mb: u64, threads: u32, idle_minutes: u64| Allowance {
            cpu_mb,
            // An integrated GPU draws from the machine's memory: its share comes
            // out of the CPU's.
            gpu_mb: if integrated {
                gpu_mb.min(cpu_mb)
            } else {
                gpu_mb
            },
            threads: threads.min(half_cores),
            idle: Duration::from_mins(idle_minutes),
        };
        // Resident models outlast short pauses at every level, and still leave
        // some time after their feature is turned off.
        let resident = |cpu_mb, gpu_mb| allowance(cpu_mb, gpu_mb, 2, 30);
        match level {
            ResourceLevel::Light => Self {
                resident: resident(memory(10).clamp(1024, 2048), 0),
                on_demand: allowance(memory(25), gpu(50), 4, 3),
                gpu_margin_mb: gpu(50).max(1024),
                cache_ram_mb: 256,
            },
            ResourceLevel::Standard => Self {
                resident: resident(memory(15).clamp(1536, 4096), gpu(20)),
                on_demand: allowance(memory(35), gpu(65), 6, 10),
                gpu_margin_mb: gpu(35).max(1024),
                cache_ram_mb: 512,
            },
            ResourceLevel::Generous => Self {
                resident: resident(memory(20), gpu(35)),
                on_demand: allowance(memory(50), gpu(85), half_cores, 30),
                gpu_margin_mb: gpu(15).max(1024),
                cache_ram_mb: 1024,
            },
        }
    }

    pub(crate) fn allowance(&self, resident: bool) -> Allowance {
        if resident {
            self.resident
        } else {
            self.on_demand
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local::machine::{Gpu, machine};

    const LEVELS: [ResourceLevel; 3] = [
        ResourceLevel::Light,
        ResourceLevel::Standard,
        ResourceLevel::Generous,
    ];

    #[test]
    fn the_light_level_weighs_like_an_ordinary_application() {
        let budget = Budget::of(&machine(16, Some(8)), ResourceLevel::Light);
        assert_eq!(budget.resident.gpu_mb, 0);
        assert!(budget.resident.cpu_mb <= 2048);
        assert_eq!(budget.on_demand.cpu_mb, 4096);
        assert_eq!(budget.on_demand.gpu_mb, 4096);
        assert_eq!(budget.on_demand.threads, 4);
        assert_eq!(budget.cache_ram_mb, 256);
        // A large machine does not raise the resident ceiling.
        assert_eq!(
            Budget::of(&machine(128, Some(24)), ResourceLevel::Light)
                .resident
                .cpu_mb,
            2048
        );
        // It is the level of a host nobody chose one for.
        assert_eq!(
            Budget::of(&machine(16, Some(8)), ResourceLevel::default()),
            budget
        );
    }

    #[test]
    fn higher_levels_allow_more_and_keep_models_longer() {
        let budgets = LEVELS.map(|level| Budget::of(&machine(32, Some(24)), level));
        for pair in budgets.windows(2) {
            assert!(pair[0].resident.cpu_mb <= pair[1].resident.cpu_mb);
            assert!(pair[0].on_demand.cpu_mb < pair[1].on_demand.cpu_mb);
            assert!(pair[0].on_demand.gpu_mb < pair[1].on_demand.gpu_mb);
            assert!(pair[0].on_demand.idle < pair[1].on_demand.idle);
            assert!(pair[0].gpu_margin_mb > pair[1].gpu_margin_mb);
            assert!(pair[0].cache_ram_mb < pair[1].cache_ram_mb);
        }
    }

    #[test]
    fn integrated_graphics_share_the_memory_budget() {
        let mut machine = machine(16, Some(24));
        machine.gpu = machine.gpu.map(|gpu| Gpu {
            integrated: true,
            ..gpu
        });
        for level in LEVELS {
            let budget = Budget::of(&machine, level);
            assert!(budget.resident.gpu_mb <= budget.resident.cpu_mb);
            assert!(budget.on_demand.gpu_mb <= budget.on_demand.cpu_mb);
        }
    }
}
