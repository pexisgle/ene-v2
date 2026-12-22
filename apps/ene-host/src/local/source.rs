//! Where engines and models come from: GitHub releases for the servers,
//! Hugging Face for the weights. Each answer carries the SHA-256 the download
//! must match.
//!
//! llama.cpp's official `vX.Y.Z` releases carry no binaries, only a
//! `nightly-tag.txt` naming the `bNNNN` build they correspond to; the builds
//! carry the binaries. whisper.cpp's official releases carry none either, so
//! its newest release that has a matching build is used.
use super::{
    catalog::{Engine, File},
    download,
    hardware::{Backend, parse_version},
};
use anyhow::{Context as _, Result, bail, ensure};
use ene_rpc::ErrorReason;
use serde::Deserialize;
use std::time::Duration;

/// One file to download and the digest it must have.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Artifact {
    pub name: String,
    pub url: String,
    pub sha256: String,
    pub size: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Release {
    pub tag: String,
    pub assets: Vec<Artifact>,
}

#[derive(Deserialize)]
struct GithubRelease {
    tag_name: String,
    #[serde(default)]
    assets: Vec<GithubAsset>,
}

#[derive(Deserialize)]
struct GithubAsset {
    name: String,
    size: u64,
    browser_download_url: String,
    #[serde(default)]
    digest: Option<String>,
}

const USER_AGENT: &str = "ene-host";
const NIGHTLY_TAG: &str = "nightly-tag.txt";

async fn github<T: serde::de::DeserializeOwned>(
    http: &reqwest::Client,
    engine: Engine,
    path: &str,
) -> Result<T> {
    let url = format!(
        "https://api.github.com/repos/{}/releases{path}",
        engine.repository()
    );
    let response = http
        .get(url)
        .header(http::header::USER_AGENT, USER_AGENT)
        .header(http::header::ACCEPT, "application/vnd.github+json")
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .map_err(reqwest::Error::without_url)?
        .error_for_status()
        .map_err(reqwest::Error::without_url)?;
    let body = crate::model::bounded_body(response, 8 * 1024 * 1024).await?;
    serde_json::from_slice(&body).context("release listing")
}

/// The release of `engine` tagged `tag`, or the newest one with a build for
/// `target`.
pub(crate) async fn release(
    http: &reqwest::Client,
    engine: Engine,
    tag: Option<&str>,
    target: &Target,
) -> Result<Release> {
    if let Some(tag) = tag {
        let release = github(http, engine, &format!("/tags/{tag}")).await?;
        return assemble(engine, &release, target);
    }
    let latest: GithubRelease = github(http, engine, "/latest").await?;
    if let Ok(release) = assemble(engine, &latest, target) {
        return Ok(release);
    }
    if let Some(asset) = latest.assets.iter().find(|asset| asset.name == NIGHTLY_TAG) {
        let body = download::small(http, &artifact(asset)?, 256).await?;
        let build = nightly_tag(&body).context("release names no build")?;
        let release = github(http, engine, &format!("/tags/{build}")).await?;
        return assemble(engine, &release, target);
    }
    let recent: Vec<GithubRelease> = github(http, engine, "?per_page=30").await?;
    recent
        .iter()
        .find_map(|release| assemble(engine, release, target).ok())
        .ok_or(ErrorReason::NoPrebuiltServer)
        .map_err(crate::error::reject)
        // The detail stays in the log: the client shows its own words.
        .with_context(|| format!("no prebuilt server for {engine:?} on this platform and backend"))
}

