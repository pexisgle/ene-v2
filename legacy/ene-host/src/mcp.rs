//! The MCP servers the host can offer tools from, whoever declared them: a
//! connection a person added, or a server a plugin ships.

use crate::{
    actor::{Actor, Host},
    agent::ToolOutput,
    credentials::Credentials,
    error::conflict,
    running::Running,
    store,
};
use anyhow::Result;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use ene_rpc::{self as w, mcp_server::Transport};
use ene_sidecar::mcp::Session;
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderName, HeaderValue};
use rmcp::{
    model::{CallToolResult, ContentBlock},
    transport::{
        StreamableHttpClientTransport, streamable_http_client::StreamableHttpClientTransportConfig,
    },
};
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tokio::time::timeout;

/// How long a server may take to start, which a package manager may have to
/// fetch first.
const OPEN_TIMEOUT: Duration = Duration::from_secs(60);
const LIST_TIMEOUT: Duration = Duration::from_secs(10);

/// One MCP server the host can offer tools from, whoever declared it.
#[derive(Clone)]
pub(crate) struct Server {
    /// What a call of its tools is approved for.
    pub receiver: String,
    pub label: String,
    /// The only tools it offers; every tool it has when none is named.
    pub tools: Vec<String>,
    pub trusted_read_only: bool,
    /// Identifies everything it runs with, checked before every call.
    pub digest: String,
    pub origin: Origin,
}

/// Who declared a server, which is whose secrets it is started with.
#[derive(Clone)]
pub(crate) enum Origin {
    Connection(w::Connection),
    Plugin {
        command: w::Command,
        /// The keychain slot of each secret its environment names.
        secrets: BTreeMap<String, String>,
    },
}

impl Server {
    /// The server `connection` reaches, when it reaches one.
    pub(crate) fn of_connection(connection: w::Connection) -> Result<Option<Self>> {
        let (Some(server), Some(receiver)) =
            (connection.mcp(), crate::connection::receiver(&connection))
        else {
            return Ok(None);
        };
        Ok(Some(Self {
            receiver,
            label: connection.name.clone(),
            tools: server.tools.clone(),
            trusted_read_only: server.trust_read_only,
            digest: store::fingerprint(&connection)?,
            origin: Origin::Connection(connection),
        }))
    }

    /// Whether the person allows `name` of its tools.
    pub(crate) fn permits(&self, name: &str) -> bool {
        self.tools.is_empty() || self.tools.iter().any(|offered| offered == name)
    }

    /// Starts or reaches it. Its secrets are read from the keychain only here.
    pub(crate) async fn open(&self, credentials: &Credentials) -> Result<Session> {
        let (command, env) = match &self.origin {
            Origin::Connection(connection) => {
                let server = connection
                    .mcp()
                    .and_then(|server| server.transport.as_ref());
                match server.ok_or_else(crate::connection::incomplete)? {
                    Transport::Stdio(command) => {
                        let env = credentials.environment(connection, command).await?;
                        (&**command, env)
                    }
                    Transport::Http(http) => {
                        let key = credentials.key(connection).await?;
                        let session = Session::open((), reach(http, key.as_deref())?);
                        return timeout(OPEN_TIMEOUT, session).await?;
                    }
                }
            }
            Origin::Plugin { command, secrets } => {
                let env = crate::plugins::environment(credentials, command, secrets).await?;
                (command, env)
            }
        };
        // A program the host runs is spoken to over its standard streams.
        let session = Session::start((), crate::connection::program(command, env));
        timeout(OPEN_TIMEOUT, session).await?
    }
}

/// Every MCP server a run may be offered tools from: the enabled connections'
/// servers, then those of the enabled plugins. One that is switched off is not in
/// the list, so nothing checks that afterwards.
pub(crate) async fn servers(actor: &Actor) -> Result<Vec<Server>> {
    let mut found = Vec::new();
    for connection in store::list::<w::Connection>(&mut *actor.db.acquire().await?).await? {
        if connection.enabled
            && let Some(server) = Server::of_connection(connection)?
        {
            found.push(server);
        }
    }
    found.extend(actor.host.plugins.servers().await?);
    Ok(found)
}

