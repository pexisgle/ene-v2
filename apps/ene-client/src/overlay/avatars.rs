//! Who is on this desktop: the companions that are here, in the avatars they
//! wear.
//!
//! An avatar is a VRM the host keeps under the hash of its bytes. This desktop
//! fetches each one once, checks it, and keeps it under the same name.

use super::{Cast, Look, Overlay};
use crate::{network::Clients, preferences::Preferences, state};
use anyhow::Result;
use connectrpc::{ErrorCode, client::HttpClient};
use ene_rpc as w;
use sha2::{Digest as _, Sha256};
use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::sync::watch;

/// How long to wait before asking again for avatars that could not be fetched.
const RETRY: Duration = Duration::from_secs(5);

type Host = w::HostServiceClient<HttpClient>;

/// The avatar each companion on this device wears.
type Worn = BTreeMap<String, String>;

/// The files of the avatars that were looked up.
#[derive(Default)]
struct Files {
    /// The one that stands in for every avatar, if there is one.
    instead: Option<PathBuf>,
    /// What was found by ID; `None` is an avatar the host does not have.
    found: HashMap<String, Option<PathBuf>>,
}

pub(crate) struct Avatars {
    worn: watch::Sender<Worn>,
    worker: tokio::task::JoinHandle<()>,
}

impl Drop for Avatars {
    fn drop(&mut self) {
        self.worker.abort();
    }
}

impl Avatars {
    /// `model` replaces every companion's own avatar, and `cache` keeps the
    /// fetched ones.
    pub(crate) fn launch(
        overlay: Overlay,
        model: Option<PathBuf>,
        cache: PathBuf,
        link: watch::Receiver<Option<Clients>>,
        preferences: watch::Receiver<Preferences>,
    ) -> Self {
        let (worn, changes) = watch::channel(Worn::new());
        let worker = Worker {
            link,
            preferences,
            overlay,
            cache,
            files: Files {
                instead: model,
                ..Files::default()
            },
        };
        Self {
            worn,
            worker: tokio::spawn(worker.run(changes)),
        }
    }

    pub(crate) fn companions<'a>(&self, present: impl IntoIterator<Item = &'a w::Companion>) {
        let avatars = present
            .into_iter()
            .map(|companion| (companion.id.clone(), companion.avatar.clone()))
            .filter(|(_, avatar)| !avatar.is_empty())
            .collect();
        state::set(&self.worn, avatars);
    }
}

struct Worker {
    /// Where avatars come from, while connected.
    link: watch::Receiver<Option<Clients>>,
    /// How large each companion is drawn and where.
    preferences: watch::Receiver<Preferences>,
    overlay: Overlay,
    cache: PathBuf,
    files: Files,
}

impl Worker {
    async fn run(mut self, mut changes: watch::Receiver<Worn>) {
        loop {
            let worn = changes.borrow_and_update().clone();
            let preferences = self.preferences.borrow_and_update().clone();
            self.overlay
                .cast(|now| cast(&worn, &self.files, &preferences, now));
            let host = self.link.borrow_and_update().clone().map(|link| link.state);
            tokio::select! {
                changed = changes.changed() => if changed.is_err() { return },
                Ok(()) = self.preferences.changed() => {}
                Ok(()) = self.link.changed() => {
                    // This host may have what another one did not.
                    self.files.found.retain(|_, file| file.is_some());
                }
                () = self.files.look_up(host, &self.cache, &worn) => {}
            }
        }
    }
}

/// Everyone whose avatar is here. One whose new avatar is still to be fetched
/// stays as it is meanwhile.
fn cast(worn: &Worn, files: &Files, preferences: &Preferences, now: &Cast) -> Cast {
    let look = |(companion, avatar): (&String, &String)| {
        let model = if files.knows(avatar) {
            files.of(avatar)?.clone()
        } else {
            now.get(companion)?.model.clone()
        };
        let shown = preferences.avatar(companion);
        let look = Look {
            model,
            size: shown.size,
            place: shown.place,
        };
        Some((companion.clone(), look))
    };
    worn.iter().filter_map(look).collect()
}

impl Files {
    /// Whether it is known which file shows `avatar`, if any does.
    fn knows(&self, avatar: &str) -> bool {
        self.instead.is_some() || self.found.contains_key(avatar)
    }

    fn of(&self, avatar: &str) -> Option<&PathBuf> {
        let found = || self.found.get(avatar)?.as_ref();
        self.instead.as_ref().or_else(found)
    }

    /// Looks up one more avatar, waiting for as long as there is none to find.
    async fn look_up(&mut self, host: Option<Host>, cache: &Path, worn: &Worn) {
        let missing = worn.values().filter(|id| !self.knows(id));
        let missing: Vec<_> = missing.cloned().collect();
        let (Some(host), false) = (host, missing.is_empty()) else {
            return std::future::pending().await;
        };
        for id in missing {
            match fetch(&host, cache, &id).await {
                Ok(file) => {
                    self.found.insert(id, file);
                    return;
                }
                Err(error) => tracing::warn!(%error, "an avatar could not be fetched"),
            }
        }
        tokio::time::sleep(RETRY).await;
    }
}

