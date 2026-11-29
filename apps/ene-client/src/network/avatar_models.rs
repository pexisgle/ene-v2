use super::*;
use sha2::{Digest as _, Sha256};

pub(super) async fn resolve(clients: &Clients, snapshot: &w::Snapshot) -> HashMap<String, PathBuf> {
    let Some(dirs) = directories::ProjectDirs::from("", "", "ene") else {
        return HashMap::new();
    };
    let cache = dirs.cache_dir().join("avatars");
    let mut output = HashMap::new();
    for character in &snapshot.characters {
        let name = character.avatar.trim();
        if name.is_empty()
            || matches!(
                name.to_ascii_lowercase().as_str(),
                "ene.vrm" | "assets/ene.vrm"
            )
            || !snapshot
                .companions
                .iter()
                .any(|item| item.character_id == character.id)
        {
            continue;
        }
        if let Ok(path) = fetch(clients, &cache, &character.id).await {
            output.insert(character.id.clone(), path);
        }
    }
    output
}

async fn fetch(clients: &Clients, cache: &Path, id: &str) -> Result<PathBuf> {
    let package = clients
        .state
        .export_character(w::ExportRequest {
            id: id.into(),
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
