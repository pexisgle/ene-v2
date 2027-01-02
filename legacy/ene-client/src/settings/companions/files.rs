//! The files a companion comes from and goes to: the VRM it wears, and the
//! package that carries all of it.

use super::{
    super::{complain, fields::Fields, host, sheet::Editor, tell},
    live,
};
use crate::{host::Answer, network::Said, preferences::replace_json};
use anyhow::{Context as _, Result, ensure};
use ene_rpc as w;
use gpui::{App, SharedString, Task};
use std::path::{Path, PathBuf};

/// A file the host takes, and what is said when it does not.
pub(super) struct Kind {
    limit: usize,
    unreadable: &'static str,
    too_large: &'static str,
}

pub(super) const VRM: Kind = Kind {
    limit: w::CharacterPackage::MAX_AVATAR,
    unreadable: "VRM ファイルを読めません。",
    too_large: "VRM ファイルが大きすぎます。",
};

const PACKAGE: Kind = Kind {
    limit: w::CharacterPackage::MAX_BYTES,
    unreadable: "コンパニオンのファイルを読めません。",
    too_large: "コンパニオンのファイルが大きすぎます。",
};

impl Kind {
    /// The bytes of `path`. A file the host would refuse is not read.
    pub(super) async fn read(&self, path: &Path) -> Result<Vec<u8>> {
        let read = async {
            let size = tokio::fs::metadata(path).await?.len();
            ensure!(size <= self.limit as u64, Said(self.too_large));
            Ok(tokio::fs::read(path).await?)
        };
        read.await.map_err(|error: anyhow::Error| {
            if error.is::<Said>() {
                error
            } else {
                error.context(Said(self.unreadable))
            }
        })
    }
}

/// Has the companion `id` take on what the package at `path` holds. Without one,
/// a new companion comes of it, which lives on this device.
pub(super) fn import(path: PathBuf, id: String, cx: &App) {
    let device = host(cx).device.clone();
    tell(cx, async move |clients| {
        let bytes = PACKAGE.read(&path).await?;
        let package: w::CharacterPackage =
            serde_json::from_slice(&bytes).context(Said(PACKAGE.unreadable))?;
        let new = id.is_empty();
        let import = w::ImportRequest {
            package: Some(package).into(),
            companion_id: id,
            ..Default::default()
        };
        let companion = clients.state.import_character(import).await?.into_owned();
        if new {
            live(&clients, companion.id, device).await?;
        }
        anyhow::Ok(())
    });
}

/// What of a companion goes into a file.
pub(super) struct Export {
    name: String,
    parts: w::ExportRequest,
}

impl Export {
    pub(super) fn of(companion: &w::Companion) -> Self {
        Self {
            name: companion.name.clone(),
            parts: w::ExportRequest {
                companion_id: companion.id.clone(),
                profile: true,
                avatar: true,
                voice: true,
                ..Default::default()
            },
        }
    }
}

impl Editor for Export {
    fn title(&self) -> SharedString {
        format!("{} を書き出す", self.name).into()
    }

    fn fields(form: &mut Fields<'_, '_, Self>) {
        form.say("含めるものを選びます。姿と声は、配布元のライセンスに従ってください。");
        form.flag("人格", "", |export| &mut export.parts.profile);
        form.flag("姿", "", |export| &mut export.parts.avatar);
        form.flag("声", "", |export| &mut export.parts.voice);
    }

    /// Asks the system where the file goes, and writes it there.
    fn save(&self, cx: &App) -> Answer<()> {
        let folder = std::env::home_dir().unwrap_or_default();
        let chosen = cx.prompt_for_new_path(&folder, Some(&format!("{}.json", self.name)));
        let parts = self.parts.clone();
        let exported: Task<Result<(), SharedString>> = cx.spawn(async move |cx| {
            let Ok(Ok(Some(path))) = chosen.await else {
                return Err("保存先を選ぶと書き出します。".into());
            };
            let asked = cx.update(|cx| {
                host(cx).ask(async move |clients| {
                    let export = clients.state.export_character(parts).await?.into_owned();
                    let package = export.package.into_option().unwrap_or_default();
                    let write = move || replace_json(&path, &package);
                    let written = tokio::task::spawn_blocking(write).await?;
                    written.context(Said("ファイルを書き込めません。"))?;
                    Ok(export.avatar_withheld)
                })
            });
            if asked.await? {
                cx.update(|cx| {
                    complain("再配布の許可を確認できない VRM は含めていません。", cx);
                });
            }
            Ok(())
        });
        Box::pin(exported)
    }
}
