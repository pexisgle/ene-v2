use crate::{
    actor::{Actor, id},
    configuration::validate_profile,
    error::{invalid, missing},
    store,
};
use anyhow::Result;
use ene_rpc as w;
use serde_json::Value;
use std::path::{Path, PathBuf};
use tokio::io::AsyncReadExt as _;

pub(crate) mod reactions;

const MAX_AVATAR_BYTES: usize = 32 * 1024 * 1024;

pub(crate) trait CharacterPackages {
    async fn prepare_character_export(&self, request: w::ExportRequest) -> Result<CharacterExport>;
    async fn import_character(&mut self, request: w::ImportRequest) -> Result<w::Character>;
}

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

impl CharacterPackages for Actor {
    async fn prepare_character_export(&self, request: w::ExportRequest) -> Result<CharacterExport> {
        if !request.companion_id.is_empty() {
            if !request.id.is_empty() || !request.avatar || request.profile || request.voice {
                return Err(invalid(
                    "companion export supports only the avatar override",
                ));
            }
            let companion = self.companion(&request.companion_id).await?;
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
        let mut db = self.db.acquire().await?;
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

    async fn import_character(&mut self, request: w::ImportRequest) -> Result<w::Character> {
        let key = store::key(request.mutation.as_option())?;
        let hash = store::fingerprint(&("import_character", &request))?;
        let mut db = self.db.acquire().await?;
        if let Some(saved) = store::replay(&mut db, &key.request_key, &hash).await? {
            return Ok(saved);
        }
        let package = request
            .package
            .into_option()
            .ok_or_else(|| invalid("character package required"))?;
        if package.version != 1 || package.avatar.len() > MAX_AVATAR_BYTES {
            return Err(invalid("unsupported character package"));
        }
        let mut character = if request.character_id.is_empty() {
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
            store::get(&mut db, "character", &request.character_id)
                .await?
                .ok_or_else(|| missing("character not found"))?
        };
        if package.profile.is_set() {
            validate_profile(&package.profile)?;
            character.profile = package.profile;
        }
        if let Some(voice) = package.voice {
            character.voice = voice;
        }
        if package.voice_tuning.is_set() {
            character.voice_tuning = package.voice_tuning;
        }
        if !package.avatar.is_empty() {
            if model_metadata(&package.avatar).is_none() {
                return Err(invalid("invalid VRM asset"));
            }
            let path = self
                .state
                .join("avatars")
                .join(format!("{}.vrm", store::fingerprint(&package.avatar)?));
            if !tokio::fs::try_exists(&path).await? {
                let staging = self.state.join("avatars").join(format!("{}.tmp", id()));
                tokio::fs::write(&staging, &package.avatar).await?;
                tokio::fs::rename(&staging, &path).await?;
            }
            character.avatar = path.to_string_lossy().into_owned();
        }
        character.revision = key.revision + 1;
        drop(db);
        let id = character.id.clone();
        let saved =
            crate::configuration::save(&self.db, "character", key, &id, &hash, character).await?;
        self.announce_snapshot().await?;
        Ok(saved)
    }
}

async fn export_avatar(package: &mut w::CharacterPackage, path: &Path) {
    match read_avatar(path).await {
        Ok(bytes) if can_redistribute(&bytes) => {
            package.avatar = bytes;
            package.avatar_name = path
                .file_name()
                .and_then(|name| name.to_str())
                .map(str::to_owned);
        }
        _ => package
            .warnings
            .push("再配布許可を確認できないため、モデルを除外しました。".into()),
    }
}

async fn read_avatar(path: &Path) -> Result<Vec<u8>> {
    if !tokio::fs::metadata(path).await?.is_file() {
        return Err(invalid("avatar asset is not a regular file"));
    }
    let mut options = tokio::fs::OpenOptions::new();
    options.read(true);
    // A file replaced while opening must never block before the type check.
    #[cfg(unix)]
    options.custom_flags(libc::O_NONBLOCK);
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

pub(crate) fn profile_prompt(profile: &w::Profile) -> String {
    ene_core::persona::Persona {
        name: profile.name.clone(),
        persona: profile.persona.clone(),
        speech: profile.speech.clone(),
        facets: profile.facets.clone(),
        examples: profile.examples.clone(),
        background: profile.background.clone(),
        expressions: profile.expressions.clone(),
    }
    .prompt()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::configuration::ConfigurationCommands as _;

    #[tokio::test]
    async fn packages_preserve_voice_tuning_and_respect_the_export_scope() -> Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::create_dir(dir.path().join("conversations"))?;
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
                Box::pin(actor.prepare_character_export(w::ExportRequest {
                    id: "ene".into(),
                    voice: true,
                    ..Default::default()
                }))
            })
            .await?
            .finish()
            .await;
        let profile = host
            .call(|actor| {
                Box::pin(actor.prepare_character_export(w::ExportRequest {
                    id: "ene".into(),
                    profile: true,
                    ..Default::default()
                }))
            })
            .await?
            .finish()
            .await;
        assert!(profile.voice.is_none() && !profile.voice_tuning.is_set());
        assert_eq!(voice.voice.as_deref(), Some(character.voice.as_str()));
        let imported = host
            .call(move |actor| {
                Box::pin(
                    actor.import_character(w::ImportRequest {
                        mutation: Some(w::Mutation {
                            request_key: "import-voice".into(),
                            ..Default::default()
                        })
                        .into(),
                        package: Some(voice).into(),
                        ..Default::default()
                    }),
                )
            })
            .await?;
        assert_eq!(imported.voice_tuning, character.voice_tuning);
        assert_eq!(imported.voice, character.voice);
        host.shutdown.cancel();
        running.await?;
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
