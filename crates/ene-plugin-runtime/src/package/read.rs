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
use std::{io::Read, path::Path};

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
fn check_owner(metadata: &Metadata) -> Result<()> {
    #[cfg(unix)]
    ensure!(
        metadata.uid() == rustix::process::geteuid().as_raw() && metadata.mode() & 0o022 == 0,
        "invalid_package"
    );
    #[cfg(windows)]
    {
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        ensure!(
            metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
            "invalid_package"
        );
    }
    Ok(())
}

fn owned_dir(dir: &Dir) -> Result<()> {
    let metadata = dir.dir_metadata()?;
    ensure!(metadata.is_dir(), "invalid_package");
    check_owner(&metadata)
}

/// Open a package root and enforce the package ownership policy.
pub(super) fn open_root(root: &Path) -> Result<Dir> {
    let dir = match root.file_name() {
        Some(name) => {
            let parent = root
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            Dir::open_ambient_dir(parent, ambient_authority())?
                .open_dir_nofollow(name)
                .map_err(|_| anyhow::anyhow!("invalid_package"))?
        }
        None => Dir::open_ambient_dir(root, ambient_authority())
            .map_err(|_| anyhow::anyhow!("invalid_package"))?,
    };
    owned_dir(&dir)?;
    Ok(dir)
}

pub(super) fn read(root: &Dir, path: &str, limit: u64) -> Result<(Vec<u8>, Stamp)> {
    let (file, stamp) = open_code(root, path)?;
    ensure!(stamp.len <= limit, "invalid_package");
    // One byte past the limit is enough to tell "exactly the limit" from "more
    // than the limit", and a saturated read length keeps a limit of `u64::MAX`
    // from wrapping.
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= limit, "invalid_package");
    Ok((bytes, stamp))
}

pub(super) fn open_code(root: &Dir, path: &str) -> Result<(CapFile, Stamp)> {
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
            ensure!(
                metadata.is_file() && cap_fs_ext::MetadataExt::nlink(&metadata) == 1,
                "invalid_package"
            );
            check_owner(&metadata)?;
            return Ok((file, stamp(&metadata)));
        }
        directory = directory
            .open_dir_nofollow(component.as_os_str())
            .map_err(|_| anyhow::anyhow!("invalid_package"))?;
        owned_dir(&directory)?;
    }
    Err(anyhow::anyhow!("invalid_package"))
}
