//! OpenAI request types and turning a message list into one Copilot prompt.

use serde::Deserialize;
use serde_json::Value;

use crate::tools::{self, ToolCall, ToolChoice, ToolResult, ToolSpec};
use crate::{ImageInput, Role, Turn};

#[derive(Debug, Deserialize)]
pub struct ChatCompletionRequest {
    #[serde(default)]
    pub model: Option<String>,
    pub messages: Vec<ChatMessage>,
    #[serde(default)]
    pub stream: bool,
    /// Extension: requests with the same session id share a Copilot tab.
    #[serde(default)]
    pub session_id: Option<String>,
    /// Extension: continue this saved Copilot conversation.
    #[serde(default)]
    pub conversation_id: Option<String>,
    /// Function tools the caller can run (`{"type":"function","function":{…}}`).
    #[serde(default)]
    pub tools: Vec<ToolDef>,
    /// `"auto"`, `"none"`, `"required"` or `{"type":"function","function":{"name":…}}`.
    #[serde(default)]
    pub tool_choice: Option<Value>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ToolDef {
    #[serde(default, rename = "type")]
    pub kind: Option<String>,
    #[serde(default)]
    pub function: Option<FunctionDef>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct FunctionDef {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub parameters: Option<Value>,
}

impl ChatCompletionRequest {
    /// The tools on offer and which must be used; none when `tool_choice` is "none".
    pub fn tool_specs(&self) -> (Vec<ToolSpec>, ToolChoice) {
        let choice = match &self.tool_choice {
            Some(Value::String(s)) if s == "none" => return (Vec::new(), ToolChoice::Auto),
            Some(Value::String(s)) if s == "required" || s == "any" => ToolChoice::Required,
            Some(Value::Object(map)) => map
                .get("function")
                .and_then(|f| f.get("name"))
                .or_else(|| map.get("name"))
                .and_then(Value::as_str)
                .map(|name| ToolChoice::Named(name.to_string()))
                .unwrap_or_default(),
            _ => ToolChoice::Auto,
        };
        let specs = self
            .tools
            .iter()
            .filter(|tool| tool.kind.as_deref().is_none_or(|kind| kind == "function"))
            .filter_map(|tool| tool.function.as_ref())
            .map(|function| ToolSpec {
                name: function.name.clone(),
                description: function.description.clone().unwrap_or_default(),
                parameters: function.parameters.clone().unwrap_or(Value::Null),
            })
            .collect();
        (specs, choice)
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    #[serde(default)]
    pub content: Option<MessageContent>,
    /// Tools an assistant message called.
    #[serde(default)]
    pub tool_calls: Option<Vec<MessageToolCall>>,
    /// The call a `tool` message answers.
    #[serde(default)]
    pub tool_call_id: Option<String>,
    /// The tool's name, on a `tool` (or legacy `function`) message.
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MessageToolCall {
    #[serde(default)]
    pub id: Option<String>,
    pub function: FunctionCall,
}

#[derive(Debug, Clone, Deserialize)]
pub struct FunctionCall {
    pub name: String,
    /// A JSON string, as OpenAI sends it (an object is accepted too).
    #[serde(default)]
    pub arguments: Value,
}

impl MessageToolCall {
    fn to_call(&self) -> ToolCall {
        let arguments = match &self.function.arguments {
            Value::String(text) if text.trim().is_empty() => Value::Object(Default::default()),
            Value::String(text) => serde_json::from_str(text).unwrap_or(Value::String(text.clone())),
            Value::Null => Value::Object(Default::default()),
            other => other.clone(),
        };
        ToolCall {
            name: self.function.name.clone(),
            arguments,
        }
    }
}

/// `content` is either a string or an array of typed parts.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum MessageContent {
    Text(String),
    Parts(Vec<ContentPart>),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentPart {
    Text { text: String },
    ImageUrl { image_url: ImageUrl },
    /// OpenAI Chat Completions file input: `{"type":"file","file":{...}}`.
    File { file: FileData },
    /// Responses-API style: `{"type":"input_file","filename":…,"file_data":…}`.
    InputFile(FileData),
    #[serde(other)]
    Unsupported,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ImageUrl {
    pub url: String,
}

/// A document sent inline: `file_data` is a `data:<mime>;base64,` URL or bare base64.
#[derive(Debug, Clone, Deserialize)]
pub struct FileData {
    #[serde(default)]
    pub filename: Option<String>,
    #[serde(default)]
    pub file_data: Option<String>,
    /// Uploaded-file ids aren't supported (there is no /v1/files); kept to explain that.
    #[serde(default)]
    pub file_id: Option<String>,
}

impl ChatMessage {
    pub fn text(&self) -> String {
        match &self.content {
            None => String::new(),
            Some(MessageContent::Text(text)) => text.clone(),
            Some(MessageContent::Parts(parts)) => parts
                .iter()
                .filter_map(|part| match part {
                    ContentPart::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n"),
        }
    }

    /// Images given as `data:<mime>;base64,<data>` URLs. Remote URLs are skipped.
    pub fn images(&self) -> Vec<ImageInput> {
        let Some(MessageContent::Parts(parts)) = &self.content else {
            return Vec::new();
        };
        parts
            .iter()
            .filter_map(|part| match part {
                ContentPart::ImageUrl { image_url } => parse_data_url(&image_url.url),
                _ => None,
            })
            .enumerate()
            .map(|(index, (mime, data))| {
                let ext = mime.rsplit('/').next().unwrap_or("bin").replace("jpeg", "jpg");
                ImageInput {
                    name: format!("image-{}.{ext}", index + 1),
                    mime,
                    data,
                }
            })
            .collect()
    }

    /// Documents sent as `file` or `input_file` parts.
    pub fn files(&self) -> Result<Vec<ImageInput>, String> {
        let Some(MessageContent::Parts(parts)) = &self.content else {
            return Ok(Vec::new());
        };
        let mut files = Vec::new();
        for part in parts {
            let (ContentPart::File { file } | ContentPart::InputFile(file)) = part else {
                continue;
            };
            let index = files.len() + 1;
            let Some(data) = file.file_data.as_deref().filter(|d| !d.trim().is_empty()) else {
                return Err(if file.file_id.is_some() {
                    "file parts must carry `file_data` (a data: URL or base64); `file_id` isn't supported".into()
                } else {
                    format!("file part {index} has no `file_data`")
                });
            };
            let name = file
                .filename
                .clone()
                .filter(|n| !n.trim().is_empty())
                .unwrap_or_else(|| format!("document-{index}"));
            let (mime, data) = match parse_data_url(data) {
                Some(parsed) => parsed,
                None if data.starts_with("data:") => {
                    return Err(format!("file part {index} has a data: URL that isn't base64"));
                }
                None => ("application/octet-stream".to_string(), data.trim().to_string()),
            };
            files.push(ImageInput { name, mime, data });
        }
        Ok(files)
    }
}

fn parse_data_url(url: &str) -> Option<(String, String)> {
    let rest = url.strip_prefix("data:")?;
    let (meta, data) = rest.split_once(',')?;
    let mime = meta.strip_suffix(";base64")?;
    Some((mime.to_string(), data.to_string()))
}

/// The parts of a request the app needs.
pub struct ParsedRequest {
    pub system: Option<String>,
    pub history: Vec<Turn>,
    pub latest: String,
    pub images: Vec<ImageInput>,
    pub files: Vec<ImageInput>,
}

fn is_tool_role(role: &str) -> bool {
    matches!(role, "tool" | "function")
}

/// Split a message list into system text, earlier turns and the final message.
///
/// Tool calls and results become text in the format Copilot is asked to use
/// ([`tools`]), so a conversation reads the same however it was built. A run of
/// `tool` messages is one user turn; the list may end with one (the caller has
/// run the tools Copilot asked for), and the results are then the message sent.
pub fn parse_messages(messages: &[ChatMessage]) -> Result<ParsedRequest, String> {
    let Some(last) = messages.last() else {
        return Err("`messages` must not be empty".into());
    };
    if last.role != "user" && !is_tool_role(&last.role) {
        return Err("the last message must have role \"user\" or \"tool\"".into());
    }

    // Tool names by call id, to label results that only carry the id.
    let mut call_names = std::collections::HashMap::new();
    for message in messages {
        for call in message.tool_calls.iter().flatten() {
            if let Some(id) = &call.id {
                call_names.insert(id.clone(), call.function.name.clone());
            }
        }
    }
    let result_of = |message: &ChatMessage| ToolResult {
        name: message
            .name
            .clone()
            .or_else(|| message.tool_call_id.as_ref().and_then(|id| call_names.get(id).cloned()))
            .unwrap_or_else(|| "tool".into()),
        content: message.text(),
    };

    // Group the messages into turns: a run of tool messages becomes one.
    let mut system = Vec::new();
    let mut turns: Vec<(Turn, Option<&ChatMessage>)> = Vec::new();
    let mut index = 0;
    while index < messages.len() {
        let message = &messages[index];
        let text = message.text();
        match message.role.as_str() {
            "system" | "developer" => {
                if !text.trim().is_empty() {
                    system.push(text);
                }
            }
            "user" => turns.push((Turn { role: Role::User, text }, Some(message))),
            "assistant" => {
                let calls: Vec<ToolCall> =
                    message.tool_calls.iter().flatten().map(MessageToolCall::to_call).collect();
                let text = if calls.is_empty() { text } else { tools::render_assistant(&text, &calls) };
                turns.push((Turn { role: Role::Assistant, text }, None));
            }
            role if is_tool_role(role) => {
                let mut results = Vec::new();
                while index < messages.len() && is_tool_role(&messages[index].role) {
                    results.push(result_of(&messages[index]));
                    index += 1;
                }
                let text = tools::render_results(&results);
                turns.push((Turn { role: Role::User, text }, None));
                continue;
            }
            other => turns.push((
                Turn {
                    role: Role::User,
                    text: format!("[{other} output]\n{text}"),
                },
                None,
            )),
        }
        index += 1;
    }

    let Some((latest_turn, latest_message)) = turns.pop() else {
        return Err("the last message is empty".into());
    };
    let latest = latest_turn.text;
    let (images, files) = match latest_message {
        Some(message) => (message.images(), message.files()?),
        None => (Vec::new(), Vec::new()),
    };
    if latest.trim().is_empty() && images.is_empty() && files.is_empty() {
        return Err("the last user message is empty".into());
    }
    Ok(ParsedRequest {
        system: (!system.is_empty()).then(|| system.join("\n\n")),
        history: turns.into_iter().map(|(turn, _)| turn).collect(),
        latest,
        images,
        files,
    })
}

/// Fold system instructions and earlier turns into a single message for a fresh
/// Copilot conversation. With nothing to fold in, the latest message is sent as is.
pub fn compose_prompt(system: Option<&str>, history: &[Turn], latest: &str) -> String {
    if system.is_none() && history.is_empty() {
        return latest.to_string();
    }
    // Blank lines and a rule keep the client's instructions visibly apart from
    // what the user typed.
    const RULE: &str = "\n\n---\n\n";
    let mut prompt = String::new();
    if let Some(system) = system {
        prompt.push_str("Follow these instructions for this conversation:\n\n");
        prompt.push_str(system.trim());
        prompt.push_str(RULE);
    }
    if !history.is_empty() {
        prompt.push_str("Here is the conversation so far:\n\n");
        for turn in history {
            let who = match turn.role {
                Role::User => "User",
                Role::Assistant => "Assistant",
            };
            prompt.push_str(&format!("{who}: {}\n\n", turn.text.trim()));
        }
        prompt.push_str("---\n\nReply to the user's latest message:\n\n");
    } else if system.is_some() {
        prompt.push_str("The user's message:\n\n");
    }
    prompt.push_str(latest.trim());
    prompt
}

#[cfg(test)]
mod tests {
    use super::*;

    fn messages(json: &str) -> Vec<ChatMessage> {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn single_user_message_passes_through() {
        let parsed = parse_messages(&messages(r#"[{"role":"user","content":"hello"}]"#)).unwrap();
        assert_eq!(parsed.latest, "hello");
        assert!(parsed.history.is_empty());
        assert_eq!(compose_prompt(None, &parsed.history, &parsed.latest), "hello");
    }

    #[test]
    fn system_and_history_are_folded_in() {
        let parsed = parse_messages(&messages(
            r#"[{"role":"system","content":"Be brief."},
                {"role":"user","content":"Hi"},
                {"role":"assistant","content":"Hello!"},
                {"role":"user","content":"What is 2+2?"}]"#,
        ))
        .unwrap();
        assert_eq!(parsed.system.as_deref(), Some("Be brief."));
        assert_eq!(parsed.history.len(), 2);
        let prompt = compose_prompt(parsed.system.as_deref(), &parsed.history, &parsed.latest);
        assert!(prompt.starts_with("Follow these instructions"));
        assert!(prompt.contains("User: Hi\n\nAssistant: Hello!"));
        assert!(prompt.ends_with("What is 2+2?"));
    }

    #[test]
    fn instructions_are_set_apart_from_the_message() {
        let prompt = compose_prompt(Some("Be brief."), &[], "Hi there");
        assert_eq!(
            prompt,
            "Follow these instructions for this conversation:\n\nBe brief.\n\n---\n\nThe user's message:\n\nHi there"
        );
    }

    #[test]
    fn content_parts_and_data_url_images() {
        let parsed = parse_messages(&messages(
            r#"[{"role":"user","content":[
                {"type":"text","text":"What is this?"},
                {"type":"image_url","image_url":{"url":"data:image/png;base64,iVBORw0KGgo="}},
                {"type":"image_url","image_url":{"url":"https://example.com/a.png"}},
                {"type":"input_audio","input_audio":{}}
            ]}]"#,
        ))
        .unwrap();
        assert_eq!(parsed.latest, "What is this?");
        assert_eq!(parsed.images.len(), 1);
        assert_eq!(parsed.images[0].mime, "image/png");
        assert_eq!(parsed.images[0].name, "image-1.png");
        assert_eq!(parsed.images[0].data, "iVBORw0KGgo=");
    }

    #[test]
    fn file_parts_become_documents() {
        let parsed = parse_messages(&messages(
            r#"[{"role":"user","content":[
                {"type":"text","text":"Summarise these"},
                {"type":"file","file":{"filename":"plan.docx","file_data":"data:application/vnd.openxmlformats-officedocument.wordprocessingml.document;base64,UEsDBA=="}},
                {"type":"input_file","filename":"notes.md","file_data":"IyBOb3Rlcw=="}
            ]}]"#,
        ))
        .unwrap();
        assert_eq!(parsed.files.len(), 2);
        assert_eq!(parsed.files[0].name, "plan.docx");
        assert!(parsed.files[0].mime.contains("wordprocessingml"));
        assert_eq!(parsed.files[0].data, "UEsDBA==");
        assert_eq!(parsed.files[1].name, "notes.md");
        assert_eq!(parsed.files[1].mime, "application/octet-stream");
        assert_eq!(parsed.files[1].data, "IyBOb3Rlcw==");
        // A document alone is enough for a request.
        let only = parse_messages(&messages(
            r#"[{"role":"user","content":[{"type":"input_file","filename":"a.txt","file_data":"aGk="}]}]"#,
        ));
        assert!(only.is_ok());
        let by_id = parse_messages(&messages(
            r#"[{"role":"user","content":[{"type":"file","file":{"file_id":"file-123"}}]}]"#,
        ));
        assert!(by_id.err().unwrap().contains("file_id"));
    }

    #[test]
    fn tool_calls_and_results_become_text() {
        let parsed = parse_messages(&messages(
            r#"[{"role":"user","content":"What's in a.txt?"},
                {"role":"assistant","content":null,"tool_calls":[{"id":"call_1","type":"function","function":{"name":"read_file","arguments":"{\"path\":\"a.txt\"}"}}]},
                {"role":"tool","tool_call_id":"call_1","content":"hello"},
                {"role":"tool","tool_call_id":"call_9","name":"run_script","content":"ok"}]"#,
        ))
        .unwrap();
        assert_eq!(parsed.history.len(), 2);
        let known = [ToolSpec {
            name: "read_file".into(),
            description: String::new(),
            parameters: Value::Null,
        }];
        let call = tools::parse(&parsed.history[1].text, &known);
        assert_eq!(call.calls[0].name, "read_file");
        assert_eq!(call.calls[0].arguments["path"], "a.txt");
        // Both results are the message sent, named by the call they answer.
        assert!(parsed.latest.starts_with("Tool results from the agent:\n\n### read_file\n"));
        assert!(parsed.latest.contains("hello") && parsed.latest.contains("### run_script"));
    }

    #[test]
    fn tool_choice_and_specs() {
        let request: ChatCompletionRequest = serde_json::from_str(
            r#"{"messages":[{"role":"user","content":"hi"}],
                "tools":[{"type":"function","function":{"name":"f","description":"F.","parameters":{"type":"object"}}}],
                "tool_choice":{"type":"function","function":{"name":"f"}}}"#,
        )
        .unwrap();
        let (specs, choice) = request.tool_specs();
        assert_eq!(specs[0].name, "f");
        assert_eq!(choice, ToolChoice::Named("f".into()));
        let none: ChatCompletionRequest = serde_json::from_str(
            r#"{"messages":[],"tools":[{"type":"function","function":{"name":"f"}}],"tool_choice":"none"}"#,
        )
        .unwrap();
        assert!(none.tool_specs().0.is_empty());
    }

    #[test]
    fn rejects_bad_requests() {
        assert!(parse_messages(&[]).is_err());
        assert!(parse_messages(&messages(r#"[{"role":"assistant","content":"x"}]"#)).is_err());
        assert!(parse_messages(&messages(r#"[{"role":"user","content":"  "}]"#)).is_err());
    }
}
