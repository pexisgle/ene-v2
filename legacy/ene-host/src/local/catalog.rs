//! What the host can install and run on its own: the engines, the builds of
//! each, and the models they serve. Every file is pinned by its size and
//! SHA-256, so a download either is that exact file or is refused.

mod builds;
mod models;

use super::{
    budget::Budget,
    machine::{MIB, Machine},
};
use ene_rpc::{ModelKind, ResourceLevel, model_selection::Role};
use ene_sidecar::download::Pinned;
use std::borrow::Cow;

pub(crate) use builds::BUILDS;
pub(crate) use models::MODELS;

/// The local server a model runs in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Engine {
    /// `llama-server` from llama.cpp: chat, vision, embeddings and the
    /// speech models it hears through an audio projector.
    Llama,
    /// `whisper-server` from whisper.cpp: transcription.
    Whisper,
    /// `speech serve` from speech.cpp: Japanese transcription.
    Speech,
    /// The VOICEVOX engine: Japanese speech synthesis, every voice in one
    /// build.
    Voicevox,
}

/// What the host must know about an engine to start and reach it.
pub(crate) struct Profile {
    pub name: &'static str,
    /// The executable that serves its models, without the platform's suffix.
    pub program: &'static str,
    /// The arguments that make it serve, before those of the model.
    pub serve: &'static [&'static str],
    /// The arguments that make it print its version and exit, which shows that
    /// a downloaded build runs here. Empty for one without that mode.
    pub version: &'static [&'static str],
    /// The environment variable that points at an operator-supplied server.
    pub override_var: &'static str,
    /// Whether the server requires an API key; the others use loopback alone.
    pub takes_key: bool,
    /// The path that answers whether the server is up.
    pub health_path: &'static str,
    /// The path the API a model is reached through starts at.
    pub api_path: &'static str,
}

impl Engine {
    pub(crate) const ALL: [Self; 4] = [Self::Llama, Self::Whisper, Self::Speech, Self::Voicevox];

    pub(crate) fn profile(self) -> &'static Profile {
        match self {
            Self::Llama => &Profile {
                name: "llama.cpp",
                program: "llama-server",
                serve: &[],
                version: &["--version"],
                override_var: "ENE_HOST_LLAMA_SERVER",
                takes_key: true,
                health_path: "/health",
                api_path: "/v1",
            },
            Self::Whisper => &Profile {
                name: "whisper.cpp",
                program: "whisper-server",
                serve: &[],
                version: &[],
                override_var: "ENE_HOST_WHISPER_SERVER",
                takes_key: false,
                health_path: "/",
                api_path: "",
            },
            Self::Speech => &Profile {
                name: "speech.cpp",
                program: "speech",
                serve: &["serve"],
                version: &["--version"],
                override_var: "ENE_HOST_SPEECH_SERVER",
                takes_key: false,
                health_path: "/health",
                api_path: "/v1",
            },
            Self::Voicevox => &Profile {
                name: "voicevox",
                program: "run",
                serve: &[],
                version: &[],
                override_var: "ENE_HOST_VOICEVOX_ENGINE",
                takes_key: false,
                health_path: "/version",
                api_path: "",
            },
        }
    }
}

/// One prebuilt release of an engine: what it runs on, and the files it is.
pub(crate) struct Build {
    pub engine: Engine,
    /// Its version and what it computes with, which its folder is called.
    pub name: &'static str,
    /// The operating system and processor, as Rust names them.
    pub platform: (&'static str, &'static str),
    /// What it computes on, beside the processor.
    pub gpu: Option<Gpu>,
    pub files: &'static [Pinned],
}

/// What a build asks of the GPU.
pub(crate) enum Gpu {
    /// Only its ordinary graphics driver.
    Any,
    /// An NVIDIA driver that runs this CUDA version.
    Cuda(u32, u32),
}

