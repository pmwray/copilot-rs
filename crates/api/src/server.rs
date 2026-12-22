//! axum server on its own thread and tokio runtime.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result};
use axum::{
    Extension, Json, Router,
    extract::{ConnectInfo, Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
    routing::{get, post},
};
use futures_util::{Stream, StreamExt as _};
use serde_json::{Value, json};

use crate::openai::{ChatCompletionRequest, parse_messages};
use crate::{
    ApiCall, ApiError, ApiJob, ConversationDetail, ConversationInfo, ConversationOp, JobEvent,
};

pub const MODEL_ID: &str = "copilot";

/// The models `/v1/models` lists: Copilot's response modes. Any model name
/// containing "quick" or "think"/"deep" picks that mode; anything else is Auto.
pub const MODELS: [(&str, &str); 3] = [
    (MODEL_ID, "Auto: decides how long to think"),
    ("copilot-quick", "Quick Response: answers right away"),
    ("copilot-think-deeper", "Think Deeper: thinks longer for better answers"),
];
/// Longest we wait for Copilot to finish a non-streamed answer.
const TURN_TIMEOUT: Duration = Duration::from_secs(600);
/// Longest we wait for a conversation list/read/rename/delete.
const OP_TIMEOUT: Duration = Duration::from_secs(90);

pub const DEFAULT_PORT: u16 = 4141;

#[derive(Clone, Debug)]
pub struct ServerConfig {
    pub addr: SocketAddr,
    /// When set, requests must send `Authorization: Bearer <key>`.
    pub api_key: Option<String>,
}

impl ServerConfig {
    /// Loopback on `port`, with `COPILOT_API_KEY` as the key if set.
    pub fn on_port(port: u16) -> Self {
        Self {
            addr: SocketAddr::from(([127, 0, 0, 1], port)),
            api_key: std::env::var("COPILOT_API_KEY").ok().filter(|k| !k.is_empty()),
        }
    }

    /// `COPILOT_API_PORT` if set and valid.
    pub fn port_from_env() -> Option<u16> {
        std::env::var("COPILOT_API_PORT").ok()?.trim().parse().ok()
    }
}

#[derive(Clone)]
struct AppState {
    calls: flume::Sender<ApiCall>,
    api_key: Option<String>,
    port: u16,
}

/// A running server. Dropping it (or calling [`ServerHandle::stop`]) stops it.
pub struct ServerHandle {
    pub config: ServerConfig,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
}

impl ServerHandle {
    pub fn stop(mut self) {
        self.stop_now();
    }

    fn stop_now(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
            log::info!("API on http://{}/v1 stopped", self.config.addr);
        }
    }
}

impl Drop for ServerHandle {
    fn drop(&mut self) {
        self.stop_now();
    }
}

/// Start the server on a background thread; it hands requests to `calls`.
/// The bind happens before returning, so a port clash is reported to the caller.
pub fn spawn(config: ServerConfig, calls: flume::Sender<ApiCall>) -> Result<ServerHandle> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("copilot-api")
        .enable_all()
        .build()
        .context("starting API runtime")?;
    let listener = runtime
        .block_on(tokio::net::TcpListener::bind(config.addr))
        .with_context(|| format!("port {} is in use or not allowed", config.addr.port()))?;
    let app = router(AppState {
        calls,
        api_key: config.api_key.clone(),
        port: config.addr.port(),
    });
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    std::thread::Builder::new()
        .name("copilot-api".into())
        .spawn(move || {
            runtime.block_on(async move {
                let service = app.into_make_service_with_connect_info::<SocketAddr>();
                let served = axum::serve(listener, service).with_graceful_shutdown(async {
                    let _ = stop_rx.await;
                });
                if let Err(error) = served.await {
                    log::error!("API server stopped: {error}");
                }
            });
            // Don't wait for streams still open to a stopped server.
            runtime.shutdown_background();
        })
        .context("spawning API thread")?;
    log::info!("OpenAI-compatible API on http://{}/v1", config.addr);
    Ok(ServerHandle {
        config,
        stop: Some(stop_tx),
    })
}

