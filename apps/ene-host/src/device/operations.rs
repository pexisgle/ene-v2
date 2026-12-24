//! What the host asked its devices to do, from the offer to the answer.
//!
//! A device claims an operation before it begins, and only once: the start is
//! recorded before the device hears it, so a lost connection never runs an
//! operation twice.

use super::{Devices, frame, tell};
use crate::error::{conflict, denied, invalid, missing};
use anyhow::Result;
use ene_rpc::{self as w, host_message::Payload};
use std::{collections::HashMap, time::Duration};
use tokio::{sync::oneshot, time::Instant};
use tokio_util::sync::CancellationToken;

/// How long an operation may take, from its offer to its answer.
const DEADLINE: Duration = Duration::from_secs(180);

/// The operations devices were offered and have not answered, by id.
#[derive(Default)]
pub(crate) struct Operations(HashMap<String, Offered>);

/// One operation a device was offered.
pub(super) struct Offered {
    pub operation: w::DeviceOperation,
    pub device: String,
    /// Whether it ends with the connection: the device says so of gestures and
    /// screen work, since by the time it is back the screen or the conversation
    /// has moved on.
    pub immediate: bool,
    pub started: bool,
    deadline: Instant,
    cancel: CancellationToken,
    reply: oneshot::Sender<w::OperationResult>,
}

impl Offered {
    fn live(&self) -> bool {
        self.deadline > Instant::now() && !self.reply.is_closed() && !self.cancel.is_cancelled()
    }

    /// Answers whoever waits without a device result: a started operation may
    /// have changed something, an unstarted one did nothing.
    fn abandon(self, reason: &str) {
        let result = w::OperationResult::incomplete(self.operation.id, self.started, reason);
        let _closed = self.reply.send(result);
    }
}

/// The message that names one operation.
fn named(id: &str) -> Box<w::Id> {
    Box::new(w::Id {
        id: id.into(),
        ..Default::default()
    })
}

impl Operations {
    /// Offers an operation to `device`, and answers what to wait for.
    pub(super) fn offer(
        &mut self,
        devices: &Devices,
        device: &str,
        immediate: bool,
        operation: w::DeviceOperation,
        cancel: CancellationToken,
    ) -> oneshot::Receiver<w::OperationResult> {
        let (reply, answer) = oneshot::channel();
        tell(
            devices,
            device,
            Payload::Operation(Box::new(operation.clone())),
        );
        let offered = Offered {
            device: device.to_owned(),
            immediate,
            started: false,
            deadline: Instant::now() + DEADLINE,
            cancel,
            reply,
            operation,
        };
        self.0.insert(offered.operation.id.clone(), offered);
        answer
    }

    /// Lets a device begin an operation once, after checking that it is still
    /// wanted and still allowed.
    pub(crate) fn claim(&mut self, devices: &Devices, device: &str, id: &str) -> Result<()> {
        let Some(offered) = self.0.get_mut(id) else {
            tell(devices, device, Payload::Cancel(named(id)));
            return Err(missing("operation expired"));
        };
        if offered.device != device {
            return Err(denied("operation belongs to a different device"));
        }
        if offered.started {
            return Err(conflict("operation was already started"));
        }
        let allowed = devices
            .get(device)
            .is_some_and(|entry| entry.offers(&offered.operation.capability));
        if !offered.live() || !allowed {
            self.stop(devices, "The operation was no longer allowed.", |offered| {
                offered.operation.id == id
            });
            return Err(conflict("operation is no longer allowed"));
        }
        offered.started = true;
        tell(devices, device, Payload::Start(named(id)));
        Ok(())
    }

    /// Hands the result of a started operation to whoever waits for it.
    pub(crate) fn finish(&mut self, device: &str, result: w::OperationResult) -> Result<()> {
        let offered = self
            .0
            .get(&result.id)
            .ok_or_else(|| missing("operation expired"))?;
        if !offered.started || offered.device != device {
            return Err(denied("operation belongs to a different device"));
        }
        let ended = matches!(
            result.outcome.as_known(),
            Some(w::Outcome::Completed | w::Outcome::Failed | w::Outcome::Unknown)
        );
        if !ended || result.result_json.len() > w::OperationResult::MAX_JSON {
            return Err(invalid("invalid device operation outcome"));
        }
        if let Some(picture) = result.frame.as_option() {
            if result.outcome != w::Outcome::Completed {
                return Err(invalid("a picture comes only with a completed result"));
            }
            frame::validate(picture)?;
        }
        if let Some(offered) = self.0.remove(&result.id) {
            let _closed = offered.reply.send(result);
        }
        Ok(())
    }

    /// Ends the operations `picked` names, telling their devices to stop too.
    pub(super) fn stop(
        &mut self,
        devices: &Devices,
        reason: &str,
        picked: impl Fn(&Offered) -> bool,
    ) {
        for (id, offered) in self.0.extract_if(|_, offered| picked(offered)) {
            tell(devices, &offered.device, Payload::Cancel(named(&id)));
            offered.abandon(reason);
        }
    }

    /// Ends every operation, as a host that stops does.
    pub(crate) fn close(&mut self, devices: &Devices) {
        self.stop(devices, "The host stopped.", |_| true);
    }

    /// Ends the operations nobody waits for any more or that took too long.
    pub(super) fn expire(&mut self, devices: &Devices) {
        self.stop(devices, "The operation expired.", |offered| !offered.live());
    }

    /// Picks up where a reconnecting device left off, so nothing runs twice.
    /// `unfinished` names the operations it still has.
    pub(super) fn resume(&mut self, devices: &Devices, device: &str, unfinished: &[String]) {
        let lost = self.0.extract_if(|id, offered| {
            offered.device == device && offered.started && !unfinished.contains(id)
        });
        for (_, offered) in lost {
            offered.abandon("The device lost the operation while it was running.");
        }
        for (id, offered) in &self.0 {
            if offered.device == device && !unfinished.contains(id) {
                let again = Box::new(offered.operation.clone());
                tell(devices, device, Payload::Operation(again));
            }
        }
        // It claims what it has: an operation it was offered starts now, one it
        // already runs goes on, and one the host gave up is told to stop.
        for id in unfinished {
            let _refused = self.claim(devices, device, id);
        }
    }

    #[cfg(test)]
    pub(crate) fn ids(&self) -> Vec<String> {
        self.0.keys().cloned().collect()
    }
}
