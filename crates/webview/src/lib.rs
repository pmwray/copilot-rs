//! Hidden WebView2 host for copilot.com.
//!
//! Like rusty-teams, we let the real web app handle sign-in, token refresh and
//! request signing. Each "tab" is a copilot.com page in its own WebView2 window
//! that stays hidden until the user has to act (sign in, or tick a Cloudflare
//! "verify you are human" box). All tabs share one WebView2 profile on disk, so
//! signing in once signs in every tab.
//!
//! The windows live on one thread with a tao event loop, so they never compete
//! with GPUI's message loop. The app opens tabs through [`Host`], drives each one
//! through its [`Tab`] handle and receives that tab's [`PageEvent`]s on a channel.

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tao::platform::run_return::EventLoopExtRunReturn as _;
use tao::window::{Window, WindowBuilder, WindowId};
use wry::{WebContext, WebView, WebViewBuilder};

pub const COPILOT_URL: &str = "https://copilot.com/";
/// Microsoft 365 Copilot (m365.cloud.microsoft/chat redirects here).
pub const M365_URL: &str = "https://copilot.cloud.microsoft/";
const BRIDGE_JS: &str = include_str!("../assets/bridge.js");

/// Which Copilot the pages use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Site {
    /// Copilot for personal Microsoft accounts (copilot.com).
    #[default]
    Consumer,
    /// Microsoft 365 Copilot for work accounts. Experimental.
    M365,
}

impl Site {
    pub fn key(self) -> &'static str {
        match self {
            Site::Consumer => "consumer",
            Site::M365 => "m365",
        }
    }

    pub fn from_key(key: &str) -> Site {
        if key.eq_ignore_ascii_case("m365") {
            Site::M365
        } else {
            Site::Consumer
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Site::Consumer => "Copilot (personal account)",
            Site::M365 => "Microsoft 365 Copilot (work account, experimental)",
        }
    }

    pub fn home_url(self) -> &'static str {
        match self {
            Site::Consumer => COPILOT_URL,
            Site::M365 => M365_URL,
        }
    }

    /// The page for a saved conversation. (The M365 address is a guess.)
    pub fn conversation_url(self, id: &str) -> String {
        match self {
            Site::Consumer => format!("{COPILOT_URL}chat/conversation/{id}"),
            Site::M365 => format!("{M365_URL}chat/conversation/{id}"),
        }
    }
}

static SITE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
static CAPTURE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Choose the Copilot and whether to record a capture, before opening pages.
pub fn configure(site: Site, capture: bool) {
    SITE.store(if site == Site::M365 { 1 } else { 0 }, Ordering::Relaxed);
    CAPTURE.store(capture, Ordering::Relaxed);
}

/// The Copilot chosen with [`configure`].
pub fn site() -> Site {
    if SITE.load(Ordering::Relaxed) == 1 { Site::M365 } else { Site::Consumer }
}

/// Whether this run records a capture.
pub fn capturing() -> bool {
    CAPTURE.load(Ordering::Relaxed)
}

/// Where a capture is written (Settings → Record a capture).
pub fn capture_path() -> PathBuf {
    app_data_dir().join("capture.log")
}

fn init_script() -> String {
    format!(
        "window.__copilotSite = {};\nwindow.__copilotCapture = {};\n{BRIDGE_JS}",
        js_string(site().key()),
        CAPTURE.load(Ordering::Relaxed)
    )
}

