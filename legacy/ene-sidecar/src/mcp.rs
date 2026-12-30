//! A session with an MCP server, which everyone who calls the server shares.

use crate::process;
use anyhow::Result;
use rmcp::{
    ClientHandler, RoleClient, ServiceError, ServiceExt as _,
    model::{CallToolRequestParams, CallToolResult, Tool},
    service::RunningService,
    transport::{IntoTransport, TokioChildProcess},
};
use std::process::Stdio;
use tokio::{process::Command, sync::RwLock};
use tokio_util::sync::CancellationToken;

/// An open session, whose server is told to leave when the last holder drops it.
#[derive(Debug)]
pub struct Session<H: ClientHandler = ()> {
    /// Read by every call for as long as it runs. `None` once it was stopped.
    service: RwLock<Option<RunningService<RoleClient, H>>>,
    /// Ends the session, and with it every call that reads the service.
    end: CancellationToken,
}

impl<H: ClientHandler> Session<H> {
    /// Opens a session with the server that `transport` reaches.
    pub async fn open<T, E, A>(handler: H, transport: T) -> Result<Self>
    where
        T: IntoTransport<RoleClient, E, A>,
        E: std::error::Error + Send + Sync + 'static,
    {
        let end = CancellationToken::new();
        let service = handler.serve_with_ct(transport, end.clone()).await?;
        Ok(Self {
            service: RwLock::new(Some(service)),
            end,
        })
    }

    /// Starts `program` and opens a session with it over its standard streams.
    pub async fn start(handler: H, program: Command) -> Result<Self> {
        let (transport, _) = TokioChildProcess::builder(process::contained(program))
            .stderr(Stdio::null())
            .spawn()?;
        Self::open(handler, transport).await
    }

    /// Whether the server is still there to be called.
    pub fn running(&self) -> bool {
        // Only a stop takes the service for itself.
        let service = self.service.try_read();
        service.is_ok_and(|service| {
            let service = service.as_ref();
            service.is_some_and(|service| !service.is_transport_closed())
        })
    }

    /// Every tool the server lists.
    pub async fn tools(&self) -> Result<Vec<Tool>, ServiceError> {
        match &*self.service.read().await {
            Some(service) => service.list_all_tools().await,
            None => Err(ServiceError::TransportClosed),
        }
    }

    /// Calls a tool. The server hears of it when nobody waits for the answer any
    /// more.
    pub async fn call(&self, call: CallToolRequestParams) -> Result<CallToolResult, ServiceError> {
        match &*self.service.read().await {
            Some(service) => service.call_tool(call).await,
            None => Err(ServiceError::TransportClosed),
        }
    }

    /// Ends the session for everyone who holds it, and waits until a program it
    /// started is gone, and with it its hold on its files.
    pub async fn stop(&self) {
        self.end.cancel();
        if let Some(mut service) = self.service.write().await.take() {
            let _ended = service.close().await;
        }
    }
}