/// A server reached over HTTP, every request with its headers and its key.
fn reach(
    http: &w::McpHttp,
    key: Option<&str>,
) -> Result<StreamableHttpClientTransport<reqwest::Client>> {
    let mut headers = HeaderMap::new();
    for (name, value) in &http.headers {
        headers.insert(HeaderName::from_bytes(name.as_bytes())?, value.parse()?);
    }
    if let Some(key) = key {
        let (name, value) = credential(http.auth_header.trim(), key.trim())?;
        headers.insert(name, value);
    }
    let client = crate::net::client_builder()
        .default_headers(headers)
        .build()?;
    let config = StreamableHttpClientTransportConfig::with_uri(http.url.clone());
    Ok(StreamableHttpClientTransport::with_client(client, config))
}

/// The header a server's key travels in: a bearer token in `Authorization`
/// unless the key names its own scheme, as `Basic …` does, or `header` its own
/// place.
fn credential(header: &str, key: &str) -> Result<(HeaderName, HeaderValue)> {
    let name = match header {
        "" => AUTHORIZATION,
        header => HeaderName::from_bytes(header.as_bytes())?,
    };
    let mut value = if name == AUTHORIZATION && !key.contains(char::is_whitespace) {
        HeaderValue::try_from(format!("Bearer {key}"))?
    } else {
        HeaderValue::from_str(key)?
    };
    value.set_sensitive(true);
    Ok((name, value))
}

/// Every tool an open server lists.
pub(crate) async fn list_tools(server: &Session) -> Result<Vec<rmcp::model::Tool>> {
    Ok(timeout(LIST_TIMEOUT, server.tools()).await??)
}

/// What the model is given of a call's result: the whole of it as JSON, with its
/// first picture beside it as every other tool returns one.
pub(crate) fn output(mut result: CallToolResult) -> Result<ToolOutput> {
    let mut frame = None;
    for block in &mut result.content {
        let ContentBlock::Image(image) = block else {
            continue;
        };
        let note = match picture(&image.data) {
            Ok(_) if frame.is_some() => "(only the first picture is shown)".to_owned(),
            Ok(picture) => {
                frame = Some(picture);
                "(the picture shown)".to_owned()
            }
            Err(error) => format!("(a picture left out: {error})"),
        };
        *block = ContentBlock::text(note);
    }
    Ok(ToolOutput {
        text: serde_json::to_string(&result)?,
        frame,
        failed: result.is_error == Some(true),
    })
}

fn picture(data: &str) -> Result<w::ScreenFrame> {
    let jpeg = ene_workspace::picture::shown(&STANDARD.decode(data)?)?;
    Ok(w::ScreenFrame::new(jpeg))
}

/// An open session, with the digest of what it was opened with.
pub(crate) struct Open {
    digest: String,
    session: Arc<Session>,
}

impl Running for Open {
    async fn stop(self) {
        self.session.stop().await;
    }
}

/// The session runs share with `server`, opened when none runs with exactly what it
/// does now.
pub(crate) async fn session(host: &Host, server: &Server) -> Result<Arc<Session>> {
    let expected = server.clone();
    // Servers are changed on the actor as well, so a change was either made before this
    // or stops the slot.
    let slot = host.call(async move |actor| {
        still_offered(actor, &expected).await?;
        Ok(actor.host.mcp.slot(&expected.receiver))
    });
    let slot = slot.await?;
    let mut running = slot.hold().await?;
    if let Some(open) = running.as_ref()
        && open.digest == server.digest
    {
        return Ok(open.session.clone());
    }
    let session = Arc::new(server.open(&host.credentials).await?);
    *running = Some(Open {
        digest: server.digest.clone(),
        session: session.clone(),
    });
    Ok(session)
}

