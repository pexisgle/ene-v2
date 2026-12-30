//! The MCP server: exactly one `web_search` tool, served over stdio.

use rmcp::{
    RoleServer, ServerHandler, handler::server::tool::schema_for_type, model::JsonObject,
    service::RequestContext, tool, tool_handler, tool_router,
};

use crate::search::{Client, Search};

/// A configuration error keeps the server up but answers every call with it, so
/// the person running it sees what is missing.
#[derive(Debug)]
pub(crate) struct WebSearch(pub Result<Client, &'static str>);

#[tool_router]
impl WebSearch {
    /// No readOnlyHint is set: sending a query out is an external effect.
    #[tool(
        description = "Search the public web. Results include source URLs.",
        input_schema = schema_for_type::<Search>()
    )]
    async fn web_search(
        &self,
        arguments: JsonObject,
        context: RequestContext<RoleServer>,
    ) -> Result<String, String> {
        let searching = async {
            let client = self.0.as_ref().map_err(|error| *error)?;
            client.search(&Search::parse(arguments)?).await
        };
        context
            .ct
            .run_until_cancelled(searching)
            .await
            .unwrap_or(Err("search cancelled"))
            .map_err(str::to_owned)
    }
}

#[tool_handler(name = "ene-web-search")]
impl ServerHandler for WebSearch {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config, testing::serve};
    use anyhow::{Context as _, Result};
    use axum::Json;
    use rmcp::{
        RoleClient,
        model::{
            CallToolRequest, CallToolRequestParams, CallToolResult, ClientRequest, ContentBlock,
        },
        service::{PeerRequestOptions, RunningService},
    };
    use serde_json::{Value, json};
    use std::time::Duration;
    use tokio::sync::mpsc;

    /// A server with this configuration, as an MCP client sees it.
    async fn connect(
        provider: Option<&str>,
        endpoint: Option<&str>,
    ) -> Result<RunningService<RoleClient, ()>> {
        let client = config::from_lookup(provider, endpoint, None).and_then(Client::new);
        let (near, far) = tokio::io::duplex(64 * 1024);
        tokio::spawn(async move {
            let running = rmcp::service::serve_server(WebSearch(client), far).await?;
            running.waiting().await?;
            anyhow::Ok(())
        });
        Ok(rmcp::service::serve_client((), near).await?)
    }

    fn call(arguments: Value) -> CallToolRequestParams {
        CallToolRequestParams::new("web_search").with_arguments(rmcp::model::object(arguments))
    }

    fn text_of(result: &CallToolResult) -> &str {
        match result.content.first() {
            Some(ContentBlock::Text(text)) => &text.text,
            other => panic!("unexpected content: {other:?}"),
        }
    }

    #[tokio::test]
    async fn errors_are_tool_errors_that_never_quote_values() -> Result<()> {
        for (provider, endpoint, arguments, expected) in [
            (Some("brave"), None, json!({"query": "rust"}), "API_KEY"),
            (Some("searxng"), None, json!({"query": "rust"}), "ENDPOINT"),
            (None, None, json!({"query": "rust"}), "PROVIDER"),
            // A key embedded in a refused endpoint must not leak into the error.
            (
                Some("mwmbl"),
                Some("https://user:fixture@x/"),
                json!({"query": "rust"}),
                "ENDPOINT",
            ),
            (Some("mwmbl"), None, json!({}), "invalid"),
            (
                Some("mwmbl"),
                None,
                json!({"query": "rust", "extra": "fixture"}),
                "invalid",
            ),
        ] {
            let client = connect(provider, endpoint).await?;
            let result = client.call_tool(call(arguments)).await?;
            assert_eq!(result.is_error, Some(true));
            let message = text_of(&result);
            assert!(message.contains(expected), "{message}");
            assert!(!message.contains("fixture"), "{message}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_cancelled_call_hangs_up_on_the_search_service() -> Result<()> {
        // The service tells when a request arrives and when it is dropped, and
        // never answers.
        let (events, mut happened) = mpsc::unbounded_channel();
        struct Dropped(mpsc::UnboundedSender<&'static str>);
        impl Drop for Dropped {
            fn drop(&mut self) {
                let _over = self.0.send("dropped");
            }
        }
        let router = axum::Router::new().fallback(move || {
            let events = events.clone();
            async move {
                let _over = events.send("arrived");
                let _dropped = Dropped(events);
                std::future::pending::<()>().await;
            }
        });
        let endpoint = serve(router).await? + "/";

        let client = connect(Some("mwmbl"), Some(&endpoint)).await?;
        let request = CallToolRequest::new(call(json!({"query": "rust"})));
        let pending = client
            .send_cancellable_request(
                ClientRequest::CallToolRequest(request),
                PeerRequestOptions::no_options(),
            )
            .await?;
        let wait = Duration::from_secs(10);
        let event = tokio::time::timeout(wait, happened.recv()).await?;
        assert_eq!(event.context("the service stopped")?, "arrived");
        pending.cancel(None).await?;
        let event = tokio::time::timeout(wait, happened.recv()).await?;
        assert_eq!(event.context("the service stopped")?, "dropped");
        Ok(())
    }

    #[tokio::test]
    async fn mcp_client_lists_the_tool_and_gets_hits() -> Result<()> {
        let router = axum::Router::new().fallback(|request: axum::extract::Request| async move {
            let (parts, _body) = request.into_parts();
            assert_eq!(parts.uri.path(), "/mwmbl/");
            assert_eq!(parts.uri.query(), Some("q=rust"));
            Json(json!([{"title":"Source","url":"https://example.com/","description":"An answer"}]))
        });
        let endpoint = serve(router).await? + "/mwmbl";
        let client = connect(Some("mwmbl"), Some(&endpoint)).await?;

        let info = client.peer_info().context("the server introduces itself")?;
        let server = info.server_info.as_ref().context("the server is named")?;
        assert_eq!(server.name, "ene-web-search");
        let tools = client.list_tools(None).await?.tools;
        assert_eq!(tools.len(), 1);
        let tool = &tools[0];
        assert_eq!(tool.name, "web_search");
        let annotations = tool.annotations.as_ref();
        assert!(annotations.is_none_or(|a| a.read_only_hint.is_none()));
        let schema = &tool.input_schema;
        assert_eq!(schema["additionalProperties"], json!(false));
        assert_eq!(schema["required"], json!(["query"]));
        assert_eq!(schema["properties"]["query"]["maxLength"], json!(500));
        assert_eq!(schema["properties"]["limit"]["maximum"], json!(20));
        assert_eq!(schema["properties"]["limit"]["default"], json!(5));

        let result = client.call_tool(call(json!({"query": "rust"}))).await?;
        assert_eq!(result.is_error, Some(false));
        let body: Value = serde_json::from_str(text_of(&result))?;
        assert_eq!(body["provider"], "mwmbl");
        assert_eq!(body["results"][0]["url"], "https://example.com/");
        assert_eq!(body["results"][0]["snippet"], "An answer");
        Ok(())
    }
}
