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
const BRIDGE_JS: &str = include_str!("../assets/bridge.js");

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
    },
    /// Copilot's `UsageStatus` reply: allowances, what is left, when they reset.
    Usage { data: serde_json::Value },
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
    /// With `new_chat`, the page starts a fresh conversation before sending.
    pub fn send_message(
        &self,
        id: u64,
        text: &str,
        attachments: &[Attachment],
        new_chat: bool,
        files_as_text: bool,
    ) {
        let text = js_string(text);
        let files = serde_json::to_string(attachments).unwrap_or_else(|_| "[]".into());
        self.eval(format!(
            "window.__copilotBridge && window.__copilotBridge.send({id}, {text}, {files}, {{ newChat: {new_chat}, filesAsText: {files_as_text} }});"
        ));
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

    /// Load copilot.com again from the start (refreshes the web session).
    pub fn reload(&self) {
        self.navigate(COPILOT_URL);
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
        .with_url(COPILOT_URL)
        .with_initialization_script(BRIDGE_JS)
        .with_devtools(cfg!(debug_assertions))
        .with_ipc_handler(move |request| {
            let body = request.body();
            match serde_json::from_str::<PageEvent>(body) {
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
