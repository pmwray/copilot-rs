//! Runs API requests in hidden copilot.com tabs, one tab per API session.
//!
//! * A request with a session key (`X-Session-Id`) always goes to that session's tab.
//!   Without one, the program that sent it is the session: each program, and
//!   each VS Code window, gets its own tab. Within a tab, a request that carries
//!   on one of the tab's earlier conversations reopens it.
//! * A request naming a conversation goes to the tab already on it, or opens it.
//! * Otherwise a request whose history repeats what a tab last exchanged
//!   continues that tab's chat (spacing differences are ignored).
//! * Anything else takes over an idle tab that no session owns, starting a new
//!   chat there; a new tab opens only when every tab is busy.
//!
//! Each tab runs one request at a time; different tabs run in parallel. Tabs
//! close after sitting idle, and at most `max_tabs` are open at once.
//!
//! If the web session has expired (the send fails, the turn errors before any
//! text, or the page drops to signed-out), the tab is reloaded so copilot.com
//! signs in again silently, and the request is retried once.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use api::{
    ApiCall, ApiError, ApiJob, Client, ConversationDetail, ConversationOp, JobEvent, Reply, Role, Turn,
    compose_prompt,
};
use protocol::{ChatEvent, TurnAssembler};
use webview::{Host, PageEvent, Tab};

/// Messages for the window (the main tab owns the conversation list).
pub enum MainOp {
    /// List, rename or delete; never `Get`.
    Conversation(ConversationOp),
    /// A conversation changed; refresh the sidebar.
    RefreshHistory,
    /// Short status line for the sidebar.
    Status(String),
    /// What each API tab is doing, for the sidebar's tab list.
    Tabs(Vec<TabSummary>),
    /// An API tab read Copilot's usage allowances (the account's, shared by all tabs).
    Usage(serde_json::Value),
}

/// One API tab, as the sidebar shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct TabSummary {
    pub key: u64,
    pub session: Option<String>,
    pub state: String,
    pub conversation: Option<String>,
    /// The user asked to see this tab's page.
    pub shown: bool,
}

/// Requests from the window to the tab manager.
pub enum Control {
    /// Show or hide an API tab's copilot.com page.
    Show { key: u64, shown: bool },
}

pub struct Settings {
    pub max_tabs: usize,
    pub idle_close: Duration,
}

impl Settings {
    pub fn from_env() -> Self {
        let number = |name: &str, default: u64| {
            std::env::var(name)
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(default)
        };
        Self {
            max_tabs: number("COPILOT_API_TABS", 4).max(1) as usize,
            idle_close: Duration::from_secs(60 * number("COPILOT_API_IDLE_MINUTES", 10)),
        }
    }
}

/// How many earlier conversations a tab remembers for follow-ups.
const RECENT_CONVERSATIONS: usize = 8;
const READY_TIMEOUT: Duration = Duration::from_secs(90);
const OPEN_TIMEOUT: Duration = Duration::from_secs(45);
/// Longest wait for the first text after pressing Send.
const FIRST_TEXT_TIMEOUT: Duration = Duration::from_secs(150);
const TURN_TIMEOUT: Duration = Duration::from_secs(600);

pub fn spawn(
    host: Host,
    calls: flume::Receiver<ApiCall>,
    main: flume::Sender<MainOp>,
) -> flume::Sender<Control> {
    let settings = Settings::from_env();
    let (control_tx, control) = flume::unbounded();
    std::thread::Builder::new()
        .name("api-tabs".into())
        .spawn(move || Manager::new(host, main, settings).run(calls, control))
        .expect("spawning api-tabs thread");
    control_tx
}

// ---- Tab state ---------------------------------------------------------------------

enum Task {
    Chat { job: ApiJob, retried: bool },
    Read { id: String, reply: Reply<ConversationDetail> },
}

impl Task {
    fn fail(self, message: &str) {
        match self {
            Task::Chat { job, .. } => {
                let _ = job.events.send(JobEvent::Error(message.to_string()));
            }
            Task::Read { reply, .. } => {
                let _ = reply.send(Err(ApiError::unavailable(message)));
            }
        }
    }
}

/// What the API last exchanged in a tab's conversation, to recognise follow-ups.
#[derive(Clone, PartialEq, Debug)]
struct Known {
    /// The Copilot conversation it happened in, once known.
    conversation: Option<String>,
    system: Option<String>,
    transcript: Vec<Turn>,
}

impl Known {
    /// Whether a request's history repeats this exchange. Spacing is ignored:
    /// clients trim or re-wrap the replies they send back.
    fn continued_by(&self, system: Option<&str>, history: &[Turn]) -> bool {
        let same = |a: &str, b: &str| a.split_whitespace().eq(b.split_whitespace());
        same(self.system.as_deref().unwrap_or(""), system.unwrap_or(""))
            && self.transcript.len() == history.len()
            && self
                .transcript
                .iter()
                .zip(history)
                .all(|(a, b)| a.role == b.role && same(&a.text, &b.text))
    }
}

struct Streaming {
    job: ApiJob,
    retried: bool,
    /// The job continued the tab's conversation (rather than starting one).
    continued: bool,
    sent: HashMap<String, String>,
    order: Vec<String>,
    since: Instant,
    last_text: Option<Instant>,
    /// The page request id, the prompt and files as sent (kept for splitting).
    request: u64,
    prompt: String,
    attachments: Vec<webview::Attachment>,
    /// Documents too long for one message go in parts; these are still to send.
    /// While any are left, Copilot's replies are only acknowledgements and are
    /// not passed on.
    parts: std::collections::VecDeque<String>,
    parts_total: usize,
    /// Files that aren't text (images) go with the last part.
    last_part_files: Vec<webview::Attachment>,
    /// Copilot refused to call a tool and has been asked once more.
    nudged: bool,
}

