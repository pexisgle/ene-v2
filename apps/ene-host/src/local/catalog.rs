//! The engines and models the host can install on its own.
//!
//! Every file names its source repository and revision. A `sha256` written here
//! is enforced; without one, the digest the source publishes for that exact
//! revision is fetched before the download and enforced instead.

/// The local server a model runs in.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Engine {
    /// `llama-server` from llama.cpp: chat, vision and embeddings.
    Llama,
    /// `whisper-server` from whisper.cpp: transcription.
    Whisper,
}

impl Engine {
    pub(crate) const ALL: [Self; 2] = [Self::Llama, Self::Whisper];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Llama => "llama.cpp",
            Self::Whisper => "whisper.cpp",
        }
    }

    /// The GitHub repository whose releases carry the prebuilt servers.
    pub(crate) fn repository(self) -> &'static str {
        match self {
            Self::Llama => "ggml-org/llama.cpp",
            Self::Whisper => "ggml-org/whisper.cpp",
        }
    }

    /// The server executable's file stem inside a release archive.
    pub(crate) fn server(self) -> &'static str {
        match self {
            Self::Llama => "llama-server",
            Self::Whisper => "whisper-server",
        }
    }

    /// The environment variable that points at an operator-supplied server.
    pub(crate) fn override_var(self) -> &'static str {
        match self {
            Self::Llama => "ENE_HOST_LLAMA_SERVER",
            Self::Whisper => "ENE_HOST_WHISPER_SERVER",
        }
    }
}

/// What a model is good for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum Use {
    Embedding,
    /// The eye: describing a screen frame.
    Vision,
    /// Dialogue, work and reflection.
    Chat,
    Speech,
}

/// A file pinned in a Hugging Face repository.
#[derive(Clone, Copy, Debug)]
pub(crate) struct File {
    pub repo: &'static str,
    pub revision: &'static str,
    pub path: &'static str,
    pub sha256: Option<&'static str>,
}

