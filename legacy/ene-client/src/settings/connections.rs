//! `モデルの提供元`, `MCP サーバー` and `外部エージェント`: what the host reaches
//! outside itself. They are one list of connections, told apart by what each
//! one reaches.

mod form;

use super::{
    controls::{action, button, more, on},
    host,
    sheet::{confirm, edit},
    tell,
};
use crate::ui::{TagVariant, icons::Icon, pill};
use ene_rpc::{
    self as w, ErrorReason, mcp_server::Transport, model_provider::At, model_selection::Role,
};
use form::{ConnectionForm, Reach};
use gpui::{
    App, ParentElement as _, SharedString, Styled as _,
    base::StyledExt as _,
    component::{
        menu::PopupMenuItem,
        setting::{SettingField, SettingGroup, SettingItem},
        switch::Switch,
    },
    div,
};
use std::rc::Rc;

pub(super) fn providers(cx: &App) -> Vec<SettingGroup> {
    page("提供元を追加", &[Reach::Model], cx)
}

pub(super) fn mcp_servers(cx: &App) -> Vec<SettingGroup> {
    page("サーバーを追加", &[Reach::Http, Reach::Stdio], cx)
}

pub(super) fn agents(cx: &App) -> Vec<SettingGroup> {
    page("エージェントを追加", &[Reach::Agent], cx)
}

/// The connections that reach something in one of `ways`, and the button that
/// adds another.
fn page(add: &'static str, ways: &'static [Reach], cx: &App) -> Vec<SettingGroup> {
    let saved = host(cx).settings.connections.iter();
    let listed =
        saved.filter(|connection| Reach::of(connection).is_some_and(|reach| ways.contains(&reach)));
    let rows = listed.map(|connection| row(connection, cx));
    let new = ways[0];
    vec![
        SettingGroup::new().items(rows),
        SettingGroup::new().item(action(add, "追加", move |cx| {
            let form = ConnectionForm::blank(new, &host(cx).settings.presets);
            edit(form, cx);
        })),
    ]
}

/// One connection: how its last check went, its switch, and what can be done
/// with it.
fn row(connection: &w::Connection, cx: &App) -> SettingItem {
    let checked = check(&host(cx).settings, connection);
    let shown = Rc::new(connection.clone());
    let field = SettingField::render(move |_, _, _| {
        let id = &shown.id;
        let (tone, word) = checked;
        let switch = Switch::new(SharedString::from(format!("connection-{id}")))
            .checked(shown.enabled)
            .accessibility_label(shown.name.clone())
            .on_change({
                let shown = shown.clone();
                move |on, _, cx| {
                    let connection = w::Connection {
                        enabled: *on,
                        ..(*shown).clone()
                    };
                    put(connection, None, cx);
                }
            });
        let configure = button(format!("connection-edit-{id}"), &shown.name, "編集").on_click(on(
            &shown,
            |connection, cx| {
                let form = ConnectionForm::of(connection, &host(cx).settings.presets);
                edit(form, cx);
            },
        ));
        let menu = shown.clone();
        div()
            .h_flex()
            .gap_2()
            .children((shown.enabled).then(|| pill(tone, word)))
            .child(switch)
            .child(configure)
            .child(more(id, &shown.name, move || commands(&menu)))
    });
    SettingItem::new(connection.name.clone(), field).description(reached(connection))
}

/// Where a connection goes, in the words of its row.
pub(super) fn reached(connection: &w::Connection) -> String {
    if let Some(command) = connection.command() {
        return format!("{} {}", command.program, command.args.join(" "));
    }
    if let Some(Transport::Http(http)) = connection.mcp().and_then(|mcp| mcp.transport.as_ref()) {
        return http.url.clone();
    }
    match connection.model().and_then(|model| model.at.as_ref()) {
        Some(At::Endpoint(url)) => url.clone(),
        Some(At::Plugin(from)) => format!("プラグイン {}", from.plugin_id),
        None => "ホストが自分でモデルを動かします。".to_owned(),
    }
}

/// How the last check of `connection` went. A check of a revision it has left
/// says nothing about the one here.
fn check(settings: &w::Settings, connection: &w::Connection) -> (TagVariant, &'static str) {
    let now = (&connection.id, connection.revision);
    let mut checks = settings.last_checks.iter();
    let Some(check) = checks.find(|check| (&check.connection_id, check.connection_revision) == now)
    else {
        return (TagVariant::Secondary, "未確認");
    };
    let Some(failure) = check.failure else {
        return (TagVariant::Success, "確認済み");
    };
    let word = match failure.as_known().unwrap_or_default() {
        ErrorReason::ProviderRejectedCredentials => "認証エラー",
        ErrorReason::ProviderDenied => "アクセス拒否",
        ErrorReason::ProviderRateLimited => "利用制限",
        ErrorReason::ProviderRejectedRequest | ErrorReason::ProviderHasNoModel => "設定エラー",
        _ => "接続エラー",
    };
    (TagVariant::Danger, word)
}

