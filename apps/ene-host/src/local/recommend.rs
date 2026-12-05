//! Which local build and models suit a machine. Pure: the same hardware and
//! wishes always give the same plan.
use super::{
    catalog::{Engine, MODELS, Spec, Use},
    hardware::{Backend, Hardware},
};

/// Accelerator memory kept free for the desktop and the avatar renderer.
const GPU_HEADROOM_MB: u64 = 1024;
/// A model larger than this is too slow for interactive use on a CPU.
const CPU_MODEL_LIMIT_MB: u64 = 5000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Choice {
    pub purpose: Use,
    pub model: &'static Spec,
    /// Whether the model is offloaded to the accelerator.
    pub gpu: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Plan {
    pub backend: Backend,
    pub choices: Vec<Choice>,
    pub download_mb: u64,
    pub notes: Vec<String>,
}

/// The build the machine should run.
pub(crate) fn backend(hardware: &Hardware) -> Backend {
    let x86 = hardware.arch == "x86_64";
    match hardware.os.as_str() {
        "macos" if hardware.unified => Backend::Metal,
        "windows" if x86 && hardware.cuda.is_some_and(|major| major >= 12) => Backend::Cuda,
        "windows" | "linux" if x86 && hardware.vulkan => Backend::Vulkan,
        _ => Backend::Cpu,
    }
}

struct Pools {
    gpu: u64,
    cpu: u64,
}

impl Pools {
    fn of(hardware: &Hardware, backend: Backend) -> Self {
        let gpu = if backend == Backend::Cpu {
            0
        } else {
            hardware
                .gpus
                .iter()
                .map(|gpu| {
                    if gpu.free_mb > 0 {
                        gpu.free_mb
                    } else {
                        gpu.memory_mb
                    }
                })
                .max()
                .unwrap_or(0)
                .saturating_sub(GPU_HEADROOM_MB)
        };
        let mut cpu = (hardware.memory_mb / 2).saturating_sub(1024);
        if hardware.available_mb > 0 {
            cpu = cpu.min(hardware.available_mb.saturating_sub(512));
        }
        // Unified memory is one pool: what the GPU takes the CPU loses.
        if hardware.unified {
            cpu = cpu.saturating_sub(gpu / 2);
        }
        Self { gpu, cpu }
    }

    /// Takes room for `spec`, on the accelerator when it fits there.
    fn place(&mut self, spec: &Spec) -> Option<bool> {
        if spec.engine == Engine::Llama && spec.memory_mb <= self.gpu {
            self.gpu -= spec.memory_mb;
            return Some(true);
        }
        let heavy = spec.serves(Use::Chat) || spec.serves(Use::Vision);
        if spec.memory_mb <= self.cpu && !(heavy && spec.memory_mb > CPU_MODEL_LIMIT_MB) {
            self.cpu -= spec.memory_mb;
            return Some(false);
        }
        None
    }

    fn fits(&self, spec: &Spec) -> bool {
        let mut trial = Self {
            gpu: self.gpu,
            cpu: self.cpu,
        };
        trial.place(spec).is_some()
    }
}

/// Plans `wanted` uses for `hardware`. `forced` pins a model to a use; it is
/// kept even when it does not fit, with a note saying so.
pub(crate) fn plan(hardware: &Hardware, wanted: &[Use], forced: &[(Use, &'static Spec)]) -> Plan {
    let backend = backend(hardware);
    let mut pools = Pools::of(hardware, backend);
    let mut choices: Vec<Choice> = Vec::new();
    let mut notes = Vec::new();
    let mut wanted = wanted.to_vec();
    wanted.sort_unstable();
    wanted.dedup();
    for purpose in wanted {
        if let Some((_, model)) = forced.iter().find(|(use_, _)| *use_ == purpose) {
            if let Some(shared) = choices.iter().find(|choice| choice.model.id == model.id) {
                let gpu = shared.gpu;
                choices.push(Choice {
                    purpose,
                    model,
                    gpu,
                });
                continue;
            }
            let gpu = pools.place(model).unwrap_or_else(|| {
                notes.push(format!(
                    "{} は同時に読み込める量を超えるため、使うときに他のモデルと入れ替えます。",
                    model.label
                ));
                false
            });
            choices.push(Choice {
                purpose,
                model,
                gpu,
            });
            continue;
        }
        // A vision model that also chats serves the head unless a larger
        // dedicated model fits beside it.
        if purpose == Use::Chat
            && let Some(vision) = choices
                .iter()
                .find(|choice| choice.purpose == Use::Vision && choice.model.serves(Use::Chat))
                .copied()
        {
            let larger = best(purpose, |spec| {
                spec.memory_mb > vision.model.memory_mb && pools.fits(spec)
            });
            match larger {
                Some(model) => {
                    let gpu = pools.place(model).unwrap_or(false);
                    choices.push(Choice {
                        purpose,
                        model,
                        gpu,
                    });
                }
                None => choices.push(Choice { purpose, ..vision }),
            }
            continue;
        }
        match best(purpose, |spec| pools.fits(spec)) {
            Some(model) => {
                let gpu = pools.place(model).unwrap_or(false);
                choices.push(Choice {
                    purpose,
                    model,
                    gpu,
                });
            }
            None => notes.push(match purpose {
                Use::Chat => "この環境では対話用のローカルモデルが遅くなるため、クラウドのモデルをおすすめします。".into(),
                Use::Vision => "この環境のメモリでは「目」のローカルモデルを動かせません。".into(),
                Use::Embedding => "この環境のメモリでは埋め込みモデルを動かせません。".into(),
                Use::Speech => "この環境のメモリでは音声認識モデルを動かせません。".into(),
            }),
        }
    }
    if let Some(gpu) = hardware.gpus.iter().max_by_key(|gpu| gpu.memory_mb)
        && backend != Backend::Cpu
    {
        notes.insert(
            0,
            format!(
                "{}（{:.1} GB）で {} を使います。",
                gpu.name,
                gpu.memory_mb as f64 / 1024.0,
                backend.name().to_ascii_uppercase()
            ),
        );
    } else if backend != Backend::Cpu {
        notes.insert(
            0,
            format!(
                "{} で GPU を使います。GPU のメモリは導入後に確認します。",
                backend.name().to_ascii_uppercase()
            ),
        );
    } else {
        notes.insert(0, "GPU を使わず CPU で動かします。".into());
    }
    let mut seen = Vec::new();
    let download_mb = choices
        .iter()
        .filter(|choice| {
            let fresh = !seen.contains(&choice.model.id);
            seen.push(choice.model.id);
            fresh
        })
        .map(|choice| choice.model.download_mb)
        .sum();
    Plan {
        backend,
        choices,
        download_mb,
        notes,
    }
}

/// The best model for `purpose` that `accept` admits.
fn best(purpose: Use, accept: impl Fn(&Spec) -> bool) -> Option<&'static Spec> {
    MODELS
        .iter()
        .filter(|spec| spec.serves(purpose) && accept(spec))
        .max_by_key(|spec| spec.rank)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local::{catalog::spec, hardware::Gpu};

    const ALL: &[Use] = &[Use::Embedding, Use::Vision, Use::Chat, Use::Speech];

    fn machine(os: &str, memory_gb: u64, gpu_gb: Option<u64>, nvidia: bool) -> Hardware {
        Hardware {
            os: os.into(),
            arch: if os == "macos" { "aarch64" } else { "x86_64" }.into(),
            memory_mb: memory_gb * 1024,
            available_mb: memory_gb * 1024 * 3 / 4,
            cpus: 8,
            gpus: gpu_gb
                .map(|gb| Gpu {
                    name: "GPU".into(),
                    nvidia,
                    memory_mb: gb * 1024,
                    free_mb: gb * 1024,
                })
                .into_iter()
                .collect(),
            vulkan: gpu_gb.is_some(),
            cuda: nvidia.then_some(12),
            unified: os == "macos",
            disk_free_mb: 100_000,
        }
    }

    fn chosen(plan: &Plan, purpose: Use) -> Option<&'static str> {
        plan.choices
            .iter()
            .find(|choice| choice.purpose == purpose)
            .map(|choice| choice.model.id)
    }

    #[test]
    fn a_small_cpu_machine_gets_light_models_and_no_local_head() {
        let plan = plan(&machine("linux", 8, None, false), ALL, &[]);
        assert_eq!(plan.backend, Backend::Cpu);
        assert!(plan.choices.iter().all(|choice| !choice.gpu));
        assert_eq!(chosen(&plan, Use::Embedding), Some("qwen3-embedding-0.6b"));
        assert_eq!(chosen(&plan, Use::Vision), Some("smolvlm2-500m"));
        assert_eq!(chosen(&plan, Use::Chat), None);
        assert!(plan.notes.iter().any(|note| note.contains("クラウド")));
    }

    #[test]
    fn a_large_nvidia_card_on_windows_runs_cuda_and_bigger_models() {
        let plan = plan(&machine("windows", 32, Some(24), true), ALL, &[]);
        assert_eq!(plan.backend, Backend::Cuda);
        assert_eq!(chosen(&plan, Use::Vision), Some("gemma-3-12b"));
        // The chat model is a larger dedicated one, or the vision model itself.
        let chat = chosen(&plan, Use::Chat).expect("a chat model");
        assert!(spec(chat).is_some_and(|spec| spec.serves(Use::Chat)));
        assert!(plan.choices.iter().any(|choice| choice.gpu));
    }

    #[test]
    fn linux_nvidia_uses_vulkan_because_no_cuda_build_is_published() {
        let plan = plan(&machine("linux", 16, Some(8), true), &[Use::Vision], &[]);
        assert_eq!(plan.backend, Backend::Vulkan);
    }

    #[test]
    fn apple_silicon_runs_metal_on_unified_memory() {
        let plan = plan(&machine("macos", 16, Some(10), false), ALL, &[]);
        assert_eq!(plan.backend, Backend::Metal);
        assert!(plan.choices.iter().any(|choice| choice.gpu));
    }

    #[test]
    fn a_shared_model_is_downloaded_once_and_a_forced_one_is_kept_with_a_note() {
        let plan = plan(
            &machine("windows", 16, Some(6), true),
            &[Use::Vision, Use::Chat],
            &[],
        );
        let ids: Vec<_> = plan.choices.iter().map(|choice| choice.model.id).collect();
        if ids[0] == ids[1] {
            assert_eq!(plan.download_mb, plan.choices[0].model.download_mb);
        }
        let huge = spec("qwen3-14b").expect("catalog");
        let forced = super::plan(
            &machine("linux", 8, None, false),
            &[Use::Chat],
            &[(Use::Chat, huge)],
        );
        assert_eq!(chosen(&forced, Use::Chat), Some("qwen3-14b"));
        assert!(forced.notes.iter().any(|note| note.contains("入れ替え")));
    }
}
