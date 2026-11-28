use super::*;

impl Settings {
    pub(super) fn form(&self, form: Form, cx: &Context<Window>) -> impl IntoElement {
        let theme = Theme::strawberry_milk();
        let providers = [
            (w::ProviderKind::OpenaiCompatible, "OpenAI 互換"),
            (w::ProviderKind::Native, "専用 API"),
            (w::ProviderKind::Voicevox, "VOICEVOX"),
            (w::ProviderKind::Search, "Web 検索"),
            (w::ProviderKind::McpHttp, "MCP HTTP"),
            (w::ProviderKind::McpStdio, "MCP stdio"),
            (w::ProviderKind::Plugin, "プラグイン"),
        ];
        let fields = self
            .fields
            .iter()
            .enumerate()
            .filter(|(index, _)| {
                if !matches!(form, Form::Provider) {
                    return true;
                }
                match self.provider {
                    w::ProviderKind::McpStdio => {
                        matches!(*index, 0 | 2 | 3 | 9 | 10 | 11 | 12)
                            || (*index == 7 && !self.all_mcp_tools)
                    }
                    w::ProviderKind::McpHttp => {
                        matches!(*index, 0 | 1 | 6 | 9 | 13 | 14)
                            || (*index == 7 && !self.all_mcp_tools)
                    }
                    w::ProviderKind::Plugin => matches!(*index, 0 | 1 | 4 | 5 | 6 | 9),
                    w::ProviderKind::Native => matches!(*index, 0 | 1 | 6 | 8 | 9),
                    w::ProviderKind::Search => matches!(*index, 0 | 1 | 6 | 8),
                    w::ProviderKind::Voicevox => matches!(*index, 0 | 1),
                    _ => matches!(*index, 0 | 1 | 6 | 8),
                }
            })
            .map(|(index, (label, field))| {
                let is_vrm = matches!(form, Form::Character) && index == 7;
                let is_folder = matches!(form, Form::Plugin | Form::ClientPlugin) && index == 0;
                let is_pkg_path = matches!(form, Form::Package) && index == 0;
                let is_export = is_pkg_path && !self.character.id.is_empty();
                let export_name = format!(
                    "{}.ene-character.json",
                    if self.character.id.is_empty() {
                        "character"
                    } else {
                        &self.character.id
                    }
                );
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(div().text_xs().text_color(theme.ink_muted).child(*label))
                            .when(is_vrm, |row| {
                                row.child(
                                    div()
                                        .flex()
                                        .gap_1()
                                        .child(
                                            Button::new("pick-vrm")
                                                .label("ファイルを選ぶ")
                                                .on_click(cx.listener(
                                                    move |owner, _, window, cx| {
                                                        owner.pick_path_for_field(
                                                            7,
                                                            gpui::PathPromptOptions {
                                                                files: true,
                                                                directories: false,
                                                                multiple: false,
                                                                prompt: Some(
                                                                    "VRM ファイルを選ぶ".into(),
                                                                ),
                                                            },
                                                            window,
                                                            cx,
                                                        );
                                                    },
                                                )),
                                        )
                                        .child(
                                            Button::new("reset-vrm").label("標準に戻す").on_click(
                                                cx.listener(|owner, _, window, cx| {
                                                    owner.editor().set_field_value(
                                                        7,
                                                        "assets/ENE.vrm".into(),
                                                        window,
                                                        cx,
                                                    );
                                                    cx.notify();
                                                }),
                                            ),
                                        ),
                                )
                            })
                            .when(is_folder, |row| {
                                row.child(
                                    Button::new("pick-plugin-dir")
                                        .label("フォルダーを選ぶ")
                                        .on_click(cx.listener(|owner, _, window, cx| {
                                            owner.pick_path_for_field(
                                                0,
                                                gpui::PathPromptOptions {
                                                    files: false,
                                                    directories: true,
                                                    multiple: false,
                                                    prompt: Some(
                                                        "プラグインのフォルダーを選ぶ".into(),
                                                    ),
                                                },
                                                window,
                                                cx,
                                            );
                                        })),
                                )
                            })
                            .when(is_pkg_path && !is_export, |row| {
                                row.child(
                                    Button::new("pick-import-file")
                                        .label("ファイルを選ぶ")
                                        .on_click(cx.listener(|owner, _, window, cx| {
                                            owner.pick_path_for_field(
                                                0,
                                                gpui::PathPromptOptions {
                                                    files: true,
                                                    directories: false,
                                                    multiple: false,
                                                    prompt: Some("パッケージファイルを選ぶ".into()),
                                                },
                                                window,
                                                cx,
                                            );
                                        })),
                                )
                            })
                            .when(is_export, |row| {
                                row.child(
                                    Button::new("pick-export-file")
                                        .label("保存先を選ぶ")
                                        .on_click(cx.listener(move |owner, _, window, cx| {
                                            owner.pick_save_path_for_field(
                                                0,
                                                export_name.clone(),
                                                window,
                                                cx,
                                            );
                                        })),
                                )
                            }),
                    )
                    .child(field.render())
            });