fn commands(connection: &Rc<w::Connection>) -> Vec<PopupMenuItem> {
    let danger = |label| PopupMenuItem::new(label).icon(Icon::Trash).danger();
    let verify = PopupMenuItem::new("接続を確認").icon(Icon::Gauge);
    let verify = verify.on_click(on(connection, |connection, cx| {
        let request = probe(connection);
        tell(cx, async move |clients| {
            clients.settings.probe(request).await
        });
    }));
    let forget = danger("キーを削除").on_click(on(connection, |connection, cx| {
        let connection = connection.clone();
        let detail = "次の認証にはキーの再登録が必要です。";
        confirm(
            "API キーを削除しますか？",
            detail,
            "削除する",
            cx,
            move |cx| {
                put(connection.clone(), Some(String::new()), cx);
            },
        );
    }));
    let delete = danger("削除").on_click(on(connection, |connection, cx| {
        let id = w::Id {
            id: connection.id.clone(),
            ..Default::default()
        };
        let detail = format!(
            "{} の設定と、保存した API キーを削除します。",
            connection.name
        );
        confirm(
            "接続先を削除しますか？",
            detail,
            "削除する",
            cx,
            move |cx| {
                let id = id.clone();
                tell(cx, async move |clients| {
                    clients.settings.delete_connection(id).await
                });
            },
        );
    }));
    let forget = connection.in_keychain().then_some(forget);
    [Some(verify), forget, Some(delete)]
        .into_iter()
        .flatten()
        .collect()
}

/// Asks whether a saved connection answers, and what an MCP server offers.
fn probe(connection: &w::Connection) -> w::ProbeRequest {
    w::ProbeRequest {
        target: Some(w::probe_request::Target::ConnectionId(
            connection.id.clone(),
        )),
        ..Default::default()
    }
}

/// Saves a connection, and its key when `secret` says what becomes of it.
fn put(connection: w::Connection, secret: Option<String>, cx: &App) {
    let change = w::ConnectionChange {
        connection: Some(connection).into(),
        secret,
        ..Default::default()
    };
    tell(cx, async move |clients| {
        clients.settings.put_connection(change).await
    });
}

/// The preset of the service `connection` reaches, which says what it can do.
fn preset_of<'a>(
    presets: &'a [w::ProviderPreset],
    connection: &w::Connection,
) -> Option<&'a w::ProviderPreset> {
    let model = connection.model()?;
    let service = (&model.adapter, model.plugin());
    let mut presets = presets.iter();
    presets.find(|preset| {
        let offered = preset.connection.model();
        offered.is_some_and(|offered| (&offered.adapter, offered.plugin()) == service)
    })
}

/// Whether `connection` can serve `role`: it is on, and its service has models
/// for the role.
pub(super) fn serves(
    presets: &[w::ProviderPreset],
    connection: &w::Connection,
    role: Role,
) -> bool {
    let preset = preset_of(presets, connection);
    connection.enabled && preset.is_some_and(|preset| preset.roles.contains(&role.into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A connection to the model provider `adapter`, or to the one the plugin
    /// `from` brings.
    fn model(adapter: &str, from: Option<&str>) -> w::Connection {
        let at = from.map(|plugin| w::PluginProvider {
            plugin_id: plugin.into(),
            provider: "tts".into(),
            ..Default::default()
        });
        w::Connection {
            enabled: true,
            target: w::ModelProvider {
                adapter: adapter.into(),
                at: at.map(Into::into),
                ..Default::default()
            }
            .into(),
            ..Default::default()
        }
    }

    /// Only a service that has models for a role can be assigned to it, and only
    /// while its connection is on.
    #[test]
    fn a_connection_serves_the_roles_its_service_has_models_for() {
        let speaks = |connection| w::ProviderPreset {
            connection: Some(connection).into(),
            roles: vec![Role::Synthesis.into()],
            ..Default::default()
        };
        let presets = [
            speaks(model("voicevox", None)),
            speaks(model("openai-compatible", Some("speech"))),
        ];
        let agent = w::Connection {
            enabled: true,
            target: w::Command::default().into(),
            ..Default::default()
        };
        for (mut connection, served) in [
            (agent, false),
            (model("voicevox", None), true),
            (model("openai-compatible", Some("speech")), true),
            (model("openai-compatible", None), false),
            (model("openai-compatible", Some("missing")), false),
        ] {
            assert_eq!(
                serves(&presets, &connection, Role::Synthesis),
                served,
                "{connection:?}"
            );
            assert!(!serves(&presets, &connection, Role::Dialogue));
            connection.enabled = false;
            assert!(!serves(&presets, &connection, Role::Synthesis));
        }
    }

    /// A check says how the connection was when it was made, not how it is after
    /// a change.
    #[test]
    fn a_changed_connection_counts_as_unchecked() {
        let settings = w::Settings {
            last_checks: vec![w::ConnectionCheck {
                connection_id: "one".into(),
                connection_revision: 2,
                ..Default::default()
            }],
            ..Default::default()
        };
        for (revision, word) in [(2, "確認済み"), (3, "未確認")] {
            let connection = w::Connection {
                id: "one".into(),
                revision,
                ..Default::default()
            };
            assert_eq!(check(&settings, &connection).1, word);
        }
    }
}
