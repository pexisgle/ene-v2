use super::*;

pub(super) fn render(
    settings: &Settings,
    snapshot: &w::Snapshot,
    active_companion: &str,
    cx: &Context<Window>,
) -> impl IntoElement {
    let theme = Theme::strawberry_milk();
    let companions = snapshot.companions.iter().map(|companion| {
        let id = companion.id.clone();
        let name = companion.name.clone();
        let revision = companion.revision;
        let rename_target = companion.clone();
        let is_current = companion.id == active_companion;
        let char_name = snapshot
            .characters
            .iter()
            .find(|c| c.id == companion.character_id)
            .map(|c| c.profile.name.as_str())
            .unwrap_or("未設定");
        div()
            .p_3()
            .rounded_xl()
            .bg(theme.bg_surface)
            .border_1()
            .border_color(if is_current {
                theme.accent
            } else {
                theme.border
            })
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .font_weight(gpui::FontWeight::BOLD)
                                    .child(companion.name.clone()),
                            )
                            .when(is_current, |row| {
                                row.child(
                                    div()
                                        .px_2()
                                        .py_0p5()
                                        .rounded_full()
                                        .bg(theme.accent_soft)
                                        .text_color(theme.accent_soft_fg)
                                        .text_xs()
                                        .child("表示中"),
                                )
                            }),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.ink_muted)
                            .child(format!("キャラクター: {char_name}")),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        Button::new(format!("companion-rename-{id}"))
                            .label("名前を変更")
                            .on_click(cx.listener(move |window, _, w, cx| {
                                let editor = window.editor();
                                editor.companion = rename_target.clone();
                                editor.open(
                                    Form::Companion,
                                    [FieldSpec::line("名前", rename_target.name.clone())],
                                    w,
                                    cx,
                                );
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new(format!("companion-remove-{id}"))
                            .label("削除")
                            .danger()
                            .on_click(cx.listener(move |owner, _, window, cx| {
                                let title = format!("コンパニオン「{name}」を削除しますか？");
                                owner.confirm_action(
                                    (
                                        &title,
                                        Some("このコンパニオンの会話履歴も参照できなくなります。"),
                                        "削除",
                                    ),
                                    Action::DeleteCompanion(w::DeleteRequest {
                                        id: id.clone(),
                                        mutation: mutation(revision),
                                        ..Default::default()
                                    }),
                                    window,
                                    cx,
                                );
                            })),
                    ),
            )
    });

    let characters = snapshot.characters.iter().map(|character| {
        let id = character.id.clone();
        let char_name = character.profile.name.clone();
        let revision = character.revision;
        let edit = character.clone();
        let make = character.clone();
        let export = character.clone();
        let in_use = snapshot
            .companions
            .iter()
            .any(|companion| companion.character_id == character.id);
        let preferred_model = snapshot
            .companions
            .iter()
            .find(|companion| companion.character_id == character.id)
            .or_else(|| snapshot.companions.first())
            .and_then(|companion| {
                companion
                    .models
                    .iter()
                    .find(|model| model.role == Role::Dialogue)
            })
            .cloned();
        let preview = character.profile.clone();
        div()
            .p_3()
            .rounded_xl()
            .bg(theme.bg_surface)
            .border_1()
            .border_color(theme.border)
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .font_weight(gpui::FontWeight::BOLD)
                            .child(character.profile.name.clone()),
                    )
                    .child(div().text_xs().text_color(theme.ink_muted).child(
                        if character.avatar.is_empty() {
                            "アバター未設定".to_owned()
                        } else {
                            format!("VRM: {}", character.avatar)
                        },
                    )),
            )
            .when(!character.profile.persona.is_empty(), |card| {
                card.child(
                    div()
                        .text_xs()
                        .text_color(theme.ink_muted)
                        .child(character.profile.persona.clone()),
                )
            })
            .child(
                div()
                    .flex()
                    .gap_2()
                    .flex_wrap()
                    .child(
                        Button::new(format!("{id}-character"))
                            .label("編集")
                            .on_click(cx.listener(move |window, _, w, cx| {
                                window.editor().edit_character(edit.clone(), w, cx);
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new(format!("{id}-new-companion"))
                            .label("コンパニオンを作成")
                            .on_click(cx.listener(move |window, _, w, cx| {
                                let editor = window.editor();
                                editor.companion = w::Companion {
                                    character_id: make.id.clone(),
                                    ..Default::default()
                                };
                                editor.open(
                                    Form::Companion,
                                    [FieldSpec::line("名前", make.profile.name.clone())],
                                    w,
                                    cx,
                                );
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new(format!("{id}-export"))
                            .label("書き出し")
                            .on_click(cx.listener(move |window, _, w, cx| {
                                let editor = window.editor();
                                editor.character = export.clone();
                                editor.export_profile = true;
                                editor.export_avatar = true;
                                editor.export_voice = true;
                                editor.open(
                                    Form::Package,
                                    [FieldSpec::line("保存先ファイルパス", String::new())],
                                    w,
                                    cx,
                                );
                                cx.notify();
                            })),
                    )
                    .when(preferred_model.is_some(), |row| {
                        row.child(
                            Button::new(format!("{id}-preview"))
                                .label("応答を試す")
                                .on_click(cx.listener(move |window, _, _, cx| {
                                    if let Some(model) = &preferred_model {
                                        window.apply_settings(
                                            Action::Preview(w::PreviewRequest {
                                                profile: preview.clone(),
                                                model: Some(model.clone()).into(),
                                                input: "初対面です。簡単に自己紹介をお願いします。"
                                                    .into(),
                                                ..Default::default()
                                            }),
                                            cx,
                                        );
                                    }
                                })),
                        )
                    })
                    .child(
                        Button::new(format!("{id}-character-delete"))
                            .label("削除")
                            .danger()
                            .disabled(in_use)
                            .on_click(cx.listener(move |owner, _, window, cx| {
                                let title = format!("キャラクター「{char_name}」を削除しますか？");
                                owner.confirm_action(
                                    (&title, None, "削除"),
                                    Action::DeleteCharacter(w::DeleteRequest {
                                        id: id.clone(),
                                        mutation: mutation(revision),
                                        ..Default::default()
                                    }),
                                    window,
                                    cx,
                                );
                            })),
                    ),
            )
    });

    div()
        .flex()
        .flex_col()
        .gap_4()
        .child(
            div()
                .flex()
                .flex_col()
                .gap_2()
                .child(section("コンパニオン", div()))
                .children(companions),
        )
        .when(!settings.preview_reply.is_empty(), |view| {
            view.child(
                div()
                    .p_3()
                    .rounded_xl()
                    .bg(theme.accent_soft)
                    .border_1()
                    .border_color(theme.border)
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(gpui::FontWeight::BOLD)
                            .text_color(theme.accent_soft_fg)
                            .child("応答プレビュー"),
                    )
                    .child(div().text_sm().child(settings.preview_reply.clone())),
            )
        })
        .child(
            div()
                .flex()
                .flex_col()
                .gap_2()
                .child(section(
                    "キャラクター",
                    div()
                        .flex()
                        .gap_2()
                        .child(
                            Button::new("import")
                                .label("取り込み")
                                .on_click(cx.listener(|window, _, w, cx| {
                                    let editor = window.editor();
                                    editor.character.id.clear();
                                    editor.open(
                                        Form::Package,
                                        [FieldSpec::line("パッケージファイルパス", String::new())],
                                        w,
                                        cx,
                                    );
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new("new-character")
                                .label("追加")
                                .primary()
                                .on_click(cx.listener(|window, _, w, cx| {
                                    window
                                        .editor()
                                        .edit_character(w::Character::default(), w, cx);
                                    cx.notify();
                                })),
                        ),
                ))
                .children(characters),
        )
}
