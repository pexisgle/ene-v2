//! Step two of onboarding: the dialogue model and the companion name.

use super::*;

impl Onboarding {
    pub(super) fn model_step(
        &self,
        models: &[String],
        connection: &w::Connection,
        companion: &w::Companion,
        theme: &Theme,
        cx: &Context<Window>,
    ) -> gpui::Div {
        let pod = cx.entity();
        let query = value(&self.filter, cx).to_ascii_lowercase();
        let matched: Vec<String> = models
            .iter()
            .filter(|id| query.is_empty() || id.to_ascii_lowercase().contains(&query))
            .cloned()
            .collect();
        let total = models.len();
        let selected_model = value(&self.model, cx);
        let connection_id = connection.id.clone();
        let companion = companion.clone();
        let busy = self.busy;
        div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .pt(px(8.))
            .border_t_1()
            .border_color(theme.border)
            .child(Onboarding::step_title("2. モデルとコンパニオン名", theme))
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(theme.ink_muted)
                    .truncate()
                    .child(format!("{} · {}", connection.name, connection.endpoint)),
            )
            .when(!models.is_empty(), |this| {
                this.child(self.model_picker(matched, total, &selected_model, theme))
            })
            .child(Input::new(&self.model))
            .child(Input::new(&self.name))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.))
                    .child(pill_button(
                        "setup-apply",
                        "接続を確認して対話を始める",
                        ButtonStyle::new(Tone::Primary)
                            .icon(Icon::Check)
                            .enabled(!busy),
                        theme,
                        move |_, cx| {
                            let selection = {
                                let state = pod.read(cx);
                                state.onboarding.pending_selection(cx)
                            };
                            let Some((model, name)) = selection else {
                                return;
                            };
                            let mut companion = companion.clone();
                            if !name.is_empty() {
                                companion.name = name;
                            }
                            pod.update(cx, |this, cx| {
                                this.start_setup(
                                    Action::SetupModel(
                                        companion,
                                        w::ModelSelection {
                                            role: Role::Dialogue.into(),
                                            connection_id: connection_id.clone(),
                                            model,
                                            ..Default::default()
                                        },
                                    ),
                                    cx,
                                );
                            });
                        },
                    ))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(11.))
                            .text_color(theme.ink_placeholder)
                            .child("作業と安全判定にも同じ接続先を使います。"),
                    ),
            )
    }

    fn model_picker(
        &self,
        matched: Vec<String>,
        total: usize,
        selected: &str,
        theme: &Theme,
    ) -> gpui::Div {
        let count = matched.len();
        div()
            .flex()
            .flex_col()
            .gap(px(4.))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.))
                    .child(icon(Icon::Search, 12., theme.ink_muted))
                    .child(div().flex_1().min_w_0().child(Input::new(&self.filter)))
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(theme.ink_placeholder)
                            .child(format!("{count} / {total}")),
                    ),
            )
            .child(
                div()
                    .id("onboard-models")
                    .max_h(px(132.))
                    .overflow_y_scroll()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap(px(4.))
                    .children(matched.into_iter().take(48).map(|model_id| {
                        let input = self.model.clone();
                        let active = selected == model_id;
                        let chosen = model_id.clone();
                        pill_button(
                            format!("setup-choice-{model_id}"),
                            model_id,
                            ButtonStyle::new(if active { Tone::Primary } else { Tone::Ghost }),
                            theme,
                            move |window, cx| {
                                input.update(cx, |input, cx| {
                                    input.set_value(chosen.clone(), window, cx);
                                });
                            },
                        )
                    })),
            )
    }
}
