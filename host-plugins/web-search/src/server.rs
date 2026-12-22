//! The MCP server: exactly one `web_search` tool, served over stdio.

use std::future::Future;

use rmcp::{
    ErrorData as McpError, RoleServer, ServerHandler,
    model::{
        CallToolRequestMethod, CallToolRequestParams, CallToolResponse, CallToolResult,
        ContentBlock, Implementation, ListToolsResult, PaginatedRequestParams, ServerCapabilities,
        ServerConfig,
    },
    service::RequestContext,
};
use serde_json::{Map, Value, json};

use crate::{
    config::Config,
    search::{self, parse_arguments},
};

const TOOL_NAME: &str = "web_search";
const TOOL_DESCRIPTION: &str = "Search the public web. Results include source URLs.";
const CANCELLED: &str = "search cancelled";

#[derive(Debug)]
pub struct WebSearch {
    /// A configuration error keeps the server up but fails every call with
    /// the message, so the person running it sees what is missing.
    config: Result<Config, String>,
    http: Result<reqwest::Client, String>,
}

impl WebSearch {
    pub fn new(config: Result<Config, String>) -> Self {
        let http = search::client_builder()
            .build()
            .map_err(|_| String::from("the HTTP client could not be started"));
        Self { config, http }
    }

    /// No readOnlyHint is set: sending a query out is an external effect.
    #[rmcp::tool(
        name = "web_search",
        description = TOOL_DESCRIPTION,
        input_schema = rmcp::model::object(json!({
            "type": "object", "required": ["query"], "additionalProperties": false,
            "properties": {
                "query": {"type": "string", "minLength": 1, "maxLength": 500},
                "limit": {"type": "integer", "minimum": 1, "maximum": 20, "default": 5}
            }
        }))
    )]
    async fn web_search(
        &self,
        arguments: Option<Map<String, Value>>,
        context: RequestContext<RoleServer>,
    ) -> CallToolResult {
        self.answer(arguments, context.ct.cancelled()).await
    }

    /// Answers one tool call; `cancelled` fires when the MCP client cancels
    /// the request.
    async fn answer(
        &self,
        arguments: Option<Map<String, Value>>,
        cancelled: impl Future<Output = ()> + Send,
    ) -> CallToolResult {
        let result: Result<String, String> = async {
            let config = self.config.as_ref().map_err(Clone::clone)?;
            let http = self.http.as_ref().map_err(Clone::clone)?;
            let (query, limit) = parse_arguments(arguments).map_err(str::to_owned)?;
            tokio::select! {
                biased;
                () = cancelled => Err(String::from(CANCELLED)),
                result = search::search(http, config, &query, limit) => result.map_err(str::to_owned),
            }
        }
        .await;
        match result {
            Ok(text) => CallToolResult::success(vec![ContentBlock::text(text)]),
            Err(message) => CallToolResult::error(vec![ContentBlock::text(message)]),
        }
    }
}

