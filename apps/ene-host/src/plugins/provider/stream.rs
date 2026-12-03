//! The streaming half of a provider exchange.
//!
//! A streamed reply is forwarded chunk by chunk as it arrives, so the caller
//! decodes exactly the bytes the provider sent. The guards are the buffered
//! path's: one deadline, a byte ceiling, and a terminal chunk that must arrive
//! before the stream is allowed to end.

use super::{PluginProvider, ProviderServices, plugin_error, response_headers};
use crate::plugins::runtime::{instance::Instance, service::HttpBroker};
use anyhow::{Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use ene_plugin::{Event, Operation};
use http::{HeaderMap, StatusCode};
use rig_core::http_client::{BoxedStream, Bytes, Request};
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

impl PluginProvider {
    pub(super) async fn exchange_streaming(
        &self,
        request: Request<Bytes>,
    ) -> Result<(StatusCode, HeaderMap, BoxedStream)> {
        let http_request = self.build_http_request(request, true)?;
        let cancel = CancellationToken::new();
        let mut instance = Instance::load(
            self.package.clone(),
            self.connection.entrypoint.clone(),
            &cancel,
        )
        .await?;
        let services = ProviderServices {
            provider: self.clone(),
            broker: HttpBroker::with_lifetime(Arc::new(self.clone()), None, cancel.child_token())?,
        };
        let (sender, mut receiver) = mpsc::channel(32);
        let task_cancel = cancel.clone();
        let task = tokio::spawn(async move {
            instance
                .invoke(
                    Operation::GenerateHttp {
                        request: http_request,
                    },
                    Arc::new(services),
                    sender,
                    &task_cancel,
                )
                .await
                .map(|_| ())
        });
        let first = match receiver.recv().await {
            Some(Event::Http { chunk }) => chunk,
            Some(_) => {
                cancel.cancel();
                anyhow::bail!("invalid plugin response");
            }
            None => {
                let _finished = task.await;
                anyhow::bail!("missing plugin status");
            }
        };
        let status = StatusCode::from_u16(first.status)?;
        let headers = response_headers(first.headers)?;
        let first_bytes = Bytes::from(STANDARD.decode(first.data_base64)?);
        ensure!(
            first_bytes.len() <= 16 * 1024 * 1024,
            "plugin response too large"
        );
        let mut task = Some(task);
        let mut finished = first.done;
        let mut total = 0usize;
        // The generator owns the invocation: dropping the stream drops the join
        // handle and the guard, which revokes the exchange.
        let stream = async_stream::try_stream! {
            let _cancel_guard = cancel.drop_guard();
            if !first_bytes.is_empty() {
                total += first_bytes.len();
                yield first_bytes;
            }
            loop {
                match receiver.recv().await {
                    Some(Event::Http { chunk }) => {
                        if finished {
                            Err(plugin_error())?;
                        }
                        let decoded =
                            STANDARD.decode(chunk.data_base64).map_err(|_| plugin_error())?;
                        total = total.saturating_add(decoded.len());
                        if total > 16 * 1024 * 1024 {
                            Err(plugin_error())?;
                        }
                        finished = chunk.done;
                        if !decoded.is_empty() {
                            yield Bytes::from(decoded);
                        }
                    }
                    Some(_) => Err(plugin_error())?,
                    None => {
                        if let Some(task) = task.take() {
                            let ok = matches!(task.await, Ok(Ok(())));
                            if !ok || !finished {
                                Err(plugin_error())?;
                            }
                        }
                        break;
                    }
                }
            }
        };
        Ok((status, headers, Box::pin(stream) as BoxedStream))
    }
}
