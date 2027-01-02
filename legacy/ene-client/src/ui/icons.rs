//! The icons of the interface.

use gpui::{AssetSource, Result, SharedString};
use std::borrow::Cow;

pub(crate) use gpui::assets::IconName as Icon;

// GPUI components load their default bundle. Embed only the extra icons used by ene.
gpui::assets::icon_assets!(
    ExtraIcons,
    [
        BookUser,
        Crosshair,
        Download,
        Gauge,
        Lock,
        MessageCircle,
        MicOff,
        Minimize2,
        Plug,
        Send,
        Shield,
        SlidersVertical,
        Sparkles,
        Trash,
        Upload,
        Volume2,
    ]
);

pub(crate) struct EmbeddedAssets;

impl AssetSource for EmbeddedAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        match ExtraIcons.load(path)? {
            Some(icon) => Ok(Some(icon)),
            None => gpui::assets::Assets.load(path),
        }
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut assets = gpui::assets::Assets.list(path)?;
        assets.extend(ExtraIcons.list(path)?);
        assets.sort_unstable();
        assets.dedup();
        Ok(assets)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_can_load_component_and_app_icons() -> Result<()> {
        let icons = EmbeddedAssets.list("icons/")?;
        for icon in [Icon::Check, Icon::MicOff] {
            let path = icon.path();
            assert!(icons.contains(&path));
            assert!(EmbeddedAssets.load(&path)?.is_some());
        }
        Ok(())
    }
}
