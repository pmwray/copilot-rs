//! Tools the window's chat can use: the built-in script and file tools, MCP
//! servers, and command-line programs registered in `tools.json`.

pub mod builtin;
mod mcp;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use api::tools::{ToolCall, ToolSpec};
use serde::Deserialize;
use serde_json::{Value, json};

/// What running a tool gave.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolOutput {
    pub ok: bool,
    pub text: String,
}

/// `tools.json` in the app's data folder.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolsConfig {
    /// Where relative paths start and scripts run. Default: your user folder.
    #[serde(default)]
    pub workspace: Option<String>,
    /// Offer the built-in script and file tools.
    #[serde(default = "yes")]
    pub builtin: bool,
    /// Tools that run without asking.
    #[serde(default)]
    pub always_allow: Vec<String>,
    #[serde(default)]
    pub mcp_servers: BTreeMap<String, mcp::ServerConfig>,
    /// Command-line programs offered as tools.
    #[serde(default)]
    pub commands: Vec<CliTool>,
}

fn yes() -> bool {
    true
}

/// A program offered as a tool. `{name}` in `args` is replaced by that
/// argument's value; an argument that is only `{name}` is dropped when the value
/// is missing. No shell is involved, so values can't inject commands.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CliTool {
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    /// JSON Schema for the arguments; by default each `{placeholder}` is a
    /// required string.
    #[serde(default)]
    pub parameters: Option<Value>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub timeout_seconds: Option<u64>,
}

impl CliTool {
    fn placeholders(&self) -> Vec<String> {
        let mut names = Vec::new();
        for arg in &self.args {
            let mut rest = arg.as_str();
            while let Some(start) = rest.find('{') {
                let Some(len) = rest[start + 1..].find('}') else { break };
                let name = &rest[start + 1..start + 1 + len];
                if !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_') && !names.iter().any(|n| n == name) {
                    names.push(name.to_string());
                }
                rest = &rest[start + 1 + len..];
            }
        }
        names
    }

    fn spec(&self) -> ToolSpec {
        let parameters = self.parameters.clone().unwrap_or_else(|| {
            let names = self.placeholders();
            let properties: serde_json::Map<String, Value> =
                names.iter().map(|n| (n.clone(), json!({ "type": "string" }))).collect();
            json!({ "type": "object", "properties": properties, "required": names })
        });
        let shown = std::iter::once(self.command.as_str())
            .chain(self.args.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join(" ");
        let description = if self.description.trim().is_empty() {
            format!("Runs `{shown}`.")
        } else {
            format!("{} (runs `{shown}`)", self.description.trim())
        };
        ToolSpec {
            name: self.name.clone(),
            description,
            parameters,
        }
    }

    /// The program's arguments with the call's values filled in.
    fn fill(&self, arguments: &Value) -> Vec<String> {
        let value_of = |name: &str| match arguments.get(name) {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(other) => Some(other.to_string()),
        };
        let mut out = Vec::new();
        for arg in &self.args {
            let trimmed = arg.trim();
            if trimmed.starts_with('{') && trimmed.ends_with('}') && trimmed[1..trimmed.len() - 1].chars().all(|c| c.is_alphanumeric() || c == '_') {
                if let Some(value) = value_of(&trimmed[1..trimmed.len() - 1]) {
                    out.push(value);
                }
                continue;
            }
            let mut filled = arg.clone();
            for name in self.placeholders() {
                filled = filled.replace(&format!("{{{name}}}"), &value_of(&name).unwrap_or_default());
            }
            out.push(filled);
        }
        out
    }

    fn run(&self, arguments: &Value, workspace: &Path) -> ToolOutput {
        let program = find_program(&self.command).unwrap_or_else(|| self.command.clone().into());
        let mut command = std::process::Command::new(program);
        command.args(self.fill(arguments));
        command.current_dir(
            self.cwd
                .as_deref()
                .map(|c| builtin::resolve(c, workspace))
                .unwrap_or_else(|| workspace.to_path_buf()),
        );
        let timeout = Duration::from_secs(self.timeout_seconds.unwrap_or(120).clamp(1, 600));
        match builtin::run_process(command, timeout) {
            Ok(text) => ToolOutput { ok: true, text },
            Err(text) => ToolOutput { ok: false, text },
        }
    }
}