/// The builds of `engine` that `machine` runs, the best first.
pub(super) fn builds(
    engine: Engine,
    machine: &Machine,
) -> impl Iterator<Item = &'static Build> + '_ {
    let here = (std::env::consts::OS, std::env::consts::ARCH);
    let runs = |build: &Build| match (&build.gpu, &machine.gpu) {
        (None, _) => true,
        (Some(Gpu::Any), gpu) => gpu.is_some(),
        (Some(Gpu::Cuda(major, minor)), gpu) => gpu
            .as_ref()
            .and_then(|gpu| gpu.cuda)
            .is_some_and(|newest| newest >= (*major, *minor)),
    };
    BUILDS
        .iter()
        .filter(move |build| build.engine == engine && build.platform == here && runs(build))
}

/// What a model is good for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Use {
    Embedding,
    /// The eye: describing a screen frame.
    Vision,
    /// Dialogue, work and reflection.
    Chat,
    Speech,
    Synthesis,
}

impl Use {
    /// The use behind a companion's model role.
    pub(crate) fn of(role: Role) -> Option<Self> {
        if role == Role::Perception {
            return Some(Self::Vision);
        }
        Some(match role.kind()? {
            ModelKind::Language => Self::Chat,
            ModelKind::Embedding => Self::Embedding,
            ModelKind::Transcription => Self::Speech,
            ModelKind::Synthesis => Self::Synthesis,
        })
    }

    /// Uses that run whenever their feature is on, and so stay loaded; the
    /// others load when asked and unload soon after.
    pub(crate) fn resident(self) -> bool {
        matches!(self, Self::Embedding | Self::Vision)
    }

    /// The memory of the largest model that answers fast enough on a CPU.
    fn cpu_limit_mb(self) -> u64 {
        match self {
            Self::Chat | Self::Vision => 5000,
            // It is transcribed again and again while the person talks.
            Self::Speech => 1500,
            Self::Embedding | Self::Synthesis => u64::MAX,
        }
    }
}

/// The terms a model may be used under.
pub(crate) struct License {
    pub name: &'static str,
    /// Where they can be read.
    pub url: &'static str,
}

/// One model the host can run itself.
pub(crate) struct Spec {
    pub id: &'static str,
    pub label: &'static str,
    pub engine: Engine,
    pub uses: &'static [Use],
    /// The weights, then the projector a model that sees or hears loads beside
    /// them. None for an engine that carries its own voices, like VOICEVOX.
    pub files: &'static [Pinned],
    /// Approximate memory while loaded, at the context below.
    pub memory_mb: u64,
    /// The tokens the server is started with room for.
    pub context: u32,
    /// Relative preference within a use; larger is preferred when it fits.
    pub rank: u8,
    pub license: License,
    /// Text put before a search query and before a stored document; the
    /// model was trained to expect them.
    pub query_prefix: &'static str,
    pub document_prefix: &'static str,
    /// The model thinks before answering unless told not to; the eye and a
    /// conversation want the answer at once.
    pub reasoning_off: bool,
}

impl std::fmt::Debug for Spec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.id)
    }
}

/// A model is its catalog entry.
impl PartialEq for Spec {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl Eq for Spec {}

impl Spec {
    pub(crate) fn serves(&self, purpose: Use) -> bool {
        self.uses.contains(&purpose)
    }

    pub(crate) fn download_mb(&self) -> u64 {
        size(self.files).div_ceil(MIB)
    }
}

pub(crate) fn spec(id: &str) -> Option<&'static Spec> {
    MODELS.iter().find(|spec| spec.id == id)
}

/// The best model for `purpose` that fits what `level` allows on `machine`, on
/// the GPU or, where it is fast enough there, on the CPU.
pub(super) fn recommended(
    machine: &Machine,
    level: ResourceLevel,
    purpose: Use,
) -> Option<&'static Spec> {
    let allowance = Budget::of(machine, level).allowance(purpose.resident());
    let on_gpu = |engine| builds(engine, machine).any(|build| build.gpu.is_some());
    MODELS
        .iter()
        .filter(|spec| spec.serves(purpose))
        .filter(|spec| {
            (spec.memory_mb <= allowance.gpu_mb && on_gpu(spec.engine))
                || spec.memory_mb <= allowance.cpu_mb.min(purpose.cpu_limit_mb())
        })
        .max_by_key(|spec| spec.rank)
}

