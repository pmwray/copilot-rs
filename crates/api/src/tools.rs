//! Tool calling on top of a chat model that has none.
//!
//! Consumer Copilot can't call tools, so the tools are described in the prompt
//! and Copilot asks for one by writing a fenced block:
//!
//! ````text
//! ```tool_call
//! {"name": "read_file", "arguments": {"path": "notes.txt"}}
//! ```
//! ````
//!
//! The caller (the window, or a program using the API) runs the tool and sends
//! the result back as the next message. Copilot sometimes refuses ("I can't run
//! commands"); it then gets one follow-up making clear it only has to format the
//! call for the agent, which is usually enough.

use serde_json::{Map, Value, json};

/// A tool Copilot may call: a name, what it does, and a JSON Schema for its
/// arguments (as in OpenAI's `function` tools and MCP's `inputSchema`).
#[derive(Debug, Clone, PartialEq)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

/// A tool call found in a reply.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolCall {
    pub name: String,
    pub arguments: Value,
}

/// Which tools Copilot must use (OpenAI's `tool_choice`).
#[derive(Debug, Clone, PartialEq, Default)]
pub enum ToolChoice {
    /// It may call tools or answer.
    #[default]
    Auto,
    /// It must call at least one.
    Required,
    /// It must call this one.
    Named(String),
}

/// A reply split into its prose and its tool calls.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ParsedReply {
    pub text: String,
    pub calls: Vec<ToolCall>,
}

/// The language name on a tool call's fence.
pub const FENCE_LANG: &str = "tool_call";

/// The instructions that go before the conversation when tools are offered.
pub fn instructions(tools: &[ToolSpec], choice: &ToolChoice) -> String {
    let mut out = String::from(
        "You are working with an agent that runs tools on the user's computer. You don't run \
         anything yourself and you don't need to: when a tool would help, write a tool call and \
         the agent runs it, then sends you the result in its next message.\n\n\
         To call a tool, write a fenced code block marked tool_call holding one JSON object:\n\n\
         ```tool_call\n{\"name\": \"<tool name>\", \"arguments\": {<arguments>}}\n```\n\n\
         - Use only the tools below, with arguments that match their parameters.\n\
         - You may write a short sentence first. Use several blocks to call several tools at once.\n\
         - After the tool calls, stop and wait for the results. Never make results up.\n\
         - When you have what you need, answer normally, without a tool_call block.\n",
    );
    match choice {
        ToolChoice::Auto => {}
        ToolChoice::Required => out.push_str("- Your next reply must call at least one tool.\n"),
        ToolChoice::Named(name) => {
            out.push_str(&format!("- Your next reply must call the {name} tool.\n"))
        }
    }
    out.push_str("\nTools:\n");
    for tool in tools {
        out.push_str(&format!("\n### {}\n", tool.name));
        let description = tool.description.trim();
        if !description.is_empty() {
            out.push_str(description);
            out.push('\n');
        }
        let parameters = compact_schema(&tool.parameters);
        out.push_str(&format!("Parameters: {parameters}\n"));
    }
    out
}

/// The schema without the noise that costs characters and tells Copilot nothing.
fn compact_schema(schema: &Value) -> String {
    fn strip(value: &Value) -> Value {
        match value {
            Value::Object(map) => Value::Object(
                map.iter()
                    .filter(|(key, _)| !matches!(key.as_str(), "$schema" | "additionalProperties" | "title"))
                    .map(|(key, value)| (key.clone(), strip(value)))
                    .collect(),
            ),
            Value::Array(items) => Value::Array(items.iter().map(strip).collect()),
            other => other.clone(),
        }
    }
    match schema {
        Value::Null => "{}".into(),
        schema => strip(schema).to_string(),
    }
}

/// The follow-up sent when Copilot refuses to call a tool.
pub fn nudge() -> String {
    "To be clear, you aren't being asked to execute anything yourself. Just write the tool call, \
     formatted exactly as described (a fenced code block marked tool_call holding the JSON), so I \
     can pass it to the agent and it will execute it. I'll send you the result."
        .to_string()
}

