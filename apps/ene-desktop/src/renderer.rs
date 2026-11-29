use anyhow::{Context, Result};
use ene_core::avatar::{AvatarEvent, AvatarMessage, CharacterConfig, Command, Request};
use ene_rpc as w;
use process_wrap::tokio::CommandWrap;
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    sync::{mpsc, oneshot, watch},
};
use tokio_util::sync::CancellationToken;

/// The motion a character returns to when nothing else says otherwise.
const IDLE_MOTION: &str = "vrma/idle-breath.vrma";

/// Motions that hold a resting posture until another motion replaces them.
///
/// A one-shot gesture ends with `Finished`, which restores the posture it was
/// played over, so a seated character stays seated.
const RESTING_MOTIONS: &[&str] = &[
    "idle-breath",
    "idle-sway",
    "idle-hands-behind",
    "music-groove",
    "perch-idle",
    "perch-kick",
    "drag-held",
];

#[derive(Clone)]
pub(crate) struct Renderer {
    requests: mpsc::Sender<(Request, oneshot::Sender<bool>)>,
    lips: watch::Sender<(String, f32)>,
    next: Arc<AtomicU64>,
}

pub(crate) fn normalize_path(path: &Path) -> Option<String> {
    let canonical = path.canonicalize().ok()?;
    let raw = canonical.to_string_lossy();
    let trimmed = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    Some(trimmed.to_owned())
}

/// Whether a motion file holds a posture rather than playing once.
fn is_resting_motion(path: &str) -> bool {
    let file = Path::new(path)
        .file_stem()
        .map_or_else(String::new, |stem| {
            stem.to_string_lossy()
                .to_ascii_lowercase()
                .replace('_', "-")
        });
    RESTING_MOTIONS.contains(&file.as_str())
}

/// Records the posture a command leaves the character in.
fn remember_motion(base: &mut HashMap<String, String>, character: &str, motion: &str) {
    if is_resting_motion(motion) {
        base.insert(character.to_owned(), motion.to_owned());
    }
}

/// The command that returns a character to its resting posture.
fn restore_motion(
    base: &HashMap<String, String>,
    character: &str,
    fallback: Option<&str>,
) -> Option<Command> {
    let motion = base.get(character).map(String::as_str).or(fallback)?;
    Some(Command::Motion {
        character: character.to_owned(),
        motion: Some(motion.to_owned()),
        looping: true,
    })
}

/// Where a companion's avatar model comes from and how large it is drawn.
pub(crate) struct ModelSources<'a> {
    /// The asset directory a VRM and its motions are resolved against.
    pub(crate) assets: &'a Path,
    /// Whether models outside the asset directory may be loaded.
    pub(crate) local: bool,
    /// The size the avatar is drawn at.
    pub(crate) scale: f32,
    /// Renders this VRM instead of the character's own avatar.
    pub(crate) override_model: Option<&'a Path>,
}

