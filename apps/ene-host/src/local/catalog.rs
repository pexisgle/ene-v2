//! The engines and models the host can install on its own.
//!
//! Every file is pinned to a commit of its Hugging Face repository with the
//! SHA-256 and size Hugging Face lists for it, so a download either is that
//! exact file or is refused. The values were read from the Hugging Face API
//! on 2026-12-05.

/// The local server a model runs in.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "lowercase")]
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

impl Engine {
    pub(crate) const ALL: [Self; 4] = [Self::Llama, Self::Whisper, Self::Speech, Self::Voicevox];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Llama => "llama.cpp",
            Self::Whisper => "whisper.cpp",
            Self::Speech => "speech.cpp",
            Self::Voicevox => "voicevox",
        }
    }

    /// The GitHub repository whose releases carry the prebuilt servers.
    pub(crate) fn repository(self) -> &'static str {
        match self {
            Self::Llama => "ggml-org/llama.cpp",
            Self::Whisper => "ggml-org/whisper.cpp",
            Self::Speech => "nyosegawa/speech.cpp",
            Self::Voicevox => "VOICEVOX/voicevox_engine",
        }
    }

    /// The server executable's file stem inside a release archive.
    pub(crate) fn server(self) -> &'static str {
        match self {
            Self::Llama => "llama-server",
            Self::Whisper => "whisper-server",
            Self::Speech => "speech",
            Self::Voicevox => "run",
        }
    }

    /// A combined executable that serves through a subcommand, for releases
    /// that ship no separate server.
    pub(crate) fn combined(self) -> Option<(&'static str, &'static str)> {
        match self {
            Self::Llama => Some(("llama", "serve")),
            Self::Whisper | Self::Voicevox => None,
            Self::Speech => Some(("speech", "serve")),
        }
    }

    /// The environment variable that points at an operator-supplied server.
    pub(crate) fn override_var(self) -> &'static str {
        match self {
            Self::Llama => "ENE_HOST_LLAMA_SERVER",
            Self::Whisper => "ENE_HOST_WHISPER_SERVER",
            Self::Speech => "ENE_HOST_SPEECH_SERVER",
            Self::Voicevox => "ENE_HOST_VOICEVOX_ENGINE",
        }
    }

    /// Whether the server requires an API key; the others use loopback alone.
    pub(crate) fn takes_key(self) -> bool {
        matches!(self, Self::Llama)
    }

    /// The path that answers whether the server is up.
    pub(crate) fn health_path(self) -> &'static str {
        match self {
            Self::Llama | Self::Speech => "/health",
            Self::Whisper => "/",
            Self::Voicevox => "/version",
        }
    }

    /// Whether a downloaded build is verified by running it before install.
    pub(crate) fn verifies_build(self) -> bool {
        matches!(self, Self::Llama | Self::Speech)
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
    Synthesis,
}

impl Use {
    /// Uses that run whenever their feature is on, and so stay loaded; the
    /// others load when asked and unload soon after.
    pub(crate) fn resident(self) -> bool {
        matches!(self, Self::Embedding | Self::Vision)
    }
}

/// A file pinned in a Hugging Face repository.
#[derive(Clone, Copy, Debug)]
pub(crate) struct File {
    pub repo: &'static str,
    /// A commit, so the URL always names the same bytes.
    pub revision: &'static str,
    pub path: &'static str,
    pub sha256: &'static str,
    pub size: u64,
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
    /// None for an engine that carries its own voices, like VOICEVOX.
    pub weights: Option<File>,
    /// The image or audio projector a multimodal model loads beside its
    /// weights.
    pub projector: Option<File>,
    /// Approximate resident memory at the context below.
    pub memory_mb: u64,
    pub context: u32,
    pub dimensions: u32,
    /// Relative preference within a use; larger is preferred when it fits.
    pub rank: u8,
    pub license: &'static str,
    pub license_url: &'static str,
    /// Text put before a search query and before a stored document; the
    /// model was trained to expect them.
    pub query_prefix: &'static str,
    pub document_prefix: &'static str,
    /// The model thinks before answering unless told not to; the eye and a
    /// conversation want the answer at once.
    pub reasoning_off: bool,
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
        self.weights.iter().chain(self.projector.as_ref())
    }

    pub(crate) fn download_mb(&self) -> u64 {
        self.files()
            .map(|file| file.size)
            .sum::<u64>()
            .div_ceil(MIB)
    }
}

const MIB: u64 = 1024 * 1024;

