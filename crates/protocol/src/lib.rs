//! Parsing for Copilot's ChatHub traffic.
//!
//! The copilot.com web app talks to `wss://substrate.office.com/m365Copilot/Chathub/…`,
//! a SignalR hub using the JSON protocol: each socket message holds one or more JSON
//! records, each terminated by the ASCII record separator `0x1E`.
//!
//! We never build chat invocations ourselves (the page does that, including the
//! Cloudflare Turnstile `challengeProof`). We only read what the hub sends back and
//! turn it into [`ChatEvent`]s. The parser is deliberately tolerant: unknown record
//! types and fields are ignored, so small protocol drift degrades rather than breaks.

use serde_json::Value;
use std::collections::HashMap;

/// SignalR record separator.
pub const RECORD_SEPARATOR: char = '\u{1e}';

/// Split one socket message into its JSON records.
pub fn split_records(raw: &str) -> impl Iterator<Item = &str> {
    raw.split(RECORD_SEPARATOR)
        .map(str::trim)
        .filter(|record| !record.is_empty())
}

/// Something the UI cares about, derived from hub records.
#[derive(Debug, Clone, PartialEq)]
pub enum ChatEvent {
    /// Full current text of a bot message (replace, don't append).
    BotText { message_id: String, text: String },
    /// A short progress line ("Searching the web…").
    Progress { text: String },
    /// The bot finished answering. `error` is set when the hub reported a failure.
    TurnCompleted { error: Option<String> },
    /// The conversation's message count and the most it may hold, from the
    /// `throttling` block Copilot sends with its replies.
    Turns { used: u32, max: u32 },
    /// Follow-up prompts Copilot suggests after its answer.
    Suggestions(Vec<String>),
}

/// Message types that hold the answer text shown to the user.
fn is_answer_type(message_type: Option<&str>) -> bool {
    matches!(message_type, None | Some("Chat") | Some("chat"))
}

fn is_progress_type(message_type: Option<&str>) -> bool {
    matches!(
        message_type,
        Some("Progress") | Some("InternalLoaderMessage") | Some("InternalSearchQuery")
    )
}

/// Accumulates bot message text across streamed updates.
///
/// Sydney-style hubs send either cumulative snapshots (`text` holds everything so
/// far) or deltas. We keep the longest consistent text per message id so either
/// style produces the right result.
#[derive(Default, Debug)]
pub struct TurnAssembler {
    texts: HashMap<String, String>,
    /// The last follow-up suggestions reported, so repeats aren't sent again.
    suggestions: Vec<String>,
}

impl TurnAssembler {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed one raw socket message; returns the events it produced.
    pub fn feed(&mut self, raw: &str) -> Vec<ChatEvent> {
        let mut events = Vec::new();
        for record in split_records(raw) {
            let Ok(value) = serde_json::from_str::<Value>(record) else {
                continue;
            };
            self.feed_record(&value, &mut events);
        }
        events
    }

    fn feed_record(&mut self, record: &Value, events: &mut Vec<ChatEvent>) {
        match record.get("type").and_then(Value::as_i64) {
            // Invocation from server, e.g. target "update".
            Some(1) => {
                if let Some(args) = record.get("arguments").and_then(Value::as_array) {
                    for arg in args {
                        self.feed_update(arg, events);
                    }
                }
            }
            // StreamItem: final (or streamed) item for the invocation.
            Some(2) => {
                if let Some(item) = record.get("item") {
                    self.feed_update(item, events);
                    let error = item
                        .get("result")
                        .and_then(|result| {
                            let value = result.get("value").and_then(Value::as_str)?;
                            (!value.eq_ignore_ascii_case("success")).then(|| {
                                result
                                    .get("message")
                                    .and_then(Value::as_str)
                                    .unwrap_or(value)
                                    .to_string()
                            })
                        });
                    if item.get("result").is_some() {
                        events.push(ChatEvent::TurnCompleted { error });
                        self.texts.clear();
                    }
                }
            }
            // Completion of the invocation.
            Some(3) => {
                let error = record
                    .get("error")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                events.push(ChatEvent::TurnCompleted { error });
                self.texts.clear();
            }
            // Close.
            Some(7) => {
                let error = record
                    .get("error")
                    .and_then(Value::as_str)
                    .map(|e| format!("Connection closed: {e}"));
                if error.is_some() {
                    events.push(ChatEvent::TurnCompleted { error });
                }
            }
            _ => {}
        }
    }