/// Whether a reply without tool calls reads as a refusal to use them.
pub fn is_refusal(reply: &str) -> bool {
    let text = reply.to_lowercase().replace(['\u{2019}', '\u{2018}'], "'");
    const PHRASES: &[&str] = &[
        "can't execute",
        "cannot execute",
        "can't run",
        "cannot run",
        "unable to execute",
        "unable to run",
        "not able to execute",
        "not able to run",
        "can't directly",
        "cannot directly",
        "can't access your",
        "cannot access your",
        "unable to access",
        "don't have access to your",
        "do not have access to your",
        "don't have the ability",
        "do not have the ability",
        "can't call tools",
        "cannot call tools",
        "can't use tools",
        "can't interact with your",
        "cannot interact with your",
        "can't perform actions",
        "no ability to execute",
    ];
    PHRASES.iter().any(|phrase| text.contains(phrase))
}

/// Whether a reply needs the follow-up: no calls, and a refusal (or a call
/// was required).
pub fn needs_nudge(reply: &ParsedReply, choice: &ToolChoice) -> bool {
    reply.calls.is_empty() && (is_refusal(&reply.text) || *choice != ToolChoice::Auto)
}

/// Find the tool calls in a reply. `known` are the tools on offer: a JSON
/// object outside a `tool_call` fence counts only if it names one of them.
pub fn parse(reply: &str, known: &[ToolSpec]) -> ParsedReply {
    let is_known = |name: &str| known.iter().any(|tool| tool.name == name);
    let mut calls = Vec::new();
    let mut text = String::new();

    // Fenced blocks first.
    let mut rest = reply;
    let mut found_fenced = false;
    while let Some(block) = next_fence(rest) {
        let mut taken = Vec::new();
        if let Ok(value) = serde_json::from_str::<Value>(block.body.trim()) {
            collect_calls(&value, &mut taken);
        }
        let labelled = block.lang.eq_ignore_ascii_case(FENCE_LANG)
            || block.lang.eq_ignore_ascii_case("tool-call")
            || block.lang.eq_ignore_ascii_case("toolcall");
        taken.retain(|call| labelled || is_known(&call.name));
        text.push_str(&rest[..block.start]);
        if taken.is_empty() {
            text.push_str(&rest[block.start..block.end]);
        } else {
            found_fenced = true;
            calls.extend(taken);
        }
        rest = &rest[block.end..];
    }
    text.push_str(rest);

    // Copilot sometimes writes the JSON without a fence.
    if !found_fenced && !known.is_empty() {
        let source = std::mem::take(&mut text);
        let mut kept = String::new();
        let mut index = 0;
        while index < source.len() {
            let Some(offset) = source[index..].find('{') else {
                break;
            };
            let start = index + offset;
            let mut stream = serde_json::Deserializer::from_str(&source[start..]).into_iter::<Value>();
            let mut taken = Vec::new();
            let mut end = start + 1;
            if let Some(Ok(value)) = stream.next() {
                collect_calls(&value, &mut taken);
                taken.retain(|call| is_known(&call.name));
                if !taken.is_empty() {
                    end = start + stream.byte_offset();
                }
            }
            if taken.is_empty() {
                kept.push_str(&source[index..start + 1]);
            } else {
                kept.push_str(&source[index..start]);
                calls.extend(taken);
            }
            index = end;
        }
        kept.push_str(&source[index.min(source.len())..]);
        text = kept;
    }

    ParsedReply {
        text: tidy(&text),
        calls,
    }
}