const APACHE: (&str, &str) = ("Apache-2.0", "https://www.apache.org/licenses/LICENSE-2.0");
const MIT: (&str, &str) = ("MIT", "https://opensource.org/licenses/MIT");
const CC_BY_4_0: (&str, &str) = ("CC-BY-4.0", "https://creativecommons.org/licenses/by/4.0/");

const fn file(
    repo: &'static str,
    revision: &'static str,
    path: &'static str,
    sha256: &'static str,
    size: u64,
) -> File {
    File {
        repo,
        revision,
        path,
        sha256,
        size,
    }
}

/// What most entries share; each entry overrides the rest.
const BASE: Spec = Spec {
    id: "",
    label: "",
    engine: Engine::Llama,
    uses: &[],
    weights: None,
    projector: None,
    memory_mb: 0,
    context: 0,
    dimensions: 0,
    rank: 0,
    license: APACHE.0,
    license_url: APACHE.1,
    query_prefix: "",
    document_prefix: "",
    reasoning_off: false,
};

const EMBEDDINGGEMMA_2: &str = "6ea3e3a309d12a4779cfda98b8c19800d2d5da71";
const QWEN3_EMBEDDING: &str = "370f27d7550e0def9b39c1f16d3fbaa13aa67728";
const QWEN35_08B: &str = "1c0b5292de5ccd62235595d1557c0d70d46c3d9d";
const QWEN35_4B: &str = "8d43d974efc48399cb58957ad49c8b26bf5a109c";
const QWEN36_35B: &str = "52f9f9b8052fb9c8b69bba4a95eda0f319ac3d2a";
const GEMMA4_E2B: &str = "2a8538c2e2d4687953a86c422c7c623cfd022880";
const GEMMA4_E4B: &str = "8903cb408c7df39cde2ed15fac397e6d7be92951";
const GEMMA4_12B: &str = "501d13dba70e3c02b1b12c78fd9e6b08ad413960";
const GEMMA4_26B: &str = "1ca99aae748b4b01f609fa51eb23682ee5f00b85";
const WHISPER: &str = "5359861c739e955e79d9a303bcbc70fb988958b1";
const QWEN3_ASR_06B: &str = "b98bf4381df3b400b929dcaff0dc83b6dafe221b";
const QWEN3_ASR_17B: &str = "3b2c29585c2180452ccb14d3b6b58127f352400d";
const PARAKEET_JA: &str = "e61a8410766c464040e5c03bdafa75e39f885548";
const HAAS_JA: &str = "9bae5028027c100f1541400de0d6c5c0ed30d2e5";

