use super::*;
use crate::plugins::testing::{probe, write_plugin};
use serde_json::{Value, json};
use std::sync::Arc;

const MAIN: &str =
    "export function start(ene) { ene.tools.register({ name: 'hi', run: () => 'hi' }); }";

/// A catalog whose bundled plugins are in `app` and the user's in `data`.
fn catalog(root: &Path) -> Catalog {
    let (effects, _shown) = mpsc::unbounded_channel();
    let folders = Folders {
        bundled: root.join("app"),
        user: root.join("data/plugins"),
        launch: Vec::new(),
    };
    let context = Context::new(root.join("data"), effects);
    let preferences = PreferenceFile::open(&root.join("desktop.json")).unwrap();
    Catalog::new(folders, context, preferences)
}

/// Writes the plugin `id`, which only offers a tool, into `dir`.
fn write(dir: &Path, id: &str) -> Result<()> {
    write_plugin(dir, &json!({"id": id, "name": id}), MAIN)
}

/// Each plugin the settings list, and whether it runs.
fn listed(catalog: &Catalog) -> Vec<(&str, bool)> {
    let rows = catalog.rows.iter();
    rows.map(|row| (row.id.as_str(), matches!(row.standing, Standing::On(_))))
        .collect()
}

#[tokio::test]
async fn bundled_plugins_run_until_turned_off_and_added_ones_once_enabled() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let mut catalog = catalog(temp.path());
    write(&temp.path().join("app/desk"), "desk")?;
    write(&temp.path().join("data/plugins/found"), "found")?;
    catalog.resolve().await;
    assert_eq!(listed(&catalog), [("desk", true), ("found", false)]);

    let source = temp.path().join("source");
    write(&source, "party")?;
    catalog.change(Change::Install(source)).await?;
    let all = [("desk", true), ("found", false), ("party", true)];
    assert_eq!(listed(&catalog), all);
    assert_eq!(catalog.rows[2].source, Source::User);

    // Resolving again keeps the running plugin; a changed folder restarts it.
    let first = catalog.running["party"].clone();
    catalog.resolve().await;
    assert!(Arc::ptr_eq(&first.0, &catalog.running["party"].0));
    let added = temp.path().join("data/plugins/party");
    std::fs::write(added.join("main.js"), format!("{MAIN}\n"))?;
    catalog.resolve().await;
    assert!(!Arc::ptr_eq(&first.0, &catalog.running["party"].0));

    catalog.change(Change::Enable("desk".into(), false)).await?;
    assert_eq!(listed(&catalog)[0], ("desk", false));
    assert!(catalog.change(Change::Remove("desk".into())).await.is_err());
    catalog.change(Change::Remove("party".into())).await?;
    assert_eq!(listed(&catalog), [("desk", false), ("found", false)]);
    Ok(())
}

/// Writes the plugin `party`, whose MCP server offers `tools`, into `dir`.
fn write_served(dir: &Path, tools: &Value) -> Result<()> {
    let server = probe::server(json!({"tools": tools}));
    let manifest = json!({"id": "party", "name": "party", "mcp_servers": {"probe": server}});
    write_plugin(dir, &manifest, MAIN)
}

/// Calls `tool` of `party`, whoever stopped it meanwhile.
async fn call(party: &ClientPlugin, tool: &str) -> Result<()> {
    let name = format!("plugin.party.{tool}");
    party.run_tool(&name, json!({}), "ene").await?;
    Ok(())
}