/// Remove anything that looks like a token from capture text: JWTs, bearer
/// values and secret-looking query parameters. (The bridge does this too.)
pub fn redact(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let token_char = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'+' | b'/' | b'=');
    let mut i = 0;
    while i < bytes.len() {
        let rest = &text[i..];
        // JWTs start with "eyJ" (base64 of '{"').
        if rest.starts_with("eyJ") {
            let len = rest.bytes().take_while(|&b| token_char(b)).count();
            if len >= 30 && rest[..len].contains('.') {
                out.push_str("[jwt]");
                i += len;
                continue;
            }
        }
        let lower: String = rest.chars().take(8).collect::<String>().to_ascii_lowercase();
        if lower.starts_with("bearer ") {
            let len = rest[7..].bytes().take_while(|&b| token_char(b)).count();
            if len > 0 {
                out.push_str(&rest[..7]);
                out.push_str("[redacted]");
                i += 7 + len;
                continue;
            }
        }
        // name=value in an address, where the name looks secret.
        if matches!(bytes[i], b'?' | b'&' | b';') {
            let name_len = rest[1..]
                .bytes()
                .take_while(|&b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
                .count();
            let name = &rest[1..1 + name_len];
            if rest[1 + name_len..].starts_with('=') && is_secret_name(name) {
                out.push_str(&rest[..2 + name_len]);
                out.push_str("[redacted]");
                let value_len = rest[2 + name_len..]
                    .bytes()
                    .take_while(|&b| !matches!(b, b'&' | b'#' | b'"' | b'\'' | b' ' | b'\n'))
                    .count();
                i += 2 + name_len + value_len;
                continue;
            }
        }
        let ch = rest.chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_secret_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    ["token", "auth", "key", "secret", "sig", "code", "assertion", "password"]
        .iter()
        .any(|word| name.contains(word))
}

fn append_capture(entry: &serde_json::Value) {
    use std::io::Write as _;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let line = redact(&serde_json::json!({ "ms": now, "entry": entry }).to_string());
    let path = capture_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    match std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        Ok(mut file) => {
            let _ = writeln!(file, "{line}");
        }
        Err(error) => log::warn!("couldn't write the capture: {error}"),
    }
}

pub type TabId = u64;

/// Events reported by the injected bridge script.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PageEvent {
    BridgeLoaded { url: String },
    /// The composer is (or is no longer) on screen.
    Ready { ready: bool },
    /// The page is showing the signed-out landing page.
    SignedOut {
        #[serde(rename = "signedOut")]
        signed_out: bool,
    },
    /// A Microsoft sign-in page has been waiting for the user for a moment.
    AuthRequired { url: String },
    /// A Cloudflare Turnstile check is (or is no longer) on screen.
    Challenge { visible: bool },
    HubOpen {
        #[serde(rename = "conversationId")]
        conversation_id: Option<String>,
    },
    HubClosed { code: Option<i64> },
    /// The page's address now shows this conversation (or none, on the home screen).
    Conversation {
        #[serde(rename = "conversationId")]
        conversation_id: Option<String>,
    },
    /// One raw ChatHub socket message (one or more SignalR records).
    Frame { data: String },
    SendResult {
        id: u64,
        ok: bool,
        error: Option<String>,
        /// Characters actually sent, documents pasted as text included.
        chars: Option<usize>,
        /// Nothing was sent: the documents don't fit in one message (asked for
        /// with [`SendOptions::split_if_too_long`]). `limit` is the composer's.
        #[serde(rename = "tooLong")]
        too_long: Option<bool>,
        limit: Option<usize>,
    },
    /// Pictures found in the latest reply (after [`Tab::watch_reply_images`]).
    ReplyImages { images: Vec<ImageRef> },
    /// Answer to [`Tab::load_image`]: base64 bytes, or why not.
    ImageData {
        src: String,
        mime: Option<String>,
        data: Option<String>,
        error: Option<String>,
    },
    /// Outcome of [`Tab::regenerate`].
    RegenerateResult { ok: bool, error: Option<String> },
    /// Copilot's `UsageStatus` reply: allowances, what is left, when they reset.
    Usage { data: serde_json::Value },
    /// Outcome of [`Tab::stop_generating`].
    Stopped { ok: bool, error: Option<String> },
    /// The user's saved conversations, newest first, from the page's nav pane.
    History {
        chats: Vec<HistoryItem>,
        /// A filtered refresh (only some conversations): merge, don't replace.
        #[serde(default)]
        partial: bool,
    },
    /// Messages of a conversation opened with [`Tab::open_conversation`].
    Transcript {
        #[serde(rename = "conversationId")]
        conversation_id: String,
        turns: Vec<Turn>,
    },
    /// Outcome of [`Tab::rename_conversation`] or [`Tab::delete_conversation`].
    NavResult {
        id: u64,
        ok: bool,
        error: Option<String>,
        /// The name Copilot stored, after a rename.
        title: Option<String>,
    },
    /// M365: the latest reply as read from the page (Markdown), while the chat
    /// hub's messages aren't understood. `done` once it has finished.
    DomReply {
        text: String,
        done: bool,
        #[serde(default)]
        error: Option<String>,
    },
    /// One capture entry (written to [`capture_path`], never passed on).
    Capture { entry: serde_json::Value },
    /// Diagnostic text from the bridge.
    Log { message: String },
    /// Something the user should know about a send (e.g. documents were pasted
    /// as text, or cut short).
    Notice { message: String },
    /// The user closed the page window (it is hidden, not destroyed).
    WindowHidden,
    /// The host failed to start.
    Fatal { error: String },
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct HistoryItem {
    pub id: String,
    pub title: String,
    /// Last update, milliseconds since the Unix epoch.
    pub updated: f64,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct Turn {
    /// "user" or "assistant".
    pub role: String,
    pub text: String,
    /// Pictures in an assistant reply (e.g. ones Copilot created).
    #[serde(default)]
    pub images: Vec<ImageRef>,
}

/// Part of a reply's text: Markdown, or the picture that sits there.
#[derive(Debug, Clone, PartialEq)]
pub enum Segment<'a> {
    Text(&'a str),
    Image(&'a str),
}

const IMAGE_MARKER: &str = "[[copilot-image:";

/// Split reply text at the picture markers the page leaves (`[[copilot-image:KEY]]`).
pub fn split_image_markers(text: &str) -> Vec<Segment<'_>> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find(IMAGE_MARKER) {
        let after = &rest[start + IMAGE_MARKER.len()..];
        let Some(end) = after.find("]]") else { break };
        let before = rest[..start].trim();
        if !before.is_empty() {
            out.push(Segment::Text(before));
        }
        out.push(Segment::Image(&after[..end]));
        rest = &after[end + 2..];
    }
    let rest = rest.trim();
    if !rest.is_empty() {
        out.push(Segment::Text(rest));
    }
    out
}

