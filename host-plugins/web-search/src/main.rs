//! Standalone MCP stdio server exposing one `web_search` tool. stdout is the
//! MCP channel, so this binary logs only to stderr.

mod config;
mod search;
mod server;

use rmcp::ServiceExt as _;

/// Reads the configuration once, then serves MCP over stdio until the peer
/// disconnects. A configuration error does not stop the server: every tool
/// call answers with the error instead, so the person running it sees what is
/// missing.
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