impl Streaming {
    fn answer(&self) -> String {
        self.order
            .iter()
            .filter_map(|id| self.sent.get(id))
            .cloned()
            .collect::<Vec<_>>()
            .join("\n\n")
    }
}

enum State {
    Idle,
    Opening { id: String, task: Task, since: Instant },
    Streaming(Box<Streaming>),
    /// Reloaded to refresh an expired session; `task` resumes once ready.
    Reloading { task: Task, since: Instant },
}

struct ApiTab {
    key: u64,
    tab: Tab,
    events: flume::Receiver<PageEvent>,
    session: Option<String>,
    /// The program whose requests this tab serves, when the session is its.
    client: Option<Client>,
    ready: bool,
    challenge: bool,
    /// The page window is on screen.
    visible: bool,
    /// The tab itself needs its window shown (sign-in, verification).
    needs_window: bool,
    /// The user asked to see the page.
    pinned: bool,
    conversation: Option<String>,
    known: Option<Known>,
    /// Earlier conversations of this tab, newest first, so a client switching
    /// back to one (another chat thread, after a title request) carries on in it.
    recent: VecDeque<Known>,
    queue: VecDeque<Task>,
    state: State,
    assembler: TurnAssembler,
    /// The chat hub gave text for the current turn (so a reply read from the
    /// M365 page is ignored).
    hub_text: bool,
    created: Instant,
    last_used: Instant,
}

impl ApiTab {
    fn busy(&self) -> bool {
        !matches!(self.state, State::Idle) || !self.queue.is_empty()
    }

    /// Whether another request may take this tab over: no session owns it, or
    /// the program that owned it has exited.
    fn free(&self) -> bool {
        match (&self.session, &self.client) {
            (None, _) => true,
            (Some(_), Some(client)) => !api::client::is_running(client.pid),
            (Some(_), None) => false,
        }
    }

    /// Move the current conversation to `recent` before the tab leaves it.
    fn set_aside(&mut self) {
        let Some(known) = self.known.take() else {
            return;
        };
        if known.conversation.is_none() {
            return;
        }
        self.recent.retain(|k| k.conversation != known.conversation);
        self.recent.push_front(known);
        self.recent.truncate(RECENT_CONVERSATIONS);
    }

    /// An earlier conversation of this tab that a request's history carries on.
    fn recent_conversation(&self, system: Option<&str>, history: &[Turn]) -> Option<String> {
        if history.is_empty() {
            return None;
        }
        self.recent
            .iter()
            .find(|k| k.continued_by(system, history))
            .and_then(|k| k.conversation.clone())
    }

    fn show(&mut self, visible: bool) {
        self.needs_window = visible;
        self.apply_visibility();
    }

    fn apply_visibility(&mut self) {
        let visible = self.pinned || self.needs_window;
        if self.visible != visible {
            self.visible = visible;
            self.tab.set_visible(visible);
        }
    }

    fn summary(&self) -> TabSummary {
        let state = match &self.state {
            _ if self.challenge => "verification needed".to_string(),
            State::Idle if !self.ready => "signing in".to_string(),
            State::Idle if !self.queue.is_empty() => format!("{} queued", self.queue.len()),
            State::Idle => "idle".to_string(),
            State::Opening { .. } => "opening conversation".to_string(),
            State::Streaming(s) if s.last_text.is_some() => "answering".to_string(),
            State::Streaming(_) => "waiting for Copilot".to_string(),
            State::Reloading { .. } => "refreshing session".to_string(),
        };
        TabSummary {
            key: self.key,
            session: self.session.clone(),
            state,
            conversation: self.conversation.clone(),
            shown: self.pinned,
        }
    }
}

// ---- Choosing a tab -------------------------------------------------------------------

/// What a request asks for, for [`choose`].
struct Wants<'a> {
    session: Option<&'a str>,
    conversation: Option<&'a str>,
    system: Option<&'a str>,
    history: &'a [Turn],
}

#[derive(Debug, PartialEq)]
enum Choice {
    Existing(usize),
    New,
    /// At the tab limit: take over this idle tab.
    Reuse(usize),
    Wait,
}

/// Facts about a tab that [`choose`] needs (kept separate for testing).
struct TabView<'a> {
    session: Option<&'a str>,
    conversation: Option<&'a str>,
    known: Option<&'a Known>,
    busy: bool,
    /// Another request may take it over (see [`ApiTab::free`]).
    free: bool,
    last_used: Instant,
}

