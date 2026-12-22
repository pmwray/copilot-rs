//! Runs API requests in hidden copilot.com tabs, one tab per API session.
//!
//! * A request with a session key (`X-Session-Id`) always goes to that session's tab.
//! * A request naming a conversation goes to the tab already on it, or opens it.
//! * Otherwise a request whose history repeats what a tab last exchanged
//!   continues that tab's chat; anything else gets a new tab.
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
    ApiCall, ApiError, ApiJob, ConversationDetail, ConversationOp, JobEvent, Reply, Role, Turn,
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
            max_tabs: number("COPILOT_API_TABS", 3).max(1) as usize,
            idle_close: Duration::from_secs(60 * number("COPILOT_API_IDLE_MINUTES", 10)),
        }
    }
}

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
    system: Option<String>,
    transcript: Vec<Turn>,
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
    queue: VecDeque<Task>,
    state: State,
    assembler: TurnAssembler,
    created: Instant,
    last_used: Instant,
}

impl ApiTab {
    fn busy(&self) -> bool {
        !matches!(self.state, State::Idle) || !self.queue.is_empty()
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
                && t.known.is_some_and(|k| {
                    k.system.as_deref() == wants.system && k.transcript == wants.history
                })
        };
        if let Some(i) = tabs.iter().position(matches) {
            return Choice::Existing(i);
        }
    }
    if tabs.len() < max_tabs {
        return Choice::New;
    }
    // At the limit: take over the least recently used idle tab.
    tabs.iter()
        .enumerate()
        .filter(|(_, t)| !t.busy)
        .min_by_key(|(_, t)| t.last_used)
        .map(|(i, _)| Choice::Reuse(i))
        .unwrap_or(Choice::Wait)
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
                    }
                }
                let _ = self.main.send(MainOp::Conversation(op));
            }
        }
    }

    /// Put a task on the right tab, opening one if needed.
    fn place(&mut self, task: Task) {
        let choice = {
            let wants = match &task {
                Task::Chat { job, .. } => Wants {
                    session: job.session.as_deref(),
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
                    last_used: t.last_used,
                })
                .collect();
            choose(&views, &wants, self.settings.max_tabs)
        };
        let session = match &task {
            Task::Chat { job, .. } => job.session.clone(),
            Task::Read { .. } => None,
        };
        let index = match choice {
            Choice::Existing(i) => i,
            Choice::Reuse(i) => {
                let tab = &mut self.tabs[i];
                log::info!("API tab {} reused for session {session:?}", tab.key);
                tab.session = session;
                tab.known = None;
                i
            }
            Choice::New => self.open_tab(session),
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

    fn open_tab(&mut self, session: Option<String>) -> usize {
        let title = match &session {
            Some(session) => format!("Copilot — API tab (session {session})"),
            None => "Copilot — API tab".to_string(),
        };
        let (tab, events) = self.host.open_tab(&title, false);
        log::info!("API tab {} opened (session {session:?})", tab.id());
        let now = Instant::now();
        self.tabs.push(ApiTab {
            key: tab.id(),
            tab,
            events,
            session,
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
            PageEvent::Frame { data } => {
                for chat_event in tab.assembler.feed(&data) {
                    on_chat_event(tab, chat_event, &main);
                }
            }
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
                                            text: t.text,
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
            PageEvent::Log { message } => log::info!("API tab {key}: {message}"),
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
        Task::Chat { job, retried } => {
            if let Some(cid) = job.conversation_id.clone() {
                if tab.conversation.as_deref() != Some(cid.as_str()) {
                    tab.tab.open_conversation(&cid);
                    tab.state = State::Opening {
                        id: cid,
                        task: Task::Chat { job, retried },
                        since: Instant::now(),
                    };
                    return;
                }
            }
            let continues = job.conversation_id.is_some()
                || (!job.history.is_empty()
                    && tab.conversation.is_some()
                    && tab.known.as_ref().is_some_and(|k| {
                        k.system == job.system && k.transcript == job.history
                    }));
            let prompt = if continues {
                job.latest.clone()
            } else {
                compose_prompt(job.system.as_deref(), &job.history, &job.latest)
            };
            let images: Vec<webview::Attachment> = job
                .images
                .iter()
                .map(|image| webview::Attachment {
                    name: image.name.clone(),
                    mime: image.mime.clone(),
                    data: image.data.clone(),
                })
                .collect();
            if !continues {
                tab.conversation = None;
                tab.known = None;
            } else if let Some(cid) = &tab.conversation {
                let _ = job.events.send(JobEvent::Conversation(cid.clone()));
            }
            let request = *next_request;
            *next_request += 1;
            tab.assembler = TurnAssembler::new();
            tab.tab.send_message(request, &prompt, &images, !continues);
            tab.state = State::Streaming(Box::new(Streaming {
                job,
                retried,
                continued: continues,
                sent: HashMap::new(),
                order: Vec::new(),
                since: Instant::now(),
                last_text: None,
            }));
        }
    }
}

fn on_chat_event(tab: &mut ApiTab, event: ChatEvent, main: &flume::Sender<MainOp>) {
    let State::Streaming(s) = &mut tab.state else {
        return;
    };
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
        ChatEvent::Progress { .. } => {}
        ChatEvent::TurnCompleted { error } => match error {
            Some(error) if s.last_text.is_none() => fail_or_retry(tab, &error),
            error => finish(tab, error, main),
        },
    }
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
            let answer = s.answer();
            let job = s.job;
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
            system: None,
            transcript: history.clone(),
        };
        let tabs = [view(None, Some("c0"), None, false), view(None, Some("c1"), Some(&known), true)];
        assert_eq!(choose(&tabs, &wants(None, None, &history), 3), Choice::Existing(1));
        // A brand-new conversation gets a new tab.
        assert_eq!(choose(&tabs, &wants(None, None, &[]), 3), Choice::New);
        // ...or, at the limit, takes over an idle one.
        assert_eq!(choose(&tabs, &wants(None, None, &[]), 2), Choice::Reuse(0));
    }

    #[test]
    fn conversation_ids_find_the_tab_on_them() {
        let tabs = [view(None, Some("c0"), None, false), view(None, Some("c1"), None, false)];
        assert_eq!(choose(&tabs, &wants(None, Some("c1"), &[]), 3), Choice::Existing(1));
        assert_eq!(choose(&tabs, &wants(None, Some("c9"), &[]), 3), Choice::New);
    }
}