/// Collapse the blank lines left where blocks were taken out.
fn tidy(text: &str) -> String {
    let mut out = String::new();
    let mut blank = 0;
    for line in text.trim().lines() {
        if line.trim().is_empty() {
            blank += 1;
            if blank > 1 {
                continue;
            }
        } else {
            blank = 0;
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out.trim_end().to_string()
}

/// Tool calls in a parsed JSON value: one call, a list, or a wrapper.
fn collect_calls(value: &Value, out: &mut Vec<ToolCall>) {
    match value {
        Value::Array(items) => items.iter().for_each(|item| collect_calls(item, out)),
        Value::Object(map) => {
            for wrapper in ["tool_call", "tool_calls", "tool_use"] {
                if let Some(inner) = map.get(wrapper) {
                    collect_calls(inner, out);
                    return;
                }
            }
            if let Some(call) = call_from(map) {
                out.push(call);
            }
        }
        _ => {}
    }
}

fn call_from(map: &Map<String, Value>) -> Option<ToolCall> {
    let function = map.get("function").and_then(Value::as_object);
    let name = ["name", "tool", "tool_name"]
        .iter()
        .find_map(|key| map.get(*key).and_then(Value::as_str))
        .or_else(|| map.get("function").and_then(Value::as_str))
        .or_else(|| function.and_then(|f| f.get("name")).and_then(Value::as_str))?
        .trim()
        .to_string();
    if name.is_empty() {
        return None;
    }
    let arguments = ["arguments", "parameters", "args", "input"]
        .iter()
        .find_map(|key| map.get(*key))
        .or_else(|| function.and_then(|f| f.get("arguments")))
        .cloned()
        .unwrap_or_else(|| json!({}));
    // Arguments are sometimes JSON inside a string, as OpenAI sends them.
    let arguments = match arguments {
        Value::String(text) => serde_json::from_str(&text).unwrap_or(Value::String(text)),
        Value::Null => json!({}),
        other => other,
    };
    Some(ToolCall { name, arguments })
}

struct Fence<'a> {
    /// Byte range of the whole block, fences included.
    start: usize,
    end: usize,
    lang: &'a str,
    body: &'a str,
}

/// The next fenced code block in `text`.
fn next_fence(text: &str) -> Option<Fence<'_>> {
    let mut offset = 0;
    let mut open: Option<(usize, char, usize, &str, usize)> = None;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_start_matches(' ');
        let indent = line.len() - trimmed.len();
        let fence_char = trimmed.chars().next().filter(|c| *c == '`' || *c == '~');
        if let (Some(c), true) = (fence_char, indent <= 3) {
            let run = trimmed.chars().take_while(|x| *x == c).count();
            if run >= 3 {
                match open {
                    None => {
                        let lang = trimmed[run..].trim();
                        if !(c == '`' && lang.contains('`')) {
                            let lang = lang.split_whitespace().next().unwrap_or("");
                            open = Some((offset, c, run, lang, offset + line.len()));
                        }
                    }
                    Some((start, oc, orun, lang, body_start))
                        if c == oc && run >= orun && trimmed[run..].trim().is_empty() =>
                    {
                        return Some(Fence {
                            start,
                            end: offset + line.len(),
                            lang,
                            body: &text[body_start..offset],
                        });
                    }
                    _ => {}
                }
            }
        }
        offset += line.len();
    }
    // An unclosed fence (Copilot stopped early) still holds a call.
    open.map(|(start, _, _, lang, body_start)| Fence {
        start,
        end: text.len(),
        lang,
        body: &text[body_start..],
    })
}

/// A reply with tool calls, written the way Copilot is asked to write them, so
/// the transcript reads the same whoever composes it.
pub fn render_assistant(text: &str, calls: &[ToolCall]) -> String {
    let mut out = text.trim().to_string();
    for call in calls {
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        let body = json!({ "name": call.name, "arguments": call.arguments });
        out.push_str(&format!("```{FENCE_LANG}\n{body}\n```"));
    }
    out
}

/// One tool's outcome, as sent back to Copilot.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolResult {
    pub name: String,
    pub content: String,
}

/// The message that hands tool results back to Copilot.
pub fn render_results(results: &[ToolResult]) -> String {
    let mut out = String::from("Tool results from the agent:\n");
    for result in results {
        let content = result.content.trim_end();
        let fence = longest_backtick_run(content).max(2) + 1;
        let fence = "`".repeat(fence);
        out.push_str(&format!("\n### {}\n{fence}text\n{content}\n{fence}\n", result.name));
    }
    out.push_str("\nCarry on: call more tools if you need to, or answer the user.");
    out
}

