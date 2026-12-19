use super::*;
use crate::plugins::tests::write_plugin;

const MAIN: &str =
    "export function start(ene) { ene.tools.register({ name: 'hi', run: () => 'hi' }); }";

#[tokio::test]
async fn bundled_plugins_run_until_turned_off_and_added_ones_once_enabled() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (effects, _shown) = tokio::sync::mpsc::unbounded_channel();
    let mut catalog = Catalog::with_roots(
        temp.path().join("app"),
        temp.path().join("data"),
        Preferences::default(),
        effects,
    );
    write_plugin(&temp.path().join("app/desk"), "desk", MAIN)?;
    write_plugin(&temp.path().join("data/plugins/found"), "found", MAIN)?;
    let selected = catalog.resolve().await;
    let active: Vec<_> = selected
        .rows
        .iter()
        .map(|row| (row.id.as_str(), row.active))
        .collect();
    assert_eq!(active, [("desk", true), ("found", false)]);

    let source = temp.path().join("source");
    write_plugin(&source, "party", MAIN)?;
    let selected = catalog.change(Change::Install(source)).await?;
    assert!(
        selected
            .rows
            .iter()
            .any(|row| row.id == "party" && row.active && row.removable)
    );
    let first = selected
        .plugins
        .iter()
        .find(|p| p.0.id == "party")
        .cloned()
        .context("party")?;

    // Resolving again keeps the running plugin; a changed folder restarts it.
    let again = catalog.resolve().await;
    let same = again
        .plugins
        .iter()
        .find(|p| p.0.id == "party")
        .context("party")?;
    assert!(Arc::ptr_eq(&first.0, &same.0));

    let selected = catalog.change(Change::Enable("desk".into(), false)).await?;
    assert!(
        selected
            .rows
            .iter()
            .any(|row| row.id == "desk" && !row.active)
    );
    assert!(catalog.change(Change::Remove("desk".into())).await.is_err());
    let selected = catalog.change(Change::Remove("party".into())).await?;
    assert!(selected.rows.iter().all(|row| row.id != "party"));
    Ok(())
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn plugins_hear_when_the_desktop_locks() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (effects, mut shown) = tokio::sync::mpsc::unbounded_channel();
    let catalog = Catalog::with_roots(
        temp.path().join("app"),
        temp.path().join("data"),
        Preferences::default(),
        effects,
    );
    write_plugin(
        &temp.path().join("app/guard"),
        "guard",
        "export function start(ene) {
            ene.on('lock', ({ locked }) => ene.avatar.expression(locked ? 'sleepy' : 'happy'));
        }",
    )?;
    catalog.resolve().await;
    let (state, lock) = tokio::sync::watch::channel(None);
    tokio::spawn(crate::plugins::forward_lock(catalog.clone(), lock));
    for locked in [Some(true), Some(true), None, Some(false)] {
        state.send(locked)?;
        tokio::task::yield_now().await;
    }
    let mut seen = Vec::new();
    for _ in 0..2 {
        let effect = tokio::time::timeout(std::time::Duration::from_secs(5), shown.recv())
            .await?
            .context("effect")?;
        if let crate::plugins::Action::Expression(name) = effect.action {
            seen.extend(name);
        }
    }
    assert_eq!(seen, ["sleepy", "happy"]);
    assert!(shown.try_recv().is_err());
    Ok(())
}

#[tokio::test]
async fn a_bundled_plugin_can_wait_to_be_enabled_before_it_runs() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (effects, _shown) = tokio::sync::mpsc::unbounded_channel();
    let mut catalog = Catalog::with_roots(
        temp.path().join("app"),
        temp.path().join("data"),
        Preferences::default(),
        effects,
    );
    let quiet = temp.path().join("app/quiet");
    std::fs::create_dir_all(&quiet)?;
    std::fs::write(
        quiet.join("plugin.json"),
        serde_json::json!({"id": "quiet", "name": "quiet", "enabled_by_default": false})
            .to_string(),
    )?;
    std::fs::write(quiet.join("main.js"), MAIN)?;
    // Nothing runs, and nothing it needs is fetched, until the user asks.
    let selected = catalog.resolve().await;
    assert!(
        selected
            .rows
            .iter()
            .any(|row| row.id == "quiet" && !row.enabled && !row.active)
    );
    let selected = catalog.change(Change::Enable("quiet".into(), true)).await?;
    assert!(
        selected
            .rows
            .iter()
            .any(|row| row.id == "quiet" && row.enabled && row.active)
    );
    let selected = catalog
        .change(Change::Enable("quiet".into(), false))
        .await?;
    assert!(
        selected
            .rows
            .iter()
            .any(|row| row.id == "quiet" && !row.enabled && !row.active)
    );
    Ok(())
}

#[test]
fn enabling_a_plugin_says_what_it_fetches_and_where_its_results_go() -> Result<()> {
    let temp = tempfile::tempdir()?;
    // A plugin pinned for one desktop: the release, its size and its licence.
    let write = |platform: &str| -> Result<Manifest> {
        let manifest = serde_json::json!({
            "id": "screen",
            "name": "画面操作",
            "downloads": {"tool": {"version": "1.0.0", "license": "LICENSE",
                (platform.to_owned()): {
                    "url": "https://example.invalid/tool",
                    "sha256": "a".repeat(64),
                    "size": 2 * 1_048_576,
                }}},
            "mcp_servers": {"tool": {"command": ["${download:tool}/tool"], "tools": {"go": {}}}},
        });
        std::fs::write(temp.path().join("plugin.json"), manifest.to_string())?;
        std::fs::write(temp.path().join("LICENSE"), "MIT License")?;
        Manifest::read(temp.path())
    };

    // This desktop: what turning it on downloads, the licence to read before
    // agreeing, and that the answers reach the work model.
    let here = write(&manifest::platform())?;
    let text = enabling(&here).context("what enabling fetches")?;
    assert!(text.contains("tool 1.0.0（2.0 MB）"), "{text}");
    assert!(text.contains("LICENSE"), "{text}");
    assert!(text.contains("作業モデル"), "{text}");
    assert!(!text.contains("版がない"), "{text}");

    // A desktop the release does not cover says so, naming this desktop.
    let elsewhere = write("plan-9-x86_64")?;
    let text = enabling(&elsewhere).context("a reason")?;
    assert!(text.contains("版がない"), "{text}");
    assert!(text.contains(&manifest::platform()), "{text}");
    Ok(())
}
