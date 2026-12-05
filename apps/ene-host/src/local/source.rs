//! Where engines and models come from: GitHub releases for the servers,
//! Hugging Face for the weights. Each answer carries the SHA-256 the download
//! must match.
use super::{
    catalog::{Engine, File},
    hardware::Backend,
};
use anyhow::{Context as _, Result, bail, ensure};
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

/// The newest release of `engine`, or the one tagged `tag`, with the assets
/// this machine runs.
pub(crate) async fn release(
    http: &reqwest::Client,
    engine: Engine,
    tag: Option<&str>,
    target: &Target,
) -> Result<Release> {
    let path = tag.map_or_else(|| "latest".to_owned(), |tag| format!("tags/{tag}"));
    let url = format!(
        "https://api.github.com/repos/{}/releases/{path}",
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
    let body = crate::model::bounded_body(response, 4 * 1024 * 1024).await?;
    let release: GithubRelease = serde_json::from_slice(&body).context("release listing")?;
    let names: Vec<&str> = release
        .assets
        .iter()
        .map(|asset| asset.name.as_str())
        .collect();
    let wanted = select(engine, target, &names)
        .context("no prebuilt server for this platform and backend")?;
    let mut assets = Vec::new();
    for name in wanted {
        let asset = release
            .assets
            .iter()
            .find(|asset| asset.name == name)
            .context("selected asset vanished")?;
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
        assets.push(Artifact {
            name: asset.name.clone(),
            url: asset.browser_download_url.clone(),
            sha256: sha256.to_ascii_lowercase(),
            size: asset.size,
        });
    }
    Ok(Release {
        tag: release.tag_name,
        assets,
    })
}

/// Resolves a pinned Hugging Face file to its URL, digest and size. The digest
/// written in the catalog wins; otherwise the LFS digest Hugging Face reports
/// for that revision is used.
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
    let header = |name: &str| {
        response
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(|value| value.trim_matches('"').to_owned())
    };
    let reported = header("x-linked-etag").filter(|etag| is_sha256(etag));
    let size = header("x-linked-size")
        .or_else(|| header("content-length"))
        .and_then(|size| size.parse().ok())
        .unwrap_or(0);
    let sha256 = match (file.sha256, reported) {
        (Some(pinned), Some(reported)) => {
            ensure!(
                pinned.eq_ignore_ascii_case(&reported),
                "model file changed at its source"
            );
            pinned.to_ascii_lowercase()
        }
        (Some(pinned), None) => pinned.to_ascii_lowercase(),
        (None, Some(reported)) => reported.to_ascii_lowercase(),
        (None, None) => bail!("model source publishes no SHA-256 digest"),
    };
    Ok(Artifact {
        name: file.name().to_owned(),
        url,
        sha256,
        size,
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
    /// The newest CUDA major version the driver runs.
    pub cuda: Option<u32>,
}

/// The release assets that make up `engine`'s server for `target`: the archive
/// and, for llama.cpp's CUDA build on Windows, the CUDA runtime beside it.
pub(crate) fn select(engine: Engine, target: &Target, names: &[&str]) -> Option<Vec<String>> {
    let archive = |name: &str| name.ends_with(".zip") || name.ends_with(".tar.gz");
    let arch = match target.arch.as_str() {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        _ => return None,
    };
    match engine {
        Engine::Llama => {
            let platform = match (target.os.as_str(), target.backend) {
                ("windows", Backend::Cpu) => format!("-bin-win-cpu-{arch}."),
                ("windows", Backend::Vulkan) => format!("-bin-win-vulkan-{arch}."),
                ("windows", Backend::Cuda) => return cuda_assets(target, arch, names),
                ("linux", Backend::Cpu) => format!("-bin-ubuntu-{arch}."),
                ("linux", Backend::Vulkan) => format!("-bin-ubuntu-vulkan-{arch}."),
                ("macos", Backend::Metal | Backend::Cpu) => format!("-bin-macos-{arch}."),
                _ => return None,
            };
            names
                .iter()
                .filter(|name| archive(name))
                .find(|name| name.starts_with("llama-") && name.contains(&platform))
                .map(|name| vec![(*name).to_owned()])
        }
        Engine::Whisper => {
            if target.os != "windows" || arch != "x64" {
                return None;
            }
            let cublas = target.backend == Backend::Cuda;
            names
                .iter()
                .filter(|name| archive(name))
                .filter(|name| name.ends_with("-bin-x64.zip"))
                .find(|name| {
                    if cublas {
                        name.starts_with("whisper-cublas-12")
                    } else {
                        **name == "whisper-bin-x64.zip"
                    }
                })
                .map(|name| vec![(*name).to_owned()])
        }
    }
}

/// The CUDA build whose CUDA major the driver runs, newest first, and its
/// matching runtime archive.
fn cuda_assets(target: &Target, arch: &str, names: &[&str]) -> Option<Vec<String>> {
    let supported = target.cuda?;
    let mut builds: Vec<(Vec<u32>, &str)> = names
        .iter()
        .filter(|name| name.starts_with("llama-") && name.ends_with(".zip"))
        .filter_map(|name| {
            let (_, rest) = name.split_once("-bin-win-cuda-")?;
            let version = rest.strip_suffix(&format!("-{arch}.zip"))?;
            let parts: Vec<u32> = version
                .split('.')
                .map(str::parse)
                .collect::<Result<_, _>>()
                .ok()?;
            (parts.first()? <= &supported).then_some((parts, *name))
        })
        .collect();
    builds.sort();
    let (version, build) = builds.pop()?;
    let version = version
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(".");
    let runtime = format!("cudart-llama-bin-win-cuda-{version}-{arch}.zip");
    let mut assets = vec![build.to_owned()];
    if names.contains(&runtime.as_str()) {
        assets.push(runtime);
    }
    Some(assets)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LLAMA: &[&str] = &[
        "cudart-llama-bin-win-cuda-12.4-x64.zip",
        "cudart-llama-bin-win-cuda-13.1-x64.zip",
        "llama-b7400-bin-macos-arm64.tar.gz",
        "llama-b7400-bin-ubuntu-vulkan-x64.tar.gz",
        "llama-b7400-bin-ubuntu-x64.tar.gz",
        "llama-b7400-bin-win-cpu-x64.zip",
        "llama-b7400-bin-win-cuda-12.4-x64.zip",
        "llama-b7400-bin-win-cuda-13.1-x64.zip",
        "llama-b7400-bin-win-vulkan-x64.zip",
        "llama-b7400-xcframework.zip",
    ];

    fn target(os: &str, arch: &str, backend: Backend, cuda: Option<u32>) -> Target {
        Target {
            os: os.into(),
            arch: arch.into(),
            backend,
            cuda,
        }
    }

    #[test]
    fn each_platform_finds_its_build() {
        let pick = |target: Target| select(Engine::Llama, &target, LLAMA);
        assert_eq!(
            pick(target("linux", "x86_64", Backend::Vulkan, None)),
            Some(vec!["llama-b7400-bin-ubuntu-vulkan-x64.tar.gz".into()])
        );
        assert_eq!(
            pick(target("linux", "x86_64", Backend::Cpu, None)),
            Some(vec!["llama-b7400-bin-ubuntu-x64.tar.gz".into()])
        );
        assert_eq!(
            pick(target("macos", "aarch64", Backend::Metal, None)),
            Some(vec!["llama-b7400-bin-macos-arm64.tar.gz".into()])
        );
        assert_eq!(
            pick(target("windows", "x86_64", Backend::Vulkan, None)),
            Some(vec!["llama-b7400-bin-win-vulkan-x64.zip".into()])
        );
        assert_eq!(
            pick(target("linux", "x86_64", Backend::Cuda, Some(12))),
            None
        );
    }

    #[test]
    fn cuda_builds_follow_the_driver_and_bring_their_runtime() {
        let pick = |cuda| {
            select(
                Engine::Llama,
                &target("windows", "x86_64", Backend::Cuda, Some(cuda)),
                LLAMA,
            )
        };
        assert_eq!(
            pick(12),
            Some(vec![
                "llama-b7400-bin-win-cuda-12.4-x64.zip".into(),
                "cudart-llama-bin-win-cuda-12.4-x64.zip".into()
            ])
        );
        assert_eq!(
            pick(13),
            Some(vec![
                "llama-b7400-bin-win-cuda-13.1-x64.zip".into(),
                "cudart-llama-bin-win-cuda-13.1-x64.zip".into()
            ])
        );
        assert_eq!(pick(11), None);
    }

    #[test]
    fn whisper_has_prebuilt_servers_only_on_windows() {
        let names = [
            "whisper-bin-x64.zip",
            "whisper-cublas-12.4.0-bin-x64.zip",
            "whisper-bin-Win32.zip",
        ];
        let pick = |target: Target| select(Engine::Whisper, &target, &names);
        assert_eq!(
            pick(target("windows", "x86_64", Backend::Vulkan, None)),
            Some(vec!["whisper-bin-x64.zip".into()])
        );
        assert_eq!(
            pick(target("windows", "x86_64", Backend::Cuda, Some(12))),
            Some(vec!["whisper-cublas-12.4.0-bin-x64.zip".into()])
        );
        assert_eq!(pick(target("linux", "x86_64", Backend::Cpu, None)), None);
    }
}
