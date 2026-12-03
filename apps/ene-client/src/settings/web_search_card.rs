//! The web search quick-setup card at the top of `接続`.
//!
//! One engine is active at a time. The card names it, offers the five engines
//! the host supports as quick switches, and keeps the endpoint and the key one
//! press away instead of buried inside the provider form.

use super::*;
use crate::ui::widgets::ButtonStyle;

const ENDPOINT: &str = "検索エンドポイント URL";
const API_KEY: &str = "API キー（不要なエンジンは空欄）";

pub(in crate::settings) struct SearchCard {
    inputs: ProviderInputs,
    /// The adapter the card is editing; `None` until the user picks one.
    adapter: Option<String>,
    open: bool,
}

impl SearchCard {
    pub(in crate::settings) fn new(window: &mut GpuiWindow, cx: &mut Context<Window>) -> Self {
        Self {
            inputs: ProviderInputs::new((ENDPOINT, ""), (API_KEY, ""), window, cx),
            adapter: None,
            open: false,
        }
    }

    /// Rebinds both inputs, keeping whatever the user already typed.
    pub(in crate::settings) fn rebind(
        &mut self,
        window: &mut GpuiWindow,
        cx: &mut Context<Window>,
    ) {
        self.inputs = ProviderInputs::new(
            (ENDPOINT, self.inputs.endpoint.read(cx).value()),
            (API_KEY, self.inputs.secret.read(cx).unmask_value()),
            window,
            cx,
        );
    }

    pub(super) fn disconnected(&mut self, window: &mut GpuiWindow, cx: &mut Context<Window>) {
        self.adapter = None;
        self.open = false;
        self.inputs.select("", true, window, cx);
    }

    /// Adopts the saved engine so the card opens on what the host will use.
    pub(in crate::settings) fn sync(
        &mut self,
        active: Option<&w::Connection>,
        window: &mut GpuiWindow,
        cx: &mut Context<Window>,
    ) {
        if let Some(active) = active {
            self.select(&active.adapter, &active.endpoint, window, cx);
        }
    }

    fn select(
        &mut self,
        adapter: &str,
        endpoint: &str,
        window: &mut GpuiWindow,
        cx: &mut Context<Window>,
    ) {
        self.inputs.select(
            endpoint,
            self.adapter.as_deref() != Some(adapter),
            window,
            cx,
        );
        self.adapter = Some(adapter.to_owned());
    }

    /// The adapter the card is about to save.
    fn adapter(&self, active: Option<&w::Connection>) -> Option<String> {
        self.adapter
            .clone()
            .or_else(|| active.map(|connection| connection.adapter.clone()))
            .filter(|adapter| !adapter.is_empty())
    }