/// Windows keeps the folder a process runs in, so the server of the old contents
/// goes first, with the call it still runs.
#[tokio::test]
async fn a_plugin_whose_server_runs_can_be_replaced_and_removed() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let mut catalog = catalog(temp.path());
    let source = temp.path().join("source");
    write_served(&source, &json!({"slow": {}}))?;
    catalog.change(Change::Install(source.clone())).await?;

    let party = catalog.running["party"].clone();
    std::fs::write(source.join("main.js"), format!("{MAIN}\n"))?;
    let (cut_off, replaced) = tokio::join!(
        call(&party, "slow"),
        catalog.change(Change::Install(source))
    );
    replaced?;
    assert!(cut_off.is_err() && call(&party, "slow").await.is_err());
    let installed = temp.path().join("data/plugins/party");
    assert!(std::fs::read_to_string(installed.join("main.js"))?.ends_with("\n"));
    call(&catalog.running["party"], "slow").await?;

    catalog.change(Change::Remove("party".into())).await?;
    assert!(!installed.exists());
    assert_eq!(listed(&catalog), []);
    Ok(())
}

/// The settings say why a plugin is no longer used as soon as it is not.
#[tokio::test]
async fn a_plugin_that_gives_up_while_it_runs_is_listed_with_its_reason() -> Result<()> {
    let temp = tempfile::tempdir()?;
    write_served(&temp.path().join("app/party"), &json!({"crash": {}}))?;
    let catalog = catalog(temp.path());
    let (_change, changes) = mpsc::unbounded_channel();
    let (running, mut runs) = watch::channel(Running::default());
    let (rows, mut listed) = watch::channel(Vec::new());
    let (updates, _told) = mpsc::channel(1);
    let serving = tokio::spawn(catalog.serve(changes, running, rows, updates));
    let reason = |rows: &Vec<Row>| match &rows.first()?.standing {
        Standing::On(reason) => reason.clone(),
        _ => None,
    };
    let party = runs.wait_for(|runs| !runs.is_empty()).await?[0].clone();
    assert_eq!(reason(&listed.borrow()), None);
    while party.unusable().is_none() {
        assert!(call(&party, "crash").await.is_err());
    }
    listed.wait_for(|rows| reason(rows).is_some()).await?;
    assert_eq!(reason(&listed.borrow()), party.unusable());
    serving.abort();
    party.stop().await;
    Ok(())
}

#[tokio::test]
async fn a_bundled_plugin_can_wait_to_be_enabled_before_it_runs() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let mut catalog = catalog(temp.path());
    let quiet = temp.path().join("app/quiet");
    let manifest = json!({"id": "quiet", "name": "quiet", "enabled_by_default": false});
    write_plugin(&quiet, &manifest, MAIN)?;
    // Nothing runs, and nothing it needs is fetched, until the user asks.
    catalog.resolve().await;
    assert_eq!(listed(&catalog), [("quiet", false)]);
    catalog.change(Change::Enable("quiet".into(), true)).await?;
    assert_eq!(listed(&catalog), [("quiet", true)]);
    catalog
        .change(Change::Enable("quiet".into(), false))
        .await?;
    assert_eq!(listed(&catalog), [("quiet", false)]);
    Ok(())
}

#[tokio::test]
async fn a_plugin_that_cannot_start_stays_off_and_says_why() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let mut catalog = catalog(temp.path());
    let main = "export function start() { throw new Error('no such luck'); }";
    let manifest = json!({"id": "broken", "name": "broken"});
    write_plugin(&temp.path().join("data/plugins/broken"), &manifest, main)?;
    let change = Change::Enable("broken".into(), true);
    let error = catalog.change(change).await.expect_err("it cannot start");
    assert!(error.to_string().contains("no such luck"), "{error}");
    assert_eq!(listed(&catalog), [("broken", false)]);
    assert!(matches!(catalog.rows[0].standing, Standing::Off(_)));
    assert!(catalog.preferences.get().desktop_plugins.is_empty());
    Ok(())
}

#[test]
fn enabling_a_plugin_says_what_it_fetches_and_where_its_results_go() -> Result<()> {
    let temp = tempfile::tempdir()?;
    // A plugin pinned for one desktop: the release, its size and its licence.
    let write = |platform: &str| -> Result<Manifest> {
        let manifest = json!({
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
