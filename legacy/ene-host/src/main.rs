use clap::Parser as _;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    legacy_ene_host::run(legacy_ene_host::HostArgs::parse()).await
}