fn choose(tabs: &[TabView], wants: &Wants, max_tabs: usize) -> Choice {
    if let Some(session) = wants.session {
        if let Some(i) = tabs.iter().position(|t| t.session == Some(session)) {
            return Choice::Existing(i);
        }
    } else if let Some(conversation) = wants.conversation {
        let on_it = |t: &&TabView| t.conversation == Some(conversation) && t.session.is_none();
        if let Some(i) = tabs.iter().position(|t| on_it(&t) && !t.busy) {
            return Choice::Existing(i);
        }
        if let Some(i) = tabs.iter().position(|t| on_it(&t)) {
            return Choice::Existing(i);
        }
    } else if !wants.history.is_empty() {
        let matches = |t: &TabView| {
            t.session.is_none()
                && t.known.is_some_and(|k| k.continued_by(wants.system, wants.history))
        };
        if let Some(i) = tabs.iter().position(matches) {
            return Choice::Existing(i);
        }
    }
    // Take over an idle tab that nobody owns (or whose program has exited) rather
    // than opening another: one with nothing to continue first, then the least
    // recently used.
    let idle = |t: &&TabView| !t.busy && t.free;
    if let Some((i, _)) = tabs
        .iter()
        .enumerate()
        .filter(|(_, t)| idle(t))
        .min_by_key(|(_, t)| (t.known.is_some(), t.last_used))
    {
        return Choice::Reuse(i);
    }
    if tabs.len() < max_tabs {
        return Choice::New;
    }
    // At the limit: take over the least recently used idle tab, even a session's.
    tabs.iter()
        .enumerate()
        .filter(|(_, t)| !t.busy)
        .min_by_key(|(_, t)| t.last_used)
        .map(|(i, _)| Choice::Reuse(i))
        .unwrap_or(Choice::Wait)
}

fn tab_title(session: Option<&str>) -> String {
    match session {
        Some(session) => format!("Copilot — API tab ({session})"),
        None => "Copilot — API tab".to_string(),
    }
}

// ---- Manager ---------------------------------------------------------------------------

struct Manager {
    host: Host,
    main: flume::Sender<MainOp>,
    settings: Settings,
    tabs: Vec<ApiTab>,
    /// Requests waiting for a free tab.
    waiting: VecDeque<Task>,
    next_request: u64,
    last_status: String,
    last_tabs: Vec<TabSummary>,
}

enum Msg {
    Control(Result<Control, flume::RecvError>),
    Call(Result<ApiCall, flume::RecvError>),
    Page(u64, Result<PageEvent, flume::RecvError>),
}

impl Manager {
    fn new(host: Host, main: flume::Sender<MainOp>, settings: Settings) -> Self {
        Self {
            host,
            main,
            settings,
            tabs: Vec::new(),
            waiting: VecDeque::new(),
            next_request: 1,
            last_status: String::new(),
            last_tabs: Vec::new(),
        }
    }

    fn run(mut self, calls: flume::Receiver<ApiCall>, control: flume::Receiver<Control>) {
        loop {
            let msg = {
                let mut selector = flume::Selector::new()
                    .recv(&calls, Msg::Call)
                    .recv(&control, Msg::Control);
                for tab in &self.tabs {
                    let key = tab.key;
                    selector = selector.recv(&tab.events, move |event| Msg::Page(key, event));
                }
                selector.wait_timeout(Duration::from_secs(1))
            };
            match msg {
                Ok(Msg::Call(Ok(call))) => self.on_call(call),
                Ok(Msg::Call(Err(_))) => break,
                Ok(Msg::Control(Ok(Control::Show { key, shown }))) => {
                    if let Some(tab) = self.tabs.iter_mut().find(|t| t.key == key) {
                        tab.pinned = shown;
                        tab.apply_visibility();
                    }
                }
                // The window is gone; keep serving the API until the app exits.
                Ok(Msg::Control(Err(_))) => std::thread::sleep(Duration::from_millis(200)),
                Ok(Msg::Page(key, Ok(event))) => self.on_page(key, event),
                Ok(Msg::Page(key, Err(_))) => self.drop_tab(key, "The Copilot tab closed"),
                Err(_) => {}
            }
            self.tick();
        }
        for tab in self.tabs.drain(..) {
            tab.tab.close();
        }
    }

    fn on_call(&mut self, call: ApiCall) {
        match call {
            ApiCall::Chat(job) => {
                log::info!(
                    "API request {} (session {:?}, conversation {:?})",
                    job.id,
                    job.session,
                    job.conversation_id
                );
                self.place(Task::Chat { job, retried: false });
            }
            ApiCall::Conversations(ConversationOp::Get { id, reply }) => {
                self.place(Task::Read { id, reply });
            }
            ApiCall::Conversations(op) => {
                if let ConversationOp::Delete { id, .. } = &op {
                    // Forget it in any tab that has it open.
                    for tab in &mut self.tabs {
                        if tab.conversation.as_deref() == Some(id.as_str()) {
                            tab.conversation = None;
                            tab.known = None;
                        }
                        tab.recent.retain(|k| k.conversation.as_deref() != Some(id.as_str()));
                    }
                }
                let _ = self.main.send(MainOp::Conversation(op));
            }
        }
    }

