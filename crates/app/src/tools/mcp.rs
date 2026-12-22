//! A small MCP client for local servers started as programs (the stdio
//! transport): newline-delimited JSON-RPC 2.0 on the program's stdin/stdout.
//! It does what the app needs: initialize, list the tools, call them.

use std::collections::HashMap;
use std::io::{BufRead as _, BufReader, Write as _};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};

use super::ToolOutput;

const PROTOCOL_VERSION: &str = "2025-06-18";
const START_TIMEOUT: Duration = Duration::from_secs(60);
const CALL_TIMEOUT: Duration = Duration::from_secs(300);

/// One entry of `mcpServers` (the format Claude, VS Code and Cursor use).
#[derive(Debug, Clone, Deserialize)]
pub struct ServerConfig {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub disabled: bool,
}

#[derive(Debug, Clone)]
pub struct McpTool {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

pub struct McpServer {
    pub name: String,
    pub tools: Vec<McpTool>,
    child: Child,
    stdin: Arc<Mutex<ChildStdin>>,
    responses: flume::Receiver<Value>,
    next_id: u64,
}

impl McpServer {
    /// Start the server and list its tools.
    pub fn start(name: &str, config: &ServerConfig, workspace: &std::path::Path) -> Result<Self, String> {
        let program = super::find_program(&config.command).unwrap_or_else(|| config.command.clone().into());
        let mut command = Command::new(&program);
        command
            .args(&config.args)
            .envs(&config.env)
            .current_dir(config.cwd.as_deref().map(std::path::PathBuf::from).unwrap_or_else(|| workspace.to_path_buf()))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        let mut child = command
            .spawn()
            .map_err(|e| format!("couldn't start {}: {e}", config.command))?;
        let stdin = Arc::new(Mutex::new(child.stdin.take().ok_or("no stdin")?));
        let stdout = child.stdout.take().ok_or("no stdout")?;
        let stderr = child.stderr.take().ok_or("no stderr")?;

        // Server log lines go to our log.
        let label = name.to_string();
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                log::info!("MCP {label}: {line}");
            }
        });
        // Responses go to the caller; requests from the server get an answer.
        let (responses_tx, responses) = flume::unbounded();
        let writer = stdin.clone();
        let label = name.to_string();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let Ok(message) = serde_json::from_str::<Value>(&line) else {
                    log::info!("MCP {label} (not JSON): {line}");
                    continue;
                };
                match (message.get("method"), message.get("id")) {
                    (Some(method), Some(id)) => {
                        // ping is all a client must answer; other requests are declined.
                        let reply = if method == "ping" {
                            json!({ "jsonrpc": "2.0", "id": id, "result": {} })
                        } else {
                            json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": "not supported" } })
                        };
                        if let Ok(mut stdin) = writer.lock() {
                            let _ = writeln!(stdin, "{reply}");
                            let _ = stdin.flush();
                        }
                    }
                    (Some(_), None) => {} // a notification
                    _ => {
                        if responses_tx.send(message).is_err() {
                            break;
                        }
                    }
                }
            }
        });

        let mut server = Self {
            name: name.to_string(),
            tools: Vec::new(),
            child,
            stdin,
            responses,
            next_id: 1,
        };
        server.request(
            "initialize",
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": { "name": "copilot-rs", "version": env!("CARGO_PKG_VERSION") }
            }),
            START_TIMEOUT,
        )?;
        server.notify("notifications/initialized", json!({}))?;
        let mut cursor: Option<String> = None;
        loop {
            let params = match &cursor {
                Some(cursor) => json!({ "cursor": cursor }),
                None => json!({}),
            };
            let result = server.request("tools/list", params, START_TIMEOUT)?;
            for tool in result.get("tools").and_then(Value::as_array).into_iter().flatten() {
                let Some(name) = tool.get("name").and_then(Value::as_str) else {
                    continue;
                };
                server.tools.push(McpTool {
                    name: name.to_string(),
                    description: tool.get("description").and_then(Value::as_str).unwrap_or("").to_string(),
                    input_schema: tool.get("inputSchema").cloned().unwrap_or(Value::Null),
                });
            }
            cursor = result.get("nextCursor").and_then(Value::as_str).map(str::to_string);
            if cursor.is_none() {
                break;
            }
        }
        Ok(server)
    }

    fn send(&self, message: Value) -> Result<(), String> {
        let mut stdin = self.stdin.lock().map_err(|_| "server pipe is broken")?;
        writeln!(stdin, "{message}").map_err(|e| format!("{} stopped: {e}", self.name))?;
        stdin.flush().map_err(|e| format!("{} stopped: {e}", self.name))
    }

    fn notify(&self, method: &str, params: Value) -> Result<(), String> {
        self.send(json!({ "jsonrpc": "2.0", "method": method, "params": params }))
    }

    fn request(&mut self, method: &str, params: Value, timeout: Duration) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))?;
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            let message = self.responses.recv_timeout(left).map_err(|e| match e {
                flume::RecvTimeoutError::Timeout => format!("{} didn't answer {method} in time", self.name),
                flume::RecvTimeoutError::Disconnected => format!("{} stopped", self.name),
            })?;
            if message.get("id").and_then(Value::as_u64) != Some(id) {
                continue; // a late answer to an earlier request
            }
            if let Some(error) = message.get("error") {
                let text = error.get("message").and_then(Value::as_str).unwrap_or("error");
                return Err(format!("{} {method}: {text}", self.name));
            }
            return Ok(message.get("result").cloned().unwrap_or(Value::Null));
        }
    }

    /// Call one of the server's tools.
    pub fn call(&mut self, tool: &str, arguments: &Value) -> ToolOutput {
        let arguments = if arguments.is_object() { arguments.clone() } else { json!({}) };
        match self.request("tools/call", json!({ "name": tool, "arguments": arguments }), CALL_TIMEOUT) {
            Err(text) => ToolOutput { ok: false, text },
            Ok(result) => ToolOutput {
                ok: !result.get("isError").and_then(Value::as_bool).unwrap_or(false),
                text: super::builtin::truncate(&result_text(&result)),
            },
        }
    }
}

