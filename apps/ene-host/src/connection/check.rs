//! What a connection may hold, checked before it is saved.

use super::incomplete;
use crate::{
    error::{Reason, reject, unfit},
    model::adapters::{Adapter, COMPATIBLE, LOCAL},
};
use anyhow::{Result, ensure};
use ene_rpc::{
    self as w, Connection, connection::Target, mcp_server::Transport, model_provider::At,
};
use reqwest::header::{HeaderName, HeaderValue};

/// The most characters a key, a header or a variable may hold.
const VALUE: usize = 4096;
/// The most custom HTTP headers a connection may carry.
const HEADERS: usize = 32;
/// The most environment variables a command may be given.
const VARIABLES: usize = 64;
/// The most tools a server's list may name, and the longest name one may have.
const TOOLS: usize = 256;
const TOOL_NAME: usize = 256;

/// Checks everything a connection says but the settings its service declares,
/// filling in the adapter a URL alone decides.
pub(crate) fn check(connection: &mut Connection) -> Result<()> {
    match connection.target.as_mut().ok_or_else(incomplete)? {
        Target::Model(provider) => check_provider(provider),
        Target::Mcp(server) => check_server(server),
        Target::Agent(command) => check_command(command),
    }
}

/// Refuses a key the connection has nowhere to keep, before the keychain is
/// touched: one read from the host's environment takes none, and a program is
/// handed its key in the variable it names.
pub(super) fn check_secret(connection: &Connection, secret: &str) -> Result<()> {
    let refused = connection.env().is_some()
        || connection
            .command()
            .is_some_and(|command| command.secret_env_var.trim().is_empty());
    ensure!(
        secret.len() <= VALUE && !refused,
        unfit("this provider does not accept a keychain credential")
    );
    Ok(())
}

/// The address a model provider or an MCP server is reached at.
pub(crate) fn check_endpoint(endpoint: &str) -> Result<url::Url> {
    ene_core::net::service_url(endpoint).ok_or_else(|| reject(Reason::InvalidEndpoint))
}

fn check_provider(provider: &mut w::ModelProvider) -> Result<()> {
    // A model server with an address and no service picked is the compatible
    // one: the client sends it empty rather than guessing.
    if provider.adapter.is_empty() && !provider.endpoint().is_empty() {
        provider.adapter = COMPATIBLE.name.into();
    }
    let adapter = Adapter::parse(&provider.adapter).ok_or_else(incomplete)?;
    // The host's own runtime is reached on the port it starts, and every other
    // service somewhere.
    ensure!(
        provider.at.is_none() == (adapter == LOCAL),
        reject(Reason::IncompleteConnection)
    );
    match &provider.at {
        Some(At::Endpoint(url)) => drop(check_endpoint(url)?),
        Some(At::Plugin(plugin)) => ensure!(
            !plugin.plugin_id.is_empty() && !plugin.provider.is_empty(),
            reject(Reason::IncompleteConnection)
        ),
        None => {}
    }
    Ok(())
}

fn check_server(server: &w::McpServer) -> Result<()> {
    match server.transport.as_ref().ok_or_else(incomplete)? {
        Transport::Stdio(command) => check_command(command)?,
        Transport::Http(http) => {
            check_endpoint(&http.url)?;
            check_headers(http)?;
            let auth = http.auth_header.trim();
            ensure!(
                auth.is_empty() || valid_header_name(auth),
                unfit("invalid authentication header name")
            );
        }
    }
    let named = |name: &String| !name.trim().is_empty() && name.len() <= TOOL_NAME;
    ensure!(
        server.tools.len() <= TOOLS && server.tools.iter().all(named),
        unfit("invalid list of MCP tools")
    );
    Ok(())
}

/// A program the host starts, where it runs, what it is started with, and the
/// variable its key is handed over in.
fn check_command(command: &w::Command) -> Result<()> {
    if command.program.trim().is_empty() {
        return Err(incomplete());
    }
    ensure!(
        command.cwd.len() <= 1024 && !command.cwd.contains(char::is_control),
        unfit("invalid working directory")
    );
    ensure!(
        command.env.len() <= VARIABLES,
        unfit("too many environment variables")
    );
    for (name, value) in &command.env {
        ensure!(
            valid_variable(name) && value.len() <= VALUE && !value.contains('\0'),
            unfit("invalid environment variable")
        );
    }
    let secret = command.secret_env_var.trim();
    ensure!(
        secret.is_empty() || valid_variable(secret),
        unfit("invalid secret environment variable name")
    );
    Ok(())
}

fn check_headers(http: &w::McpHttp) -> Result<()> {
    ensure!(
        http.headers.len() <= HEADERS,
        unfit("too many custom HTTP headers")
    );
    for (name, value) in &http.headers {
        ensure!(
            valid_header_name(name) && value.len() <= VALUE && HeaderValue::from_str(value).is_ok(),
            unfit("invalid custom HTTP header")
        );
    }
    Ok(())
}

