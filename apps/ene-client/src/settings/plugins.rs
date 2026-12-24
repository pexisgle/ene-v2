//! `ホストのプラグイン` and `端末のプラグイン`: what each adds, and how it is
//! switched and configured.

use super::{
    controls::{Pick, action, button, more, on, pick},
    declared::Declared,
    fields::Fields,
    host, order,
    sheet::{Editor, confirm, edit},
    tell,
};
use crate::{
    desktop::Desk,
    host::Answer,
    network::Said,
    plugins::{Change, Row, Source, Standing},
    ui::{TagVariant, icons::Icon, pill},
};
use anyhow::{Context as _, Result, ensure};
use ene_rpc::{self as w, plugin::Part, setting_field::Type};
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
use std::{
    path::{Path, PathBuf},
    rc::Rc,
};

pub(super) fn of_host(cx: &App) -> Vec<SettingGroup> {
    let rows = host(cx).settings.plugins.iter().map(host_row);
    let add = "plugin.json が入ったフォルダーを選びます。同じ ID のプラグインは置き換わり、新しいものはオフの状態で追加されます。";
    page(rows, add, |folder, cx| {
        tell(cx, async move |clients| {
            let archive = tokio::task::spawn_blocking(move || zip_folder(&folder)).await??;
            let package = w::PluginPackage {
                archive,
                ..Default::default()
            };
            clients.settings.install_plugin(package).await?;
            anyhow::Ok(())
        });
    })
}

pub(super) fn of_device(cx: &App) -> Vec<SettingGroup> {
    let plugins = Desk::of(cx).plugins.rows.borrow();
    let rows = plugins.iter().map(device_row);
    let add = "plugin.json が入ったフォルダーを選びます。同じ ID のプラグインは置き換わります。";
    page(rows, add, |folder, cx| {
        Desk::of(cx).plugins.change(Change::Install(folder));
    })
}

/// The plugins there are, and the way to add one.
fn page(
    rows: impl Iterator<Item = SettingItem>,
    description: &'static str,
    install: fn(PathBuf, &mut App),
) -> Vec<SettingGroup> {
    let add = action(
        "プラグインを追加・更新",
        "フォルダーを選ぶ",
        move |cx| {
            pick(Pick::Folder, "プラグインのフォルダーを選ぶ", cx, install);
        },
    );
    vec![
        SettingGroup::new().items(rows),
        SettingGroup::new().item(add.description(description)),
    ]
}

/// Every file of a plugin's folder, under its name inside it. A link is left
/// out, because what it points at may lie outside the folder.
fn zip_folder(folder: &Path) -> Result<Vec<u8>> {
    use std::io::Write as _;
    ensure!(
        folder.join("plugin.json").is_file(),
        Said("プラグインのフォルダーには plugin.json が必要です。")
    );
    let read = || {
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let mut pending = vec![folder.to_path_buf()];
        while let Some(dir) = pending.pop() {
            for entry in std::fs::read_dir(&dir)? {
                let entry = entry?;
                let path = entry.path();
                let kind = entry.file_type()?;
                if kind.is_dir() {
                    pending.push(path);
                } else if kind.is_file() {
                    let name = path.strip_prefix(folder)?.to_string_lossy();
                    let options = zip::write::SimpleFileOptions::default();
                    #[cfg(unix)]
                    let options = {
                        use std::os::unix::fs::PermissionsExt as _;
                        options.unix_permissions(entry.metadata()?.permissions().mode())
                    };
                    zip.start_file(name.replace('\\', "/"), options)?;
                    zip.write_all(&std::fs::read(&path)?)?;
                }
            }
        }
        anyhow::Ok(zip.finish()?.into_inner())
    };
    read().context(Said("プラグインのフォルダーを読み込めません。"))
}

/// One plugin of the host: what it adds, its switch, and what it asks for.
fn host_row(plugin: &w::Plugin) -> SettingItem {
    let title = format!("{}  {}", plugin.label, plugin.version);
    let missing = plugin.settings.iter().find(|setting| setting.missing);
    let missing =
        missing.map(|setting| format!("必須の設定「{}」が未入力です", setting.field.label));
    let shown = Rc::new(plugin.clone());
    let field = SettingField::render(move |_, _, _| {
        let id = &shown.id;
        let missing = missing.clone();
        let switch = Switch::new(SharedString::from(format!("plugin-{id}")))
            .checked(shown.enabled)
            .accessibility_label(shown.label.clone());
        let change = w::PluginChange {
            id: id.clone(),
            enabled: Some(!shown.enabled),
            ..Default::default()
        };
        let configure = button(format!("plugin-settings-{id}"), &shown.label, "設定")
            .on_click(on(&shown, |plugin, cx| edit(PluginForm::new(plugin), cx)));
        let menu = shown.clone();
        let commands = (!host_commands(&menu).is_empty())
            .then(|| more(id, &shown.label, move || host_commands(&menu)));
        div()
            .h_flex()
            .gap_2()
            .children(missing.map(|text| pill(TagVariant::Warning, text)))
            .child(switch.on_change(move |_, _, cx| put(change.clone(), cx)))
            .children((!shown.settings.is_empty()).then_some(configure))
            .children(commands)
    });
    SettingItem::new(title.trim_end().to_owned(), field).description(host_facts(plugin))
}

