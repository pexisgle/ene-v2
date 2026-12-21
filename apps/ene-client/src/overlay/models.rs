use crate::motions::{Catalog, Clip, Role};
use crate::overlay::{
    core::avatar::{CharacterConfig, Command},
    renderer::{Renderer, normalize_path},
};
use anyhow::Result;
use ene_rpc as w;
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

#[derive(Debug, PartialEq)]
struct AvatarBinding {
    model: String,
    scale: f32,
}

impl AvatarBinding {
    /// Where the avatar stands is the desktop's own saved layout, so only the
    /// model and its size come from the host.
    fn command(&self, character: String, motion: Option<Clip>, previous: Option<&Self>) -> Command {
        if previous.is_some_and(|previous| self.model == previous.model) {
            return Command::Resize {
                character,
                size_percent: self.scale,
            };
        }
        let config = CharacterConfig {
            model: self.model.clone(),
            looping: motion.as_ref().is_none_or(|clip| clip.looping),
            resting: motion.as_ref().is_some_and(|clip| clip.resting),
            motion: motion.map(|clip| clip.path),
            size_percent: self.scale,
            ..Default::default()
        };
        match previous {
            Some(_) => Command::Update { character, config },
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
    pub(crate) sizes: &'a crate::network::AvatarSizes,
    pub(crate) override_model: Option<&'a Path>,
    /// Avatars fetched from the host, by ID.
    pub(crate) downloaded: &'a HashMap<String, Option<PathBuf>>,
}

impl ModelSources<'_> {
    fn binding(&self, companion: &w::Companion) -> Option<AvatarBinding> {
        let model = match self.override_model {
            Some(path) => path.to_owned(),
            None => self.downloaded.get(companion.avatar.trim())?.clone()?,
        };
        Some(AvatarBinding {
            model: normalize_path(&model)?,
            scale: self.sizes.of(&companion.id),
        })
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
        let motion = Catalog::load(sources.assets).role(Role::Idle);
        for companion in &snapshot.companions {
            let Some(binding) = sources.binding(companion) else {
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
    use anyhow::Context as _;

    #[test]
    fn each_companion_resolves_its_own_model_and_scale() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let default = dir.path().join("default.vrm");
        let custom = dir.path().join("custom.vrm");
        std::fs::write(&default, [])?;
        std::fs::write(&custom, [])?;
        let bundled = w::Companion {
            id: "bundled".into(),
            avatar: "a".repeat(64),
            ..Default::default()
        };
        let special = w::Companion {
            id: "special".into(),
            avatar: "b".repeat(64),
            ..Default::default()
        };
        let downloaded = HashMap::from([
            ("a".repeat(64), Some(default.clone())),
            ("b".repeat(64), Some(custom.clone())),
        ]);
        let mut sizes = crate::network::AvatarSizes::default();
        sizes.set(Some("special".into()), 125.0);
        let sources = ModelSources {
            assets: dir.path(),
            sizes: &sizes,
            override_model: None,
            downloaded: &downloaded,
        };
        assert!(
            sources
                .binding(&w::Companion {
                    avatar: "c".repeat(64),
                    ..Default::default()
                })
                .is_none()
        );
        let first = sources.binding(&bundled).context("bundled model")?;
        let second = sources.binding(&special).context("downloaded model")?;
        assert_eq!(
            Some(first.model.as_str()),
            normalize_path(&default).as_deref()
        );
        assert_eq!(
            Some(second.model.as_str()),
            normalize_path(&custom).as_deref()
        );
        assert_eq!(second.scale, 125.0);
        assert_eq!(first.scale, sizes.default);
        let mut larger = sizes.clone();
        larger.set(None, 150.0);
        let resized = ModelSources {
            sizes: &larger,
            ..sources
        }
        .binding(&bundled)
        .context("bundled model")?;
        assert!(matches!(
            resized.command("bundled".into(), None, Some(&first)),
            Command::Resize {
                size_percent: 150.0,
                ..
            }
        ));
        Ok(())
    }
}
