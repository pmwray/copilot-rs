//! The app's saved settings: `settings.json` in the app's data folder.

use serde_json::{Value, json};

fn path() -> std::path::PathBuf {
    webview::app_data_dir().join("settings.json")
}

fn load() -> Value {
    std::fs::read_to_string(path())
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

/// A saved value, if there is one.
pub fn get(key: &str) -> Option<Value> {
    load().get(key).cloned()
}

/// Save one value, keeping the rest of the file.
pub fn set(key: &str, value: Value) {
    let mut settings = load();
    settings[key] = value;
    let path = path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let text = serde_json::to_string_pretty(&settings).unwrap_or_default();
    if let Err(error) = std::fs::write(&path, text) {
        log::warn!("couldn't save settings: {error}");
    }
}

/// The API port: `COPILOT_API_PORT` for this run, else the saved one, else 4141.
pub fn api_port() -> u16 {
    api::ServerConfig::port_from_env()
        .or_else(|| saved_api_port())
        .unwrap_or(api::DEFAULT_PORT)
}

pub fn saved_api_port() -> Option<u16> {
    get("api_port")?.as_u64()?.try_into().ok()
}

pub fn save_api_port(port: u16) {
    set("api_port", json!(port));
}

/// Paste documents into the message as text rather than uploading them.
/// (They are pasted anyway when Copilot's upload is unavailable.)
pub fn files_as_text() -> bool {
    get("files_as_text").and_then(|v| v.as_bool()).unwrap_or(false)
}

pub fn save_files_as_text(on: bool) {
    set("files_as_text", json!(on));
}

/// Copilot's response mode for messages sent from the window.
pub fn mode() -> webview::Mode {
    get("mode")
        .and_then(|v| v.as_str().map(webview::Mode::from_name))
        .unwrap_or_default()
}

pub fn save_mode(mode: webview::Mode) {
    set("mode", json!(mode.key()));
}

/// Let Copilot use tools in the window's chat.
pub fn tools_enabled() -> bool {
    get("tools_enabled").and_then(|v| v.as_bool()).unwrap_or(false)
}

pub fn save_tools_enabled(on: bool) {
    set("tools_enabled", json!(on));
}

/// Which Copilot to use (takes effect at the next start). `COPILOT_SITE=m365`
/// overrides it for one run.
pub fn site() -> webview::Site {
    std::env::var("COPILOT_SITE")
        .ok()
        .or_else(|| get("site").and_then(|v| v.as_str().map(str::to_string)))
        .map(|key| webview::Site::from_key(&key))
        .unwrap_or_default()
}

pub fn save_site(site: webview::Site) {
    set("site", json!(site.key()));
}

/// Record socket and request traffic to capture.log (takes effect at the next
/// start). `COPILOT_CAPTURE=1` turns it on for one run.
pub fn capture() -> bool {
    std::env::var("COPILOT_CAPTURE").is_ok_and(|v| v == "1")
        || get("capture").and_then(|v| v.as_bool()).unwrap_or(false)
}

pub fn save_capture(on: bool) {
    set("capture", json!(on));
}

/// Show line numbers beside code blocks in replies.
pub fn line_numbers() -> bool {
    get("line_numbers").and_then(|v| v.as_bool()).unwrap_or(false)
}

pub fn save_line_numbers(on: bool) {
    set("line_numbers", json!(on));
}

/// Alt+Space opens the floating window from anywhere. Off by default: while it
/// is on, Alt+Space no longer opens the window menu in other apps.
pub fn global_shortcut() -> bool {
    get("global_shortcut").and_then(|v| v.as_bool()).unwrap_or(false)
}

pub fn save_global_shortcut(on: bool) {
    set("global_shortcut", json!(on));
}

/// A remembered window size in pixels, if it looks sane.
fn window_size(key: &str) -> Option<(f32, f32)> {
    let size = get(key)?;
    let pair = size.as_array()?;
    let width = pair.first()?.as_f64()? as f32;
    let height = pair.get(1)?.as_f64()? as f32;
    (width >= 300.0 && width <= 8000.0 && height >= 300.0 && height <= 8000.0)
        .then_some((width, height))
}

fn save_window_size(key: &str, width: f32, height: f32) {
    set(key, json!([width.round(), height.round()]));
}

/// Size of the floating (compact) window the last time it was used.
pub fn compact_size() -> Option<(f32, f32)> {
    window_size("compact_size")
}

pub fn save_compact_size(width: f32, height: f32) {
    save_window_size("compact_size", width, height);
}

/// Size of the full window the last time it was used.
pub fn full_size() -> Option<(f32, f32)> {
    window_size("full_size")
}

pub fn save_full_size(width: f32, height: f32) {
    save_window_size("full_size", width, height);
}

/// Parse a port typed by the user.
pub fn parse_port(text: &str) -> Result<u16, String> {
    match text.trim().parse::<u32>() {
        Ok(port) if (1024..=65535).contains(&port) => Ok(port as u16),
        Ok(_) => Err("Use a port from 1024 to 65535.".into()),
        Err(_) => Err("The port must be a number, e.g. 4141.".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ports_are_checked() {
        assert_eq!(parse_port(" 4141 "), Ok(4141));
        assert!(parse_port("80").is_err());
        assert!(parse_port("70000").is_err());
        assert!(parse_port("abc").is_err());
    }
}