/// Refuses a server that is no longer the one `expected` was read as: it is gone,
/// switched off, or runs with something else.
pub(crate) async fn still_offered(actor: &Actor, expected: &Server) -> Result<()> {
    let same =
        |server: &Server| server.receiver == expected.receiver && server.digest == expected.digest;
    if servers(actor).await?.iter().any(same) {
        Ok(())
    } else {
        Err(conflict("tool receiver changed"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{TestActor, mcp_http};
    use rmcp::{
        ErrorData, RoleServer, ServerHandler, ServiceExt as _,
        model::{ListToolsResult, PaginatedRequestParams},
        service::RequestContext,
    };

    /// A server that never says which tools it has.
    struct Silent;

    impl ServerHandler for Silent {
        async fn list_tools(
            &self,
            _: Option<PaginatedRequestParams>,
            _: RequestContext<RoleServer>,
        ) -> Result<ListToolsResult, ErrorData> {
            std::future::pending().await
        }
    }

    #[tokio::test(start_paused = true)]
    async fn tool_listing_times_out_after_ten_seconds() -> Result<()> {
        let (here, there) = tokio::io::duplex(4096);
        let (_server, session) = tokio::join!(Silent.serve(there), Session::open((), here));
        let session = session?;
        let start = tokio::time::Instant::now();
        let error = list_tools(&session).await.expect_err("nobody answered");
        assert!(error.is::<tokio::time::error::Elapsed>());
        assert_eq!(start.elapsed(), Duration::from_secs(10));
        Ok(())
    }

    /// A picture reaches the model as one, whichever tool returned it, and never
    /// as the text that carried it.
    #[test]
    fn a_result_keeps_its_first_picture_and_says_whether_it_failed() -> Result<()> {
        let png = {
            let mut file = std::io::Cursor::new(Vec::new());
            image::RgbImage::new(2, 3).write_to(&mut file, image::ImageFormat::Png)?;
            STANDARD.encode(file.into_inner())
        };
        let shown = output(CallToolResult::success(vec![
            ContentBlock::text("two pictures"),
            ContentBlock::image(png.clone(), "image/png"),
            ContentBlock::image(png.clone(), "image/png"),
            ContentBlock::image("no picture", "image/png"),
        ]))?;
        assert!(!shown.failed);
        let frame = shown.frame.expect("the first picture");
        assert!(frame.jpeg.starts_with(&[0xff, 0xd8]));
        assert!(shown.text.contains("two pictures"));
        assert!(!shown.text.contains(&png));
        assert!(shown.text.contains("(a picture left out: "));

        let refused = output(CallToolResult::error(vec![ContentBlock::text(
            "no such file",
        )]))?;
        assert!(refused.failed && refused.text.contains("no such file"));
        Ok(())
    }

    #[test]
    fn a_key_travels_in_the_header_and_scheme_it_was_saved_for() -> Result<()> {
        for (header, key, name, value) in [
            ("", "token-123", "authorization", "Bearer token-123"),
            (
                "Authorization",
                "token-123",
                "authorization",
                "Bearer token-123",
            ),
            // A key that names its scheme is already the whole value.
            ("", "Bearer token-123", "authorization", "Bearer token-123"),
            ("", "Basic abc", "authorization", "Basic abc"),
            ("X-Api-Key", "secret-value", "x-api-key", "secret-value"),
        ] {
            let (sent, credential) = credential(header, key)?;
            assert_eq!((sent.as_str(), credential.to_str()?), (name, value));
            assert!(credential.is_sensitive());
        }
        Ok(())
    }

    /// A connection's server is offered while it is switched on, with the tools the
    /// person names or, when none is, with all of them.
    #[tokio::test]
    async fn a_server_is_offered_with_the_tools_the_person_allows() -> Result<()> {
        let actor = &mut TestActor::new().await?;
        let mut revision = 0;
        // The list, the switch, and which of two tools a run may call.
        for (tools, enabled, permitted) in [
            (vec![], true, Some([true, true])),
            (vec!["read".to_owned()], true, Some([true, false])),
            (vec![], false, None),
        ] {
            let mut connection = mcp_http("files", "https://files.example/mcp");
            connection.enabled = enabled;
            connection.revision = revision;
            if let Some(w::connection::Target::Mcp(server)) = &mut connection.target {
                server.tools = tools;
            }
            revision = actor.put_connection(connection).await?.revision;
            let offered = servers(actor).await?;
            let server = offered.iter().find(|server| server.receiver == "mcp/files");
            assert_eq!(
                server.map(|server| ["read", "write"].map(|tool| server.permits(tool))),
                permitted
            );
        }
        Ok(())
    }
}