/// Reply text without picture markers (for copying and the API).
pub fn strip_image_markers(text: &str) -> String {
    let parts: Vec<&str> = split_image_markers(text)
        .into_iter()
        .filter_map(|s| match s {
            Segment::Text(t) => Some(t),
            Segment::Image(_) => None,
        })
        .collect();
    parts.join("\n\n")
}

/// A picture on the page; its bytes are fetched with [`Tab::load_image`].
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct ImageRef {
    pub src: String,
    #[serde(default)]
    pub alt: String,
}

/// A file to hand to Copilot's own upload control.
#[derive(Debug, Clone, Serialize)]
pub struct Attachment {
    pub name: String,
    pub mime: String,
    /// Base64 file contents.
    pub data: String,
    /// The document as Markdown, pasted into the message instead when Copilot
    /// can't take an upload (or the user prefers it).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

/// Copilot's response modes, as its model picker offers them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub enum Mode {
    /// "Auto: decides how long to think".
    #[default]
    #[serde(rename = "Magic")]
    Auto,
    /// "Quick Response: answers right away".
    #[serde(rename = "Chat")]
    Quick,
    /// "Think Deeper: think longer for better answers".
    #[serde(rename = "Reasoning")]
    ThinkDeeper,
}

impl Mode {
    pub const ALL: [Mode; 3] = [Mode::Auto, Mode::Quick, Mode::ThinkDeeper];