fn router(state: AppState) -> Router {
    Router::new()
        .route("/v1/models", get(models))
        .route("/models", get(models))
        .route("/v1/chat/completions", post(chat_completions))
        .route("/chat/completions", post(chat_completions))
        .route("/v1/conversations", get(list_conversations))
        .route(
            "/v1/conversations/{id}",
            get(get_conversation)
                .patch(rename_conversation)
                .post(rename_conversation)
                .delete(delete_conversation),
        )
        .route("/v1/usage", get(usage))
        .route("/usage", get(usage))
        .route("/health", get(|| async { "ok" }))
        .fallback(unknown_route)
        .with_state(state)
}

/// Log requests for endpoints we don't serve, so client misconfiguration is visible
/// (e.g. an Ollama-style client calling `/api/chat`).
async fn unknown_route(method: axum::http::Method, uri: axum::http::Uri) -> Response {
    log::warn!("API: no endpoint for {method} {uri}");
    let hint = if uri.path().contains("/api/") {
        " (this is an OpenAI-compatible API: configure the client as OpenAI, not Ollama)"
    } else {
        ""
    };
    error(
        StatusCode::NOT_FOUND,
        "invalid_request_error",
        format!("No endpoint for {method} {}{hint}", uri.path()),
    )
}

fn error(status: StatusCode, kind: &str, message: impl Into<String>) -> Response {
    let body = json!({
        "error": { "message": message.into(), "type": kind, "param": null, "code": null }
    });
    (status, Json(body)).into_response()
}

fn authorized(state: &AppState, headers: &HeaderMap) -> bool {
    let Some(expected) = &state.api_key else {
        return true;
    };
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .is_some_and(|key| key == expected)
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

async fn models(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !authorized(&state, &headers) {
        return error(StatusCode::UNAUTHORIZED, "invalid_request_error", "Invalid API key");
    }
    // One "model" per Copilot response mode; the name picks the mode.
    let data: Vec<_> = MODELS
        .iter()
        .map(|(id, description)| {
            json!({
                "id": id,
                "object": "model",
                "created": 0,
                "owned_by": "microsoft-copilot",
                "description": description,
            })
        })
        .collect();
    Json(json!({ "object": "list", "data": data })).into_response()
}

async fn chat_completions(
    State(state): State<AppState>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if !authorized(&state, &headers) {
        return error(StatusCode::UNAUTHORIZED, "invalid_request_error", "Invalid API key");
    }
    let request: ChatCompletionRequest = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(e) => {
            return error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                format!("Invalid request body: {e}"),
            );
        }
    };
    let parsed = match parse_messages(&request.messages) {
        Ok(parsed) => parsed,
        Err(message) => return error(StatusCode::BAD_REQUEST, "invalid_request_error", message),
    };
    let (tools, tool_choice) = request.tool_specs();
    // The tool instructions ride with the system text, so a follow-up request
    // offering the same tools still continues the same Copilot conversation.
    let system = if tools.is_empty() {
        parsed.system
    } else {
        let instructions = crate::tools::instructions(&tools, &tool_choice);
        Some(match parsed.system {
            Some(system) => format!("{instructions}\n---\n\n{system}"),
            None => instructions,
        })
    };

    let id = format!("chatcmpl-{}", uuid::Uuid::new_v4().simple());
    let model = request.model.unwrap_or_else(|| MODEL_ID.to_string());
    let (events_tx, events_rx) = flume::unbounded();
    let header = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
    };
    let session = request.session_id.clone().or_else(|| header("x-session-id"));
    let conversation_id = request
        .conversation_id
        .clone()
        .or_else(|| header("x-conversation-id"));
    let client = match (&session, peer) {
        (None, Some(Extension(ConnectInfo(peer)))) => {
            let port = state.port;
            tokio::task::spawn_blocking(move || crate::client::identify(peer, port))
                .await
                .ok()
                .flatten()
        }
        _ => None,
    };
    let job = ApiJob {
        id: id.clone(),
        model: model.clone(),
        session,
        client,
        conversation_id: conversation_id.clone(),
        system,
        history: parsed.history,
        latest: parsed.latest,
        images: parsed.images,
        files: parsed.files,
        tools: tools.clone(),
        tool_choice,
        events: events_tx,
    };
    if state.calls.send(ApiCall::Chat(job)).is_err() {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "server_error",
            "The Copilot window is not running",
        );
    }

    match (request.stream, tools.is_empty()) {
        (true, true) => Sse::new(chunk_stream(id, model, events_rx))
            .keep_alive(KeepAlive::default())
            .into_response(),
        (true, false) => Sse::new(tool_chunk_stream(id, model, events_rx, tools))
            .keep_alive(KeepAlive::default())
            .into_response(),
        (false, _) => collect_completion(id, model, conversation_id, events_rx, tools).await,
    }
}

