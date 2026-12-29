//! Stdout is the MCP channel, so this binary logs only to stderr.

mod config;
mod net;
mod search;
mod server;
#[cfg(test)]
mod testing;

use rmcp::ServiceExt as _;

/// Serves MCP over stdio; a configuration error answers every call with its message.
#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let client = config::from_env().and_then(search::Client::new);
    if let Err(message) = &client {
        eprintln!("ene-web-search: {message}");
    }
    let service = server::WebSearch(client);
    let running = service.serve(rmcp::transport::io::stdio()).await?;
    running.waiting().await?;
    Ok(())
}
