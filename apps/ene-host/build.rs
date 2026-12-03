#[path = "../../packaging/cargo_plugins.rs"]
mod cargo_plugins;

fn main() -> std::io::Result<()> {
    cargo_plugins::stage()
}
