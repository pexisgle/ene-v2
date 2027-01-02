//! How a person changes the plugins: installing one, switching it and filling in its
//! settings, and deleting it. What was allowed for its tools goes with whatever was
//! changed.

use super::{Installed, Kept, Manifest, forget, manifest, receiver};
use crate::{
    actor::{Actor, Host},
    credentials::Credentials,
    error::{Reason, conflict, invalid, reject},
    store,
};
use anyhow::{Result, ensure};
use ene_rpc as w;
use ene_sidecar::staged::{self, Staged};
use std::path::Path;

/// The most a plugin's zip may hold, packed and unpacked.
const ARCHIVE_BYTES: usize = 32 << 20;
const UNPACKED_BYTES: u128 = 128 << 20;
const UNPACKED_FILES: usize = 2_000;

/// Installs a plugin from its folder's zip, over the one that has its id.
///
/// It waits disabled until the person enables it, and what was allowed for its
/// tools goes with the old contents. Unpacking runs off the actor.
pub(crate) async fn install(host: &Host, archive: Vec<u8>) -> Result<w::Plugin> {
    let plugins = &host.plugins;
    let _one_at_a_time = plugins.0.changing.lock().await;
    if archive.len() > ARCHIVE_BYTES {
        return Err(reject(Reason::PluginTooLarge));
    }
    let state = plugins.0.state.clone();
    let staged = Staged::new_in(&state.join("plugins"))?;
    let unpacking = tokio::task::spawn_blocking(move || {
        let manifest = unpack(&archive, &staged.path())?;
        anyhow::Ok((manifest.id, staged))
    });
    let (id, staged) = unpacking.await?.map_err(|error| {
        tracing::warn!(%error, "plugin archive rejected");
        reject(Reason::InvalidPlugin)
    })?;
    disable(host, &id).await?.await;
    staged.put(manifest::folder(&state, &id)).await?;
    host.call(async move |actor| {
        let found = actor.host.plugins.find(&id).await?;
        let plugin = found.ok_or_else(|| invalid("the plugin did not install"))?;
        actor.announce_settings().await?;
        Ok(plugin.wire())
    })
    .await
}

/// Leaves the plugin disabled, with nothing allowed, before its folder goes; what
/// the host ships with is refused. What comes back ends what the old contents ran.
async fn disable(host: &Host, id: &str) -> Result<impl Future<Output = ()> + Send + use<>> {
    let id = id.to_owned();
    host.call(async move |actor| {
        let found = actor.host.plugins.find(&id).await?;
        if found.as_ref().is_some_and(|plugin| plugin.bundled) {
            return Err(conflict("a bundled plugin cannot be replaced"));
        }
        // A folder removed while the host runs leaves its switch behind, so
        // the record decides here rather than the folder.
        let mut tx = actor.db.begin().await?;
        let kept = store::get::<Kept>(&mut tx, &id).await?.unwrap_or_default();
        let kept = Kept {
            enabled: false,
            ..kept
        };
        store::put(&mut tx, &id, &kept).await?;
        crate::approval::revoke(actor, &mut tx, &receiver(&id, None), false).await?;
        tx.commit().await?;
        let stopping = stop(&actor.host, &id);
        actor.announce_snapshot().await?;
        actor.announce_settings().await?;
        Ok(stopping)
    })
    .await
}

/// Switches an installed plugin, saves the settings it was given, or both.
///
/// The keychain may wait for the person, so a new secret is written before the
/// actor saves the record and an old one goes after it. Whichever way the change
/// ends, the slots no record names are discarded.
pub(crate) async fn put_plugin(host: &Host, change: w::PluginChange) -> Result<w::Plugin> {
    let _one_at_a_time = host.plugins.0.changing.lock().await;
    let plugin = host.plugins.find(&change.id).await?;
    let plugin = plugin.ok_or_else(|| invalid("no plugin with that id is installed"))?;
    let before = plugin.kept.clone();
    let mut after = before.clone();
    after.enabled = change.enabled.unwrap_or(before.enabled);
    let saved = async {
        fill_in(&host.credentials, &plugin, &mut after, change.settings).await?;
        let kept = after.clone();
        host.call(async move |actor| decide(actor, plugin, kept).await)
            .await
    }
    .await;
    let (unused, named) = if saved.is_ok() {
        (before, after)
    } else {
        (after, before)
    };
    let named: Vec<String> = named.secrets.into_values().collect();
    let unused = unused.secrets.into_values();
    host.credentials
        .discard(unused.filter(|slot| !named.contains(slot)))
        .await;
    saved
}

