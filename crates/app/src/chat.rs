use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use api::{ApiError, ConversationInfo, ConversationOp, Reply};
use gpui::{
    AppContext as _, Context, Entity, ExternalPaths, InteractiveElement as _, IntoElement,
    ParentElement as _, PathPromptOptions, Render, ScrollHandle, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Task, Window, div,
    prelude::FluentBuilder as _, px,
};
use gpui_component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, h_flex,
    button::{Button, ButtonVariants as _},
    input::{Input, InputEvent, InputState, Textarea, TextareaState},
    scroll::{ScrollableElement as _, ScrollbarAxis},
    text::TextView,
    v_flex,
};
use protocol::{ChatEvent, TurnAssembler};
use webview::{Attachment, HistoryItem, Mode, PageEvent, SendOptions, Tab};

use crate::api_server::ApiServer;
use crate::api_tabs::{Control, MainOp, TabSummary};

mod settings_page;
mod usage_page;
mod mode_stop;
mod extras;
mod code;
mod tools_ui;

/// The API side of the window: its server, plus the tab manager's channels.
pub struct Api {
    pub server: ApiServer,
    pub main_ops: flume::Receiver<MainOp>,
    pub control: flume::Sender<Control>,
}
use crate::attachments::{PendingAttachment, human_size};

/// How often an idle window touches the web session so it stays fresh.
const KEEP_ALIVE: Duration = Duration::from_secs(10 * 60);
/// How long a retry waits for the reloaded page.
const RETRY_TIMEOUT: Duration = Duration::from_secs(90);
/// The floating window's size until you resize it.
const COMPACT_SIZE: (f32, f32) = (420.0, 600.0);
/// The full window's size when coming back from the floating window.
const FULL_SIZE: (f32, f32) = (1000.0, 760.0);

