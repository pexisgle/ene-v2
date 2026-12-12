use super::*;
use crate::overlay::models::{InstalledModels, ModelSources};
use connectrpc::ErrorCode;
use sha2::{Digest as _, Sha256};
use std::sync::Arc;

type Host = w::HostServiceClient<HttpClient>;

pub(crate) struct AvatarModels {
    desired: watch::Sender<Desired>,
    worker: tokio::task::JoinHandle<()>,
}

#[derive(Clone)]
struct Desired {
    appearance: Option<Arc<Appearance>>,
    sizes: AvatarSizes,
}

/// Only the avatar fields of a host snapshot.
///
/// Unrelated changes — a profile edit, a voice tune, a model swap — keep these
/// vectors equal, so they never invalidate [`Appearance`] and never re-run the
/// avatar download.
struct Appearance {
    snapshot: w::Snapshot,
    host: Option<Host>,
}

/// The fields model resolution reads, taken out of a full host snapshot.
fn avatar_fields(snapshot: &w::Snapshot) -> Vec<w::Companion> {
    let mut companions: Vec<_> = snapshot
        .companions
        .iter()
        .map(|companion| w::Companion {
            id: companion.id.clone(),
            avatar: companion.avatar.clone(),
            ..Default::default()
        })
        .collect();
    companions.sort_by(|left, right| left.id.cmp(&right.id));
    companions
}

impl AvatarModels {
    pub(crate) fn launch(
        renderer: Renderer,
        assets: PathBuf,
        model: Option<PathBuf>,
        sizes: AvatarSizes,
    ) -> Self {
        let (desired, changes) = watch::channel(Desired {
            appearance: None,
            sizes,
        });
        Self {
            desired,
            worker: tokio::spawn(reconcile(renderer, assets, model, changes)),
        }
    }

    pub(crate) fn snapshot(&self, snapshot: &w::Snapshot, host: Option<&Host>) {
        let companions = avatar_fields(snapshot);
        self.desired.send_if_modified(|desired| {
            if desired
                .appearance
                .as_ref()
                .is_some_and(|previous| previous.snapshot.companions == companions)
            {
                return false;
            }
            desired.appearance = Some(Arc::new(Appearance {
                snapshot: w::Snapshot {
                    companions,
                    ..Default::default()
                },
                host: host.cloned(),
            }));
            true
        });
    }

    pub(super) fn resize(&self, companion: Option<String>, percent: f32) {
        self.desired
            .send_modify(|desired| desired.sizes.set(companion, percent));
    }

    pub(super) fn disconnect(&self) {
        self.desired
            .send_modify(|desired| desired.appearance = None);
    }
}

impl Drop for AvatarModels {
    fn drop(&mut self) {
        self.worker.abort();
    }
}

async fn reconcile(
    renderer: Renderer,
    assets: PathBuf,
    model: Option<PathBuf>,
    mut changes: watch::Receiver<Desired>,
) {
    let mut status = renderer.status();
    let mut installed = InstalledModels::default();
    let mut source: Option<Arc<Appearance>> = None;
    let mut downloaded = HashMap::new();
    let mut retry = false;
    loop {
        let Desired { appearance, sizes } = changes.borrow_and_update().clone();
        let generation = status.borrow_and_update().generation;
        if !source
            .as_ref()
            .zip(appearance.as_ref())
            .is_some_and(|(old, new)| Arc::ptr_eq(old, new))
        {
            source.clone_from(&appearance);
            downloaded.clear();
            retry = model.is_none()
                && appearance
                    .as_ref()
                    .is_some_and(|target| target.host.is_some());
        }
        if let (Some(appearance), Some(generation)) = (appearance, generation) {
            if retry && let Some(host) = &appearance.host {
                retry = tokio::select! {
                    biased;
                    changed = changes.changed() => {
                        if changed.is_err() { return; }
                        continue;
                    },
                    changed = status.wait_for(|s| s.generation != Some(generation)) => {
                        if changed.is_err() { return; }
                        continue;
                    },
                    retry = resolve(host, &appearance.snapshot, &mut downloaded) => retry,
                };
            }
            let _result = renderer
                .sync(
                    generation,
                    &appearance.snapshot,
                    &mut installed,
                    ModelSources {
                        assets: &assets,
                        sizes: &sizes,
                        override_model: model.as_deref(),
                        downloaded: &downloaded,
                    },
                )
                .await;
        }
        let changed = tokio::select! {
            changed = changes.changed() => changed,
            changed = status.wait_for(|s| s.generation != generation) => changed.map(drop),
            () = tokio::time::sleep(Duration::from_secs(5)), if retry && generation.is_some() => Ok(()),
        };
        if changed.is_err() {
            return;
        }
    }
}