    /// Put a task on the right tab, opening one if needed.
    fn place(&mut self, task: Task) {
        // Without a session key, each program gets its own tab.
        let (session, client) = match &task {
            Task::Chat { job, .. } => match (&job.session, &job.client) {
                (Some(session), _) => (Some(session.clone()), None),
                (None, Some(client)) => (Some(client.key()), Some(client.clone())),
                (None, None) => (None, None),
            },
            Task::Read { .. } => (None, None),
        };
        let choice = {
            let wants = match &task {
                Task::Chat { job, .. } => Wants {
                    session: session.as_deref(),
                    conversation: job.conversation_id.as_deref(),
                    system: job.system.as_deref(),
                    history: &job.history,
                },
                Task::Read { id, .. } => Wants {
                    session: None,
                    conversation: Some(id),
                    system: None,
                    history: &[],
                },
            };
            let views: Vec<TabView> = self
                .tabs
                .iter()
                .map(|t| TabView {
                    session: t.session.as_deref(),
                    conversation: t.conversation.as_deref(),
                    known: t.known.as_ref(),
                    busy: t.busy(),
                    free: t.free(),
                    last_used: t.last_used,
                })
                .collect();
            choose(&views, &wants, self.settings.max_tabs)
        };
        let index = match choice {
            Choice::Existing(i) => i,
            Choice::Reuse(i) => {
                let tab = &mut self.tabs[i];
                log::info!("API tab {} reused for session {session:?}", tab.key);
                if tab.session != session {
                    // A different owner: forget what the last one talked about.
                    tab.recent.clear();
                    tab.tab.set_title(&tab_title(session.as_deref()));
                }
                tab.session = session;
                tab.client = client;
                tab.known = None;
                i
            }
            Choice::New => self.open_tab(session, client),
            Choice::Wait => {
                self.waiting.push_back(task);
                self.report_status();
                return;
            }
        };
        let tab = &mut self.tabs[index];
        tab.last_used = Instant::now();
        tab.queue.push_back(task);
        self.report_status();
    }

    fn open_tab(&mut self, session: Option<String>, client: Option<Client>) -> usize {
        let (tab, events) = self.host.open_tab(&tab_title(session.as_deref()), false);
        log::info!("API tab {} opened (session {session:?})", tab.id());
        let now = Instant::now();
        self.tabs.push(ApiTab {
            key: tab.id(),
            tab,
            events,
            session,
            client,
            recent: VecDeque::new(),
            ready: false,
            challenge: false,
            visible: false,
            needs_window: false,
            pinned: false,
            conversation: None,
            known: None,
            queue: VecDeque::new(),
            state: State::Idle,
            assembler: TurnAssembler::new(),
            hub_text: false,
            created: now,
            last_used: now,
        });
        self.tabs.len() - 1
    }

    fn drop_tab(&mut self, key: u64, reason: &str) {
        let Some(index) = self.tabs.iter().position(|t| t.key == key) else {
            return;
        };
        let mut tab = self.tabs.remove(index);
        tab.tab.close();
        match std::mem::replace(&mut tab.state, State::Idle) {
            State::Idle => {}
            State::Opening { task, .. } | State::Reloading { task, .. } => task.fail(reason),
            State::Streaming(s) => {
                let _ = s.job.events.send(JobEvent::Error(reason.to_string()));
            }
        }
        for task in tab.queue.drain(..) {
            task.fail(reason);
        }
        self.report_status();
    }

    fn report_status(&mut self) {
        let busy = self.tabs.iter().filter(|t| t.busy()).count();
        let status = match (self.tabs.len(), self.waiting.len()) {
            (0, _) => String::new(),
            (n, 0) => format!("{n} API tab{} ({busy} busy)", if n == 1 { "" } else { "s" }),
            (n, w) => format!("{n} API tabs ({busy} busy, {w} waiting)"),
        };
        if status != self.last_status {
            self.last_status = status.clone();
            let _ = self.main.send(MainOp::Status(status));
        }
        let tabs: Vec<TabSummary> = self.tabs.iter().map(ApiTab::summary).collect();
        if tabs != self.last_tabs {
            self.last_tabs = tabs.clone();
            let _ = self.main.send(MainOp::Tabs(tabs));
        }
    }

    // ---- Page events ---------------------------------------------------------------

