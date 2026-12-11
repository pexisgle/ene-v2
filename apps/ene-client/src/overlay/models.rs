use crate::motions::{Catalog, Clip, Role};
use crate::overlay::{
    core::avatar::{CharacterConfig, Command, PlacementChanges},
    renderer::{Renderer, normalize_path},
};
use anyhow::Result;
use ene_rpc as w;
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

/// The file below the desktop's assets folder that an avatar name refers to.
///
/// The host names a bundled avatar relative to the assets folder
/// (`assets/characters/ene/ENE.vrm`), so each desktop resolves it in its own
/// copy. Names stored by earlier versions (`assets/ENE.vrm`) still resolve.
pub(crate) fn bundled(name: &str) -> Option<PathBuf> {
    if name.eq_ignore_ascii_case("assets/ENE.vrm") || name.eq_ignore_ascii_case("ENE.vrm") {
        return Some(PathBuf::from("characters/ene/ENE.vrm"));
    }
    let rest = name.strip_prefix("assets/")?;
    let inside = !rest.contains(':')
        && rest
            .split(['/', '\\'])
            .all(|segment| !matches!(segment, "" | "." | ".."));
    inside.then(|| rest.split(['/', '\\']).collect())
}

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
            Some(_) => Command::Update {
                character,
                config,
                placement: PlacementChanges::default(),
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
    /// Avatars fetched from a remote host, by companion.
    pub(crate) downloaded: &'a HashMap<String, Option<PathBuf>>,
}

impl ModelSources<'_> {
    fn binding(&self, companion: &w::Companion) -> Option<AvatarBinding> {
        let name = companion.avatar.trim();
        let model = if let Some(path) = self.override_model {
            path.to_owned()
        } else if let Some(relative) = bundled(name) {
            self.assets.join(relative)
        } else if let Some(Some(path)) = self.downloaded.get(&companion.id) {
            path.clone()
        } else if self.local && !name.is_empty() {
            self.local_path(Path::new(name))?
        } else {
            return None;
        };
        Some(AvatarBinding {
            model: normalize_path(&model)?,
            scale: companion.size_percent.unwrap_or(self.scale),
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
        [
            dirs.data_local_dir().join("models"),
            dirs.data_dir().join("models"),
            dirs.cache_dir().join("models"),
            self.assets.to_owned(),
        ]
        .into_iter()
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
    fn bundled_avatars_resolve_inside_the_assets_folder() {
        let path = |parts: &[&str]| Some(parts.iter().collect::<PathBuf>());
        assert_eq!(
            bundled("assets/characters/ene/ENE.vrm"),
            path(&["characters", "ene", "ENE.vrm"])
        );
        // Names an earlier version stored for the default character.
        assert_eq!(
            bundled("assets/ENE.vrm"),
            path(&["characters", "ene", "ENE.vrm"])
        );
        assert_eq!(bundled("ENE.vrm"), path(&["characters", "ene", "ENE.vrm"]));
        for outside in [
            "assets/../secret.vrm",
            "assets/characters//x.vrm",
            "assets/C:/x.vrm",
            "assets/",
            "custom.vrm",
            "/abs/x.vrm",
        ] {
            assert_eq!(bundled(outside), None, "{outside}");
        }
    }

    #[test]
    fn each_companion_resolves_its_own_model_and_scale() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let default = dir.path().join("characters/ene/ENE.vrm");
        std::fs::create_dir_all(dir.path().join("characters/ene"))?;
        let custom = dir.path().join("custom.vrm");
        std::fs::write(&default, [])?;
        std::fs::write(&custom, [])?;
        let bundled = w::Companion {
            id: "bundled".into(),
            avatar: "assets/characters/ene/ENE.vrm".into(),
            ..Default::default()
        };
        let special = w::Companion {
            id: "special".into(),
            avatar: "custom.vrm".into(),
            size_percent: Some(125.0),
            ..Default::default()
        };
        let downloaded = HashMap::from([("special".to_owned(), Some(custom.clone()))]);
        let sources = ModelSources {
            assets: dir.path(),
            local: false,
            scale: 100.,
            override_model: None,
            downloaded: &downloaded,
        };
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
        assert_eq!(first.scale, sources.scale);
        let resized = ModelSources {
            scale: 150.0,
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