/// The bytes `files` are together.
pub(super) fn size(files: &[Pinned]) -> u64 {
    files.iter().map(|file| file.size).sum()
}

const fn file(url: &'static str, size: u64, sha256: &'static str) -> Pinned {
    Pinned {
        url: Cow::Borrowed(url),
        size,
        sha256: Cow::Borrowed(sha256),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local::machine::{Gpu, machine};
    use std::collections::BTreeSet;

    /// Every file is pinned to bytes that never change under its URL, and a
    /// build of a platform is found by its name alone.
    #[test]
    fn every_entry_is_pinned_and_has_its_own_name() {
        let models = MODELS.iter().flat_map(|spec| spec.files);
        for file in models.chain(BUILDS.iter().flat_map(|build| build.files)) {
            assert!(file.url.starts_with("https://"), "{}", file.url);
            assert!(file.size > 0, "{}", file.url);
            let digest = file.sha256.as_bytes();
            let hex = |byte: &u8| matches!(byte, b'0'..=b'9' | b'a'..=b'f');
            assert!(digest.len() == 64 && digest.iter().all(hex), "{}", file.url);
        }
        let ids: BTreeSet<_> = MODELS.iter().map(|spec| spec.id).collect();
        assert_eq!(ids.len(), MODELS.len());
        let names: BTreeSet<_> = BUILDS
            .iter()
            .map(|build| (build.engine, build.platform, build.name))
            .collect();
        assert_eq!(names.len(), BUILDS.len());
    }

    #[test]
    fn a_machine_without_a_gpu_runs_a_build_of_every_engine() {
        for engine in Engine::ALL {
            let names: Vec<_> = builds(engine, &machine(8, None))
                .map(|build| build.name)
                .collect();
            assert!(
                matches!(&names[..], [only] if only.ends_with("-cpu")),
                "{names:?}"
            );
        }
    }

    #[test]
    fn a_gpu_brings_the_builds_its_driver_runs_before_the_others() {
        let names = |engine, cuda| -> Vec<_> {
            let mut machine = machine(16, Some(8));
            machine.gpu = machine.gpu.map(|gpu| Gpu { cuda, ..gpu });
            builds(engine, &machine)
                .map(|build| build.name.split_once('-').map_or("", |(_, on)| on))
                .collect()
        };
        assert_eq!(names(Engine::Llama, None), ["vulkan", "cpu"]);
        assert_eq!(names(Engine::Llama, Some((12, 0))), ["vulkan", "cpu"]);
        let newest = names(Engine::Llama, Some((13, 5)));
        assert_eq!(newest.first(), Some(&"cuda-13.5"));
        assert_eq!(names(Engine::Voicevox, Some((13, 5))), ["cpu"]);
    }

    #[test]
    fn a_small_machine_gets_an_embedding_and_speech_but_no_eye_or_chat() {
        let machine = machine(8, None);
        let chosen =
            |purpose| recommended(&machine, ResourceLevel::Light, purpose).map(|spec| spec.id);
        assert_eq!(chosen(Use::Embedding), Some("embeddinggemma-2"));
        let speech = recommended(&machine, ResourceLevel::Light, Use::Speech);
        assert!(speech.is_some_and(|spec| spec.memory_mb <= Use::Speech.cpu_limit_mb()));
        assert_eq!(chosen(Use::Vision), None);
        assert_eq!(chosen(Use::Chat), None);
    }

    #[test]
    fn a_card_brings_larger_models_and_a_higher_level_larger_ones_still() {
        let size = |memory_gb, gpu_gb, level, purpose| {
            let machine = machine(memory_gb, Some(gpu_gb));
            recommended(&machine, level, purpose).map_or(0, |spec| spec.memory_mb)
        };
        let chat = size(16, 8, ResourceLevel::Light, Use::Chat);
        assert!(chat > 0 && chat <= 4096, "{chat}");
        for purpose in [Use::Vision, Use::Chat] {
            assert!(
                size(32, 24, ResourceLevel::Generous, purpose)
                    > size(32, 24, ResourceLevel::Light, purpose),
                "{purpose:?}"
            );
        }
    }
}
