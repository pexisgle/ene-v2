//! Strawberry Milk Capsule palette, typography stacks, and GPUI Kit theme initialization.

use gpui::{BoxShadow, Hsla, hsla, point, px, rgb};
use std::sync::LazyLock;

/// Corner radii named by surface scale.
pub(crate) mod radius {
    use gpui::{Pixels, px};

    pub(crate) fn medium() -> Pixels {
        px(10.)
    }
    pub(crate) fn large() -> Pixels {
        px(12.)
    }
    pub(crate) fn surface() -> Pixels {
        px(14.)
    }
    pub(crate) fn orb() -> Pixels {
        px(18.)
    }
}

/// Visual token table for `ene-client` ("Strawberry Milk Capsule").
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Theme {
    pub bg_surface: Hsla,
    pub bg_milk: Hsla,
    pub bg_blush: Hsla,
    pub bg_user_msg: Hsla,
    pub accent: Hsla,
    pub accent_hover: Hsla,
    pub accent_fg: Hsla,
    pub accent_soft: Hsla,
    pub accent_soft_fg: Hsla,
    pub mint: Hsla,
    pub mint_soft: Hsla,
    pub mint_fg: Hsla,
    pub amber: Hsla,
    pub amber_soft: Hsla,
    pub amber_fg: Hsla,
    pub danger: Hsla,
    pub danger_soft: Hsla,
    pub danger_fg: Hsla,
    pub ink: Hsla,
    pub ink_muted: Hsla,
    pub ink_placeholder: Hsla,
    pub border: Hsla,
    pub border_title: Hsla,
    pub border_float: Hsla,
    pub shadow_tint: Hsla,
}

impl Default for Theme {
    fn default() -> Self {
        Self::strawberry_milk()
    }
}

impl Theme {
    /// The Strawberry Milk palette.
    ///
    /// The table never changes, so it is built once per process and copied from
    /// the cache; every render that asks for the theme pays one `Hsla` copy
    /// instead of rebuilding twenty-five colors.
    pub(crate) fn strawberry_milk() -> Self {
        static THEME: LazyLock<Theme> = LazyLock::new(Theme::palette);
        *THEME
    }

    /// The colors the cache holds; callers go through [`Theme::strawberry_milk`].
    fn palette() -> Self {
        Self {
            bg_surface: rgb(0xfffdfd).into(),
            bg_milk: rgb(0xfadce6).into(),
            bg_blush: rgb(0xfff4f8).into(),
            bg_user_msg: rgb(0xfce2ec).into(),
            accent: rgb(0xcf2e68).into(),
            accent_hover: rgb(0xb52358).into(),
            accent_fg: rgb(0xffffff).into(),
            accent_soft: rgb(0xfce4ee).into(),
            accent_soft_fg: rgb(0x7a1c40).into(),
            mint: rgb(0x229a73).into(),
            mint_soft: rgb(0xddf5ec).into(),
            mint_fg: rgb(0x16694f).into(),
            amber: rgb(0xc97a16).into(),
            amber_soft: rgb(0xfff3df).into(),
            amber_fg: rgb(0x7c4508).into(),
            danger: rgb(0xc92a52).into(),
            danger_soft: rgb(0xffe9ee).into(),
            danger_fg: rgb(0x9e1c3e).into(),
            ink: rgb(0x3b232c).into(),
            ink_muted: rgb(0x6b3b4e).into(),
            ink_placeholder: rgb(0x7d4b5e).into(),
            border: rgb(0xf3c4d5).into(),
            border_title: rgb(0xf2bdd0).into(),
            border_float: rgb(0xf09bb8).into(),
            shadow_tint: hsla(340. / 360., 0.45, 0.14, 0.16),
        }
    }

    /// The single cutout lift reserved for floating pod islands.
    ///
    /// Only the frameless transparent `CompanionPod` uses it: the speech
    /// bubble, its tail dot, the composer capsule and the orb buttons.
    pub(crate) fn float_shadow(self) -> Vec<BoxShadow> {
        vec![BoxShadow {
            color: self.shadow_tint,
            offset: point(px(0.), px(4.)),
            blur_radius: px(10.),
            spread_radius: px(0.),
            inset: false,
        }]
    }
}