pub(crate) const MODELS: &[Spec] = &[
    Spec {
        id: "embeddinggemma-2",
        label: "EmbeddingGemma 2",
        uses: &[Use::Embedding],
        weights: Some(file(
            "ggml-org/embeddinggemma-2-GGUF",
            EMBEDDINGGEMMA_2,
            "embeddinggemma-2-Q8_0.gguf",
            "2188ac1deca4b77dffefd603c2776a9d76d9d74ec01841392982ebb840b09135",
            309_855_456,
        )),
        memory_mb: 420,
        context: 2048,
        dimensions: 768,
        rank: 2,
        query_prefix: "task: search result | query: ",
        document_prefix: "title: none | text: ",
        ..BASE
    },
    Spec {
        id: "qwen3-embedding-0.6b",
        label: "Qwen3 Embedding 0.6B",
        uses: &[Use::Embedding],
        weights: Some(file(
            "Qwen/Qwen3-Embedding-0.6B-GGUF",
            QWEN3_EMBEDDING,
            "Qwen3-Embedding-0.6B-Q8_0.gguf",
            "06507c7b42688469c4e7298b0a1e16deff06caf291cf0a5b278c308249c3e439",
            639_150_592,
        )),
        memory_mb: 800,
        context: 2048,
        dimensions: 1024,
        rank: 1,
        query_prefix: "Instruct: Given a web search query, retrieve relevant passages that answer the query\nQuery:",
        ..BASE
    },
    Spec {
        id: "qwen3.5-0.8b",
        label: "Qwen3.5 0.8B",
        uses: &[Use::Vision],
        weights: Some(file(
            "ggml-org/Qwen3.5-0.8B-GGUF",
            QWEN35_08B,
            "Qwen3.5-0.8B-Q8_0.gguf",
            "49738991d8d1441056f9048043a518bf61ff8c83bb51eed9b621358f7797da30",
            833_590_240,
        )),
        projector: Some(file(
            "ggml-org/Qwen3.5-0.8B-GGUF",
            QWEN35_08B,
            "mmproj-Qwen3.5-0.8B-Q8_0.gguf",
            "6c956be1be0cedf25f0c0452c0ec3d084608a5207ffca064f28ced88ace4d84d",
            115_923_616,
        )),
        memory_mb: 1100,
        context: 4096,
        rank: 1,
        reasoning_off: true,
        ..BASE
    },
    Spec {
        id: "gemma-4-e2b",
        label: "Gemma 4 E2B",
        uses: &[Use::Vision, Use::Chat],
        weights: Some(file(
            "ggml-org/gemma-4-E2B-it-GGUF",
            GEMMA4_E2B,
            "gemma-4-E2B-it-Q4_0.gguf",
            "8e30dff3ac4c8434c49a7036fa15564bdbb6044e42bf04550bf1a096ad7e6a52",
            2_841_481_184,
        )),
        projector: Some(file(
            "ggml-org/gemma-4-E2B-it-GGUF",
            GEMMA4_E2B,
            "mmproj-gemma-4-E2B-it-Q8_0.gguf",
            "042cc2561806cd3b5cb5efb25cab76911e3100c43cc09d854904f921924b1429",
            557_368_096,
        )),
        memory_mb: 3900,
        context: 8192,
        rank: 2,
        reasoning_off: true,
        ..BASE
    },
    Spec {
        id: "qwen3.5-4b",
        label: "Qwen3.5 4B",
        uses: &[Use::Vision, Use::Chat],
        weights: Some(file(
            "ggml-org/Qwen3.5-4B-GGUF",
            QWEN35_4B,
            "Qwen3.5-4B-Q4_K_M.gguf",
            "217002fa8008ef4fc6d548353a3aebef055a96e6ff8e0e2c0953ef8254a89c14",
            3_032_091_584,
        )),
        projector: Some(file(
            "ggml-org/Qwen3.5-4B-GGUF",
            QWEN35_4B,
            "mmproj-Qwen3.5-4B-Q8_0.gguf",
            "5a5ba634d46f9888599963bfc52194eadf099e1efdbee46d71957d911cf62654",
            366_894_560,
        )),
        memory_mb: 4000,
        context: 8192,
        rank: 3,
        reasoning_off: true,
        ..BASE
    },
    Spec {
        id: "gemma-4-e4b",
        label: "Gemma 4 E4B",
        uses: &[Use::Vision, Use::Chat],
        weights: Some(file(
            "ggml-org/gemma-4-E4B-it-GGUF",
            GEMMA4_E4B,
            "gemma-4-E4B-it-Q4_0.gguf",
            "a555b900214b477d8880e7832e0b8925e139b0159640036b09fe472b6f2097f2",
            4_590_807_392,
        )),
        projector: Some(file(
            "ggml-org/gemma-4-E4B-it-GGUF",
            GEMMA4_E4B,
            "mmproj-gemma-4-E4B-it-Q8_0.gguf",
            "9257f21a0f5358204b4a612cff83fad2e56412f4f607f0049331ce60c0cf9d34",
            559_874_848,
        )),
        memory_mb: 5800,
        context: 8192,
        rank: 4,
        reasoning_off: true,
        ..BASE
    },
    Spec {
        id: "gemma-4-12b",
        label: "Gemma 4 12B",
        uses: &[Use::Vision, Use::Chat],
        weights: Some(file(
            "ggml-org/gemma-4-12B-it-GGUF",
            GEMMA4_12B,
            "gemma-4-12B-it-Q4_0.gguf",
            "3712b9bd32cae83a22f67ee7a4466d8d7a4f21646ac8a07d19bf9418e8767a70",
            7_219_673_216,
        )),
        projector: Some(file(
            "ggml-org/gemma-4-12B-it-GGUF",
            GEMMA4_12B,
            "mmproj-gemma-4-12B-it-Q8_0.gguf",
            "6b1088334bda27d7f293dcf426c0efaf1f1f20b65415ea354b695dbed9a0d65d",
            158_987_648,
        )),
        memory_mb: 8500,
        context: 8192,
        rank: 5,
        reasoning_off: true,
        ..BASE
    },
    Spec {
        id: "gemma-4-26b-a4b",
        label: "Gemma 4 26B A4B",
        uses: &[Use::Vision, Use::Chat],
        weights: Some(file(
            "ggml-org/gemma-4-26B-A4B-it-GGUF",
            GEMMA4_26B,
            "gemma-4-26B-A4B-it-Q4_0.gguf",
            "d208665ab1cd3a69f7a9a4bc59430e8448c8093d9b06334f566ac59d6d504a03",
            14_618_145_824,
        )),
        projector: Some(file(
            "ggml-org/gemma-4-26B-A4B-it-GGUF",
            GEMMA4_26B,
            "mmproj-gemma-4-26B-A4B-it-Q8_0.gguf",
            "cc4e855736da450bf1e162d8cccfe0ad685727d0c9e04ef7dd8d884f3121039b",
            806_408_320,
        )),
        memory_mb: 16_800,
        context: 8192,
        rank: 6,
        reasoning_off: true,
        ..BASE
    },
    Spec {
        id: "qwen3.6-35b-a3b",
        label: "Qwen3.6 35B A3B",
        uses: &[Use::Vision, Use::Chat],
        weights: Some(file(
            "ggml-org/Qwen3.6-35B-A3B-GGUF",
            QWEN36_35B,
            "Qwen3.6-35B-A3B-Q4_K_M.gguf",
            "f4ffe03c9139e6a905a5d346f77d9fabdd179367c3280dfd005d1e75ca5ed8c8",
            20_542_732_576,
        )),
        projector: Some(file(
            "ggml-org/Qwen3.6-35B-A3B-GGUF",
            QWEN36_35B,
            "mmproj-Qwen3.6-35B-A3B-Q8_0.gguf",
            "904cbf8c8e876220066ab3bf676c7efa40f3da372276fdaf8b01d2fb2a37a51d",
            614_194_304,
        )),
        memory_mb: 22_800,
        context: 8192,
        rank: 7,
        reasoning_off: true,
        ..BASE
    },
    // whisper.cpp holds a fixed amount beside its weights: the encoder's
    // buffers for a full 30 s window, the decoder's caches and the mel
    // filters. Its README lists base at about 0.25 GB over the weights, small
    // at 0.4 GB and large at 1 GB; quantising shrinks only the weights, so
    // these small files need about twice their size. large-v3-turbo has
    // large's encoder but four decoder layers.
    Spec {
        id: "whisper-base",
        label: "Whisper base (Q5)",
        engine: Engine::Whisper,
        uses: &[Use::Speech],
        weights: Some(file(
            "ggerganov/whisper.cpp",
            WHISPER,
            "ggml-base-q5_1.bin",
            "422f1ae452ade6f30a004d7e5c6a43195e4433bc370bf23fac9cc591f01a8898",
            59_707_625,
        )),
        memory_mb: 300,
        rank: 1,
        license: MIT.0,
        license_url: MIT.1,
        ..BASE
    },
    Spec {
        id: "whisper-small",
        label: "Whisper small (Q5)",
        engine: Engine::Whisper,
        uses: &[Use::Speech],
        weights: Some(file(
            "ggerganov/whisper.cpp",
            WHISPER,
            "ggml-small-q5_1.bin",
            "ae85e4a935d7a567bd102fe55afc16bb595bdb618e11b2fc7591bc08120411bb",
            190_085_487,
        )),
        memory_mb: 600,
        rank: 2,
        license: MIT.0,
        license_url: MIT.1,
        ..BASE
    },
    Spec {
        id: "whisper-large-v3-turbo",
        label: "Whisper large-v3 turbo (Q5)",
        engine: Engine::Whisper,
        uses: &[Use::Speech],
        weights: Some(file(
            "ggerganov/whisper.cpp",
            WHISPER,
            "ggml-large-v3-turbo-q5_0.bin",
            "394221709cd5ad1f40c46e6031ca61bce88931e6e088c188294c6d5a55ffa7e2",
            574_041_195,
        )),
        memory_mb: 1250,
        rank: 4,
        license: MIT.0,
        license_url: MIT.1,
        ..BASE
    },
    // Qwen3-ASR runs in llama.cpp, so it uses whichever GPU build is
    // installed. Third-party Japanese comparisons put the 1.7B model at or
    // above Whisper large-v3, strongest on conversational and noisy speech;
    // the 0.6B model falls below large-v3-turbo.
    Spec {
        id: "qwen3-asr-0.6b",
        label: "Qwen3-ASR 0.6B",
        uses: &[Use::Speech],
        weights: Some(file(
            "ggml-org/Qwen3-ASR-0.6B-GGUF",
            QWEN3_ASR_06B,
            "Qwen3-ASR-0.6B-Q8_0.gguf",
            "05c9e10cecb37f6fc0cac0e786195dba82f12c15021f0b8a09473dbf3b6f090d",
            804_749_536,
        )),
        projector: Some(file(
            "ggml-org/Qwen3-ASR-0.6B-GGUF",
            QWEN3_ASR_06B,
            "mmproj-Qwen3-ASR-0.6B-Q8_0.gguf",
            "3b5e371a03e7d14bc1b5a66f38ff3c5eec3a99b3f96deb72b3814da9adafb16d",
            214_392_544,
        )),
        memory_mb: 1400,
        context: 4096,
        rank: 3,
        ..BASE
    },
    Spec {
        id: "qwen3-asr-1.7b",
        label: "Qwen3-ASR 1.7B",
        uses: &[Use::Speech],
        weights: Some(file(
            "ggml-org/Qwen3-ASR-1.7B-GGUF",
            QWEN3_ASR_17B,
            "Qwen3-ASR-1.7B-Q8_0.gguf",
            "cd5f5ce9d7c9c03ff47d54d7f2726e63a39e61e3001640c5d08b6e4d3aed1e6d",
            2_165_035_232,
        )),
        projector: Some(file(
            "ggml-org/Qwen3-ASR-1.7B-GGUF",
            QWEN3_ASR_17B,
            "mmproj-Qwen3-ASR-1.7B-Q8_0.gguf",
            "24eaf9a96fa94fe36ed0c1de68d44cccdb3f2229ee614e5b1b5bab951bc37883",
            355_709_376,
        )),
        memory_mb: 3000,
        context: 4096,
        rank: 5,
        ..BASE
    },
    // speech.cpp's own Japanese dialogue models: 0.6B models tuned for
    // conversational speech, which interim transcriptions repeat while the
    // person talks. Both stay small enough for a CPU and run on any GPU
    // through speech.cpp's Vulkan and Metal builds.
    Spec {
        id: "parakeet-tdt-ctc-0.6b-ja-dialogue",
        label: "Parakeet TDT-CTC 0.6B Japanese Dialogue (Q8_0)",
        engine: Engine::Speech,
        uses: &[Use::Speech],
        weights: Some(file(
            "sakasegawa/parakeet-tdt_ctc-0.6b-ja-dialogue-GGUF",
            PARAKEET_JA,
            "parakeet-tdt_ctc-0.6B-ja-dialogue-Q8_0.gguf",
            "d0239343a9148010e54e55e24b703395a356a06d50980494b3f2d15ac26d3ab3",
            661_012_608,
        )),
        memory_mb: 900,
        rank: 7,
        license: CC_BY_4_0.0,
        license_url: CC_BY_4_0.1,
        ..BASE
    },
    Spec {
        id: "haas-ja-v1.0-dialogue",
        label: "Haas-ja v1.0 Dialogue (Q8_0)",
        engine: Engine::Speech,
        uses: &[Use::Speech],
        weights: Some(file(
            "sakasegawa/Haas-ja-v1.0-dialogue-GGUF",
            HAAS_JA,
            "Haas-616M-ja-dialogue-v1.0-Q8_0.gguf",
            "6869ab9ecabf62709041282ddf4602531e16462f5377bb9ece1f5e01de4a0cdf",
            656_381_472,
        )),
        memory_mb: 950,
        rank: 6,
        license: APACHE.0,
        license_url: APACHE.1,
        ..BASE
    },
    // The engine is the model: every voice ships in its one build, and each
    // voice's own terms and credit are shown where the voice is chosen.
    Spec {
        id: "voicevox",
        label: "VOICEVOX",
        engine: Engine::Voicevox,
        uses: &[Use::Synthesis],
        memory_mb: 1500,
        rank: 1,
        license: "VOICEVOX",
        license_url: "https://voicevox.hiroshiba.jp/term/",
        ..BASE
    },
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
        for purpose in [
            Use::Embedding,
            Use::Vision,
            Use::Chat,
            Use::Speech,
            Use::Synthesis,
        ] {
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
            // Images and audio both arrive through a projector.
            assert_eq!(
                spec.serves(Use::Vision)
                    || (spec.serves(Use::Speech) && spec.engine == Engine::Llama),
                spec.projector.is_some(),
                "{}",
                spec.id
            );
            if matches!(spec.engine, Engine::Whisper | Engine::Speech) {
                assert_eq!(spec.uses, &[Use::Speech], "{}", spec.id);
            }
            // Only an engine that carries its own voices has no weights.
            assert_eq!(
                spec.weights.is_none(),
                spec.engine == Engine::Voicevox,
                "{}",
                spec.id
            );
            for file in spec.files() {
                assert!(!file.path.contains(".."), "{}", spec.id);
                assert_eq!(file.revision.len(), 40, "{}", spec.id);
                assert!(super::super::source::is_sha256(file.sha256), "{}", spec.id);
                assert!(file.size > 0, "{}", spec.id);
            }
            // Weights alone never exceed the memory the planner budgets.
            assert!(spec.download_mb() <= spec.memory_mb, "{}", spec.id);
        }
    }
}