impl Renderer {
    pub(crate) fn spawn(
        path: &Path,
        assets: &Path,
        layout: &Path,
        stop: CancellationToken,
        desktop_events: mpsc::Sender<crate::tray::Action>,
        perception: mpsc::UnboundedSender<String>,
    ) -> Result<Self> {
        let mut command = tokio::process::Command::new(path);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .env(ene_core::avatar::LAYOUT_FILE_ENV, layout);
        // The DX12 visual swapchain preserves transparency on the desktop.
        #[cfg(windows)]
        command.env("WGPU_DX12_PRESENTATION_SYSTEM", "Visual");
        let mut command = CommandWrap::from(command);
        #[cfg(unix)]
        command.wrap(process_wrap::tokio::ProcessGroup::leader());
        #[cfg(windows)]
        {
            // A job object recomputes creation flags from `CreationFlags`, so the
            // console-window suppression has to be registered beside it.
            command.wrap(process_wrap::tokio::CreationFlags(
                windows::Win32::System::Threading::CREATE_NO_WINDOW,
            ));
            command.wrap(process_wrap::tokio::JobObject);
        }
        command.wrap(process_wrap::tokio::KillOnDrop);
        let mut child = command.spawn()?;
        let mut input = child
            .inner_mut()
            .stdin()
            .take()
            .context("renderer stdin unavailable")?;
        let output = child
            .inner_mut()
            .stdout()
            .take()
            .context("renderer stdout unavailable")?;
        let (requests, mut work) = mpsc::channel::<(Request, oneshot::Sender<bool>)>(32);
        let (lips, mut amplitude) = watch::channel((String::new(), 0.0_f32));
        let idle_motion = normalize_path(&assets.join(IDLE_MOTION));
        tokio::spawn(async move {
            let mut lines = BufReader::new(output).lines();
            let mut replies = HashMap::<u64, oneshot::Sender<bool>>::new();
            let mut base_motion = HashMap::<String, String>::new();
            loop {
                let request = tokio::select! {
                    () = stop.cancelled() => break,
                    command = work.recv() => match command {
                        Some((request, reply)) => {
                            if let Some(id) = request.id { replies.insert(id, reply); }
                            request
                        }
                        None => break,
                    },
                    value = amplitude.changed() => {
                        if value.is_err() { break; }
                        let (character, rms) = amplitude.borrow_and_update().clone();
                        if character.is_empty() { continue; }
                        Request { id: None, command: Command::LipSync { character, rms } }
                    },
                    line = lines.next_line() => {
                        let Ok(Some(line)) = line else { break; };
                        let Ok(message) = serde_json::from_str::<AvatarMessage>(&line) else { continue; };
                        match message {
                            AvatarMessage::Reply { id, .. } => { if let Some(reply) = replies.remove(&id) { let _closed = reply.send(true); } }
                            AvatarMessage::ErrorReply { id, .. } => { if let Some(reply) = replies.remove(&id) { let _closed = reply.send(false); } }
                            AvatarMessage::Fatal { .. } => break,
                            AvatarMessage::Event(AvatarEvent::Click { character }) => {
                                let _busy = desktop_events.try_send(crate::tray::Action::Select(character.clone()));
                                let report = serde_json::json!({"interaction":"click","character":character}).to_string();
                                let _busy = perception.send(report);
                            }
                            AvatarMessage::Event(AvatarEvent::Finished { character, .. }) => {
                                let restore = restore_motion(&base_motion, &character, idle_motion.as_deref())
                                    .map(|command| Request { id: None, command });
                                if let Some(restore) = restore
                                    && let Ok(encoded) = restore.encode_line()
                                    && input.write_all(encoded.as_bytes()).await.is_err()
                                {
                                    break;
                                }
                            }
                            AvatarMessage::Event(_) => {}
                        }
                        continue;
                    },
                };
                replies.retain(|_, reply| !reply.is_closed());
                match &request.command {
                    Command::Motion {
                        character,
                        motion: Some(motion),
                        ..
                    } => {
                        remember_motion(&mut base_motion, character, motion);
                    }
                    Command::Add { character, config }
                    | Command::Set { character, config }
                    | Command::Update { character, config } => {
                        if let Some(motion) = config.motion.as_deref() {
                            remember_motion(&mut base_motion, character, motion);
                        }
                    }
                    _ => {}
                }
                let Ok(line) = request.encode_line() else {
                    continue;
                };
                if input.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
            }
            drop(input);
            if tokio::time::timeout(Duration::from_secs(2), child.wait())
                .await
                .is_err()
            {
                let _reaped = Box::into_pin(child.kill()).await;
            }
        });
        Ok(Self {
            requests,
            lips,
            next: Arc::new(AtomicU64::new(1)),
        })
    }

