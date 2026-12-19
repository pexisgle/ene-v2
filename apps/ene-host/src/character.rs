use crate::{
    actor::{Actor, id},
    configuration::validate_profile,
    error::invalid,
    store,
};
use anyhow::Result;
use ene_rpc as w;
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use std::path::{Path, PathBuf};
use tokio::io::AsyncReadExt as _;

pub(crate) mod bundled;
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

/// Packs the chosen parts of a companion for distribution. Conversations,
/// memories and keys are never part of it.
pub(crate) async fn prepare_character_export(
    actor: &Actor,
    request: w::ExportRequest,
) -> Result<CharacterExport> {
    let companion = actor.companion(&request.companion_id).await?;
    let package = w::CharacterPackage {
        version: 1,
        name: companion.name,
        profile: if request.profile {
            companion.profile
        } else {
            Default::default()
        },
        voices: if request.voice {
            companion.voices
        } else {
            Vec::new()
        },
        ..Default::default()
    };
    Ok(CharacterExport {
        package,
        avatar: request
            .avatar
            .then(|| avatar_path(&actor.state.join("avatars"), &companion.avatar))
            .flatten(),
    })
}

/// A validated character import whose avatar is already stored by content,
/// so a large model is never hashed or written on the host actor.
pub(crate) struct CharacterImport {
    package: w::CharacterPackage,
    avatar: Option<String>,
}

impl CharacterImport {
    /// Checks the package and stores its avatar under `avatars`. This blocks
    /// on hashing and file IO, so it runs on a blocking thread.
    pub(crate) fn prepare(avatars: &Path, mut package: w::CharacterPackage) -> Result<Self> {
        if package.version != 1 || package.avatar.len() > MAX_AVATAR_BYTES {
            return Err(invalid("unsupported character package"));
        }
        if package.name.trim().is_empty()
            || (!package.profile.is_set() && package.avatar.is_empty() && package.voices.is_empty())
        {
            return Err(invalid(
                "a character needs a name and a mind, avatar or voice",
            ));
        }
        if let Some(profile) = package.profile.as_option() {
            validate_profile(profile)?;
        }
        let avatar = std::mem::take(&mut package.avatar);
        let avatar = if avatar.is_empty() {
            None
        } else {
            Some(store_avatar(avatars, &avatar)?)
        };
        Ok(Self { package, avatar })
    }
}

/// Writes a VRM under its content digest, once, and answers that digest:
/// the avatar's ID everywhere, on any host and any desktop.
fn store_avatar(avatars: &Path, bytes: &[u8]) -> Result<String> {
    if model_metadata(bytes).is_none() {
        return Err(invalid("invalid VRM asset"));
    }
    let digest = hex::encode(Sha256::digest(bytes));
    let path = avatars.join(format!("{digest}.vrm"));
    if !path.try_exists()? {
        let staging = avatars.join(format!("{}.tmp", id()));
        std::fs::write(&staging, bytes)?;
        std::fs::rename(&staging, &path)?;
    }
    Ok(digest)
}