fn put(change: w::PluginChange, cx: &App) {
    tell(cx, async move |clients| {
        clients.settings.put_plugin(change).await
    });
}

fn is_saved_secret(setting: &w::PluginSetting) -> bool {
    setting.configured && setting.field.r#type == Type::Secret
}

/// What can be taken back from a plugin: each secret it was given, and itself
/// unless it came with the host.
fn host_commands(plugin: &Rc<w::Plugin>) -> Vec<PopupMenuItem> {
    let secrets = plugin
        .settings
        .iter()
        .filter(|setting| is_saved_secret(setting));
    let forget = secrets.map(|setting| {
        let field = setting.field.clone();
        PopupMenuItem::new(format!("保存済みの{}を削除", field.label))
            .icon(Icon::Trash)
            .danger()
            .on_click(on(plugin, move |plugin, cx| {
                let change = w::PluginChange {
                    id: plugin.id.clone(),
                    settings: [(field.key.clone(), String::new())].into_iter().collect(),
                    ..Default::default()
                };
                let detail = format!("{} の {}", plugin.label, field.label);
                confirm(
                    "保存済みの値を削除しますか？",
                    detail,
                    "削除する",
                    cx,
                    move |cx| {
                        put(change.clone(), cx);
                    },
                );
            }))
    });
    let mut commands: Vec<_> = forget.collect();
    if !plugin.bundled {
        let delete = PopupMenuItem::new("削除").icon(Icon::Trash).danger();
        commands.push(delete.on_click(on(plugin, |plugin, cx| {
            let id = w::Id {
                id: plugin.id.clone(),
                ..Default::default()
            };
            let label = plugin.label.clone();
            confirm(
                "プラグインを削除しますか？",
                label,
                "削除する",
                cx,
                move |cx| {
                    let id = id.clone();
                    tell(cx, async move |clients| {
                        clients.settings.delete_plugin(id).await
                    });
                },
            );
        })));
    }
    commands
}

/// What a plugin adds, whether it ships with the host, and what it says of itself.
fn host_facts(plugin: &w::Plugin) -> String {
    let part = |part: &buffa::EnumValue<Part>| match part.as_known()? {
        Part::Provider => Some("モデルの提供元"),
        Part::Mcp => Some("MCP サーバー"),
        Part::Agent => Some("外部エージェント"),
        Part::Hook => Some("フック"),
        Part::Unspecified => None,
    };
    let source = plugin.bundled.then_some("組み込み");
    let adds = plugin.parts.iter().filter_map(part);
    let mut facts = source
        .into_iter()
        .chain(adds)
        .collect::<Vec<_>>()
        .join("・");
    if !plugin.description.is_empty() {
        facts = format!("{facts}　{}", plugin.description);
    }
    facts
}

/// What a person answers to the settings a plugin of the host declares.
struct PluginForm {
    plugin: w::Plugin,
    settings: Declared,
}

impl PluginForm {
    fn new(plugin: &w::Plugin) -> Self {
        let field = |setting: &w::PluginSetting| {
            let mut field = (*setting.field).clone();
            if is_saved_secret(setting) {
                field.description += " 保存済みです。空のままなら変わりません。";
            }
            field
        };
        let settings = plugin.settings.iter();
        let saved = settings
            .clone()
            .map(|setting| (setting.field.key.clone(), setting.value.clone()));
        Self {
            settings: Declared::of(saved.collect(), Some(settings.map(field).collect())),
            plugin: plugin.clone(),
        }
    }

    /// What to change: every setting as it stands now, where one that is back at
    /// its default is cleared. What a secret is never comes back, so one that was
    /// left alone is not mentioned.
    fn change(&self) -> w::PluginChange {
        let mut settings = self.settings.values();
        for setting in &self.plugin.settings {
            if setting.field.r#type != Type::Secret {
                settings.entry(setting.field.key.clone()).or_default();
            }
        }
        w::PluginChange {
            id: self.plugin.id.clone(),
            settings,
            ..Default::default()
        }
    }
}

impl Editor for PluginForm {
    fn title(&self) -> SharedString {
        format!("{}の設定", self.plugin.label).into()
    }

    fn fields(form: &mut Fields<'_, '_, Self>) {
        form.declared(|form| &mut form.settings);
    }

    fn save(&self, cx: &App) -> Answer<()> {
        let change = self.change();
        order(cx, async move |clients| {
            clients.settings.put_plugin(change).await
        })
    }
}

