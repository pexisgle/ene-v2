//! The models, each file pinned to a commit of its Hugging Face repository with
//! the size and SHA-256 listed for it there.

use super::{Engine, License, Spec, Use, file};

const APACHE: License = License {
    name: "Apache-2.0",
    url: "https://www.apache.org/licenses/LICENSE-2.0",
};
const MIT: License = License {
    name: "MIT",
    url: "https://opensource.org/licenses/MIT",
};
const CC_BY_4_0: License = License {
    name: "CC-BY-4.0",
    url: "https://creativecommons.org/licenses/by/4.0/",
};

/// What most entries share; each entry overrides the rest.
const BASE: Spec = Spec {
    id: "",
    label: "",
    engine: Engine::Llama,
    uses: &[],
    files: &[],
    memory_mb: 0,
    context: 0,
    rank: 0,
    license: APACHE,
    query_prefix: "",
    document_prefix: "",
    reasoning_off: false,
};

pub(crate) static MODELS: &[Spec] = &[
    Spec {
        id: "embeddinggemma-2",
        label: "EmbeddingGemma 2",
        uses: &[Use::Embedding],
        files: &[file(
            "https://huggingface.co/ggml-org/embeddinggemma-2-GGUF/resolve/6ea3e3a309d12a4779cfda98b8c19800d2d5da71/embeddinggemma-2-Q8_0.gguf",
            309_855_456,
            "2188ac1deca4b77dffefd603c2776a9d76d9d74ec01841392982ebb840b09135",
        )],
        memory_mb: 420,
        context: 2048,
        rank: 2,
        query_prefix: "task: search result | query: ",
        document_prefix: "title: none | text: ",
        ..BASE
    },
    Spec {
        id: "qwen3-embedding-0.6b",
        label: "Qwen3 Embedding 0.6B",
        uses: &[Use::Embedding],
        files: &[file(
            "https://huggingface.co/Qwen/Qwen3-Embedding-0.6B-GGUF/resolve/370f27d7550e0def9b39c1f16d3fbaa13aa67728/Qwen3-Embedding-0.6B-Q8_0.gguf",
            639_150_592,
            "06507c7b42688469c4e7298b0a1e16deff06caf291cf0a5b278c308249c3e439",
        )],
        memory_mb: 800,
        context: 2048,
        rank: 1,
        query_prefix: "Instruct: Given a web search query, retrieve relevant passages that answer the query\nQuery:",
        ..BASE
    },
    Spec {
        id: "qwen3.5-0.8b",
        label: "Qwen3.5 0.8B",
        uses: &[Use::Vision],
        files: &[
            file(
                "https://huggingface.co/ggml-org/Qwen3.5-0.8B-GGUF/resolve/1c0b5292de5ccd62235595d1557c0d70d46c3d9d/Qwen3.5-0.8B-Q8_0.gguf",
                833_590_240,
                "49738991d8d1441056f9048043a518bf61ff8c83bb51eed9b621358f7797da30",
            ),
            file(
                "https://huggingface.co/ggml-org/Qwen3.5-0.8B-GGUF/resolve/1c0b5292de5ccd62235595d1557c0d70d46c3d9d/mmproj-Qwen3.5-0.8B-Q8_0.gguf",
                115_923_616,
                "6c956be1be0cedf25f0c0452c0ec3d084608a5207ffca064f28ced88ace4d84d",
            ),
        ],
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
        files: &[
            file(
                "https://huggingface.co/ggml-org/gemma-4-E2B-it-GGUF/resolve/2a8538c2e2d4687953a86c422c7c623cfd022880/gemma-4-E2B-it-Q4_0.gguf",
                2_841_481_184,
                "8e30dff3ac4c8434c49a7036fa15564bdbb6044e42bf04550bf1a096ad7e6a52",
            ),
            file(
                "https://huggingface.co/ggml-org/gemma-4-E2B-it-GGUF/resolve/2a8538c2e2d4687953a86c422c7c623cfd022880/mmproj-gemma-4-E2B-it-Q8_0.gguf",
                557_368_096,
                "042cc2561806cd3b5cb5efb25cab76911e3100c43cc09d854904f921924b1429",
            ),
        ],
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
        files: &[
            file(
                "https://huggingface.co/ggml-org/Qwen3.5-4B-GGUF/resolve/8d43d974efc48399cb58957ad49c8b26bf5a109c/Qwen3.5-4B-Q4_K_M.gguf",
                3_032_091_584,
                "217002fa8008ef4fc6d548353a3aebef055a96e6ff8e0e2c0953ef8254a89c14",
            ),
            file(
                "https://huggingface.co/ggml-org/Qwen3.5-4B-GGUF/resolve/8d43d974efc48399cb58957ad49c8b26bf5a109c/mmproj-Qwen3.5-4B-Q8_0.gguf",
                366_894_560,
                "5a5ba634d46f9888599963bfc52194eadf099e1efdbee46d71957d911cf62654",
            ),
        ],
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
        files: &[
            file(
                "https://huggingface.co/ggml-org/gemma-4-E4B-it-GGUF/resolve/8903cb408c7df39cde2ed15fac397e6d7be92951/gemma-4-E4B-it-Q4_0.gguf",
                4_590_807_392,
                "a555b900214b477d8880e7832e0b8925e139b0159640036b09fe472b6f2097f2",
            ),
            file(
                "https://huggingface.co/ggml-org/gemma-4-E4B-it-GGUF/resolve/8903cb408c7df39cde2ed15fac397e6d7be92951/mmproj-gemma-4-E4B-it-Q8_0.gguf",
                559_874_848,
                "9257f21a0f5358204b4a612cff83fad2e56412f4f607f0049331ce60c0cf9d34",
            ),
        ],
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
        files: &[
            file(
                "https://huggingface.co/ggml-org/gemma-4-12B-it-GGUF/resolve/501d13dba70e3c02b1b12c78fd9e6b08ad413960/gemma-4-12B-it-Q4_0.gguf",
                7_219_673_216,
                "3712b9bd32cae83a22f67ee7a4466d8d7a4f21646ac8a07d19bf9418e8767a70",
            ),
            file(
                "https://huggingface.co/ggml-org/gemma-4-12B-it-GGUF/resolve/501d13dba70e3c02b1b12c78fd9e6b08ad413960/mmproj-gemma-4-12B-it-Q8_0.gguf",
                158_987_648,
                "6b1088334bda27d7f293dcf426c0efaf1f1f20b65415ea354b695dbed9a0d65d",
            ),
        ],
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
        files: &[
            file(
                "https://huggingface.co/ggml-org/gemma-4-26B-A4B-it-GGUF/resolve/1ca99aae748b4b01f609fa51eb23682ee5f00b85/gemma-4-26B-A4B-it-Q4_0.gguf",
                14_618_145_824,
                "d208665ab1cd3a69f7a9a4bc59430e8448c8093d9b06334f566ac59d6d504a03",
            ),
            file(
                "https://huggingface.co/ggml-org/gemma-4-26B-A4B-it-GGUF/resolve/1ca99aae748b4b01f609fa51eb23682ee5f00b85/mmproj-gemma-4-26B-A4B-it-Q8_0.gguf",
                806_408_320,
                "cc4e855736da450bf1e162d8cccfe0ad685727d0c9e04ef7dd8d884f3121039b",
            ),
        ],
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
        files: &[
            file(
                "https://huggingface.co/ggml-org/Qwen3.6-35B-A3B-GGUF/resolve/52f9f9b8052fb9c8b69bba4a95eda0f319ac3d2a/Qwen3.6-35B-A3B-Q4_K_M.gguf",
                20_542_732_576,
                "f4ffe03c9139e6a905a5d346f77d9fabdd179367c3280dfd005d1e75ca5ed8c8",
            ),
            file(
                "https://huggingface.co/ggml-org/Qwen3.6-35B-A3B-GGUF/resolve/52f9f9b8052fb9c8b69bba4a95eda0f319ac3d2a/mmproj-Qwen3.6-35B-A3B-Q8_0.gguf",
                614_194_304,
                "904cbf8c8e876220066ab3bf676c7efa40f3da372276fdaf8b01d2fb2a37a51d",
            ),
        ],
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
        files: &[file(
            "https://huggingface.co/ggerganov/whisper.cpp/resolve/5359861c739e955e79d9a303bcbc70fb988958b1/ggml-base-q5_1.bin",
            59_707_625,
            "422f1ae452ade6f30a004d7e5c6a43195e4433bc370bf23fac9cc591f01a8898",
        )],
        memory_mb: 300,
        rank: 1,
        license: MIT,
        ..BASE
    },
    Spec {
        id: "whisper-small",
        label: "Whisper small (Q5)",
        engine: Engine::Whisper,
        uses: &[Use::Speech],
        files: &[file(
            "https://huggingface.co/ggerganov/whisper.cpp/resolve/5359861c739e955e79d9a303bcbc70fb988958b1/ggml-small-q5_1.bin",
            190_085_487,
            "ae85e4a935d7a567bd102fe55afc16bb595bdb618e11b2fc7591bc08120411bb",
        )],
        memory_mb: 600,
        rank: 2,
        license: MIT,
        ..BASE
    },
    Spec {
        id: "whisper-large-v3-turbo",
        label: "Whisper large-v3 turbo (Q5)",
        engine: Engine::Whisper,
        uses: &[Use::Speech],
        files: &[file(
            "https://huggingface.co/ggerganov/whisper.cpp/resolve/5359861c739e955e79d9a303bcbc70fb988958b1/ggml-large-v3-turbo-q5_0.bin",
            574_041_195,
            "394221709cd5ad1f40c46e6031ca61bce88931e6e088c188294c6d5a55ffa7e2",
        )],
        memory_mb: 1250,
        rank: 4,
        license: MIT,
        ..BASE
    },
    // Qwen3-ASR runs in llama.cpp, so it uses whichever GPU build is
    // installed. Third-party Japanese comparisons put the 1.7B model at or
    // above Whisper large-v3, strongest on conversational and noisy speech;
    // the 0.6B model falls below large-v3-turbo. A 30 s utterance is about 375
    // audio tokens plus its transcript; a wider context only grows the compute
    // buffers.
    Spec {
        id: "qwen3-asr-0.6b",
        label: "Qwen3-ASR 0.6B",
        uses: &[Use::Speech],
        files: &[
            file(
                "https://huggingface.co/ggml-org/Qwen3-ASR-0.6B-GGUF/resolve/b98bf4381df3b400b929dcaff0dc83b6dafe221b/Qwen3-ASR-0.6B-Q8_0.gguf",
                804_749_536,
                "05c9e10cecb37f6fc0cac0e786195dba82f12c15021f0b8a09473dbf3b6f090d",
            ),
            file(
                "https://huggingface.co/ggml-org/Qwen3-ASR-0.6B-GGUF/resolve/b98bf4381df3b400b929dcaff0dc83b6dafe221b/mmproj-Qwen3-ASR-0.6B-Q8_0.gguf",
                214_392_544,
                "3b5e371a03e7d14bc1b5a66f38ff3c5eec3a99b3f96deb72b3814da9adafb16d",
            ),
        ],
        memory_mb: 1400,
        context: 1024,
        rank: 3,
        ..BASE
    },
    Spec {
        id: "qwen3-asr-1.7b",
        label: "Qwen3-ASR 1.7B",
        uses: &[Use::Speech],
        files: &[
            file(
                "https://huggingface.co/ggml-org/Qwen3-ASR-1.7B-GGUF/resolve/3b2c29585c2180452ccb14d3b6b58127f352400d/Qwen3-ASR-1.7B-Q8_0.gguf",
                2_165_035_232,
                "cd5f5ce9d7c9c03ff47d54d7f2726e63a39e61e3001640c5d08b6e4d3aed1e6d",
            ),
            file(
                "https://huggingface.co/ggml-org/Qwen3-ASR-1.7B-GGUF/resolve/3b2c29585c2180452ccb14d3b6b58127f352400d/mmproj-Qwen3-ASR-1.7B-Q8_0.gguf",
                355_709_376,
                "24eaf9a96fa94fe36ed0c1de68d44cccdb3f2229ee614e5b1b5bab951bc37883",
            ),
        ],
        memory_mb: 3000,
        context: 1024,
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
        files: &[file(
            "https://huggingface.co/sakasegawa/parakeet-tdt_ctc-0.6b-ja-dialogue-GGUF/resolve/e61a8410766c464040e5c03bdafa75e39f885548/parakeet-tdt_ctc-0.6B-ja-dialogue-Q8_0.gguf",
            661_012_608,
            "d0239343a9148010e54e55e24b703395a356a06d50980494b3f2d15ac26d3ab3",
        )],
        memory_mb: 900,
        rank: 7,
        license: CC_BY_4_0,
        ..BASE
    },
    Spec {
        id: "haas-ja-v1.0-dialogue",
        label: "Haas-ja v1.0 Dialogue (Q8_0)",
        engine: Engine::Speech,
        uses: &[Use::Speech],
        files: &[file(
            "https://huggingface.co/sakasegawa/Haas-ja-v1.0-dialogue-GGUF/resolve/9bae5028027c100f1541400de0d6c5c0ed30d2e5/Haas-616M-ja-dialogue-v1.0-Q8_0.gguf",
            656_381_472,
            "6869ab9ecabf62709041282ddf4602531e16462f5377bb9ece1f5e01de4a0cdf",
        )],
        memory_mb: 950,
        rank: 6,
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
        license: License {
            name: "VOICEVOX",
            url: "https://voicevox.hiroshiba.jp/term/",
        },
        ..BASE
    },
];