    /// The name the page shows.
    pub fn label(self) -> &'static str {
        match self {
            Mode::Auto => "Auto",
            Mode::Quick => "Quick Response",
            Mode::ThinkDeeper => "Think Deeper",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Mode::Auto => "Decides how long to think",
            Mode::Quick => "Answers right away",
            Mode::ThinkDeeper => "Thinks longer for better answers",
        }
    }

    /// For saving in settings.
    pub fn key(self) -> &'static str {
        match self {
            Mode::Auto => "auto",
            Mode::Quick => "quick",
            Mode::ThinkDeeper => "think-deeper",
        }
    }

    /// From a saved key or an API model name ("copilot-quick", "think-deeper"...).
    /// Anything else is Auto.
    pub fn from_name(name: &str) -> Mode {
        let name = name.to_ascii_lowercase();
        if name.contains("quick") || name.contains("fast") {
            Mode::Quick
        } else if name.contains("think") || name.contains("deep") || name.contains("reason") {
            Mode::ThinkDeeper
        } else {
            Mode::Auto
        }
    }
}

/// How the page sends a message.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SendOptions {
    /// Start a fresh conversation before sending.
    pub new_chat: bool,
    /// Paste documents as text rather than uploading them.
    pub files_as_text: bool,
    /// Pick this mode in Copilot's model picker first.
    pub mode: Option<Mode>,
    /// When documents pasted as text don't fit, send nothing and answer with
    /// `too_long` so the caller can split them; otherwise they are cut short.
    pub split_if_too_long: bool,
}

enum Command {
    Open {
        id: TabId,
        title: String,
        visible: bool,
        events: flume::Sender<PageEvent>,
    },
    Eval(TabId, String),
    SetVisible(TabId, bool),
    SetTitle(TabId, String),
    Navigate(TabId, String),
    Close(TabId),
    Shutdown,
}

/// Opens tabs. Cheap to clone.
#[derive(Clone)]
pub struct Host {
    proxy: EventLoopProxy<Command>,
    next_id: Arc<AtomicU64>,
    stopped: flume::Receiver<()>,
}

impl Host {
    /// Open a copilot.com page in a new (normally hidden) window.
    pub fn open_tab(&self, title: &str, visible: bool) -> (Tab, flume::Receiver<PageEvent>) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (events_tx, events_rx) = flume::unbounded();
        let _ = self.proxy.send_event(Command::Open {
            id,
            title: title.to_string(),
            visible,
            events: events_tx,
        });
        (
            Tab {
                id,
                proxy: self.proxy.clone(),
            },
            events_rx,
        )
    }

    /// Close every page cleanly, so WebView2 writes its cookies and storage to
    /// disk, and wait (up to `timeout`) for that to finish.
    pub fn shutdown(&self, timeout: Duration) {
        if self.proxy.send_event(Command::Shutdown).is_ok() {
            let _ = self.stopped.recv_timeout(timeout);
        }
    }
}

/// Handle for driving one page. Cheap to clone; [`Tab::close`] destroys the page.
#[derive(Clone)]
pub struct Tab {
    id: TabId,
    proxy: EventLoopProxy<Command>,
}

fn js_string(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "\"\"".into())
}

impl Tab {
    pub fn id(&self) -> TabId {
        self.id
    }

    /// Ask the page to type `text` into Copilot's composer and press Send.
    /// The outcome arrives as [`PageEvent::SendResult`] with the same `id`.
    pub fn send_message(&self, id: u64, text: &str, attachments: &[Attachment], options: &SendOptions) {
        let text = js_string(text);
        let files = serde_json::to_string(attachments).unwrap_or_else(|_| "[]".into());
        let options = serde_json::to_string(options).unwrap_or_else(|_| "{}".into());
        self.eval(format!(
            "window.__copilotBridge && window.__copilotBridge.send({id}, {text}, {files}, {options});"
        ));
    }

    /// Press "Try Again" on the latest reply. The new reply streams in as usual;
    /// the outcome of pressing arrives as [`PageEvent::RegenerateResult`].
    pub fn regenerate(&self) {
        self.eval("window.__copilotBridge && window.__copilotBridge.regenerate();".into());
    }

    /// Look for pictures in the latest reply for a while (they can appear after
    /// the text); each new one arrives in [`PageEvent::ReplyImages`].
    pub fn watch_reply_images(&self) {
        self.eval("window.__copilotBridge && window.__copilotBridge.watchReplyImages();".into());
    }

