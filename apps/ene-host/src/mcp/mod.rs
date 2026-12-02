use crate::process::Child;
use crate::{
    error::invalid,
    model::{Models, check_endpoint},
    store,
};
use anyhow::{Result, ensure};
use ene_rpc::{Connection, ProviderKind};
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderName, HeaderValue};
use rmcp::{
    RoleClient, ServiceExt as _,
    service::RunningService,
    transport::{
        StreamableHttpClientTransport, async_rw::AsyncRwTransport,
        streamable_http_client::StreamableHttpClientTransportConfig,
    },
};
use std::{collections::HashMap, path::Path, sync::Arc, time::Duration};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

mod npx;

pub(crate) fn permits(connection: &Connection, name: &str) -> bool {
    connection
        .mcp_tools
        .as_option()
        .is_some_and(|scope| scope.all || scope.names.iter().any(|allowed| allowed == name))
}

pub(crate) fn validate_scope(connection: &Connection) -> Result<()> {
    if let Some(scope) = connection.mcp_tools.as_option() {
        ensure!(
            !scope.all || scope.names.is_empty(),
            "a tool scope must select all or list tools"
        );
        ensure!(
            scope.names.len() <= 256
                && scope
                    .names
                    .iter()
                    .all(|name| !name.trim().is_empty() && name.len() <= 256),
            "invalid MCP tool names"
        );
    }
    Ok(())
}

fn valid_env_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.as_bytes()[0].is_ascii_digit()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn valid_custom_header(name: &str) -> bool {
    let Ok(parsed) = HeaderName::from_bytes(name.as_bytes()) else {
        return false;
    };
    !matches!(
        parsed.as_str(),
        "host" | "content-length" | "transfer-encoding" | "proxy-authorization"
    )
}

pub(crate) fn validate_fields(connection: &Connection) -> Result<()> {
    if connection.cwd.len() > 1024
        || connection.cwd.contains('\0')
        || connection.cwd.contains('\n')
        || connection.cwd.contains('\r')
    {
        return Err(invalid("invalid working directory"));
    }
    if connection.env.len() > 64 {
        return Err(invalid("too many environment variables"));
    }
    for (key, value) in &connection.env {
        if !valid_env_name(key) || value.len() > 4096 || value.contains('\0') {
            return Err(invalid("invalid environment variable"));
        }
    }
    let secret_var = connection.secret_env_var.trim();
    if !secret_var.is_empty() && !valid_env_name(secret_var) {
        return Err(invalid("invalid secret environment variable name"));
    }
    if connection.headers.len() > 32 {
        return Err(invalid("too many custom HTTP headers"));
    }
    for (key, value) in &connection.headers {
        if !valid_custom_header(key) || value.len() > 4096 || HeaderValue::from_str(value).is_err()
        {
            return Err(invalid("invalid custom HTTP header"));
        }
    }
    let auth_header = connection.auth_header.trim();
    if !auth_header.is_empty() && !valid_custom_header(auth_header) {
        return Err(invalid("invalid authentication header name"));
    }
    Ok(())
}

/// A stored MCP credential reaches the transport in one of two shapes. rmcp's
/// `auth_header` adds the `Bearer ` prefix itself, while `Basic`/`Token`
/// credentials are already a complete header value and must not be prefixed.
enum Authorization<'a> {
    /// The raw token, which `config.auth_header` sends as `Bearer <token>`.
    Bearer(&'a str),
    /// A complete header value, e.g. `Basic abc`.
    Verbatim(&'a str),
}

fn authorization(secret: &str) -> Authorization<'_> {
    let secret = secret.trim();
    if let Some(prefix) = secret.get(..7)
        && prefix.eq_ignore_ascii_case("bearer ")
        && let Some(token) = secret.get(7..).map(str::trim)
        && !token.is_empty()
    {
        return Authorization::Bearer(token);
    }
    if secret.contains(char::is_whitespace) {
        return Authorization::Verbatim(secret);
    }
    Authorization::Bearer(secret)
}