/// Fetches each avatar the companions use that is not cached yet. The same
/// for the host on this PC and on another: an avatar is read by its ID and
/// kept under it, and a body that does not match the ID is never used.
async fn resolve(
    host: &Host,
    snapshot: &w::Snapshot,
    downloaded: &mut HashMap<String, Option<PathBuf>>,
) -> bool {
    let Some(dirs) = directories::ProjectDirs::from("", "", "ene") else {
        return false;
    };
    let cache = dirs.cache_dir().join("avatars");
    let mut retry = false;
    for companion in &snapshot.companions {
        let id = companion.avatar.trim();
        if id.is_empty() || downloaded.contains_key(id) {
            continue;
        }
        match fetch(host, &cache, id).await {
            Ok(path) => {
                downloaded.insert(id.to_owned(), path);
            }
            Err(_) => retry = true,
        }
    }
    retry
}

async fn fetch(host: &Host, cache: &Path, id: &str) -> Result<Option<PathBuf>> {
    let name = format!("{id}.vrm");
    let path = cache.join(&name);
    if id.len() != 64 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Ok(None);
    }
    if path.is_file() {
        return Ok(Some(path));
    }
    let result = host
        .get_avatar(w::Id {
            id: id.into(),
            ..Default::default()
        })
        .await;
    let data = match result {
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

    #[tokio::test]
    async fn transient_export_errors_retry_and_unavailable_avatars_are_cached() -> Result<()> {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = format!("http://{}/rpc", listener.local_addr()?);
        let host = Host::new(
            HttpClient::plaintext(),
            ClientConfig::new(endpoint.parse()?).with_default_timeout(Duration::from_secs(2)),
        );
        let server = tokio::spawn(async move {
            for response in ["503 Service Unavailable", "200 OK"] {
                let (mut socket, _) = listener.accept().await?;
                assert!(socket.read(&mut [0; 4096]).await? > 0);
                socket.write_all(format!(
                    "HTTP/1.1 {response}\r\nContent-Type: application/proto\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                ).as_bytes()).await?;
            }
            Ok::<_, std::io::Error>(())
        });
        let snapshot = w::Snapshot {
            companions: vec![w::Companion {
                id: "custom".into(),
                avatar: "a".repeat(64),
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut downloaded = HashMap::new();
        assert!(resolve(&host, &snapshot, &mut downloaded).await);
        assert!(!resolve(&host, &snapshot, &mut downloaded).await);
        server.await??;
        // The empty body does not match the ID, so it is never used.
        assert_eq!(downloaded.get(&"a".repeat(64)), Some(&None));
        assert!(!resolve(&host, &snapshot, &mut downloaded).await);
        Ok(())
    }

    #[tokio::test]
    async fn appearance_changes_are_independent_of_other_host_events() -> Result<()> {
        let (desired, mut published) = watch::channel(Desired {
            appearance: None,
            sizes: AvatarSizes::default(),
        });
        let avatars = AvatarModels {
            desired,
            worker: tokio::spawn(std::future::pending()),
        };
        let mut snapshot = w::Snapshot::default();
        avatars.snapshot(&snapshot, None);
        let first = published
            .borrow_and_update()
            .appearance
            .clone()
            .context("initial appearance")?;
        snapshot.host_version = "changed".into();
        avatars.snapshot(&snapshot, None);
        assert!(!published.has_changed()?);

        avatars.resize(Some("ene".into()), 120.0);
        let resized = published.borrow_and_update().clone();
        assert_eq!(resized.sizes.of("ene"), 120.0);
        assert!(Arc::ptr_eq(
            &first,
            &resized.appearance.context("resized appearance")?
        ));

        avatars.disconnect();
        avatars.snapshot(&snapshot, None);
        let reconnected = published
            .borrow_and_update()
            .appearance
            .clone()
            .context("reconnected appearance")?;
        assert!(!Arc::ptr_eq(&first, &reconnected));
        Ok(())
    }

    #[tokio::test]
    async fn only_avatar_fields_invalidate_downloads() -> Result<()> {
        let (desired, mut published) = watch::channel(Desired {
            appearance: None,
            sizes: AvatarSizes::default(),
        });
        let avatars = AvatarModels {
            desired,
            worker: tokio::spawn(std::future::pending()),
        };
        let mut snapshot = w::Snapshot {
            characters: vec![w::Character {
                id: "ene".into(),
                ..Default::default()
            }],
            companions: vec![w::Companion {
                id: "companion".into(),
                avatar: "assets/characters/ene/ENE.vrm".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        avatars.snapshot(&snapshot, None);
        let first = published
            .borrow_and_update()
            .appearance
            .clone()
            .context("initial appearance")?;

        snapshot.characters[0].name = "material".into();
        snapshot.companions[0].revision = 9;
        snapshot.companions[0].name = "renamed".into();
        snapshot.host_version = "changed".into();
        avatars.snapshot(&snapshot, None);
        assert!(!published.has_changed()?);

        snapshot.companions[0].avatar = "custom.vrm".into();
        avatars.snapshot(&snapshot, None);
        let changed = published
            .borrow_and_update()
            .appearance
            .clone()
            .context("changed appearance")?;
        assert!(!Arc::ptr_eq(&first, &changed));
        Ok(())
    }
}
