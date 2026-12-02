//! The desktop avatar overlay: one actor thread presenting VRM characters.
//!
//! The scene runs on its own thread so a compositor or GPU failure never takes
//! the companion UI with it. [`OverlayThread`] keeps the native event loop while
//! a scene exits and restarts, [`Overlay`] carries the commands and events of the
//! running scene, and [`CommandSender`] wakes that scene when a command arrives.

#![cfg_attr(not(test), deny(clippy::print_stdout, clippy::print_stderr))]
#![forbid(unsafe_code)]

pub mod behavior;
pub mod control;
pub mod core;
pub mod desktop;
pub mod models;
pub mod platform;
pub mod renderer;
pub mod shell;
pub mod supervisor;
#[cfg(test)]
mod surface_tests;

use crate::overlay::{
    control::Control,
    core::{avatar, frame::AvatarFrameState},
    desktop::Layout,
};
use std::{
    io,
    panic::{AssertUnwindSafe, catch_unwind},
    path::PathBuf,
    sync::{Arc, mpsc},
    thread,
};

/// A running scene: commands in, events out.
pub(crate) struct Overlay {
    pub commands: CommandSender,
    pub events: flume::Receiver<avatar::Event>,
}

/// A new scene can use the same native event loop after the previous scene exits.
#[derive(Debug)]
pub(crate) struct OverlayThread(mpsc::Sender<Scene>);

/// Reports when the scene thread has finished with the event loop.
#[derive(Debug)]
pub(crate) struct Worker(flume::Receiver<()>);

impl Worker {
    pub async fn finished(self) -> bool {
        self.0.recv_async().await.is_ok()
    }
}

struct Scene {
    requests: flume::Receiver<avatar::Request>,
    output: flume::Sender<avatar::Event>,
    #[cfg(target_os = "linux")]
    wake: exwlshellev::calloop::channel::Channel<()>,
    finished: flume::Sender<()>,
    #[cfg(any(windows, target_os = "linux"))]
    native_wake: Arc<NativeWake>,
}

pub(crate) struct CommandSender {
    input: Option<flume::Sender<avatar::Request>>,
    #[cfg(any(windows, target_os = "linux"))]
    native_wake: Arc<NativeWake>,
    #[cfg(target_os = "linux")]
    wake: exwlshellev::calloop::channel::Sender<()>,
}

impl CommandSender {
    pub async fn send(&self, request: avatar::Request) -> std::io::Result<()> {
        // `input` can only be taken by Drop, which requires exclusive access.
        let Some(input) = self.input.as_ref() else {
            return Err(std::io::ErrorKind::BrokenPipe.into());
        };
        input
            .send_async(request)
            .await
            .map_err(|_| std::io::ErrorKind::BrokenPipe)?;
        self.wake();
        Ok(())
    }

    fn wake(&self) {
        #[cfg(target_os = "linux")]
        if !self.native_wake.notify() {
            let _disconnected = self.wake.send(());
        }
        #[cfg(windows)]
        let _notified = self.native_wake.notify();
    }
}

impl Drop for CommandSender {
    fn drop(&mut self) {
        drop(self.input.take());
        self.wake();
    }
}

impl OverlayThread {
    pub(crate) fn new(layout: PathBuf, frame: Arc<AvatarFrameState>) -> io::Result<Self> {
        let (sender, scenes) = mpsc::channel::<Scene>();
        thread::Builder::new()
            .name("ene-overlay".into())
            .spawn(move || {
                #[cfg(any(windows, target_os = "linux"))]
                let mut native_loop = None;
                for scene in scenes {
                    let finished = scene.finished.clone();
                    let result = catch_unwind(AssertUnwindSafe(|| {
                        #[cfg(any(windows, target_os = "linux"))]
                        let exit = scene.run(layout.clone(), frame.clone(), &mut native_loop);
                        #[cfg(not(any(windows, target_os = "linux")))]
                        let exit = scene.run(layout.clone(), frame.clone());
                        exit
                    }));
                    report_exit(result);
                    let _closed = finished.send(());
                }
            })?;
        Ok(Self(sender))
    }

    pub(crate) fn start(&self) -> io::Result<(Overlay, Worker)> {
        let (input, requests) = flume::bounded(64);
        let (output, events) = flume::bounded(128);
        let (finished, stopped) = flume::bounded(1);
        #[cfg(target_os = "linux")]
        let (wake, wake_rx) = exwlshellev::calloop::channel::channel();
        #[cfg(any(windows, target_os = "linux"))]
        let native_wake = Arc::new(NativeWake::default());
        self.0
            .send(Scene {
                #[cfg(any(windows, target_os = "linux"))]
                native_wake: native_wake.clone(),
                requests,
                output,
                #[cfg(target_os = "linux")]
                wake: wake_rx,
                finished,
            })
            .map_err(|_| io::ErrorKind::BrokenPipe)?;
        Ok((
            Overlay {
                commands: CommandSender {
                    input: Some(input),
                    #[cfg(any(windows, target_os = "linux"))]
                    native_wake,
                    #[cfg(target_os = "linux")]
                    wake,
                },
                events,
            },
            Worker(stopped),
        ))
    }
}

fn report_exit(result: thread::Result<anyhow::Result<()>>) {
    let reason = match result {
        Ok(Ok(())) => return,
        Ok(Err(error)) => error.to_string(),
        Err(_) => "avatar overlay scene panicked".into(),
    };
    tracing::warn!(%reason, "avatar overlay unavailable");
}

impl Scene {
    fn run(
        self,
        layout: PathBuf,
        frame: Arc<AvatarFrameState>,
        #[cfg(any(windows, target_os = "linux"))] native_loop: &mut Option<
            winit::event_loop::EventLoop<()>,
        >,
    ) -> anyhow::Result<()> {
        #[cfg(any(windows, target_os = "linux"))]
        {
            let scene = Control::new(self.requests, self.output, frame, Layout::open(layout))?;
            #[cfg(target_os = "linux")]
            {
                if let Some(shell) = shell::wayland::open()? {
                    return platform::wayland::run(scene, shell, self.wake);
                }
                drop(self.wake);
            }
            platform::native::run(scene, native_loop, &self.native_wake)
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        {
            drop((self, layout, frame));
            anyhow::bail!("avatar overlay is unavailable on this platform")
        }
    }
}

/// Wakes the overlay's event loop from any handle the client holds.
#[cfg(any(windows, target_os = "linux"))]
#[derive(Default)]
pub(crate) struct NativeWake(std::sync::OnceLock<winit::event_loop::EventLoopProxy<()>>);

#[cfg(any(windows, target_os = "linux"))]
impl NativeWake {
    fn notify(&self) -> bool {
        self.0
            .get()
            .is_some_and(|proxy| proxy.send_event(()).is_ok())
    }

    fn set(&self, proxy: winit::event_loop::EventLoopProxy<()>) {
        let _already_set = self.0.set(proxy);
    }
}

impl std::fmt::Debug for CommandSender {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CommandSender").finish_non_exhaustive()
    }
}

impl std::fmt::Debug for Overlay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Overlay").finish_non_exhaustive()
    }
}
