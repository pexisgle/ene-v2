//! What a connection reaches, read from the oneof the contract keeps it in.
//!
//! The three targets share nothing but the connection they belong to, so every
//! caller asks for the one it handles instead of testing a kind.

use crate::{
    Command, Connection, McpServer, ModelProvider, PluginProvider,
    connection::{Credential, Target},
    mcp_server::Transport,
    model_provider::At,
};

impl Connection {
    /// The model provider it reaches, when it reaches one.
    pub fn model(&self) -> Option<&ModelProvider> {
        match self.target.as_ref()? {
            Target::Model(model) => Some(model),
            _ => None,
        }
    }

    /// The MCP server it reaches, when it reaches one.
    pub fn mcp(&self) -> Option<&McpServer> {
        match self.target.as_ref()? {
            Target::Mcp(server) => Some(server),
            _ => None,
        }
    }

    /// The ACP agent it runs as the work role's harness, when it runs one.
    pub fn agent(&self) -> Option<&Command> {
        match self.target.as_ref()? {
            Target::Agent(command) => Some(command),
            _ => None,
        }
    }

    /// The program it starts, when it starts one: an MCP server's or an agent's.
    pub fn command(&self) -> Option<&Command> {
        match self.target.as_ref()? {
            Target::Model(_) => None,
            Target::Mcp(server) => match server.transport.as_ref()? {
                Transport::Http(_) => None,
                Transport::Stdio(command) => Some(command),
            },
            Target::Agent(command) => Some(command),
        }
    }

    /// The environment variable its key is read from, when it names one.
    pub fn env(&self) -> Option<&str> {
        match self.credential.as_ref()? {
            Credential::Env(name) => Some(name),
            Credential::Keychain(_) => None,
        }
    }

    /// Whether the keychain keeps its key.
    pub fn in_keychain(&self) -> bool {
        matches!(self.credential.as_ref(), Some(Credential::Keychain(_)))
    }
}

impl ModelProvider {
    /// The address a person gave it, or nothing for one that is reached another
    /// way.
    pub fn endpoint(&self) -> &str {
        match &self.at {
            Some(At::Endpoint(url)) => url,
            Some(At::Plugin(_)) | None => "",
        }
    }

    /// The provider of a plugin it is, when it is one.
    pub fn plugin(&self) -> Option<&PluginProvider> {
        match self.at.as_ref()? {
            At::Plugin(plugin) => Some(plugin),
            At::Endpoint(_) => None,
        }
    }
}