/// Whether a request may carry a custom header of this name: the ones that frame
/// the request are not for a connection to set.
fn valid_header_name(name: &str) -> bool {
    HeaderName::from_bytes(name.as_bytes()).is_ok_and(|name| {
        !matches!(
            name.as_str(),
            "host" | "content-length" | "transfer-encoding" | "proxy-authorization"
        )
    })
}

/// Whether `name` is a variable a program may be started with.
fn valid_variable(name: &str) -> bool {
    (1..=128).contains(&name.len())
        && !name.starts_with(|first: char| first.is_ascii_digit())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{agent, connection_to, mcp_http, plugin_provider, provider};

    /// Whether the host takes `connection`.
    fn accepted(mut connection: Connection) -> bool {
        check(&mut connection).is_ok()
    }

    #[test]
    fn a_connection_that_reaches_nothing_is_incomplete() {
        let unreached = [None, Some(w::McpServer::default().into())];
        for target in unreached {
            let refused = check(&mut Connection {
                target,
                ..Default::default()
            });
            let reason = refused.map_err(|error| w::error_reason(&crate::error::rpc(error)));
            assert_eq!(reason, Err(Reason::IncompleteConnection));
        }
    }

    /// A model provider needs an adapter the host speaks, a package when it is
    /// a plugin's, and no address of its own for the host's own runtime.
    #[test]
    fn a_model_provider_needs_an_adapter_the_host_speaks() {
        let harbor = "https://harbor.example/v1";
        for (provider, taken) in [
            (provider("anthropic", harbor), true),
            (provider("nope", harbor), false),
            (provider("openai-compatible", "harbor.example"), false),
            (provider("local", "http://127.0.0.1:8000/v1"), false),
            (plugin_provider("voicevox", "acme", "tts"), true),
            (plugin_provider("voicevox", "", "tts"), false),
            (plugin_provider("voicevox", "acme", ""), false),
        ] {
            let connection = connection_to("fixture", provider);
            assert_eq!(accepted(connection.clone()), taken, "{connection:?}");
        }
        assert!(accepted(crate::local::connection()));
        // An address and no service is the compatible one.
        let mut filled = connection_to("fixture", provider("", harbor));
        assert!(check(&mut filled).is_ok());
        let adapter = filled.model().map(|model| model.adapter.as_str());
        assert_eq!(adapter, Some("openai-compatible"));
    }

    /// Headers are names and values a request may carry, and not too many.
    #[test]
    fn headers_are_names_and_values_a_request_may_carry() {
        let refused = |names: Vec<String>| {
            let value = |name| (name, "value".to_owned());
            let http = w::McpHttp {
                headers: names.into_iter().map(value).collect(),
                ..Default::default()
            };
            check_headers(&http).is_err()
        };
        let many = |count: usize| (0..count).map(|index| format!("x-{index}")).collect();
        assert!(!refused(many(HEADERS)));
        assert!(refused(many(HEADERS + 1)));
        assert!(refused(vec!["host".into()]));
    }

    /// An MCP server is reached somewhere, and offers the tools it may offer.
    #[test]
    fn an_mcp_server_offers_what_it_may() {
        let offering = |url: &str, tools: Vec<&str>| {
            let mut connection = mcp_http("files", url);
            if let Some(Target::Mcp(server)) = connection.target.as_mut() {
                server.tools = tools.into_iter().map(Into::into).collect();
            }
            accepted(connection)
        };
        let url = "https://files.example/mcp";
        assert!(offering(url, vec!["read"; TOOLS]));
        assert!(!offering(url, vec!["read"; TOOLS + 1]));
        assert!(!offering(url, vec![""]));
        assert!(!offering("files.example", vec!["read"]));
    }

    /// A command is a program, and what it is started with.
    #[test]
    fn a_command_is_a_program_and_what_it_is_started_with() {
        assert!(accepted(agent("files", "files", &[])));
        assert!(!accepted(agent("files", "", &[])));
        let started = |change: fn(&mut w::Command)| {
            let mut connection = agent("files", "files", &[]);
            if let Some(Target::Agent(command)) = connection.target.as_mut() {
                change(command);
            }
            accepted(connection)
        };
        assert!(!started(|command| command.cwd = "c".repeat(1025)));
        assert!(!started(|command| command.secret_env_var = "1BAD".into()));
        assert!(!started(|command| {
            command.env.insert("1BAD".into(), "value".into());
        }));
        assert!(!started(|command| {
            let named = |index| (format!("V{index}"), "value".to_owned());
            command.env = (0..=VARIABLES).map(named).collect();
        }));
    }
}
