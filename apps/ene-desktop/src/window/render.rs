use super::*;

impl Window {
    fn render_chat(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let running = self
            .snapshot
            .work
            .iter()
            .filter(|work| work.companion_id == self.companion)
            .filter(|work| {
                work.runs
                    .iter()
                    .any(|run| run.outcome == w::Outcome::Running)
            })
            .map(|work| work.id.clone())
            .collect::<Vec<_>>();
        let failed_draft = self.draft.as_ref().filter(|draft| !draft.sending);
        let cards = approvals::render_approval_cards(self, cx);
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .p_3()
            .gap_2()
            .when(!self.compact || cards.is_empty(), |view| {
                view.child(self.transcript(cx))
            })
            .when(!cards.is_empty(), |view| {
                view.child(
                    div()
                        .id("approval-list")
                        .flex()
                        .flex_col()
                        .gap_2()
                        .overflow_y_scroll()
                        .when(self.compact, |list| list.flex_1().min_h_0())
                        .when(!self.compact, |list| list.max_h(px(260.0)))
                        .children(cards),
                )
            })
            .when_some(failed_draft, |view, draft| {
                view.child(controls::failed_draft_banner(&draft.request.text, cx))
            })
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().flex_1().child(Input::new(&self.input)))
                    .child(
                        Button::new("send")
                            .label("送信")
                            .primary()
                            .on_click(cx.listener(|this, _, _, cx| this.send_text(cx))),
                    ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .child(controls::voice_controls(self, cx)),
            )
            .when(!running.is_empty(), |view| {
                view.child(controls::running_work_banner(running, cx))
            })
    }

    fn markdown_view(id: String, text: String) -> gpui::AnyElement {
        gpui::component::text::TextView::markdown(id, text)
            .selectable(true)
            .image_source(|_| gpui::ImageSource::Custom(std::sync::Arc::new(|_, _| None)))
            .on_link_click(|url, _, _, cx| {
                if url.starts_with("https://") || url.starts_with("http://") {
                    cx.open_url(url);
                }
            })
            .into_any_element()
    }

    fn transcript(&self, cx: &Context<Self>) -> impl IntoElement {
        let theme = Theme::strawberry_milk();
        let transcript = self.history.get(&self.companion);
        if self.compact {
            let latest = transcript
                .into_iter()
                .flat_map(|history| history.messages.values())
                .rfind(|message| message.role != w::message::Role::Trigger);
            return div()
                .id("history-compact")
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .gap_2()
                .when(!self.partial.is_empty(), |box_el| {
                    box_el.child(
                        div()
                            .w_full()
                            .rounded_xl()
                            .px_3()
                            .py_2()
                            .bg(theme.bg_surface)
                            .border_1()
                            .border_color(theme.border)
                            .child(Self::markdown_view(
                                "partial-compact".into(),
                                self.partial.clone(),
                            )),
                    )
                })
                .when(self.partial.is_empty(), |box_el| {
                    if let Some(message) = latest {
                        let own = message.role == w::message::Role::User;
                        box_el.child(
                            div()
                                .w_full()
                                .rounded_xl()
                                .px_3()
                                .py_2()
                                .bg(if own {
                                    theme.bg_user_msg
                                } else {
                                    theme.bg_surface
                                })
                                .border_1()
                                .border_color(theme.border)
                                .child(if own {
                                    div().child(message.text.clone()).into_any_element()
                                } else {
                                    Self::markdown_view(
                                        format!("compact-{}", message.id),
                                        message.text.clone(),
                                    )
                                }),
                        )
                    } else {
                        box_el.child(
                            div()
                                .p_3()
                                .text_sm()
                                .text_color(theme.ink_muted)
                                .child("話しかけてみましょう。"),
                        )
                    }
                })
                .into_any_element();
        }
        let messages = transcript
            .into_iter()
            .flat_map(|history| history.messages.values())
            .filter(|message| message.role != w::message::Role::Trigger)
            .rev()
            .map(|message| {
                let own = message.role == w::message::Role::User;
                div()
                    .w_full()
                    .flex()
                    .justify_end()
                    .when(!own, |row| row.justify_start())
                    .child(
                        div()
                            .max_w(px(416.0))
                            .rounded_xl()
                            .px_4()
                            .py_2()
                            .bg(if own {
                                theme.bg_user_msg
                            } else {
                                theme.bg_surface
                            })
                            .border_1()
                            .border_color(theme.border)
                            .child(if own {
                                div().child(message.text.clone()).into_any_element()
                            } else {
                                Self::markdown_view(message.id.clone(), message.text.clone())
                            }),
                    )
            });
        div()
            .id("history")
            .flex()
            .flex_col_reverse()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .gap_3()
            .when(!self.partial.is_empty(), |history| {
                history.child(
                    div().w_full().flex().justify_start().child(
                        div()
                            .max_w(px(416.0))
                            .rounded_xl()
                            .px_4()
                            .py_2()
                            .bg(theme.bg_surface)
                            .border_1()
                            .border_color(theme.accent)
                            .child(Self::markdown_view(
                                "partial-stream".into(),
                                self.partial.clone(),
                            )),
                    ),
                )
            })
            .children(messages)
            .children(
                transcript
                    .and_then(|timeline| timeline.next_before)
                    .filter(|before| *before != 0)
                    .map(|before| {
                        Button::new("older-history")
                            .label("以前の会話を表示")
                            .on_click(cx.listener(move |owner, _, _, _| {
                                owner.submit(Action::History(owner.companion.clone(), before));
                            }))
                    }),
            )
            .into_any_element()
    }
}

