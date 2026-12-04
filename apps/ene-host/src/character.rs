use crate::{
    actor::{Actor, id},
    configuration::validate_profile,
    error::{invalid, missing},
    store,
};
use anyhow::Result;
use ene_rpc as w;
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use std::path::{Path, PathBuf};
use tokio::io::AsyncReadExt as _;

pub(crate) mod reactions;

const MAX_AVATAR_BYTES: usize = 32 * 1024 * 1024;

pub(crate) struct CharacterExport {
    package: w::CharacterPackage,
    avatar: Option<PathBuf>,
}

impl CharacterExport {
    pub(crate) async fn finish(mut self) -> w::CharacterPackage {
        if let Some(path) = self.avatar {
            export_avatar(&mut self.package, &path).await;
        }
        self.package
    }
}

pub(crate) async fn prepare_character_export(
    actor: &Actor,
    request: w::ExportRequest,
) -> Result<CharacterExport> {
    if !request.companion_id.is_empty() {
        if !request.id.is_empty() || !request.avatar || request.profile || request.voice {
            return Err(invalid(
                "companion export supports only the avatar override",
            ));
        }
        let companion = actor.companion(&request.companion_id).await?;
        let model = companion
            .avatar_override
            .as_option()
            .and_then(|body| body.model.as_deref())
            .filter(|model| !model.is_empty())
            .ok_or_else(|| missing("companion avatar override not found"))?;
        return Ok(CharacterExport {
            package: w::CharacterPackage {
                version: 1,
                ..Default::default()
            },
            avatar: Some(PathBuf::from(model)),
        });
    }
    let mut db = actor.db.acquire().await?;
    let character = store::get::<w::Character>(&mut db, "character", &request.id)
        .await?
        .ok_or_else(|| missing("character not found"))?;
    let package = w::CharacterPackage {
        version: 1,
        profile: if request.profile {
            character.profile
        } else {
            Default::default()
        },
        voice: request.voice.then_some(character.voice),
        voice_tuning: if request.voice {
            character.voice_tuning
        } else {
            Default::default()
        },
        ..Default::default()
    };
    Ok(CharacterExport {
        package,
        avatar: (request.avatar && !character.avatar.is_empty())
            .then(|| PathBuf::from(character.avatar)),
    })
}

/// A validated character import whose avatar is already stored by content,
/// so a large model is never hashed or written on the host actor.
pub(crate) struct CharacterImport {
    mutation: w::Mutation,
    hash: String,
    character_id: String,
    package: w::CharacterPackage,
    avatar: Option<PathBuf>,
}

impl CharacterImport {
    /// Checks the package and stores its avatar under `avatars`. This blocks
    /// on hashing and file IO, so it runs on a blocking thread.
    pub(crate) fn prepare(avatars: &Path, mut request: w::ImportRequest) -> Result<Self> {
        let mutation = store::key(request.mutation.as_option())?.clone();
        let hash = store::fingerprint(&("import_character", &request))?;
        let mut package = request
            .package
            .take()
            .ok_or_else(|| invalid("character package required"))?;
        if package.version != 1 || package.avatar.len() > MAX_AVATAR_BYTES {
            return Err(invalid("unsupported character package"));
        }
        if package.profile.is_set() {
            validate_profile(&package.profile)?;
        }
        let avatar = std::mem::take(&mut package.avatar);
        let avatar = if avatar.is_empty() {
            None
        } else {
            Some(store_avatar(avatars, &avatar)?)
        };
        Ok(Self {
            mutation,
            hash,
            character_id: request.character_id,
            package,
            avatar,
        })
    }
}

/// Writes a VRM under its content digest, once.
fn store_avatar(avatars: &Path, bytes: &[u8]) -> Result<PathBuf> {
    if model_metadata(bytes).is_none() {
        return Err(invalid("invalid VRM asset"));
    }
    let path = avatars.join(format!("{}.vrm", hex::encode(Sha256::digest(bytes))));
    if !path.try_exists()? {
        let staging = avatars.join(format!("{}.tmp", id()));
        std::fs::write(&staging, bytes)?;
        std::fs::rename(&staging, &path)?;
    }
    Ok(path)
}