pub fn config_path() -> PathBuf {
    webview::app_data_dir().join("tools.json")
}

/// The file written when there is none yet, as a starting point.
pub const TEMPLATE: &str = r#"{
  "workspace": null,
  "builtin": true,
  "alwaysAllow": [],
  "mcpServers": {
  },
  "commands": [
  ]
}
"#;

/// Make sure `tools.json` exists, so it can be opened and edited.
pub fn ensure_config() -> std::io::Result<PathBuf> {
    let path = config_path();
    if !path.exists() {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&path, TEMPLATE)?;
    }
    Ok(path)
}

fn load_config() -> Result<ToolsConfig, String> {
    match std::fs::read_to_string(config_path()) {
        // Notepad and PowerShell may start the file with a byte-order mark.
        Ok(text) => serde_json::from_str(text.trim_start_matches('\u{feff}')).map_err(|e| format!("tools.json: {e}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(serde_json::from_str(TEMPLATE).expect("template parses")),
        Err(e) => Err(format!("couldn't read tools.json: {e}")),
    }
}

/// Add a tool to `alwaysAllow`, keeping the rest of the file as it is.
pub fn save_always_allow(name: &str) -> Result<(), String> {
    let path = ensure_config().map_err(|e| e.to_string())?;
    let text = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
    let mut value: Value =
        serde_json::from_str(text.trim_start_matches('\u{feff}')).map_err(|e| format!("tools.json: {e}"))?;
    let list = value
        .as_object_mut()
        .ok_or("tools.json isn't an object")?
        .entry("alwaysAllow")
        .or_insert_with(|| json!([]));
    if let Some(list) = list.as_array_mut() {
        if !list.iter().any(|v| v.as_str() == Some(name)) {
            list.push(json!(name));
        }
    }
    std::fs::write(&path, serde_json::to_string_pretty(&value).unwrap_or_default()).map_err(|e| e.to_string())
}

/// Where a tool's calls go.
enum Source {
    Builtin,
    Command(usize),
    Mcp { server: usize, tool: String },
}

/// The loaded tools. MCP servers keep running while it lives.
pub struct Toolbox {
    pub workspace: PathBuf,
    pub always_allow: Vec<String>,
    /// What went wrong loading (bad config, servers that didn't start).
    pub problems: Vec<String>,
    /// One line per source, for the settings page.
    pub sources: Vec<String>,
    tools: Vec<(ToolSpec, Source)>,
    commands: Vec<CliTool>,
    servers: Vec<Mutex<mcp::McpServer>>,
}

impl Toolbox {
    /// Read `tools.json` and start its MCP servers. Blocks while they start.
    pub fn load() -> Self {
        let mut problems = Vec::new();
        let config = load_config().unwrap_or_else(|e| {
            problems.push(e);
            serde_json::from_str(TEMPLATE).expect("template parses")
        });
        let workspace = config
            .workspace
            .as_deref()
            .filter(|w| !w.trim().is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from("."));
        if !workspace.is_dir() {
            problems.push(format!("workspace folder {} doesn't exist", workspace.display()));
        }
        let mut toolbox = Self {
            workspace,
            always_allow: config.always_allow.clone(),
            problems,
            sources: Vec::new(),
            tools: Vec::new(),
            commands: Vec::new(),
            servers: Vec::new(),
        };
        if config.builtin {
            for spec in builtin::specs() {
                toolbox.tools.push((spec, Source::Builtin));
            }
            toolbox.sources.push("Built-in: run_script, read_file, write_file, edit_lines, replace_text, list_directory".into());
        }
        for command in config.commands {
            if toolbox.has(&command.name) {
                toolbox.problems.push(format!("command {} has the name of another tool", command.name));
                continue;
            }
            toolbox.sources.push(format!("Command {}: {}", command.name, command.command));
            toolbox.tools.push((command.spec(), Source::Command(toolbox.commands.len())));
            toolbox.commands.push(command);
        }
        for (name, server_config) in &config.mcp_servers {
            if server_config.disabled {
                toolbox.sources.push(format!("MCP {name}: turned off"));
                continue;
            }
            match mcp::McpServer::start(name, server_config, &toolbox.workspace) {
                Ok(server) => {
                    let index = toolbox.servers.len();
                    toolbox.sources.push(format!("MCP {name}: {} tools", server.tools.len()));
                    for tool in &server.tools {
                        let full = format!("{name}__{}", tool.name);
                        toolbox.tools.push((
                            ToolSpec {
                                name: full,
                                description: tool.description.clone(),
                                parameters: tool.input_schema.clone(),
                            },
                            Source::Mcp { server: index, tool: tool.name.clone() },
                        ));
                    }
                    toolbox.servers.push(Mutex::new(server));
                }
                Err(error) => {
                    toolbox.sources.push(format!("MCP {name}: didn't start"));
                    toolbox.problems.push(format!("MCP server {name}: {error}"));
                }
            }
        }
        toolbox
    }

    fn has(&self, name: &str) -> bool {
        self.tools.iter().any(|(spec, _)| spec.name == name)
    }

    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools.iter().map(|(spec, _)| spec.clone()).collect()
    }

    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    /// Run a call. Blocks until the tool is done.
    pub fn run(&self, call: &ToolCall) -> ToolOutput {
        let Some((_, source)) = self.tools.iter().find(|(spec, _)| spec.name == call.name) else {
            return ToolOutput {
                ok: false,
                text: format!("There is no tool called {}.", call.name),
            };
        };
        match source {
            Source::Builtin => builtin::run(&call.name, &call.arguments, &self.workspace),
            Source::Command(index) => self.commands[*index].run(&call.arguments, &self.workspace),
            Source::Mcp { server, tool } => match self.servers[*server].lock() {
                Ok(mut server) => server.call(tool, &call.arguments),
                Err(_) => ToolOutput {
                    ok: false,
                    text: "the MCP server failed earlier".into(),
                },
            },
        }
    }
}

/// Find a program the way a command prompt would: on PATH, trying PATHEXT.
pub fn find_program(name: &str) -> Option<PathBuf> {
    let path = Path::new(name);
    if path.is_absolute() || name.contains(['/', '\\']) {
        return path.exists().then(|| path.to_path_buf());
    }
    let extensions: Vec<String> = if path.extension().is_some() {
        vec![String::new()]
    } else {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into())
            .split(';')
            .filter(|e| !e.is_empty())
            .map(str::to_string)
            .collect()
    };
    let dirs = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&dirs) {
        for extension in &extensions {
            let candidate = dir.join(format!("{name}{extension}"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_fill_their_arguments() {
        let tool: CliTool = serde_json::from_value(json!({
            "name": "git_log",
            "command": "git",
            "args": ["log", "-n", "{count}", "--grep={pattern}", "{path}"]
        }))
        .unwrap();
        let spec = tool.spec();
        assert_eq!(spec.parameters["required"], json!(["count", "pattern", "path"]));
        assert!(spec.description.contains("git log -n {count}"));
        assert_eq!(
            tool.fill(&json!({"count": 5, "pattern": "fix; rm -rf /"})),
            vec!["log", "-n", "5", "--grep=fix; rm -rf /"]
        );
    }

    #[test]
    fn config_parses_with_defaults() {
        let config: ToolsConfig = serde_json::from_str(
            r#"{"mcpServers":{"fs":{"command":"npx","args":["-y","x"]}},"commands":[{"name":"n","command":"c"}]}"#,
        )
        .unwrap();
        assert!(config.builtin);
        assert_eq!(config.mcp_servers["fs"].args, vec!["-y", "x"]);
        let template: ToolsConfig = serde_json::from_str(TEMPLATE).unwrap();
        assert!(template.workspace.is_none() && template.always_allow.is_empty());
    }

    #[test]
    fn programs_are_found_on_path() {
        assert!(find_program("cmd").is_some_and(|p| p.to_string_lossy().to_lowercase().ends_with("cmd.exe")));
        assert!(find_program("surely-not-a-program-xyz").is_none());
    }
}
