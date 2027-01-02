//! The few icons the app draws, embedded in the binary. They are Lucide icons
//! (ISC licence), served at the paths gpui-component asks for.

use std::borrow::Cow;

use gpui::{AssetSource, Result, SharedString};

const ICONS: &[(&str, &[u8])] = &[
    ("icons/settings.svg", include_bytes!("../assets/icons/settings.svg")),
    ("icons/check.svg", include_bytes!("../assets/icons/check.svg")),
    ("icons/chevron-right.svg", include_bytes!("../assets/icons/chevron-right.svg")),
    ("icons/copy.svg", include_bytes!("../assets/icons/copy.svg")),
    ("icons/panel-left.svg", include_bytes!("../assets/icons/panel-left.svg")),
];

pub const SETTINGS_ICON: &str = "icons/settings.svg";
pub const COPY_ICON: &str = "icons/copy.svg";
pub const CHECK_ICON: &str = "icons/check.svg";
pub const PANEL_LEFT_ICON: &str = "icons/panel-left.svg";

pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        Ok(ICONS
            .iter()
            .find(|(name, _)| *name == path)
            .map(|(_, bytes)| Cow::Borrowed(*bytes)))
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        Ok(ICONS
            .iter()
            .filter(|(name, _)| name.starts_with(path))
            .map(|(name, _)| SharedString::from(*name))
            .collect())
    }
}
