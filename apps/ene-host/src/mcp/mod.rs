use crate::process::Child;
use crate::{
    error::invalid,
    model::{Models, check_endpoint},
    store,
};
use anyhow::{Result, ensure};
use ene_rpc::{Connection, ProviderKind};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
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

type PoolEntries = HashMap<String, (i64, Arc<Mcp>)>;

#[derive(Clone, Default)]
pub(crate) struct Pool {
    entries: Arc<Mutex<PoolEntries>>,
}

impl Pool {
    pub(crate) async fn get_or_open(
        &self,
        connection: Connection,
        models: &Models,
        lifetime: &CancellationToken,
    ) -> Result<Arc<Mcp>> {
        {
            let guard = self.entries.lock().await;
            if let Some((revision, peer)) = guard.get(&connection.id)
                && *revision == connection.revision
            {
                return Ok(peer.clone());
            }
        }
        let opened = Arc::new(Mcp::open(connection.clone(), models, lifetime).await?);
        let mut guard = self.entries.lock().await;
        guard.insert(connection.id, (connection.revision, opened.clone()));
        Ok(opened)
    }

    pub(crate) async fn evict(&self, id: &str) {
        self.entries.lock().await.remove(id);
    }

    pub(crate) async fn clear(&self) {
        self.entries.lock().await.clear();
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
        let (service, child) = tokio::time::timeout(Duration::from_secs(20), async {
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
                    let (child, input, output) = crate::process::spawn_with(
                        &connection.command,
                        &connection.args,
                        cwd,
                        &extra_env,
                    )?;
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
                        let auth_header = connection.auth_header.trim();
                        if !auth_header.is_empty()
                            && !auth_header.eq_ignore_ascii_case("authorization")
                        {
                            let mut value = HeaderValue::from_str(&secret)?;
                            value.set_sensitive(true);
                            default_headers
                                .insert(HeaderName::from_bytes(auth_header.as_bytes())?, value);
                        } else {
                            config = config.auth_header(secret);
                        }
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

    pub(crate) fn receiver_revision(&self, tool: &rmcp::model::Tool) -> Result<String> {
        store::fingerprint(&(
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
}
