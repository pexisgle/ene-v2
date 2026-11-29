//! The web search quick-setup card at the top of `接続`.
//!
//! One engine is active at a time. The card names it, offers the five engines
//! the host supports as quick switches, and keeps the endpoint and the key one
//! press away instead of buried inside the provider form.

use super::*;
use crate::ui::widgets::ButtonStyle;

/// The engines the quick-switch row offers, in display order.
const ENGINES: &[crate::provider_choices::Preset] = crate::provider_choices::SEARCH;

pub(in crate::settings) struct SearchCard {
    endpoint: Entity<InputState>,
    secret: Entity<InputState>,
    /// The adapter the card is editing; `None` until the user picks one.
    adapter: Option<String>,
    open: bool,
}

impl SearchCard {
    pub(in crate::settings) fn new(window: &mut GpuiWindow, cx: &mut Context<Window>) -> Self {
        Self {
            endpoint: endpoint_input(window, cx, ""),
            secret: secret_input(window, cx),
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
        let endpoint = self.endpoint.read(cx).value().to_string();
        let secret = self.secret.read(cx).value().to_string();
        self.endpoint = endpoint_input(window, cx, &endpoint);
        self.secret = secret_input(window, cx);
        self.secret
            .update(cx, |input, cx| input.set_value(secret, window, cx));
    }

    /// Adopts the saved engine so the card opens on what the host will use.
    pub(in crate::settings) fn sync(
        &mut self,
        active: Option<&w::Connection>,
        window: &mut GpuiWindow,
        cx: &mut Context<Window>,
    ) {
        let Some(active) = active else { return };
        self.adapter = Some(active.adapter.clone());
        self.endpoint.update(cx, |input, cx| {
            input.set_value(active.endpoint.clone(), window, cx)
        });
    }

    pub(in crate::settings) fn set_masked(
        &self,
        masked: bool,
        window: &mut GpuiWindow,
        cx: &mut Context<Window>,
    ) {
        self.secret
            .update(cx, |input, cx| input.set_masked(masked, window, cx));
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
                engine_label(&connection.adapter),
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
        let switches = ENGINES.iter().map(|preset| {
            let selected = chosen.as_deref() == Some(preset.adapter);
            let preset = *preset;
            widgets::action_button(
                format!("search-engine-{}", preset.adapter),
                preset.label,
                ButtonStyle::new(if selected { Tone::Primary } else { Tone::Ghost }),
                cx,
                move |window, gpui, cx| {
                    let settings = window.editor();
                    settings.search.adapter = Some(preset.adapter.to_owned());
                    settings.search.open = true;
                    settings
                        .search
                        .endpoint
                        .update(cx, |input, cx| input.set_value(preset.endpoint, gpui, cx));
                    cx.notify();
                },
            )
        });
        let open = self.open;
        widgets::card(&theme)
            .child(
                div()
                    .w_full()
                    .px(px(16.))
                    .py(px(12.))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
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
                    .child(widgets::action_button(
                        "search-edit",
                        if open { "閉じる" } else { "設定" },
                        ButtonStyle::new(if open { Tone::Soft } else { Tone::Ghost })
                            .icon(Icon::Sliders),
                        cx,
                        |window, _, cx| {
                            let settings = window.editor();
                            settings.search.open = !settings.search.open;
                            cx.notify();
                        },
                    )),
            )
            .child(
                div()
                    .w_full()
                    .px(px(16.))
                    .pb(px(12.))
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap(px(6.))
                    .children(switches),
            )
            .when(open, |card| card.child(self.editor(settings, &theme, cx)))
            .into_any_element()
    }

    fn editor(&self, settings: &Settings, theme: &Theme, cx: &Context<Window>) -> AnyElement {
        let revealed = !self.secret.read(cx).presentation().is_masked();
        let endpoint = self.endpoint.read(cx).value().trim().to_owned();
        let can_save =
            self.adapter(active(&settings.data.connections)).is_some() && !endpoint.is_empty();
        let toggle = widgets::deferred(cx, move |window, gpui, cx| {
            let masked = window
                .editor()
                .search
                .secret
                .read(cx)
                .presentation()
                .is_masked();
            window.editor().search.set_masked(!masked, gpui, cx);
            cx.notify();
        });
        widgets::inset_section(theme)
            .child(widgets::labeled_field(
                "検索エンドポイント",
                Input::new(&self.endpoint),
                theme,
            ))
            .child(widgets::secret_field(
                "search-secret-reveal",
                "API キー（保存済みの鍵は表示されません）",
                Input::new(&self.secret).into_any_element(),
                revealed,
                theme,
                toggle,
            ))
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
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
                        |window, _, cx| {
                            let settings = window.editor();
                            let action = {
                                let connections = &settings.data.connections;
                                settings.search.action(connections, cx)
                            };
                            let Some(action) = action else { return };
                            window.editor().search.open = false;
                            window.apply_settings(action, cx);
                        },
                    )),
            )
            .into_any_element()
    }

    /// The connection the card saves: the saved engine updated, or a new one.
    fn action(&self, connections: &[w::Connection], cx: &App) -> Option<Action> {
        let adapter = self.adapter.clone()?;
        let endpoint = self.endpoint.read(cx).value().trim().to_owned();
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
                name: engine_label(&adapter),
                ..Default::default()
            });
        connection.endpoint = endpoint;
        connection.enabled = true;
        Some(Action::SetupSearch {
            connection,
            secret: Some(self.secret.read(cx).unmask_value().to_string())
                .filter(|value| !value.trim().is_empty()),
        })
    }
}

fn endpoint_input(
    window: &mut GpuiWindow,
    cx: &mut Context<Window>,
    text: &str,
) -> Entity<InputState> {
    let text = text.to_owned();
    cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder("検索エンドポイント URL")
            .default_value(text)
    })
}

fn secret_input(window: &mut GpuiWindow, cx: &mut Context<Window>) -> Entity<InputState> {
    cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder("API キー（不要なエンジンは空欄）")
            .masked(true)
    })
}

/// The saved connection the quick card follows.
pub(in crate::settings) fn active(connections: &[w::Connection]) -> Option<&w::Connection> {
    connections
        .iter()
        .find(|connection| connection.kind == w::ProviderKind::Search && connection.enabled)
        .or_else(|| {
            connections
                .iter()
                .find(|connection| connection.kind == w::ProviderKind::Search)
        })
}

/// The label a search adapter carries in the design vocabulary.
pub(in crate::settings) fn engine_label(adapter: &str) -> String {
    crate::provider_choices::search_preset(adapter)
        .map_or_else(|| adapter.to_owned(), |preset| preset.label.to_owned())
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
        assert_eq!(engine_label("brave"), "Brave Search");
        assert_eq!(engine_label("custom"), "custom");
        assert!(active(&[]).is_none());
    }
}