    /// Fetch a picture's bytes inside the page (with its sign-in); they arrive
    /// as [`PageEvent::ImageData`].
    pub fn load_image(&self, src: &str) {
        let src = js_string(src);
        self.eval(format!("window.__copilotBridge && window.__copilotBridge.loadImage({src});"));
    }

    /// Press the page's "Stop generating" button. The outcome arrives as
    /// [`PageEvent::Stopped`].
    pub fn stop_generating(&self) {
        self.eval("window.__copilotBridge && window.__copilotBridge.stop();".into());
    }

    pub fn new_chat(&self) {
        self.eval("window.__copilotBridge && window.__copilotBridge.newChat();".into());
    }

    /// Navigate the page to a saved conversation; its messages arrive as
    /// [`PageEvent::Transcript`].
    pub fn open_conversation(&self, id: &str) {
        self.eval(format!(
            "window.__copilotBridge && window.__copilotBridge.openConversation({});",
            js_string(id)
        ));
    }

    /// Re-fetch the conversation list; it arrives as [`PageEvent::History`].
    /// Ask the page for its usage allowances again; they arrive as [`PageEvent::Usage`].
    pub fn refresh_usage(&self) {
        self.eval("window.__copilotBridge && window.__copilotBridge.refreshUsage();".into());
    }

    pub fn refresh_history(&self) {
        self.eval("window.__copilotBridge && window.__copilotBridge.refreshHistory();".into());
    }

    /// Rename a saved conversation. The outcome arrives as [`PageEvent::NavResult`].
    pub fn rename_conversation(&self, request: u64, conversation_id: &str, title: &str) {
        self.eval(format!(
            "window.__copilotBridge && window.__copilotBridge.renameConversation({request}, {}, {});",
            js_string(conversation_id),
            js_string(title)
        ));
    }

    /// Delete a saved conversation. The outcome arrives as [`PageEvent::NavResult`].
    pub fn delete_conversation(&self, request: u64, conversation_id: &str) {
        self.eval(format!(
            "window.__copilotBridge && window.__copilotBridge.deleteConversation({request}, {});",
            js_string(conversation_id)
        ));
    }

    /// Load Copilot again from the start (refreshes the web session).
    pub fn reload(&self) {
        self.navigate(site().home_url());
    }

    pub fn navigate(&self, url: &str) {
        let _ = self.proxy.send_event(Command::Navigate(self.id, url.to_string()));
    }

    pub fn set_visible(&self, visible: bool) {
        let _ = self.proxy.send_event(Command::SetVisible(self.id, visible));
    }

    pub fn set_title(&self, title: &str) {
        let _ = self.proxy.send_event(Command::SetTitle(self.id, title.to_string()));
    }

    pub fn close(&self) {
        let _ = self.proxy.send_event(Command::Close(self.id));
    }

    fn eval(&self, js: String) {
        let _ = self.proxy.send_event(Command::Eval(self.id, js));
    }
}

/// The app's own storage: `%LOCALAPPDATA%\copilot-rs\copilot\data` on Windows.
pub fn app_data_dir() -> PathBuf {
    directories::ProjectDirs::from("dev", "copilot-rs", "copilot")
        .map(|dirs| dirs.data_local_dir().to_path_buf())
        .unwrap_or_else(|| std::env::temp_dir().join("copilot-rs"))
}

/// The WebView2 user-data folder. Its `EBWebView\Default` profile keeps cookies,
/// local storage and cache between runs.
fn webview_data_dir() -> PathBuf {
    app_data_dir().join("webview2")
}

/// Start the host thread.
pub fn spawn() -> Result<Host> {
    let (proxy_tx, proxy_rx) = flume::bounded(1);
    let (stopped_tx, stopped_rx) = flume::bounded(1);

    thread::Builder::new()
        .name("webview-host".into())
        .spawn(move || {
            if let Err(error) = run_host(proxy_tx) {
                log::error!("webview host failed: {error:#}");
            }
            let _ = stopped_tx.send(());
        })
        .context("spawning webview thread")?;

    let proxy = proxy_rx
        .recv()
        .context("webview host exited before it started")?;
    Ok(Host {
        proxy,
        next_id: Arc::new(AtomicU64::new(1)),
        stopped: stopped_rx,
    })
}