/// Tool calls in OpenAI's shape, with fresh ids.
fn tool_calls_json(calls: &[crate::tools::ToolCall]) -> Vec<Value> {
    calls
        .iter()
        .map(|call| {
            json!({
                "id": format!("call_{}", &uuid::Uuid::new_v4().simple().to_string()[..24]),
                "type": "function",
                "function": { "name": call.name, "arguments": call.arguments.to_string() },
            })
        })
        .collect()
}

/// A streamed answer when tools are on offer: held back until it is complete
/// (a tool call can't be told from prose until then), then sent as content
/// and `tool_calls` chunks.
fn tool_chunk_stream(
    id: String,
    model: String,
    events: flume::Receiver<JobEvent>,
    tools: Vec<crate::tools::ToolSpec>,
) -> impl Stream<Item = Result<Event, Infallible>> {
    let created = unix_now();
    let first = chunk(&id, &model, created, None, json!({ "role": "assistant", "content": "" }), None);
    let mut conversation: Option<String> = None;
    let mut answer = String::new();
    let body = events.into_stream().map(move |event| match event {
        JobEvent::Conversation(cid) => {
            conversation = Some(cid);
            Vec::new()
        }
        JobEvent::Delta(text) => {
            answer.push_str(&text);
            Vec::new()
        }
        JobEvent::Reset => {
            answer.clear();
            Vec::new()
        }
        JobEvent::Done => {
            let parsed = crate::tools::parse(&answer, &tools);
            let conversation = conversation.as_deref();
            let mut out = Vec::new();
            if !parsed.text.is_empty() {
                out.push(chunk(&id, &model, created, conversation, json!({ "content": parsed.text }), None));
            }
            let finish = if parsed.calls.is_empty() {
                "stop"
            } else {
                let calls: Vec<Value> = tool_calls_json(&parsed.calls)
                    .into_iter()
                    .enumerate()
                    .map(|(index, mut call)| {
                        call["index"] = json!(index);
                        call
                    })
                    .collect();
                out.push(chunk(&id, &model, created, conversation, json!({ "tool_calls": calls }), None));
                "tool_calls"
            };
            out.push(chunk(&id, &model, created, conversation, json!({}), Some(finish)));
            out.push(Event::default().data("[DONE]"));
            out
        }
        JobEvent::Error(message) => vec![
            Event::default().data(
                json!({ "error": { "message": message, "type": "server_error" } }).to_string(),
            ),
            Event::default().data("[DONE]"),
        ],
    });
    futures_util::stream::once(async move { vec![first] })
        .chain(body)
        .flat_map(|events| futures_util::stream::iter(events.into_iter().map(Ok)))
}

fn chunk(
    id: &str,
    model: &str,
    created: u64,
    conversation: Option<&str>,
    delta: Value,
    finish: Option<&str>,
) -> Event {
    let mut body = json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": created,
        "model": model,
        "choices": [{ "index": 0, "delta": delta, "finish_reason": finish }],
    });
    if let Some(conversation) = conversation {
        body["conversation_id"] = json!(conversation);
    }
    Event::default().data(body.to_string())
}

fn chunk_stream(
    id: String,
    model: String,
    events: flume::Receiver<JobEvent>,
) -> impl Stream<Item = Result<Event, Infallible>> {
    let created = unix_now();
    let first = chunk(&id, &model, created, None, json!({ "role": "assistant", "content": "" }), None);
    let mut conversation: Option<String> = None;
    let body = events.into_stream().map(move |event| match event {
        JobEvent::Conversation(cid) => {
            conversation = Some(cid);
            Vec::new()
        }
        JobEvent::Delta(text) => vec![chunk(
            &id,
            &model,
            created,
            conversation.as_deref(),
            json!({ "content": text }),
            None,
        )],
        // Only jobs with tools are reset, and they don't stream this way.
        JobEvent::Reset => Vec::new(),
        JobEvent::Done => vec![
            chunk(&id, &model, created, conversation.as_deref(), json!({}), Some("stop")),
            Event::default().data("[DONE]"),
        ],
        JobEvent::Error(message) => vec![
            Event::default().data(
                json!({ "error": { "message": message, "type": "server_error" } }).to_string(),
            ),
            Event::default().data("[DONE]"),
        ],
    });
    futures_util::stream::once(async move { vec![first] })
        .chain(body)
        .flat_map(|events| futures_util::stream::iter(events.into_iter().map(Ok)))
}