    fn on_page(&mut self, key: u64, event: PageEvent) {
        let Some(index) = self.tabs.iter().position(|t| t.key == key) else {
            return;
        };
        let main = self.main.clone();
        let mut drop_reason = None;
        let tab = &mut self.tabs[index];
        match event {
            PageEvent::Ready { ready } => {
                tab.ready = ready;
                if ready && !tab.challenge {
                    tab.show(false);
                }
                resume_after_reload(tab);
                if !ready {
                    expire_if_streaming(tab, "Copilot's page lost its session");
                }
            }
            PageEvent::SignedOut { signed_out: true } => {
                expire_if_streaming(tab, "Copilot signed out");
            }
            PageEvent::AuthRequired { .. } => {
                // A real sign-in prompt (silent sign-in didn't work): let the user act.
                tab.show(true);
            }
            PageEvent::Challenge { visible } => {
                tab.challenge = visible;
                tab.show(visible || !tab.ready);
            }
            PageEvent::HubOpen {
                conversation_id: Some(id),
            }
            | PageEvent::Conversation {
                conversation_id: Some(id),
            } => {
                if tab.conversation.as_deref() != Some(id.as_str()) {
                    tab.conversation = Some(id.clone());
                }
                if let State::Streaming(s) = &tab.state {
                    let _ = s.job.events.send(JobEvent::Conversation(id));
                }
            }
            PageEvent::Usage { data } => {
                let _ = main.send(MainOp::Usage(data));
            }
            PageEvent::Frame { data } => {
                for chat_event in tab.assembler.feed(&data) {
                    match &chat_event {
                        ChatEvent::BotText { .. } => tab.hub_text = true,
                        // M365: a hub that ended the turn without text we
                        // understood leaves the answer to the page reading.
                        ChatEvent::TurnCompleted { .. } if webview::site() == webview::Site::M365 && !tab.hub_text => {
                            continue;
                        }
                        _ => {}
                    }
                    on_chat_event(tab, chat_event, &main);
                }
            }
            PageEvent::DomReply { text, done, error } => {
                // Page text can be rewritten as it renders, and only growing text
                // can be streamed, so the API gets the finished reply in one go.
                if let (false, false, State::Streaming(s)) = (done, text.is_empty(), &mut tab.state) {
                    // Copilot is answering: keep the "no reply yet" timeout away.
                    s.last_text.get_or_insert_with(Instant::now);
                }
                if done && !tab.hub_text && matches!(tab.state, State::Streaming(_)) {
                    if !text.is_empty() {
                        let message_id = "page-reply".to_string();
                        on_chat_event(tab, ChatEvent::BotText { message_id, text }, &main);
                    }
                    on_chat_event(tab, ChatEvent::TurnCompleted { error }, &main);
                }
            }
            PageEvent::SendResult { too_long: Some(true), limit, .. } => {
                start_parts(tab, limit.unwrap_or(128_000));
            }
            PageEvent::SendResult { ok: true, .. } => tab.hub_text = false,
            PageEvent::SendResult { ok: false, error, .. } => {
                if matches!(tab.state, State::Streaming(_)) {
                    fail_or_retry(tab, &error.unwrap_or_else(|| "Couldn't send".into()));
                }
            }
            PageEvent::Transcript {
                conversation_id,
                turns,
            } => {
                let opening = matches!(&tab.state, State::Opening { id, .. } if *id == conversation_id);
                if opening {
                    let State::Opening { task, .. } = std::mem::replace(&mut tab.state, State::Idle)
                    else {
                        unreachable!()
                    };
                    tab.conversation = Some(conversation_id.clone());
                    tab.known = None;
                    match task {
                        Task::Read { id, reply } => {
                            let result = if turns.is_empty() {
                                Err(ApiError::new(
                                    404,
                                    format!("Conversation {id} was not found or has no messages"),
                                ))
                            } else {
                                Ok(ConversationDetail {
                                    id,
                                    messages: turns
                                        .into_iter()
                                        .map(|t| Turn {
                                            role: if t.role == "user" {
                                                Role::User
                                            } else {
                                                Role::Assistant
                                            },
                                            text: webview::strip_image_markers(&t.text),
                                        })
                                        .collect(),
                                })
                            };
                            let _ = reply.send(result);
                        }
                        task @ Task::Chat { .. } => tab.queue.push_front(task),
                    }
                }
            }
            PageEvent::Fatal { error } => drop_reason = Some(format!("Copilot tab failed: {error}")),
            PageEvent::Log { message } | PageEvent::Notice { message } => {
                log::info!("API tab {key}: {message}")
            }
            PageEvent::WindowHidden => {
                // The user closed the page window.
                tab.visible = false;
                tab.pinned = false;
                tab.needs_window = false;
            }
            _ => {}
        }
        if let Some(reason) = drop_reason {
            self.drop_tab(key, &reason);
        }
    }

    // ---- Housekeeping ----------------------------------------------------------------

    fn tick(&mut self) {
        let now = Instant::now();
        let mut doomed = Vec::new();
        for tab in &mut self.tabs {
            // Timeouts.
            enum Timeout {
                None,
                Open,
                Reload,
                FirstText,
                Turn,
            }
            let timeout = match &tab.state {
                State::Opening { since, .. } if now - *since > OPEN_TIMEOUT => Timeout::Open,
                State::Reloading { since, .. } if now - *since > READY_TIMEOUT => Timeout::Reload,
                State::Streaming(s) if s.last_text.is_none() && now - s.since > FIRST_TEXT_TIMEOUT => {
                    Timeout::FirstText
                }
                State::Streaming(s) if now - s.since > TURN_TIMEOUT => Timeout::Turn,
                _ => Timeout::None,
            };
            match timeout {
                Timeout::None => {}
                Timeout::Open | Timeout::Reload => {
                    let message = if matches!(timeout, Timeout::Open) {
                        "Copilot didn't open the conversation in time"
                    } else {
                        "Copilot's session couldn't be refreshed; open the app and sign in"
                    };
                    match std::mem::replace(&mut tab.state, State::Idle) {
                        State::Opening { task, .. } | State::Reloading { task, .. } => {
                            task.fail(message)
                        }
                        other => tab.state = other,
                    }
                }
                Timeout::FirstText => fail_or_retry(tab, "Copilot didn't start answering"),
                Timeout::Turn => {
                    finish(tab, Some("Copilot took too long to answer".into()), &self.main)
                }
            }
            // A new tab that never gets ready: give up on its work.
            if !tab.ready && matches!(tab.state, State::Idle) && now - tab.created > READY_TIMEOUT {
                for task in tab.queue.drain(..) {
                    task.fail("Copilot isn't signed in; open the app and sign in");
                }
            }
            start_next(tab, &mut self.next_request);
            if !tab.busy() && now - tab.last_used > self.settings.idle_close {
                doomed.push(tab.key);
            }
        }
        for key in doomed {
            log::info!("API tab {key} closed after being idle");
            self.drop_tab(key, "idle");
        }
        // Waiting requests: try again now that tabs may be free.
        for _ in 0..self.waiting.len() {
            if let Some(task) = self.waiting.pop_front() {
                self.place(task);
            }
        }
        self.report_status();
    }
}

