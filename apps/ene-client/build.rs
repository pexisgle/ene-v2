//! Links the Windows window and tray icon with the native resource compiler.

#[path = "../../packaging/cargo_plugins.rs"]
mod cargo_plugins;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    cargo_plugins::stage()?;
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return Ok(());
    }

    let directory = "resources/windows";
    let resource = "resources/windows/ene.rc";
    println!("cargo:rerun-if-changed={resource}");
    println!("cargo:rerun-if-changed=resources/windows/ene.ico");

    embed_resource::compile_for(
        resource,
        ["ene-client"],
        embed_resource::ParamsIncludeDirs([directory]),
    )
    .manifest_required()
    .map_err(|error| format!("Windows resource compilation failed: {error:?}").into())
}