fn sensitive(value: &str) -> Result<HeaderValue> {
    let mut value = HeaderValue::from_str(value)?;
    value.set_sensitive(true);
    Ok(value)
}

/// Applies the connection's `auth_header` and stored `secret`. An empty or
/// `Authorization` header name uses the bearer-token path; any other name is
/// inserted verbatim, which also keeps `Basic` and `Token` credentials intact.
fn apply_auth(
    config: StreamableHttpClientTransportConfig,
    auth_header: &str,
    secret: &str,
    headers: &mut HeaderMap,
) -> Result<StreamableHttpClientTransportConfig> {
    if secret.trim().is_empty() {
        return Ok(config);
    }
    if auth_header.is_empty() || auth_header.eq_ignore_ascii_case("authorization") {
        return Ok(match authorization(secret) {
            Authorization::Bearer(token) => config.auth_header(token),
            Authorization::Verbatim(value) => {
                headers.insert(AUTHORIZATION, sensitive(value)?);
                config
            }
        });
    }
    headers.insert(
        HeaderName::from_bytes(auth_header.as_bytes())?,
        sensitive(secret.trim())?,
    );
    Ok(config)
}

type PoolGates = HashMap<String, Arc<Mutex<()>>>;

#[derive(Default)]
struct Sessions {
    peers: HashMap<String, (i64, Arc<Mcp>)>,
    /// Bumped whenever a connection's session is dropped. Opening a server takes
    /// seconds, so a session that finished starting after its connection was
    /// evicted must be closed instead of cached.
    drops: HashMap<String, u64>,
}

#[derive(Clone, Default)]
pub(crate) struct Pool {
    sessions: Arc<Mutex<Sessions>>,
    /// One gate per connection, so opening the same connection twice in
    /// parallel starts one server instead of two.
    gates: Arc<Mutex<PoolGates>>,
}

impl Pool {
    /// The cached peer for exactly this revision: a re-created connection must
    /// never keep talking to the previous server.
    async fn cached(&self, id: &str, revision: i64) -> Option<Arc<Mcp>> {
        match self.sessions.lock().await.peers.get(id) {
            Some((cached, peer)) if *cached == revision => Some(peer.clone()),
            _ => None,
        }
    }

    /// How many times this connection's session has been dropped so far.
    async fn drops(&self, id: &str) -> u64 {
        self.sessions
            .lock()
            .await
            .drops
            .get(id)
            .copied()
            .unwrap_or_default()
    }

    async fn gate(&self, id: &str) -> Arc<Mutex<()>> {
        self.gates
            .lock()
            .await
            .entry(id.to_owned())
            .or_default()
            .clone()
    }

    pub(crate) async fn get_or_open(
        &self,
        connection: Connection,
        models: &Models,
        lifetime: &CancellationToken,
    ) -> Result<Arc<Mcp>> {
        if let Some(peer) = self.cached(&connection.id, connection.revision).await {
            return Ok(peer);
        }
        let gate = self.gate(&connection.id).await;
        let _opening = gate.lock().await;
        // A peer may have been opened while this caller waited for the gate.
        if let Some(peer) = self.cached(&connection.id, connection.revision).await {
            return Ok(peer);
        }
        let drops = self.drops(&connection.id).await;
        let opened = Arc::new(Mcp::open(connection.clone(), models, lifetime).await?);
        let mut sessions = self.sessions.lock().await;
        let removed = sessions
            .drops
            .get(&connection.id)
            .copied()
            .unwrap_or_default()
            != drops;
        let replaced = if removed {
            None
        } else {
            sessions
                .peers
                .insert(connection.id.clone(), (connection.revision, opened.clone()))
        };
        drop(sessions);
        if removed {
            anyhow::bail!("the connection was removed while its MCP server started");
        }
        if replaced.is_some() {
            tracing::debug!(connection = %connection.id, "replaced a previous MCP session");
        }
        Ok(opened)
    }

    pub(crate) async fn evict(&self, id: &str) {
        self.drop_session(id).await;
    }