/// Start the tab's next task if it is free.
fn start_next(tab: &mut ApiTab, next_request: &mut u64) {
    if !matches!(tab.state, State::Idle) || !tab.ready || tab.challenge {
        return;
    }
    let Some(task) = tab.queue.pop_front() else {
        return;
    };
    tab.last_used = Instant::now();
    match task {
        Task::Read { id, reply } => {
            tab.tab.open_conversation(&id);
            tab.state = State::Opening {
                id: id.clone(),
                task: Task::Read { id, reply },
                since: Instant::now(),
            };
        }
        Task::Chat { mut job, retried } => {
            let carries_on = |tab: &ApiTab, job: &ApiJob| {
                !job.history.is_empty()
                    && tab.conversation.is_some()
                    && tab
                        .known
                        .as_ref()
                        .is_some_and(|k| k.continued_by(job.system.as_deref(), &job.history))
            };
            if job.conversation_id.is_none() && !carries_on(tab, &job) {
                // A conversation this tab had before (another of the client's chats)?
                if let Some(cid) = tab.recent_conversation(job.system.as_deref(), &job.history) {
                    log::info!(
                        "API request {} goes back to conversation {cid} in tab {}",
                        job.id,
                        tab.key
                    );
                    job.conversation_id = Some(cid);
                }
            }
            if let Some(cid) = job.conversation_id.clone() {
                if tab.conversation.as_deref() != Some(cid.as_str()) {
                    tab.set_aside();
                    tab.tab.open_conversation(&cid);
                    tab.state = State::Opening {
                        id: cid,
                        task: Task::Chat { job, retried },
                        since: Instant::now(),
                    };
                    return;
                }
            }
            let continues = job.conversation_id.is_some() || carries_on(tab, &job);
            log::info!(
                "API request {} in tab {}: {} earlier turns, {}",
                job.id,
                tab.key,
                job.history.len(),
                if continues { "continuing its chat" } else { "starting a new chat" }
            );
            let prompt = if continues {
                job.latest.clone()
            } else {
                compose_prompt(job.system.as_deref(), &job.history, &job.latest)
            };
            let mut attachments: Vec<webview::Attachment> = job
                .images
                .iter()
                .map(|image| webview::Attachment {
                    name: image.name.clone(),
                    mime: image.mime.clone(),
                    data: image.data.clone(),
                    text: None,
                })
                .collect();
            for file in &job.files {
                match crate::attachments::from_api(&file.name, &file.mime, &file.data) {
                    Ok(attachment) => {
                        log::info!(
                            "API request {}: document {} ({})",
                            job.id,
                            attachment.name,
                            match &attachment.text {
                                Some(text) => format!("{} characters as text", text.len()),
                                None => "upload only".to_string(),
                            }
                        );
                        attachments.push(attachment);
                    }
                    Err(error) => {
                        let _ = job.events.send(JobEvent::Error(format!("{error:#}")));
                        return;
                    }
                }
            }
            if !continues {
                tab.set_aside();
                tab.conversation = None;
            } else if let Some(cid) = &tab.conversation {
                let _ = job.events.send(JobEvent::Conversation(cid.clone()));
            }
            let request = *next_request;
            *next_request += 1;
            tab.assembler = TurnAssembler::new();
            let mode = webview::Mode::from_name(&job.model);
            log::info!("API request {} uses {} ({})", job.id, mode.label(), job.model);
            tab.tab.send_message(
                request,
                &prompt,
                &attachments,
                &webview::SendOptions {
                    new_chat: !continues,
                    files_as_text: false,
                    mode: Some(mode),
                    split_if_too_long: true,
                },
            );
            tab.state = State::Streaming(Box::new(Streaming {
                job,
                retried,
                continued: continues,
                sent: HashMap::new(),
                order: Vec::new(),
                since: Instant::now(),
                last_text: None,
                request,
                prompt,
                attachments,
                parts: Default::default(),
                parts_total: 0,
                last_part_files: Vec::new(),
                nudged: false,
            }));
        }
    }
}

fn on_chat_event(tab: &mut ApiTab, event: ChatEvent, main: &flume::Sender<MainOp>) {
    let State::Streaming(s) = &mut tab.state else {
        return;
    };
    // Replies to all but the last part only acknowledge it: don't pass them on.
    if !s.parts.is_empty() {
        match event {
            ChatEvent::BotText { .. } => s.last_text = Some(Instant::now()),
            ChatEvent::TurnCompleted { error: Some(error) } => {
                finish(tab, Some(format!("Copilot stopped while taking the document in parts: {error}")), main)
            }
            ChatEvent::TurnCompleted { error: None } => send_next_part(tab),
            _ => {}
        }
        return;
    }
    match event {
        ChatEvent::BotText { message_id, text } => {
            if !s.sent.contains_key(&message_id) {
                if !s.order.is_empty() {
                    let _ = s.job.events.send(JobEvent::Delta("\n\n".into()));
                }
                s.order.push(message_id.clone());
                s.sent.insert(message_id.clone(), String::new());
            }
            let sent = s.sent.get_mut(&message_id).expect("inserted above");
            // Copilot sends cumulative text; only extensions can be streamed.
            if let Some(delta) = text.strip_prefix(sent.as_str()) {
                if !delta.is_empty() {
                    let _ = s.job.events.send(JobEvent::Delta(delta.to_string()));
                    *sent = text;
                    s.last_text = Some(Instant::now());
                }
            }
        }
        ChatEvent::Progress { .. } | ChatEvent::Turns { .. } | ChatEvent::Suggestions(_) => {}
        ChatEvent::TurnCompleted { error } => match error {
            Some(error) if s.last_text.is_none() => fail_or_retry(tab, &error),
            None if wants_nudge(s) => nudge(tab),
            error => finish(tab, error, main),
        },
    }
}

