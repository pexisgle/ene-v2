//! The builds of each engine, the best first within a platform and the one that
//! needs no GPU last. The sizes and digests are those GitHub lists for the
//! release; to move an engine to a newer one, replace its rows.

use super::{Build, Engine, Gpu, file};

const WINDOWS_X64: (&str, &str) = ("windows", "x86_64");
const WINDOWS_ARM64: (&str, &str) = ("windows", "aarch64");
const LINUX_X64: (&str, &str) = ("linux", "x86_64");
const LINUX_ARM64: (&str, &str) = ("linux", "aarch64");
const MACOS_ARM64: (&str, &str) = ("macos", "aarch64");

pub(crate) static BUILDS: &[Build] = &[
    Build {
        engine: Engine::Llama,
        name: "b13019-cuda-13.5",
        platform: WINDOWS_X64,
        gpu: Some(Gpu::Cuda(13, 5)),
        files: &[
            file(
                "https://github.com/ggml-org/llama.cpp/releases/download/b13019/llama-b13019-bin-win-cuda-13.5-x64.zip",
                234_978_084,
                "18cc9e58f912cc0fe21f2524b5585ffb9666d04904289b5e4c4cc6929c2d1d9e",
            ),
            file(
                "https://github.com/ggml-org/llama.cpp/releases/download/b13019/cudart-llama-bin-win-cuda-13.5-x64.zip",
                426_314_199,
                "c2bf4cc202bfbaaa7a0b75f5082457c3811326947bb216059b72839d844e9cba",
            ),
        ],
    },
    Build {
        engine: Engine::Llama,
        name: "b13019-cuda-12.4",
        platform: WINDOWS_X64,
        gpu: Some(Gpu::Cuda(12, 4)),
        files: &[
            file(
                "https://github.com/ggml-org/llama.cpp/releases/download/b13019/llama-b13019-bin-win-cuda-12.4-x64.zip",
                375_832_832,
                "65305a0144c80d64c6333ae7fb356a9fe8e9a8b3d7daba08073ea82150239a78",
            ),
            file(
                "https://github.com/ggml-org/llama.cpp/releases/download/b13019/cudart-llama-bin-win-cuda-12.4-x64.zip",
                391_443_627,
                "8c79a9b226de4b3cacfd1f83d24f962d0773be79f1e7b75c6af4ded7e32ae1d6",
            ),
        ],
    },
    Build {
        engine: Engine::Llama,
        name: "b13019-vulkan",
        platform: WINDOWS_X64,
        gpu: Some(Gpu::Any),
        files: &[file(
            "https://github.com/ggml-org/llama.cpp/releases/download/b13019/llama-b13019-bin-win-vulkan-x64.zip",
            38_677_200,
            "3acafdd9467e7f0e5bac41274ea1da85245a3e5535c728d406988f75d3f2daef",
        )],
    },
    Build {
        engine: Engine::Llama,
        name: "b13019-cpu",
        platform: WINDOWS_X64,
        gpu: None,
        files: &[file(
            "https://github.com/ggml-org/llama.cpp/releases/download/b13019/llama-b13019-bin-win-cpu-x64.zip",
            25_629_383,
            "f28f04c9b7f127ac0ab0c2cb2cc0fc602fc8bd395a3876192c81bacc98fbc6f4",
        )],
    },
    Build {
        engine: Engine::Llama,
        name: "b13019-vulkan",
        platform: WINDOWS_ARM64,
        gpu: Some(Gpu::Any),
        files: &[file(
            "https://github.com/ggml-org/llama.cpp/releases/download/b13019/llama-b13019-bin-win-vulkan-arm64.zip",
            26_163_953,
            "c72ad9bf6a7b5a6c447e062181651f3f2eff73e427387751c072d3cb45e806c8",
        )],
    },
    Build {
        engine: Engine::Llama,
        name: "b13019-cpu",
        platform: WINDOWS_ARM64,
        gpu: None,
        files: &[file(
            "https://github.com/ggml-org/llama.cpp/releases/download/b13019/llama-b13019-bin-win-cpu-arm64.zip",
            13_560_047,
            "e16936eed5acc08503f69cca3d35d363c5e38a91e392dad3ef4262a8a272010a",
        )],
    },
    Build {
        engine: Engine::Llama,
        name: "b13019-cuda-13.5",
        platform: LINUX_X64,
        gpu: Some(Gpu::Cuda(13, 5)),
        files: &[
            file(
                "https://github.com/ggml-org/llama.cpp/releases/download/b13019/llama-b13019-bin-ubuntu-cuda-13.5-x64.tar.gz",
                233_873_700,
                "a9056dde4f79168beb8f41c891ea01d4414c4483444dfe95c27690d59e50572c",
            ),
            file(
                "https://github.com/ggml-org/llama.cpp/releases/download/b13019/cudart-llama-b13019-bin-ubuntu-cuda-13.5-x64.tar.gz",
                444_080_273,
                "93f3ff5bf61a6c7a9e40e607c23625bf308bb7ca99c8c3fdfa4ae5f6f08b376a",
            ),
        ],
    },
    Build {
        engine: Engine::Llama,
        name: "b13019-cuda-12.8",
        platform: LINUX_X64,
        gpu: Some(Gpu::Cuda(12, 8)),
        files: &[
            file(
                "https://github.com/ggml-org/llama.cpp/releases/download/b13019/llama-b13019-bin-ubuntu-cuda-12.8-x64.tar.gz",
                229_945_710,
                "290c150edfddbebb24fee5d830cbcd828e505cd74921bd46226a7e7c68830cf9",
            ),
            file(
                "https://github.com/ggml-org/llama.cpp/releases/download/b13019/cudart-llama-b13019-bin-ubuntu-cuda-12.8-x64.tar.gz",
                594_379_584,
                "10a4946cb45eb2fbd1ca16bcb091cc7107b95b24a9bd2a0084b277fe05df9ac8",
            ),
        ],
    },
    Build {
        engine: Engine::Llama,
        name: "b13019-vulkan",
        platform: LINUX_X64,
        gpu: Some(Gpu::Any),
        files: &[file(
            "https://github.com/ggml-org/llama.cpp/releases/download/b13019/llama-b13019-bin-ubuntu-vulkan-x64.tar.gz",
            36_587_626,
            "6608880bec3d7405e69e3e4836568dde659ffc8b9f78b2445c13f3a97a1ce045",
        )],
    },
    Build {
        engine: Engine::Llama,
        name: "b13019-cpu",
        platform: LINUX_X64,
        gpu: None,
        files: &[file(
            "https://github.com/ggml-org/llama.cpp/releases/download/b13019/llama-b13019-bin-ubuntu-x64.tar.gz",
            23_809_332,
            "f9f088c9ec75e5a6efbd601edaabba8007d047ceba416d02200c9d02c5812c16",
        )],
    },
    Build {
        engine: Engine::Llama,
        name: "b13019-vulkan",
        platform: LINUX_ARM64,
        gpu: Some(Gpu::Any),
        files: &[file(
            "https://github.com/ggml-org/llama.cpp/releases/download/b13019/llama-b13019-bin-ubuntu-vulkan-arm64.tar.gz",
            29_379_250,
            "747fd9c4ee8e059b1ef5b7590181973c4e67b7553ccd90936fab8b85fa700969",
        )],
    },
    Build {
        engine: Engine::Llama,
        name: "b13019-cpu",
        platform: LINUX_ARM64,
        gpu: None,
        files: &[file(
            "https://github.com/ggml-org/llama.cpp/releases/download/b13019/llama-b13019-bin-ubuntu-arm64.tar.gz",
            19_350_751,
            "51a22f12517650b32455a0a5bdb32caa1eb105a3d2f6349cb0096463133b0547",
        )],
    },
    Build {
        engine: Engine::Llama,
        name: "b13019-metal",
        platform: MACOS_ARM64,
        gpu: Some(Gpu::Any),
        files: &[file(
            "https://github.com/ggml-org/llama.cpp/releases/download/b13019/llama-b13019-bin-macos-arm64.tar.gz",
            17_088_489,
            "0e976435f32abaf81d92b5ca9854aa99e00c07f0309f127bc5334360bb5ce7b7",
        )],
    },
    Build {
        engine: Engine::Whisper,
        name: "b5907-cuda-12.4",
        platform: WINDOWS_X64,
        gpu: Some(Gpu::Cuda(12, 4)),
        files: &[file(
            "https://github.com/ggml-org/whisper.cpp/releases/download/b5907/whisper-bin-win-cuda-12.4.0-x64.zip",
            735_571_214,
            "34f872ce724ca1ff0a4afca481853e5ee74250f8cb22153e499f953562846039",
        )],
    },
    Build {
        engine: Engine::Whisper,
        name: "b5907-cpu",
        platform: WINDOWS_X64,
        gpu: None,
        files: &[file(
            "https://github.com/ggml-org/whisper.cpp/releases/download/b5907/whisper-bin-x64.zip",
            9_168_428,
            "ecca07b277d943e9b9f4712856a144b857271a6b333104e511e1988e80db582b",
        )],
    },
    Build {
        engine: Engine::Whisper,
        name: "b5907-cpu",
        platform: WINDOWS_ARM64,
        gpu: None,
        files: &[file(
            "https://github.com/ggml-org/whisper.cpp/releases/download/b5907/whisper-bin-win-cpu-arm64.zip",
            4_379_517,
            "4e522946827dcbc517d3cd7ee8d6cfe760e8143076924ac8513622694aa3ccfd",
        )],
    },
    Build {
        engine: Engine::Whisper,
        name: "b5907-cpu",
        platform: LINUX_X64,
        gpu: None,
        files: &[file(
            "https://github.com/ggml-org/whisper.cpp/releases/download/b5907/whisper-bin-ubuntu-x64.tar.gz",
            10_413_708,
            "a6199027fe5b4239c84171d2bca4c0ff44ec86a515494d5a39b237b212d429bd",
        )],
    },
    Build {
        engine: Engine::Whisper,
        name: "b5907-cpu",
        platform: LINUX_ARM64,
        gpu: None,
        files: &[file(
            "https://github.com/ggml-org/whisper.cpp/releases/download/b5907/whisper-bin-ubuntu-arm64.tar.gz",
            4_623_550,
            "da2e86ac058e1db0281167355428665b82c0d92e4506d186a3894bec55ceefef",
        )],
    },
    // Windows has one build, which also runs on a machine without a GPU.
    Build {
        engine: Engine::Speech,
        name: "0.12.0-vulkan",
        platform: WINDOWS_X64,
        gpu: Some(Gpu::Any),
        files: &[file(
            "https://github.com/nyosegawa/speech.cpp/releases/download/v0.12.0/speech-0.12.0-windows-x64-vulkan.zip",
            29_790_865,
            "5270153c3ba690953a29469188c537fe3e801330ba52cae02dd525e298b2b5a9",
        )],
    },
    Build {
        engine: Engine::Speech,
        name: "0.12.0-cpu",
        platform: WINDOWS_X64,
        gpu: None,
        files: &[file(
            "https://github.com/nyosegawa/speech.cpp/releases/download/v0.12.0/speech-0.12.0-windows-x64-vulkan.zip",
            29_790_865,
            "5270153c3ba690953a29469188c537fe3e801330ba52cae02dd525e298b2b5a9",
        )],
    },
    Build {
        engine: Engine::Speech,
        name: "0.12.0-vulkan",
        platform: LINUX_X64,
        gpu: Some(Gpu::Any),
        files: &[file(
            "https://github.com/nyosegawa/speech.cpp/releases/download/v0.12.0/speech-0.12.0-linux-x64-vulkan.zip",
            32_830_752,
            "e218b2087448d8e6b85f281ff0ba9dc7ea3c600c35a7ded033139b6ffcb70c71",
        )],
    },
    Build {
        engine: Engine::Speech,
        name: "0.12.0-cpu",
        platform: LINUX_X64,
        gpu: None,
        files: &[file(
            "https://github.com/nyosegawa/speech.cpp/releases/download/v0.12.0/speech-0.12.0-linux-x64-cpu.zip",
            6_590_101,
            "1878b161da41d766d882351377df2c2f51a7da15d99903c2813f71c24cdb8dab",
        )],
    },
    Build {
        engine: Engine::Speech,
        name: "0.12.0-metal",
        platform: MACOS_ARM64,
        gpu: Some(Gpu::Any),
        files: &[file(
            "https://github.com/nyosegawa/speech.cpp/releases/download/v0.12.0/speech-0.12.0-macos-arm64-metal.zip",
            6_348_450,
            "ad996ece16f77800b832db1dd54c87c0d8309db1cca357aeec5d9f81ed954879",
        )],
    },
    // Its authors recommend the CPU build, so that is the one used everywhere.
    Build {
        engine: Engine::Voicevox,
        name: "0.26.2-cpu",
        platform: WINDOWS_X64,
        gpu: None,
        files: &[file(
            "https://github.com/VOICEVOX/voicevox_engine/releases/download/0.26.2/voicevox_engine-windows-cpu-0.26.2.vvpp",
            1_986_613_433,
            "82b65585a733afc8bc8fe48af998f0145af88936835ff6ce73dc7254ca74a5d2",
        )],
    },
    Build {
        engine: Engine::Voicevox,
        name: "0.26.2-cpu",
        platform: LINUX_X64,
        gpu: None,
        files: &[
            file(
                "https://github.com/VOICEVOX/voicevox_engine/releases/download/0.26.2/voicevox_engine-linux-cpu-x64-0.26.2.001.vvppp",
                1_992_294_400,
                "6e0dab7401222bfae5e3189bff04d681a93f124bbbd63c5a2e617f1bffb6d265",
            ),
            file(
                "https://github.com/VOICEVOX/voicevox_engine/releases/download/0.26.2/voicevox_engine-linux-cpu-x64-0.26.2.002.vvppp",
                13_519_736,
                "1ccf871abc1ccfee78b54e93648ea267b52b44f8d25def328969de852d3cad0e",
            ),
        ],
    },
    Build {
        engine: Engine::Voicevox,
        name: "0.26.2-cpu",
        platform: LINUX_ARM64,
        gpu: None,
        files: &[
            file(
                "https://github.com/VOICEVOX/voicevox_engine/releases/download/0.26.2/voicevox_engine-linux-cpu-arm64-0.26.2.001.vvppp",
                1_992_294_400,
                "8ad6ec78559af623495a419ce65a9d1e59dd6502d8edc0ff86188bdd7cbfef88",
            ),
            file(
                "https://github.com/VOICEVOX/voicevox_engine/releases/download/0.26.2/voicevox_engine-linux-cpu-arm64-0.26.2.002.vvppp",
                8_375_835,
                "acb1d6fdaa2d31f87e0fc96fe78c138607e1f160ab8b223db479febd8c20156e",
            ),
        ],
    },
    Build {
        engine: Engine::Voicevox,
        name: "0.26.2-cpu",
        platform: MACOS_ARM64,
        gpu: None,
        files: &[file(
            "https://github.com/VOICEVOX/voicevox_engine/releases/download/0.26.2/voicevox_engine-macos-arm64-0.26.2.vvpp",
            1_986_721_840,
            "7202ccc495ac908b7efc9c6fe324110550c1f5e34119e1b1cf7be9393218600b",
        )],
    },
];
