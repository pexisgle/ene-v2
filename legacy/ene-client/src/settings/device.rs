//! `この端末`: what this device watches and says, and what the companions may use
//! of it.

use super::{
    controls::{Pick, action, pick},
    host, prefer, tell,
};
use crate::{desktop::Desk, preferences::Preferences};
use ene_rpc as w;
use gpui::{
    App,
    component::setting::{SettingField, SettingGroup, SettingItem},
};

pub(super) fn groups(cx: &App) -> Vec<SettingGroup> {
    let desk = Desk::of(cx);
    let mut senses = SettingGroup::new()
        .title("見守りと読み上げ")
        .item(eyes(cx))
        .item(SettingItem::new(
            "読み上げ",
            preference(|now| now.speaker, |next, on| next.speaker = on),
        ));
    if desk.managed {
        senses = senses.item(
            SettingItem::new(
                "ホストも一緒に終了",
                preference(
                    |now| now.stop_host_on_exit,
                    |next, on| next.stop_host_on_exit = on,
                ),
            )
            .description("オフにすると、ene を終了してもホストは動き続けます。"),
        );
    }
    let folder = SettingGroup::new()
        .title("作業フォルダー")
        .item(workspace(cx));
    let mut groups = vec![senses, folder];
    let host = host(cx);
    if host.connected() {
        let declared = host
            .snapshot
            .devices
            .iter()
            .find(|device| device.id == host.device);
        groups.extend(declared.into_iter().flat_map(grants));
    }
    groups
}

/// A switch for one of this device's preferences.
fn preference(
    now: fn(&Preferences) -> bool,
    set: fn(&mut Preferences, bool),
) -> SettingField<bool> {
    SettingField::switch(
        move |cx| now(&Desk::of(cx).preferences.get()),
        move |on, cx| prefer(cx, |next| set(next, on)),
    )
}

fn eyes(cx: &App) -> SettingItem {
    let on = Desk::of(cx).preferences.get().eyes;
    let sent = if ene_platform_os::capture::available() {
        "オンの間、活動情報をモデルの提供元に送ります。画像対応モデルには画面の画像も送ります。"
    } else {
        "オンの間、ウィンドウと活動情報を、設定されたモデルの提供元に送ります。"
    };
    SettingItem::new(
        "目の見守り",
        preference(|now| now.eyes, |next, on| next.eyes = on),
    )
    .description(sent)
    .disabled(!on && !host(cx).sees)
}

fn workspace(cx: &App) -> SettingItem {
    let folder = Desk::of(cx).preferences.get().workspace.clone();
    let folder = folder.map_or_else(
        || "既定のフォルダー".to_owned(),
        |path| path.display().to_string(),
    );
    action(
        "コンパニオンが作業する場所",
        "フォルダーを選ぶ",
        |cx| {
            pick(
                Pick::Folder,
                "作業フォルダーを選ぶ",
                cx,
                |path, cx| {
                    prefer(cx, |next| next.workspace = Some(path));
                },
            );
        },
    )
    .description(folder)
}

/// Something the companions may be allowed to use of a device: a tool, or every
/// tool of one source.
struct Grant {
    /// What the host knows it by.
    name: String,
    title: String,
    source: String,
    granted: bool,
}

/// What `device` offers, one switch for each thing that is allowed on its own,
/// under the source it comes from.
fn grants(device: &w::Device) -> Vec<SettingGroup> {
    let offered = offered(&device.capabilities);
    let mut sources: Vec<&str> = Vec::new();
    for grant in &offered {
        if !sources.contains(&grant.source.as_str()) {
            sources.push(&grant.source);
        }
    }
    let group = |source: &str| {
        let from_here = offered.iter().filter(|grant| grant.source == source);
        SettingGroup::new()
            .title(format!("使わせる機能: {source}"))
            .items(from_here.map(|grant| allow(&device.id, grant)))
    };
    sources.into_iter().map(group).collect()
}

fn allow(device: &str, grant: &Grant) -> SettingItem {
    let (granted, title) = (grant.granted, grant.title.clone());
    let change = w::CapabilityGrant {
        device_id: device.to_owned(),
        name: grant.name.clone(),
        ..Default::default()
    };
    let field = SettingField::switch(
        move |_| granted,
        move |granted, cx| {
            let change = w::CapabilityGrant {
                granted,
                ..change.clone()
            };
            tell(cx, async move |clients| {
                clients.device.set_capability(change).await
            });
        },
    );
    SettingItem::new(title, field)
}

/// What a device's declaration lets a person allow. The tools of a group are
/// allowed together, so the group stands for them and reads as their source.
fn offered(capabilities: &[w::DeviceCapability]) -> Vec<Grant> {
    let mut offered: Vec<Grant> = Vec::new();
    for entry in capabilities {
        let Some(tool) = entry.capability.as_option() else {
            continue;
        };
        let (name, title) = if tool.group.is_empty() {
            (&tool.name, &tool.title)
        } else {
            (&tool.group, &tool.source)
        };
        if offered.iter().any(|grant| grant.name == *name) {
            continue;
        }
        offered.push(Grant {
            name: name.clone(),
            title: if title.is_empty() { name } else { title }.clone(),
            source: tool.source.clone(),
            granted: entry.granted,
        });
    }
    offered
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str, group: &str, title: &str, source: &str) -> w::DeviceCapability {
        w::DeviceCapability {
            capability: Some(w::Capability {
                name: name.into(),
                group: group.into(),
                title: title.into(),
                source: source.into(),
                ..Default::default()
            })
            .into(),
            granted: true,
            ..Default::default()
        }
    }

    /// Allowing a group allows every tool of it, so its switch reads as where the
    /// tools come from and not as the first tool it happens to list.
    #[test]
    fn a_group_of_tools_is_allowed_with_one_switch() {
        let offered = offered(&[
            tool("body.look_at", "", "アバターの視線を動かす", "本体"),
            tool("plugin.foo.click", "plugin.foo", "click", "画面操作"),
            tool("plugin.foo.type", "plugin.foo", "type", "画面操作"),
            // A device that names no source leaves the group's own name.
            tool("plugin.bar.wave", "plugin.bar", "wave", ""),
        ]);
        let read: Vec<_> = offered
            .iter()
            .map(|grant| (grant.name.as_str(), grant.title.as_str()))
            .collect();
        assert_eq!(
            read,
            [
                ("body.look_at", "アバターの視線を動かす"),
                ("plugin.foo", "画面操作"),
                ("plugin.bar", "plugin.bar"),
            ]
        );
    }
}
