//! What the tests of plugins share with those of the desktop.

pub(super) mod probe;

use super::*;
use std::path::Path;

/// A desktop without plugins, where nobody can add one either.
pub(crate) fn none() -> Plugins {
    Plugins {
        changes: mpsc::unbounded_channel().0,
        running: watch::channel(Running::default()).1,
        rows: watch::channel(Vec::new()).1,
        fetching: watch::channel(None).1,
    }
}

/// Writes a plugin with this manifest and the script `main` into `dir`.
pub(super) fn write_plugin(dir: &Path, manifest: &Value, main: &str) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    std::fs::write(dir.join("plugin.json"), manifest.to_string())?;
    std::fs::write(dir.join("main.js"), main)?;
    Ok(())
}

/// Puts everything `more` holds into `object`.
pub(super) fn merge(object: &mut Value, more: Value) {
    if let (Value::Object(object), Value::Object(more)) = (object, more) {
        object.extend(more);
    }
}