/// One plugin of this desktop: where it stands, and its switch.
fn device_row(row: &Row) -> SettingItem {
    let title = format!("{}  {}", row.name, row.version);
    let facts = device_facts(row);
    let on = !matches!(row.standing, Standing::Off(_));
    let row = Rc::new(row.clone());
    let field = SettingField::render(move |_, _, cx| {
        let id = &row.id;
        let fetching = Desk::of(cx).plugins.fetching.borrow().clone();
        let fetching = fetching.filter(|fetching| fetching.plugin == *id);
        let fetching = fetching.map(|fetching| {
            let line = div().h_flex().gap_2().text_xs().child(fetching.to_string());
            let stop = button(format!("device-plugin-stop-{id}"), &row.name, "取り消す");
            line.child(stop.on_click(move |_, _, _| fetching.stop()))
        });
        let change = Change::Enable(id.clone(), !on);
        let switch = Switch::new(SharedString::from(format!("device-plugin-{id}")))
            .checked(on)
            .accessibility_label(row.name.clone())
            .on_change(move |_, _, cx| Desk::of(cx).plugins.change(change.clone()));
        let added = (row.source == Source::User).then(|| {
            let removed = row.clone();
            more(&format!("device-{id}"), &row.name, move || {
                vec![unregister(&removed)]
            })
        });
        div()
            .h_flex()
            .gap_2()
            .children(fetching)
            .child(switch)
            .children(added)
    });
    SettingItem::new(title, field).description(facts)
}

/// The command that takes a plugin a person added off this desktop's list.
fn unregister(row: &Rc<Row>) -> PopupMenuItem {
    let unregister = PopupMenuItem::new("登録解除").icon(Icon::Trash).danger();
    unregister.on_click(on(row, |row, cx| {
        let (id, name) = (row.id.clone(), row.name.clone());
        confirm(
            "追加した端末プラグインの登録を解除しますか？",
            name,
            "解除する",
            cx,
            move |cx| Desk::of(cx).plugins.change(Change::Remove(id.clone())),
        );
    }))
}

/// Where a plugin came from, why it cannot run, and what switching it on fetches.
fn device_facts(row: &Row) -> String {
    let source = match row.source {
        Source::Bundled => "組み込み",
        Source::User => "ユーザー",
        Source::Launch => "この起動だけ",
    };
    match &row.standing {
        Standing::Off(None) | Standing::On(None) => source.to_owned(),
        Standing::Off(Some(fetches)) => format!("{source}　{fetches}"),
        Standing::On(Some(reason)) => format!("{source}・使えません（{reason}）"),
        Standing::Failed(reason) => format!("{source}・読み込み失敗（{reason}）"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A text saved at the value it falls back to looks untouched, so the change
    /// has to clear it; a secret never comes back, so an empty line sends nothing.
    #[test]
    fn a_default_setting_is_cleared_and_an_untouched_secret_is_not_sent() {
        let setting = |key: &str, r#type: Type, value: &str| {
            let field = w::SettingField {
                key: key.into(),
                r#type: r#type.into(),
                default_value: value.into(),
                ..Default::default()
            };
            w::PluginSetting {
                field: Some(field).into(),
                value: value.into(),
                configured: true,
                ..Default::default()
            }
        };
        let plugin = w::Plugin {
            settings: vec![
                setting("engine", Type::Text, "/asr"),
                setting("key", Type::Secret, ""),
            ],
            ..Default::default()
        };
        let mut form = PluginForm::new(&plugin);
        let sent = |said: &[(&str, &str)]| -> w::SettingValues {
            let said = said
                .iter()
                .map(|(key, value)| ((*key).into(), (*value).into()));
            said.collect()
        };
        assert_eq!(form.change().settings, sent(&[("engine", "")]));
        *form.settings.answer("key") = "new".into();
        assert_eq!(
            form.change().settings,
            sent(&[("engine", ""), ("key", "new")])
        );
    }

    /// The zip of a folder names its files from the folder, so the host unpacks
    /// the manifest at the top of the archive.
    #[test]
    fn a_folder_is_zipped_with_relative_names() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let inside = folder.path();
        assert!(zip_folder(inside).is_err(), "it is no plugin yet");
        std::fs::write(inside.join("plugin.json"), "{}")?;
        std::fs::create_dir(inside.join("bin"))?;
        std::fs::write(inside.join("bin").join("tool"), "#!/bin/sh")?;
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(zip_folder(inside)?))?;
        assert_eq!(archive.len(), 2);
        assert!(archive.by_name("bin/tool").is_ok());
        let manifest = std::io::read_to_string(archive.by_name("plugin.json")?)?;
        assert_eq!(manifest, "{}");
        Ok(())
    }

    /// The line under a plugin's name says where it came from, why it cannot run
    /// when it cannot, and what switching it on would fetch.
    #[test]
    fn a_plugin_says_where_it_came_from_and_why_it_cannot_run() {
        for (standing, expected) in [
            (Standing::Off(None), "組み込み"),
            (
                Standing::Off(Some("有効にすると tool を取得します。".into())),
                "組み込み　有効にすると tool を取得します。",
            ),
            (Standing::On(None), "組み込み"),
            (
                Standing::On(Some("サーバーが止まりました".into())),
                "組み込み・使えません（サーバーが止まりました）",
            ),
            (
                Standing::Failed("窓を読めません".into()),
                "組み込み・読み込み失敗（窓を読めません）",
            ),
        ] {
            let row = Row {
                id: "computer-use".into(),
                name: "画面操作".into(),
                version: "1.0.0".into(),
                source: Source::Bundled,
                standing,
            };
            assert_eq!(device_facts(&row), expected);
        }
    }
}
