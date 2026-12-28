//! The MCP server the plugins of these tests run. It is this test program itself,
//! told to run [`serve`] and nothing else; what the test harness prints around it is
//! no message, and the client passes over it.

use crate::plugins::testing::merge;
use anyhow::Result;
use rmcp::{
    ErrorData, RoleServer, ServerHandler, ServiceExt as _,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, CustomNotification,
        JsonObject, ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig,
        ServerNotification, Tool,
    },
    service::RequestContext,
};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

/// The command line that runs it. It keeps its log in the folder `data`.
pub(in crate::plugins) fn command(data: &str) -> Vec<String> {
    let program = std::env::current_exe().expect("the path of this program");
    let program = program.to_string_lossy();
    let (_crate, serve) = concat!(module_path!(), "::serve").split_once("::").unwrap();
    let alone = ["--exact", "--ignored", "--quiet", "--nocapture", "--", data];
    let line = [&*program, serve].into_iter().chain(alone);
    line.map(str::to_owned).collect()
}

/// It as `plugin.json` names a server, with `options` besides.
pub(in crate::plugins) fn server(options: Value) -> Value {
    let mut server = json!({"command": command("${data}")});
    merge(&mut server, options);
    server
}

/// The arguments of every call it was asked for, from the folder it keeps its log in.
pub(in crate::plugins) fn calls(data: &Path) -> Vec<Value> {
    let log = std::fs::read_to_string(data.join("calls")).unwrap_or_default();
    log.lines().map(|call| call.parse().unwrap()).collect()
}

struct Probe {
    data: PathBuf,
    /// How many `slow` calls run now.
    busy: AtomicUsize,
}

impl Probe {
    async fn answer(&self, tool: &str, arguments: &Value) -> Value {
        match tool {
            "crash" => {
                if arguments["for_good"] == true {
                    std::fs::write(self.data.join("dead"), []).unwrap();
                }
                std::process::exit(1)
            }
            "slow" => {
                let together = self.busy.fetch_add(1, Ordering::SeqCst) + 1;
                tokio::time::sleep(Duration::from_millis(200)).await;
                self.busy.fetch_sub(1, Ordering::SeqCst);
                json!({"together": together})
            }
            // Its own, which is one that ene started.
            "focused_window" => json!({"window_id": 1, "pid": std::process::id()}),
            _ => match &arguments["pid"] {
                Value::Null => arguments["text"].clone(),
                pid => json!({"snapshot_id": format!("list of {pid}"), "pid": pid}),
            },
        }
    }
}

impl ServerHandler for Probe {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }

    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let tool = |name, schema: Value| {
            let schema: JsonObject = serde_json::from_value(schema).unwrap();
            Tool::new(name, "What the server says of it.", schema)
        };
        let any = [
            "crash",
            "slow",
            "watch",
            "click",
            "get_window_state",
            "list_windows",
            "perform_action",
            "get_app_state",
            "focused_window",
        ];
        let any = any.map(|name| tool(name, json!({"type": "object"})));
        let text = json!({"text": {"type": "string"}, "session": {"type": "string"}});
        let schema = json!({"type": "object", "properties": text, "required": ["text"]});
        let tools = any.into_iter().chain([tool("echo", schema)]);
        Ok(ListToolsResult::with_all_items(tools.collect()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        use std::io::Write as _;
        let arguments = Value::Object(request.arguments.unwrap_or_default());
        let log = std::fs::File::options()
            .append(true)
            .create(true)
            .open(self.data.join("calls"));
        writeln!(log.unwrap(), "{arguments}").unwrap();
        if request.name == "watch" {
            let tick = CustomNotification::new("acme/tick", Some(json!({"n": 7})));
            let tick = ServerNotification::CustomNotification(tick);
            context.peer.send_notification(tick).await.unwrap();
        }
        let answer = self.answer(&request.name, &arguments).await;
        let text = answer
            .as_str()
            .map_or_else(|| answer.to_string(), str::to_owned);
        Ok(CallToolResult::success(vec![ContentBlock::text(text)]).into())
    }
}

#[tokio::test]
#[ignore = "the server that the other tests start"]
async fn serve() -> Result<()> {
    let mut told = std::env::args().skip_while(|word| word != "--").skip(1);
    // A person who runs the ignored tests starts this as well.
    let Some(data) = told.next().map(PathBuf::from) else {
        return Ok(());
    };
    if !data.join("dead").exists() {
        let probe = Probe {
            data,
            busy: AtomicUsize::new(0),
        };
        probe
            .serve(rmcp::transport::stdio())
            .await?
            .waiting()
            .await?;
    }
    Ok(())
}
