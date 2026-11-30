use super::{Renderer, normalize_path};
use anyhow::Result;
use ene_client_core::avatar::{CharacterConfig, Command, PlacementChanges};
use ene_rpc as w;
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

const IDLE_MOTION: &str = "vrma/idle-breath.vrma";

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) enum AvatarSource {
    Character(String),
    Companion(String),
}

pub(crate) fn avatar_source<'a>(
    companion: &'a w::Companion,
    character: &'a w::Character,
) -> (AvatarSource, &'a str) {
    match companion.avatar_override.model.as_deref().map(str::trim) {
        Some(model) if !model.is_empty() => (AvatarSource::Companion(companion.id.clone()), model),
        _ => (
            AvatarSource::Character(character.id.clone()),
            character.avatar.trim(),
        ),
    }
}

pub(crate) fn bundled(name: &str) -> bool {
    name.eq_ignore_ascii_case("assets/ENE.vrm") || name.eq_ignore_ascii_case("ENE.vrm")
}

#[derive(Debug, PartialEq)]
struct AvatarBinding {
    model: String,
    monitor: Option<String>,
    position: Option<[f32; 2]>,
    scale: f32,
}

impl AvatarBinding {
    fn command(
        &self,
        character: String,
        motion: Option<String>,
        previous: Option<&Self>,
    ) -> Command {
        if let Some(previous) = previous
            && self.model == previous.model
            && self.monitor == previous.monitor
            && self.position == previous.position
        {
            return Command::Resize {
                character,
                size_percent: self.scale,
            };
        }
        let config = CharacterConfig {
            model: self.model.clone(),
            motion,
            size_percent: self.scale,
            monitor: self.monitor.clone(),
            position: self.position,
            ..Default::default()
        };
        match previous {
            Some(previous) => Command::Update {
                character,
                config,
                placement: PlacementChanges {
                    monitor: self.monitor != previous.monitor,
                    position: self.position != previous.position,
                },
            },
            None => Command::Add { character, config },
        }
    }
}

#[derive(Default)]
pub(crate) struct InstalledModels {
    generation: Option<u64>,
    entries: HashMap<String, AvatarBinding>,
}

impl InstalledModels {
    fn for_generation(&mut self, generation: u64) -> &mut HashMap<String, AvatarBinding> {
        if self.generation != Some(generation) {
            self.entries.clear();
            self.generation = Some(generation);
        }
        &mut self.entries
    }
}

pub(crate) struct ModelSources<'a> {
    pub(crate) assets: &'a Path,
    pub(crate) local: bool,
    pub(crate) scale: f32,
    pub(crate) override_model: Option<&'a Path>,
    pub(crate) downloaded: &'a HashMap<AvatarSource, Option<PathBuf>>,
}

impl ModelSources<'_> {
    fn binding(&self, snapshot: &w::Snapshot, companion: &w::Companion) -> Option<AvatarBinding> {
        let character = snapshot
            .characters
            .iter()
            .find(|item| item.id == companion.character_id)?;
        let (key, name) = avatar_source(companion, character);
        let model = if let Some(path) = self.override_model {
            path.to_owned()
        } else if bundled(name) {
            self.assets.join("ENE.vrm")
        } else if let Some(Some(path)) = self.downloaded.get(&key) {
            path.clone()
        } else if self.local && !name.is_empty() {
            self.local_path(Path::new(name))?
        } else {
            return None;
        };
        let settings = &companion.avatar_override;
        Some(AvatarBinding {
            model: normalize_path(&model)?,
            monitor: settings.monitor.clone(),
            position: settings
                .position
                .as_option()
                .map(|position| [position.x, position.y]),
            scale: settings.size_percent.unwrap_or(self.scale),
        })
    }

    fn local_path(&self, path: &Path) -> Option<PathBuf> {
        if path.is_file() {
            return Some(path.to_owned());
        }
        if path.is_absolute() {
            return None;
        }
        let name = path.file_name()?;
        let dirs = directories::ProjectDirs::from("", "", "ene")?;
        let search = [
            dirs.data_local_dir().join("models"),
            dirs.data_dir().join("models"),
            dirs.cache_dir().join("models"),
            self.assets.to_owned(),
        ];
        let legacy = cfg!(windows).then(|| {
            [
                dirs.config_dir().with_file_name("models"),
                dirs.config_local_dir().with_file_name("models"),
            ]
        });
        search
            .into_iter()
            .chain(legacy.into_iter().flatten())
            .map(|directory| directory.join(name))
            .find(|path| path.is_file())
    }
}

impl Renderer {
    pub(crate) async fn sync(
        &self,
        generation: u64,
        snapshot: &w::Snapshot,
        installed: &mut InstalledModels,
        sources: ModelSources<'_>,
    ) -> Result<()> {
        let installed = installed.for_generation(generation);
        let mut live = HashSet::new();
        let motion = normalize_path(&sources.assets.join(IDLE_MOTION));
        for companion in &snapshot.companions {
            let Some(binding) = sources.binding(snapshot, companion) else {
                continue;
            };
            live.insert(companion.id.as_str());
            let previous = installed.get(&companion.id);
            if previous == Some(&binding) {
                continue;
            }
            let command = binding.command(companion.id.clone(), motion.clone(), previous);
            if self.command_for(generation, command).await? {
                installed.insert(companion.id.clone(), binding);
            }
        }
        let removed: Vec<_> = installed
            .keys()
            .filter(|id| !live.contains(id.as_str()))
            .cloned()
            .collect();
        for character in removed {
            if self
                .command_for(
                    generation,
                    Command::Remove {
                        character: character.clone(),
                    },
                )
                .await?
            {
                installed.remove(&character);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn companions_sharing_a_character_resolve_independent_model_and_scale() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let default = dir.path().join("ENE.vrm");
        let custom = dir.path().join("custom.vrm");
        std::fs::write(&default, [])?;
        std::fs::write(&custom, [])?;
        let snapshot = w::Snapshot {
            characters: vec![w::Character {
                id: "shared".into(),
                avatar: "assets/ENE.vrm".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let base = w::Companion {
            character_id: "shared".into(),
            ..Default::default()
        };
        let special = w::Companion {
            id: "special".into(),
            avatar_override: Some(w::AvatarOverride {
                model: Some("custom.vrm".into()),
                size_percent: Some(125.0),
                monitor: Some("right".into()),
                ..Default::default()
            })
            .into(),
            ..base.clone()
        };
        let downloaded = HashMap::from([(
            AvatarSource::Companion("special".into()),
            Some(custom.clone()),
        )]);
        let sources = ModelSources {
            assets: dir.path(),
            local: false,
            scale: 100.,
            override_model: None,
            downloaded: &downloaded,
        };
        let inherited = sources.binding(&snapshot, &base).expect("inherited model");
        let special = sources
            .binding(&snapshot, &special)
            .expect("downloaded override");
        assert_eq!(
            Some(inherited.model.as_str()),
            normalize_path(&default).as_deref()
        );
        assert_eq!(
            Some(special.model.as_str()),
            normalize_path(&custom).as_deref()
        );
        assert_eq!(special.monitor.as_deref(), Some("right"));
        assert_eq!(special.scale, 125.0);
        assert_eq!(inherited.scale, sources.scale);
        let resized = ModelSources {
            scale: 150.0,
            ..sources
        }
        .binding(&snapshot, &base)
        .expect("inherited model");
        assert!(matches!(
            resized.command("inherited".into(), None, Some(&inherited)),
            Command::Resize {
                size_percent: 150.0,
                ..
            }
        ));
        Ok(())
    }
}
