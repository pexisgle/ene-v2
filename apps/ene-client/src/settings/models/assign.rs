//! The editor of one assignment: the connection that serves a role, the model,
//! and what the model takes.

use super::{
    super::{
        connections::{reached, serves},
        declared::Declared,
        fields::Fields,
        host, order,
        sheet::{Editor, Sheet, fill, later},
    },
    face,
};
use crate::{host::Answer, network::explain, ui::dropdown::Choice};
use ene_rpc::{self as w, model_selection::Role};
use gpui::{App, Context, SharedString, Task};
use std::time::Duration;

/// How often a running download is looked at again.
const POLL: Duration = Duration::from_secs(1);
/// How long nothing is typed before the host is asked about a model.
const PAUSE: Duration = Duration::from_millis(400);

/// What serves a role for the companion `owner`, or without one for every
/// companion that says nothing of its own.
pub(super) struct AssignForm {
    owner: String,
    role: Role,
    connection: String,
    model: String,
    settings: Declared,
    /// The models the connection offers, once the host has listed them.
    listed: Option<Vec<w::ModelInfo>>,
    /// The connection and the model the tasks below are about.
    asked: (String, String),
    listing: Task<()>,
    describing: Task<()>,
}

/// Has `model` serve `role` for `owner`, or nothing of its own. Everything else
/// stays as it is now, whatever changed since a sheet was opened.
pub(super) fn assign(
    owner: &str,
    role: Role,
    model: Option<w::ModelSelection>,
    cx: &App,
) -> Answer<()> {
    let host = host(cx);
    let serve = |models: &mut Vec<w::ModelSelection>| {
        models.retain(|kept| kept.role != role);
        models.extend(model);
    };
    if owner.is_empty() {
        let mut assignments = (*host.settings.assignments).clone();
        serve(&mut assignments.models);
        return order(cx, async move |clients| {
            clients.settings.put_assignments(assignments).await
        });
    }
    let Some(mut companion) = host.companion(owner).cloned() else {
        let gone = "このコンパニオンは、もういません。";
        return Box::pin(std::future::ready(Err(gone.into())));
    };
    serve(&mut companion.models);
    order(cx, async move |clients| {
        clients.state.put_companion(companion).await
    })
}

impl AssignForm {
    pub(super) fn new(owner: &str, role: Role, cx: &App) -> Self {
        let host = host(cx);
        let models = match host.companion(owner) {
            Some(companion) => &companion.models,
            None => &host.settings.assignments.models,
        };
        let settings = &host.settings;
        let mut able = settings.connections.iter();
        let first = able.find(|connection| serves(&settings.presets, connection, role));
        let fresh = w::ModelSelection {
            connection_id: first.map_or_else(String::new, |first| first.id.clone()),
            ..Default::default()
        };
        let saved = models.iter().find(|model| model.role == role).cloned();
        let w::ModelSelection {
            connection_id: connection,
            model,
            settings,
            ..
        } = saved.unwrap_or(fresh);
        Self {
            owner: owner.to_owned(),
            role,
            connection,
            model,
            settings: Declared::of(settings, None),
            listed: None,
            asked: <_>::default(),
            listing: Task::ready(()),
            describing: Task::ready(()),
        }
    }

    fn selection(&self) -> w::ModelSelection {
        w::ModelSelection {
            role: self.role.into(),
            connection_id: self.connection.clone(),
            model: self.model.clone(),
            settings: self.settings.values(),
            ..Default::default()
        }
    }

    /// Asks which models the connection offers, and again while the host is
    /// downloading one of them.
    fn list(&mut self, cx: &Context<Sheet<Self>>) {
        let request = w::ModelListRequest {
            connection_id: self.connection.clone(),
            role: self.role.into(),
            ..Default::default()
        };
        let listed = host(cx).ask(async move |clients| {
            let listed = clients.providers.list_models(request).await?;
            Ok(listed.into_owned().models)
        });
        self.listing = fill(listed, cx, |form, models, cx| {
            let running = models.iter().any(|model| model.install.running.is_set());
            form.listed = Some(models);
            if running {
                form.listing = later(POLL, cx, |form, cx| form.list(cx));
            }
        });
    }

    /// Asks what the model takes.
    fn describe(&mut self, cx: &Context<Sheet<Self>>) {
        let selection = self.selection();
        let described = host(cx).ask(async move |clients| {
            let described = clients.providers.describe_model(selection).await?;
            Ok(described.into_owned().settings)
        });
        self.describing = fill(described, cx, |form, settings, _| {
            form.settings.fields = Some(settings);
        });
    }

    /// The model as the host listed it.
    fn chosen(&self) -> Option<&w::ModelInfo> {
        let mut listed = self.listed.iter().flatten();
        listed.find(|model| model.id == self.model)
    }