/// The window's native handle on Windows, for the tray's show/hide/topmost calls.
fn window_hwnd(window: &Window) -> Option<isize> {
    #[cfg(windows)]
    {
        use raw_window_handle::RawWindowHandle;
        if let Ok(handle) = raw_window_handle::HasWindowHandle::window_handle(window) {
            if let RawWindowHandle::Win32(win32) = handle.as_raw() {
                return Some(win32.hwnd.get());
            }
        }
    }
    let _ = window;
    None
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Role {
    User,
    Assistant,
    Notice,
}

struct Message {
    id: u64,
    role: Role,
    text: SharedString,
    /// File names sent with a user message.
    files: Vec<SharedString>,
    /// Characters Copilot received for a user message, when more than its text
    /// (documents pasted in as text).
    sent_chars: Option<usize>,
    /// Pictures in an assistant reply.
    images: Vec<extras::ReplyImage>,
    /// A reply that called tools, without its tool_call blocks (the calls
    /// show as cards instead).
    tool_text: Option<SharedString>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Connection {
    Starting,
    SignInNeeded,
    Ready,
}

/// A rename or delete waiting for the page to answer.
enum NavPending {
    Rename {
        id: String,
        title: String,
        reply: Option<Reply<ConversationInfo>>,
    },
    Delete {
        id: String,
        reply: Option<Reply<()>>,
    },
}

/// The last message sent from the window, kept so it can be retried once if the
/// web session turns out to have expired.
struct LastSend {
    id: u64,
    text: String,
    files: Vec<Attachment>,
    retried: bool,
    got_text: bool,
}

pub struct ChatView {
    page: Tab,
    composer: Entity<TextareaState>,
    messages: Vec<Message>,
    next_id: u64,
    assembler: TurnAssembler,
    /// The chat hub gave text for the current turn (so a reply read from the
    /// M365 page is ignored).
    hub_text: bool,
    connection: Connection,
    challenge: bool,
    page_visible: bool,
    /// Set while a turn is in flight.
    streaming: bool,
    /// Index into `messages` of the assistant reply being streamed.
    pending_reply: Option<usize>,
    progress: Option<SharedString>,
    scroll: ScrollHandle,

    last_send: Option<LastSend>,
    /// The page is reloading to refresh the session; resend once it is ready.
    retry_pending: bool,

    history: Vec<HistoryItem>,
    history_scroll: ScrollHandle,
    /// Conversation shown in the transcript, if it is a saved one.
    active_conversation: Option<String>,
    /// Conversation we asked the page to open and are waiting on.
    opening: Option<String>,
    hovered_chat: Option<String>,
    renaming: Option<(String, Entity<InputState>)>,
    confirm_delete: Option<String>,
    pending_nav: HashMap<u64, NavPending>,
    next_nav: u64,

    attachments: Vec<PendingAttachment>,

    /// The API server, unless it is turned off.
    api_server: Option<ApiServer>,
    /// What the API tabs are doing.
    api_tabs_status: SharedString,
    api_tabs: Vec<TabSummary>,
    api_control: Option<flume::Sender<Control>>,

    /// The sidebar is showing (it can be hidden with the panel button on its header).
    sidebar_open: bool,
    /// The settings page is showing in place of the chat.
    settings_open: bool,
    /// The usage page is showing in place of the chat.
    usage_open: bool,
    /// Copilot's response mode for messages sent from the window.
    mode: Mode,
    /// Stop was pressed; waiting for the page to confirm.
    stopping: bool,
    /// Follow-ups Copilot suggested after its last reply.
    suggestions: Vec<SharedString>,
    /// Text last copied with a message's Copy button (it reads "Copied").
    copied: Option<SharedString>,
    /// The code block last copied (message id, block), so it reads "Copied".
    copied_code: Option<(u64, usize)>,
    /// Line numbers beside code blocks.
    line_numbers: bool,
    /// Documents too long for one message: the parts still to send, how many
    /// there are in all, files that go with the last, and the user message.
    parts: std::collections::VecDeque<String>,
    parts_total: usize,
    parts_files: Vec<Attachment>,
    parts_message: u64,
    /// Copilot's allowances, as last read from the page.
    usage: Option<crate::usage::Usage>,
    /// Messages in this conversation and the most it may hold, from Copilot.
    turns: Option<(u32, u32)>,
    _usage_refresh: Option<Task<()>>,
    port_input: Entity<InputState>,
    /// Outcome of the last settings change: (worked, message).
    settings_note: Option<(bool, SharedString)>,

    /// Copilot may use tools (the Tools button).
    tools_on: bool,
    toolbox: Option<std::sync::Arc<crate::tools::Toolbox>>,
    toolbox_loading: bool,
    /// The tool instructions have gone out in this conversation.
    tools_announced: bool,
    tool_runs: Vec<tools_ui::ToolRun>,
    next_run: u64,
    /// Rounds of tools since your last message, and whether Copilot has been
    /// asked again after refusing.
    tool_rounds: u32,
    tool_nudged: bool,
    /// Stop was pressed: results aren't sent on by themselves.
    tools_halted: bool,
    /// Tools you chose "Always allow" for since they were loaded.
    extra_allowed: Vec<String>,

    /// The small floating chat window (no sidebar, above other windows).
    compact: bool,
    /// The window is hidden in the tray.
    hidden: bool,

    _tray: Task<()>,
    _subscriptions: Vec<Subscription>,
    _rename_subscription: Option<Subscription>,
    _event_pump: Task<()>,
    _main_ops: Option<Task<()>>,
    _keep_alive: Task<()>,
    _history_refresh: Option<Task<()>>,
    _retry_timeout: Option<Task<()>>,
}

impl ChatView {
    pub fn new(
        page: Tab,
        page_events: flume::Receiver<PageEvent>,
        api: Option<Api>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let composer = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(1, 8)
                .submit_on_enter(true)
                .placeholder("Message Copilot  (Enter to send, Shift+Enter for a new line)")
        });

        let subscriptions = vec![cx.subscribe_in(
            &composer,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { shift: false, .. } = event {
                    this.submit(window, cx);
                }
            },
        )];

        let event_pump = cx.spawn(async move |this, cx| {
            while let Ok(event) = page_events.recv_async().await {
                if this
                    .update(cx, |this, cx| this.on_page_event(event, cx))
                    .is_err()
                {
                    break;
                }
            }
        });

        let (api_server, main_ops, api_control) = match api {
            Some(api) => (Some(api.server), Some(api.main_ops), Some(api.control)),
            None => (None, None, None),
        };
        let port_input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(crate::settings::api_port().to_string())
                .placeholder("4141")
        });
        let main_ops = main_ops.map(|ops| {
            cx.spawn(async move |this, cx| {
                while let Ok(op) = ops.recv_async().await {
                    if this.update(cx, |this, cx| this.on_main_op(op, cx)).is_err() {
                        break;
                    }
                }
            })
        });

        // Touch the session now and then while idle, so it doesn't go stale.
        let keep_alive = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(KEEP_ALIVE).await;
                let alive = this.update(cx, |this, _| {
                    if !this.streaming && this.connection == Connection::Ready {
                        this.page.refresh_history();
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        });

        let tray_rx = crate::tray::spawn(crate::settings::global_shortcut());
        let tray_task = cx.spawn_in(window, async move |this, cx| {
            while let Ok(command) = tray_rx.recv_async().await {
                if this
                    .update_in(cx, |this, window, cx| this.on_tray(command, window, cx))
                    .is_err()
                {
                    break;
                }
            }
        });

        // Closing the window hides it in the tray instead of quitting.
        let close_view = cx.entity().downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            let _ = close_view.update(cx, |this, cx| this.hide_to_tray(window, cx));
            false
        });

        let mut this = Self {
            page,
            composer,
            messages: Vec::new(),
            next_id: 1,
            assembler: TurnAssembler::new(),
            hub_text: false,
            connection: Connection::Starting,
            challenge: false,
            page_visible: false,
            streaming: false,
            pending_reply: None,
            progress: None,
            scroll: ScrollHandle::new(),
            last_send: None,
            retry_pending: false,
            history: Vec::new(),
            history_scroll: ScrollHandle::new(),
            active_conversation: None,
            opening: None,
            hovered_chat: None,
            renaming: None,
            confirm_delete: None,
            pending_nav: HashMap::new(),
            next_nav: 1,
            attachments: Vec::new(),
            api_server,
            api_tabs_status: SharedString::default(),
            api_tabs: Vec::new(),
            api_control,
            sidebar_open: true,
            settings_open: false,
            usage_open: false,
            mode: crate::settings::mode(),
            stopping: false,
            suggestions: Vec::new(),
            copied: None,
            copied_code: None,
            line_numbers: crate::settings::line_numbers(),
            parts: Default::default(),
            parts_total: 0,
            parts_files: Vec::new(),
            parts_message: 0,
            usage: None,
            turns: None,
            _usage_refresh: None,
            port_input,
            settings_note: None,
            tools_on: crate::settings::tools_enabled(),
            toolbox: None,
            toolbox_loading: false,
            tools_announced: false,
            tool_runs: Vec::new(),
            next_run: 1,
            tool_rounds: 0,
            tool_nudged: false,
            tools_halted: false,
            extra_allowed: Vec::new(),
            compact: false,
            hidden: false,
            _tray: tray_task,
            _subscriptions: subscriptions,
            _rename_subscription: None,
            _event_pump: event_pump,
            _main_ops: main_ops,
            _keep_alive: keep_alive,
            _history_refresh: None,
            _retry_timeout: None,
        };
        if this.tools_on {
            this.load_toolbox(cx);
        }
        this
    }

    fn push(&mut self, role: Role, text: impl Into<SharedString>) -> usize {
        let id = self.next_id;
        self.next_id += 1;
        self.messages.push(Message {
            id,
            role,
            text: text.into(),
            files: Vec::new(),
            sent_chars: None,
            images: Vec::new(),
            tool_text: None,
        });
        self.scroll.scroll_to_bottom();
        self.messages.len() - 1
    }

    fn set_page_visible(&mut self, visible: bool) {
        self.page_visible = visible;
        self.page.set_visible(visible);
    }

    // ---- Tray and the floating window -------------------------------------------

    /// Remember the window's size for the mode it is in, so it comes back the same.
    fn remember_size(&self, window: &Window) {
        let size = window.bounds().size;
        let (width, height) = (size.width.as_f32(), size.height.as_f32());
        if self.compact {
            crate::settings::save_compact_size(width, height);
        } else {
            crate::settings::save_full_size(width, height);
        }
    }

    /// Resize the window to a remembered size (or the default).
    fn resize_to(window: &mut Window, size: Option<(f32, f32)>, default: (f32, f32)) {
        let (width, height) = size.unwrap_or(default);
        window.resize(gpui::size(px(width), px(height)));
    }

    /// The composer's placeholder: the long hint has no room in the floating window.
    fn sync_composer_placeholder(&self, window: &mut Window, cx: &mut Context<Self>) {
        let text = if self.compact {
            "Message Copilot"
        } else {
            "Message Copilot  (Enter to send, Shift+Enter for a new line)"
        };
        self.composer.update(cx, |state, cx| state.set_placeholder(text, window, cx));
    }

    /// Make a native window call once gpui has finished the current update.
    /// Windows delivers the messages such a call causes (resize, activate, paint)
    /// straight to gpui's window procedure, which can't take the app while an
    /// update holds it ("RefCell already borrowed", and the frame or input is
    /// dropped). A task runs from the main thread's loop, outside any update.
    fn after_update(window: &mut Window, cx: &mut Context<Self>, call: impl FnOnce(isize) + 'static) {
        let Some(hwnd) = window_hwnd(window) else { return };
        cx.spawn(async move |_, _| call(hwnd)).detach();
    }

    /// The X (or Alt+Space while it is showing): hide in the tray and keep running.
    pub(super) fn hide_to_tray(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.remember_size(window);
        self.hidden = true;
        Self::after_update(window, cx, |hwnd| crate::tray::show_window(hwnd, false));
        cx.notify();
    }

    /// The tray icon or Alt+Space: bring up the small floating window.
    pub(super) fn show_floating(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.compact {
            self.remember_size(window);
            self.compact = true;
        }
        Self::resize_to(window, crate::settings::compact_size(), COMPACT_SIZE);
        self.hidden = false;
        // Show it, keep it on top, then give it focus: in that order, after this update.
        if let Some(hwnd) = window_hwnd(window) {
            cx.spawn_in(window, async move |_, cx| {
                crate::tray::set_topmost(hwnd, true);
                crate::tray::show_window(hwnd, true);
                let _ = cx.update(|window, _| window.activate_window());
            })
            .detach();
        }
        self.sync_composer_placeholder(window, cx);
        cx.notify();
    }

    /// The full window's Float button: shrink to the floating window.
    pub(super) fn collapse_to_floating(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.compact {
            return;
        }
        self.remember_size(window);
        self.compact = true;
        Self::resize_to(window, crate::settings::compact_size(), COMPACT_SIZE);
        Self::after_update(window, cx, |hwnd| crate::tray::set_topmost(hwnd, true));
        self.sync_composer_placeholder(window, cx);
        cx.notify();
    }

    /// The floating window's Expand button: back to the full window.
    pub(super) fn expand_to_full(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.compact {
            return;
        }
        self.remember_size(window);
        self.compact = false;
        Self::resize_to(window, crate::settings::full_size(), FULL_SIZE);
        Self::after_update(window, cx, |hwnd| crate::tray::set_topmost(hwnd, false));
        self.sync_composer_placeholder(window, cx);
        cx.notify();
    }

    /// A command from the tray icon or the global shortcut (Alt+Space).
    fn on_tray(&mut self, command: crate::tray::TrayCommand, window: &mut Window, cx: &mut Context<Self>) {
        match command {
            crate::tray::TrayCommand::Toggle => {
                if self.hidden {
                    self.show_floating(window, cx);
                } else if !self.compact {
                    // Showing the full window: switch to the floating one instead.
                    self.collapse_to_floating(window, cx);
                    window.activate_window();
                } else {
                    self.hide_to_tray(window, cx);
                }
            }
            crate::tray::TrayCommand::Show => {
                if self.hidden {
                    self.show_floating(window, cx);
                } else {
                    if !self.compact {
                        self.collapse_to_floating(window, cx);
                    }
                    window.activate_window();
                }
            }
            crate::tray::TrayCommand::Quit => {
                self.remember_size(window);
                window.remove_window();
            }
        }
    }

    // ---- Sending ---------------------------------------------------------------

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.composer.read(cx).value().trim().to_string();
        if (text.is_empty() && self.attachments.is_empty()) || self.streaming {
            return;
        }
        if self.connection != Connection::Ready {
            self.push(
                Role::Notice,
                "Copilot isn't ready yet. Sign in using the page window first.",
            );
            cx.notify();
            return;
        }
        self.composer
            .update(cx, |state, cx| state.set_value("", window, cx));

        let attachments = std::mem::take(&mut self.attachments);
        self.suggestions.clear();
        let index = self.push(Role::User, text.clone());
        self.messages[index].files = attachments.iter().map(|a| a.name.clone().into()).collect();
        let id = self.messages[index].id;
        self.streaming = true;
        self.pending_reply = None;
        self.progress = Some(if attachments.is_empty() {
            "Sending…".into()
        } else {
            "Uploading attachments…".into()
        });
        cx.notify();

        // With tools on, the first message also carries their instructions.
        let text = self.outgoing_text(text);
        if attachments.is_empty() {
            self.send(id, text, Vec::new());
            return;
        }
        // Read and encode files off the UI thread, then hand them to the page.
        let load = cx.background_executor().spawn(async move {
            attachments
                .iter()
                .map(PendingAttachment::load)
                .collect::<anyhow::Result<Vec<_>>>()
        });
        cx.spawn(async move |this, cx| {
            let loaded = load.await;
            this.update(cx, |this, cx| match loaded {
                Ok(files) => this.send(id, text, files),
                Err(error) => {
                    this.streaming = false;
                    this.progress = None;
                    this.push(Role::Notice, format!("Couldn't read attachment: {error:#}"));
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn send_options(&self) -> SendOptions {
        SendOptions {
            new_chat: false,
            files_as_text: crate::settings::files_as_text(),
            mode: Some(self.mode),
            split_if_too_long: true,
        }
    }

    fn send(&mut self, id: u64, text: String, files: Vec<Attachment>) {
        self.page.send_message(id, &text, &files, &self.send_options());
        self.last_send = Some(LastSend {
            id,
            text,
            files,
            retried: false,
            got_text: false,
        });
    }

    /// A send failed before Copilot answered. That is usually an expired web
    /// session, so reload the page (copilot.com signs in again by itself) and
    /// send once more; only report the failure if that doesn't help.
    fn fail_or_retry(&mut self, reason: String, cx: &mut Context<Self>) {
        let retry = self
            .last_send
            .as_ref()
            .is_some_and(|last| !last.retried && !last.got_text);
        if !retry {
            self.streaming = false;
            self.pending_reply = None;
            self.progress = None;
            self.retry_pending = false;
            self.push(Role::Notice, reason);
            return;
        }
        log::info!("send failed ({reason}); refreshing the session and retrying");
        if let Some(last) = &mut self.last_send {
            last.retried = true;
        }
        self.retry_pending = true;
        self.connection = Connection::Starting;
        self.progress = Some("Refreshing the Copilot session…".into());
        match &self.active_conversation {
            Some(id) => self
                .page
                .navigate(&webview::site().conversation_url(&id)),
            None => self.page.reload(),
        }
        let timer = cx.background_executor().timer(RETRY_TIMEOUT);
        self._retry_timeout = Some(cx.spawn(async move |this, cx| {
            timer.await;
            this.update(cx, |this, cx| {
                if this.retry_pending {
                    this.retry_pending = false;
                    this.streaming = false;
                    this.progress = None;
                    this.push(
                        Role::Notice,
                        "Couldn't refresh the Copilot session. Use \"Show web page\" to sign in.",
                    );
                    cx.notify();
                }
            })
            .ok();
        }));
    }

    fn resend_after_refresh(&mut self) {
        self.retry_pending = false;
        self._retry_timeout = None;
        if let Some(last) = &self.last_send {
            self.progress = Some("Sending…".into());
            self.assembler = TurnAssembler::new();
            self.page
                .send_message(last.id, &last.text, &last.files, &self.send_options());
        }
    }

    // ---- Attachments -----------------------------------------------------------

    fn pick_attachments(&mut self, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Attach".into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = paths.await {
                this.update(cx, |this, cx| this.add_attachments(paths, cx)).ok();
            }
        })
        .detach();
    }

    fn add_attachments(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        for path in paths {
            if self.attachments.iter().any(|a| a.path == path) {
                continue;
            }
            match PendingAttachment::from_path(path) {
                Ok(attachment) => self.attachments.push(attachment),
                Err(error) => {
                    self.push(Role::Notice, format!("Can't attach: {error:#}"));
                }
            }
        }
        cx.notify();
    }

    // ---- Conversations ---------------------------------------------------------

    fn reset_transcript(&mut self) {
        self.messages.clear();
        self.streaming = false;
        self.pending_reply = None;
        self.progress = None;
        self.retry_pending = false;
        self.last_send = None;
        self.assembler = TurnAssembler::new();
        self.turns = None;
        self.stopping = false;
        self.suggestions.clear();
        self.cancel_parts();
        self.reset_tools();
    }

    fn new_chat(&mut self, cx: &mut Context<Self>) {
        self.reset_transcript();
        self.active_conversation = None;
        self.opening = None;
        self.page.new_chat();
        cx.notify();
    }

    fn open_conversation(&mut self, id: String, cx: &mut Context<Self>) {
        if self.streaming || self.active_conversation.as_deref() == Some(id.as_str()) {
            return;
        }
        self.reset_transcript();
        self.progress = Some("Loading conversation…".into());
        self.active_conversation = Some(id.clone());
        self.opening = Some(id.clone());
        self.page.open_conversation(&id);
        cx.notify();
    }

    /// Ask for the history now and again shortly after, since Copilot names new
    /// chats a moment after the first reply.
    fn schedule_history_refresh(&mut self, cx: &mut Context<Self>) {
        self.page.refresh_history();
        let page = self.page.clone();
        let timer = cx.background_executor().timer(Duration::from_secs(4));
        self._history_refresh = Some(cx.spawn(async move |_, _| {
            timer.await;
            page.refresh_history();
        }));
    }

    /// Read the allowances again shortly after a turn, once Copilot has counted it.
    fn schedule_usage_refresh(&mut self, cx: &mut Context<Self>) {
        let page = self.page.clone();
        let timer = cx.background_executor().timer(Duration::from_secs(3));
        self._usage_refresh = Some(cx.spawn(async move |_, _| {
            timer.await;
            page.refresh_usage();
        }));
    }

    fn set_usage(&mut self, data: &serde_json::Value) {
        match crate::usage::Usage::parse(data, crate::usage::now()) {
            Some(usage) => {
                log::info!(
                    "usage: {}",
                    usage
                        .meters
                        .iter()
                        .map(|m| format!("{} {}/{}", m.resource, m.remaining, m.total))
                        .collect::<Vec<_>>()
                        .join(", ")
                );
                self.usage = Some(usage);
            }
            None => log::warn!("usage: couldn't read the reply"),
        }
    }

    /// Characters in this conversation so far, documents pasted as text included.
    fn context_chars(&self) -> usize {
        self.messages
            .iter()
            .filter(|m| m.role != Role::Notice)
            .map(|m| m.sent_chars.unwrap_or(0).max(m.text.len()))
            .sum()
    }

    fn info(&self, id: &str) -> Option<ConversationInfo> {
        self.history.iter().find(|c| c.id == id).map(|c| ConversationInfo {
            id: c.id.clone(),
            title: c.title.clone(),
            updated_ms: c.updated,
        })
    }

    fn request_rename(
        &mut self,
        id: String,
        title: String,
        reply: Option<Reply<ConversationInfo>>,
    ) {
        let request = self.next_nav;
        self.next_nav += 1;
        self.page.rename_conversation(request, &id, &title);
        // Show the new name straight away; a failure puts the old one back.
        if let Some(chat) = self.history.iter_mut().find(|c| c.id == id) {
            chat.title = title.clone();
        }
        self.pending_nav
            .insert(request, NavPending::Rename { id, title, reply });
    }

    fn request_delete(&mut self, id: String, reply: Option<Reply<()>>) {
        let request = self.next_nav;
        self.next_nav += 1;
        self.page.delete_conversation(request, &id);
        self.pending_nav.insert(request, NavPending::Delete { id, reply });
    }

    fn on_nav_result(
        &mut self,
        request: u64,
        ok: bool,
        error: Option<String>,
        title: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(pending) = self.pending_nav.remove(&request) else {
            return;
        };
        let error = error.unwrap_or_else(|| "Copilot refused".into());
        match pending {
            NavPending::Rename {
                id,
                title: wanted,
                reply,
            } => {
                if ok {
                    let title = title.unwrap_or(wanted);
                    if let Some(chat) = self.history.iter_mut().find(|c| c.id == id) {
                        chat.title = title.clone();
                    }
                    if let Some(reply) = reply {
                        let info = self.info(&id).unwrap_or(ConversationInfo {
                            id,
                            title,
                            updated_ms: now_millis(),
                        });
                        let _ = reply.send(Ok(info));
                    }
                } else {
                    log::warn!("rename failed: {error}");
                    match reply {
                        Some(reply) => {
                            let _ = reply.send(Err(ApiError::new(502, error)));
                        }
                        None => {
                            self.push(Role::Notice, format!("Couldn't rename: {error}"));
                        }
                    }
                }
            }
            NavPending::Delete { id, reply } => {
                if ok {
                    self.history.retain(|c| c.id != id);
                    if self.active_conversation.as_deref() == Some(id.as_str()) {
                        self.new_chat(cx);
                    }
                    if let Some(reply) = reply {
                        let _ = reply.send(Ok(()));
                    }
                } else {
                    log::warn!("delete failed: {error}");
                    match reply {
                        Some(reply) => {
                            let _ = reply.send(Err(ApiError::new(502, error)));
                        }
                        None => {
                            self.push(Role::Notice, format!("Couldn't delete: {error}"));
                        }
                    }
                }
            }
        }
        self.schedule_history_refresh(cx);
    }

    // ---- Sidebar editing -------------------------------------------------------

    fn start_rename(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let title = self
            .history
            .iter()
            .find(|c| c.id == id)
            .map(|c| c.title.clone())
            .unwrap_or_default();
        let state = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(title)
                .placeholder("Name (Enter to save, Esc to cancel)")
        });
        state.update(cx, |state, cx| {
            state.focus(window, cx);
            state.select_all(window, cx);
        });
        self._rename_subscription = Some(cx.subscribe_in(
            &state,
            window,
            |this, _, event: &InputEvent, _, cx| match event {
                InputEvent::PressEnter { .. } => this.commit_rename(cx),
                InputEvent::Blur => this.cancel_rename(cx),
                _ => {}
            },
        ));
        self.confirm_delete = None;
        self.renaming = Some((id, state));
        cx.notify();
    }

    fn commit_rename(&mut self, cx: &mut Context<Self>) {
        let Some((id, state)) = self.renaming.take() else {
            return;
        };
        self._rename_subscription = None;
        let title = state.read(cx).value().trim().to_string();
        let unchanged = self.history.iter().any(|c| c.id == id && c.title == title);
        if !title.is_empty() && !unchanged {
            self.request_rename(id, title, None);
        }
        cx.notify();
    }

    fn cancel_rename(&mut self, cx: &mut Context<Self>) {
        self.renaming = None;
        self._rename_subscription = None;
        cx.notify();
    }

    // ---- Requests from the API -------------------------------------------------

    fn on_main_op(&mut self, op: MainOp, cx: &mut Context<Self>) {
        match op {
            MainOp::RefreshHistory => self.schedule_history_refresh(cx),
            MainOp::Status(status) => self.api_tabs_status = status.into(),
            MainOp::Tabs(tabs) => self.api_tabs = tabs,
            MainOp::Usage(data) => self.set_usage(&data),
            MainOp::Conversation(op) => match op {
                ConversationOp::List { reply } => {
                    let result = if self.history.is_empty() && self.connection != Connection::Ready
                    {
                        Err(ApiError::unavailable(
                            "Copilot isn't signed in yet; open the app and sign in",
                        ))
                    } else {
                        Ok(self
                            .history
                            .iter()
                            .map(|c| ConversationInfo {
                                id: c.id.clone(),
                                title: c.title.clone(),
                                updated_ms: c.updated,
                            })
                            .collect())
                    };
                    let _ = reply.send(result);
                }
                ConversationOp::Rename { id, title, reply } => {
                    if self.info(&id).is_none() {
                        let _ = reply.send(Err(ApiError::not_found(&id)));
                    } else {
                        self.request_rename(id, title, Some(reply));
                    }
                }
                ConversationOp::Delete { id, reply } => {
                    if self.info(&id).is_none() {
                        let _ = reply.send(Err(ApiError::not_found(&id)));
                    } else {
                        self.request_delete(id, Some(reply));
                    }
                }
                ConversationOp::Usage { reply } => {
                    let _ = reply.send(match &mut self.usage {
                        Some(usage) => {
                            usage.refresh_texts(crate::usage::now());
                            Ok(usage.to_json())
                        }
                        None => Err(ApiError::unavailable(
                            "Copilot hasn't reported usage yet; it does when its page loads",
                        )),
                    });
                }
                ConversationOp::Get { reply, .. } => {
                    // Reading is done in an API tab; never routed here.
                    let _ = reply.send(Err(ApiError::new(500, "misrouted request")));
                }
            },
        }
        cx.notify();
    }

    // ---- Page events -----------------------------------------------------------

    fn on_page_event(&mut self, event: PageEvent, cx: &mut Context<Self>) {
        log::debug!("page event: {event:?}");
        match event {
            PageEvent::BridgeLoaded { url } => log::info!("bridge loaded at {url}"),
            PageEvent::Ready { ready } => {
                if ready {
                    self.connection = Connection::Ready;
                    // Signed in: tuck the page away again unless a check is showing.
                    if self.page_visible && !self.challenge {
                        self.set_page_visible(false);
                    }
                    if self.retry_pending {
                        self.resend_after_refresh();
                    }
                } else if self.connection == Connection::Ready {
                    self.connection = Connection::Starting;
                    if self.streaming && !self.retry_pending && self.pending_reply.is_none() {
                        self.fail_or_retry("Copilot's page lost its session".into(), cx);
                    }
                }
            }
            PageEvent::SignedOut { signed_out: true } => {
                self.connection = Connection::SignInNeeded;
            }
            PageEvent::AuthRequired { .. } => {
                // Silent sign-in didn't complete: the user has to act.
                self.connection = Connection::SignInNeeded;
                if !self.page_visible {
                    self.set_page_visible(true);
                }
            }
            PageEvent::SignedOut { signed_out: false } => {}
            PageEvent::Challenge { visible } => {
                self.challenge = visible;
                if visible {
                    self.progress = Some("Copilot wants you to verify you're human…".into());
                    self.set_page_visible(true);
                } else if self.connection == Connection::Ready {
                    self.set_page_visible(false);
                    if self.streaming {
                        self.progress = Some("Waiting for Copilot…".into());
                    }
                }
            }
            PageEvent::HubOpen { conversation_id } => {
                log::info!("chat hub connected (conversation {conversation_id:?})");
            }
            PageEvent::HubClosed { code } => log::info!("chat hub closed ({code:?})"),
            PageEvent::Conversation { conversation_id } => {
                // A new chat got its id: highlight it in the sidebar.
                if self.streaming && self.opening.is_none() && conversation_id.is_some() {
                    self.active_conversation = conversation_id;
                }
            }
            PageEvent::Frame { data } => {
                if std::env::var_os("COPILOT_DUMP_FRAMES").is_some() {
                    log::info!("frame: {data:.2000}");
                }
                for chat_event in self.assembler.feed(&data) {
                    match &chat_event {
                        ChatEvent::BotText { .. } => self.hub_text = true,
                        // M365: a hub that ended the turn without text we
                        // understood leaves the answer to the page reading.
                        ChatEvent::TurnCompleted { .. } if webview::site() == webview::Site::M365 && !self.hub_text => {
                            log::info!("M365: hub turn ended without readable text; using the page's reply");
                            continue;
                        }
                        _ => {}
                    }
                    self.on_chat_event(chat_event, cx);
                }
            }
            PageEvent::DomReply { text, done, error } => {
                if !self.hub_text && self.streaming {
                    if !text.is_empty() {
                        let message_id = "page-reply".to_string();
                        self.on_chat_event(ChatEvent::BotText { message_id, text }, cx);
                    }
                    if done {
                        self.on_chat_event(ChatEvent::TurnCompleted { error }, cx);
                    }
                }
            }
            PageEvent::Capture { .. } => {}
            PageEvent::SendResult { too_long: Some(true), limit, .. } if self.streaming => {
                self.start_parts(limit.unwrap_or(128_000), cx);
            }
            PageEvent::SendResult { id, ok, error, chars, .. } => {
                if let (true, Some(chars)) = (ok, chars) {
                    let in_parts = self.parts_total > 0;
                    if let Some(message) = self.messages.iter_mut().find(|m| m.id == id) {
                        // In parts, the message's size is all the parts together.
                        message.sent_chars = Some(if in_parts {
                            message.sent_chars.unwrap_or(0) + chars
                        } else {
                            chars
                        });
                    }
                }
                if !ok {
                    self.cancel_parts();
                }
                if ok {
                    self.hub_text = false;
                    self.progress = Some("Waiting for Copilot…".into());
                } else if self.streaming {
                    self.fail_or_retry(format!("Couldn't send: {}", error.unwrap_or_default()), cx);
                }
            }
            PageEvent::History { chats, partial } => {
                if partial {
                    log::info!("history: {} updated conversations", chats.len());
                    merge_history(&mut self.history, chats);
                } else {
                    log::info!("history: {} conversations", chats.len());
                    self.history = chats;
                }
            }
            PageEvent::Transcript {
                conversation_id,
                turns,
            } => {
                if self.opening.as_deref() == Some(conversation_id.as_str()) {
                    self.opening = None;
                    self.reset_transcript();
                    for turn in turns {
                        let role = if turn.role == "user" {
                            Role::User
                        } else {
                            Role::Assistant
                        };
                        let index = self.push(role, turn.text);
                        if !turn.images.is_empty() {
                            self.add_images(index, turn.images);
                        }
                    }
                    if self.messages.is_empty() {
                        self.push(Role::Notice, "This conversation has no messages to show.");
                    }
                }
            }
            PageEvent::NavResult {
                id,
                ok,
                error,
                title,
            } => self.on_nav_result(id, ok, error, title, cx),
            PageEvent::Log { message } => log::info!("bridge: {message}"),
            PageEvent::Usage { data } => self.set_usage(&data),
            PageEvent::Stopped { ok, error } => self.on_stopped(ok, error, cx),
            PageEvent::ReplyImages { images } => self.on_reply_images(images),
            PageEvent::ImageData { src, mime, data, error } => self.on_image_data(src, mime, data, error),
            PageEvent::RegenerateResult { ok, error } => self.on_regenerate_result(ok, error),
            PageEvent::Notice { message } => {
                log::info!("bridge notice: {message}");
                self.push(Role::Notice, message);
            }
            PageEvent::WindowHidden => self.page_visible = false,
            PageEvent::Fatal { error } => {
                self.push(Role::Notice, format!("Web session failed: {error}"));
            }
        }
        cx.notify();
    }

    fn on_chat_event(&mut self, event: ChatEvent, cx: &mut Context<Self>) {
        if let ChatEvent::Turns { used, max } = event {
            if self.streaming {
                self.turns = Some((used, max));
            }
            return;
        }
        // Frames for turns we didn't start (e.g. history replay) are ignored.
        if !self.streaming {
            return;
        }
        match event {
            ChatEvent::BotText { text, .. } => {
                if let Some(last) = &mut self.last_send {
                    last.got_text = true;
                }
                self.progress = None;
                match self.pending_reply {
                    Some(index) => self.messages[index].text = text.into(),
                    None => self.pending_reply = Some(self.push(Role::Assistant, text)),
                }
                self.scroll.scroll_to_bottom();
            }
            ChatEvent::Progress { text } => self.progress = Some(text.into()),
            ChatEvent::Suggestions(list) => {
                // Mid-way through a document in parts, suggestions are beside the point.
                if self.parts.is_empty() {
                    self.suggestions = list.into_iter().map(SharedString::from).collect();
                }
            }
            ChatEvent::TurnCompleted { error } => {
                if let Some(error) = error {
                    self.cancel_parts();
                    if self.pending_reply.is_none() {
                        self.fail_or_retry(format!("Copilot reported: {error}"), cx);
                        return;
                    }
                    self.push(Role::Notice, format!("Copilot reported: {error}"));
                }
                let reply = self.pending_reply;
                self.streaming = false;
                self.pending_reply = None;
                self.progress = None;
                self.stopping = false;
                if !self.parts.is_empty() {
                    self.send_next_part(cx);
                    return;
                }
                self.parts_total = 0;
                // Pictures can show up in the page after the text has finished.
                self.page.watch_reply_images();
                self.schedule_history_refresh(cx);
                self.schedule_usage_refresh(cx);
                // Tool calls in the reply: run them (after you allow it).
                self.after_reply(reply, cx);
            }
            ChatEvent::Turns { .. } => {}
        }
    }

    // ---- Rendering -------------------------------------------------------------

    fn render_history_row(
        &self,
        index: usize,
        chat: &HistoryItem,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let theme = cx.theme().clone();
        let id = chat.id.clone();
        let active = self.active_conversation.as_deref() == Some(chat.id.as_str());

        if let Some((renaming, state)) = &self.renaming {
            if *renaming == chat.id {
                return div()
                    .id(("chat", index))
                    .py_1()
                    .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                        if event.keystroke.key == "escape" {
                            this.cancel_rename(cx);
                        }
                    }))
                    .child(Input::new(state).small())
                    .into_any_element();
            }
        }

        if self.confirm_delete.as_deref() == Some(chat.id.as_str()) {
            let delete_id = id.clone();
            return v_flex()
                .id(("chat", index))
                .gap_1()
                .p_2()
                .rounded_md()
                .bg(theme.muted)
                .text_sm()
                .child(div().truncate().child(format!("Delete \u{201c}{}\u{201d}?", chat.title)))
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            Button::new(("confirm-delete", index))
                                .danger()
                                .xsmall()
                                .label("Delete")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.confirm_delete = None;
                                    this.request_delete(delete_id.clone(), None);
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new(("cancel-delete", index))
                                .ghost()
                                .xsmall()
                                .label("Cancel")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.confirm_delete = None;
                                    cx.notify();
                                })),
                        ),
                )
                .into_any_element();
        }

        let hovered = self.hovered_chat.as_deref() == Some(chat.id.as_str());
        let (hover_id, open_id, rename_id, delete_id) =
            (id.clone(), id.clone(), id.clone(), id.clone());
        h_flex()
            .id(("chat", index))
            .gap_1()
            .pl_2()
            .pr_1()
            .h(px(30.))
            .items_center()
            .rounded_md()
            .text_sm()
            .cursor_pointer()
            .border_l_2()
            .border_color(gpui::transparent_black())
            .when(active, |this| {
                this.bg(theme.list_active)
                    .border_color(theme.list_active_border)
            })
            .when(!active, |this| this.hover(|style| style.bg(theme.muted)))
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                if *hovered {
                    this.hovered_chat = Some(hover_id.clone());
                } else if this.hovered_chat.as_deref() == Some(hover_id.as_str()) {
                    this.hovered_chat = None;
                }
                cx.notify();
            }))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.open_conversation(open_id.clone(), cx)
            }))
            .child(div().flex_1().min_w_0().truncate().child(chat.title.clone()))
            .when(hovered, |this| {
                this.child(
                    Button::new(("rename", index))
                        .ghost()
                        .xsmall()
                        .label("Rename")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.start_rename(rename_id.clone(), window, cx);
                        })),
                )
                .child(
                    Button::new(("delete", index))
                        .ghost()
                        .xsmall()
                        .label("Delete")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.renaming = None;
                            this.confirm_delete = Some(delete_id.clone());
                            cx.notify();
                        })),
                )
            })
            .into_any_element()
    }

    /// The floating window's slim header: connection dot, title, Hide and Expand.
    fn render_compact_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let color = match (self.connection, self.challenge) {
            (_, true) => theme.warning,
            (Connection::Ready, _) => theme.success,
            (Connection::SignInNeeded, _) => theme.warning,
            (Connection::Starting, _) => theme.muted_foreground,
        };
        h_flex()
            .w_full()
            .flex_none()
            .items_center()
            .gap_2()
            .px_4()
            .py_2()
            .border_b_1()
            .border_color(theme.border)
            .child(div().size(px(8.)).rounded_full().bg(color))
            .child(
                div()
                    .flex_1()
                    .text_sm()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child("Copilot"),
            )
            .child(
                Button::new("compact-hide")
                    .ghost()
                    .xsmall()
                    .label("Hide")
                    .tooltip(if crate::settings::global_shortcut() {
                        "Hide to the tray (Alt+Space brings it back)"
                    } else {
                        "Hide to the tray (click the tray icon to bring it back)"
                    })
                    .on_click(cx.listener(|this, _, window, cx| this.hide_to_tray(window, cx))),
            )
            .child(
                Button::new("compact-expand")
                    .ghost()
                    .xsmall()
                    .label("Expand")
                    .tooltip("Switch to the full window")
                    .on_click(cx.listener(|this, _, window, cx| this.expand_to_full(window, cx))),
            )
    }

    /// Shown in place of the sidebar when it is hidden: a button to bring it back.
    fn render_sidebar_closed_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        h_flex()
            .w_full()
            .flex_none()
            .items_center()
            .gap_2()
            .px_3()
            .py_2()
            .border_b_1()
            .border_color(theme.border)
            .child(
                Button::new("show-sidebar")
                    .ghost()
                    .small()
                    .icon(Icon::empty().path(crate::assets::PANEL_LEFT_ICON))
                    .tooltip("Show the sidebar")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.sidebar_open = true;
                        cx.notify();
                    })),
            )
            .child(div().text_sm().font_weight(gpui::FontWeight::SEMIBOLD).child("Copilot"))
            .child(div().flex_1())
            .child(
                Button::new("to-floating-bar")
                    .ghost()
                    .xsmall()
                    .label("Float")
                    .tooltip("Switch to the small floating window")
                    .on_click(cx.listener(|this, _, window, cx| this.collapse_to_floating(window, cx))),
            )
            .child(self.render_settings_menu(cx))
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let (status, color) = match (self.connection, self.challenge) {
            (_, true) => ("Verification needed", theme.warning),
            (Connection::Ready, _) => ("Connected", theme.success),
            (Connection::SignInNeeded, _) => ("Signing in…", theme.warning),
            (Connection::Starting, _) => ("Starting…", theme.muted_foreground),
        };

        let now = now_millis();
        let mut last_group = "";
        let mut rows = Vec::new();
        for (index, chat) in self.history.iter().enumerate() {
            let group = day_group(chat.updated, now);
            if group != last_group {
                last_group = group;
                rows.push(
                    div()
                        .pt_3()
                        .pb_1()
                        .px_2()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(group)
                        .into_any_element(),
                );
            }
            rows.push(self.render_history_row(index, chat, cx));
        }

        let history = div()
            .relative()
            .flex_1()
            .min_h_0()
            .child(
                div()
                    .id("history")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.history_scroll)
                    .child(v_flex().pr_2().children(rows).when(self.history.is_empty(), |this| {
                        this.child(
                            div()
                                .p_2()
                                .text_sm()
                                .text_color(theme.muted_foreground)
                                .child("Your conversations will appear here."),
                        )
                    })),
            )
            .vertical_scrollbar(&self.history_scroll);

        let api_status = match &self.api_server {
            Some(server) => server.status(),
            None => "API off".to_string(),
        };
        let api_line: SharedString = if self.api_tabs_status.is_empty() {
            api_status.into()
        } else {
            format!("{api_status}\n{}", self.api_tabs_status).into()
        };

        v_flex()
            .w(px(260.))
            .h_full()
            .p_3()
            .gap_2()
            .bg(theme.sidebar)
            .text_color(theme.sidebar_foreground)
            .border_r_1()
            .border_color(theme.sidebar_border)
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(div().size(px(10.)).rounded_full().bg(theme.primary))
                    .child(
                        div()
                            .flex_1()
                            .text_lg()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child("Copilot"),
                    )
                    .child(
                        Button::new("to-floating")
                            .ghost()
                            .xsmall()
                            .label("Float")
                            .tooltip(if crate::settings::global_shortcut() {
                                "Switch to the small floating window (Alt+Space)"
                            } else {
                                "Switch to the small floating window"
                            })
                            .on_click(cx.listener(|this, _, window, cx| this.collapse_to_floating(window, cx))),
                    )
                    .child(
                        Button::new("hide-sidebar")
                            .ghost()
                            .small()
                            .icon(Icon::empty().path(crate::assets::PANEL_LEFT_ICON))
                            .tooltip("Hide the sidebar")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.sidebar_open = false;
                                cx.notify();
                            })),
                    )
                    .child(self.render_settings_menu(cx)),
            )
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(div().size(px(8.)).rounded_full().bg(color))
                    .child(status),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(api_line),
            )
            .children(self.api_tabs.iter().map(|tab| self.render_api_tab(tab, cx)))
            .child(
                Button::new("new-chat")
                    .primary()
                    .label("New chat")
                    .on_click(cx.listener(|this, _, _, cx| this.new_chat(cx))),
            )
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .pt_2()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.muted_foreground)
                            .child("HISTORY"),
                    )
                    .child(
                        Button::new("refresh-history")
                            .ghost()
                            .xsmall()
                            .label("Refresh")
                            .on_click(cx.listener(|this, _, _, _| this.page.refresh_history())),
                    ),
            )
            .child(history)
    }

    /// One API tab in the sidebar: what it is doing, and a button to look at its page.
    fn render_api_tab(&self, tab: &TabSummary, cx: &mut Context<Self>) -> gpui::AnyElement {
        let theme = cx.theme();
        let name = match &tab.session {
            Some(session) => format!("Tab {} · {session}", tab.key),
            None => format!("Tab {}", tab.key),
        };
        let conversation = tab.conversation.as_ref().map(|id| {
            self.history
                .iter()
                .find(|h| &h.id == id)
                .map(|h| h.title.clone())
                .unwrap_or_else(|| "new conversation".into())
        });
        let detail = match conversation {
            Some(title) => format!("{} · {title}", tab.state),
            None => tab.state.clone(),
        };
        let (key, shown) = (tab.key, tab.shown);
        h_flex()
            .gap_2()
            .items_center()
            .pl_2()
            .border_l_2()
            .border_color(if shown { theme.primary } else { theme.sidebar_border })
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(div().text_xs().truncate().child(name))
                    .child(
                        div()
                            .text_xs()
                            .truncate()
                            .text_color(theme.muted_foreground)
                            .child(detail),
                    ),
            )
            .child(
                Button::new(("api-tab", key))
                    .ghost()
                    .xsmall()
                    .label(if shown { "Hide" } else { "Show" })
                    .tooltip("Show this API tab's copilot.com page")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(control) = &this.api_control {
                            let _ = control.send(Control::Show { key, shown: !shown });
                        }
                        cx.notify();
                    })),
            )
            .into_any_element()
    }

    fn render_message(&self, index: usize, message: &Message, cx: &mut Context<Self>) -> impl IntoElement {
        let body = self.render_message_body(message, cx).into_any_element();
        if message.role == Role::Notice {
            return body;
        }
        // Actions show once a reply has finished streaming.
        let finished = !(self.streaming && self.pending_reply == Some(index));
        let user = message.role == Role::User;
        v_flex()
            .w_full()
            .gap_1()
            .when(user, |this| this.items_end())
            .child(body)
            .children(self.render_tool_runs(message.id, cx))
            .when(!message.images.is_empty(), |this| this.child(self.render_images(message, cx)))
            .when(finished, |this| this.child(self.render_message_actions(index, message, cx)))
            .into_any_element()
    }

    fn render_message_body(&self, message: &Message, cx: &mut Context<Self>) -> impl IntoElement {
        // A reply is Markdown with pictures where the page had them.
        // Code blocks are drawn on their own, with Copy and line numbers.
        let segments: Vec<gpui::AnyElement> = if message.role == Role::Assistant {
            let mut out = Vec::new();
            let mut n = 0;
            let text = message.tool_text.as_ref().unwrap_or(&message.text);
            for segment in webview::split_image_markers(text) {
                match segment {
                    webview::Segment::Text(text) => {
                        for part in code::split_code_blocks(text) {
                            n += 1;
                            out.push(match part {
                                code::Part::Markdown(markdown) => TextView::markdown(
                                    ("msg", message.id as usize * 64 + n),
                                    SharedString::from(markdown.to_string()),
                                )
                                .selectable(true)
                                .into_any_element(),
                                code::Part::Code { lang, code } => {
                                    self.render_code_block(message.id, n, lang, code, cx)
                                }
                            });
                        }
                    }
                    webview::Segment::Image(key) => {
                        n += 1;
                        out.extend(self.render_image_by_key(message, key, cx));
                    }
                }
            }
            out
        } else {
            Vec::new()
        };
        let theme = cx.theme();
        // A user bubble can be 560 px wide in the full window, but in the narrow
        // floating window it has to stay a share of the width or it overflows left.
        let user_max_width: gpui::Length = if self.compact {
            gpui::relative(0.85).into()
        } else {
            px(560.).into()
        };
        match message.role {
            Role::User => h_flex().w_full().justify_end().child(
                v_flex()
                    .max_w(user_max_width)
                    .gap_1()
                    .items_end()
                    .children(message.files.iter().map(|name| {
                        div()
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .border_1()
                            .border_color(theme.border)
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(format!("Attached: {name}"))
                    }))
                    .when(!message.text.is_empty(), |this| {
                        this.child(
                            div()
                                .px_3()
                                .py_2()
                                .rounded_lg()
                                .bg(theme.secondary)
                                .text_color(theme.secondary_foreground)
                                .border_r_2()
                                .border_color(theme.primary)
                                .child(Self::shown_user_text(&message.text)),
                        )
                    }),
            ),
            Role::Assistant => h_flex().w_full().child(
                v_flex().w_full().max_w(px(760.)).gap_3().children(segments),
            ),
            Role::Notice => h_flex().w_full().justify_center().child(
                div()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(message.text.clone()),
            ),
        }
    }

    fn render_attachment_chips(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        h_flex()
            .flex_wrap()
            .gap_2()
            .children(self.attachments.iter().enumerate().map(|(index, attachment)| {
                h_flex()
                    .gap_1()
                    .items_center()
                    .pl_2()
                    .rounded_md()
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.muted)
                    .text_xs()
                    .child(format!("{} ({})", attachment.name, human_size(attachment.size)))
                    .child(
                        Button::new(("remove-attachment", index))
                            .ghost()
                            .xsmall()
                            .label("×")
                            .tooltip("Remove")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if index < this.attachments.len() {
                                    this.attachments.remove(index);
                                }
                                cx.notify();
                            })),
                    )
            }))
    }
}

