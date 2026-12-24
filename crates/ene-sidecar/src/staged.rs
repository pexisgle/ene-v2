//! Folders that come and go as a whole: they are put together and taken apart
//! beside their place, so whatever is in the place is complete.

use std::{
    io,
    path::{Path, PathBuf},
};
use tempfile::TempDir;
use tokio::task::spawn_blocking;

/// A folder that is being put together. It goes when it is dropped.
#[derive(Debug)]
pub struct Staged(TempDir);

impl Staged {
    /// An empty one in `folder`, which is made when it is missing.
    pub fn new_in(folder: &Path) -> io::Result<Self> {
        std::fs::create_dir_all(folder)?;
        Ok(Self(TempDir::new_in(folder)?))
    }

    /// Where to put it together. Nothing is there yet.
    pub fn path(&self) -> PathBuf {
        self.0.path().join("new")
    }

    /// Moves it to `place`, on the same disk. What is there makes way as a whole, and
    /// stays when either of the two cannot be moved.
    pub async fn put(self, place: PathBuf) -> io::Result<()> {
        spawn_blocking(move || {
            let old = self.0.path().join("old");
            let replaces = place.exists();
            if replaces {
                std::fs::rename(&place, &old)?;
            }
            let moved = std::fs::rename(self.path(), &place);
            if replaces && moved.is_err() {
                std::fs::rename(old, place)?;
            }
            moved
        })
        .await?
    }
}

/// Deletes the folder `place`, which stays as it is when it cannot be moved. One
/// that is not there is gone already.
pub async fn remove(place: PathBuf) -> io::Result<()> {
    spawn_blocking(move || {
        if !place.exists() {
            return Ok(());
        }
        let leaving = TempDir::new_in(place.parent().unwrap_or(&place))?;
        std::fs::rename(&place, leaving.path().join("old"))
    })
    .await?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_folder_takes_its_place_whole_or_leaves_what_is_there() -> io::Result<()> {
        let folder = tempfile::tempdir()?;
        let place = folder.path().join("place");
        for file in ["one", "two"] {
            let staged = Staged::new_in(folder.path())?;
            std::fs::create_dir(staged.path())?;
            std::fs::write(staged.path().join(file), "")?;
            staged.put(place.clone()).await?;
        }
        // Nothing was put together here.
        let nothing = Staged::new_in(folder.path())?;
        assert!(nothing.put(place.clone()).await.is_err());
        let names = |folder: &Path| -> io::Result<Vec<_>> {
            let entries = std::fs::read_dir(folder)?;
            entries.map(|entry| Ok(entry?.file_name())).collect()
        };
        assert_eq!(names(&place)?, ["two"]);
        assert_eq!(names(folder.path())?, ["place"]);
        for _ in 0..2 {
            remove(place.clone()).await?;
            assert_eq!(names(folder.path())?.len(), 0);
        }
        Ok(())
    }

    /// Windows moves no folder that something in it is used in.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_folder_in_use_stays_whole() -> io::Result<()> {
        use std::os::windows::fs::OpenOptionsExt as _;
        let folder = tempfile::tempdir()?;
        let place = folder.path().join("place");
        std::fs::create_dir(&place)?;
        for file in ["one", "two"] {
            std::fs::write(place.join(file), "")?;
        }
        let mut alone = std::fs::OpenOptions::new();
        let used = alone.read(true).share_mode(0).open(place.join("two"))?;
        assert!(remove(place.clone()).await.is_err());
        assert_eq!(std::fs::read_dir(&place)?.count(), 2);
        drop(used);
        remove(place.clone()).await?;
        assert!(!place.exists());
        Ok(())
    }
}