        div()
            .flex()
            .flex_col()
            .gap_2()
            .p_4()
            .bg(theme.bg_surface)
            .rounded_xl()
            .border_2()
            .border_color(theme.accent)
            .when(matches!(form, Form::Provider), |view| {
                view.child(
                    div()
                        .flex()
                        .gap_1()
                        .flex_wrap()
                        .children(providers.into_iter().map(|(kind, label)| {
                            Button::new(format!("kind-{label}"))
                                .label(label)
                                .when(self.provider == kind, Button::primary)
                                .on_click(cx.listener(move |window, _, _, cx| {
                                    window.editor().provider = kind;
                                    cx.notify();
                                }))
                        })),
                )
                .child(
                    div().flex().items_center().gap_2().child(
                        Button::new("provider-enabled")
                            .label(if self.connection.enabled {
                                "状態: 有効"
                            } else {
                                "状態: 無効"
                            })
                            .when(self.connection.enabled, Button::primary)
                            .on_click(cx.listener(|window, _, _, cx| {
                                let state = window.editor();
                                state.connection.enabled = !state.connection.enabled;
                                cx.notify();
                            })),
                    ),
                )
                .child(
                    div().flex().flex_wrap().gap_1().children(
                        crate::provider_choices::CHAT
                            .iter()
                            .chain(crate::provider_choices::SEARCH)
                            .chain(std::iter::once(&crate::provider_choices::VOICEVOX))
                            .filter(|preset| preset.kind == self.provider)
                            .map(|preset| {
                                Button::new(format!("preset-{}", preset.label))
                                    .label(preset.label)
                                    .on_click(cx.listener({
                                        let preset = *preset;
                                        move |owner, _, window, cx| {
                                            let settings = owner.editor();
                                            for (index, value) in [
                                                (0, preset.label),
                                                (1, preset.endpoint),
                                                (8, preset.adapter),
                                            ] {
                                                settings.set_field_value(
                                                    index,
                                                    value.to_owned(),
                                                    window,
                                                    cx,
                                                );
                                            }
                                            cx.notify();
                                        }
                                    }))
                            }),
                    ),
                )
            })
            .when(
                matches!(form, Form::Provider) && is_mcp(Some(self.provider)),
                |view| {
                    view.child(
                        Button::new("mcp-scope")
                            .label(if self.all_mcp_tools {
                                "ツール範囲: すべてのツールを公開"
                            } else {
                                "ツール範囲: 指定したツールだけ公開"
                            })
                            .on_click(cx.listener(|window, _, _, cx| {
                                let editor = window.editor();
                                editor.all_mcp_tools = !editor.all_mcp_tools;
                                cx.notify();
                            })),
                    )
                },
            )
            .when(matches!(form, Form::Role), |view| {
                view.child(
                    div()
                        .flex()
                        .gap_1()
                        .flex_wrap()
                        .children(ROLES.iter().copied().map(|(role, name)| {
                            Button::new(format!("role-{name}"))
                                .label(name)
                                .when(self.role == role, Button::primary)
                                .on_click(cx.listener(move |window, _, _, cx| {
                                    window.editor().role = role;
                                    cx.notify();
                                }))
                        })),
                )
            })
            .when(matches!(form, Form::Policy), |view| {
                view.child(
                    Button::new("full-access")
                        .label(if self.full_access {
                            "モード: FullAccess（高リスクも自動許可）"
                        } else {
                            "モード: 標準の安全判定"
                        })
                        .when(self.full_access, Button::danger)
                        .on_click(cx.listener(|window, _, _, cx| {
                            let editor = window.editor();
                            editor.full_access = !editor.full_access;
                            cx.notify();
                        })),
                )
            })
            .when(matches!(form, Form::Rule), |view| {
                view.child(
                    div()
                        .flex()
                        .gap_2()
                        .child(
                            Button::new("rule-allow-btn")
                                .label("許可（Allow）")
                                .when(self.rule_allow, Button::primary)
                                .on_click(cx.listener(|window, _, _, cx| {
                                    window.editor().rule_allow = true;
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new("rule-deny-btn")
                                .label("拒否（Deny）")
                                .when(!self.rule_allow, Button::danger)
                                .on_click(cx.listener(|window, _, _, cx| {
                                    window.editor().rule_allow = false;
                                    cx.notify();
                                })),
                        ),
                )
            })
            .when(
                matches!(form, Form::Package) && !self.character.id.is_empty(),
                |view| {
                    view.child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.ink_muted)
                                    .child("含める要素:"),
                            )
                            .child(
                                Button::new("exp-profile")
                                    .label("心（プロフィール）")
                                    .when(self.export_profile, Button::primary)
                                    .on_click(cx.listener(|w, _, _, cx| {
                                        w.editor().export_profile = !w.editor().export_profile;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("exp-avatar")
                                    .label("姿（アバター）")
                                    .when(self.export_avatar, Button::primary)
                                    .on_click(cx.listener(|w, _, _, cx| {
                                        w.editor().export_avatar = !w.editor().export_avatar;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("exp-voice")
                                    .label("声（音声設定）")
                                    .when(self.export_voice, Button::primary)
                                    .on_click(cx.listener(|w, _, _, cx| {
                                        w.editor().export_voice = !w.editor().export_voice;
                                        cx.notify();
                                    })),
                            ),
                    )
                },
            )
            .children(fields)
            .child(
                div()
                    .flex()
                    .gap_2()
                    .mt_1()
                    .child(
                        Button::new("form-save")
                            .label("確定")
                            .primary()
                            .on_click(cx.listener(move |window, _, _, cx| {
                                if let Some(action) = save::save_form(window.editor(), form, cx) {
                                    window.apply_settings(action, cx);
                                }
                            })),
                    )
                    .child(
                        Button::new("form-cancel")
                            .label("閉じる")
                            .on_click(cx.listener(|window, _, _, cx| {
                                window.editor().form = None;
                                window.editor().fields.clear();
                                cx.notify();
                            })),
                    ),
            )
    }
}
