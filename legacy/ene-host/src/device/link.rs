//! The one connection of a device: what it says goes to the actor, what the host
//! has for it goes back, and silence ends it.

use super::{disconnect, receive};
use crate::actor::Host;
use anyhow::Result;
use ene_rpc::{self as w, host_message::Payload};
use futures_util::{Stream, StreamExt as _};
use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};
use tokio::{sync::mpsc, time::Instant};

/// How a connection proves that both of its ends are still there.
#[derive(Clone, Copy)]
pub(crate) struct Heartbeat {
    /// How often the host says something.
    pub ping: Duration,
    /// How long the device may say nothing.
    pub silence: Duration,
}

impl Default for Heartbeat {
    fn default() -> Self {
        Self {
            ping: w::device::PING,
            silence: w::device::SILENCE,
        }
    }
}

/// Serves one connection until the device goes silent, its messages end, or the
/// host stops.
pub(crate) fn serve(
    host: Host,
    messages: impl Stream<Item = Result<w::DeviceMessage>> + Send + 'static,
    beat: Heartbeat,
) -> impl Stream<Item = w::HostMessage> + Send {
    async_stream::stream! {
        let mut messages = std::pin::pin!(messages);
        let (sender, mut outbox) = mpsc::unbounded_channel();
        let mut link = Link::new(host.clone(), sender);
        let mut ping = tokio::time::interval(beat.ping);
        let mut heard = Instant::now();
        loop {
            tokio::select! {
                () = host.shutdown.cancelled() => break,
                () = tokio::time::sleep_until(heard + beat.silence) => break,
                message = messages.next() => {
                    let Some(Ok(message)) = message else { break };
                    heard = Instant::now();
                    if let Err(error) = link.receive(message).await {
                        tracing::debug!(%error, "a device message was refused");
                    }
                }
                Some(message) = outbox.recv() => yield message,
                _ = ping.tick() => yield w::HostMessage {
                    payload: Some(Payload::Ping(Box::default())),
                    ..Default::default()
                },
            }
        }
    }
}

/// Connections in the order they were opened: a later one of the same device is
/// the one it uses.
pub(crate) fn next_number() -> u64 {
    static NUMBER: AtomicU64 = AtomicU64::new(1);
    NUMBER.fetch_add(1, Ordering::Relaxed)
}

/// One connection, which its first `hello` names. Dropping it tells the actor
/// that it is gone; a newer connection of the same device is not affected.
struct Link {
    host: Host,
    sender: mpsc::UnboundedSender<w::HostMessage>,
    number: u64,
    device: Option<String>,
}

impl Link {
    fn new(host: Host, sender: mpsc::UnboundedSender<w::HostMessage>) -> Self {
        Self {
            host,
            sender,
            number: next_number(),
            device: None,
        }
    }

    async fn receive(&mut self, message: w::DeviceMessage) -> Result<()> {
        let (number, sender, named) = (self.number, self.sender.clone(), self.device.clone());
        let device = self
            .host
            .call(async move |actor| receive(actor, number, sender, named, message).await)
            .await?;
        self.device = Some(device);
        Ok(())
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        let Some(device) = self.device.take() else {
            return;
        };
        let (host, number) = (self.host.clone(), self.number);
        tokio::spawn(async move {
            let _stopped = host
                .call(async move |actor| {
                    disconnect(actor, &device, number);
                    Ok(())
                })
                .await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TestHost;
    use w::device_message::Payload as Said;

    const BEAT: Heartbeat = Heartbeat {
        ping: Duration::from_millis(100),
        silence: Duration::from_secs(1),
    };

    fn said(payload: Said) -> Result<w::DeviceMessage> {
        Ok(w::DeviceMessage {
            payload: Some(payload),
            ..Default::default()
        })
    }

    fn hello(id: &str) -> Result<w::DeviceMessage> {
        said(Said::Hello(Box::new(w::DeviceHello {
            id: id.into(),
            ..Default::default()
        })))
    }

    /// A machine that slept keeps its connection open and says nothing: only the
    /// silence tells. One that pings stays however long it has nothing to do.
    #[tokio::test]
    async fn a_silent_device_is_dropped_and_one_that_pings_stays() -> Result<()> {
        let host = TestHost::new().await?;
        let started = Instant::now();
        let asleep =
            futures_util::stream::iter([hello("asleep")]).chain(futures_util::stream::pending());
        let answers: Vec<_> = serve(host.host.clone(), asleep, BEAT).collect().await;
        assert!(started.elapsed() >= BEAT.silence);
        assert!(!answers.is_empty(), "the host said it was still there");

        let awake = async_stream::stream! {
            yield hello("awake");
            loop {
                tokio::time::sleep(BEAT.ping).await;
                yield said(Said::Ping(Box::default()));
            }
        };
        let serving = serve(host.host.clone(), awake, BEAT).collect::<Vec<_>>();
        let ended = tokio::time::timeout(BEAT.silence * 2, serving).await;
        assert!(ended.is_err(), "a device that pings is still there");
        Ok(())
    }
}