struct Page {
    // Field order matters: the webview must be dropped before its window.
    webview: WebView,
    window: Window,
    events: flume::Sender<PageEvent>,
}

fn run_host(proxy_tx: flume::Sender<EventLoopProxy<Command>>) -> Result<()> {
    let mut builder = EventLoopBuilder::<Command>::with_user_event();
    #[cfg(target_os = "windows")]
    {
        use tao::platform::windows::EventLoopBuilderExtWindows as _;
        builder.with_any_thread(true);
        // GPUI owns process DPI awareness.
        builder.with_dpi_aware(false);
    }
    #[cfg(target_os = "linux")]
    {
        use tao::platform::unix::EventLoopBuilderExtUnix as _;
        builder.with_any_thread(true);
    }
    let mut event_loop = builder.build();

    let data_dir = webview_data_dir();
    std::fs::create_dir_all(&data_dir).ok();
    let mut context = WebContext::new(Some(data_dir));

    proxy_tx
        .send(event_loop.create_proxy())
        .map_err(|_| anyhow::anyhow!("app dropped before webview started"))?;

    let mut pages: HashMap<TabId, Page> = HashMap::new();
    let mut windows: HashMap<WindowId, TabId> = HashMap::new();

    event_loop.run_return(|event, target, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::UserEvent(Command::Open {
                id,
                title,
                visible,
                events,
            }) => match open_page(target, &mut context, &title, visible, events.clone()) {
                Ok(page) => {
                    windows.insert(page.window.id(), id);
                    pages.insert(id, page);
                }
                Err(error) => {
                    log::error!("opening tab {id}: {error:#}");
                    let _ = events.send(PageEvent::Fatal {
                        error: format!("{error:#}"),
                    });
                }
            },
            Event::UserEvent(Command::Eval(id, js)) => {
                if let Some(page) = pages.get(&id) {
                    if let Err(error) = page.webview.evaluate_script(&js) {
                        log::warn!("evaluate_script failed: {error}");
                    }
                }
            }
            Event::UserEvent(Command::SetVisible(id, visible)) => {
                if let Some(page) = pages.get(&id) {
                    page.window.set_visible(visible);
                    if visible {
                        page.window.set_focus();
                    }
                }
            }
            Event::UserEvent(Command::SetTitle(id, title)) => {
                if let Some(page) = pages.get(&id) {
                    page.window.set_title(&title);
                }
            }
            Event::UserEvent(Command::Navigate(id, url)) => {
                if let Some(page) = pages.get(&id) {
                    let _ = page.webview.load_url(&url);
                }
            }
            Event::UserEvent(Command::Close(id)) => {
                if let Some(page) = pages.remove(&id) {
                    windows.remove(&page.window.id());
                }
            }
            Event::UserEvent(Command::Shutdown) => {
                windows.clear();
                pages.clear();
                *control_flow = ControlFlow::Exit;
            }
            Event::WindowEvent {
                window_id,
                event: WindowEvent::CloseRequested,
                ..
            } => {
                if let Some(page) = windows.get(&window_id).and_then(|id| pages.get(id)) {
                    page.window.set_visible(false);
                    let _ = page.events.send(PageEvent::WindowHidden);
                }
            }
            _ => {}
        }
    });
    // Give the WebView2 browser process a moment to flush cookies after the
    // last page closed, before this process can exit.
    drop(context);
    thread::sleep(Duration::from_millis(400));
    Ok(())
}

