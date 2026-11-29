//! The streaming half of a provider exchange.
//!
//! A streamed reply is forwarded chunk by chunk as it arrives, so the caller
//! decodes exactly the bytes the provider sent. The guards are the buffered
//! path's: one deadline, a byte ceiling, and a terminal chunk that must arrive
//! before the stream is allowed to end.

use super::{PluginProvider, ProviderServices, plugin_error, response_headers};
use crate::plugin_runtime::{instance::Instance, service::HttpBroker};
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
            broker: HttpBroker::with_lifetime(self.grant.clone(), None, cancel.child_token())?,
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
        struct StreamState {
            pending: Option<Bytes>,
            receiver: mpsc::Receiver<Event>,
            task: Option<tokio::task::JoinHandle<Result<()>>>,
            _cancel_guard: tokio_util::sync::DropGuard,
            finished: bool,
            total: usize,
            errored: bool,
        }
        let state = StreamState {
            pending: (!first_bytes.is_empty()).then_some(first_bytes),
            receiver,
            task: Some(task),
            _cancel_guard: cancel.drop_guard(),
            finished: first.done,
            total: 0,
            errored: false,
        };
        let stream = futures_util::stream::unfold(state, |mut state| async move {
            if state.errored {
                return None;
            }
            if let Some(bytes) = state.pending.take() {
                state.total += bytes.len();
                return Some((Ok(bytes), state));
            }
            loop {
                match state.receiver.recv().await {
                    Some(Event::Http { chunk }) => {
                        if state.finished {
                            state.errored = true;
                            return Some((Err(plugin_error()), state));
                        }
                        let Ok(decoded) = STANDARD.decode(chunk.data_base64) else {
                            state.errored = true;
                            return Some((Err(plugin_error()), state));
                        };
                        state.total = state.total.saturating_add(decoded.len());
                        if state.total > 16 * 1024 * 1024 {
                            state.errored = true;
                            return Some((Err(plugin_error()), state));
                        }
                        state.finished = chunk.done;
                        if !decoded.is_empty() {
                            return Some((Ok(Bytes::from(decoded)), state));
                        }
                    }
                    Some(_) => {
                        state.errored = true;
                        return Some((Err(plugin_error()), state));
                    }
                    None => {
                        if let Some(task) = state.task.take() {
                            let ok = matches!(task.await, Ok(Ok(())));
                            if !ok || !state.finished {
                                state.errored = true;
                                return Some((Err(plugin_error()), state));
                            }
                        }
                        return None;
                    }
                }
            }
        });
        Ok((status, headers, Box::pin(stream) as BoxedStream))
    }
}