/// Puts the values a person filled in into `kept`, a secret by the slot it is
/// written to; an empty value clears the setting. What the plugin does not declare
/// or accept is refused before anything is written.
async fn fill_in(
    credentials: &Credentials,
    plugin: &Installed,
    kept: &mut Kept,
    settings: w::SettingValues,
) -> Result<()> {
    let declared = &plugin.manifest.user_config;
    crate::settings::check(&manifest::fields(declared), &settings)?;
    for (key, value) in settings {
        kept.values.remove(&key);
        kept.secrets.remove(&key);
        if value.is_empty() {
            continue;
        }
        if declared.get(&key).is_some_and(|setting| setting.sensitive) {
            kept.secrets.insert(key, credentials.store(value).await?);
        } else {
            kept.values.insert(key, value);
        }
    }
    Ok(())
}

/// Keeps what was decided for a plugin, which starts afresh with it. A value the
/// person changed is never used under an older allow.
async fn decide(actor: &mut Actor, mut plugin: Installed, kept: Kept) -> Result<w::Plugin> {
    let changed = plugin.kept.values != kept.values || plugin.kept.secrets != kept.secrets;
    let mut tx = actor.db.begin().await?;
    store::put(&mut tx, plugin.id(), &kept).await?;
    if changed {
        crate::approval::revoke(actor, &mut tx, &receiver(plugin.id(), None), false).await?;
    }
    tx.commit().await?;
    actor.jobs.spawn(stop(&actor.host, plugin.id()));
    if changed {
        actor.announce_snapshot().await?;
    }
    actor.announce_settings().await?;
    plugin.kept = kept;
    Ok(plugin.wire())
}

/// Takes out what the plugin runs, so a changed plugin starts afresh. What comes
/// back ends all of it, whoever still uses it, and waits until it is gone: Windows
/// keeps the folder a process runs in.
fn stop(host: &Host, id: &str) -> impl Future<Output = ()> + Send + use<> {
    let receiver = receiver(id, None);
    let plugins = host.plugins.clone();
    let programs = plugins.0.programs.stop(&receiver);
    let servers = host.mcp.stop(&receiver);
    async move {
        // A hook that starts after this was not read as one of the plugin's.
        let hooks = async { drop(plugins.0.hooks.write().await) };
        tokio::join!(programs, servers, hooks);
    }
}

/// Removes a plugin's folder, its record, every rule for it and its secrets.
/// What the host ships with stays.
pub(crate) async fn delete_plugin(host: &Host, id: String) -> Result<w::Empty> {
    let _one_at_a_time = host.plugins.0.changing.lock().await;
    let (found, unused, stopping) = host
        .call(async move |actor| {
            let found = actor.host.plugins.find(&id).await?;
            if found.as_ref().is_some_and(|plugin| plugin.bundled) {
                return Err(conflict("a bundled plugin cannot be deleted"));
            }
            let mut tx = actor.db.begin().await?;
            let unused = forget(&mut tx, &id).await?;
            crate::approval::revoke(actor, &mut tx, &receiver(&id, None), true).await?;
            tx.commit().await?;
            let stopping = stop(&actor.host, &id);
            actor.announce_snapshot().await?;
            Ok((found, unused, stopping))
        })
        .await?;
    host.credentials.discard(unused).await;
    stopping.await;
    if let Some(plugin) = found {
        staged::remove(plugin.dir).await?;
    }
    host.call(async |actor| actor.announce_settings().await)
        .await?;
    Ok(w::Empty::default())
}

/// Unpacks an archive into `dir` and reads whose it is.
fn unpack(archive: &[u8], dir: &Path) -> Result<Manifest> {
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(archive))?;
    let bytes = archive.decompressed_size();
    ensure!(
        archive.len() <= UNPACKED_FILES && bytes.is_some_and(|bytes| bytes <= UNPACKED_BYTES),
        "the archive holds too much"
    );
    archive.extract(dir)?;
    Ok(Manifest::read_with_bytes(dir)?.0)
}