    fn feed_update(&mut self, update: &Value, events: &mut Vec<ChatEvent>) {
        if let Some(throttling) = update.get("throttling") {
            let count = |key: &str| throttling.get(key).and_then(Value::as_u64).map(|n| n as u32);
            if let (Some(used), Some(max)) = (
                count("numUserMessagesInConversation"),
                count("maxNumUserMessagesInConversation"),
            ) {
                events.push(ChatEvent::Turns { used, max });
            }
        }
        let Some(messages) = update.get("messages").and_then(Value::as_array) else {
            return;
        };
        for message in messages {
            let author = message.get("author").and_then(Value::as_str);
            if author.is_some_and(|a| !a.eq_ignore_ascii_case("bot")) {
                continue;
            }
            let message_type = message.get("messageType").and_then(Value::as_str);
            // Follow-up suggestions ride on Chat or InternalSuggestions messages.
            if let Some(list) = message.get("suggestedResponses").and_then(Value::as_array) {
                let texts: Vec<String> = list
                    .iter()
                    .filter_map(|s| s.get("text").and_then(Value::as_str))
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                    .map(str::to_string)
                    .collect();
                if !texts.is_empty() && texts != self.suggestions {
                    self.suggestions = texts.clone();
                    events.push(ChatEvent::Suggestions(texts));
                }
            }
            if is_progress_type(message_type) {
                if let Some(text) = message.get("text").and_then(Value::as_str) {
                    if !text.trim().is_empty() {
                        events.push(ChatEvent::Progress {
                            text: text.to_string(),
                        });
                    }
                }
                continue;
            }
            if !is_answer_type(message_type) {
                continue;
            }
            let message_id = message
                .get("messageId")
                .and_then(Value::as_str)
                .unwrap_or("bot")
                .to_string();
            let entry = self.texts.entry(message_id.clone()).or_default();
            let changed = if let Some(text) = message.get("text").and_then(Value::as_str) {
                merge_snapshot(entry, text)
            } else if let Some(delta) = message
                .get("delta")
                .or_else(|| message.get("textDelta"))
                .and_then(Value::as_str)
            {
                entry.push_str(delta);
                !delta.is_empty()
            } else {
                false
            };
            if changed && !entry.is_empty() {
                events.push(ChatEvent::BotText {
                    message_id,
                    text: entry.clone(),
                });
            }
        }
    }
}

