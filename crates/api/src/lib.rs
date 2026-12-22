//! A local OpenAI-compatible HTTP API in front of the Copilot session.
//!
//! Other applications point an OpenAI client at `http://127.0.0.1:<port>/v1` and
//! call `/v1/chat/completions` (streaming or not) or `/v1/models`, plus
//! `/v1/conversations` to list, read, rename and delete saved conversations.
//! Every request becomes an [`ApiCall`] that the app carries out through its
//! copilot.com pages.

pub mod client;
mod openai;
mod server;
pub mod tools;

pub use client::Client;
pub use openai::{ChatMessage, MessageContent, compose_prompt};
pub use server::{DEFAULT_PORT, ServerConfig, ServerHandle, spawn};

/// Work the HTTP server hands to the app.
#[derive(Debug)]
pub enum ApiCall {
    Chat(ApiJob),
    Conversations(ConversationOp),
}

/// One chat completion request.
#[derive(Debug)]
pub struct ApiJob {
    /// `chatcmpl-…` id used in the response.
    pub id: String,
    /// The requested model name; it picks Copilot's response mode
    /// (`copilot`, `copilot-quick`, `copilot-think-deeper`).
    pub model: String,
    /// Caller-chosen session key (`X-Session-Id` header or `session_id` field).
    /// Requests with the same key share one Copilot tab.
    pub session: Option<String>,
    /// The local program that sent the request, when it can be told. Requests
    /// without a session key get a tab per program.
    pub client: Option<Client>,
    /// Continue this saved Copilot conversation (`X-Conversation-Id` header or
    /// `conversation_id` field) instead of matching on the message history.
    pub conversation_id: Option<String>,
    /// System instructions joined together, if any.
    pub system: Option<String>,
    /// Earlier user/assistant turns, oldest first, excluding the latest user message.
    pub history: Vec<Turn>,
    /// The final user message's text.
    pub latest: String,
    /// Images sent as `data:` URLs in the final user message.
    pub images: Vec<ImageInput>,
    /// Documents sent as `file` / `input_file` parts in the final user message.
    /// Office files, PDFs and text are pasted in as Markdown when they can't be
    /// uploaded, and split across several messages when too long for one.
    pub files: Vec<ImageInput>,
    /// Tools the caller can run. Their instructions are already in `system`;
    /// the app sends Copilot a follow-up when it refuses to call them.
    pub tools: Vec<tools::ToolSpec>,
    pub tool_choice: tools::ToolChoice,
    /// Where the app reports progress for this job.
    pub events: flume::Sender<JobEvent>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Turn {
    pub role: Role,
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    User,
    Assistant,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::User => "user",
            Role::Assistant => "assistant",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ImageInput {
    pub name: String,
    pub mime: String,
    /// Base64 data.
    pub data: String,
}

/// Progress of a job, reported by the app.
#[derive(Debug, Clone, PartialEq)]
pub enum JobEvent {
    /// The Copilot conversation the answer belongs to.
    Conversation(String),
    /// New answer text to append.
    Delta(String),
    /// Forget the answer so far: Copilot is being asked again (it refused to
    /// call a tool). Only sent for jobs with tools, whose answers are held back.
    Reset,
    /// The answer is complete.
    Done,
    /// The turn failed.
    Error(String),
}

/// Requests about saved conversations (the window's sidebar list).
#[derive(Debug)]
pub enum ConversationOp {
    List {
        reply: Reply<Vec<ConversationInfo>>,
    },
    /// Read a conversation's messages.
    Get {
        id: String,
        reply: Reply<ConversationDetail>,
    },
    Rename {
        id: String,
        title: String,
        reply: Reply<ConversationInfo>,
    },
    Delete {
        id: String,
        reply: Reply<()>,
    },
    /// The account's usage allowances, as JSON for `/v1/usage`.
    Usage {
        reply: Reply<serde_json::Value>,
    },
}

pub type Reply<T> = flume::Sender<Result<T, ApiError>>;

#[derive(Debug, Clone, PartialEq)]
pub struct ApiError {
    /// HTTP status to answer with.
    pub status: u16,
    pub message: String,
}

impl ApiError {
    pub fn new(status: u16, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }
    pub fn not_found(id: &str) -> Self {
        Self::new(404, format!("No conversation with id {id}"))
    }
    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::new(503, message)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ConversationInfo {
    pub id: String,
    pub title: String,
    /// Last update, milliseconds since the Unix epoch.
    pub updated_ms: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ConversationDetail {
    pub id: String,
    pub messages: Vec<Turn>,
}
