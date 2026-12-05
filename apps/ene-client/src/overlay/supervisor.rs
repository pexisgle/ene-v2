use crate::overlay::{
    Overlay, OverlayThread, Worker,
    behavior::Behaviors,
    core::{
        avatar::{Command, Request},
        behavior::Activity,
        frame::AvatarFrameState,
    },
    renderer::{AvatarTouch, Bridge, Heads, Renderer, Status, forward_heads},
};
use ene_platform_os::tray;
use std::{
    collections::{HashMap, VecDeque},
    io,
    path::PathBuf,
    sync::{Arc, atomic::AtomicU64},
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

/// The first delay before a scene that failed is started again.
const INITIAL_BACKOFF: Duration = Duration::from_millis(250);
/// The longest restart delay, however many scenes failed in a row.
const MAX_BACKOFF: Duration = Duration::from_secs(8);
/// Consecutive failed scenes before the desktop is told the overlay is gone.
const MAX_FAILURES: u32 = 5;
/// How long a scene must keep running before its exit counts as healthy.
const STABLE_UPTIME: Duration = Duration::from_secs(10);
/// How long the desktop gets to accept the unavailability notice.
const NOTICE_TIMEOUT: Duration = Duration::from_secs(1);

impl Renderer {
    pub(crate) fn launch(
        layout: PathBuf,
        frame: Arc<AvatarFrameState>,
        assets: PathBuf,
        stop: &CancellationToken,
        desktop_events: mpsc::Sender<tray::Action>,
        perception: tokio::sync::broadcast::Sender<AvatarTouch>,
    ) -> io::Result<(Self, std::sync::mpsc::Receiver<()>)> {
        let thread = OverlayThread::new(layout, frame)?;
        let running = thread.start()?;
        let (requests, work) = mpsc::channel(32);
        let (health, status) = watch::channel(Status::default());
        let (activity, signals) = watch::channel((String::new(), Activity::Idle));
        let (heads, head_updates) = watch::channel::<Heads>(None);
        let (finished, joined) = std::sync::mpsc::channel();
        let next = Arc::new(AtomicU64::new(1));
        let bridge = Bridge {
            deferred: HashMap::new(),
            tray: VecDeque::new(),
            next: next.clone(),
            work,
            desktop_events: desktop_events.clone(),
            perception,
            stop: stop.clone(),
            behavior: Behaviors::new(&assets),
            activity: signals,
            heads,
        };
        tokio::spawn(forward_heads(head_updates, desktop_events, stop.clone()));
        tokio::spawn(async move {
            bridge.supervise(thread, running, assets, health).await;
            let _closed = finished.send(());
        });
        Ok((
            Self {
                runtime: tokio::runtime::Handle::current(),
                requests,
                next,
                status,
                activity,
            },
            joined,
        ))
    }
}

impl Bridge {
    async fn supervise(
        mut self,
        thread: OverlayThread,
        mut running: (Overlay, Worker),
        assets: PathBuf,
        health: watch::Sender<Status>,
    ) {
        let mut generation = 1;
        let mut failures = 0;
        let mut backoff = INITIAL_BACKOFF;
        loop {
            let Some((ready, uptime)) = self.run_worker(running, &health, generation).await else {
                break;
            };
            if self.stop.is_cancelled() || self.work.is_closed() {
                return;
            }
            if ready && uptime >= STABLE_UPTIME {
                failures = 0;
                backoff = INITIAL_BACKOFF;
            } else {
                failures += 1;
                if failures >= MAX_FAILURES {
                    break;
                }
                backoff = backoff.saturating_mul(2).min(MAX_BACKOFF);
            }
            tokio::select! {
                () = self.stop.cancelled() => return,
                () = tokio::time::sleep(backoff) => {}
            }
            match thread.start() {
                Ok(restarted) => running = restarted,
                Err(error) => {
                    tracing::warn!(%error, "avatar overlay restart failed");
                    break;
                }
            }
            self.behavior = Behaviors::new(&assets);
            generation += 1;
        }
        self.unavailable().await;
    }

    /// Tells the desktop the overlay will not come back.
    ///
    /// The notice waits for a free slot instead of being dropped, because the
    /// UI may be mid-update when the last scene fails.
    async fn unavailable(self) {
        let delivered = tokio::time::timeout(
            NOTICE_TIMEOUT,
            self.desktop_events.send(tray::Action::OverlayUnavailable),
        )
        .await;
        if !matches!(delivered, Ok(Ok(()))) {
            tracing::debug!("the desktop did not accept the overlay status notice");
        }
    }

    /// Runs one scene and reports whether it presented frames and for how long.
    ///
    /// `None` means the native event loop is gone, so no scene can start again.
    async fn run_worker(
        &mut self,
        (overlay, worker): (Overlay, Worker),
        health: &watch::Sender<Status>,
        generation: u64,
    ) -> Option<(bool, Duration)> {
        let started = Instant::now();
        self.run(&overlay, health, generation).await;
        let ready = health.borrow().generation == Some(generation);
        tracing::debug!(generation, ready, "avatar overlay command loop ended");
        health.send_replace(Status::default());
        self.deferred.clear();
        if self.stop.is_cancelled() {
            let _quit = tokio::time::timeout(
                Duration::from_millis(500),
                overlay.commands.send(Request {
                    id: None,
                    command: Command::Quit {},
                }),
            )
            .await;
        }
        // Keep the event receiver open while Bevy drains the last frame.
        drop(overlay.commands);
        let restartable = worker.finished().await;
        tracing::debug!(generation, "avatar overlay scene stopped");
        restartable.then_some((ready, started.elapsed()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::{Context as _, Result};
    use std::path::Path;

    #[test]
    fn centering_from_the_ui_dispatches_on_the_renderer_runtime() -> Result<()> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()?;
        let (requests, mut work) = mpsc::channel(1);
        let (_, status) = watch::channel(Status {
            generation: Some(1),
            ..Default::default()
        });
        let (activity, _) = watch::channel((String::new(), Activity::Idle));
        let renderer = Renderer {
            runtime: runtime.handle().clone(),
            requests,
            next: Arc::new(AtomicU64::new(1)),
            status,
            activity,
        };

        renderer.center("companion".into());

        runtime.block_on(async {
            let request = tokio::time::timeout(Duration::from_secs(1), work.recv())
                .await?
                .context("missing renderer request")?;
            assert!(matches!(
                request.request.command,
                Command::Center { character, monitor: None } if character == "companion"
            ));
            assert!(request.reply.send(true).is_ok());
            Ok(())
        })
    }

    #[test]
    fn an_unclassified_avatar_click_reaches_the_host_and_selects_the_companion() {
        let (_, work) = mpsc::channel(1);
        let (desktop_events, mut actions) = mpsc::channel(1);
        let (perception, mut reports) = tokio::sync::broadcast::channel(32);
        let (_, activity) = watch::channel((String::new(), Activity::Idle));
        let (heads, _) = watch::channel::<Heads>(None);
        let mut bridge = Bridge {
            deferred: HashMap::new(),
            tray: VecDeque::new(),
            next: Arc::new(AtomicU64::new(1)),
            work,
            desktop_events,
            perception,
            stop: CancellationToken::new(),
            behavior: Behaviors::new(Path::new("")),
            activity,
            heads,
        };
        assert!(bridge.click("companion".into(), None).is_none());
        assert_eq!(
            reports.try_recv().unwrap(),
            AvatarTouch {
                character: "companion".into(),
                gesture: crate::overlay::renderer::Gesture::Click(None)
            }
        );
        assert!(matches!(actions.try_recv(), Ok(tray::Action::Select(id)) if id == "companion"));
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires a native display and a functioning graphics adapter"]
    async fn renderer_restarts_and_reinstalls_models() -> Result<()> {
        use ene_rpc as w;

        let _tracing = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
            .try_init();
        let dir = tempfile::tempdir()?;
        let assets = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../assets");
        let stop = CancellationToken::new();
        let _cancel = stop.clone().drop_guard();
        let (desktop_events, _actions) = mpsc::channel(16);
        let (perception, _reports) = tokio::sync::broadcast::channel(32);
        let (renderer, joined) = Renderer::launch(
            dir.path().join("layout.json"),
            Arc::default(),
            assets.clone(),
            &stop,
            desktop_events,
            perception,
        )?;
        let snapshot = w::Snapshot {
            companions: vec![w::Companion {
                id: "companion".into(),
                character_id: "character".into(),
                ..Default::default()
            }],
            characters: vec![w::Character {
                id: "character".into(),
                avatar: "assets/characters/ene/ENE.vrm".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut status = renderer.status();
        let avatars = crate::network::AvatarModels::launch(renderer.clone(), assets, None, 100.0);
        avatars.snapshot(&snapshot, None);
        for generation in [1, 2] {
            tokio::time::timeout(
                Duration::from_secs(45),
                status.wait_for(|s| s.generation == Some(generation)),
            )
            .await
            .with_context(|| format!("waiting for generation {generation} to start"))??;
            if generation == 2 {
                assert!(!renderer.command_for(1, Command::Quit {}).await?);
            }
            tokio::time::timeout(
                Duration::from_secs(45),
                status.wait_for(|s| s.expressions.contains_key("companion")),
            )
            .await
            .with_context(|| format!("waiting for the model in generation {generation}"))??;
            if generation == 1 {
                renderer.command(Command::Quit {}).await?;
            }
        }
        stop.cancel();
        tokio::task::spawn_blocking(move || joined.recv_timeout(Duration::from_secs(45)))
            .await?
            .context("waiting for the restarted renderer to shut down")?;
        Ok(())
    }
}
