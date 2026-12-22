//! Stdout is the MCP channel, so this binary logs only to stderr.
mod config;
mod search;
mod server;

use rmcp::ServiceExt as _;

/// Serves MCP over stdio; a configuration error answers every call with its message.
#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let config = config::from_env();
    if let Err(message) = &config {
        eprintln!("ene-web-search: {message}");
    }
    let service = server::WebSearch::new(config);
    let running = service.serve(rmcp::transport::io::stdio()).await?;
    running.waiting().await?;
    Ok(())
}