/// Copilot answered a request with tools without calling one, saying it can't
/// (or a call was required), and hasn't been asked again yet.
fn wants_nudge(s: &Streaming) -> bool {
    !s.job.tools.is_empty()
        && !s.nudged
        && api::tools::needs_nudge(&api::tools::parse(&s.answer(), &s.job.tools), &s.job.tool_choice)
}

/// Ask Copilot again, making clear it only has to format the call for the
/// agent to run. Its refusal is dropped from the answer.
fn nudge(tab: &mut ApiTab) {
    let State::Streaming(s) = &mut tab.state else {
        return;
    };
    log::info!("API request {}: Copilot didn't call a tool; asking it to format the call", s.job.id);
    s.nudged = true;
    let _ = s.job.events.send(JobEvent::Reset);
    s.sent.clear();
    s.order.clear();
    s.since = Instant::now();
    tab.assembler = TurnAssembler::new();
    tab.tab.send_message(
        s.request,
        &api::tools::nudge(),
        &[],
        &webview::SendOptions {
            new_chat: false,
            files_as_text: false,
            mode: Some(webview::Mode::from_name(&s.job.model)),
            split_if_too_long: false,
        },
    );
}

/// The page found the documents too long for one message: split them and send
/// the parts one after another.
fn start_parts(tab: &mut ApiTab, limit: usize) {
    let State::Streaming(s) = &mut tab.state else {
        return;
    };
    let docs: Vec<(String, String)> = s
        .attachments
        .iter()
        .filter_map(|a| a.text.as_ref().map(|text| (a.name.clone(), text.clone())))
        .collect();
    s.last_part_files = s.attachments.iter().filter(|a| a.text.is_none()).cloned().collect();
    let parts = crate::documents::split_into_parts(&s.prompt, &docs, limit);
    log::info!(
        "API request {}: documents too long for one message; sending them in {} parts",
        s.job.id,
        parts.len()
    );
    s.parts_total = parts.len();
    s.parts = parts.into();
    send_next_part(tab);
}

fn send_next_part(tab: &mut ApiTab) {
    let State::Streaming(s) = &mut tab.state else {
        return;
    };
    let Some(part) = s.parts.pop_front() else {
        return;
    };
    let number = s.parts_total - s.parts.len();
    let files = if s.parts.is_empty() { std::mem::take(&mut s.last_part_files) } else { Vec::new() };
    log::info!("API request {}: part {number} of {} ({} characters)", s.job.id, s.parts_total, part.len());
    tab.assembler = TurnAssembler::new();
    s.since = Instant::now();
    tab.tab.send_message(
        s.request,
        &part,
        &files,
        &webview::SendOptions {
            new_chat: number == 1 && !s.continued,
            files_as_text: false,
            mode: Some(webview::Mode::from_name(&s.job.model)),
            split_if_too_long: false,
        },
    );
}

/// The page lost its session mid-request.
fn expire_if_streaming(tab: &mut ApiTab, reason: &str) {
    if matches!(tab.state, State::Streaming(_)) {
        fail_or_retry(tab, reason);
    }
}

/// Before any text has been streamed, a failure is usually an expired web
/// session: reload the page (copilot.com signs in again silently) and retry once.
fn fail_or_retry(tab: &mut ApiTab, reason: &str) {
    let State::Streaming(s) = std::mem::replace(&mut tab.state, State::Idle) else {
        return;
    };
    let s = *s;
    if s.retried || s.last_text.is_some() {
        log::warn!("API request {} failed: {reason}", s.job.id);
        let _ = s.job.events.send(JobEvent::Error(reason.to_string()));
        tab.known = None;
        return;
    }
    log::info!(
        "API request {} failed before answering ({reason}); refreshing the tab and retrying",
        s.job.id
    );
    let mut job = s.job;
    // After the reload the page is on the home screen: reopen the conversation
    // the request was continuing, so the retry keeps its context.
    if s.continued && job.conversation_id.is_none() {
        job.conversation_id = tab.conversation.clone();
    }
    tab.conversation = None;
    tab.ready = false;
    tab.tab.reload();
    tab.state = State::Reloading {
        task: Task::Chat { job, retried: true },
        since: Instant::now(),
    };
}

fn finish(tab: &mut ApiTab, error: Option<String>, main: &flume::Sender<MainOp>) {
    let State::Streaming(s) = std::mem::replace(&mut tab.state, State::Idle) else {
        return;
    };
    match error {
        Some(message) => {
            let _ = s.job.events.send(JobEvent::Error(message));
            tab.known = None;
        }
        None => {
            let _ = s.job.events.send(JobEvent::Done);
            let mut answer = s.answer();
            let job = s.job;
            if !job.tools.is_empty() {
                // As the client will send it back: its text, then its calls.
                let parsed = api::tools::parse(&answer, &job.tools);
                answer = api::tools::render_assistant(&parsed.text, &parsed.calls);
            }
            let mut transcript = job.history;
            transcript.push(Turn {
                role: Role::User,
                text: job.latest,
            });
            transcript.push(Turn {
                role: Role::Assistant,
                text: answer,
            });
            tab.known = Some(Known {
                conversation: tab.conversation.clone(),
                system: job.system,
                transcript,
            });
        }
    }
    tab.last_used = Instant::now();
    let _ = main.send(MainOp::RefreshHistory);
}