pub(crate) async fn import_character(
    actor: &mut Actor,
    import: CharacterImport,
) -> Result<w::Character> {
    let CharacterImport {
        mutation,
        hash,
        character_id,
        package,
        avatar,
    } = import;
    let mut db = actor.db.acquire().await?;
    if let Some(saved) = store::replay(&mut db, &mutation.request_key, &hash).await? {
        return Ok(saved);
    }
    let mut character = if character_id.is_empty() {
        w::Character {
            id: id(),
            profile: Some(w::Profile {
                name: "コンパニオン".into(),
                ..Default::default()
            })
            .into(),
            ..Default::default()
        }
    } else {
        store::get(&mut db, "character", &character_id)
            .await?
            .ok_or_else(|| missing("character not found"))?
    };
    if package.profile.is_set() {
        character.profile = package.profile;
    }
    if let Some(voice) = package.voice {
        character.voice = voice;
    }
    if package.voice_tuning.is_set() {
        character.voice_tuning = package.voice_tuning;
    }
    if let Some(path) = avatar {
        character.avatar = path.to_string_lossy().into_owned();
    }
    drop(db);
    let saved = crate::configuration::save_setting(&actor.db, &mutation, &hash, character).await?;
    actor.announce_snapshot().await?;
    Ok(saved)
}

async fn export_avatar(package: &mut w::CharacterPackage, path: &Path) {
    match read_avatar(path).await {
        Ok(bytes) if can_redistribute(&bytes) => package.avatar = bytes,
        _ => package
            .warnings
            .push("再配布許可を確認できないため、モデルを除外しました。".into()),
    }
}