pub(crate) fn is_avatar_id(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// Where an avatar ID is stored; nothing for a string that is not an ID.
fn avatar_path(avatars: &Path, id: &str) -> Option<PathBuf> {
    is_avatar_id(id).then(|| avatars.join(format!("{id}.vrm")))
}

/// The stored model of an avatar a material or companion uses. Any other ID,
/// or a string that is not one, reads nothing.
pub(crate) async fn avatar_file(actor: &Actor, id: &str) -> Result<PathBuf> {
    let mut db = actor.db.acquire().await?;
    let used = store::list::<w::Character>(&mut db, "character")
        .await?
        .iter()
        .any(|character| character.avatar == id)
        || store::list::<w::Companion>(&mut db, "companion")
            .await?
            .iter()
            .any(|companion| companion.avatar == id);
    avatar_path(&actor.state.join("avatars"), id)
        .filter(|_| used)
        .ok_or_else(|| crate::error::missing("avatar not found"))
}

pub(crate) async fn read_avatar_file(path: PathBuf) -> Result<Vec<u8>> {
    read_avatar(&path).await
}

/// Writes the bundled material from `assets/` and completes the bundled
/// companions, so a state created by an earlier version keeps up with what
/// ships without losing anything the person set.
///
/// The material is rewritten on every start, because it belongs to the assets.
/// A companion is created when it is missing and otherwise only gains what it
/// has none of: its avatar, name and profile stay as soon as they are set.
/// Whatever the person deleted stays deleted: `delete_record` marks it and
/// this leaves the mark alone.
pub(crate) async fn refresh_bundled(actor: &Actor, seeds: Vec<bundled::Seed>) -> Result<()> {
    if seeds.is_empty() {
        tracing::warn!("no bundled character found; starting without a companion");
    }
    let mut tx = actor.db.begin().await?;
    for seed in seeds {
        refresh_material(&mut tx, &seed.character).await?;
        if let Some(companion) = seed.companion {
            refresh_companion(&mut tx, &companion).await?;
        }
    }
    tx.commit().await?;
    Ok(())
}

/// Writes the bundled material unless the person deleted it.
async fn refresh_material(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    character: &w::Character,
) -> Result<()> {
    if !crate::configuration::dismissed(tx, "character", &character.id).await? {
        store::put(tx, "character", &character.id, character).await?;
    }
    Ok(())
}

/// Creates the bundled companion, or gives a stored one what it has none of.
async fn refresh_companion(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    seed: &w::Companion,
) -> Result<()> {
    if crate::configuration::dismissed(tx, "companion", &seed.id).await? {
        return Ok(());
    }
    match store::get::<w::Companion>(tx, "companion", &seed.id).await? {
        None => {
            let mut creating = seed.clone();
            store::put_setting(tx, &mut creating).await?;
        }
        Some(mut stored) => {
            if fill_from_seed(&mut stored, seed) {
                store::put_setting(tx, &mut stored).await?;
            }
        }
    }
    Ok(())
}

/// Gives a stored companion the bundled values it has none of; answers whether
/// anything changed. A value the person set is never overwritten.
fn fill_from_seed(stored: &mut w::Companion, seed: &w::Companion) -> bool {
    let mut changed = false;
    if stored.avatar.is_empty() && !seed.avatar.is_empty() {
        stored.avatar.clone_from(&seed.avatar);
        changed = true;
    }
    if stored.name.trim().is_empty() && !seed.name.is_empty() {
        stored.name.clone_from(&seed.name);
        changed = true;
    }
    let profiled = stored
        .profile
        .as_option()
        .is_some_and(|profile| !blank_profile(profile));
    let bundled = seed
        .profile
        .as_option()
        .filter(|profile| !blank_profile(profile));
    if !profiled && let Some(profile) = bundled {
        stored.profile = Some(profile.clone()).into();
        changed = true;
    }
    changed
}

/// Whether a profile says nothing at all, so the bundled one may fill it.
fn blank_profile(profile: &w::Profile) -> bool {
    profile.persona.trim().is_empty()
        && profile.speech.trim().is_empty()
        && profile.facets.is_empty()
        && profile.examples.is_empty()
        && profile.background.is_empty()
        && profile.expressions.is_empty()
}

/// Stores every avatar that is still named by a file path (bundled ones, and
/// those saved by earlier versions) under its ID, then deletes the stored
/// models nothing uses any more. `bundled` are the host's own copies, which an
/// earlier version named relative to the assets folder.
pub(crate) async fn settle_avatars(actor: &Actor, bundled: &[PathBuf]) -> Result<()> {
    let avatars = actor.state.join("avatars");
    let mut tx = actor.db.begin().await?;
    let mut used = std::collections::HashSet::new();
    for mut character in store::list::<w::Character>(&mut tx, "character").await? {
        if adopt(&avatars, &mut character.avatar, bundled) {
            store::put(&mut tx, "character", &character.id.clone(), &character).await?;
        }
        used.insert(character.avatar);
    }
    for mut companion in store::list::<w::Companion>(&mut tx, "companion").await? {
        if adopt(&avatars, &mut companion.avatar, bundled) {
            store::put_setting(&mut tx, &mut companion).await?;
        }
        used.insert(companion.avatar);
    }
    tx.commit().await?;
    for entry in std::fs::read_dir(&avatars)?.filter_map(Result::ok) {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name
            .strip_suffix(".vrm")
            .is_some_and(|id| used.contains(id))
        {
            let _removed = std::fs::remove_file(entry.path());
        }
    }
    Ok(())
}

/// Turns a path into an ID; answers whether `avatar` changed.
fn adopt(avatars: &Path, avatar: &mut String, bundled: &[PathBuf]) -> bool {
    if avatar.is_empty() || is_avatar_id(avatar) {
        return false;
    }
    let path = match avatar.strip_prefix("assets/") {
        Some(rest) => bundled.iter().find(|path| path.ends_with(rest)).cloned(),
        None => Some(PathBuf::from(&*avatar)),
    };
    *avatar = path
        .and_then(|path| std::fs::read(path).ok())
        .filter(|bytes| bytes.len() <= MAX_AVATAR_BYTES)
        .and_then(|bytes| store_avatar(avatars, &bytes).ok())
        .unwrap_or_default();
    true
}

/// Registers a package as a new material; an import never overwrites one.
pub(crate) async fn import_character(
    actor: &mut Actor,
    import: CharacterImport,
) -> Result<w::Character> {
    let CharacterImport { package, avatar } = import;
    let character = w::Character {
        id: id(),
        name: package.name,
        profile: package.profile,
        avatar: avatar.unwrap_or_default(),
        voices: package.voices,
        ..Default::default()
    };
    let mut db = actor.db.acquire().await?;
    store::put(&mut db, "character", &character.id, &character).await?;
    // A material the person creates again with the same id is theirs, even
    // when a bundled one of that id was deleted.
    crate::configuration::undismiss(&mut db, "character", &character.id).await?;
    drop(db);
    actor.announce_snapshot().await?;
    Ok(character)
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

pub(crate) fn profile(persona: ene_core::persona::Persona) -> (String, w::Profile) {
    let profile = w::Profile {
        persona: persona.persona,
        speech: persona.speech,
        facets: persona.facets,
        examples: persona.examples,
        background: persona.background,
        expressions: persona.expressions,
        ..Default::default()
    };
    (persona.name, profile)
}

pub(crate) fn persona(name: String, profile: w::Profile) -> ene_core::persona::Persona {
    ene_core::persona::Persona {
        name,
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
    async fn packages_preserve_voices_and_respect_the_export_scope() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (host, running) = Actor::start(dir.path().to_owned()).await?;
        let companion = host
            .call(|actor| {
                Box::pin(async move {
                    let mut companion = actor.companion("ene").await?;
                    companion.voices = vec![w::Voice {
                        model: "fixture-model".into(),
                        voice: "fixture-speaker".into(),
                        speed: Some(1.3),
                        params_json: r#"{"pitch":-0.1}"#.into(),
                        ..Default::default()
                    }];
                    actor.put_companion(companion).await
                })
            })
            .await?;
        let voice = host
            .call(|actor| {
                Box::pin(prepare_character_export(
                    actor,
                    w::ExportRequest {
                        companion_id: "ene".into(),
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
                        companion_id: "ene".into(),
                        profile: true,
                        ..Default::default()
                    },
                ))
            })
            .await?
            .finish()
            .await;
        assert_eq!(profile.voices, Vec::<w::Voice>::new());
        assert_eq!(voice.voices, companion.voices);
        let import = CharacterImport::prepare(&dir.path().join("avatars"), voice)?;
        let imported = host
            .call(move |actor| Box::pin(import_character(actor, import)))
            .await?;
        assert_eq!(imported.voices, companion.voices);
        assert_eq!(imported.name, companion.name);
        host.shutdown.cancel();
        running.await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_companion_keeps_its_copy_and_refuses_a_stale_write() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (host, running) = Actor::start(dir.path().to_owned()).await?;
        host.call(|actor| {
            Box::pin(async move {
                let companion = actor.companion("ene").await?;
                let material = w::Id {
                    id: "ene".into(),
                    ..Default::default()
                };
                actor.delete_record("character", material).await?;
                assert_eq!(actor.companion("ene").await?, companion);
                let mut renamed = companion.clone();
                renamed.name = "新しい名前".into();
                actor.put_companion(renamed).await?;
                let mut stale = companion;
                stale.name = "古い名前".into();
                assert!(actor.put_companion(stale).await.is_err());
                assert_eq!(actor.companion("ene").await?.name, "新しい名前");
                Ok(())
            })
        })
        .await?;
        host.shutdown.cancel();
        running.await?;
        Ok(())
    }

    #[tokio::test]
    async fn avatars_are_stored_by_id_and_unused_ones_go_at_start() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let bundled = std::fs::read(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/characters/ene/ENE.vrm"),
        )?;
        let id = hex::encode(Sha256::digest(&bundled));
        let (host, running) = Actor::start(dir.path().to_owned()).await?;
        let avatar = host
            .call(|actor| Box::pin(async move { Ok(actor.companion("ene").await?.avatar) }))
            .await?;
        assert_eq!(avatar, id);
        // A name an earlier version saved, and files nothing uses.
        host.call(|actor| {
            Box::pin(async move {
                let mut companion = actor.companion("ene").await?;
                companion.avatar = "assets/characters/ene/ENE.vrm".into();
                let mut tx = actor.db.begin().await?;
                store::put_setting(&mut tx, &mut companion).await?;
                tx.commit().await?;
                Ok(())
            })
        })
        .await?;
        let avatars = dir.path().join("avatars");
        std::fs::write(avatars.join(format!("{}.vrm", "0".repeat(64))), b"unused")?;
        std::fs::write(avatars.join("left.tmp"), b"partial")?;
        host.shutdown.cancel();
        running.await?;
        let (host, running) = Actor::start(dir.path().to_owned()).await?;
        let avatar = host
            .call(|actor| Box::pin(async move { Ok(actor.companion("ene").await?.avatar) }))
            .await?;
        assert_eq!(avatar, id);
        let mut left: Vec<_> = std::fs::read_dir(&avatars)?
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left, [format!("{id}.vrm")]);
        let missing = host
            .call(|actor| Box::pin(async move { avatar_file(actor, "../ene.db").await }))
            .await;
        assert!(missing.is_err());
        host.shutdown.cancel();
        running.await?;
        Ok(())
    }

    /// A bundled seed shaped like `assets/characters/ene`, with the name and
    /// the persona this test writes into `character.toml` instead.
    fn seed(name: &str, persona: &str) -> bundled::Seed {
        let avatar = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../assets/characters/ene/ENE.vrm")
            .to_string_lossy()
            .into_owned();
        let profile = w::Profile {
            persona: persona.into(),
            ..Default::default()
        };
        bundled::Seed {
            character: w::Character {
                id: "ene".into(),
                name: name.into(),
                profile: Some(profile.clone()).into(),
                avatar: avatar.clone(),
                ..Default::default()
            },
            companion: Some(w::Companion {
                id: "ene".into(),
                name: name.into(),
                profile: Some(profile).into(),
                avatar,
                ..Default::default()
            }),
        }
    }

    /// The persona a stored companion carries, as the tests compare it.
    async fn persona(actor: &Actor) -> Result<String> {
        Ok(actor
            .companion("ene")
            .await?
            .profile
            .as_option()
            .map_or_else(String::new, |profile| profile.persona.clone()))
    }

    #[tokio::test]
    async fn a_stored_bundled_companion_gains_the_avatar_and_profile_it_lacks() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (host, running) =
            Actor::start_with(dir.path().to_owned(), vec![seed("エネ", "明るい")]).await?;
        // What an earlier version left behind: a companion with neither.
        host.call(|actor| {
            Box::pin(async move {
                let mut companion = actor.companion("ene").await?;
                companion.avatar.clear();
                companion.name.clear();
                companion.profile = Default::default();
                let mut tx = actor.db.begin().await?;
                store::put_setting(&mut tx, &mut companion).await?;
                tx.commit().await?;
                Ok(())
            })
        })
        .await?;
        host.shutdown.cancel();
        running.await?;
        let (host, running) =
            Actor::start_with(dir.path().to_owned(), vec![seed("エネ", "明るい")]).await?;
        let (avatar, name, persona) = host
            .call(|actor| {
                Box::pin(async move {
                    let companion = actor.companion("ene").await?;
                    Ok((companion.avatar, companion.name, persona(actor).await?))
                })
            })
            .await?;
        assert!(is_avatar_id(&avatar), "{avatar}");
        assert_eq!((name.as_str(), persona.as_str()), ("エネ", "明るい"));
        host.shutdown.cancel();
        running.await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_companion_that_has_its_own_avatar_and_profile_keeps_them() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let own = "a".repeat(64);
        let (host, running) =
            Actor::start_with(dir.path().to_owned(), vec![seed("エネ", "明るい")]).await?;
        host.call({
            let own = own.clone();
            move |actor| {
                Box::pin(async move {
                    let mut companion = actor.companion("ene").await?;
                    companion.avatar = own;
                    companion.name = "自分の名前".into();
                    companion.profile = Some(w::Profile {
                        persona: "自分で決めた".into(),
                        ..Default::default()
                    })
                    .into();
                    let mut tx = actor.db.begin().await?;
                    store::put_setting(&mut tx, &mut companion).await?;
                    tx.commit().await?;
                    Ok(())
                })
            }
        })
        .await?;
        host.shutdown.cancel();
        running.await?;
        let (host, running) =
            Actor::start_with(dir.path().to_owned(), vec![seed("エネ", "明るい")]).await?;
        let companion = host
            .call(|actor| Box::pin(async move { actor.companion("ene").await }))
            .await?;
        assert_eq!(companion.avatar, own);
        assert_eq!(companion.name, "自分の名前");
        assert_eq!(
            companion
                .profile
                .as_option()
                .map(|profile| profile.persona.clone()),
            Some("自分で決めた".into())
        );
        host.shutdown.cancel();
        running.await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_missing_bundled_companion_is_created_on_start() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (host, running) =
            Actor::start_with(dir.path().to_owned(), vec![seed("エネ", "明るい")]).await?;
        // Removed without a dismissal, as a state from before the refresh was.
        host.call(|actor| {
            Box::pin(async move {
                let mut db = actor.db.acquire().await?;
                store::delete(&mut db, "companion", "ene").await?;
                Ok(())
            })
        })
        .await?;
        host.shutdown.cancel();
        running.await?;
        let (host, running) =
            Actor::start_with(dir.path().to_owned(), vec![seed("エネ", "明るい")]).await?;
        let (avatar, persona) = host
            .call(|actor| {
                Box::pin(async move {
                    Ok((actor.companion("ene").await?.avatar, persona(actor).await?))
                })
            })
            .await?;
        assert!(is_avatar_id(&avatar), "{avatar}");
        assert_eq!(persona, "明るい");
        host.shutdown.cancel();
        running.await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_deleted_bundled_companion_and_material_are_not_created_again() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (host, running) =
            Actor::start_with(dir.path().to_owned(), vec![seed("エネ", "明るい")]).await?;
        host.call(|actor| {
            Box::pin(async move {
                actor
                    .delete_record(
                        "companion",
                        w::Id {
                            id: "ene".into(),
                            ..Default::default()
                        },
                    )
                    .await?;
                actor
                    .delete_record(
                        "character",
                        w::Id {
                            id: "ene".into(),
                            ..Default::default()
                        },
                    )
                    .await?;
                Ok(())
            })
        })
        .await?;
        host.shutdown.cancel();
        running.await?;
        let (host, running) =
            Actor::start_with(dir.path().to_owned(), vec![seed("エネ", "明るい")]).await?;
        let (companion, material) = host
            .call(|actor| {
                Box::pin(async move {
                    let mut db = actor.db.acquire().await?;
                    Ok((
                        store::get::<w::Companion>(&mut db, "companion", "ene")
                            .await?
                            .is_some(),
                        store::get::<w::Character>(&mut db, "character", "ene")
                            .await?
                            .is_some(),
                    ))
                })
            })
            .await?;
        assert!(!companion, "the deleted companion came back");
        assert!(!material, "the deleted material came back");
        host.shutdown.cancel();
        running.await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_change_to_the_bundled_material_reaches_the_stored_one() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (host, running) =
            Actor::start_with(dir.path().to_owned(), vec![seed("エネ", "明るい")]).await?;
        host.shutdown.cancel();
        running.await?;
        let (host, running) = Actor::start_with(
            dir.path().to_owned(),
            vec![seed("新しい名前", "新しい人格")],
        )
        .await?;
        let (name, persona, companion) = host
            .call(|actor| {
                Box::pin(async move {
                    let mut db = actor.db.acquire().await?;
                    let material = store::get::<w::Character>(&mut db, "character", "ene")
                        .await?
                        .unwrap_or_default();
                    Ok((
                        material.name,
                        material
                            .profile
                            .as_option()
                            .map_or_else(String::new, |profile| profile.persona.clone()),
                        actor.companion("ene").await?.name,
                    ))
                })
            })
            .await?;
        assert_eq!(
            (name.as_str(), persona.as_str()),
            ("新しい名前", "新しい人格")
        );
        // The companion follows the seed only where it is still empty.
        assert_eq!(companion, "エネ");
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

    fn avatar_import(avatar: Vec<u8>) -> w::CharacterPackage {
        w::CharacterPackage {
            version: 1,
            name: "fixture".into(),
            avatar,
            ..Default::default()
        }
    }

    #[test]
    fn an_import_stores_its_avatar_by_content_before_reaching_the_actor() -> Result<()> {
        let avatars = tempfile::tempdir()?;
        let model = vrm();
        let first = CharacterImport::prepare(avatars.path(), avatar_import(model.clone()))?;
        let second = CharacterImport::prepare(avatars.path(), avatar_import(model.clone()))?;
        let id = first.avatar.clone().unwrap_or_default();
        assert_eq!(second.avatar, Some(id.clone()));
        assert_eq!(id, hex::encode(Sha256::digest(&model)));
        let path = avatar_path(avatars.path(), &id).unwrap_or_default();
        assert_eq!(std::fs::read(path)?, model);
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