    pub(crate) async fn clear(&self) {
        let ids: Vec<String> = self.sessions.lock().await.peers.keys().cloned().collect();
        for id in ids {
            self.drop_session(&id).await;
        }
    }

    /// Drops the cached peer and records the drop, so an open that started
    /// before it is not cached afterwards.
    async fn drop_session(&self, id: &str) {
        let mut sessions = self.sessions.lock().await;
        *sessions.drops.entry(id.to_owned()).or_default() += 1;
        let _previous = sessions.peers.remove(id);
    }
}

pub(crate) struct Mcp {
    pub connection: Connection,
    pub service: RunningService<RoleClient, ()>,
    _child: Option<Child>,
}

impl Mcp {
    pub(crate) async fn open(
        connection: Connection,
        models: &Models,
        cancel: &CancellationToken,
    ) -> Result<Self> {
        ensure!(connection.enabled, "MCP connection disabled");
        validate_fields(&connection)?;
        let seconds = if npx::is_npx_command(&connection.command) {
            60
        } else {
            20
        };
        let (service, child) = tokio::time::timeout(Duration::from_secs(seconds), async {
            match connection.kind.as_known() {
                Some(ProviderKind::McpStdio) => {
                    let mut extra_env: Vec<(String, String)> = connection
                        .env
                        .iter()
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect();
                    let secret_var = connection.secret_env_var.trim();
                    if !secret_var.is_empty()
                        && let Some(secret) = models.credential(&connection).await?
                    {
                        extra_env.retain(|(k, _)| k != secret_var);
                        extra_env.push((secret_var.to_owned(), secret));
                    }
                    let cwd = (!connection.cwd.trim().is_empty())
                        .then(|| Path::new(connection.cwd.trim()));
                    let (program, args) =
                        npx::launch(&connection.command, &connection.args, &extra_env).await?;
                    let (child, input, output) =
                        crate::process::spawn_with(&program, &args, cwd, &extra_env)?;
                    let service =
                        ().serve_with_ct(
                            AsyncRwTransport::new(output, input),
                            cancel.child_token(),
                        )
                        .await?;
                    Ok((service, Some(child)))
                }
                Some(ProviderKind::McpHttp) => {
                    check_endpoint(&connection.endpoint)?;
                    let credential = models.credential(&connection).await?;
                    let mut default_headers = HeaderMap::new();
                    for (name, value) in &connection.headers {
                        default_headers.insert(
                            HeaderName::from_bytes(name.as_bytes())?,
                            HeaderValue::from_str(value)?,
                        );
                    }
                    let mut config =
                        StreamableHttpClientTransportConfig::with_uri(connection.endpoint.as_str());
                    if let Some(secret) = credential {
                        config = apply_auth(
                            config,
                            connection.auth_header.trim(),
                            &secret,
                            &mut default_headers,
                        )?;
                    }
                    let http = reqwest::Client::builder()
                        .redirect(reqwest::redirect::Policy::none())
                        .no_proxy()
                        .default_headers(default_headers)
                        .timeout(Duration::from_secs(60))
                        .build()?;
                    let transport = StreamableHttpClientTransport::with_client(http, config);
                    Ok((
                        ().serve_with_ct(transport, cancel.child_token()).await?,
                        None,
                    ))
                }
                _ => anyhow::bail!("connection is not an MCP server"),
            }
        })
        .await??;
        Ok(Self {
            connection,
            service,
            _child: child,
        })
    }

    pub(crate) async fn list_tools(&self) -> Result<Vec<rmcp::model::Tool>> {
        Ok(tokio::time::timeout(Duration::from_secs(10), self.service.list_all_tools()).await??)
    }

