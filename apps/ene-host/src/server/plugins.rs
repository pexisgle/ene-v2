//! Host plugin wiring: the five built-in plugins are wired in process through
//! remoc's local use ([`PluginHandle::local`]) — the clients and servers meet
//! directly, so no duplex channel is opened and no byte is serialized — while
//! external Rust plugin executables are discovered under `<state>/plugins/<id>/`
//! and spawned over dedicated IPC (Named Pipe on Windows, Unix Domain Socket on
//! Unix), speaking the same contract over the wire.

use crate::paths::HostDirs;
use ene_domain::id::{PluginId, validate_plugin_id};
use ene_host_kernel::Kernel;
use ene_plugin_abi::host::PluginHandle;
use ene_plugin_abi::rpc::spawn_plugin_process;
use ene_plugin_approval::ApprovalPlugin;
use ene_plugin_host_tools::HostToolsPlugin;
use ene_plugin_memory::MemoryPlugin;
use ene_plugin_perception::PerceptionPlugin;
use ene_plugin_providers::CloudProvidersPlugin;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Wires the five built-in plugins in process through the unified `remoc`
/// contract, discovers and starts external Rust plugin executables under
/// `<state>/plugins/<id>/`, and registers any programmatic `extra_plugins`.
pub(super) async fn register_all(
    kernel: &Kernel,
    dirs: &HostDirs,
    extra_plugins: &[Arc<PluginHandle>],
) -> anyhow::Result<()> {
    let built_in: [PluginHandle; 5] = [
        PluginHandle::local(Arc::new(CloudProvidersPlugin::new())),
        PluginHandle::local(Arc::new(MemoryPlugin::new())),
        PluginHandle::local(Arc::new(ApprovalPlugin::new())),
        PluginHandle::local(Arc::new(PerceptionPlugin::new())),
        PluginHandle::local(Arc::new(HostToolsPlugin::new())),
    ];
    for handle in built_in {
        kernel.register_plugin(Arc::new(handle), true).await?;
    }

    load_external_plugins(kernel, &dirs.plugins_dir()).await;

    for plugin in extra_plugins {
        kernel.register_plugin(plugin.clone(), false).await?;
    }
    Ok(())
}

/// Scans `plugins_dir` for `<plugin_id>/` subdirectories containing a single
/// Rust plugin executable and connects each one over dedicated IPC.
///
/// Failures (bad ABI version, missing executable, mismatched `descriptor.id`,
/// startup crash) are recorded via [`Kernel::record_plugin_load_failure`] so
/// the host still boots and settings screens report the exact reason.
async fn load_external_plugins(kernel: &Kernel, plugins_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(plugins_dir) else {
        return;
    };
    let mut dirs: Vec<(String, PathBuf)> = entries
        .flatten()
        .map(|entry| {
            (
                entry.file_name().to_string_lossy().into_owned(),
                entry.path(),
            )
        })
        .collect();
    dirs.sort_by(|left, right| left.0.cmp(&right.0));

    for (name, path) in dirs {
        let Some(expected_id) = external_plugin_id(&name, &path) else {
            continue;
        };
        if let Err(error) = load_one_external(kernel, &expected_id, &path).await {
            tracing::warn!(plugin = %expected_id, %error, "external plugin failed to load");
            kernel.record_plugin_load_failure(expected_id, error.to_string());
        }
    }
}

/// Validates that `path` is a real (non-symlink) directory whose name is a
/// valid [`PluginId`].
fn external_plugin_id(name: &str, path: &Path) -> Option<PluginId> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() {
        tracing::warn!(path = %path.display(), "skipping symlinked external plugin directory");
        return None;
    }
    if !meta.is_dir() {
        return None;
    }
    if let Err(error) = validate_plugin_id(name) {
        tracing::warn!(dir = %name, %error, "skipping external plugin folder with invalid id");
        return None;
    }
    Some(PluginId::from(name))
}

async fn load_one_external(
    kernel: &Kernel,
    expected_id: &PluginId,
    dir: &Path,
) -> anyhow::Result<()> {
    let exe = find_plugin_executable(dir, expected_id)?;
    let remote = spawn_plugin_process(&exe, std::iter::empty::<&str>()).await?;
    let declared_id = remote.descriptor().id.clone();
    if &declared_id != expected_id {
        anyhow::bail!(
            "external plugin declared id `{declared_id}` but lives in folder `{expected_id}`"
        );
    }
    kernel.register_plugin(Arc::new(remote), false).await?;
    tracing::info!(plugin = %expected_id, exe = %exe.display(), "external plugin loaded");
    Ok(())
}

/// Locates the single executable inside `<plugins>/<plugin_id>/`, preferring
/// an exact `<plugin_id>` match and rejecting symlinks.
fn find_plugin_executable(dir: &Path, plugin_id: &PluginId) -> anyhow::Result<PathBuf> {
    let preferred = preferred_exe_name(plugin_id);
    let preferred_path = dir.join(&preferred);
    if let Ok(meta) = std::fs::symlink_metadata(&preferred_path) {
        if meta.file_type().is_symlink() {
            anyhow::bail!("plugin executable `{preferred}` must not be a symlink");
        }
        if meta.is_file() && is_executable_file(&preferred_path, &meta) {
            return Ok(preferred_path);
        }
    }

    let mut candidates = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        if is_executable_file(&path, &meta) {
            candidates.push(path);
        }
    }
    candidates.sort();
    match candidates.len() {
        0 => anyhow::bail!("no executable found in plugin folder `{}`", dir.display()),
        1 => Ok(candidates.remove(0)),
        count => anyhow::bail!(
            "found {count} executables in `{}`; name the entrypoint `{preferred}`",
            dir.display()
        ),
    }
}

fn preferred_exe_name(plugin_id: &PluginId) -> String {
    #[cfg(windows)]
    {
        format!("{}.exe", plugin_id.as_str())
    }
    #[cfg(not(windows))]
    {
        plugin_id.as_str().to_owned()
    }
}

#[cfg(windows)]
fn is_executable_file(path: &Path, _meta: &std::fs::Metadata) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
}

#[cfg(unix)]
fn is_executable_file(_path: &Path, meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o111 != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_exe(dir: &Path, name: &str) -> anyhow::Result<PathBuf> {
        let path = dir.join(name);
        std::fs::write(&path, b"not-a-real-binary")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&path)?.permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&path, perms)?;
        }
        Ok(path)
    }

    #[test]
    fn finds_preferred_or_sole_executable_and_rejects_ambiguity() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let id = PluginId::from("ext.demo");

        // Empty folder fails cleanly.
        assert!(find_plugin_executable(temp.path(), &id).is_err());

        // Sole executable is picked up.
        let single_name = if cfg!(windows) {
            "custom-name.exe"
        } else {
            "custom-name"
        };
        let single = write_exe(temp.path(), single_name)?;
        assert_eq!(find_plugin_executable(temp.path(), &id)?, single);

        // Two non-preferred executables are ambiguous.
        let second_name = if cfg!(windows) { "other.exe" } else { "other" };
        let _second = write_exe(temp.path(), second_name)?;
        assert!(find_plugin_executable(temp.path(), &id).is_err());

        // Adding `<id>` / `<id>.exe` disambiguates cleanly.
        let preferred = write_exe(temp.path(), &preferred_exe_name(&id))?;
        assert_eq!(find_plugin_executable(temp.path(), &id)?, preferred);
        Ok(())
    }
}
