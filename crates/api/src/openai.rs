//! OpenAI request types and turning a message list into one Copilot prompt.

use serde::Deserialize;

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
}

#[derive(Debug, Clone, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    #[serde(default)]
    pub content: Option<MessageContent>,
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

/// Split a message list into system text, earlier turns and the final user message.
pub fn parse_messages(messages: &[ChatMessage]) -> Result<ParsedRequest, String> {
    let Some(last) = messages.last() else {
        return Err("`messages` must not be empty".into());
    };
    if last.role != "user" {
        return Err("the last message must have role \"user\"".into());
    }
    let latest = last.text();
    let images = last.images();
    let files = last.files()?;
    if latest.trim().is_empty() && images.is_empty() && files.is_empty() {
        return Err("the last user message is empty".into());
    }

    let mut system = Vec::new();
    let mut history = Vec::new();
    for message in &messages[..messages.len() - 1] {
        let text = message.text();
        match message.role.as_str() {
            "system" | "developer" => {
                if !text.trim().is_empty() {
                    system.push(text);
                }
            }
            "user" => history.push(Turn { role: Role::User, text }),
            "assistant" => history.push(Turn { role: Role::Assistant, text }),
            // Tool messages have no Copilot equivalent; keep their text as context.
            other => history.push(Turn {
                role: Role::User,
                text: format!("[{other} output]\n{text}"),
            }),
        }
    }
    Ok(ParsedRequest {
        system: (!system.is_empty()).then(|| system.join("\n\n")),
        history,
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
    fn rejects_bad_requests() {
        assert!(parse_messages(&[]).is_err());
        assert!(parse_messages(&messages(r#"[{"role":"assistant","content":"x"}]"#)).is_err());
        assert!(parse_messages(&messages(r#"[{"role":"user","content":"  "}]"#)).is_err());
    }
}
