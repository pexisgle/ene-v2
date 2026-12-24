//! `ホスト`: which host this desktop uses, and what the host remembers.

use super::{
    complain,
    controls::action,
    fields::Fields,
    host,
    sheet::{Editor, confirm, edit},
    tell,
};
use crate::{
    desktop::Desk,
    host::Answer,
    ui::{TagVariant, pill},
};
use anyhow::Result;
use ene_rpc::{self as w, HostTarget};
use futures_util::FutureExt as _;
use gpui::{
    App, ParentElement as _, SharedString, Styled as _,
    base::StyledExt as _,
    component::{
        button::Button,
        setting::{SettingField, SettingGroup, SettingItem},
    },
    div,
};

pub(super) fn groups(cx: &App) -> Vec<SettingGroup> {
    let connected = host(cx).connected();
    let mut groups = vec![
        SettingGroup::new()
            .title("接続")
            .item(status(cx))
            .item(target(cx)),
    ];
    if connected {
        groups.push(SettingGroup::new().title("データの消去").item(erase()));
    }
    groups
}

fn status(cx: &App) -> SettingItem {
    let host = host(cx);
    let version = host.snapshot.host_version.clone();
    let (tone, label) = if host.connected() {
        (TagVariant::Success, format!("接続中（v{version}）"))
    } else {
        (TagVariant::Warning, "未接続・自動で再接続します".to_owned())
    };
    let pill = move || pill(tone, label.clone());
    SettingItem::new("状態", SettingField::render(move |_, _, _| pill()))
}

/// The host the person saved, or the one on this machine.
fn target(cx: &App) -> SettingItem {
    let remote = Desk::of(cx).remote.watch().borrow().clone();
    let saved = remote.is_some();
    let field = SettingField::render(move |_, _, _| {
        let back = Button::new("host-local")
            .label("この端末のホストに戻す")
            .on_click(|_, _, cx| {
                if Desk::of(cx).remote.save(None).is_err() {
                    complain("接続先を保存できませんでした。", cx);
                }
            });
        div()
            .h_flex()
            .gap_2()
            .children(saved.then_some(back))
            .child(
                Button::new("host-remote")
                    .label("別のホストを使う")
                    .on_click(|_, _, cx| edit(HostTarget::default(), cx)),
            )
    });
    let now = remote.unwrap_or_else(|| "この端末のホスト".to_owned());
    SettingItem::new("使うホスト", field).description(now)
}

fn erase() -> SettingItem {
    action("会話・作業履歴と記憶", "消去する", |cx| {
        let remote = Desk::of(cx).remote.watch().borrow().clone();
        let host = remote.unwrap_or_else(|| "この端末のホスト".to_owned());
        confirm(
            "会話・作業履歴と記憶を消去しますか？",
            format!("{host} の全コンパニオンの会話・作業履歴、記憶、スキルを消去します。実行中の作業は止まります。消去した内容は復元できません。"),
            "消去する",
            cx,
            |cx| {
                tell(cx, async |clients| {
                    clients.settings.erase_history(w::Empty::default()).await
                });
            },
        );
    })
    .description("全コンパニオンの会話・作業履歴、記憶、スキルを消去します。")
}

/// The host somewhere else to use instead of the one on this machine.
impl Editor for HostTarget {
    fn title(&self) -> SharedString {
        "別のホストを使う".into()
    }

    fn fields(form: &mut Fields<'_, '_, Self>) {
        form.line(
            "ホストの URL",
            "例: https://example.com/rpc。起動時に接続ファイルを指定したときは、そちらを使います。",
            |host| &mut host.endpoint,
        );
        form.secret("認証トークン", "", |host| &mut host.token);
    }

    fn save(&self, cx: &App) -> Answer<()> {
        let saved = usable(self).and_then(|()| {
            let saved = Desk::of(cx).remote.save(Some(self));
            saved.map_err(|_| "接続先を保存できませんでした。")
        });
        std::future::ready(saved.map_err(Into::into)).boxed()
    }
}

/// Whether a host can be reached as `target` says. A token must not travel over
/// an open line.
fn usable(target: &HostTarget) -> Result<(), &'static str> {
    if !w::is_remote_endpoint(&target.endpoint) {
        return Err("HTTPS のホスト URL を /rpc まで入力してください。");
    }
    if target.token.is_empty() {
        return Err("認証トークンを入力してください。");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_host_is_named_by_a_whole_address_and_a_token() {
        for (endpoint, token, accepted) in [
            ("http://example.com/rpc", "token", false),
            ("https://example.com", "token", false),
            ("https://example.com/rpc", "", false),
            ("https://example.com/rpc", "token", true),
        ] {
            let target = HostTarget {
                endpoint: endpoint.into(),
                token: token.into(),
            };
            assert_eq!(usable(&target).is_ok(), accepted, "{endpoint} {token}");
        }
    }
}
