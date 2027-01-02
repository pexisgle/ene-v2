//! The store's own settings: where a plugin may write, and which stores name a
//! folder at all.

mod support;

use ene_domain::id::PluginId;
use ene_store::CoreStore;
use support::TestResult;

#[tokio::test]
async fn a_plugin_data_dir_is_only_built_for_a_usable_plugin_id() -> TestResult {
    let folder = tempfile::tempdir()?;
    let store = CoreStore::open(folder.path()).await?;
    let inside = store
        .plugin_data_dir(&PluginId::from("ene.memory"))
        .ok_or("a file-backed store names the folder")?;
    assert_eq!(
        inside,
        folder.path().join("plugins-data").join("ene.memory")
    );

    // A malformed id is no name at all: no separator and no `..` reaches a path
    // outside `plugins-data/`.
    for unusable in ["../escape", "..", "a/b", "ene memory", ""] {
        assert_eq!(
            store.plugin_data_dir(&PluginId::from(unusable)),
            None,
            "`{unusable}` must not name a folder"
        );
    }
    // An in-memory store has no directory to put one in.
    let memory = CoreStore::open_in_memory().await?;
    assert_eq!(memory.plugin_data_dir(&PluginId::from("ene.memory")), None);
    Ok(())
}
