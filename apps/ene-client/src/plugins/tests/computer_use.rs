//! The bundled computer-use plugin: the AI must never reach ene's own windows.

use super::*;
use crate::plugins::manifest::{ARCH, Manifest, platform};
use ene_sidecar::template;
use std::collections::BTreeMap;

/// The safety checks as they ship.
const MAIN: &str = include_str!("../../../../../plugins/computer-use/main.js");

/// A process that is not ene. Nothing here touches it.
pub(super) const OTHER: u32 = 4_000_000;

/// The plugin with both of its servers, played by the probe.
async fn screen() -> Result<Bench> {
    let servers = json!({"mcp_servers": {
        "cua": probe::server(json!({"tools": {
            "click": {}, "get_window_state": {}, "list_windows": {},
        }})),
        "wayland": probe::server(json!({"tools": {
            "perform_action": {}, "get_app_state": {}, "focused_window": {},
        }})),
    }});
    Bench::with(servers, &[], MAIN).await
}

/// A tool of each server that acts, and one that reads.
const TOOLS: [(&str, &str); 2] = [
    ("click", "get_window_state"),
    ("perform_action", "get_app_state"),
];

#[tokio::test]
async fn a_call_reaches_only_other_apps_and_never_brings_a_window_forward() -> Result<()> {
    let bench = screen().await?;
    let own = std::process::id();
    let off_limits = "off limits";
    for (action, read) in TOOLS {
        for (tool, arguments, told) in [
            (action, json!({"pid": own}), off_limits),
            (read, json!({"pid": own}), off_limits),
            // Naming another app beside ene does not make the call safe.
            (
                action,
                json!({"pid": OTHER, "target": {"pid": own}}),
                off_limits,
            ),
            (action, json!({}), "which app this is for"),
            (
                action,
                json!({"pid": OTHER, "delivery_mode": "foreground"}),
                "foreground delivery is refused",
            ),
            (
                action,
                json!({"pid": OTHER, "raise_window": true}),
                "raise_window",
            ),
        ] {
            let refusal = bench.refused(tool, arguments).await;
            assert!(refusal.contains(told), "{tool}: {refusal}");
        }
        for tool in [action, read] {
            bench.run(tool, json!({"pid": OTHER})).await?;
        }
    }
    bench.run("list_windows", json!({})).await?;

    // The server says that the window in front is one of ene's, which a call that
    // names another app for it does not change.
    bench.run("focused_window", json!({})).await?;
    for arguments in [
        json!({"window_id": 1}),
        json!({"window_id": 1, "pid": OTHER}),
    ] {
        let refusal = bench.refused("perform_action", arguments).await;
        assert!(refusal.contains(off_limits), "{refusal}");
    }
    // An element list belongs to the app it was read of, when that is known.
    let known = json!({"snapshot_id": format!("list of {OTHER}")});
    bench.run("perform_action", known).await?;
    let unknown = json!({"snapshot_id": "never seen"});
    let refusal = bench.refused("perform_action", unknown).await;
    assert!(refusal.contains("which app this is for"), "{refusal}");

    let calls = probe::calls(&bench.dir.path().join("data/plugins-data/party"));
    assert_eq!(
        calls.len(),
        7,
        "only what was allowed reached a server: {calls:?}"
    );
    bench.close().await
}

/// The AI must not press the button of the card it waits for.
#[tokio::test]
async fn nothing_is_changed_while_the_user_is_asked() -> Result<()> {
    let bench = screen().await?;
    bench.awaiting.set(true);
    for (action, read) in TOOLS {
        let refusal = bench.refused(action, json!({"pid": OTHER})).await;
        assert!(refusal.contains("Wait for their answer"), "{refusal}");
        bench.run(read, json!({"pid": OTHER})).await?;
    }
    bench.close().await
}

#[test]
fn what_ships_can_run_here_once_the_user_agrees() -> Result<()> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins/computer-use");
    let manifest = Manifest::read(&dir)?;
    assert!(!manifest.enabled_by_default);
    assert_eq!(manifest.servers().count(), 1);
    let needed = manifest.needed();
    assert!(!needed.is_empty());
    for (name, download) in needed {
        assert!(download.releases.contains_key(&platform()), "{name}");
        let license = download.license.as_ref().context("a licence")?;
        assert!(std::fs::read_to_string(dir.join(license))?.contains("MIT License"));
    }
    // A download that is no archive keeps the name its URL ends with.
    let program = &manifest.mcp_servers["wayland"].command[0];
    for (platform, release) in &manifest.downloads["computer-use-linux"].releases {
        let (_, arch) = platform.split_once('-').context("an OS and a processor")?;
        let program = template::fill(program, &BTreeMap::from([(ARCH.into(), arch.into())]));
        assert!(
            program.ends_with(&format!("/{}", release.name()?)),
            "{program}"
        );
    }
    for tool in manifest.mcp_servers.values().flat_map(|it| it.tools.keys()) {
        let known = format!("[\"{tool}\", ");
        assert!(MAIN.contains(&known), "the guard does not know {tool}");
    }
    Ok(())
}