/// The build a `nightly-tag.txt` names.
pub(crate) fn nightly_tag(body: &[u8]) -> Option<String> {
    let tag = std::str::from_utf8(body).ok()?.trim();
    (!tag.is_empty()
        && tag.len() <= 40
        && tag
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_')))
    .then(|| tag.to_owned())
}

fn artifact(asset: &GithubAsset) -> Result<Artifact> {
    let sha256 = asset
        .digest
        .as_deref()
        .and_then(|digest| digest.strip_prefix("sha256:"))
        .filter(|digest| is_sha256(digest))
        .context("release asset publishes no SHA-256 digest")?;
    ensure!(
        asset
            .browser_download_url
            .starts_with("https://github.com/"),
        "release asset is not hosted on GitHub"
    );
    Ok(Artifact {
        name: asset.name.clone(),
        url: asset.browser_download_url.clone(),
        sha256: sha256.to_ascii_lowercase(),
        size: asset.size,
    })
}

fn assemble(engine: Engine, release: &GithubRelease, target: &Target) -> Result<Release> {
    let names: Vec<&str> = release
        .assets
        .iter()
        .map(|asset| asset.name.as_str())
        .collect();
    let wanted = select(engine, target, &names)
        .ok_or(ErrorReason::NoPrebuiltServer)
        .map_err(crate::error::reject)
        .with_context(|| format!("no prebuilt server for {engine:?} in {}", release.tag_name))?;
    let mut assets = Vec::new();
    for name in wanted {
        let asset = release
            .assets
            .iter()
            .find(|asset| asset.name == name)
            .context("selected asset vanished")?;
        assets.push(artifact(asset)?);
    }
    Ok(Release {
        tag: release.tag_name.clone(),
        assets,
    })
}

/// Resolves a pinned Hugging Face file to its URL, digest and size. The
/// digest Hugging Face reports for the pinned commit must agree with the one
/// in the catalog when it reports one.
pub(crate) async fn model_file(http: &reqwest::Client, file: &File) -> Result<Artifact> {
    let url = format!(
        "https://huggingface.co/{}/resolve/{}/{}",
        file.repo, file.revision, file.path
    );
    let response = http
        .head(&url)
        .header(http::header::USER_AGENT, USER_AGENT)
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .map_err(reqwest::Error::without_url)?;
    let status = response.status();
    if !(status.is_success() || status.is_redirection()) {
        bail!(crate::error::ApiError(
            connectrpc::ErrorCode::NotFound,
            "model file not found at its source"
        ));
    }
    let reported = response
        .headers()
        .get("x-linked-etag")
        .and_then(|value| value.to_str().ok())
        .map(|value| value.trim_matches('"').to_owned())
        .filter(|etag| is_sha256(etag));
    if let Some(reported) = reported {
        ensure!(
            file.sha256.eq_ignore_ascii_case(&reported),
            "model file changed at its source"
        );
    }
    Ok(Artifact {
        name: file.name().to_owned(),
        url,
        sha256: file.sha256.to_ascii_lowercase(),
        size: file.size,
    })
}

pub(crate) fn is_sha256(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// The platform a build is chosen for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Target {
    pub os: String,
    pub arch: String,
    pub backend: Backend,
    /// The newest CUDA version the driver runs.
    pub cuda: Option<(u32, u32)>,
}

/// The release assets that make up `engine`'s server for `target`: the archive
/// and, for a CUDA build, the CUDA runtime published beside it.
pub(crate) fn select(engine: Engine, target: &Target, names: &[&str]) -> Option<Vec<String>> {
    let arch = match target.arch.as_str() {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        _ => return None,
    };
    let one = |pattern: &dyn Fn(&str) -> bool| {
        names
            .iter()
            .find(|name| pattern(name))
            .map(|name| vec![(*name).to_owned()])
    };
    let os = target.os.as_str();
    match engine {
        Engine::Llama => {
            let platform = match (os, target.backend) {
                ("windows", Backend::Cpu) => format!("-bin-win-cpu-{arch}.zip"),
                ("windows", Backend::Vulkan) => format!("-bin-win-vulkan-{arch}.zip"),
                ("windows", Backend::Cuda) => return cuda_assets(target, "win", arch, names),
                ("linux", Backend::Cpu) => format!("-bin-ubuntu-{arch}.tar.gz"),
                ("linux", Backend::Vulkan) => format!("-bin-ubuntu-vulkan-{arch}.tar.gz"),
                ("linux", Backend::Cuda) => return cuda_assets(target, "ubuntu", arch, names),
                ("windows" | "linux", Backend::Rocm) if arch == "x64" => {
                    return newest_rocm(os, names);
                }
                // The Windows build carries the oneAPI runtime; the Linux ones
                // need a matching oneAPI install, so they are not offered.
                ("windows", Backend::Sycl) if arch == "x64" => "-bin-win-sycl-x64.zip".into(),
                ("macos", Backend::Metal | Backend::Cpu) => format!("-bin-macos-{arch}.tar.gz"),
                _ => return None,
            };
            one(&|name| name.starts_with("llama-") && name.ends_with(&platform))
        }
        Engine::Whisper => match (os, target.backend, arch) {
            ("windows", Backend::Cuda, "x64") => {
                let (name, _) = newest_cuda(target, names, |name| {
                    name.strip_prefix("whisper-bin-win-cuda-")?
                        .strip_suffix("-x64.zip")
                })?;
                Some(vec![name.to_owned()])
            }
            ("windows", Backend::Cpu, "x64") => one(&|name| name == "whisper-bin-x64.zip"),
            ("windows", Backend::Cpu, _) => {
                one(&|name| name == format!("whisper-bin-win-cpu-{arch}.zip"))
            }
            ("linux", Backend::Cpu, _) => {
                one(&|name| name == format!("whisper-bin-ubuntu-{arch}.tar.gz"))
            }
            _ => None,
        },
        // speech.cpp names its one archive per platform; Windows has no CPU
        // build, so the CPU placement runs the Vulkan build there.
        Engine::Speech => match (os, target.backend, arch) {
            ("windows", Backend::Vulkan, "x64") => one(&|name| {
                name.starts_with("speech-") && name.ends_with("-windows-x64-vulkan.zip")
            }),
            ("windows", Backend::Cpu, "x64") => {
                one(&|name| name.starts_with("speech-") && name.ends_with("-windows-x64-cpu.zip"))
                    .or_else(|| {
                        one(&|name| {
                            name.starts_with("speech-") && name.ends_with("-windows-x64-vulkan.zip")
                        })
                    })
            }
            ("linux", Backend::Vulkan, "x64") => {
                one(&|name| name.starts_with("speech-") && name.ends_with("-linux-x64-vulkan.zip"))
            }
            ("linux", Backend::Cpu, "x64") => {
                one(&|name| name.starts_with("speech-") && name.ends_with("-linux-x64-cpu.zip"))
            }
            ("macos", Backend::Metal | Backend::Cpu, "arm64") => {
                one(&|name| name.starts_with("speech-") && name.ends_with("-macos-arm64-metal.zip"))
            }
            _ => None,
        },
        // VOICEVOX publishes one CPU package per platform, split into numbered
        // parts when it is too large for one release asset.
        Engine::Voicevox => {
            let prefix = match (os, target.backend) {
                ("windows", Backend::Cpu) if arch == "x64" => {
                    "voicevox_engine-windows-cpu-".to_owned()
                }
                ("linux", Backend::Cpu) => format!("voicevox_engine-linux-cpu-{arch}-"),
                ("macos", Backend::Cpu | Backend::Metal) => {
                    format!("voicevox_engine-macos-{arch}-")
                }
                _ => return None,
            };
            let mut parts: Vec<String> = names
                .iter()
                .filter(|name| {
                    name.strip_prefix(&prefix).is_some_and(|rest| {
                        rest.starts_with(|c: char| c.is_ascii_digit())
                            && (rest.ends_with(".vvpp") || rest.ends_with(".vvppp"))
                    })
                })
                .map(|name| (*name).to_owned())
                .collect();
            parts.sort();
            (!parts.is_empty()).then_some(parts)
        }
    }
}

/// llama.cpp's newest ROCm build for `os`.
fn newest_rocm(os: &str, names: &[&str]) -> Option<Vec<String>> {
    let (marker, suffix) = if os == "windows" {
        ("-bin-win-rocm-", "-x64.zip")
    } else {
        ("-bin-ubuntu-rocm-", "-x64.tar.gz")
    };
    names
        .iter()
        .filter_map(|name| {
            let rest = name.strip_prefix("llama-")?;
            let (_, rest) = rest.split_once(marker)?;
            Some((parse_version(rest.strip_suffix(suffix)?)?, *name))
        })
        .max_by_key(|(version, _)| *version)
        .map(|(_, name)| vec![name.to_owned()])
}

/// The asset among `names` whose CUDA version `version_of` reads is the
/// newest the driver runs.
fn newest_cuda<'a>(
    target: &Target,
    names: &[&'a str],
    version_of: impl Fn(&'a str) -> Option<&'a str>,
) -> Option<(&'a str, &'a str)> {
    let supported = target.cuda?;
    names
        .iter()
        .filter_map(|name| {
            let version = version_of(name)?;
            let parsed = parse_version(version)?;
            (parsed <= supported).then_some((parsed, *name, version))
        })
        .max_by_key(|(parsed, _, _)| *parsed)
        .map(|(_, name, version)| (name, version))
}

/// llama.cpp's CUDA build for `os` and its CUDA runtime archive.
fn cuda_assets(target: &Target, os: &str, arch: &str, names: &[&str]) -> Option<Vec<String>> {
    let marker = format!("-bin-{os}-cuda-");
    let (build, version) = newest_cuda(target, names, |name| {
        let rest = name.strip_prefix("llama-")?;
        let (_, rest) = rest.split_once(&marker)?;
        rest.strip_suffix(&format!("-{arch}.zip"))
            .or_else(|| rest.strip_suffix(&format!("-{arch}.tar.gz")))
    })?;
    let runtime = format!("{marker}{version}-{arch}.");
    let mut assets = vec![build.to_owned()];
    if let Some(runtime) = names
        .iter()
        .find(|name| name.starts_with("cudart-") && name.contains(&runtime))
    {
        assets.push((*runtime).to_owned());
    }
    Some(assets)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The binary assets of llama.cpp b13019 (2026-12-05).
    const LLAMA: &[&str] = &[
        "cudart-llama-b13019-bin-ubuntu-cuda-12.8-x64.tar.gz",
        "cudart-llama-b13019-bin-ubuntu-cuda-13.5-arm64.tar.gz",
        "cudart-llama-b13019-bin-ubuntu-cuda-13.5-x64.tar.gz",
        "cudart-llama-bin-win-cuda-12.4-x64.zip",
        "cudart-llama-bin-win-cuda-13.5-arm64.zip",
        "cudart-llama-bin-win-cuda-13.5-x64.zip",
        "llama-b13019-bin-android-arm64-snapdragon.tar.gz",
        "llama-b13019-bin-android-arm64.tar.gz",
        "llama-b13019-bin-linux-arm64-snapdragon.tar.gz",
        "llama-b13019-bin-macos-arm64.tar.gz",
        "llama-b13019-bin-macos-x64.tar.gz",
        "llama-b13019-bin-ubuntu-26.04-s390x.tar.gz",
        "llama-b13019-bin-ubuntu-arm64.tar.gz",
        "llama-b13019-bin-ubuntu-cuda-12.8-x64.tar.gz",
        "llama-b13019-bin-ubuntu-cuda-13.5-arm64.tar.gz",
        "llama-b13019-bin-ubuntu-cuda-13.5-x64.tar.gz",
        "llama-b13019-bin-ubuntu-openvino-2026.5-x64.tar.gz",
        "llama-b13019-bin-ubuntu-rocm-10.0-x64.tar.gz",
        "llama-b13019-bin-ubuntu-s390x.tar.gz",
        "llama-b13019-bin-ubuntu-sycl-fp16-x64.tar.gz",
        "llama-b13019-bin-ubuntu-sycl-fp32-x64.tar.gz",
        "llama-b13019-bin-ubuntu-vulkan-arm64.tar.gz",
        "llama-b13019-bin-ubuntu-vulkan-x64.tar.gz",
        "llama-b13019-bin-ubuntu-x64.tar.gz",
        "llama-b13019-bin-ubuntu-zdnn-s390x.tar.gz",
        "llama-b13019-bin-win-cpu-arm64.zip",
        "llama-b13019-bin-win-cpu-x64.zip",
        "llama-b13019-bin-win-cuda-12.4-x64.zip",
        "llama-b13019-bin-win-cuda-13.5-arm64.zip",
        "llama-b13019-bin-win-cuda-13.5-x64.zip",
        "llama-b13019-bin-win-opencl-adreno-arm64.zip",
        "llama-b13019-bin-win-openvino-2026.5-x64.zip",
        "llama-b13019-bin-win-rocm-10.0-x64.zip",
        "llama-b13019-bin-win-sycl-x64.zip",
        "llama-b13019-bin-win-vulkan-arm64.zip",
        "llama-b13019-bin-win-vulkan-x64.zip",
        "llama-b13019-ui.tar.gz",
        "llama-b13019-xcframework.zip",
    ];

    /// The binary assets of whisper.cpp b5907 (2026-11-20).
    const WHISPER: &[&str] = &[
        "whisper-b5907-xcframework.zip",
        "whisper-bin-ubuntu-arm64.tar.gz",
        "whisper-bin-ubuntu-x64.tar.gz",
        "whisper-bin-win-cpu-arm64.zip",
        "whisper-bin-win-cuda-11.8.0-x64.zip",
        "whisper-bin-win-cuda-12.4.0-x64.zip",
        "whisper-bin-win-cuda-13.5-arm64.zip",
        "whisper-bin-win-opencl-adreno-arm64.zip",
        "whisper-bin-Win32.zip",
        "whisper-bin-x64.zip",
        "whisper-blas-bin-Win32.zip",
        "whisper-blas-bin-x64.zip",
    ];

    /// The binary assets of speech.cpp v0.12.0.
    const SPEECH: &[&str] = &[
        "speech-0.12.0-linux-x64-cpu.zip",
        "speech-0.12.0-linux-x64-vulkan.zip",
        "speech-0.12.0-macos-arm64-metal.zip",
        "speech-0.12.0-windows-x64-vulkan.zip",
    ];

    /// The binary assets of speech.cpp v0.12.0 plus a CPU build for Windows.
    const SPEECH_WITH_WINDOWS_CPU: &[&str] = &[
        "speech-0.12.0-linux-x64-cpu.zip",
        "speech-0.12.0-linux-x64-vulkan.zip",
        "speech-0.12.0-macos-arm64-metal.zip",
        "speech-0.12.0-windows-x64-cpu.zip",
        "speech-0.12.0-windows-x64-vulkan.zip",
    ];

    fn target(os: &str, arch: &str, backend: Backend, cuda: Option<(u32, u32)>) -> Target {
        Target {
            os: os.into(),
            arch: arch.into(),
            backend,
            cuda,
        }
    }

    fn names(assets: Option<Vec<String>>) -> Vec<String> {
        assets.unwrap_or_default()
    }

    #[test]
    fn each_platform_finds_its_llama_build() {
        let pick = |os, arch, backend| {
            names(select(
                Engine::Llama,
                &target(os, arch, backend, None),
                LLAMA,
            ))
        };
        assert_eq!(
            pick("linux", "x86_64", Backend::Vulkan),
            ["llama-b13019-bin-ubuntu-vulkan-x64.tar.gz"]
        );
        assert_eq!(
            pick("linux", "x86_64", Backend::Cpu),
            ["llama-b13019-bin-ubuntu-x64.tar.gz"]
        );
        assert_eq!(
            pick("linux", "aarch64", Backend::Cpu),
            ["llama-b13019-bin-ubuntu-arm64.tar.gz"]
        );
        assert_eq!(
            pick("macos", "aarch64", Backend::Metal),
            ["llama-b13019-bin-macos-arm64.tar.gz"]
        );
        assert_eq!(
            pick("macos", "x86_64", Backend::Cpu),
            ["llama-b13019-bin-macos-x64.tar.gz"]
        );
        assert_eq!(
            pick("windows", "x86_64", Backend::Vulkan),
            ["llama-b13019-bin-win-vulkan-x64.zip"]
        );
        assert_eq!(
            pick("windows", "aarch64", Backend::Cpu),
            ["llama-b13019-bin-win-cpu-arm64.zip"]
        );
        assert_eq!(
            pick("freebsd", "x86_64", Backend::Cpu),
            Vec::<String>::new()
        );
    }

    #[test]
    fn amd_and_intel_builds_are_found() {
        let pick = |os, arch, backend| {
            names(select(
                Engine::Llama,
                &target(os, arch, backend, None),
                LLAMA,
            ))
        };
        assert_eq!(
            pick("windows", "x86_64", Backend::Rocm),
            ["llama-b13019-bin-win-rocm-10.0-x64.zip"]
        );
        assert_eq!(
            pick("linux", "x86_64", Backend::Rocm),
            ["llama-b13019-bin-ubuntu-rocm-10.0-x64.tar.gz"]
        );
        assert_eq!(
            pick("windows", "x86_64", Backend::Sycl),
            ["llama-b13019-bin-win-sycl-x64.zip"]
        );
        assert_eq!(pick("linux", "x86_64", Backend::Sycl), Vec::<String>::new());
        assert_eq!(
            pick("windows", "aarch64", Backend::Rocm),
            Vec::<String>::new()
        );
        // whisper.cpp has no build for either; it runs on the CPU there.
        assert_eq!(
            names(select(
                Engine::Whisper,
                &target("windows", "x86_64", Backend::Rocm, None),
                WHISPER,
            )),
            Vec::<String>::new()
        );
    }

    #[test]
    fn cuda_builds_follow_the_driver_and_bring_their_runtime() {
        let pick = |os, cuda| {
            names(select(
                Engine::Llama,
                &target(os, "x86_64", Backend::Cuda, Some(cuda)),
                LLAMA,
            ))
        };
        assert_eq!(
            pick("windows", (12, 8)),
            [
                "llama-b13019-bin-win-cuda-12.4-x64.zip",
                "cudart-llama-bin-win-cuda-12.4-x64.zip"
            ]
        );
        assert_eq!(
            pick("windows", (13, 5)),
            [
                "llama-b13019-bin-win-cuda-13.5-x64.zip",
                "cudart-llama-bin-win-cuda-13.5-x64.zip"
            ]
        );
        assert_eq!(
            pick("linux", (13, 0)),
            [
                "llama-b13019-bin-ubuntu-cuda-12.8-x64.tar.gz",
                "cudart-llama-b13019-bin-ubuntu-cuda-12.8-x64.tar.gz"
            ]
        );
        assert_eq!(pick("windows", (12, 2)), Vec::<String>::new());
        assert_eq!(pick("linux", (12, 4)), Vec::<String>::new());
    }

    #[test]
    fn whisper_builds_exist_for_windows_and_linux() {
        let pick = |os, arch, backend, cuda| {
            names(select(
                Engine::Whisper,
                &target(os, arch, backend, cuda),
                WHISPER,
            ))
        };
        assert_eq!(
            pick("windows", "x86_64", Backend::Cpu, None),
            ["whisper-bin-x64.zip"]
        );
        assert_eq!(
            pick("windows", "x86_64", Backend::Cuda, Some((13, 0))),
            ["whisper-bin-win-cuda-12.4.0-x64.zip"]
        );
        assert_eq!(
            pick("windows", "aarch64", Backend::Cpu, None),
            ["whisper-bin-win-cpu-arm64.zip"]
        );
        assert_eq!(
            pick("linux", "x86_64", Backend::Cpu, None),
            ["whisper-bin-ubuntu-x64.tar.gz"]
        );
        assert_eq!(
            pick("macos", "aarch64", Backend::Cpu, None),
            Vec::<String>::new()
        );
    }

    #[test]
    fn an_official_release_points_at_its_build() {
        assert_eq!(nightly_tag(b"b13003\n"), Some("b13003".into()));
        assert_eq!(nightly_tag(b"  "), None);
        assert_eq!(nightly_tag(b"../../etc"), None);
        assert_eq!(nightly_tag(b"b1 b2"), None);
    }

    #[test]
    fn voicevox_brings_every_part_of_its_cpu_package_in_order() {
        const VOICEVOX: &[&str] = &[
            "voicevox_engine-linux-cpu-x64-0.26.2.002.vvppp",
            "voicevox_engine-linux-cpu-x64-0.26.2.001.vvppp",
            "voicevox_engine-linux-cpu-arm64-0.26.2.001.vvppp",
            "voicevox_engine-linux-nvidia-x64-0.26.2.001.vvppp",
            "voicevox_engine-macos-arm64-0.26.2.vvpp",
            "voicevox_engine-windows-cpu-0.26.2.vvpp",
            "voicevox_engine-windows-directml-0.26.2.vvpp",
        ];
        let pick = |os, arch, backend| {
            names(select(
                Engine::Voicevox,
                &target(os, arch, backend, None),
                VOICEVOX,
            ))
        };
        assert_eq!(
            pick("linux", "x86_64", Backend::Cpu),
            [
                "voicevox_engine-linux-cpu-x64-0.26.2.001.vvppp",
                "voicevox_engine-linux-cpu-x64-0.26.2.002.vvppp"
            ]
        );
        assert_eq!(
            pick("windows", "x86_64", Backend::Cpu),
            ["voicevox_engine-windows-cpu-0.26.2.vvpp"]
        );
        assert_eq!(
            pick("macos", "aarch64", Backend::Metal),
            ["voicevox_engine-macos-arm64-0.26.2.vvpp"]
        );
        // Only the CPU package is used, even where a GPU build is published.
        assert_eq!(pick("linux", "x86_64", Backend::Cuda), Vec::<String>::new());
    }

    #[test]
    fn each_platform_finds_its_speech_build() {
        let pick = |assets, os, arch, backend| {
            names(select(
                Engine::Speech,
                &target(os, arch, backend, None),
                assets,
            ))
        };
        assert_eq!(
            pick(SPEECH, "windows", "x86_64", Backend::Vulkan),
            ["speech-0.12.0-windows-x64-vulkan.zip"]
        );
        // Windows has no CPU build of its own: the CPU placement runs the
        // Vulkan build, but prefers a CPU build when the release has one.
        assert_eq!(
            pick(SPEECH, "windows", "x86_64", Backend::Cpu),
            ["speech-0.12.0-windows-x64-vulkan.zip"]
        );
        assert_eq!(
            pick(SPEECH_WITH_WINDOWS_CPU, "windows", "x86_64", Backend::Cpu),
            ["speech-0.12.0-windows-x64-cpu.zip"]
        );
        assert_eq!(
            pick(SPEECH, "linux", "x86_64", Backend::Vulkan),
            ["speech-0.12.0-linux-x64-vulkan.zip"]
        );
        assert_eq!(
            pick(SPEECH, "linux", "x86_64", Backend::Cpu),
            ["speech-0.12.0-linux-x64-cpu.zip"]
        );
        assert_eq!(
            pick(SPEECH, "macos", "aarch64", Backend::Metal),
            ["speech-0.12.0-macos-arm64-metal.zip"]
        );
        assert_eq!(
            pick(SPEECH, "macos", "aarch64", Backend::Cpu),
            ["speech-0.12.0-macos-arm64-metal.zip"]
        );
        // No build exists for another GPU backend or another architecture.
        assert_eq!(
            pick(SPEECH, "windows", "x86_64", Backend::Cuda),
            Vec::<String>::new()
        );
        assert_eq!(
            pick(SPEECH, "linux", "x86_64", Backend::Metal),
            Vec::<String>::new()
        );
        assert_eq!(
            pick(SPEECH, "macos", "x86_64", Backend::Cpu),
            Vec::<String>::new()
        );
        assert_eq!(
            pick(SPEECH, "linux", "aarch64", Backend::Cpu),
            Vec::<String>::new()
        );
    }
}