    pub(crate) async fn command(&self, command: Command) -> Result<bool> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (reply, wait) = oneshot::channel();
        self.requests
            .send((
                Request {
                    id: Some(id),
                    command,
                },
                reply,
            ))
            .await
            .context("renderer closed")?;
        Ok(tokio::time::timeout(Duration::from_secs(8), wait).await??)
    }

    pub(crate) fn lip(&self, companion: String, rms: f32) {
        self.lips.send_replace((companion, rms));
    }

    pub(crate) async fn sync(
        &self,
        snapshot: &w::Snapshot,
        installed: &mut HashMap<String, String>,
        sources: ModelSources<'_>,
    ) -> Result<()> {
        let mut live = HashSet::new();
        for companion in &snapshot.companions {
            let Some(character) = snapshot
                .characters
                .iter()
                .find(|item| item.id == companion.character_id)
            else {
                continue;
            };
            if character.avatar.is_empty() {
                continue;
            }
            let raw = character.avatar.trim();
            let candidate = PathBuf::from(raw);
            let model = if let Some(override_model) = sources.override_model {
                override_model.to_owned()
            } else if raw.eq_ignore_ascii_case("assets/ENE.vrm")
                || raw.eq_ignore_ascii_case("ENE.vrm")
            {
                sources.assets.join("ENE.vrm")
            } else if sources.local {
                candidate
            } else {
                continue;
            };
            let Some(model) = normalize_path(&model) else {
                continue;
            };
            live.insert(companion.id.clone());
            if installed.get(&companion.id) == Some(&model) {
                continue;
            }
            let motion = normalize_path(&sources.assets.join(IDLE_MOTION));
            let config = CharacterConfig {
                model: model.clone(),
                motion,
                size_percent: sources.scale,
                ..Default::default()
            };
            let id = companion.id.clone();
            let command = if installed.contains_key(&id) {
                Command::Update {
                    character: id.clone(),
                    config,
                }
            } else {
                Command::Add {
                    character: id.clone(),
                    config,
                }
            };
            if self.command(command).await? {
                installed.insert(id, model);
            }
        }
        let removed: Vec<_> = installed
            .keys()
            .filter(|key| !live.contains(*key))
            .cloned()
            .collect();
        for id in removed {
            if self
                .command(Command::Remove {
                    character: id.clone(),
                })
                .await?
            {
                installed.remove(&id);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn motion(command: &Command) -> Option<&str> {
        match command {
            Command::Motion { motion, .. } => motion.as_deref(),
            _ => None,
        }
    }

    #[test]
    fn a_gesture_returns_to_the_posture_it_interrupted() {
        let mut base = HashMap::new();
        remember_motion(&mut base, "ene", "/assets/vrma/perch-idle.vrma");
        // A one-shot wave must not replace the seated posture.
        remember_motion(&mut base, "ene", "/assets/vrma/perch-greet.vrma");
        let restored = restore_motion(&base, "ene", Some("/assets/vrma/idle-breath.vrma"))
            .expect("a restore command");
        assert_eq!(motion(&restored), Some("/assets/vrma/perch-idle.vrma"));
    }

    #[test]
    fn a_character_without_a_posture_returns_to_idle_breath() {
        let base = HashMap::new();
        let restored = restore_motion(&base, "ene", Some("/assets/vrma/idle-breath.vrma"))
            .expect("a restore command");
        assert_eq!(motion(&restored), Some("/assets/vrma/idle-breath.vrma"));
        assert!(matches!(&restored, Command::Motion { looping: true, .. }));
        assert!(restore_motion(&base, "ene", None).is_none());
    }

    #[test]
    fn only_resting_motions_are_recorded() {
        assert!(is_resting_motion("/assets/vrma/perch-idle.vrma"));
        assert!(is_resting_motion("/assets/vrma/idle_sway.vrma"));
        assert!(!is_resting_motion("/assets/vrma/welcome-back.vrma"));
        assert!(!is_resting_motion(""));
    }

    #[test]
    fn an_added_character_starts_from_its_configured_motion() {
        let mut base = HashMap::new();
        remember_motion(&mut base, "ene", "/assets/vrma/idle-sway.vrma");
        assert_eq!(
            base.get("ene").map(String::as_str),
            Some("/assets/vrma/idle-sway.vrma")
        );
    }
}
