use super::*;

fn role_fallback_label(role: Role, companion: &w::Companion) -> &'static str {
    let has = |r: Role| companion.models.iter().any(|m| m.role == r);
    match role {
        Role::Work if has(Role::Dialogue) => "フォールバック: 対話モデル",
        Role::Perception | Role::Reflection if has(Role::Dialogue) => "フォールバック: 対話モデル",
        Role::Policy if has(Role::Work) => "フォールバック: 作業モデル",
        Role::Policy if has(Role::Dialogue) => "フォールバック: 対話モデル",
        _ => "未割り当て",
    }
}

pub(super) fn render(
    settings: &Settings,
    snapshot: &w::Snapshot,
    companion_id: &str,
    cx: &Context<Window>,
) -> impl IntoElement {
    let theme = Theme::strawberry_milk();
    let companion = snapshot
        .companions
        .iter()
        .find(|row| row.id == companion_id)
        .cloned();

    let role_overview = companion.as_ref().map(|comp| {
        let rows = ROLES.iter().copied().map(|(role, label)| {
            let assigned = comp.models.iter().find(|m| m.role == role);
            let summary = if let Some(sel) = assigned {
                let provider_name = settings
                    .data
                    .connections
                    .iter()
                    .find(|c| c.id == sel.connection_id)
                    .map(|c| c.name.as_str())
                    .unwrap_or(&sel.connection_id);
                format!("{provider_name} / {}", sel.model)
            } else {
                role_fallback_label(role, comp).to_owned()
            };
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .py_1()
                .border_b_1()
                .border_color(theme.border)
                .child(
                    div()
                        .text_xs()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .w(px(96.0))
                        .child(label),
                )
                .child(
                    div()
                        .flex_1()
                        .text_xs()
                        .text_color(if assigned.is_some() {
                            theme.ink
                        } else {
                            theme.ink_muted
                        })
                        .child(summary),
                )
        });
        div()
            .p_3()
            .rounded_xl()
            .bg(theme.bg_surface)
            .border_1()
            .border_color(theme.border)
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .text_sm()
                    .font_weight(gpui::FontWeight::BOLD)
                    .mb_1()
                    .child(format!("用途ごとのモデル割り当て（{}）", comp.name)),
            )
            .children(rows)
    });

    let providers = settings.data.connections.iter().map(|connection| {
        let id = connection.id.clone();
        let name = connection.name.clone();
        let revision = connection.revision;
        let is_mcp = is_mcp(connection.kind.as_known());
        let is_voicevox = connection.kind == w::ProviderKind::Voicevox;
        let is_search = connection.kind == w::ProviderKind::Search;
        let accepts_secret = connection.credential_env.is_none()
            && (connection.kind != w::ProviderKind::McpStdio
                || !connection.secret_env_var.trim().is_empty());
        let for_edit = connection.clone();
        let for_secret = connection.clone();
        let for_model = connection.clone();
        let companion = companion.clone();
        let description = match connection.kind.as_known() {
            Some(w::ProviderKind::McpStdio) => {
                if connection.args.is_empty() {
                    connection.command.clone()
                } else {
                    format!("{} {}", connection.command, connection.args.join(" "))
                }
            }
            _ => connection.endpoint.clone(),
        };
        div()
            .flex()
            .flex_col()
            .p_3()
            .gap_2()
            .rounded_xl()
            .bg(theme.bg_surface)
            .border_1()
            .border_color(theme.border)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .font_weight(gpui::FontWeight::BOLD)
                            .child(connection.name.clone()),
                    )
                    .child(
                        div()
                            .px_2()
                            .py_0p5()
                            .rounded_full()
                            .text_xs()
                            .bg(if connection.enabled {
                                theme.mint_soft
                            } else {
                                theme.bg_blush
                            })
                            .text_color(if connection.enabled {
                                theme.mint_fg
                            } else {
                                theme.ink_muted
                            })
                            .child(if connection.enabled {
                                "有効"
                            } else {
                                "無効"
                            }),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme.ink_muted)
                    .child(description),
            )
            .when(!connection.send_data.is_empty(), |row| {
                row.child(
                    div()
                        .text_xs()
                        .text_color(theme.ink_muted)
                        .child(format!("送信データ · {}", connection.send_data.join(" / "))),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .child(
                        Button::new(format!("{id}-edit"))
                            .label("編集")
                            .on_click(cx.listener(move |window, _, w, cx| {
                                window.editor().edit_provider(for_edit.clone(), w, cx);
                                cx.notify();
                            })),
                    )
                    .when(accepts_secret, |row| {
                        row.child(
                            Button::new(format!("{id}-secret"))
                                .label(if connection.credential_configured {
                                    "認証情報を変更"
                                } else {
                                    "認証情報を登録"
                                })
                                .on_click(cx.listener(move |window, _, w, cx| {
                                    let editor = window.editor();
                                    editor.connection = for_secret.clone();
                                    editor.open(
                                        Form::Credential,
                                        [FieldSpec::masked(
                                            "API キー / シークレット",
                                            String::new(),
                                        )],
                                        w,
                                        cx,
                                    );
                                    cx.notify();
                                })),
                        )
                    })
                    .when(is_search, |row| {
                        row.child(action(
                            format!("{id}-probe-search"),
                            "接続を確認",
                            Action::Probe(w::ProbeRequest {
                                connection_id: id.clone(),
                                ..Default::default()
                            }),
                            cx,
                        ))
                    })
                    .when(!is_search, |row| {
                        row.child(action(
                            format!("{id}-probe"),
                            if is_mcp {
                                "MCP ツールを取得"
                            } else if is_voicevox {
                                "話者一覧を取得"
                            } else {
                                "モデル一覧を取得"
                            },
                            if is_mcp {
                                Action::McpTools(id.clone())
                            } else {
                                Action::Models(id.clone())
                            },
                            cx,
                        ))
                    })
                    .when(!is_mcp && !is_search, |row| {
                        row.children(
                            companion
                                .as_ref()
                                .into_iter()
                                .flat_map(|companion| &companion.models)
                                .filter(|selection| selection.connection_id == id)
                                .cloned()
                                .map(|model| {
                                    let role = ROLES
                                        .iter()
                                        .find(|(role, _)| model.role == *role)
                                        .map_or("用途", |(_, name)| *name);
                                    action(
                                        format!(
                                            "{id}-probe-{}",
                                            model
                                                .role
                                                .as_known()
                                                .map_or("unknown".to_owned(), |role| format!(
                                                    "{role:?}"
                                                ))
                                        ),
                                        format!("{role}を確認"),
                                        Action::Probe(w::ProbeRequest {
                                            connection_id: id.clone(),
                                            voice: companion
                                                .as_ref()
                                                .and_then(|companion| {
                                                    snapshot.characters.iter().find(|character| {
                                                        character.id == companion.character_id
                                                    })
                                                })
                                                .map_or_else(String::new, |character| {
                                                    character.voice.clone()
                                                }),
                                            model: Some(model).into(),
                                            ..Default::default()
                                        }),
                                        cx,
                                    )
                                }),
                        )
                    })
                    .when(companion.is_some() && !is_search && !is_mcp, |row| {
                        row.child(
                            Button::new(format!("{id}-assign"))
                                .label("用途を割り当て")
                                .on_click(cx.listener(move |window, _, w, cx| {
                                    if let Some(companion) = &companion {
                                        let editor = window.editor();
                                        editor.companion = companion.clone();
                                        editor.connection = for_model.clone();
                                        editor.open(
                                            Form::Role,
                                            [FieldSpec::line("モデル ID", String::new())],
                                            w,
                                            cx,
                                        );
                                        cx.notify();
                                    }
                                })),
                        )
                    })
                    .child(
                        Button::new(format!("{id}-delete"))
                            .label("削除")
                            .danger()
                            .on_click(cx.listener(move |owner, _, window, cx| {
                                let title = format!("接続先「{name}」を削除しますか？");
                                owner.confirm_action(
                                    (
                                        &title,
                                        Some("保存済みの認証情報も同時に削除されます。"),
                                        "削除",
                                    ),
                                    Action::DeleteConnection(w::DeleteRequest {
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
            .gap_3()
            .children(role_overview)
            .child(section(
                "プロバイダー・検索・MCP 接続",
                Button::new("new-provider")
                    .label("追加")
                    .primary()
                    .on_click(cx.listener(|window, _, w, cx| {
                        window.editor().edit_provider(
                            w::Connection {
                                enabled: true,
                                ..Default::default()
                            },
                            w,
                            cx,
                        );
                        cx.notify();
                    })),
            ))
            .children(providers)
            .when(!settings.mcp_tools.is_empty(), |view| {
                let chips = settings.mcp_tools.iter().cloned().map(|tool| {
                    Button::new(format!("mcp-chip-{tool}"))
                        .label(tool.clone())
                        .on_click(cx.listener(move |owner, _, window, cx| {
                            let editor = owner.editor();
                            if matches!(editor.form, Some(Form::Provider))
                                && let Some((_, field)) = editor.fields.get(7)
                            {
                                let current = field.text(cx);
                                let mut list: Vec<String> = current
                                    .split(',')
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_owned)
                                    .collect();
                                if let Some(pos) = list.iter().position(|item| item == &tool) {
                                    list.remove(pos);
                                } else {
                                    list.push(tool.clone());
                                }
                                field.set(list.join(", "), window, cx);
                                cx.notify();
                            }
                        }))
                });
                view.child(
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
                                .text_xs()
                                .font_weight(gpui::FontWeight::BOLD)
                                .child(format!(
                                    "取得した MCP ツール（{} 件・編集中にクリックで許可リストに追加/解除）",
                                    settings.mcp_tools.len()
                                )),
                        )
                        .child(div().flex().flex_wrap().gap_1().children(chips)),
                )
            })
            .when(!settings.models.is_empty(), |view| {
                let chips = settings.models.iter().take(48).cloned().map(|model_id| {
                    Button::new(format!("model-chip-{model_id}"))
                        .label(model_id.clone())
                        .on_click(cx.listener(move |owner, _, window, cx| {
                            let editor = owner.editor();
                            if matches!(editor.form, Some(Form::Role))
                                && let Some((_, field)) = editor.fields.first()
                            {
                                field.set(model_id.clone(), window, cx);
                                cx.notify();
                            }
                        }))
                });
                view.child(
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
                                .text_xs()
                                .font_weight(gpui::FontWeight::BOLD)
                                .child(format!(
                                    "取得したモデル / 話者一覧（{} 件・用途割当フォーム編集中にクリックで選択）",
                                    settings.models.len()
                                )),
                        )
                        .child(div().flex().flex_wrap().gap_1().children(chips)),
                )
            })
}

pub(super) fn is_mcp(kind: Option<w::ProviderKind>) -> bool {
    matches!(
        kind,
        Some(w::ProviderKind::McpHttp | w::ProviderKind::McpStdio)
    )
}
