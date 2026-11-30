use super::*;
use crate::renderer::{AvatarSource, avatar_source, bundled};
use sha2::{Digest as _, Sha256};

pub(super) async fn resolve<'a>(
    clients: &Clients,
    snapshot: &'a w::Snapshot,
) -> HashMap<AvatarSource<'a>, PathBuf> {
    let Some(dirs) = directories::ProjectDirs::from("", "", "ene") else {
        return HashMap::new();
    };
    let cache = dirs.cache_dir().join("avatars");
    let mut output = HashMap::new();
    let mut visited = std::collections::HashSet::new();
    for companion in &snapshot.companions {
        let Some(character) = snapshot
            .characters
            .iter()
            .find(|item| item.id == companion.character_id)
        else {
            continue;
        };
        let (key, name) = avatar_source(companion, character);
        if name.is_empty() || bundled(name) || !visited.insert(key) {
            continue;
        }
        if let Ok(path) = fetch(clients, &cache, key).await {
            output.insert(key, path);
        }
    }
    output
}

async fn fetch(clients: &Clients, cache: &Path, source: AvatarSource<'_>) -> Result<PathBuf> {
    let (id, companion_id) = match source {
        AvatarSource::Character(id) => (id, ""),
        AvatarSource::Companion(id) => ("", id),
    };
    let package = clients
        .state
        .export_character(w::ExportRequest {
            id: id.into(),
            companion_id: companion_id.into(),
            avatar: true,
            ..Default::default()
        })
        .await?
        .into_owned();
    anyhow::ensure!(
        !package.avatar.is_empty() && package.avatar.len() <= 32 * 1024 * 1024,
        "avatar transfer unavailable"
    );
    let name = format!(
        "{}.vrm",
        base64::Engine::encode(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD,
            Sha256::digest(&package.avatar)
        )
    );
    let cache = cache.to_owned();
    tokio::task::spawn_blocking(move || {
        if let Some(parent) = cache.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let dir = private_fs::PrivateDir::ensure(&cache)?;
        let path = cache.join(&name);
        if !path.is_file() {
            dir.write_atomic_durable(&name, &package.avatar)?;
        }
        Ok(path)
    })
    .await?
}