    pub(crate) fn receiver_revision(&self, tool: &rmcp::model::Tool) -> Result<String> {
        store::fingerprint(&(
            "mcp-connection-revision",
            crate::model::receiver(&self.connection)?,
            &self.connection.id,
            self.connection.revision,
            tool.name.as_ref(),
            &tool.input_schema,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn tool_listing_times_out_after_ten_seconds() -> Result<()> {
        let (client, _silent_peer) = tokio::io::duplex(4096);
        let peer = Mcp {
            connection: Connection::default(),
            service: rmcp::service::serve_directly((), client, None),
            _child: None,
        };
        let start = tokio::time::Instant::now();
        let error = tokio::time::timeout(Duration::from_secs(11), peer.list_tools())
            .await?
            .expect_err("the peer did not answer");
        assert!(error.is::<tokio::time::error::Elapsed>());
        assert_eq!(start.elapsed(), Duration::from_secs(10));
        Ok(())
    }

    #[test]
    fn only_explicitly_selected_mcp_tools_are_exposed() {
        let mut connection = Connection::default();
        assert!(!permits(&connection, "read"));
        connection.mcp_tools = Some(ene_rpc::McpToolScope {
            names: vec!["read".into()],
            ..Default::default()
        })
        .into();
        assert!(validate_scope(&connection).is_ok());
        assert!(permits(&connection, "read"));
        assert!(!permits(&connection, "write"));
        let mut scope = connection.mcp_tools.as_option().expect("scope").clone();
        scope.all = true;
        connection.mcp_tools = Some(scope.clone()).into();
        assert!(validate_scope(&connection).is_err());
        scope.names.clear();
        connection.mcp_tools = Some(scope).into();
        assert!(validate_scope(&connection).is_ok());
        assert!(permits(&connection, "write"));
    }

    fn config() -> StreamableHttpClientTransportConfig {
        StreamableHttpClientTransportConfig::with_uri("https://mcp.example/mcp")
    }

    /// The header the transport ends up sending: rmcp prefixes `auth_header`
    /// with `Bearer `, and a custom header value is sent as stored.
    fn sent(auth_header: &str, secret: &str) -> Result<(Option<String>, HeaderMap)> {
        let mut headers = HeaderMap::new();
        let config = apply_auth(config(), auth_header, secret, &mut headers)?;
        let authorization = config
            .auth_header
            .as_deref()
            .map(|token| format!("Bearer {token}"));
        Ok((authorization, headers))
    }

    fn header(headers: &HeaderMap, name: &str) -> Option<String> {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
    }

    #[test]
    fn a_raw_token_is_sent_as_a_single_bearer_header() -> Result<()> {
        let (authorization, headers) = sent("", "token-123")?;
        assert_eq!(authorization.as_deref(), Some("Bearer token-123"));
        assert!(headers.is_empty());
        let (authorization, _) = sent("Authorization", " token-123 ")?;
        assert_eq!(authorization.as_deref(), Some("Bearer token-123"));
        Ok(())
    }

    #[test]
    fn an_existing_bearer_prefix_is_not_duplicated() -> Result<()> {
        for secret in ["Bearer token-123", "bearer token-123", "BEARER token-123"] {
            let (authorization, _) = sent("", secret)?;
            assert_eq!(
                authorization.as_deref(),
                Some("Bearer token-123"),
                "{secret}"
            );
        }
        Ok(())
    }

    #[test]
    fn a_prefixed_credential_is_sent_verbatim_under_authorization() -> Result<()> {
        for secret in ["Basic abc", "Token xyz"] {
            let (authorization, headers) = sent("authorization", secret)?;
            assert!(authorization.is_none(), "{secret}");
            assert_eq!(header(&headers, "authorization").as_deref(), Some(secret));
        }
        Ok(())
    }

    #[test]
    fn a_custom_auth_header_carries_the_secret_as_stored() -> Result<()> {
        let (authorization, headers) = sent("X-Api-Key", "secret-value")?;
        assert!(authorization.is_none());
        assert_eq!(
            header(&headers, "x-api-key").as_deref(),
            Some("secret-value")
        );
        assert!(header(&headers, "authorization").is_none());
        Ok(())
    }

    #[test]
    fn an_empty_secret_leaves_the_headers_untouched() -> Result<()> {
        let (authorization, headers) = sent("Authorization", "   ")?;
        assert!(authorization.is_none());
        assert!(headers.is_empty());
        Ok(())
    }
}