/// The file of the avatar `id`, asking the host for one that is not here yet.
/// `None` when the host has none that matches the ID.
async fn fetch(host: &Host, cache: &Path, id: &str) -> Result<Option<PathBuf>> {
    if id.len() != 64 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Ok(None);
    }
    let name = format!("{id}.vrm");
    let path = cache.join(&name);
    if path.is_file() {
        return Ok(Some(path));
    }
    let request = w::Id {
        id: id.into(),
        ..Default::default()
    };
    let data = match host.get_avatar(request).await {
        Ok(avatar) => avatar.into_owned().data,
        Err(error) => match error.code {
            ErrorCode::InvalidArgument
            | ErrorCode::NotFound
            | ErrorCode::PermissionDenied
            | ErrorCode::Unauthenticated
            | ErrorCode::Unimplemented => return Ok(None),
            _ => return Err(error.into()),
        },
    };
    if hex::encode(Sha256::digest(&data)) != id {
        return Ok(None);
    }
    let cache = cache.to_owned();
    tokio::task::spawn_blocking(move || {
        if let Some(parent) = cache.parent() {
            std::fs::create_dir_all(parent)?;
        }
        private_fs::PrivateDir::ensure(&cache)?.write_atomic_durable(&name, &data)?;
        Ok(Some(path))
    })
    .await?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::testing;
    use connectrpc::{ConnectError, Response, Router, handler_fn};
    use std::sync::atomic::{AtomicBool, Ordering};

    fn companion(id: &str, avatar: &str) -> w::Companion {
        w::Companion {
            id: id.into(),
            avatar: avatar.into(),
            ..Default::default()
        }
    }

    #[test]
    fn everyone_whose_avatar_is_here_is_shown_as_the_person_likes() {
        let worn = |avatars: &[(&str, &str)]| -> Worn {
            let avatars = avatars.iter();
            avatars
                .map(|(id, avatar)| ((*id).into(), (*avatar).into()))
                .collect()
        };
        let mut preferences = Preferences::default();
        preferences.avatars.entry("ene".into()).or_default().size = 140.;
        let mut files = Files {
            found: HashMap::from([("a".into(), Some("a.vrm".into())), ("gone".into(), None)]),
            instead: None,
        };
        let first = [("ene", "a"), ("rin", "not here yet"), ("mio", "gone")];
        let first = cast(&worn(&first), &files, &preferences, &Cast::new());
        assert_eq!(first.keys().collect::<Vec<_>>(), ["ene"]);
        assert_eq!(first["ene"].model, Path::new("a.vrm"));
        assert!((first["ene"].size - 140.).abs() < f32::EPSILON);
        // Its next avatar has to be fetched first.
        let next = worn(&[("ene", "not here yet")]);
        assert_eq!(cast(&next, &files, &preferences, &first), first);
        files.instead = Some("mine.vrm".into());
        let mine = cast(&next, &files, &preferences, &first);
        assert_eq!(mine["ene"].model, Path::new("mine.vrm"));
    }

    #[tokio::test]
    async fn only_a_changed_avatar_disturbs_the_screen() -> Result<()> {
        let (worn, mut changes) = watch::channel(Worn::new());
        let avatars = Avatars {
            worn,
            worker: tokio::spawn(std::future::pending()),
        };
        let mut ene = companion("ene", "a");
        avatars.companions(&[ene.clone(), companion("bodiless", "")]);
        assert_eq!(changes.borrow_and_update().len(), 1);
        ene.name = "renamed".into();
        ene.revision = 9;
        avatars.companions(&[ene.clone()]);
        assert!(!changes.has_changed()?);
        ene.avatar = "b".into();
        avatars.companions(&[ene]);
        assert!(changes.has_changed()?);
        Ok(())
    }

    #[tokio::test]
    async fn an_avatar_is_used_only_when_it_matches_its_id() -> Result<()> {
        let busy = AtomicBool::new(true);
        // An avatar of no bytes, which has a hash as well.
        let answer = handler_fn(move |_, _: w::Id| {
            let busy = busy.swap(false, Ordering::Relaxed);
            async move {
                if busy {
                    return Err(ConnectError::unavailable("busy"));
                }
                Response::ok(w::Avatar::default())
            }
        });
        let host = Router::new().route("ene.host.v2.HostService", "GetAvatar", answer);
        let (Clients { state: host, .. }, server) = testing::host(host).await?;
        let dir = tempfile::tempdir()?;
        let cache = dir.path().join("cache/avatars");
        let empty = hex::encode(Sha256::digest([]));
        assert!(fetch(&host, &cache, &empty).await.is_err());
        assert_eq!(fetch(&host, &cache, &"a".repeat(64)).await?, None);
        let file = fetch(&host, &cache, &empty).await?;
        assert_eq!(file, Some(cache.join(format!("{empty}.vrm"))));
        drop(server);
        // Now it is here, and the host is not asked again.
        assert_eq!(fetch(&host, &cache, &empty).await?, file);
        assert_eq!(fetch(&host, &cache, "../../escape").await?, None);
        Ok(())
    }
}