pub(crate) fn init_components(cx: &mut gpui::App) {
    gpui::init(cx);
    let palette = Theme::strawberry_milk();
    let font = resolve_ui_font_family(cx);
    gpui::component::Theme::update(cx, |theme| {
        theme.font_family = font;
        let colors = &mut theme.colors;
        colors.background = gpui::transparent_black();
        colors.foreground = palette.ink;
        colors.overlay = palette.ink.alpha(0.28);
        colors.border = palette.border;
        colors.window_border = gpui::transparent_black();
        colors.input = palette.border;
        colors.ring = palette.accent;
        colors.caret = palette.accent;
        colors.selection = palette.accent.alpha(0.20);
        colors.muted = palette.bg_blush;
        colors.muted_foreground = palette.ink_placeholder;
        colors.popover = palette.bg_surface;
        colors.popover_foreground = palette.ink;
        colors.accent = palette.accent_soft;
        colors.accent_foreground = palette.accent_soft_fg;
        colors.primary = palette.accent;
        colors.primary_hover = palette.accent_hover;
        colors.primary_active = palette.accent_hover;
        colors.primary_foreground = palette.accent_fg;
        colors.button_primary = palette.accent;
        colors.button_primary_hover = palette.accent_hover;
        colors.button_primary_active = palette.accent_hover;
        colors.button_primary_foreground = palette.accent_fg;
        colors.button = palette.bg_surface;
        colors.button_hover = palette.accent_soft;
        colors.button_active = palette.bg_milk;
        colors.button_foreground = palette.ink;
        colors.secondary = palette.bg_surface;
        colors.secondary_hover = palette.accent_soft;
        colors.secondary_active = palette.bg_milk;
        colors.secondary_foreground = palette.ink;
        colors.button_secondary = palette.bg_surface;
        colors.button_secondary_hover = palette.accent_soft;
        colors.button_secondary_active = palette.bg_milk;
        colors.button_secondary_foreground = palette.ink;
        colors.danger = palette.danger;
        colors.danger_hover = palette.danger_fg;
        colors.danger_active = palette.danger_fg;
        colors.danger_foreground = palette.accent_fg;
        colors.button_danger = palette.danger;
        colors.button_danger_hover = palette.danger_fg;
        colors.button_danger_active = palette.danger_fg;
        colors.button_danger_foreground = palette.accent_fg;
        colors.switch = palette.border_float;
        colors.switch_thumb = palette.bg_surface;
        theme.radius = radius::medium();
    });
}

#[cfg_attr(any(target_os = "linux", target_os = "freebsd"), allow(dead_code))]
pub(crate) fn ui_font_family() -> &'static str {
    "Yu Gothic UI"
}

/// Resolves the UI font family for the current OS, selecting an installed CJK font on Linux.
pub(crate) fn resolve_ui_font_family(cx: &gpui::App) -> gpui::SharedString {
    #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
    {
        let _discarded = cx;
        gpui::SharedString::new_static(ui_font_family())
    }
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    {
        static RESOLVED_FONT: std::sync::OnceLock<gpui::SharedString> = std::sync::OnceLock::new();
        RESOLVED_FONT
            .get_or_init(|| {
                let names = cx.text_system().all_font_names();
                pick_linux_ui_font(&names).into()
            })
            .clone()
    }
}

#[cfg(any(target_os = "linux", target_os = "freebsd", test))]
fn pick_linux_ui_font(available: &[String]) -> String {
    const LINUX_UI_FONTS: &[&str] = &[
        "BIZ UDPGothic",
        "IBM Plex Sans JP",
        "HackGen35",
        "Noto Sans CJK JP",
        "IPAPGothic",
        "IPAGothic",
        "VL PGothic",
        "Hiragino Sans",
        "Noto Sans",
        "Ubuntu",
        "Adwaita Sans",
        "Cantarell",
        "DejaVu Sans",
    ];
    for candidate in LINUX_UI_FONTS {
        if available.iter().any(|name| name == candidate) {
            return (*candidate).to_owned();
        }
    }
    available
        .iter()
        .find(|name| !name.starts_with('.'))
        .cloned()
        .unwrap_or_else(|| ".SystemUIFont".to_owned())
}

/// Deterministic pastel companion badge colors.
#[derive(Clone, Copy, Debug)]
pub(crate) struct CompanionPalette {
    pub bg: Hsla,
    pub fg: Hsla,
    pub ring: Hsla,
}

pub(crate) fn companion_palette(key: &str) -> CompanionPalette {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in key.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100_0000_01b3);
    }
    const PALETTES: [(u32, u32, u32); 5] = [
        (0xfadce6, 0x8d2048, 0xcf2e68),
        (0xddf5ec, 0x16694f, 0x229a73),
        (0xefe6fc, 0x4b2f8f, 0x8661d6),
        (0xffe8da, 0x883b12, 0xe07843),
        (0xdceffc, 0x18527d, 0x4698d6),
    ];
    let (bg, fg, ring) = PALETTES[(hash % 5) as usize];
    CompanionPalette {
        bg: rgb(bg).into(),
        fg: rgb(fg).into(),
        ring: rgb(ring).into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linux_font_picker_prefers_japanese_ui_font() {
        let fonts = vec![
            "DejaVu Sans".to_owned(),
            "Noto Sans CJK HK".to_owned(),
            "Noto Sans CJK JP".to_owned(),
        ];
        assert_eq!(pick_linux_ui_font(&fonts), "Noto Sans CJK JP");
    }
}