impl Drop for McpServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A `tools/call` result as text: its text items, with other kinds noted.
fn result_text(result: &Value) -> String {
    let mut parts = Vec::new();
    for item in result.get("content").and_then(Value::as_array).into_iter().flatten() {
        match item.get("type").and_then(Value::as_str) {
            Some("text") => parts.push(item.get("text").and_then(Value::as_str).unwrap_or("").to_string()),
            Some("resource") => {
                let resource = item.get("resource");
                match resource.and_then(|r| r.get("text")).and_then(Value::as_str) {
                    Some(text) => parts.push(text.to_string()),
                    None => parts.push(format!(
                        "[resource {}]",
                        resource.and_then(|r| r.get("uri")).and_then(Value::as_str).unwrap_or("")
                    )),
                }
            }
            Some("resource_link") => parts.push(format!(
                "[link {}]",
                item.get("uri").and_then(Value::as_str).unwrap_or("")
            )),
            Some(kind) => parts.push(format!("[{kind} left out]")),
            None => {}
        }
    }
    if parts.is_empty() {
        if let Some(structured) = result.get("structuredContent") {
            return structured.to_string();
        }
        return "(no output)".into();
    }
    parts.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A minimal MCP server in PowerShell: one `echo` tool.
    const FAKE_SERVER: &str = r#"
$in = [Console]::In
while ($null -ne ($line = $in.ReadLine())) {
  $m = $line | ConvertFrom-Json
  if ($null -eq $m.id) { continue }
  switch ($m.method) {
    'initialize' { $r = @{ protocolVersion = '2025-06-18'; capabilities = @{ tools = @{} }; serverInfo = @{ name = 'fake'; version = '1' } } }
    'tools/list' { $r = @{ tools = @(@{ name = 'echo'; description = 'Echo text'; inputSchema = @{ type = 'object'; properties = @{ text = @{ type = 'string' } } } }) } }
    'tools/call' { $r = @{ content = @(@{ type = 'text'; text = ('echo: ' + $m.params.arguments.text) }) } }
    default { $r = @{} }
  }
  [Console]::Out.WriteLine((@{ jsonrpc = '2.0'; id = $m.id; result = $r } | ConvertTo-Json -Depth 10 -Compress))
  [Console]::Out.Flush()
}
"#;

    #[test]
    fn talks_to_a_stdio_server() {
        let utf16: Vec<u8> = FAKE_SERVER.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let encoded = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, utf16);
        let config = ServerConfig {
            command: "powershell".into(),
            args: vec!["-NoProfile".into(), "-NonInteractive".into(), "-EncodedCommand".into(), encoded],
            env: HashMap::new(),
            cwd: None,
            disabled: false,
        };
        let mut server = McpServer::start("fake", &config, &std::env::temp_dir()).unwrap();
        assert_eq!(server.tools.len(), 1);
        assert_eq!(server.tools[0].name, "echo");
        assert_eq!(server.tools[0].input_schema["properties"]["text"]["type"], "string");
        let out = server.call("echo", &json!({"text": "hi there"}));
        assert!(out.ok, "{}", out.text);
        assert_eq!(out.text, "echo: hi there");
    }

    #[test]
    fn results_become_text() {
        let result = json!({"content": [
            {"type": "text", "text": "hello"},
            {"type": "image", "data": "…", "mimeType": "image/png"},
            {"type": "resource", "resource": {"uri": "file:///a", "text": "file body"}}
        ]});
        assert_eq!(result_text(&result), "hello\n[image left out]\nfile body");
        assert_eq!(result_text(&json!({"content": [], "structuredContent": {"n": 1}})), r#"{"n":1}"#);
    }
}
