//! Which local build and models suit a machine. Pure: the same hardware and
//! wishes always give the same plan.
use super::{
    budget::{Budget, Level},
    catalog::{Engine, MODELS, Spec, Use},
    hardware::{Backend, Hardware, Vendor},
};

/// A chat or vision model larger than this is too slow for interactive use on
/// a CPU.
const CPU_MODEL_LIMIT_MB: u64 = 5000;
/// Speech is transcribed again and again while the person talks, so on a
/// CPU it gets a smaller model than this.
const CPU_SPEECH_LIMIT_MB: u64 = 1500;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Choice {
    pub purpose: Use,
    pub model: &'static Spec,
    /// Whether the model is offloaded to the accelerator.
    pub gpu: bool,
    /// Whether the model stays loaded while its feature is on.
    pub resident: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Plan {
    pub backend: Backend,
    /// The builds this machine can run, the recommended one first.
    pub backends: Vec<Backend>,
    pub budget: Budget,
    pub choices: Vec<Choice>,
    pub download_mb: u64,
    pub notes: Vec<String>,
}

/// The llama.cpp builds the machine can run, the recommended one first and
/// the CPU build last.
///
/// NVIDIA cards run CUDA when the driver is new enough. AMD and Intel GPUs
/// run Vulkan, which needs nothing beyond the graphics driver; ROCm (AMD,
/// with the HIP runtime) and SYCL (Intel, on Windows where the build carries
/// its own runtime) are offered beside it.
pub(crate) fn backends(hardware: &Hardware) -> Vec<Backend> {
    let x86 = hardware.arch == "x86_64";
    let os = hardware.os.as_str();
    let mut list = Vec::new();
    if os == "macos" {
        if hardware.unified {
            list.push(Backend::Metal);
        }
        list.push(Backend::Cpu);
        return list;
    }
    if !matches!(os, "windows" | "linux") {
        return vec![Backend::Cpu];
    }
    let primary = hardware.primary_gpu();
    let vendor = primary.map(|gpu| gpu.vendor);
    let cuda = |minimum| hardware.cuda.is_some_and(|version| version >= minimum);
    let cuda_minimum = if os == "windows" { (12, 4) } else { (12, 8) };
    if vendor == Some(Vendor::Nvidia) && x86 && cuda(cuda_minimum) {
        list.push(Backend::Cuda);
    }
    if hardware.vulkan {
        list.push(Backend::Vulkan);
    }
    let discrete = primary.is_some_and(|gpu| !gpu.integrated);
    if vendor == Some(Vendor::Amd) && x86 && discrete && hardware.hip {
        list.push(Backend::Rocm);
    }
    if vendor == Some(Vendor::Intel) && x86 && os == "windows" {
        list.push(Backend::Sycl);
    }
    list.push(Backend::Cpu);
    list
}

/// The build to fall back to when `backend`'s finds no GPU on this machine.
pub(crate) fn fallback(hardware: &Hardware, backend: Backend) -> Option<Backend> {
    let list = backends(hardware);
    match backend {
        Backend::Cpu => None,
        Backend::Rocm | Backend::Sycl if list.contains(&Backend::Vulkan) => Some(Backend::Vulkan),
        _ => Some(Backend::Cpu),
    }
}

/// The build `engine` uses where llama.cpp uses `backend`: whisper.cpp
/// publishes CUDA builds for Windows only and CPU builds otherwise, and
/// speech.cpp publishes Vulkan builds for the desktop systems, Metal for
/// Apple silicon and CPU builds for Linux.
pub(crate) fn engine_backend(engine: Engine, hardware: &Hardware, backend: Backend) -> Backend {
    let desktop = matches!(hardware.os.as_str(), "windows" | "linux") && hardware.arch == "x86_64";
    match engine {
        Engine::Llama => backend,
        Engine::Whisper if backend == Backend::Cuda && hardware.os == "windows" => Backend::Cuda,
        Engine::Whisper => Backend::Cpu,
        Engine::Speech
            if hardware.os == "macos"
                && hardware.arch == "aarch64"
                && backend == Backend::Metal =>
        {
            Backend::Metal
        }
        Engine::Speech if desktop && (backend == Backend::Vulkan || hardware.vulkan) => {
            Backend::Vulkan
        }
        Engine::Speech => Backend::Cpu,
        // VOICEVOX's CPU build is the one its authors recommend.
        Engine::Voicevox => Backend::Cpu,
    }
}

/// What is left of each budget while models are placed.
#[derive(Clone, Copy)]
struct Pools {
    resident_cpu: u64,
    resident_gpu: u64,
    on_demand_cpu: u64,
    on_demand_gpu: u64,
    unified: bool,
    /// whisper.cpp has a GPU build here.
    whisper_gpu: bool,
    /// speech.cpp has a GPU build here.
    speech_gpu: bool,
}

impl Pools {
    fn of(hardware: &Hardware, backend: Backend, budget: &Budget) -> Self {
        let gpu = |mb| if backend == Backend::Cpu { 0 } else { mb };
        Self {
            resident_cpu: budget.resident_cpu_mb,
            resident_gpu: gpu(budget.resident_gpu_mb),
            on_demand_cpu: budget.on_demand_cpu_mb,
            on_demand_gpu: gpu(budget.on_demand_gpu_mb),
            unified: hardware.shared_memory(),
            whisper_gpu: engine_backend(Engine::Whisper, hardware, backend) != Backend::Cpu,
            speech_gpu: engine_backend(Engine::Speech, hardware, backend) != Backend::Cpu,
        }
    }

    /// Takes room for `spec` in the resident or on-demand budget, on the
    /// accelerator when it fits there.
    fn place(&mut self, spec: &Spec, resident: bool) -> Option<bool> {
        let unified = self.unified;
        let (cpu, gpu) = if resident {
            (&mut self.resident_cpu, &mut self.resident_gpu)
        } else {
            (&mut self.on_demand_cpu, &mut self.on_demand_gpu)
        };
        let gpu_build = match spec.engine {
            Engine::Llama => true,
            Engine::Whisper => self.whisper_gpu,
            Engine::Speech => self.speech_gpu,
            Engine::Voicevox => false,
        };
        if gpu_build && spec.memory_mb <= *gpu {
            *gpu -= spec.memory_mb;
            // Unified memory is one pool.
            if unified {
                *cpu = cpu.saturating_sub(spec.memory_mb);
            }
            return Some(true);
        }
        let heavy = spec.serves(Use::Chat) || spec.serves(Use::Vision);
        let too_slow = (heavy && spec.memory_mb > CPU_MODEL_LIMIT_MB)
            || (spec.serves(Use::Speech) && spec.memory_mb > CPU_SPEECH_LIMIT_MB);
        if spec.memory_mb <= *cpu && !too_slow {
            *cpu -= spec.memory_mb;
            if unified {
                *gpu = gpu.saturating_sub(spec.memory_mb);
            }
            return Some(false);
        }
        None
    }

    fn fits(&self, spec: &Spec, resident: bool) -> bool {
        let mut trial = *self;
        trial.place(spec, resident).is_some()
    }
}

/// Plans `wanted` uses for `hardware` within `level`'s budget. `forced` pins
/// a model to a use; it is kept even when it does not fit, with a note saying
/// so.
pub(crate) fn plan(
    hardware: &Hardware,
    level: Level,
    wanted: &[Use],
    forced: &[(Use, &'static Spec)],
) -> Plan {
    let backends = backends(hardware);
    let backend = backends[0];
    let budget = Budget::of(hardware, level);
    let mut pools = Pools::of(hardware, backend, &budget);
    let mut choices: Vec<Choice> = Vec::new();
    let mut notes = Vec::new();
    let mut wanted = wanted.to_vec();
    wanted.sort_unstable();
    wanted.dedup();
    for purpose in wanted {
        let resident = purpose.resident();
        if let Some((_, model)) = forced.iter().find(|(use_, _)| *use_ == purpose) {
            if let Some(shared) = choices.iter().find(|choice| choice.model.id == model.id) {
                choices.push(Choice { purpose, ..*shared });
                continue;
            }
            let gpu = pools.place(model, resident).unwrap_or_else(|| {
                notes.push(format!(
                    "{} は資源レベルの目安を超えるため、使うときに他のモデルと入れ替えます。",
                    model.label
                ));
                false
            });
            choices.push(Choice {
                purpose,
                model,
                gpu,
                resident,
            });
            continue;
        }
        // A vision model that also chats serves the head unless a larger
        // dedicated model fits the on-demand budget.
        if purpose == Use::Chat
            && let Some(vision) = choices
                .iter()
                .find(|choice| choice.purpose == Use::Vision && choice.model.serves(Use::Chat))
                .copied()
        {
            let larger = best(purpose, |spec| {
                spec.memory_mb > vision.model.memory_mb && pools.fits(spec, false)
            });
            match larger {
                Some(model) => {
                    let gpu = pools.place(model, false).unwrap_or(false);
                    choices.push(Choice {
                        purpose,
                        model,
                        gpu,
                        resident: false,
                    });
                }
                None => choices.push(Choice { purpose, ..vision }),
            }
            continue;
        }
        match best(purpose, |spec| pools.fits(spec, resident)) {
            Some(model) => {
                let gpu = pools.place(model, resident).unwrap_or(false);
                choices.push(Choice {
                    purpose,
                    model,
                    gpu,
                    resident,
                });
            }
            None => notes.push(match purpose {
                Use::Chat => "この資源レベルでは対話用のローカルモデルが収まらないため、クラウドのモデルをおすすめします。".into(),
                Use::Vision => "この資源レベルでは「目」のローカルモデルが収まりません。資源レベルを上げると使えます。".into(),
                Use::Embedding => "この資源レベルでは埋め込みモデルが収まりません。".into(),
                Use::Speech => "この資源レベルでは音声認識モデルが収まりません。".into(),
                Use::Synthesis => "この資源レベルでは音声合成エンジンが収まりません。".into(),
            }),
        }
    }
    notes.insert(0, placement_note(hardware, backend, &choices));
    let mut seen = Vec::new();
    let download_mb = choices
        .iter()
        .filter(|choice| {
            let fresh = !seen.contains(&choice.model.id);
            seen.push(choice.model.id);
            fresh
        })
        .map(|choice| choice.model.download_mb())
        .sum();
    Plan {
        backend,
        backends,
        budget,
        choices,
        download_mb,
        notes,
    }
}

fn placement_note(hardware: &Hardware, backend: Backend, choices: &[Choice]) -> String {
    let uses_gpu = choices.iter().any(|choice| choice.gpu);
    let idle_gpu = if choices.iter().any(|choice| choice.gpu && choice.resident) {
        ""
    } else {
        "常駐するモデルは CPU に置き、GPU は使うときだけ占有します。"
    };
    match hardware.primary_gpu() {
        Some(gpu) if backend != Backend::Cpu && uses_gpu && gpu.integrated => format!(
            "{} を {} で使います。内蔵 GPU はメインメモリを分け合うため、メモリの予算の内で使います。{idle_gpu}",
            gpu.name,
            backend.label()
        ),
        Some(gpu) if backend != Backend::Cpu && uses_gpu && gpu.memory_mb > 0 => format!(
            "{}（{:.1} GB）を {} で使います。{idle_gpu}",
            gpu.name,
            gpu.memory_mb as f64 / 1024.0,
            backend.label()
        ),
        Some(gpu) if backend != Backend::Cpu && gpu.memory_mb == 0 => format!(
            "{} の GPU メモリは導入後に {} で確認します。それまでは CPU に置く前提で選んでいます。",
            gpu.name,
            backend.label()
        ),
        _ if backend != Backend::Cpu && uses_gpu => format!(
            "{} で GPU を使います。GPU のメモリは導入後に確認します。",
            backend.label()
        ),
        _ => "GPU を使わず CPU で動かします。".into(),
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
    use crate::local::{
        catalog::spec,
        hardware::{Gpu, Vendor},
    };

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
                    vendor: if nvidia {
                        Vendor::Nvidia
                    } else if os == "macos" {
                        Vendor::Apple
                    } else {
                        Vendor::Amd
                    },
                    memory_mb: gb * 1024,
                    free_mb: gb * 1024,
                    integrated: false,
                })
                .into_iter()
                .collect(),
            vulkan: gpu_gb.is_some(),
            cuda: nvidia.then_some((12, 8)),
            unified: os == "macos",
            hip: false,
            disk_free_mb: 100_000,
        }
    }

    fn chosen(plan: &Plan, purpose: Use) -> Option<&'static str> {
        plan.choices
            .iter()
            .find(|choice| choice.purpose == purpose)
            .map(|choice| choice.model.id)
    }

    /// Resident models never exceed their budget, counting a shared model once.
    fn resident_within_budget(plan: &Plan) {
        let mut seen = Vec::new();
        let (mut cpu, mut gpu) = (0, 0);
        for choice in plan.choices.iter().filter(|choice| choice.resident) {
            if seen.contains(&choice.model.id) {
                continue;
            }
            seen.push(choice.model.id);
            if choice.gpu {
                gpu += choice.model.memory_mb;
            } else {
                cpu += choice.model.memory_mb;
            }
        }
        assert!(cpu <= plan.budget.resident_cpu_mb, "{plan:?}");
        assert!(gpu <= plan.budget.resident_gpu_mb, "{plan:?}");
    }

    #[test]
    fn a_small_cpu_machine_keeps_only_a_light_embedding_resident() {
        let plan = plan(&machine("linux", 8, None, false), Level::Light, ALL, &[]);
        resident_within_budget(&plan);
        assert_eq!(plan.backend, Backend::Cpu);
        assert!(plan.choices.iter().all(|choice| !choice.gpu));
        assert_eq!(chosen(&plan, Use::Embedding), Some("embeddinggemma-2"));
        assert_eq!(chosen(&plan, Use::Vision), None);
        assert_eq!(chosen(&plan, Use::Chat), None);
        assert!(chosen(&plan, Use::Speech).is_some());
        assert!(plan.notes.iter().any(|note| note.contains("クラウド")));
        assert!(
            plan.notes
                .iter()
                .any(|note| note.contains("資源レベルを上げる"))
        );
    }

    #[test]
    fn the_light_level_holds_no_gpu_memory_while_idle() {
        let plan = plan(
            &machine("windows", 16, Some(8), true),
            Level::Light,
            ALL,
            &[],
        );
        resident_within_budget(&plan);
        assert_eq!(plan.backend, Backend::Cuda);
        assert!(
            plan.choices
                .iter()
                .filter(|choice| choice.resident)
                .all(|choice| !choice.gpu)
        );
        assert_eq!(chosen(&plan, Use::Embedding), Some("embeddinggemma-2"));
        assert_eq!(chosen(&plan, Use::Vision), Some("qwen3.5-0.8b"));
        // The head loads on the GPU when asked and fits half of it.
        let chat = plan
            .choices
            .iter()
            .find(|choice| choice.purpose == Use::Chat)
            .expect("a chat model");
        assert!(chat.gpu && !chat.resident);
        assert!(chat.model.memory_mb <= 4096);
    }

    #[test]
    fn a_generous_level_on_a_large_card_runs_larger_models() {
        let hardware = machine("windows", 32, Some(24), true);
        let light = plan(&hardware, Level::Light, ALL, &[]);
        let generous = plan(&hardware, Level::Generous, ALL, &[]);
        resident_within_budget(&light);
        resident_within_budget(&generous);
        let size = |plan: &Plan, purpose| {
            chosen(plan, purpose)
                .and_then(spec)
                .map_or(0, |spec| spec.memory_mb)
        };
        assert!(size(&generous, Use::Vision) > size(&light, Use::Vision));
        assert!(size(&generous, Use::Chat) >= size(&light, Use::Chat));
        assert!(
            generous
                .choices
                .iter()
                .any(|choice| choice.resident && choice.gpu)
        );
    }

    #[test]
    fn linux_nvidia_with_a_recent_driver_uses_cuda() {
        let plan = plan(
            &machine("linux", 16, Some(8), true),
            Level::Light,
            &[Use::Vision],
            &[],
        );
        assert_eq!(plan.backend, Backend::Cuda);
        let mut old = machine("linux", 16, Some(8), true);
        old.cuda = Some((12, 4));
        assert_eq!(backends(&old)[0], Backend::Vulkan);
    }

    #[test]
    fn whisper_takes_the_gpu_only_where_it_has_a_gpu_build() {
        let whisper_gpu = |os, nvidia| {
            let hardware = machine(os, 16, Some(8), nvidia);
            let backend = backends(&hardware)[0];
            let budget = Budget::of(&hardware, Level::Light);
            Pools::of(&hardware, backend, &budget).whisper_gpu
        };
        assert!(whisper_gpu("windows", true));
        // whisper.cpp publishes no CUDA build for Linux and no Vulkan build.
        assert!(!whisper_gpu("linux", true));
        assert!(!whisper_gpu("windows", false));
    }

    #[test]
    fn amd_and_intel_gpus_run_vulkan_with_their_own_builds_offered() {
        let mut amd = machine("linux", 32, Some(16), false);
        assert_eq!(backends(&amd), [Backend::Vulkan, Backend::Cpu]);
        amd.hip = true;
        assert_eq!(
            backends(&amd),
            [Backend::Vulkan, Backend::Rocm, Backend::Cpu]
        );
        assert_eq!(fallback(&amd, Backend::Rocm), Some(Backend::Vulkan));
        let plan = plan(&amd, Level::Light, &[Use::Chat], &[]);
        assert!(plan.choices[0].gpu, "{plan:?}");
        // An APU's graphics share system memory, and ROCm is not offered.
        amd.gpus[0].integrated = true;
        assert_eq!(backends(&amd), [Backend::Vulkan, Backend::Cpu]);

        let mut intel = machine("windows", 16, Some(12), false);
        intel.gpus[0].vendor = Vendor::Intel;
        assert_eq!(
            backends(&intel),
            [Backend::Vulkan, Backend::Sycl, Backend::Cpu]
        );
        intel.os = "linux".into();
        assert_eq!(backends(&intel), [Backend::Vulkan, Backend::Cpu]);
        intel.vulkan = false;
        assert_eq!(fallback(&intel, Backend::Sycl), Some(Backend::Cpu));
    }

    #[test]
    fn speech_runs_vulkan_on_the_desktop_and_metal_on_apple_silicon() {
        let metal = machine("macos", 16, Some(10), false);
        assert_eq!(
            engine_backend(Engine::Speech, &metal, Backend::Metal),
            Backend::Metal
        );
        let amd = machine("linux", 16, Some(8), false);
        assert_eq!(
            engine_backend(Engine::Speech, &amd, Backend::Vulkan),
            Backend::Vulkan
        );
        // The machine's Vulkan support is enough; the placement's build is
        // not required to be Vulkan itself.
        assert_eq!(
            engine_backend(Engine::Speech, &amd, Backend::Cpu),
            Backend::Vulkan
        );
        let mut nvidia = machine("windows", 16, Some(8), true);
        assert_eq!(
            engine_backend(Engine::Speech, &nvidia, Backend::Cuda),
            Backend::Vulkan
        );
        nvidia.vulkan = false;
        assert_eq!(
            engine_backend(Engine::Speech, &nvidia, Backend::Cuda),
            Backend::Cpu
        );
        let cpu = machine("linux", 8, None, false);
        assert_eq!(
            engine_backend(Engine::Speech, &cpu, Backend::Cpu),
            Backend::Cpu
        );
    }

    #[test]
    fn speech_takes_the_gpu_wherever_it_has_a_gpu_build() {
        let speech_gpu = |os, nvidia| {
            let hardware = machine(os, 16, Some(8), nvidia);
            let backend = backends(&hardware)[0];
            let budget = Budget::of(&hardware, Level::Light);
            Pools::of(&hardware, backend, &budget).speech_gpu
        };
        assert!(speech_gpu("windows", true));
        assert!(speech_gpu("linux", false));
        assert!(speech_gpu("macos", false));
        // A machine without a GPU has no build to take.
        let hardware = machine("linux", 16, None, false);
        let budget = Budget::of(&hardware, Level::Light);
        assert!(!Pools::of(&hardware, Backend::Cpu, &budget).speech_gpu);
    }

    #[test]
    fn speech_runs_on_any_gpu_through_speech_cpp_and_stays_small_on_a_cpu() {
        for (os, nvidia) in [("linux", false), ("windows", false), ("macos", false)] {
            let plan = plan(
                &machine(os, 16, Some(8), nvidia),
                Level::Light,
                &[Use::Speech],
                &[],
            );
            let choice = plan.choices[0];
            assert_eq!(
                choice.model.id, "parakeet-tdt-ctc-0.6b-ja-dialogue",
                "{os}: {plan:?}"
            );
            assert_eq!(choice.model.engine, Engine::Speech, "{os}");
            assert!(choice.gpu, "{os}: {plan:?}");
        }
        let plan = plan(
            &machine("linux", 16, None, false),
            Level::Generous,
            &[Use::Speech],
            &[],
        );
        let choice = plan.choices[0];
        assert!(!choice.gpu);
        // Interim transcriptions repeat while the person talks, so the
        // larger Qwen3-ASR stays off a CPU.
        assert!(choice.model.memory_mb <= CPU_SPEECH_LIMIT_MB, "{plan:?}");
        assert_ne!(choice.model.id, "qwen3-asr-1.7b");
    }

    #[test]
    fn apple_silicon_runs_metal_on_one_memory_pool() {
        let plan = plan(
            &machine("macos", 16, Some(10), false),
            Level::Standard,
            ALL,
            &[],
        );
        resident_within_budget(&plan);
        assert_eq!(plan.backend, Backend::Metal);
        let total: u64 = plan
            .choices
            .iter()
            .filter(|choice| !choice.resident)
            .map(|choice| choice.model.memory_mb)
            .sum();
        assert!(total <= plan.budget.on_demand_cpu_mb);
    }

    #[test]
    fn a_shared_model_is_downloaded_once_and_a_forced_one_is_kept_with_a_note() {
        let shared = spec("gemma-4-e2b").expect("catalog");
        let plan = plan(
            &machine("windows", 16, Some(6), true),
            Level::Light,
            &[Use::Vision, Use::Chat],
            &[(Use::Vision, shared)],
        );
        let ids: Vec<_> = plan.choices.iter().map(|choice| choice.model.id).collect();
        if ids[0] == ids[1] {
            assert_eq!(plan.download_mb, shared.download_mb());
        }
        let huge = spec("qwen3.6-35b-a3b").expect("catalog");
        let forced = super::plan(
            &machine("linux", 8, None, false),
            Level::Light,
            &[Use::Chat],
            &[(Use::Chat, huge)],
        );
        assert_eq!(chosen(&forced, Use::Chat), Some("qwen3.6-35b-a3b"));
        assert!(forced.notes.iter().any(|note| note.contains("入れ替え")));
    }
}