impl Render for ChatView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let messages: Vec<_> = self
            .messages
            .iter()
            .enumerate()
            .map(|(index, message)| self.render_message(index, message, cx).into_any_element())
            .collect();
        let suggestions = (!self.streaming && !self.suggestions.is_empty())
            .then(|| self.render_suggestions(cx).into_any_element());

        let transcript = div()
            .id("transcript")
            .size_full()
            // Both axes: text wraps to the window, but anything wider than it
            // (long code lines, big tables) scrolls sideways instead of being cut off.
            .overflow_scroll()
            .track_scroll(&self.scroll)
            .child(
                v_flex()
                    .w_full()
                    .p_6()
                    // Leave room so the vertical scrollbar never covers text.
                    .pr_8()
                    .when(self.compact, |this| this.p_4().pr_6())
                    .gap_4()
                    .when(messages.is_empty() && self.progress.is_none(), |this| {
                        this.size_full().items_center().justify_center().child(
                            div()
                                .text_2xl()
                                .text_color(theme.muted_foreground)
                                .child("Hi, what can I help you with?"),
                        )
                    })
                    .children(messages)
                    .children(suggestions)
                    .when_some(self.progress.clone(), |this, progress| {
                        this.child(
                            div()
                                .text_sm()
                                .italic()
                                .text_color(theme.muted_foreground)
                                .child(progress),
                        )
                    }),
            );
        let transcript = div()
            .relative()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .child(transcript)
            .scrollbar(&self.scroll, ScrollbarAxis::Both);

        let composer = v_flex()
            .p_4()
            .when(self.compact, |this| this.p_3())
            .gap_2()
            .border_t_1()
            .border_color(theme.border)
            .when(!self.attachments.is_empty(), |this| {
                this.child(self.render_attachment_chips(cx))
            })
            .child(
                h_flex()
                    .gap_2()
                    .items_end()
                    .child(
                        Button::new("attach")
                            .ghost()
                            // Smaller only in the floating window, to match its tight row.
                            .when(self.compact, |button| button.xsmall())
                            .label("Attach")
                            .tooltip("Attach files (or drop them on the window)")
                            .disabled(self.streaming)
                            .on_click(cx.listener(|this, _, _, cx| this.pick_attachments(cx))),
                    )
                    // The floating window is too narrow for the mode and tools pickers.
                    .when(!self.compact, |this| {
                        this.child(self.render_mode_picker(cx))
                            .child(self.render_tools_toggle(cx))
                    })
                    .child(div().flex_1().min_w_0().child(Textarea::new(&self.composer)))
                    .child(self.render_send_or_stop(cx)),
            );

        h_flex()
            .id("chat-root")
            .size_full()
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" && this.streaming {
                    this.stop(cx);
                }
            }))
            .bg(theme.background)
            .text_color(theme.foreground)
            .drag_over::<ExternalPaths>(move |style, _, _, _| {
                style.bg(theme.drop_target)
            })
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                this.add_attachments(paths.paths().to_vec(), cx)
            }))
            // The floating window never shows the sidebar; the full window does
            // unless it has been hidden.
            .when(!self.compact && self.sidebar_open, |this| this.child(self.render_sidebar(cx)))
            // min_w_0 stops wide content from stretching the column past the window,
            // which used to push the transcript's scrollbar off-screen.
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .overflow_hidden()
                    .when(self.compact, |this| this.child(self.render_compact_bar(cx)))
                    .when(!self.compact && !self.sidebar_open, |this| {
                        this.child(self.render_sidebar_closed_bar(cx))
                    })
                    .when(self.settings_open, |this| this.child(self.render_settings_page(cx)))
                    .when(self.usage_open && !self.settings_open, |this| {
                        this.child(self.render_usage_page(cx))
                    })
                    .when(!self.settings_open && !self.usage_open, |this| {
                        this.child(transcript).child(composer)
                    })
                    .when(!self.compact, |this| this.child(self.render_status_bar(cx))),
            )
    }
}