async fn read_avatar(path: &Path) -> Result<Vec<u8>> {
    let mut options = tokio::fs::OpenOptions::new();
    options.read(true);
    // A file replaced while opening must never block before the type check.
    #[cfg(unix)]
    options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
    let file = options.open(path).await?;
    let metadata = file.metadata().await?;
    if !metadata.is_file() || metadata.len() > MAX_AVATAR_BYTES as u64 {
        return Err(invalid("invalid avatar asset type or size"));
    }
    let mut bytes = Vec::new();
    file.take(MAX_AVATAR_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .await?;
    if bytes.len() > MAX_AVATAR_BYTES {
        return Err(invalid("avatar asset exceeds size limit"));
    }
    Ok(bytes)
}

fn model_metadata(data: &[u8]) -> Option<Value> {
    let total = u32::from_le_bytes(data.get(8..12)?.try_into().ok()?) as usize;
    if data.get(..8)? != b"glTF\x02\x00\x00\x00"
        || total != data.len()
        || data.get(16..20)? != b"JSON"
    {
        return None;
    }
    let length = u32::from_le_bytes(data.get(12..16)?.try_into().ok()?) as usize;
    let document: Value = serde_json::from_slice(data.get(20..)?.get(..length)?).ok()?;
    let extensions = document.get("extensions")?;
    extensions
        .get("VRMC_vrm")
        .or_else(|| extensions.get("VRM"))?
        .get("meta")
        .cloned()
}

fn can_redistribute(data: &[u8]) -> bool {
    model_metadata(data).is_some_and(|meta| {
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

pub(crate) fn default_profile() -> w::Profile {
    let persona = ene_core::persona::Persona::default_ene();
    w::Profile {
        name: persona.name,
        persona: persona.persona,
        speech: persona.speech,
        facets: persona.facets,
        examples: persona.examples,
        background: persona.background,
        expressions: persona.expressions,
        ..Default::default()
    }
}

pub(crate) fn persona(profile: w::Profile) -> ene_core::persona::Persona {
    ene_core::persona::Persona {
        name: profile.name,
        persona: profile.persona,
        speech: profile.speech,
        facets: profile.facets,
        examples: profile.examples,
        background: profile.background,
        expressions: profile.expressions,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn packages_preserve_voice_tuning_and_respect_the_export_scope() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (host, running) = Actor::start(dir.path().to_owned()).await?;
        let character = host
            .call(|actor| {
                Box::pin(async move {
                    let mut character = actor
                        .snapshot()
                        .await?
                        .characters
                        .into_iter()
                        .find(|character| character.id == "ene")
                        .ok_or_else(|| missing("default character not found"))?;
                    character.voice = "fixture-speaker".into();
                    character.voice_tuning = Some(w::VoiceTuning {
                        speed: 1.3,
                        pitch: -0.1,
                        style: "fixture style".into(),
                        ..Default::default()
                    })
                    .into();
                    actor
                        .put_character(w::CharacterChange {
                            mutation: Some(w::Mutation {
                                request_key: "configure-voice".into(),
                                revision: character.revision,
                                ..Default::default()
                            })
                            .into(),
                            character: Some(character).into(),
                            ..Default::default()
                        })
                        .await
                })
            })
            .await?;
        let voice = host
            .call(|actor| {
                Box::pin(prepare_character_export(
                    actor,
                    w::ExportRequest {
                        id: "ene".into(),
                        voice: true,
                        ..Default::default()
                    },
                ))
            })
            .await?
            .finish()
            .await;
        let profile = host
            .call(|actor| {
                Box::pin(prepare_character_export(
                    actor,
                    w::ExportRequest {
                        id: "ene".into(),
                        profile: true,
                        ..Default::default()
                    },
                ))
            })
            .await?
            .finish()
            .await;
        assert!(profile.voice.is_none() && !profile.voice_tuning.is_set());
        assert_eq!(voice.voice.as_deref(), Some(character.voice.as_str()));
        let import = CharacterImport::prepare(
            &dir.path().join("avatars"),
            w::ImportRequest {
                mutation: Some(w::Mutation {
                    request_key: "import-voice".into(),
                    ..Default::default()
                })
                .into(),
                package: Some(voice).into(),
                ..Default::default()
            },
        )?;
        let imported = host
            .call(move |actor| Box::pin(import_character(actor, import)))
            .await?;
        assert_eq!(imported.voice_tuning, character.voice_tuning);
        assert_eq!(imported.voice, character.voice);
        host.shutdown.cancel();
        running.await?;
        Ok(())
    }

    fn vrm() -> Vec<u8> {
        let json = br#"{"extensions":{"VRMC_vrm":{"meta":{"name":"test"}}}}"#;
        let total = 20 + json.len();
        let mut bytes = b"glTF\x02\x00\x00\x00".to_vec();
        bytes.extend_from_slice(&u32::try_from(total).unwrap_or_default().to_le_bytes());
        bytes.extend_from_slice(&u32::try_from(json.len()).unwrap_or_default().to_le_bytes());
        bytes.extend_from_slice(b"JSON");
        bytes.extend_from_slice(json);
        bytes
    }

    fn avatar_import(avatar: Vec<u8>) -> w::ImportRequest {
        w::ImportRequest {
            mutation: Some(w::Mutation {
                request_key: "import-avatar".into(),
                ..Default::default()
            })
            .into(),
            package: Some(w::CharacterPackage {
                version: 1,
                avatar,
                ..Default::default()
            })
            .into(),
            ..Default::default()
        }
    }

    #[test]
    fn an_import_stores_its_avatar_by_content_before_reaching_the_actor() -> Result<()> {
        let avatars = tempfile::tempdir()?;
        let model = vrm();
        let first = CharacterImport::prepare(avatars.path(), avatar_import(model.clone()))?;
        let second = CharacterImport::prepare(avatars.path(), avatar_import(model.clone()))?;
        let path = first.avatar.clone().unwrap_or_default();
        assert_eq!(second.avatar, Some(path.clone()));
        assert_eq!(std::fs::read(&path)?, model);
        assert_eq!(first.package.avatar, Vec::<u8>::new());
        assert_eq!(std::fs::read_dir(avatars.path())?.count(), 1);
        let invalid =
            CharacterImport::prepare(avatars.path(), avatar_import(b"not a model".to_vec()));
        assert!(invalid.is_err());
        assert_eq!(std::fs::read_dir(avatars.path())?.count(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn avatar_export_rejects_directories_and_over_limit_files() -> Result<()> {
        let dir = tempfile::tempdir()?;
        assert!(read_avatar(dir.path()).await.is_err());
        let path = dir.path().join("oversized.vrm");
        std::fs::File::create(&path)?.set_len(MAX_AVATAR_BYTES as u64 + 1)?;
        assert!(read_avatar(&path).await.is_err());
        Ok(())
    }
}