fn longest_backtick_run(text: &str) -> usize {
    let mut longest = 0;
    let mut run = 0;
    for c in text.chars() {
        if c == '`' {
            run += 1;
            longest = longest.max(run);
        } else {
            run = 0;
        }
    }
    longest
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tools() -> Vec<ToolSpec> {
        vec![
            ToolSpec {
                name: "read_file".into(),
                description: "Read a file.".into(),
                parameters: json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"],"additionalProperties":false}),
            },
            ToolSpec {
                name: "run_script".into(),
                description: "Run a script.".into(),
                parameters: json!({"type":"object"}),
            },
        ]
    }

    #[test]
    fn fenced_calls_are_found_and_taken_out() {
        let reply = "Let me look.\n\n```tool_call\n{\"name\": \"read_file\", \"arguments\": {\"path\": \"a.txt\"}}\n```\n\n```tool_call\n{\"name\":\"run_script\",\"arguments\":\"{\\\"script\\\":\\\"ls\\\"}\"}\n```";
        let parsed = parse(reply, &tools());
        assert_eq!(parsed.text, "Let me look.");
        assert_eq!(
            parsed.calls,
            vec![
                ToolCall { name: "read_file".into(), arguments: json!({"path":"a.txt"}) },
                ToolCall { name: "run_script".into(), arguments: json!({"script":"ls"}) },
            ]
        );
    }

    #[test]
    fn unlabelled_and_bare_json_count_when_they_name_a_tool() {
        // The page can lose the fence's language: a known name is enough.
        let parsed = parse("```\n{\"tool\":\"read_file\",\"parameters\":{\"path\":\"b\"}}\n```", &tools());
        assert_eq!(parsed.calls[0].arguments, json!({"path":"b"}));
        // No fence at all.
        let parsed = parse("Sure: {\"name\": \"read_file\", \"arguments\": {\"path\": \"c\"}} done", &tools());
        assert_eq!(parsed.calls.len(), 1);
        assert_eq!(parsed.text, "Sure:  done");
        // Other JSON is left alone.
        let reply = "Here is JSON:\n\n```json\n{\"name\": \"Ada\", \"age\": 3}\n```";
        let parsed = parse(reply, &tools());
        assert!(parsed.calls.is_empty());
        assert_eq!(parsed.text, reply);
        // OpenAI's own shape, in a list.
        let parsed = parse(
            "```tool_call\n[{\"function\":{\"name\":\"run_script\",\"arguments\":\"{}\"}}]\n```",
            &tools(),
        );
        assert_eq!(parsed.calls[0].name, "run_script");
    }

    #[test]
    fn refusals_get_a_nudge() {
        let refusal = parse("I'm sorry, but I can\u{2019}t run commands on your computer.", &tools());
        assert!(needs_nudge(&refusal, &ToolChoice::Auto));
        let answer = parse("The file says hello.", &tools());
        assert!(!needs_nudge(&answer, &ToolChoice::Auto));
        assert!(needs_nudge(&answer, &ToolChoice::Required));
        let call = parse("```tool_call\n{\"name\":\"read_file\",\"arguments\":{}}\n```", &tools());
        assert!(!needs_nudge(&call, &ToolChoice::Required));
        assert!(nudge().contains("tool_call"));
    }

    #[test]
    fn rendered_calls_parse_back() {
        let calls = vec![ToolCall { name: "read_file".into(), arguments: json!({"path":"x"}) }];
        let text = render_assistant("Checking.", &calls);
        let parsed = parse(&text, &tools());
        assert_eq!(parsed.calls, calls);
        assert_eq!(parsed.text, "Checking.");
    }

    #[test]
    fn instructions_and_results() {
        let text = instructions(&tools(), &ToolChoice::Named("read_file".into()));
        assert!(text.contains("### read_file\nRead a file.\nParameters: {"));
        assert!(!text.contains("additionalProperties"));
        assert!(text.contains("must call the read_file tool"));
        let results = render_results(&[ToolResult { name: "run_script".into(), content: "```x```".into() }]);
        assert!(results.contains("````text\n```x```\n````"));
    }
}
