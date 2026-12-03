use super::*;
use std::{fs, path::Path};

fn write_package(root: &Path, version: &str, valid: bool) -> Result<()> {
    fs::create_dir_all(root)?;
    fs::write(
        root.join("manifest.json"),
        serde_json::to_vec(&serde_json::json!({
            "contract_version": ene_plugin::CONTRACT_VERSION, "id":"desk", "name":"Desk", "version":version,
            "entrypoints":[{"id":"avatar","target":"client","file":"plugin.wasm","provides":["character"]}]
        }))?,
    )?;
    let wasm = root.join("plugin.wasm");
    if valid {
        // This shipped guest initializes without host services. These tests exercise the loader.
        let built = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../plugins/bundled/voicevox/provider.wasm");
        fs::copy(built, wasm)?;
    } else {
        fs::write(wasm, b"\0asm\x01\0\0\0")?;
    }
    Ok(())
}

fn directories(temp: &Path) -> PluginRoots {
    PluginRoots {
        bundled: temp.join("app/plugins"),
        user: temp.join("data/plugins"),
    }
}

#[tokio::test]
async fn imports_and_launch_overrides_select_the_newest_usable_release_and_keep_the_id_disabled()
-> Result<()> {
    let temp = tempfile::tempdir()?;
    let roots = directories(temp.path());
    let bundled = roots.bundled.join("desk");
    let source = temp.path().join("download");
    let cli = temp.path().join("launch");
    write_package(&bundled, "1.0.0", true)?;
    write_package(&source, "1.2.0", true)?;
    write_package(&cli, "1.3.0", true)?;
    let mut catalog = Catalog::new(roots, Preferences::default());
    let cancel = CancellationToken::new();
    let selected = catalog.resolve(&cancel).await?;
    assert_eq!(selected.plugins.len(), 1);
    assert!(selected.rows[0].bundled);
    assert_eq!(
        catalog.restore(std::slice::from_ref(&source), false),
        Vec::<PathBuf>::new()
    );
    fs::remove_dir_all(source)?;
    assert_eq!(
        catalog.restore(std::slice::from_ref(&cli), true),
        Vec::<PathBuf>::new()
    );
    fs::remove_dir_all(cli)?;
    let session = catalog.resolve(&cancel).await?;
    assert_eq!(session.rows[0].version, "1.3.0");

    let mut restarted = Catalog::new(directories(temp.path()), catalog.preferences.clone());
    let selected = restarted.resolve(&cancel).await?;
    assert_eq!(selected.rows[0].version, "1.2.0");
    assert!(
        selected.plugins[0]
            .package
            .root
            .starts_with(temp.path().join("data/plugins/desk"))
    );
    write_package(&bundled, "1.4.0", false)?;
    assert_eq!(restarted.resolve(&cancel).await?.rows[0].version, "1.2.0");
    let disabled = restarted
        .change(Change::Enable("desk".into(), false), &cancel)
        .await?;
    assert!(disabled.plugins.is_empty());
    write_package(&bundled, "1.5.0", true)?;
    let mut restarted = Catalog::new(directories(temp.path()), restarted.preferences);
    let selected = restarted.resolve(&cancel).await?;
    assert!(selected.plugins.is_empty());
    assert!(!selected.rows[0].enabled);
    let enabled = restarted
        .change(Change::Enable("desk".into(), true), &cancel)
        .await?;
    assert_eq!(enabled.plugins[0].package.root, bundled);
    Ok(())
}