/// Merge a text field into the accumulated text. A field that extends what we have
/// is a snapshot; anything else that isn't already contained is treated as a delta.
fn merge_snapshot(entry: &mut String, text: &str) -> bool {
    if text.is_empty() || entry.as_str() == text {
        return false;
    }
    if text.starts_with(entry.as_str()) {
        *entry = text.to_string();
    } else if entry.starts_with(text) {
        // Older, shorter snapshot arriving late: keep what we have.
        return false;
    } else {
        entry.push_str(text);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(json: &str) -> String {
        format!("{json}\u{1e}")
    }

    #[test]
    fn ignores_handshake_and_pings() {
        let mut a = TurnAssembler::new();
        assert!(a.feed("{}\u{1e}").is_empty());
        assert!(a.feed(&frame(r#"{"type":6}"#)).is_empty());
        assert!(a.feed("6:::1+[\"pong\"]").is_empty());
    }

    #[test]
    fn cumulative_snapshots_replace() {
        let mut a = TurnAssembler::new();
        let e1 = a.feed(&frame(
            r#"{"type":1,"target":"update","arguments":[{"messages":[{"author":"bot","messageId":"m1","text":"Hel"}]}]}"#,
        ));
        let e2 = a.feed(&frame(
            r#"{"type":1,"target":"update","arguments":[{"messages":[{"author":"bot","messageId":"m1","text":"Hello!"}]}]}"#,
        ));
        assert_eq!(
            e1,
            vec![ChatEvent::BotText { message_id: "m1".into(), text: "Hel".into() }]
        );
        assert_eq!(
            e2,
            vec![ChatEvent::BotText { message_id: "m1".into(), text: "Hello!".into() }]
        );
    }

    #[test]
    fn deltas_append() {
        let mut a = TurnAssembler::new();
        a.feed(&frame(
            r#"{"type":1,"arguments":[{"messages":[{"author":"bot","messageId":"m1","delta":"Hi "}]}]}"#,
        ));
        let e = a.feed(&frame(
            r#"{"type":1,"arguments":[{"messages":[{"author":"bot","messageId":"m1","delta":"there"}]}]}"#,
        ));
        assert_eq!(
            e,
            vec![ChatEvent::BotText { message_id: "m1".into(), text: "Hi there".into() }]
        );
    }

    #[test]
    fn skips_user_and_internal_messages_and_reports_progress() {
        let mut a = TurnAssembler::new();
        let e = a.feed(&frame(
            r#"{"type":1,"arguments":[{"messages":[
                {"author":"user","text":"hello"},
                {"author":"bot","messageType":"InternalSearchResult","text":"{...}"},
                {"author":"bot","messageType":"Progress","text":"Searching"}
            ]}]}"#,
        ));
        assert_eq!(e, vec![ChatEvent::Progress { text: "Searching".into() }]);
    }

    #[test]
    fn final_item_completes_turn() {
        let mut a = TurnAssembler::new();
        let e = a.feed(&frame(
            r#"{"type":2,"invocationId":"0","item":{"messages":[{"author":"bot","messageId":"m1","text":"Done"}],"result":{"value":"Success"}}}"#,
        ));
        assert_eq!(
            e,
            vec![
                ChatEvent::BotText { message_id: "m1".into(), text: "Done".into() },
                ChatEvent::TurnCompleted { error: None },
            ]
        );
    }

    #[test]
    fn failed_result_reports_error() {
        let mut a = TurnAssembler::new();
        let e = a.feed(&frame(
            r#"{"type":2,"item":{"result":{"value":"Throttled","message":"Too many requests"}}}"#,
        ));
        assert_eq!(
            e,
            vec![ChatEvent::TurnCompleted { error: Some("Too many requests".into()) }]
        );
    }

    #[test]
    fn multiple_records_in_one_message() {
        let mut a = TurnAssembler::new();
        let raw = format!(
            "{}{}",
            frame(r#"{"type":1,"arguments":[{"messages":[{"author":"bot","messageId":"m","text":"A"}]}]}"#),
            frame(r#"{"type":3,"invocationId":"0"}"#)
        );
        let e = a.feed(&raw);
        assert_eq!(e.len(), 2);
        assert_eq!(e[1], ChatEvent::TurnCompleted { error: None });
    }

    #[test]
    fn suggestions_are_reported_once() {
        let mut a = TurnAssembler::new();
        let update = r#"{"type":1,"target":"update","arguments":[{"messages":[{"author":"bot","messageType":"InternalSuggestions","suggestedResponses":[{"text":"Make it shorter"},{"text":" Turn this into a list "}]}]}]}"#;
        assert_eq!(
            a.feed(&frame(update)),
            vec![ChatEvent::Suggestions(vec!["Make it shorter".into(), "Turn this into a list".into()])]
        );
        assert_eq!(a.feed(&frame(update)), vec![]);
    }

    #[test]
    fn throttling_reports_turns() {
        let mut a = TurnAssembler::new();
        let e = a.feed(&frame(
            r#"{"type":2,"item":{"throttling":{"numUserMessagesInConversation":3,"maxNumUserMessagesInConversation":30},"result":{"value":"Success"}}}"#,
        ));
        assert_eq!(
            e,
            vec![
                ChatEvent::Turns { used: 3, max: 30 },
                ChatEvent::TurnCompleted { error: None },
            ]
        );
    }
}
