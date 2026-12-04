//! Select and install packages under the executable and user data directories.
use super::{
    Package,
    paths::{identifier, relative},
    read::{Source, open_library, walk_dir},
};
use anyhow::{Context, Result, ensure};
use cap_std::fs::Dir;
use private_fs::PrivateDir;
use std::{
    io,
    path::{Component, Path, PathBuf},
};
use uuid::Uuid;

#[derive(Clone, Debug)]
pub struct PluginRoots {
    pub bundled: PathBuf,
    pub user: PathBuf,
}

impl PluginRoots {
    pub fn for_data(data: &Path) -> Result<Self> {
        let roots = Self {
            // Distributed alongside the host or desktop executable.
            bundled: std::env::current_exe()?.with_file_name("plugins"),
            user: std::path::absolute(data)?.join("plugins"),
        };
        roots.ensure_separate()?;
        Ok(roots)
    }

    /// Where the imported release `digest` of plugin `id` is kept.
    pub fn release(&self, id: &str, digest: &str) -> PathBuf {
        self.user.join(id).join(digest)
    }

    fn ensure_separate(&self) -> Result<()> {
        let bundled = destination(&self.bundled)?;
        let user = destination(&self.user)?;
        ensure!(
            !bundled.starts_with(&user) && !user.starts_with(&bundled),
            "plugin roots overlap"
        );
        Ok(())
    }

    /// Every executable package must be opened through one of the two roots.
    pub fn load(&self, path: &Path) -> Result<Package> {
        let (source, subpath) = if let Ok(relative) = path.strip_prefix(&self.bundled) {
            (Source::Bundled(self.bundled.clone()), relative)
        } else {
            (
                Source::User(self.user.clone()),
                path.strip_prefix(&self.user)
                    .context("outside plugin roots")?,
            )
        };
        let mut names = subpath.components();
        let Some(Component::Normal(name)) = names.next() else {
            anyhow::bail!("invalid plugin path");
        };
        let id = name
            .to_str()
            .filter(|id| identifier(id) && relative(id))
            .context("invalid plugin directory")?;
        let digest = match (names.next(), names.next()) {
            (None, None) => None,
            (Some(Component::Normal(component)), None) if !source.bundled() => Some(
                component
                    .to_str()
                    .filter(|s| is_digest(s))
                    .context("invalid plugin revision directory")?,
            ),
            _ => anyhow::bail!("invalid plugin path"),
        };
        let legacy = !source.bundled()
            && digest.is_none()
            && Uuid::try_parse(id).is_ok_and(|uuid| uuid.hyphenated().to_string() == id);
        let package = Package::load_from(path, source)?;
        ensure!(
            id == package.manifest.id || legacy,
            "plugin directory ID mismatch"
        );
        ensure!(
            digest.is_none_or(|value| value == package.revision),
            "plugin revision mismatch"
        );
        Ok(package)
    }

    /// Directly placed packages are discoverable. Managed revisions are opened by registration.
    pub fn discover(&self) -> Result<Vec<Package>> {
        self.ensure_separate()?;
        let mut packages = Vec::new();
        for (path, bundled) in [(&self.bundled, true), (&self.user, false)] {
            let entries = match open_library(path, bundled).and_then(|root| Ok(root.entries()?)) {
                Ok(entries) => entries,
                Err(error)
                    if error
                        .downcast_ref::<io::Error>()
                        .is_some_and(|err| err.kind() == io::ErrorKind::NotFound) =>
                {
                    continue;
                }
                Err(_) => {
                    tracing::warn!(bundled, "plugin directory is unavailable");
                    continue;
                }
            };
            for entry in entries {
                let Ok(entry) = entry else {
                    tracing::warn!(bundled, "plugin directory entry is unavailable");
                    continue;
                };
                let name = entry.file_name();
                let Some(id) = name
                    .to_str()
                    .filter(|name| identifier(name) && relative(name))
                else {
                    continue;
                };
                // A version store may contain many revisions but has no direct manifest.
                if entry.file_type().is_ok_and(|ty| ty.is_dir())
                    && let Ok(package) = self.load(&path.join(id))
                    && package.manifest.id == id
                {
                    packages.push(package);
                }
            }
        }
        packages.sort_by(|left, right| left.root.cmp(&right.root));
        Ok(packages)
    }

    /// Read an operator-selected source and publish its verified bytes to a managed directory.
    pub fn import(&self, path: &Path) -> Result<Package> {
        let path = std::path::absolute(path)?;
        let package = if path.starts_with(&self.bundled) || path.starts_with(&self.user) {
            self.load(&path)?
        } else {
            Package::load(&path)?
        };
        self.import_package(&package)
    }

    pub fn import_package(&self, package: &Package) -> Result<Package> {
        self.ensure_separate()?;
        let id = &package.manifest.id;
        ensure!(relative(id), "invalid plugin ID");
        let parent = self.user.join(id);
        let target = self.release(id, &package.revision);
        if let Ok(existing) = self.load(&target) {
            return Ok(existing);
        }
        walk_dir(self.user.parent().context("missing data directory")?, true)?;
        let scope = Source::User(self.user.clone());
        ensure_directory(&scope, &self.user)?;
        let directory = ensure_directory(&scope, &parent)?;
        let temp = format!(".install-{}", Uuid::new_v4());
        let stage = PrivateDir::ensure(parent.join(&temp))?;
        let outcome = write_files(&stage, package).and_then(|()| {
            // Windows does not allow renaming an open directory on all filesystems.
            drop(stage);
            // A competing publication of the same digest is valid only if the winner verifies.
            match directory.rename(&temp, &directory, &package.revision) {
                Ok(()) => {
                    #[cfg(unix)]
                    // No-follow directory handles may be O_PATH on Linux.
                    directory.open(".")?.sync_all()?;
                    #[cfg(windows)]
                    if let Ok(private) = PrivateDir::open(&parent) {
                        private.sync_all()?;
                    }
                }
                Err(error) => return self.load(&target).with_context(|| error),
            }
            self.load(&target)
        });
        let _cleanup = directory.remove_dir_all(&temp);
        outcome
    }
}

/// Resolve existing ancestors before comparing roots; a fresh installation may have neither leaf.
fn destination(path: &Path) -> Result<PathBuf> {
    let absolute = std::path::absolute(path)?;
    ensure!(
        !absolute.components().any(|c| c == Component::ParentDir),
        "invalid plugin root"
    );
    for parent in absolute.ancestors() {
        // Inaccessible leaves do not prevent discovery of the other origin. The no-follow
        // walk still rejects a leaf or parent that cannot be verified before use.
        if let Ok(resolved) = parent.canonicalize() {
            return Ok(resolved.join(absolute.strip_prefix(parent)?));
        }
    }
    anyhow::bail!("missing plugin root")
}

fn is_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|c| c.is_ascii_digit() || matches!(c, b'a'..=b'f'))
}

fn ensure_directory(scope: &Source, path: &Path) -> Result<Dir> {
    match scope.open(path) {
        Ok(dir) => Ok(dir),
        Err(error)
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::NotFound) =>
        {
            PrivateDir::ensure(path)?;
            scope.open(path)
        }
        Err(error) => Err(error),
    }
}

fn write_files(stage: &PrivateDir, package: &Package) -> Result<()> {
    for (path, (bytes, _)) in package.files.iter() {
        let path = Path::new(path);
        let name = path.file_name().context("invalid plugin file name")?;
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            stage
                .ensure_dir_all(parent)?
                .write_atomic_durable(name, bytes)?;
        } else {
            stage.write_atomic_durable(name, bytes)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