    /// Has the host fetch the model and assign it, stop fetching it, or delete it,
    /// whichever its state leaves to do.
    fn install(&mut self, cx: &mut Context<Sheet<Self>>) {
        let Some(chosen) = self.chosen() else {
            return;
        };
        let (running, installed) = (chosen.install.running.is_set(), chosen.install.installed);
        let install = w::InstallRequest {
            model: Some(self.selection()).into(),
            companion_id: self.owner.clone(),
            ..Default::default()
        };
        let model = w::ModelRef {
            connection_id: self.connection.clone(),
            model_id: self.model.clone(),
            ..Default::default()
        };
        let done = order(cx, async move |clients| {
            let models = clients.providers;
            if running {
                models.cancel_install(model).await
            } else if installed {
                models.uninstall(model).await
            } else {
                models.install(install).await
            }
        });
        self.listing = fill(done, cx, |form, (), cx| form.list(cx));
    }
}

impl Editor for AssignForm {
    fn title(&self) -> SharedString {
        format!("{}モデル", face(self.role).label).into()
    }

    fn changed(&mut self, cx: &mut Context<Sheet<Self>>) {
        let named = (self.connection.clone(), self.model.clone());
        if named == self.asked || self.connection.is_empty() {
            return;
        }
        if named.0 != self.asked.0 {
            self.listed = None;
            self.list(cx);
        }
        self.describing = if self.model.is_empty() {
            Task::ready(())
        } else {
            later(PAUSE, cx, |form, cx| form.describe(cx))
        };
        self.asked = named;
    }

    fn fields(form: &mut Fields<'_, '_, Self>) {
        let role = form.editor.role;
        form.say(face(role).description);
        let settings = &host(form.cx).settings;
        let connections = settings.connections.iter();
        let able = connections.filter(|connection| serves(&settings.presets, connection, role));
        let able = able.map(|connection| Choice {
            value: connection.id.clone(),
            label: connection.name.clone(),
            detail: Some(reached(connection)),
        });
        let (able, now) = (able.collect(), form.editor.connection.clone());
        form.pick("提供元", "", able, now, |form, connection| {
            // A model belongs to the connection that serves it.
            if form.connection != connection {
                connection.clone_into(&mut form.connection);
                form.model.clear();
                form.settings = Declared::default();
            }
        });
        let listed = form.editor.listed.iter().flatten().map(|model| Choice {
            value: model.id.clone(),
            label: if model.label.is_empty() {
                &model.id
            } else {
                &model.label
            }
            .clone(),
            detail: model.install.as_option().map(standing),
        });
        let listed: Vec<_> = listed.collect();
        if !listed.is_empty() {
            let now = form.editor.model.clone();
            form.pick("モデルの一覧", "", listed, now, |form, model| {
                model.clone_into(&mut form.model);
            });
        }
        let note = "一覧に無いモデルも、ID を入力すれば使えます。";
        form.line("モデル ID", note, |form| &mut form.model);
        if let Some(model) = form.editor.chosen()
            && let Some(install) = model.install.as_option()
        {
            let label = match (install.running.is_set(), install.installed) {
                (true, _) => "取り消す",
                (false, true) => "ダウンロードしたモデルを削除",
                (false, false) => "ダウンロードして割り当てる",
            };
            let license = (!model.license.is_empty())
                .then(|| format!("ライセンス: {} {}", model.license, model.license_url));
            let failure = install
                .failure
                .as_ref()
                .and_then(buffa::EnumValue::as_known);
            let failure = failure.map(|why| format!("前回の失敗: {}", explain(why)));
            let said = [Some(standing(install)), failure, license];
            let said: Vec<_> = said.into_iter().flatten().collect();
            form.button(label, said.join("　"), Self::install);
        }
        form.declared(|form| &mut form.settings);
    }

    fn save(&self, cx: &App) -> Answer<()> {
        assign(&self.owner, self.role, Some(self.selection()), cx)
    }
}

/// How far a model the host downloads is, in a few words.
fn standing(install: &w::InstallState) -> String {
    use w::install_progress::Step;
    let gb = |mb: u64| format!("{:.1} GB", mb as f64 / 1024.0);
    if let Some(running) = install.running.as_option() {
        let step = match running.step.as_known().unwrap_or_default() {
            Step::DownloadingEngine => "エンジンをダウンロード中",
            Step::UnpackingEngine => "エンジンを展開中",
            Step::DownloadingModel => "モデルをダウンロード中",
            Step::Starting => "起動中",
            Step::Preparing | Step::Unspecified => "準備中",
        };
        return match running.total_mb {
            0 => step.to_owned(),
            total => format!("{step} {} / {}", gb(running.done_mb), gb(total)),
        };
    }
    match (install.installed, install.recommended) {
        (true, _) => "導入済み".to_owned(),
        (false, true) => format!("おすすめ・{}", gb(install.size_mb)),
        (false, false) => gb(install.size_mb),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_download_says_its_step_and_how_far_it_is() {
        use w::install_progress::Step;
        for (step, done_mb, total_mb, expected) in [
            (
                Step::DownloadingEngine,
                512,
                1843,
                "エンジンをダウンロード中 0.5 GB / 1.8 GB",
            ),
            (Step::UnpackingEngine, 0, 0, "エンジンを展開中"),
        ] {
            let running = w::InstallProgress {
                step: step.into(),
                done_mb,
                total_mb,
                ..Default::default()
            };
            let install = w::InstallState {
                running: Some(running).into(),
                ..Default::default()
            };
            assert_eq!(standing(&install), expected);
        }
    }
}
