//! What the tests of several modules need.

use crate::{
    Motion, Output,
    character::Character,
    gpu::{Graphics, instance},
};
use anyhow::{Result, ensure};
use glam::Vec2;
use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

/// The repository's `assets` folder.
pub(crate) fn assets() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets")
}

/// A motion clip from the repository's `assets/motions` folder.
pub(crate) fn motion(file: &str, looping: bool) -> Motion {
    Motion {
        path: assets().join("motions").join(file),
        looping,
        resting: looping,
    }
}

/// Lets the character take in what it was given last.
pub(crate) fn settle(character: &mut Character) -> Result<()> {
    let start = Instant::now();
    while character.loading() {
        ensure!(start.elapsed() < Duration::from_secs(120), "nothing loaded");
        std::thread::sleep(Duration::from_millis(5));
        character.poll();
    }
    Ok(())
}

/// A square output of `side` logical pixels, with the centred avatar anchor.
pub(crate) fn square(side: f32) -> Output {
    Output {
        name: "test".into(),
        origin: Vec2::ZERO,
        size: Vec2::splat(side),
        avatar_anchor: Output::CENTERED_AVATAR_ANCHOR,
        units_per_logical_pixel: 1.,
        buffer_scale: 1.,
    }
}

/// A glTF document from its JSON.
pub(crate) fn document(json: serde_json::Value) -> Result<gltf::Document> {
    Ok(gltf::Document::from_json(serde_json::from_value(json)?)?)
}

/// The GPU of this machine, or a software one such as Mesa's. A machine that
/// must have one says so in `ENE_REQUIRE_GPU`.
pub(crate) fn graphics() -> Option<Graphics> {
    let opened = Graphics::open(&instance(), None).ok();
    assert!(
        opened.is_some() || std::env::var_os("ENE_REQUIRE_GPU").is_none(),
        "no GPU adapter"
    );
    opened
}
