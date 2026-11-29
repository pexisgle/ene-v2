use crate::plugin_runtime::Package;
use anyhow::{Result, ensure};
use private_fs::PrivateDir;
use std::path::{Path, PathBuf};

pub(super) fn install(state: &Path, package: &Package) -> Result<PathBuf> {
    let root = state.join("plugins");
    PrivateDir::ensure(&root)?;
    let directory = root.join(uuid::Uuid::new_v4().to_string());
    let copy = (|| {
        PrivateDir::ensure(&directory)?;
        for name in std::iter::once("manifest.json").chain(
            package
                .manifest
                .entrypoints
                .iter()
                .map(|entry| entry.file.as_str())
                .filter(|name| !name.is_empty()),
        ) {
            let file = directory.join(name);
            let parent = file.parent().unwrap_or(&directory);
            std::fs::create_dir_all(parent)?;
            std::fs::write(file, package.code(name)?)?;
        }
        ensure!(
            Package::load(&directory)?.revision == package.revision,
            "installed plugin digest differs"
        );
        Ok(())
    })();
    if copy.is_err() {
        let _removed = std::fs::remove_dir_all(&directory);
    }
    copy?;
    Ok(directory)
}

pub(super) fn is_installed(state: &Path, path: &Path) -> bool {
    path.parent() == Some(state.join("plugins").as_path())
        && path
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .is_some_and(|name| uuid::Uuid::parse_str(name).is_ok())
}

pub(crate) async fn retire(state: &Path, path: &str) {
    let path = PathBuf::from(path);
    if is_installed(state, &path)
        && let Err(error) = tokio::fs::remove_dir_all(path).await
        && error.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!("retired plugin package could not be removed");
    }
}