impl ServerHandler for WebSearch {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build()).with_server_info(
            Implementation::new("ene-web-search", env!("CARGO_PKG_VERSION")),
        )
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        Ok(ListToolsResult::with_all_items(vec![
            Self::web_search_tool_attr(),
        ]))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        if request.name != TOOL_NAME {
            return Err(McpError::method_not_found::<CallToolRequestMethod>());
        }
        Ok(self.web_search(request.arguments, context).await.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config;
    use axum::Json;

    fn args(value: &Value) -> Option<Map<String, Value>> {
        value.as_object().cloned()
    }

    fn text_of(result: &CallToolResult) -> &str {
        match result.content.first() {
            Some(ContentBlock::Text(text)) => &text.text,
            other => panic!("unexpected content: {other:?}"),
        }
    }

    #[tokio::test]
    async fn errors_are_tool_errors_that_never_quote_values() {
        for (config, variable) in [
            (config::from_lookup(Some("brave"), None, None), "API_KEY"),
            (config::from_lookup(Some("searxng"), None, None), "ENDPOINT"),
            (config::from_lookup(None, None, None), "PROVIDER"),
        ] {
            let result = WebSearch::new(config)
                .answer(args(&json!({"query": "rust"})), std::future::pending())
                .await;
            assert_eq!(result.is_error, Some(true));
            let message = text_of(&result);
            assert!(message.contains(variable), "{message}");
        }
        // A key embedded in a refused endpoint must not leak into the error.
        let config = config::from_lookup(Some("mwmbl"), Some("https://user:fixture@x/"), None);
        let result = WebSearch::new(config)
            .answer(args(&json!({"query": "rust"})), std::future::pending())
            .await;
        assert_eq!(result.is_error, Some(true));
        assert!(!text_of(&result).contains("fixture"));
        // Invalid arguments are a tool error too.
        for arguments in [None, args(&json!({"query": "rust", "extra": 1}))] {
            let service = WebSearch::new(config::from_lookup(Some("mwmbl"), None, None));
            let result = service.answer(arguments, std::future::pending()).await;
            assert_eq!(result.is_error, Some(true));
            assert!(text_of(&result).contains("invalid"), "{}", text_of(&result));
        }
    }

    #[tokio::test]
    async fn a_cancelled_request_stops_without_searching() {
        // A ready cancellation wins over the (never polled) network future.
        let service = WebSearch::new(config::from_lookup(Some("mwmbl"), None, None));
        let result = service
            .answer(args(&json!({"query": "rust"})), std::future::ready(()))
            .await;
        assert_eq!(result.is_error, Some(true));
        assert_eq!(text_of(&result), CANCELLED);
    }

    #[tokio::test]
    async fn mcp_client_lists_the_tool_and_gets_hits() -> anyhow::Result<()> {
        let router = axum::Router::new().fallback(|request: axum::extract::Request| async move {
            let (parts, _body) = request.into_parts();
            assert_eq!(parts.uri.path(), "/mwmbl/");
            assert_eq!(parts.uri.query(), Some("q=rust"));
            Json(json!([{"title":"Source","url":"https://example.com/","description":"An answer"}]))
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let fixture = tokio::spawn(async move { axum::serve(listener, router).await });

        let config = config::from_lookup(Some("mwmbl"), Some(&format!("{base}/mwmbl")), None)
            .map_err(anyhow::Error::msg)?;
        let service = WebSearch::new(Ok(config));
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);

        let server = async move {
            let running = rmcp::service::serve_server(service, server_io).await?;
            running.waiting().await?;
            Ok::<(), anyhow::Error>(())
        };
        let client = async move {
            let client = rmcp::service::serve_client((), client_io).await?;

            let tools = client.list_tools(None).await?;
            assert_eq!(tools.tools.len(), 1);
            let tool = &tools.tools[0];
            assert_eq!(tool.name, TOOL_NAME);
            assert_eq!(tool.description.as_deref(), Some(TOOL_DESCRIPTION));
            let annotations = tool.annotations.as_ref();
            assert!(annotations.is_none_or(|a| a.read_only_hint.is_none()));
            let schema = &tool.input_schema;
            assert_eq!(schema["additionalProperties"], json!(false));
            assert_eq!(schema["properties"]["query"]["maxLength"], json!(500));
            assert_eq!(schema["properties"]["limit"]["default"], json!(5));

            let request = CallToolRequestParams::new(TOOL_NAME)
                .with_arguments(args(&json!({"query": "rust"})).unwrap_or_default());
            let result = client.call_tool(request).await?;
            assert_eq!(result.is_error, Some(false));
            let body: Value = serde_json::from_str(text_of(&result))?;
            assert_eq!(body["provider"], "mwmbl");
            assert_eq!(body["results"][0]["url"], "https://example.com/");
            assert_eq!(body["results"][0]["snippet"], "An answer");

            client.cancel().await?;
            Ok::<(), anyhow::Error>(())
        };
        let (server_result, client_result) = Box::pin(tokio::time::timeout(
            std::time::Duration::from_secs(30),
            async { tokio::join!(server, client) },
        ))
        .await
        .map_err(|_| anyhow::anyhow!("the MCP session did not finish"))?;
        server_result?;
        client_result?;
        fixture.abort();
        Ok(())
    }
}