async fn collect_completion(
    id: String,
    model: String,
    mut conversation: Option<String>,
    events: flume::Receiver<JobEvent>,
    tools: Vec<crate::tools::ToolSpec>,
) -> Response {
    let mut content = String::new();
    let wait = async {
        while let Ok(event) = events.recv_async().await {
            match event {
                JobEvent::Conversation(cid) => conversation = Some(cid),
                JobEvent::Delta(text) => content.push_str(&text),
                JobEvent::Reset => content.clear(),
                JobEvent::Done => return Ok(()),
                JobEvent::Error(message) => return Err(message),
            }
        }
        Err("The Copilot window stopped before answering".to_string())
    };
    match tokio::time::timeout(TURN_TIMEOUT, wait).await {
        Err(_) => error(
            StatusCode::GATEWAY_TIMEOUT,
            "server_error",
            "Copilot did not answer in time",
        ),
        Ok(Err(message)) => error(StatusCode::BAD_GATEWAY, "server_error", message),
        Ok(Ok(())) => {
            let parsed = (!tools.is_empty()).then(|| crate::tools::parse(&content, &tools));
            let (message, finish) = match parsed {
                Some(parsed) if !parsed.calls.is_empty() => (
                    json!({
                        "role": "assistant",
                        "content": if parsed.text.is_empty() { Value::Null } else { json!(parsed.text) },
                        "tool_calls": tool_calls_json(&parsed.calls),
                    }),
                    "tool_calls",
                ),
                Some(parsed) => (json!({ "role": "assistant", "content": parsed.text }), "stop"),
                None => (json!({ "role": "assistant", "content": content }), "stop"),
            };
            completion_json(id, model, message, finish, conversation)
        }
    }
}