fn now_millis() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as f64)
        .unwrap_or(0.0)
}

/// Bucket a timestamp for the history list headings.
fn day_group(updated_ms: f64, now_ms: f64) -> &'static str {
    const DAY: f64 = 86_400_000.0;
    let age_days = ((now_ms - updated_ms) / DAY).floor();
    match age_days {
        d if d < 1.0 => "Today",
        d if d < 2.0 => "Yesterday",
        d if d < 7.0 => "Previous 7 days",
        d if d < 30.0 => "Previous 30 days",
        _ => "Older",
    }
}

/// Fold a filtered refresh into the full list: update or add each conversation,
/// keeping the newest first.
fn merge_history(history: &mut Vec<HistoryItem>, updates: Vec<HistoryItem>) {
    for item in updates {
        match history.iter_mut().find(|h| h.id == item.id) {
            Some(existing) => *existing = item,
            None => history.push(item),
        }
    }
    history.sort_by(|a, b| b.updated.total_cmp(&a.updated));
}

#[cfg(test)]
mod tests {
    use super::{day_group, merge_history};
    use webview::HistoryItem;

    fn item(id: &str, title: &str, updated: f64) -> HistoryItem {
        HistoryItem { id: id.into(), title: title.into(), updated }
    }

    #[test]
    fn partial_history_merges() {
        let mut history = vec![item("a", "A", 3.0), item("b", "B", 2.0), item("c", "C", 1.0)];
        merge_history(&mut history, vec![item("c", "C renamed", 4.0), item("d", "D", 0.5)]);
        let ids: Vec<_> = history.iter().map(|h| h.id.as_str()).collect();
        assert_eq!(ids, ["c", "a", "b", "d"]);
        assert_eq!(history[0].title, "C renamed");
    }

    #[test]
    fn groups_by_age() {
        let now = 1_000.0 * 86_400_000.0;
        assert_eq!(day_group(now - 3_600_000.0, now), "Today");
        assert_eq!(day_group(now - 1.5 * 86_400_000.0, now), "Yesterday");
        assert_eq!(day_group(now - 5.0 * 86_400_000.0, now), "Previous 7 days");
        assert_eq!(day_group(now - 20.0 * 86_400_000.0, now), "Previous 30 days");
        assert_eq!(day_group(now - 90.0 * 86_400_000.0, now), "Older");
    }
}