impl File {
    pub(crate) fn name(&self) -> &'static str {
        self.path.rsplit('/').next().unwrap_or(self.path)
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Spec {
    pub id: &'static str,
    pub label: &'static str,
    pub engine: Engine,
    pub uses: &'static [Use],
    pub weights: File,
    /// The vision projector a multimodal model loads beside its weights.
    pub projector: Option<File>,
    /// Approximate size of all files.
    pub download_mb: u64,
    /// Approximate resident memory at the context below.
    pub memory_mb: u64,
    pub context: u32,
    pub dimensions: u32,
    /// Relative quality within a use; larger is better.
    pub rank: u8,
    pub license: &'static str,
    pub license_url: &'static str,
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

    pub(crate) fn files(&self) -> impl Iterator<Item = &File> {
        std::iter::once(&self.weights).chain(self.projector.as_ref())
    }
}

const fn hf(repo: &'static str, path: &'static str) -> File {
    File {
        repo,
        revision: "main",
        path,
        sha256: None,
    }
}

const GEMMA: (&str, &str) = ("Gemma Terms of Use", "https://ai.google.dev/gemma/terms");
const APACHE: (&str, &str) = ("Apache-2.0", "https://www.apache.org/licenses/LICENSE-2.0");
const MIT: (&str, &str) = ("MIT", "https://opensource.org/licenses/MIT");

macro_rules! spec {
    ($id:literal, $label:literal, $engine:ident, [$($use:ident),+], $weights:expr, $projector:expr,
     $download:literal, $memory:literal, $context:literal, $dimensions:literal, $rank:literal, $license:expr) => {
        Spec {
            id: $id,
            label: $label,
            engine: Engine::$engine,
            uses: &[$(Use::$use),+],
            weights: $weights,
            projector: $projector,
            download_mb: $download,
            memory_mb: $memory,
            context: $context,
            dimensions: $dimensions,
            rank: $rank,
            license: $license.0,
            license_url: $license.1,
        }
    };
}

pub(crate) const MODELS: &[Spec] = &[
    spec!(
        "embeddinggemma-300m",
        "EmbeddingGemma 300M",
        Llama,
        [Embedding],
        hf(
            "ggml-org/embeddinggemma-300M-GGUF",
            "embeddinggemma-300M-Q8_0.gguf"
        ),
        None,
        330,
        700,
        2048,
        768,
        1,
        GEMMA
    ),
    spec!(
        "qwen3-embedding-0.6b",
        "Qwen3 Embedding 0.6B",
        Llama,
        [Embedding],
        hf(
            "Qwen/Qwen3-Embedding-0.6B-GGUF",
            "Qwen3-Embedding-0.6B-Q8_0.gguf"
        ),
        None,
        640,
        1100,
        4096,
        1024,
        2,
        APACHE
    ),
    spec!(
        "smolvlm2-500m",
        "SmolVLM2 500M",
        Llama,
        [Vision],
        hf(
            "ggml-org/SmolVLM2-500M-Video-Instruct-GGUF",
            "SmolVLM2-500M-Video-Instruct-Q8_0.gguf"
        ),
        Some(hf(
            "ggml-org/SmolVLM2-500M-Video-Instruct-GGUF",
            "mmproj-SmolVLM2-500M-Video-Instruct-Q8_0.gguf"
        )),
        600,
        1300,
        4096,
        0,
        1,
        APACHE
    ),
    spec!(
        "gemma-3-4b",
        "Gemma 3 4B",
        Llama,
        [Vision, Chat],
        hf("ggml-org/gemma-3-4b-it-GGUF", "gemma-3-4b-it-Q4_K_M.gguf"),
        Some(hf("ggml-org/gemma-3-4b-it-GGUF", "mmproj-model-f16.gguf")),
        3300,
        4600,
        8192,
        0,
        2,
        GEMMA
    ),
    spec!(
        "qwen2.5-vl-7b",
        "Qwen2.5-VL 7B",
        Llama,
        [Vision],
        hf(
            "ggml-org/Qwen2.5-VL-7B-Instruct-GGUF",
            "Qwen2.5-VL-7B-Instruct-Q4_K_M.gguf"
        ),
        Some(hf(
            "ggml-org/Qwen2.5-VL-7B-Instruct-GGUF",
            "mmproj-Qwen2.5-VL-7B-Instruct-Q8_0.gguf"
        )),
        5500,
        7200,
        8192,
        0,
        3,
        APACHE
    ),
    spec!(
        "gemma-3-12b",
        "Gemma 3 12B",
        Llama,
        [Vision, Chat],
        hf("ggml-org/gemma-3-12b-it-GGUF", "gemma-3-12b-it-Q4_K_M.gguf"),
        Some(hf("ggml-org/gemma-3-12b-it-GGUF", "mmproj-model-f16.gguf")),
        8100,
        10_500,
        8192,
        0,
        4,
        GEMMA
    ),
    spec!(
        "qwen3-1.7b",
        "Qwen3 1.7B",
        Llama,
        [Chat],
        hf("Qwen/Qwen3-1.7B-GGUF", "Qwen3-1.7B-Q8_0.gguf"),
        None,
        1800,
        2800,
        8192,
        0,
        1,
        APACHE
    ),
    spec!(
        "qwen3-4b",
        "Qwen3 4B",
        Llama,
        [Chat],
        hf("Qwen/Qwen3-4B-GGUF", "Qwen3-4B-Q4_K_M.gguf"),
        None,
        2500,
        3800,
        8192,
        0,
        2,
        APACHE
    ),
    spec!(
        "qwen3-8b",
        "Qwen3 8B",
        Llama,
        [Chat],
        hf("Qwen/Qwen3-8B-GGUF", "Qwen3-8B-Q4_K_M.gguf"),
        None,
        5000,
        6600,
        8192,
        0,
        3,
        APACHE
    ),
    spec!(
        "qwen3-14b",
        "Qwen3 14B",
        Llama,
        [Chat],
        hf("Qwen/Qwen3-14B-GGUF", "Qwen3-14B-Q4_K_M.gguf"),
        None,
        9000,
        11_000,
        8192,
        0,
        5,
        APACHE
    ),
    spec!(
        "whisper-base",
        "Whisper base",
        Whisper,
        [Speech],
        hf("ggerganov/whisper.cpp", "ggml-base.bin"),
        None,
        148,
        400,
        0,
        0,
        1,
        MIT
    ),
    spec!(
        "whisper-small",
        "Whisper small",
        Whisper,
        [Speech],
        hf("ggerganov/whisper.cpp", "ggml-small.bin"),
        None,
        488,
        900,
        0,
        0,
        2,
        MIT
    ),
    spec!(
        "whisper-large-v3-turbo",
        "Whisper large-v3 turbo (Q5)",
        Whisper,
        [Speech],
        hf("ggerganov/whisper.cpp", "ggml-large-v3-turbo-q5_0.bin"),
        None,
        574,
        1600,
        0,
        0,
        3,
        MIT
    ),
];

pub(crate) fn spec(id: &str) -> Option<&'static Spec> {
    MODELS.iter().find(|spec| spec.id == id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_ids_are_unique_and_every_use_has_a_model() {
        let mut ids: Vec<_> = MODELS.iter().map(|spec| spec.id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), MODELS.len());
        for purpose in [Use::Embedding, Use::Vision, Use::Chat, Use::Speech] {
            assert!(
                MODELS.iter().any(|spec| spec.serves(purpose)),
                "{purpose:?}"
            );
        }
        for spec in MODELS {
            assert_eq!(
                spec.serves(Use::Embedding),
                spec.dimensions > 0,
                "{}",
                spec.id
            );
            assert_eq!(
                spec.serves(Use::Vision),
                spec.projector.is_some(),
                "{}",
                spec.id
            );
            assert_eq!(spec.serves(Use::Speech), spec.engine == Engine::Whisper);
            assert!(spec.files().all(|file| !file.path.contains("..")));
        }
    }
}