fn open_page(
    target: &tao::event_loop::EventLoopWindowTarget<Command>,
    context: &mut WebContext,
    title: &str,
    visible: bool,
    events: flume::Sender<PageEvent>,
) -> Result<Page> {
    /// The executable's icon (resource 1), if it has one.
    fn app_icon() -> Option<tao::window::Icon> {
        #[cfg(windows)]
        {
            use tao::platform::windows::IconExtWindows;
            tao::window::Icon::from_resource(1, None).ok()
        }
        #[cfg(not(windows))]
        {
            None
        }
    }

    let window = WindowBuilder::new()
        .with_title(title)
        .with_inner_size(LogicalSize::new(520.0, 760.0))
        .with_visible(visible)
        .with_window_icon(app_icon())
        .build(target)
        .context("creating webview window")?;

    let ipc_events = events.clone();
    let webview = WebViewBuilder::new_with_web_context(context)
        .with_url(site().home_url())
        .with_initialization_script(&init_script())
        .with_devtools(cfg!(debug_assertions))
        .with_ipc_handler(move |request| {
            let body = request.body();
            match serde_json::from_str::<PageEvent>(body) {
                Ok(PageEvent::Capture { entry }) => append_capture(&entry),
                Ok(event) => {
                    let _ = ipc_events.send(event);
                }
                Err(error) => log::debug!("ignoring bridge message ({error}): {body:.200}"),
            }
        })
        .build(&window)
        .context("creating WebView2 (is the WebView2 runtime installed?)")?;
    Ok(Page {
        webview,
        window,
        events,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_markers_split_and_strip() {
        let text = "Native sheet:\n\n[[copilot-image:img-2]]\n\nPreview:\n\n[[copilot-image:img-1]]";
        assert_eq!(
            split_image_markers(text),
            vec![
                Segment::Text("Native sheet:"),
                Segment::Image("img-2"),
                Segment::Text("Preview:"),
                Segment::Image("img-1"),
            ]
        );
        assert_eq!(strip_image_markers(text), "Native sheet:\n\nPreview:");
        assert_eq!(split_image_markers("plain"), vec![Segment::Text("plain")]);
    }

    #[test]
    fn capture_text_is_redacted() {
        let jwt = "eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.c2lnbmF0dXJlLXZhbHVl";
        let text = format!(
            "wss://substrate.office.com/m365Copilot/Chathub/x?ClientRequestId=1&access_token={jwt}&variants=a \
             {{\"authorization\":\"Bearer abc.def-123\",\"t\":\"{jwt}\"}} ?code=xyz#f"
        );
        let out = redact(&text);
        assert!(!out.contains("eyJhbG"), "{out}");
        assert!(!out.contains("abc.def-123"), "{out}");
        assert!(!out.contains("xyz"), "{out}");
        assert!(out.contains("ClientRequestId=1"), "{out}");
        assert!(out.contains("access_token=[redacted]&variants=a"), "{out}");
        assert!(out.contains("Bearer [redacted]"), "{out}");
        assert_eq!(redact("héllo eyJshort"), "héllo eyJshort");
    }

    #[test]
    fn sites() {
        assert_eq!(Site::from_key("m365"), Site::M365);
        assert_eq!(Site::from_key("anything"), Site::Consumer);
        assert!(Site::M365.home_url().starts_with("https://copilot.cloud.microsoft"));
        assert!(Site::Consumer.conversation_url("abc").ends_with("/chat/conversation/abc"));
    }

    #[test]
    fn mode_names() {
        assert_eq!(Mode::from_name("copilot"), Mode::Auto);
        assert_eq!(Mode::from_name("copilot-quick"), Mode::Quick);
        assert_eq!(Mode::from_name("copilot-think-deeper"), Mode::ThinkDeeper);
        assert_eq!(Mode::from_name("gpt-4o"), Mode::Auto);
        for mode in Mode::ALL {
            assert_eq!(Mode::from_name(mode.key()), mode);
        }
    }

    #[test]
    fn send_options_use_the_page_names() {
        let options = SendOptions {
            new_chat: true,
            files_as_text: false,
            mode: Some(Mode::ThinkDeeper),
            split_if_too_long: true,
        };
        assert_eq!(
            serde_json::to_string(&options).unwrap(),
            r#"{"newChat":true,"filesAsText":false,"mode":"Reasoning","splitIfTooLong":true}"#
        );
    }
}