impl Render for Window {
    fn render(&mut self, _: &mut GpuiWindow, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::strawberry_milk();
        let font = resolve_ui_font_family(cx);
        let clients = self.snapshot.companions.iter().cloned().map(|companion| {
            let active = companion.id == self.companion;
            let palette = companion_palette(&companion.id);
            div()
                .id(gpui::SharedString::from(format!(
                    "companion-{}",
                    companion.id
                )))
                .px_2p5()
                .py_1()
                .rounded_full()
                .cursor_pointer()
                .border_1()
                .border_color(if active { palette.ring } else { theme.border })
                .bg(if active { palette.bg } else { theme.bg_surface })
                .text_color(if active { palette.fg } else { theme.ink_muted })
                .text_sm()
                .font_weight(if active {
                    gpui::FontWeight::SEMIBOLD
                } else {
                    gpui::FontWeight::NORMAL
                })
                .child(companion.name)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.companion.clone_from(&companion.id);
                    this.partial.clear();
                    this.working = None;
                    this.submit(Action::History(companion.id.clone(), 0));
                    cx.notify();
                }))
        });
        let has_work = self.snapshot.work.iter().any(|work| {
            work.companion_id == self.companion
                && work
                    .runs
                    .iter()
                    .any(|run| run.outcome == w::Outcome::Running)
        });
        let (status, status_bg, status_fg) = if !self.connected {
            ("接続中…", theme.amber_soft, theme.amber_fg)
        } else if has_work {
            ("作業中", theme.accent_soft, theme.accent_soft_fg)
        } else if self.working.is_some() {
            ("応答中", theme.accent_soft, theme.accent_soft_fg)
        } else {
            ("接続済み", theme.mint_soft, theme.mint_fg)
        };
        let top = div()
            .px_4()
            .py_2p5()
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .bg(theme.bg_milk)
            .border_b_1()
            .border_color(theme.border_title)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(icon(Icon::Sparkles, 16., theme.accent))
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui::FontWeight::BOLD)
                            .text_color(theme.accent_soft_fg)
                            .child("ene"),
                    )
                    .children(clients),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .px_2()
                            .py_0p5()
                            .rounded_full()
                            .bg(status_bg)
                            .text_color(status_fg)
                            .text_xs()
                            .child(status),
                    )
                    .child(
                        Button::new("compact")
                            .label(if self.compact { "展開" } else { "ミニ" })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.compact = !this.compact;
                                let (width, height) = if this.compact {
                                    (460., 340.)
                                } else {
                                    (540., 640.)
                                };
                                window.resize(gpui::size(px(width), px(height)));
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("settings")
                            .label("設定")
                            .on_click(cx.listener(|this, _, _, cx| this.open_settings(cx))),
                    ),
            );
        let main = if let Some(companion) = self
            .snapshot
            .companions
            .iter()
            .find(|item| {
                item.id == self.companion
                    && !item
                        .models
                        .iter()
                        .any(|model| model.role == w::model_selection::Role::Dialogue)
            })
            .filter(|_| self.connected)
        {
            self.onboarding
                .render(&self.settings.data, &self.settings.models, companion, cx)
                .into_any_element()
        } else {
            self.render_chat(cx).into_any_element()
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .font_family(font)
            .bg(theme.bg_blush)
            .text_color(theme.ink)
            .on_action(cx.listener(|this, _: &OpenSettings, _, cx| {
                this.open_settings(cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleAutoMic, _, cx| {
                this.toggle_auto_mic(cx);
            }))
            .on_action(cx.listener(|this, _: &StopOrCancel, _, cx| {
                this.stop_or_cancel(cx);
            }))
            .child(top)
            .when(
                self.connected
                    && !self.companion.is_empty()
                    && !self.snapshot.activations.iter().any(|active| {
                        active.companion_id == self.companion && active.device_id == self.local.id
                    }),
                |view| {
                    view.child(
                        div()
                            .px_4()
                            .py_2()
                            .bg(theme.accent_soft)
                            .border_b_1()
                            .border_color(theme.border)
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.accent_soft_fg)
                                    .child("別の端末がアクティブです"),
                            )
                            .child(
                                Button::new("active")
                                    .label("この端末をアクティブにする")
                                    .primary()
                                    .on_click(cx.listener(|this, _, _, _| {
                                        this.submit(Action::Activate(this.companion.clone()));
                                    })),
                            ),
                    )
                },
            )
            .when(!self.notice.is_empty(), |view| {
                view.child(
                    div()
                        .px_4()
                        .py_2()
                        .text_sm()
                        .bg(theme.amber_soft)
                        .text_color(theme.amber_fg)
                        .border_b_1()
                        .border_color(theme.border)
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(div().flex_1().child(self.notice.clone()))
                        .child(
                            div()
                                .id("dismiss-notice")
                                .cursor_pointer()
                                .p_1()
                                .child(icon(Icon::Close, 14., theme.amber_fg))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.notice.clear();
                                    cx.notify();
                                })),
                        ),
                )
            })
            .child(main)
    }
}
