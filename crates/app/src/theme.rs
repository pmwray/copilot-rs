//! Themes: the built-in "Slate" set plus any gpui-component theme files the user
//! drops into `%LOCALAPPDATA%\copilot-rs\copilot\data\themes`.
//!
//! The chosen theme is remembered in `settings.json` next to it; `COPILOT_THEME`
//! overrides it for one run.

use gpui::{App, SharedString};
use gpui_component::{Theme, ThemeRegistry, scroll::ScrollbarMode};

const BUILT_IN: &str = include_str!("../themes/slate.json");
const BUILT_IN_FILE: &str = "copilot-slate.json";
pub const DEFAULT_THEME: &str = "Slate";

fn themes_dir() -> std::path::PathBuf {
    webview::app_data_dir().join("themes")
}

fn saved_theme() -> Option<String> {
    crate::settings::get("theme")?.as_str().map(str::to_string)
}

fn save_theme(name: &str) {
    crate::settings::set("theme", serde_json::json!(name));
}

fn wanted_theme() -> String {
    std::env::var("COPILOT_THEME")
        .ok()
        .filter(|name| !name.is_empty())
        .or_else(saved_theme)
        .unwrap_or_else(|| DEFAULT_THEME.to_string())
}

pub fn init(cx: &mut App) {
    if let Err(error) = ThemeRegistry::global_mut(cx).load_themes_from_str(BUILT_IN) {
        log::error!("built-in theme failed to load: {error:#}");
    }
    if !apply(&wanted_theme(), cx) {
        apply(DEFAULT_THEME, cx);
    }

    // Keep a copy of the built-in set in the themes folder: the registry reloads
    // from that folder, and it shows users the format for their own themes.
    let dir = themes_dir();
    let _ = std::fs::create_dir_all(&dir);
    let _ = std::fs::write(dir.join(BUILT_IN_FILE), BUILT_IN);
    if let Err(error) = ThemeRegistry::watch_dir(dir, cx, |cx| {
        if !apply(&wanted_theme(), cx) {
            apply(DEFAULT_THEME, cx);
        }
    }) {
        log::warn!("not watching the themes folder: {error:#}");
    }
}

/// Switch to a theme by name. Returns false if there is no such theme.
pub fn apply(name: &str, cx: &mut App) -> bool {
    let Some(config) = ThemeRegistry::global(cx).themes().get(name).cloned() else {
        return false;
    };
    let mode = config.mode;
    Theme::change(mode, None, cx);
    Theme::update(cx, |theme| {
        theme.apply_config(&config);
        // Keep scrollbars visible rather than fading them in only while scrolling.
        theme.scrollbar_mode = ScrollbarMode::Always;
    });
    Theme::change(mode, None, cx);
    true
}

pub fn current(cx: &App) -> SharedString {
    Theme::global(cx).theme_name().clone()
}

/// Installed themes, sorted.
pub fn names(cx: &App) -> Vec<SharedString> {
    ThemeRegistry::global(cx)
        .sorted_themes()
        .iter()
        .map(|theme| theme.name.clone())
        .collect()
}

/// Switch to a theme and remember the choice.
pub fn choose(name: &str, cx: &mut App) {
    if apply(name, cx) {
        save_theme(name);
        cx.refresh_windows();
    }
}
