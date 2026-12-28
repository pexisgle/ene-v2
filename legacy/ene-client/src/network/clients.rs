//! The services a connected host answers.

use connectrpc::client::{ClientConfig, HttpClient};
use ene_rpc as w;

/// The services of a connected host, for whoever asks it something.
#[derive(Clone)]
pub(crate) struct Clients {
    pub state: w::HostServiceClient<HttpClient>,
    pub chat: w::ChatServiceClient<HttpClient>,
    pub settings: w::SettingsServiceClient<HttpClient>,
    pub device: w::ClientServiceClient<HttpClient>,
    pub voice: w::VoiceServiceClient<HttpClient>,
    pub providers: w::ProviderServiceClient<HttpClient>,
}

impl Clients {
    pub(super) fn new(transport: HttpClient, config: ClientConfig) -> Self {
        // A character package carries its avatar.
        let packages = config
            .clone()
            .with_default_max_message_size(w::CharacterPackage::MAX_BYTES);
        Self {
            state: w::HostServiceClient::new(transport.clone(), packages),
            chat: w::ChatServiceClient::new(transport.clone(), config.clone()),
            settings: w::SettingsServiceClient::new(transport.clone(), config.clone()),
            device: w::ClientServiceClient::new(transport.clone(), config.clone()),
            voice: w::VoiceServiceClient::new(transport.clone(), config.clone()),
            providers: w::ProviderServiceClient::new(transport, config),
        }
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use anyhow::Result;
    use connectrpc::{Router, Server};
    use tokio_util::task::AbortOnDropHandle;

    /// A host that answers what `router` does, for as long as the second part
    /// is kept.
    pub(crate) async fn host(router: Router) -> Result<(Clients, AbortOnDropHandle<()>)> {
        let server = Server::bind("127.0.0.1:0")
            .await
            .map_err(anyhow::Error::from_boxed)?;
        let endpoint = format!("http://{}", server.local_addr()?);
        let served = AbortOnDropHandle::new(tokio::spawn(async move {
            server.serve(router).await.expect("the host serves");
        }));
        let config = ClientConfig::new(endpoint.parse()?);
        let clients = Clients::new(HttpClient::plaintext_http2_only(), config);
        Ok((clients, served))
    }
}