    pub(in crate::settings) fn render(
        &self,
        settings: &Settings,
        cx: &Context<Window>,
    ) -> AnyElement {
        let theme = Theme::strawberry_milk();
        let active = active(&settings.data.connections);
        let chosen = self.adapter(active);
        let pill = match active {
            Some(connection) => crate::ui::widgets::status_pill(
                engine_label(&settings.presets, &connection.adapter),
                Some(theme.mint),
                theme.mint_soft,
                theme.mint_fg,
            ),
            None => crate::ui::widgets::status_pill(
                "未設定",
                Some(theme.ink_placeholder),
                theme.bg_blush,
                theme.ink_muted,
            ),
        };
        let engines = settings
            .presets
            .iter()
            .filter(|p| p.kind == w::ProviderKind::Search)
            .map(|preset| Choice {
                value: preset.adapter.clone(),
                label: preset.label.clone(),
                detail: None,
            })
            .collect();
        let select = widgets::deferred_value(cx, |window, adapter: &String, gpui, cx| {
            let settings = window.editor();
            let Some(preset) = settings
                .presets
                .iter()
                .find(|p| p.kind == w::ProviderKind::Search && p.adapter == *adapter)
            else {
                return;
            };
            let saved = settings
                .data
                .connections
                .iter()
                .find(|c| c.kind == w::ProviderKind::Search && c.adapter == *adapter);
            let endpoint = saved.map_or(&preset.endpoint, |c| &c.endpoint);
            settings.search.select(adapter, endpoint, gpui, cx);
            settings.search.open = true;
            cx.notify();
        });
        let open = self.open;
        widgets::card(&theme)
            .child(
                div()
                    .w_full()
                    .px(px(16.))
                    .py(px(12.))
                    .h_flex()
                    .justify_between()
                    .gap(px(12.))
                    .child(
                        div()
                            .h_flex()
                            .gap(px(8.))
                            .child(crate::ui::icons::icon(Icon::Search, 15., theme.accent))
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(gpui::FontWeight::BOLD)
                                    .text_color(theme.ink)
                                    .child("Web 検索"),
                            )
                            .child(pill),
                    )
                    .when(open || active.is_some(), |row| {
                        row.child(widgets::action_button(
                            "search-edit",
                            if open { "閉じる" } else { "設定" },
                            ButtonStyle::new(if open { Tone::Soft } else { Tone::Ghost })
                                .icon(Icon::SlidersVertical),
                            cx,
                            |window, gpui, cx| {
                                let settings = window.editor();
                                if settings.search.open {
                                    settings.search.inputs.clear_key(gpui, cx);
                                    settings.search.adapter = None;
                                } else {
                                    let active = self::active(&settings.data.connections);
                                    settings.search.sync(active, gpui, cx);
                                }
                                settings.search.open = !settings.search.open;
                                cx.notify();
                            },
                        ))
                    }),
            )
            .when(open || active.is_none(), |card| {
                card.child(
                    div()
                        .w_full()
                        .px(px(16.))
                        .pb(px(12.))
                        .child(widgets::labeled_field(
                            "検索サービス",
                            Picker {
                                id: "search-engine",
                                selected: chosen.unwrap_or_default(),
                                placeholder: "検索サービスを選ぶ",
                                choices: engines,
                                on_select: select,
                            },
                            &theme,
                        )),
                )
            })
            .when(open, |card| card.child(self.editor(settings, &theme, cx)))
            .into_any_element()
    }

    fn editor(&self, settings: &Settings, theme: &Theme, cx: &Context<Window>) -> AnyElement {
        let can_save = self.adapter(active(&settings.data.connections)).is_some()
            && !self.inputs.endpoint.read(cx).value().trim().is_empty();
        widgets::inset_section(theme)
            .child(widgets::labeled_field(
                "検索エンドポイント",
                Input::new(&self.inputs.endpoint),
                theme,
            ))
            .child(widgets::labeled_field(
                "API キー（保存済みの鍵は表示されません）",
                Input::new(&self.inputs.secret).mask_toggle(),
                theme,
            ))
            .child(
                div()
                    .w_full()
                    .h_flex()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_color(theme.ink_muted)
                            .child("Mwmbl やローカルの SearXNG はキーが不要です。"),
                    )
                    .child(widgets::action_button(
                        "search-save",
                        "この検索先を使う",
                        ButtonStyle::new(Tone::Primary)
                            .icon(Icon::Check)
                            .enabled(can_save),
                        cx,
                        |window, gpui, cx| {
                            let settings = window.editor();
                            let action = settings.search.action(settings, cx);
                            let Some(action) = action else { return };
                            settings.search.inputs.clear_key(gpui, cx);
                            settings.search.open = false;
                            window.apply_settings(action, cx);
                        },
                    )),
            )
            .into_any_element()
    }

    /// The connection the card saves: the saved engine updated, or a new one.
    fn action(&self, settings: &Settings, cx: &App) -> Option<Action> {
        let connections = &settings.data.connections;
        let adapter = self.adapter(active(connections))?;
        let endpoint = self.inputs.endpoint.read(cx).value().trim().to_owned();
        if endpoint.is_empty() {
            return None;
        }
        let mut connection = connections
            .iter()
            .find(|connection| {
                connection.kind == w::ProviderKind::Search && connection.adapter == adapter
            })
            .cloned()
            .unwrap_or_else(|| w::Connection {
                kind: w::ProviderKind::Search.into(),
                adapter: adapter.clone(),
                name: engine_label(&settings.presets, &adapter),
                ..Default::default()
            });
        connection.endpoint = endpoint;
        connection.enabled = true;
        Some(Action::SetupSearch {
            connection,
            secret: Some(self.inputs.secret.read(cx).unmask_value().to_string())
                .filter(|value| !value.trim().is_empty()),
        })
    }
}

/// The saved connection the quick card follows.
pub(in crate::settings) fn active(connections: &[w::Connection]) -> Option<&w::Connection> {
    connections
        .iter()
        .find(|connection| connection.kind == w::ProviderKind::Search && connection.enabled)
}

/// The label a search adapter carries in the design vocabulary.
fn engine_label(presets: &[w::ProviderPreset], adapter: &str) -> String {
    presets
        .iter()
        .find(|p| p.kind == w::ProviderKind::Search && p.adapter == adapter)
        .map_or_else(|| adapter.to_owned(), |preset| preset.label.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_active_engine_prefers_an_enabled_connection() {
        let disabled = w::Connection {
            kind: w::ProviderKind::Search.into(),
            adapter: "mwmbl".into(),
            ..Default::default()
        };
        assert!(active(std::slice::from_ref(&disabled)).is_none());
        let mut enabled = disabled.clone();
        enabled.adapter = "brave".into();
        enabled.enabled = true;
        let connections = vec![disabled, enabled];
        assert_eq!(
            active(&connections).map(|connection| connection.adapter.as_str()),
            Some("brave")
        );
    }

    #[test]
    fn an_adapter_without_a_preset_keeps_its_own_label() {
        let presets = [w::ProviderPreset {
            kind: w::ProviderKind::Search.into(),
            adapter: "test".into(),
            label: "Host search engine".into(),
            ..Default::default()
        }];
        assert_eq!(engine_label(&presets, "test"), "Host search engine");
        assert_eq!(engine_label(&presets, "custom"), "custom");
        assert!(active(&[]).is_none());
    }
}
