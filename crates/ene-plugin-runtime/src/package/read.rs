//! File reads and metadata stamps for verified packages.
use super::paths::relative;
use crate::Result;
use anyhow::ensure;
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt, OpenOptionsSyncExt};
use cap_std::{
    ambient_authority,
    fs::{Dir, File as CapFile, Metadata, MetadataExt as _, OpenOptions},
    time::SystemTime,
};
use std::{
    io::Read,
    path::{Component, Path, PathBuf},
};

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Stamp {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    ctime: i64,
    #[cfg(unix)]
    ctime_nsec: i64,
}
fn stamp(metadata: &Metadata) -> Stamp {
    Stamp {
        len: metadata.len(),
        modified: metadata.modified().ok(),
        #[cfg(unix)]
        dev: metadata.dev(),
        #[cfg(unix)]
        ino: metadata.ino(),
        #[cfg(unix)]
        ctime: metadata.ctime(),
        #[cfg(unix)]
        ctime_nsec: metadata.ctime_nsec(),
    }
}
/// Rejects a package entry another principal could have written.
///
/// Unix compares the owner against the effective user and refuses group or
/// other write bits. Windows has no portable metadata for the same question, so
/// it refuses reparse points, which is the redirection a writable directory
/// would otherwise use to swap code after verification. A full owner and DACL
/// comparison needs an ACL API this crate does not depend on.
fn check_owner(metadata: &Metadata, bundled: bool) -> Result<()> {
    #[cfg(unix)]
    ensure!(
        (metadata.uid() == rustix::process::geteuid().as_raw() || (bundled && metadata.uid() == 0))
            && metadata.mode() & 0o022 == 0,
        "invalid_package"
    );
    #[cfg(not(unix))]
    let _ = bundled;
    #[cfg(windows)]
    reject_reparse(metadata)?;
    Ok(())
}

#[cfg(windows)]
fn reject_reparse(metadata: &Metadata) -> Result<()> {
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    ensure!(
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
        "invalid_package"
    );
    Ok(())
}

fn owned_dir(dir: &Dir, bundled: bool) -> Result<()> {
    let metadata = dir.dir_metadata()?;
    ensure!(metadata.is_dir(), "invalid_package");
    check_owner(&metadata, bundled)
}

/// The policy travels with a snapshot, including when an instance reopens it for verification.
#[derive(Clone, Debug)]
pub(super) enum Source {
    Import,
    Bundled(PathBuf),
    User(PathBuf),
}

impl Source {
    pub(super) fn bundled(&self) -> bool {
        matches!(self, Self::Bundled(_))
    }

    pub(super) fn open(&self, path: &Path) -> Result<Dir> {
        let library = match self {
            Self::Import => return open_source(path),
            Self::Bundled(root) | Self::User(root) => root,
        };
        let mut directory = open_library(library, self.bundled())?;
        for component in path.strip_prefix(library)?.components() {
            let Component::Normal(name) = component else {
                anyhow::bail!("invalid_package");
            };
            directory = directory.open_dir_nofollow(name)?;
            owned_dir(&directory, self.bundled())?;
        }
        Ok(directory)
    }
}

/// Traverse from the filesystem root so replacing any parent with a link cannot redirect a load.
pub(super) fn open_library(path: &Path, bundled: bool) -> Result<Dir> {
    let dir = walk_dir(path, false)?;
    owned_dir(&dir, bundled)?;
    Ok(dir)
}

/// For a new data directory, create missing components from a retained parent handle.
pub(super) fn walk_dir(path: &Path, create: bool) -> Result<Dir> {
    let absolute = std::path::absolute(path)?;
    #[cfg(target_os = "macos")]
    let absolute = ["/var", "/tmp", "/etc"]
        .into_iter()
        .find_map(|alias| {
            absolute
                .strip_prefix(alias)
                .ok()
                .map(|tail| Path::new("/private").join(&alias[1..]).join(tail))
        })
        .unwrap_or(absolute);
    let anchor = absolute
        .ancestors()
        .last()
        .ok_or_else(|| anyhow::anyhow!("invalid plugin root"))?;
    let mut dir = Dir::open_ambient_dir(anchor, ambient_authority())?;
    for component in absolute.strip_prefix(anchor)?.components() {
        let Component::Normal(name) = component else {
            anyhow::bail!("invalid plugin root");
        };
        dir = match dir.open_dir_nofollow(name) {
            Ok(child) => child,
            Err(error) if create && error.kind() == std::io::ErrorKind::NotFound => {
                let builder = cap_std::fs::DirBuilder::new();
                #[cfg(unix)]
                let builder = {
                    use cap_std::fs::DirBuilderExt as _;
                    let mut private = builder;
                    private.mode(0o700);
                    private
                };
                if let Err(error) = dir.create_dir_with(name, &builder)
                    && error.kind() != std::io::ErrorKind::AlreadyExists
                {
                    return Err(error.into());
                }
                dir.open_dir_nofollow(name)?
            }
            Err(error) => return Err(error.into()),
        };
        #[cfg(windows)]
        reject_reparse(&dir.dir_metadata()?)?;
    }
    Ok(dir)
}

/// The operator may select any import folder, including the current directory.
fn open_source(root: &Path) -> Result<Dir> {
    let dir = if let Some(name) = root.file_name() {
        let parent = root
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        Dir::open_ambient_dir(parent, ambient_authority())?.open_dir_nofollow(name)?
    } else {
        Dir::open_ambient_dir(root, ambient_authority())?
    };
    owned_dir(&dir, false)?;
    Ok(dir)
}

pub(super) fn read(root: &Dir, path: &str, limit: u64, bundled: bool) -> Result<(Vec<u8>, Stamp)> {
    let (file, stamp) = open_code(root, path, bundled)?;
    ensure!(stamp.len <= limit, "invalid_package");
    // One byte past the limit is enough to tell "exactly the limit" from "more
    // than the limit", and a saturated read length keeps a limit of `u64::MAX`
    // from wrapping.
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= limit, "invalid_package");
    Ok((bytes, stamp))
}

pub(super) fn open_code(root: &Dir, path: &str, bundled: bool) -> Result<(CapFile, Stamp)> {
    ensure!(relative(path), "invalid_package");
    let mut directory = root.try_clone()?;
    let mut components = Path::new(path).components().peekable();
    while let Some(component) = components.next() {
        if components.peek().is_none() {
            let mut options = OpenOptions::new();
            options.read(true).follow(FollowSymlinks::No).nonblock(true);
            let file = directory
                .open_with(component.as_os_str(), &options)
                .map_err(|_| anyhow::anyhow!("invalid_package"))?;
            let metadata = file.metadata()?;
            ensure!(metadata.is_file(), "invalid_package");
            check_owner(&metadata, bundled)?;
            if cap_fs_ext::MetadataExt::nlink(&metadata) != 1 {
                // System package managers can deduplicate their immutable files (e.g. Nix).
                // A user-writable inode must never be shared with another package.
                #[cfg(unix)]
                ensure!(
                    bundled
                        && metadata.uid() == 0
                        && metadata.mode() & 0o222 == 0
                        && root.dir_metadata()?.uid() == 0,
                    "invalid_package"
                );
                #[cfg(not(unix))]
                anyhow::bail!("invalid_package");
            }
            return Ok((file, stamp(&metadata)));
        }
        directory = directory
            .open_dir_nofollow(component.as_os_str())
            .map_err(|_| anyhow::anyhow!("invalid_package"))?;
        owned_dir(&directory, bundled)?;
    }
    Err(anyhow::anyhow!("invalid_package"))
}