fn completion_json(
    id: String,
    model: String,
    message: Value,
    finish: &str,
    conversation: Option<String>,
) -> Response {
    Json(json!({
        "id": id,
        "object": "chat.completion",
        "created": unix_now(),
        "model": model,
        "choices": [{
            "index": 0,
            "message": message,
            "finish_reason": finish,
        }],
        // Copilot doesn't report token counts.
        "usage": { "prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0 },
        "conversation_id": conversation,
    }))
    .into_response()
}

// ---- Conversations -------------------------------------------------------------

fn conversation_json(info: &ConversationInfo) -> Value {
    json!({
        "id": info.id,
        "object": "conversation",
        "title": info.title,
        "updated_at": (info.updated_ms / 1000.0).round() as i64,
    })
}

fn api_error(failure: ApiError) -> Response {
    let status = StatusCode::from_u16(failure.status).unwrap_or(StatusCode::BAD_GATEWAY);
    let kind = if status.is_client_error() {
        "invalid_request_error"
    } else {
        "server_error"
    };
    error(status, kind, failure.message)
}

/// Send a conversation op to the app and wait for its answer.
async fn ask<T>(
    state: &AppState,
    headers: &HeaderMap,
    make: impl FnOnce(crate::Reply<T>) -> ConversationOp,
) -> Result<T, Response> {
    if !authorized(state, headers) {
        return Err(error(StatusCode::UNAUTHORIZED, "invalid_request_error", "Invalid API key"));
    }
    let (reply_tx, reply_rx) = flume::bounded(1);
    if state
        .calls
        .send(ApiCall::Conversations(make(reply_tx)))
        .is_err()
    {
        return Err(error(
            StatusCode::SERVICE_UNAVAILABLE,
            "server_error",
            "The Copilot window is not running",
        ));
    }
    match tokio::time::timeout(OP_TIMEOUT, reply_rx.recv_async()).await {
        Err(_) => Err(error(
            StatusCode::GATEWAY_TIMEOUT,
            "server_error",
            "Copilot did not answer in time",
        )),
        Ok(Err(_)) => Err(error(
            StatusCode::SERVICE_UNAVAILABLE,
            "server_error",
            "The Copilot window stopped before answering",
        )),
        Ok(Ok(result)) => result.map_err(api_error),
    }
}

/// Copilot's usage allowances: what is left of each, and when it resets.
async fn usage(State(state): State<AppState>, headers: HeaderMap) -> Response {
    match ask(&state, &headers, |reply| ConversationOp::Usage { reply }).await {
        Ok(value) => Json(value).into_response(),
        Err(response) => response,
    }
}

async fn list_conversations(State(state): State<AppState>, headers: HeaderMap) -> Response {
    match ask(&state, &headers, |reply| ConversationOp::List { reply }).await {
        Ok(list) => Json(json!({
            "object": "list",
            "data": list.iter().map(conversation_json).collect::<Vec<_>>(),
        }))
        .into_response(),
        Err(response) => response,
    }
}

async fn get_conversation(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    match ask(&state, &headers, |reply| ConversationOp::Get { id, reply }).await {
        Ok(ConversationDetail { id, messages }) => Json(json!({
            "id": id,
            "object": "conversation",
            "messages": messages
                .iter()
                .map(|turn| json!({ "role": turn.role.as_str(), "content": turn.text }))
                .collect::<Vec<_>>(),
        }))
        .into_response(),
        Err(response) => response,
    }
}

#[derive(serde::Deserialize)]
struct RenameBody {
    title: String,
}

async fn rename_conversation(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> Response {
    let title = match serde_json::from_slice::<RenameBody>(&body) {
        Ok(body) if !body.title.trim().is_empty() => body.title.trim().to_string(),
        _ => {
            return error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                r#"Body must be {"title": "<new name>"}"#,
            );
        }
    };
    match ask(&state, &headers, |reply| ConversationOp::Rename { id, title, reply }).await {
        Ok(info) => Json(conversation_json(&info)).into_response(),
        Err(response) => response,
    }
}

async fn delete_conversation(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let deleted_id = id.clone();
    match ask(&state, &headers, |reply| ConversationOp::Delete { id, reply }).await {
        Ok(()) => Json(json!({
            "id": deleted_id,
            "object": "conversation.deleted",
            "deleted": true,
        }))
        .into_response(),
        Err(response) => response,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Start a server on a free port with a fake "app" that answers every job.
    fn start(api_key: Option<&str>) -> SocketAddr {
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = probe.local_addr().unwrap();
        drop(probe);
        let config = ServerConfig {
            addr,
            api_key: api_key.map(str::to_string),
        };
        let (calls, jobs) = flume::unbounded();
        // `spawn` builds its own runtime, so call it from outside the test's runtime.
        let handle = std::thread::spawn(move || spawn(config, calls))
            .join()
            .unwrap()
            .unwrap();
        // Keep the server up for the rest of the test process.
        std::mem::forget(handle);
        std::thread::spawn(move || {
            let mut chats = vec![ConversationInfo {
                id: "c1".into(),
                title: "First".into(),
                updated_ms: 1_700_000_000_000.0,
            }];
            while let Ok(call) = jobs.recv() {
                match call {
                    ApiCall::Chat(job) if !job.tools.is_empty() => {
                        // Copilot asks for a tool unless the last message carries results.
                        let _ = job.events.send(JobEvent::Delta("ignored".into()));
                        let _ = job.events.send(JobEvent::Reset);
                        let reply = if job.latest.starts_with("Tool results") {
                            "The file says hello.".to_string()
                        } else {
                            "Let me check.\n\n```tool_call\n{\"name\":\"read_file\",\"arguments\":{\"path\":\"a.txt\"}}\n```".to_string()
                        };
                        let _ = job.events.send(JobEvent::Delta(reply));
                        let _ = job.events.send(JobEvent::Done);
                    }
                    ApiCall::Chat(job) => {
                        let _ = job.events.send(JobEvent::Conversation(
                            job.conversation_id.clone().unwrap_or_else(|| "c-new".into()),
                        ));
                        let _ = job.events.send(JobEvent::Delta("Hello, ".into()));
                        let _ = job
                            .events
                            .send(JobEvent::Delta(format!("you said: {}", job.latest)));
                        let _ = job.events.send(JobEvent::Done);
                    }
                    ApiCall::Conversations(ConversationOp::List { reply }) => {
                        let _ = reply.send(Ok(chats.clone()));
                    }
                    ApiCall::Conversations(ConversationOp::Get { id, reply }) => {
                        let _ = reply.send(if chats.iter().any(|c| c.id == id) {
                            Ok(ConversationDetail {
                                id,
                                messages: vec![crate::Turn {
                                    role: crate::Role::User,
                                    text: "hi".into(),
                                }],
                            })
                        } else {
                            Err(ApiError::not_found(&id))
                        });
                    }
                    ApiCall::Conversations(ConversationOp::Rename { id, title, reply }) => {
                        let found = chats.iter_mut().find(|c| c.id == id);
                        let _ = reply.send(match found {
                            Some(chat) => {
                                chat.title = title;
                                Ok(chat.clone())
                            }
                            None => Err(ApiError::not_found(&id)),
                        });
                    }
                    ApiCall::Conversations(ConversationOp::Usage { reply }) => {
                        let _ = reply.send(Ok(json!({ "object": "usage", "meters": [] })));
                    }
                    ApiCall::Conversations(ConversationOp::Delete { id, reply }) => {
                        let before = chats.len();
                        chats.retain(|c| c.id != id);
                        let _ = reply.send(if chats.len() < before {
                            Ok(())
                        } else {
                            Err(ApiError::not_found(&id))
                        });
                    }
                }
            }
        });
        addr
    }

    async fn post(addr: SocketAddr, body: &str, key: Option<&str>) -> (u16, String) {
        request(addr, "POST", "/v1/chat/completions", body, key).await
    }

    async fn request(
        addr: SocketAddr,
        method: &str,
        path: &str,
        body: &str,
        key: Option<&str>,
    ) -> (u16, String) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let auth = key.map(|k| format!("Authorization: Bearer {k}\r\n")).unwrap_or_default();
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\n{auth}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        let status = response[9..12].parse().unwrap();
        (status, response)
    }

    #[tokio::test]
    async fn non_streaming_completion() {
        let addr = start(None);
        let (status, body) =
            post(addr, r#"{"model":"copilot","messages":[{"role":"user","content":"hi"}]}"#, None)
                .await;
        assert_eq!(status, 200);
        assert!(body.contains(r#""content":"Hello, you said: hi""#), "{body}");
        assert!(body.contains(r#""object":"chat.completion""#));
    }

    #[tokio::test]
    async fn streaming_completion() {
        let addr = start(None);
        let (status, body) = post(
            addr,
            r#"{"messages":[{"role":"user","content":"yo"}],"stream":true}"#,
            None,
        )
        .await;
        assert_eq!(status, 200);
        assert!(body.contains("text/event-stream"));
        assert!(body.contains(r#""delta":{"content":"Hello, ""#), "{body}");
        assert!(body.contains(r#""finish_reason":"stop""#));
        assert!(body.contains("data: [DONE]"));
    }

    const TOOLS: &str = r#""tools":[{"type":"function","function":{"name":"read_file","description":"Read a file","parameters":{"type":"object","properties":{"path":{"type":"string"}}}}}]"#;

    #[tokio::test]
    async fn tool_calls_come_back_in_openai_shape() {
        let addr = start(None);
        let body = format!(r#"{{"messages":[{{"role":"user","content":"read a.txt"}}],{TOOLS}}}"#);
        let (status, response) = post(addr, &body, None).await;
        assert_eq!(status, 200, "{response}");
        assert!(response.contains(r#""finish_reason":"tool_calls""#), "{response}");
        assert!(response.contains(r#""name":"read_file""#), "{response}");
        assert!(response.contains(r#""arguments":"{\"path\":\"a.txt\"}""#), "{response}");
        assert!(response.contains(r#""content":"Let me check.""#), "{response}");
        assert!(!response.contains("ignored"), "reset text must be dropped: {response}");

        // Streamed, the calls arrive as one tool_calls delta.
        let body = format!(r#"{{"messages":[{{"role":"user","content":"read a.txt"}}],"stream":true,{TOOLS}}}"#);
        let (_, response) = post(addr, &body, None).await;
        assert!(response.contains(r#""tool_calls":[{"#), "{response}");
        assert!(response.contains(r#""index":0"#), "{response}");
        assert!(response.contains(r#""finish_reason":"tool_calls""#), "{response}");

        // With the results sent back, Copilot answers.
        let body = format!(
            r#"{{"messages":[{{"role":"user","content":"read a.txt"}},
                {{"role":"assistant","content":null,"tool_calls":[{{"id":"call_1","type":"function","function":{{"name":"read_file","arguments":"{{\"path\":\"a.txt\"}}"}}}}]}},
                {{"role":"tool","tool_call_id":"call_1","content":"hello"}}],{TOOLS}}}"#
        );
        let (status, response) = post(addr, &body, None).await;
        assert_eq!(status, 200, "{response}");
        assert!(response.contains(r#""content":"The file says hello.""#), "{response}");
        assert!(response.contains(r#""finish_reason":"stop""#), "{response}");
    }

    #[tokio::test]
    async fn api_key_is_enforced() {
        let addr = start(Some("secret"));
        let msg = r#"{"messages":[{"role":"user","content":"hi"}]}"#;
        assert_eq!(post(addr, msg, None).await.0, 401);
        assert_eq!(post(addr, msg, Some("wrong")).await.0, 401);
        assert_eq!(post(addr, msg, Some("secret")).await.0, 200);
    }

    #[tokio::test]
    async fn completions_report_the_conversation() {
        let addr = start(None);
        let (_, body) = post(
            addr,
            r#"{"messages":[{"role":"user","content":"hi"}],"conversation_id":"c1"}"#,
            None,
        )
        .await;
        assert!(body.contains(r#""conversation_id":"c1""#), "{body}");
        let (_, body) = post(
            addr,
            r#"{"messages":[{"role":"user","content":"hi"}],"stream":true}"#,
            None,
        )
        .await;
        assert!(body.contains(r#""conversation_id":"c-new""#), "{body}");
    }

    #[tokio::test]
    async fn usage_endpoint() {
        let addr = start(None);
        let (status, body) = request(addr, "GET", "/v1/usage", "", None).await;
        assert_eq!(status, 200);
        assert!(body.contains(r#""object":"usage""#), "{body}");
    }

    #[tokio::test]
    async fn conversation_endpoints() {
        let addr = start(None);
        let (status, body) = request(addr, "GET", "/v1/conversations", "", None).await;
        assert_eq!(status, 200);
        assert!(body.contains(r#""title":"First""#), "{body}");
        assert!(body.contains(r#""updated_at":1700000000"#), "{body}");

        let (status, body) = request(addr, "GET", "/v1/conversations/c1", "", None).await;
        assert_eq!(status, 200);
        assert!(body.contains(r#""content":"hi""#) && body.contains(r#""role":"user""#), "{body}");

        let (status, body) =
            request(addr, "PATCH", "/v1/conversations/c1", r#"{"title":"Renamed"}"#, None).await;
        assert_eq!(status, 200);
        assert!(body.contains(r#""title":"Renamed""#), "{body}");

        let (status, _) =
            request(addr, "PATCH", "/v1/conversations/c1", r#"{"title":"  "}"#, None).await;
        assert_eq!(status, 400);

        let (status, body) = request(addr, "DELETE", "/v1/conversations/c1", "", None).await;
        assert_eq!(status, 200);
        assert!(body.contains(r#""deleted":true"#));

        let (status, body) = request(addr, "DELETE", "/v1/conversations/c1", "", None).await;
        assert_eq!(status, 404);
        assert!(body.contains("invalid_request_error"));
    }

    #[test]
    fn stopping_frees_the_port() {
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = probe.local_addr().unwrap();
        drop(probe);
        let config = ServerConfig { addr, api_key: None };
        let (calls, _jobs) = flume::unbounded();
        let first = spawn(config.clone(), calls.clone()).unwrap();
        assert!(spawn(config.clone(), calls.clone()).is_err(), "port should be taken");
        first.stop();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            match spawn(config.clone(), calls.clone()) {
                Ok(_second) => break,
                Err(e) if std::time::Instant::now() > deadline => panic!("port not freed: {e:#}"),
                Err(_) => std::thread::sleep(Duration::from_millis(50)),
            }
        }
    }

    #[tokio::test]
    async fn bad_requests_get_openai_errors() {
        let addr = start(None);
        let (status, body) = post(addr, r#"{"messages":[]}"#, None).await;
        assert_eq!(status, 400);
        assert!(body.contains(r#""type":"invalid_request_error""#));
    }
}