/// Resume a task held during a reload once the page is ready again.
fn resume_after_reload(tab: &mut ApiTab) {
    if tab.ready {
        if let State::Reloading { .. } = tab.state {
            let State::Reloading { task, .. } = std::mem::replace(&mut tab.state, State::Idle) else {
                unreachable!()
            };
            tab.queue.push_front(task);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turn(role: Role, text: &str) -> Turn {
        Turn {
            role,
            text: text.into(),
        }
    }

    fn view<'a>(
        session: Option<&'a str>,
        conversation: Option<&'a str>,
        known: Option<&'a Known>,
        busy: bool,
    ) -> TabView<'a> {
        TabView {
            session,
            conversation,
            known,
            busy,
            free: session.is_none(),
            last_used: Instant::now(),
        }
    }

    fn wants<'a>(
        session: Option<&'a str>,
        conversation: Option<&'a str>,
        history: &'a [Turn],
    ) -> Wants<'a> {
        Wants {
            session,
            conversation,
            system: None,
            history,
        }
    }

    #[test]
    fn sessions_get_their_own_tab() {
        let tabs = [view(Some("a"), None, None, true), view(Some("b"), None, None, false)];
        assert_eq!(choose(&tabs, &wants(Some("b"), None, &[]), 3), Choice::Existing(1));
        assert_eq!(choose(&tabs, &wants(Some("c"), None, &[]), 3), Choice::New);
        // Busy tabs aren't taken over even at the limit.
        let busy = [view(Some("a"), None, None, true)];
        assert_eq!(choose(&busy, &wants(Some("c"), None, &[]), 1), Choice::Wait);
    }

    #[test]
    fn follow_ups_continue_in_the_same_tab() {
        let history = vec![turn(Role::User, "hi"), turn(Role::Assistant, "Hello!")];
        let known = Known {
            conversation: None,
            system: None,
            transcript: history.clone(),
        };
        let tabs = [view(None, Some("c0"), None, false), view(None, Some("c1"), Some(&known), true)];
        assert_eq!(choose(&tabs, &wants(None, None, &history), 3), Choice::Existing(1));
        // A brand-new conversation takes over the idle tab instead of opening one.
        assert_eq!(choose(&tabs, &wants(None, None, &[]), 3), Choice::Reuse(0));
        // A new tab opens only when every tab is busy.
        let busy = [view(None, Some("c1"), Some(&known), true)];
        assert_eq!(choose(&busy, &wants(None, None, &[]), 3), Choice::New);
    }

    #[test]
    fn follow_ups_match_despite_spacing() {
        let known = Known {
            conversation: None,
            system: Some("Be brief.\n".into()),
            transcript: vec![
                turn(Role::User, "hi"),
                turn(Role::Assistant, "Hello!\n\nHow can I help?\n"),
            ],
        };
        let history = vec![turn(Role::User, "hi"), turn(Role::Assistant, "Hello!\nHow can I help?")];
        assert!(known.continued_by(Some("Be brief."), &history));
        assert!(!known.continued_by(None, &history));
        assert!(!known.continued_by(Some("Be brief."), &history[..1]));
    }

    #[test]
    fn idle_tabs_with_nothing_to_continue_are_reused_first() {
        let known = Known {
            conversation: None,
            system: None,
            transcript: vec![turn(Role::User, "hi"), turn(Role::Assistant, "Hello!")],
        };
        let tabs = [
            view(None, Some("c0"), Some(&known), false),
            view(None, None, None, false),
            view(Some("s"), None, None, false),
        ];
        assert_eq!(choose(&tabs, &wants(None, None, &[]), 5), Choice::Reuse(1));
        // A session's own tab isn't taken while under the limit.
        let owned = [view(Some("s"), None, None, false)];
        assert_eq!(choose(&owned, &wants(None, None, &[]), 5), Choice::New);
    }

    #[test]
    fn each_program_keeps_its_own_tab() {
        // Two VS Code windows (sessions keyed by their processes) and another app.
        let tabs = [
            view(Some("Code (pid 1)"), None, None, false),
            view(Some("Code (pid 2)"), None, None, false),
        ];
        assert_eq!(choose(&tabs, &wants(Some("Code (pid 2)"), None, &[]), 5), Choice::Existing(1));
        assert_eq!(choose(&tabs, &wants(Some("python (pid 3)"), None, &[]), 5), Choice::New);
        // Once a program has exited, its idle tab is taken over instead.
        let mut gone = view(Some("Code (pid 1)"), None, None, false);
        gone.free = true;
        let tabs = [gone, view(Some("Code (pid 2)"), None, None, false)];
        assert_eq!(choose(&tabs, &wants(Some("python (pid 3)"), None, &[]), 5), Choice::Reuse(0));
    }

    #[test]
    fn conversation_ids_find_the_tab_on_them() {
        let tabs = [view(None, Some("c0"), None, false), view(None, Some("c1"), None, true)];
        assert_eq!(choose(&tabs, &wants(None, Some("c1"), &[]), 3), Choice::Existing(1));
        // Otherwise an idle tab opens the conversation.
        assert_eq!(choose(&tabs, &wants(None, Some("c9"), &[]), 3), Choice::Reuse(0));
    }
}
