//! The 3D models companions wear, each stored once under the digest of its
//! bytes. That digest is the avatar's ID, on every host and every desktop.

use crate::{
    actor::id,
    error::{invalid, missing},
};
use anyhow::Result;
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::Arc,
};

/// The folder the models are kept in.
#[derive(Clone)]
pub(crate) struct Avatars(Arc<Path>);

impl Avatars {
    pub(crate) fn open(state: &Path) -> Result<Self> {
        let folder = state.join("avatars");
        std::fs::create_dir_all(&folder)?;
        Ok(Self(folder.into()))
    }

    fn path(&self, id: &str) -> PathBuf {
        self.0.join(format!("{id}.vrm"))
    }

    /// Stores a VRM and answers its ID.
    pub(crate) async fn store(&self, model: Vec<u8>) -> Result<String> {
        let avatars = self.clone();
        tokio::task::spawn_blocking(move || avatars.write(&model)).await?
    }

    fn write(&self, model: &[u8]) -> Result<String> {
        if model.len() > ene_rpc::CharacterPackage::MAX_AVATAR || vrm_meta(model).is_none() {
            return Err(invalid("invalid VRM asset"));
        }
        let digest = hex::encode(Sha256::digest(model));
        let path = self.path(&digest);
        if !path.try_exists()? {
            // A model is only ever seen whole, even after a crash.
            let staging = self.0.join(format!("{}.tmp", id()));
            std::fs::write(&staging, model)?;
            std::fs::rename(&staging, &path)?;
        }
        Ok(digest)
    }

    pub(crate) async fn read(&self, id: &str) -> Result<Vec<u8>> {
        let gone = || missing("avatar not found");
        if !is_id(id) {
            return Err(gone());
        }
        match tokio::fs::read(self.path(id)).await {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Err(gone()),
            read => Ok(read?),
        }
    }

    /// Deletes every model but the `worn` ones, and what a crash left behind.
    /// A file that is in use stays until the next start.
    pub(crate) fn keep_only(&self, worn: &HashSet<String>) -> Result<()> {
        let worn: HashSet<PathBuf> = worn.iter().map(|id| self.path(id)).collect();
        for entry in std::fs::read_dir(&self.0)? {
            let path = entry?.path();
            if !worn.contains(&path)
                && let Err(error) = std::fs::remove_file(&path)
            {
                tracing::warn!(path = %path.display(), %error, "could not delete an unused model");
            }
        }
        Ok(())
    }
}

/// Whether `text` is an avatar's ID, which is safe to name a file after.
pub(crate) fn is_id(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// What a VRM says about itself and its license; nothing for any other file.
fn vrm_meta(model: &[u8]) -> Option<Value> {
    let word = |at: usize| {
        let bytes = model.get(at..at + 4)?;
        usize::try_from(u32::from_le_bytes(bytes.try_into().ok()?)).ok()
    };
    if model.get(..8)? != b"glTF\x02\x00\x00\x00"
        || word(8)? != model.len()
        || model.get(16..20)? != b"JSON"
    {
        return None;
    }
    let document: Value = serde_json::from_slice(model.get(20..)?.get(..word(12)?)?).ok()?;
    let extensions = document.get("extensions")?;
    extensions
        .get("VRMC_vrm")
        .or_else(|| extensions.get("VRM"))?
        .get("meta")
        .cloned()
}

/// Whether the license of a VRM, 1.0 or 0.x, lets anyone pass it on.
pub(crate) fn can_redistribute(model: &[u8]) -> bool {
    vrm_meta(model).is_some_and(|meta| {
        meta["allowRedistribution"].as_bool().unwrap_or_else(|| {
            matches!(
                meta["licenseName"].as_str(),
                Some(
                    "CC0"
                        | "CC_BY"
                        | "CC_BY_NC"
                        | "CC_BY_SA"
                        | "CC_BY_NC_SA"
                        | "CC_BY_ND"
                        | "CC_BY_NC_ND"
                )
            )
        })
    })
}

/// The smallest file that counts as a VRM, whose metadata is `meta`.
#[cfg(test)]
pub(crate) fn vrm(meta: &Value) -> Vec<u8> {
    let json = serde_json::json!({"extensions": {"VRMC_vrm": {"meta": meta}}}).to_string();
    let word = |value: usize| u32::try_from(value).unwrap_or_default().to_le_bytes();
    let mut model = b"glTF\x02\x00\x00\x00".to_vec();
    model.extend_from_slice(&word(20 + json.len()));
    model.extend_from_slice(&word(json.len()));
    model.extend_from_slice(b"JSON");
    model.extend_from_slice(json.as_bytes());
    model
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn files(avatars: &Avatars) -> Result<usize> {
        Ok(std::fs::read_dir(&avatars.0)?.count())
    }

    #[tokio::test]
    async fn a_model_is_stored_once_and_read_by_its_digest() -> Result<()> {
        let state = tempfile::tempdir()?;
        let avatars = Avatars::open(state.path())?;
        let model = vrm(&json!({"name": "test"}));
        let id = avatars.store(model.clone()).await?;
        assert_eq!(id, hex::encode(Sha256::digest(&model)));
        assert_eq!(avatars.store(model.clone()).await?, id);
        assert_eq!(avatars.read(&id).await?, model);
        assert_eq!(files(&avatars)?, 1);
        Ok(())
    }

    #[tokio::test]
    async fn only_a_vrm_within_the_size_limit_is_stored() -> Result<()> {
        let state = tempfile::tempdir()?;
        let avatars = Avatars::open(state.path())?;
        let too_large = vec![0; ene_rpc::CharacterPackage::MAX_AVATAR + 1];
        for refused in [b"not a model".to_vec(), too_large] {
            assert!(avatars.store(refused).await.is_err());
        }
        assert_eq!(files(&avatars)?, 0);
        Ok(())
    }

    /// An ID names a file, so nothing else may reach the file system.
    #[tokio::test]
    async fn only_an_id_reads_a_file() -> Result<()> {
        let state = tempfile::tempdir()?;
        let avatars = Avatars::open(state.path())?;
        std::fs::write(state.path().join("secret.vrm"), b"private")?;
        for id in ["../secret", "", &"0".repeat(64)] {
            assert!(avatars.read(id).await.is_err(), "{id}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn unused_models_and_partial_files_are_deleted() -> Result<()> {
        let state = tempfile::tempdir()?;
        let avatars = Avatars::open(state.path())?;
        let used = avatars.store(vrm(&json!({"name": "used"}))).await?;
        avatars.store(vrm(&json!({"name": "unused"}))).await?;
        std::fs::write(avatars.0.join("left.tmp"), b"partial")?;
        avatars.keep_only(&HashSet::from([used.clone()]))?;
        assert_eq!(files(&avatars)?, 1);
        assert!(avatars.path(&used).try_exists()?);
        Ok(())
    }

    #[test]
    fn a_license_must_say_that_a_model_may_be_passed_on() {
        for (meta, allowed) in [
            (json!({"allowRedistribution": true}), true),
            (json!({"allowRedistribution": false}), false),
            (json!({"licenseName": "CC_BY"}), true),
            (json!({"licenseName": "Redistribution_Prohibited"}), false),
            (json!({"name": "no license"}), false),
        ] {
            assert_eq!(can_redistribute(&vrm(&meta)), allowed, "{meta}");
        }
    }
}
