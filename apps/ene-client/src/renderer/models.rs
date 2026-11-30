use super::{Renderer, normalize_path};
use anyhow::Result;
use ene_client_core::avatar::{CharacterConfig, Command, PlacementChanges};
use ene_rpc as w;
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

const IDLE_MOTION: &str = "vrma/idle-breath.vrma";

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum AvatarSource<'a> {
    Character(&'a str),
    Companion(&'a str),
}

pub(crate) fn avatar_source<'a>(
    companion: &'a w::Companion,
    character: &'a w::Character,
) -> (AvatarSource<'a>, &'a str) {
    match companion.avatar_override.model.as_deref().map(str::trim) {
        Some(model) if !model.is_empty() => (AvatarSource::Companion(&companion.id), model),
        _ => (
            AvatarSource::Character(&character.id),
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
    scale: Option<f32>,
}

#[derive(Default)]
pub(crate) struct InstalledModels {
    generation: Option<u64>,
    entries: HashMap<String, AvatarBinding>,
}

impl InstalledModels {
    pub(crate) fn using_default_scale(&self) -> impl Iterator<Item = &String> {
        self.entries
            .iter()
            .filter_map(|(character, settings)| settings.scale.is_none().then_some(character))
    }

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
    pub(crate) downloaded: &'a HashMap<AvatarSource<'a>, PathBuf>,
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
        } else if let Some(path) = self.downloaded.get(&key) {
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
            scale: settings.size_percent,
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
        snapshot: &w::Snapshot,
        installed: &mut InstalledModels,
        sources: ModelSources<'_>,
    ) -> Result<()> {
        let generation = self.generation()?;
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
            let config = CharacterConfig {
                model: binding.model.clone(),
                motion: motion.clone(),
                size_percent: binding.scale.unwrap_or(sources.scale),
                monitor: binding.monitor.clone(),
                position: binding.position,
                ..Default::default()
            };
            let character = companion.id.clone();
            let command = if let Some(previous) = previous {
                Command::Update {
                    character,
                    config,
                    placement: PlacementChanges {
                        monitor: binding.monitor != previous.monitor,
                        position: binding.position != previous.position,
                    },
                }
            } else {
                Command::Add { character, config }
            };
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
        let downloaded = HashMap::from([(AvatarSource::Companion("special"), custom.clone())]);
        let sources = ModelSources {
            assets: dir.path(),
            local: false,
            scale: 100.,
            override_model: None,
            downloaded: &downloaded,
        };
        let base = sources.binding(&snapshot, &base).expect("inherited model");
        let special = sources
            .binding(&snapshot, &special)
            .expect("downloaded override");
        assert_eq!(
            Some(base.model.as_str()),
            normalize_path(&default).as_deref()
        );
        assert_eq!(
            Some(special.model.as_str()),
            normalize_path(&custom).as_deref()
        );
        assert_eq!(special.monitor.as_deref(), Some("right"));
        assert_eq!(special.scale, Some(125.0));
        let installed = InstalledModels {
            generation: Some(1),
            entries: HashMap::from([("normal".into(), base), ("special".into(), special)]),
        };
        assert_eq!(
            installed.using_default_scale().collect::<Vec<_>>(),
            ["normal"]
        );
        Ok(())
    }
}
