//! Import registrations from the previous layout once, checking the approved bytes before copying.
use super::Package;
use crate::{actor::Host, plugins::registration, store};
use anyhow::Result;
use ene_plugin_runtime::PluginRoots;
use ene_rpc as w;
use sqlx::SqlitePool;
use std::path::Path;

const MIGRATION: &str = "two-plugin-roots-v1";
pub(crate) const OLD_OPENAI_DIGEST: &str =
    "e613fcf98905cf40dadee21c152a7fe07600feb91afe46ee0c968832cf673248";

/// The previous layout copied these exact bundled releases to UUID directories.
/// Their IDs alone cannot distinguish a user's independently installed release.
fn previous_bundle(plugin: &w::Plugin) -> bool {
    let digest = match plugin.id.as_str() {
        "anthropic" => "afccb4c5e36e58b1fdf9c50d3bbc34fa6254f2549df5c621471e79931dc69669",
        "ene-openai" => OLD_OPENAI_DIGEST,
        "gemini" => "6fd288e488dac45859ae865610857b464eca783c9a9d673ffa52fb203047277e",
        "google-agent-platform" => {
            "0658de53b024b1f49afa11ddb7d4d5511e34e5ff5d51dfb184423cd8c5a6c615"
        }
        "ollama" => "1b5e95ce74f0eabeabe9b32a9572378b77e58194b78d91b88942cbc29ba07030",
        "openrouter" => "d08189d3f34074c5398dd76a5bd0f6a419f3ef23d80a2bb81aaeac17742880ff",
        "raw-stt" => "9cb4f450f2d3420b52df67d09a34105585419bf24533a5fd8c209b9553590246",
        "sakura" => "41ef2d404625f1b962e2e1f9e16d9652dbeeb93aa7ac2b0d60fc0ee4e4dac2b6",
        "voicevox" => "dbc6cbbb83cf26fd87a76b2508df734e8480e7be7c4d6119cc3007e84388360b",
        _ => return false,
    };
    plugin.package_digest == digest
}

pub(super) async fn upgrade(
    host: &Host,
    db: &SqlitePool,
    roots: &PluginRoots,
    discovered: &[Package],
) -> Result<()> {
    if store::get::<bool>(&mut *db.acquire().await?, "migration", MIGRATION)
        .await?
        .is_some()
    {
        return Ok(());
    }
    let plugins = store::list::<w::Plugin>(&mut *db.acquire().await?, "plugin").await?;
    for old in plugins {
        // Prefer the install copy when it contains exactly the previously approved bundle.
        if previous_bundle(&old)
            || discovered.iter().any(|p| {
                p.root.starts_with(&roots.bundled)
                    && p.manifest.id == old.id
                    && p.revision == old.package_digest
            })
        {
            continue;
        }
        let scan = roots.clone();
        let original = old.clone();
        let migrated = tokio::task::spawn_blocking(move || -> Result<Package> {
            let source = Path::new(&original.path);
            let package = if source.starts_with(&scan.bundled) || source.starts_with(&scan.user) {
                scan.load(source)?
            } else {
                Package::load(source)?
            };
            anyhow::ensure!(
                package.manifest.id == original.id && package.revision == original.package_digest,
                "legacy package changed"
            );
            scan.import_package(&package)
        })
        .await?;
        let Ok(package) = migrated else {
            continue;
        };
        let Ok(plugin) = registration::inspect(host, &package, Some(&old), old.enabled).await
        else {
            continue;
        };
        registration::publish(host, plugin, old.revision, true, None).await?;
        super::super::installation::retire_legacy(roots, &old).await?;
    }
    host.call(|actor| {
        Box::pin(async {
            let mut tx = actor.db.begin_with("BEGIN IMMEDIATE").await?;
            if store::get::<bool>(&mut tx, "migration", MIGRATION)
                .await?
                .is_none()
            {
                store::put(&mut tx, "migration", MIGRATION, 0, &true).await?;
            }
            tx.commit().await?;
            Ok(())
        })
    })
    .await
}
