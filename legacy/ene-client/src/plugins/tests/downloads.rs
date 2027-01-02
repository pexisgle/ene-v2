//! What a plugin fetches when it is turned on.

use super::{
    super::{
        download,
        manifest::{Manifest, platform},
    },
    *,
};
use sha2::{Digest as _, Sha256};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::TcpListener,
};
use tokio_util::task::AbortOnDropHandle;

const TOOL: &[u8] = b"a program";

/// Serves [`TOOL`] in two halves, with a pause between them.
async fn serve(pause: Duration) -> Result<(String, AbortOnDropHandle<Result<()>>)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/tool", listener.local_addr()?);
    let serving = tokio::spawn(async move {
        loop {
            let (mut client, _) = listener.accept().await?;
            let _asked = client.read(&mut [0; 4096]).await?;
            let length = TOOL.len();
            let head =
                format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n");
            let (first, second) = TOOL.split_at(length / 2);
            client.write_all(&[head.as_bytes(), first].concat()).await?;
            tokio::time::sleep(pause).await;
            client.write_all(second).await?;
        }
    });
    Ok((url, AbortOnDropHandle::new(serving)))
}

/// A desktop, and a plugin whose one server runs from a download at `url`.
struct Download {
    context: Context,
    manifest: Manifest,
    dir: tempfile::TempDir,
}

impl Download {
    fn new(platform: &str, url: &str, sha256: &str) -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let release = json!({"url": url, "sha256": sha256, "size": TOOL.len()});
        let manifest = json!({
            "id": "party",
            "name": "Party",
            "downloads": {"tool": {"version": "1.0.0", platform: release}},
            "mcp_servers": {"probe": {"command": ["${download:tool}/tool"]}},
        });
        write_plugin(dir.path(), &manifest, "")?;
        Ok(Self {
            context: Context::new(dir.path().join("data"), mpsc::unbounded_channel().0),
            manifest: Manifest::read(dir.path())?,
            dir,
        })
    }

    /// Installs it, and hands the settings' view of it to `watch` once it began.
    async fn install(&self, watch: impl FnOnce(&Fetching)) -> Result<PathBuf> {
        let mut fetching = self.context.fetching.subscribe();
        let watching = async {
            if let Ok(Some(fetching)) = fetching.wait_for(Option::is_some).await.as_deref() {
                watch(fetching);
            }
            std::future::pending::<()>().await;
        };
        let folders = tokio::select! {
            folders = download::install(&self.context, &self.manifest) => folders,
            () = watching => unreachable!("it watches for ever"),
        };
        assert!(
            self.context.fetching.borrow().is_none(),
            "nothing is fetched now"
        );
        Ok(folders?["download:tool"].clone().into())
    }

    /// Whether anything of it is kept.
    fn installed(&self) -> bool {
        let folder = self.dir.path().join("data/downloads/party/tool");
        std::fs::read_dir(folder).is_ok_and(|kept| {
            kept.flatten()
                .any(|entry| entry.path().join("tool").exists())
        })
    }
}

fn pinned() -> String {
    hex::encode(Sha256::digest(TOOL))
}

#[tokio::test]
async fn a_download_is_installed_once_and_only_when_it_is_what_was_pinned() -> Result<()> {
    let (url, server) = serve(Duration::from_millis(20)).await?;
    let wrong = Download::new(&platform(), &url, &"0".repeat(64))?;
    let error = wrong.install(|_| ()).await.expect_err("the wrong program");
    assert!(format!("{error:#}").contains("pinned"), "{error:#}");
    assert!(!wrong.installed());

    let right = Download::new(&platform(), &url, &pinned())?;
    let mut shown = None;
    let folder = right
        .install(|fetching| shown = Some(fetching.to_string()))
        .await?;
    assert!(shown.is_some_and(|shown| shown.contains("tool")));
    assert_eq!(std::fs::read(folder.join("tool"))?, TOOL);
    drop(server);
    assert_eq!(right.install(|_| ()).await?, folder, "it is here already");
    Ok(())
}

#[tokio::test]
async fn a_download_that_is_stopped_installs_nothing() -> Result<()> {
    let (url, _server) = serve(PATIENCE).await?;
    let slow = Download::new(&platform(), &url, &pinned())?;
    let error = slow
        .install(Fetching::stop)
        .await
        .expect_err("it was stopped");
    assert!(format!("{error:#}").contains("cancelled"), "{error:#}");
    assert!(!slow.installed());
    Ok(())
}

#[tokio::test]
async fn a_plugin_without_a_release_for_this_desktop_cannot_be_used() -> Result<()> {
    let elsewhere = Download::new("plan-9-x86_64", "https://example.invalid/tool", &pinned())?;
    let error = elsewhere.install(|_| ()).await.expect_err("no release");
    assert!(format!("{error:#}").contains("not available"), "{error:#}");
    Ok(())
}
