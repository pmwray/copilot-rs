//! The tools the app has by itself: run scripts, and read and edit files.

use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use api::tools::ToolSpec;
use serde_json::{Value, json};

use super::ToolOutput;

/// Most characters of one output (stdout, stderr or a file) sent back to Copilot.
const MAX_OUTPUT: usize = 20_000;
/// Most lines `read_file` returns without a range.
const MAX_LINES: usize = 2_000;
const DEFAULT_TIMEOUT: u64 = 120;
const MAX_TIMEOUT: u64 = 600;

pub fn specs() -> Vec<ToolSpec> {
    let spec = |name: &str, description: &str, parameters: Value| ToolSpec {
        name: name.into(),
        description: description.into(),
        parameters,
    };
    vec![
        spec(
            "run_script",
            "Run a script on the user's Windows PC and get its exit code, output and errors. \
             Relative paths start in the workspace folder.",
            json!({
                "type": "object",
                "properties": {
                    "shell": { "type": "string", "enum": ["powershell", "cmd", "bash"], "description": "Windows PowerShell, Command Prompt, or Git Bash" },
                    "script": { "type": "string", "description": "The script; it may span lines" },
                    "cwd": { "type": "string", "description": "Folder to run in (default: the workspace folder)" },
                    "timeout_seconds": { "type": "integer", "description": "Stop it after this long (default 120, at most 600)" }
                },
                "required": ["shell", "script"]
            }),
        ),
        spec(
            "read_file",
            "Read a text file, with line numbers. Give a line range for long files.",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "start_line": { "type": "integer", "description": "First line, from 1" },
                    "end_line": { "type": "integer", "description": "Last line, inclusive" }
                },
                "required": ["path"]
            }),
        ),
        spec(
            "write_file",
            "Create a file or replace all of its contents. Folders are created as needed.",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "content": { "type": "string" }
                },
                "required": ["path", "content"]
            }),
        ),
        spec(
            "edit_lines",
            "Replace lines start_line to end_line (inclusive, from 1) of a file with new_text. \
             An empty new_text deletes them; end_line = start_line - 1 inserts before start_line. \
             Read the file first so the line numbers are right.",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "start_line": { "type": "integer" },
                    "end_line": { "type": "integer" },
                    "new_text": { "type": "string" }
                },
                "required": ["path", "start_line", "end_line", "new_text"]
            }),
        ),
        spec(
            "replace_text",
            "Replace exact text in a file. old_text must appear exactly once unless replace_all is true.",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "old_text": { "type": "string" },
                    "new_text": { "type": "string" },
                    "replace_all": { "type": "boolean" }
                },
                "required": ["path", "old_text", "new_text"]
            }),
        ),
        spec(
            "list_directory",
            "List a folder's files and folders (not recursive).",
            json!({
                "type": "object",
                "properties": { "path": { "type": "string", "description": "Default: the workspace folder" } }
            }),
        ),
    ]
}

pub fn run(name: &str, args: &Value, workspace: &Path) -> ToolOutput {
    let result = match name {
        "run_script" => run_script(args, workspace),
        "read_file" => read_file(args, workspace),
        "write_file" => write_file(args, workspace),
        "edit_lines" => edit_lines(args, workspace),
        "replace_text" => replace_text(args, workspace),
        "list_directory" => list_directory(args, workspace),
        other => Err(format!("unknown tool {other}")),
    };
    match result {
        Ok(text) => ToolOutput { ok: true, text },
        Err(text) => ToolOutput { ok: false, text },
    }
}

fn str_arg<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("`{key}` is required"))
}

fn int_arg(args: &Value, key: &str) -> Option<i64> {
    match args.get(key)? {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// A path from Copilot: relative ones start in the workspace.
pub fn resolve(path: &str, workspace: &Path) -> PathBuf {
    let path = Path::new(path.trim());
    if path.is_absolute() { path.to_path_buf() } else { workspace.join(path) }
}

// ---- Scripts ------------------------------------------------------------------------

fn run_script(args: &Value, workspace: &Path) -> Result<String, String> {
    let shell = str_arg(args, "shell")?.to_ascii_lowercase();
    let script = str_arg(args, "script")?;
    let cwd = args
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|c| !c.trim().is_empty())
        .map(|c| resolve(c, workspace))
        .unwrap_or_else(|| workspace.to_path_buf());
    if !cwd.is_dir() {
        return Err(format!("folder {} doesn't exist", cwd.display()));
    }
    let timeout = int_arg(args, "timeout_seconds")
        .map(|t| t.clamp(1, MAX_TIMEOUT as i64) as u64)
        .unwrap_or(DEFAULT_TIMEOUT);

    let temp = tempfile_path(match shell.as_str() {
        "cmd" | "bat" | "command prompt" => "cmd",
        "bash" | "sh" => "sh",
        _ => "ps1",
    });
    let mut command = match shell.as_str() {
        "powershell" | "pwsh" | "ps" => {
            // As UTF-16 base64: no quoting or script-file policy to trip over.
            // Progress bars would only reach the error stream as CLIXML noise.
            let script = format!("$ProgressPreference = 'SilentlyContinue'\n{script}");
            let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
            let encoded = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, utf16);
            let mut command = Command::new("powershell.exe");
            command.args(["-NoProfile", "-NonInteractive", "-EncodedCommand", &encoded]);
            command
        }
        "cmd" | "bat" | "command prompt" => {
            let body = format!("@echo off\r\n{}\r\n", script.replace("\r\n", "\n").replace('\n', "\r\n"));
            std::fs::write(&temp, body).map_err(|e| format!("couldn't write the script: {e}"))?;
            let mut command = Command::new("cmd.exe");
            command.arg("/d").arg("/c").arg(&temp);
            command
        }
        "bash" | "sh" => {
            let bash = find_bash().ok_or("bash wasn't found: install Git for Windows")?;
            std::fs::write(&temp, script.replace("\r\n", "\n"))
                .map_err(|e| format!("couldn't write the script: {e}"))?;
            let mut command = Command::new(bash);
            command.arg(&temp);
            command
        }
        other => return Err(format!("unknown shell {other}: use powershell, cmd or bash")),
    };
    command.current_dir(&cwd);
    let result = run_process(command, Duration::from_secs(timeout));
    let _ = std::fs::remove_file(&temp);
    result
}

fn tempfile_path(extension: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "copilot-tool-{}.{extension}",
        uuid::Uuid::new_v4().simple()
    ))
}

/// Git for Windows' bash (not WSL's, which `bash` on PATH may be).
fn find_bash() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    for var in ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)", "LOCALAPPDATA"] {
        if let Some(dir) = std::env::var_os(var) {
            let dir = PathBuf::from(dir);
            candidates.push(dir.join("Git").join("bin").join("bash.exe"));
            candidates.push(dir.join("Programs").join("Git").join("bin").join("bash.exe"));
        }
    }
    candidates
        .into_iter()
        .find(|p| p.is_file())
        .or_else(|| super::find_program("bash"))
}

/// PowerShell run with `-EncodedCommand` writes its error stream as CLIXML
/// (`#< CLIXML` then `<Objs>`, progress records included). Keep only the error
/// text; anything else passes through unchanged.
fn clixml_to_text(stderr: &str) -> String {
    // Text written straight to the error stream comes before the block.
    let Some(marker) = stderr.find("#< CLIXML") else {
        return stderr.to_string();
    };
    let mut out = String::new();
    let mut rest = &stderr[marker + "#< CLIXML".len()..];
    while let Some(start) = rest.find("<S S=\"Error\">") {
        let after = &rest[start + "<S S=\"Error\">".len()..];
        let Some(end) = after.find("</S>") else { break };
        out.push_str(&after[..end]);
        rest = &after[end + 4..];
    }
    // XML escapes, then PowerShell's _xHHHH_ ones (such as _x000D__x000A_ for a line break).
    let out = out
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&");
    let mut text = String::new();
    let mut chars = out.as_str();
    while let Some(at) = chars.find("_x") {
        text.push_str(&chars[..at]);
        let code = chars.get(at + 2..at + 6).filter(|_| chars.get(at + 6..at + 7) == Some("_"));
        match code.and_then(|hex| u32::from_str_radix(hex, 16).ok()).and_then(char::from_u32) {
            Some(ch) => {
                if ch != '\r' {
                    text.push(ch);
                }
                chars = &chars[at + 7..];
            }
            None => {
                text.push_str("_x");
                chars = &chars[at + 2..];
            }
        }
    }
    text.push_str(chars);
    format!("{}{text}", &stderr[..marker])
}

/// Run a program, wait at most `timeout`, and report its exit code and output.
pub fn run_process(mut command: Command, timeout: Duration) -> Result<String, String> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|e| format!("couldn't start {:?}: {e}", command.get_program()))?;
    let reader = |stream: Option<Box<dyn std::io::Read + Send>>| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(mut stream) = stream {
                let _ = stream.read_to_end(&mut bytes);
            }
            String::from_utf8_lossy(&bytes).into_owned()
        })
    };
    let stdout = reader(child.stdout.take().map(|s| Box::new(s) as Box<dyn std::io::Read + Send>));
    let stderr = reader(child.stderr.take().map(|s| Box::new(s) as Box<dyn std::io::Read + Send>));
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if started.elapsed() > timeout => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => return Err(format!("couldn't wait for it: {e}")),
        }
    };
    let stdout = stdout.join().unwrap_or_default();
    let stderr = clixml_to_text(&stderr.join().unwrap_or_default());
    let mut out = match status {
        Some(status) => format!("exit code {}", status.code().map_or("none".into(), |c| c.to_string())),
        None => format!("stopped after {} seconds (timed out)", timeout.as_secs()),
    };
    if !stdout.trim().is_empty() {
        out.push_str(&format!("\n\n--- output ---\n{}", truncate(stdout.trim_end())));
    }
    if !stderr.trim().is_empty() {
        out.push_str(&format!("\n\n--- errors ---\n{}", truncate(stderr.trim_end())));
    }
    if stdout.trim().is_empty() && stderr.trim().is_empty() {
        out.push_str(" (no output)");
    }
    match status {
        Some(status) if status.success() => Ok(out),
        _ => Err(out),
    }
}

/// Keep the start and end of long text.
pub fn truncate(text: &str) -> String {
    if text.len() <= MAX_OUTPUT {
        return text.to_string();
    }
    let head = floor(text, MAX_OUTPUT * 2 / 3);
    let tail = ceil(text, text.len() - MAX_OUTPUT / 3);
    format!(
        "{}\n\n[… {} characters left out …]\n\n{}",
        &text[..head],
        tail - head,
        &text[tail..]
    )
}

fn floor(text: &str, mut index: usize) -> usize {
    while !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn ceil(text: &str, mut index: usize) -> usize {
    while !text.is_char_boundary(index) {
        index += 1;
    }
    index
}

// ---- Files ------------------------------------------------------------------------

/// A text file split into lines, remembering its line ending and final newline.
struct TextFile {
    lines: Vec<String>,
    crlf: bool,
    trailing_newline: bool,
}

impl TextFile {
    fn read(path: &Path) -> Result<Self, String> {
        let bytes = std::fs::read(path).map_err(|e| format!("couldn't read {}: {e}", path.display()))?;
        let text = String::from_utf8(bytes)
            .map_err(|_| format!("{} isn't UTF-8 text", path.display()))?;
        Ok(Self::parse(&text))
    }

    fn parse(text: &str) -> Self {
        let crlf = text.contains("\r\n");
        let trailing_newline = text.ends_with('\n');
        let body = text.strip_suffix('\n').unwrap_or(text);
        let body = body.strip_suffix('\r').unwrap_or(body);
        let lines = if text.is_empty() {
            Vec::new()
        } else {
            body.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l).to_string()).collect()
        };
        Self { lines, crlf, trailing_newline }
    }

    fn render(&self) -> String {
        let eol = if self.crlf { "\r\n" } else { "\n" };
        let mut text = self.lines.join(eol);
        if self.trailing_newline && !self.lines.is_empty() {
            text.push_str(eol);
        }
        text
    }
}

fn read_file(args: &Value, workspace: &Path) -> Result<String, String> {
    let path = resolve(str_arg(args, "path")?, workspace);
    let file = TextFile::read(&path)?;
    let total = file.lines.len();
    if total == 0 {
        return Ok(format!("{} is empty", path.display()));
    }
    let start = int_arg(args, "start_line").unwrap_or(1).max(1) as usize;
    let asked_end = int_arg(args, "end_line").map(|e| e.max(0) as usize);
    let end = asked_end.unwrap_or(start + MAX_LINES - 1).min(total);
    if start > total {
        return Err(format!("{} has only {total} lines", path.display()));
    }
    let width = end.to_string().len();
    let mut out = format!("{} (lines {start}-{end} of {total})\n", path.display());
    let mut body = String::new();
    for (index, line) in file.lines[start - 1..end].iter().enumerate() {
        body.push_str(&format!("{:>width$}| {line}\n", start + index));
    }
    out.push_str(&truncate(&body));
    if asked_end.is_none() && end < total {
        out.push_str(&format!("\n[{} more lines: ask for start_line {}]", total - end, end + 1));
    }
    Ok(out)
}

fn write_file(args: &Value, workspace: &Path) -> Result<String, String> {
    let path = resolve(str_arg(args, "path")?, workspace);
    let content = str_arg(args, "content")?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("couldn't create {}: {e}", dir.display()))?;
    }
    let existed = path.exists();
    std::fs::write(&path, content).map_err(|e| format!("couldn't write {}: {e}", path.display()))?;
    Ok(format!(
        "{} {} ({} lines)",
        if existed { "Replaced" } else { "Created" },
        path.display(),
        content.lines().count()
    ))
}

fn edit_lines(args: &Value, workspace: &Path) -> Result<String, String> {
    let path = resolve(str_arg(args, "path")?, workspace);
    let start = int_arg(args, "start_line").ok_or("`start_line` is required")?;
    let end = int_arg(args, "end_line").ok_or("`end_line` is required")?;
    let new_text = str_arg(args, "new_text")?;
    let mut file = TextFile::read(&path)?;
    let total = file.lines.len() as i64;
    if start < 1 || start > total + 1 {
        return Err(format!("start_line {start} is outside the file (it has {total} lines)"));
    }
    if end < start - 1 || end > total {
        return Err(format!("end_line {end} doesn't fit start_line {start} (the file has {total} lines)"));
    }
    let replacement: Vec<String> = if new_text.is_empty() {
        Vec::new()
    } else {
        TextFile::parse(new_text).lines
    };
    let (from, to) = (start as usize - 1, end as usize);
    let removed = to - from;
    let added = replacement.len();
    file.lines.splice(from..to, replacement);
    if total == 0 {
        file.trailing_newline = true;
    }
    std::fs::write(&path, file.render()).map_err(|e| format!("couldn't write {}: {e}", path.display()))?;
    Ok(format!(
        "{}: replaced {removed} line(s) at line {start} with {added}; it now has {} lines",
        path.display(),
        file.lines.len()
    ))
}

fn replace_text(args: &Value, workspace: &Path) -> Result<String, String> {
    let path = resolve(str_arg(args, "path")?, workspace);
    let old = str_arg(args, "old_text")?;
    let new = str_arg(args, "new_text")?;
    let all = args.get("replace_all").and_then(Value::as_bool).unwrap_or(false);
    if old.is_empty() {
        return Err("`old_text` must not be empty".into());
    }
    let text = std::fs::read_to_string(&path).map_err(|e| format!("couldn't read {}: {e}", path.display()))?;
    // Copilot writes \n; match the file's own line endings.
    let crlf = text.contains("\r\n");
    let fit = |s: &str| if crlf { s.replace("\r\n", "\n").replace('\n', "\r\n") } else { s.replace("\r\n", "\n") };
    let (old, new) = (fit(old), fit(new));
    let count = text.matches(old.as_str()).count();
    let updated = match count {
        0 => return Err(format!("old_text wasn't found in {}", path.display())),
        1 => text.replacen(old.as_str(), &new, 1),
        n if all => {
            let _ = n;
            text.replace(old.as_str(), &new)
        }
        n => return Err(format!("old_text appears {n} times in {}: add context or set replace_all", path.display())),
    };
    std::fs::write(&path, updated).map_err(|e| format!("couldn't write {}: {e}", path.display()))?;
    Ok(format!("{}: replaced {count} occurrence(s)", path.display()))
}

fn list_directory(args: &Value, workspace: &Path) -> Result<String, String> {
    let path = args
        .get("path")
        .and_then(Value::as_str)
        .filter(|p| !p.trim().is_empty())
        .map(|p| resolve(p, workspace))
        .unwrap_or_else(|| workspace.to_path_buf());
    let entries = std::fs::read_dir(&path).map_err(|e| format!("couldn't list {}: {e}", path.display()))?;
    let mut rows: Vec<(bool, String, u64)> = entries
        .flatten()
        .map(|entry| {
            let meta = entry.metadata().ok();
            let dir = meta.as_ref().is_some_and(|m| m.is_dir());
            (dir, entry.file_name().to_string_lossy().into_owned(), meta.map_or(0, |m| m.len()))
        })
        .collect();
    rows.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.to_lowercase().cmp(&b.1.to_lowercase())));
    let total = rows.len();
    let mut out = format!("{} ({total} entries)\n", path.display());
    for (dir, name, size) in rows.iter().take(500) {
        if *dir {
            out.push_str(&format!("{name}/\n"));
        } else {
            out.push_str(&format!("{name}  ({size} bytes)\n"));
        }
    }
    if total > 500 {
        out.push_str(&format!("[{} more not shown]\n", total - 500));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("copilot-tools-test-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn write_read_and_edit_files() {
        let dir = temp_dir();
        let ok = |out: ToolOutput| {
            assert!(out.ok, "{}", out.text);
            out.text
        };
        ok(run("write_file", &json!({"path": "sub/a.txt", "content": "one\r\ntwo\r\nthree\r\n"}), &dir));
        let text = ok(run("read_file", &json!({"path": "sub/a.txt", "start_line": 2}), &dir));
        assert!(text.contains("2| two\n3| three"), "{text}");

        ok(run("edit_lines", &json!({"path": "sub/a.txt", "start_line": 2, "end_line": 2, "new_text": "TWO\ntwo and a half"}), &dir));
        // Inserting before line 1, and deleting the last line.
        ok(run("edit_lines", &json!({"path": "sub/a.txt", "start_line": 1, "end_line": 0, "new_text": "zero"}), &dir));
        ok(run("edit_lines", &json!({"path": "sub/a.txt", "start_line": 5, "end_line": 5, "new_text": ""}), &dir));
        let file = std::fs::read_to_string(dir.join("sub/a.txt")).unwrap();
        assert_eq!(file, "zero\r\none\r\nTWO\r\ntwo and a half\r\n");

        ok(run("replace_text", &json!({"path": "sub/a.txt", "old_text": "TWO\ntwo", "new_text": "2\n2"}), &dir));
        let file = std::fs::read_to_string(dir.join("sub/a.txt")).unwrap();
        assert_eq!(file, "zero\r\none\r\n2\r\n2 and a half\r\n");
        let twice = run("replace_text", &json!({"path": "sub/a.txt", "old_text": "2", "new_text": "x"}), &dir);
        assert!(!twice.ok && twice.text.contains("2 times"), "{}", twice.text);
        let bad = run("edit_lines", &json!({"path": "sub/a.txt", "start_line": 9, "end_line": 9, "new_text": "x"}), &dir);
        assert!(!bad.ok);

        let listing = ok(run("list_directory", &json!({}), &dir));
        assert!(listing.contains("sub/"), "{listing}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn scripts_run_and_report() {
        let dir = temp_dir();
        let out = run("run_script", &json!({"shell": "powershell", "script": "Write-Output \"hi $(1+1)\"\nWrite-Error 'oops' 2>$null; exit 3"}), &dir);
        assert!(!out.ok);
        assert!(out.text.starts_with("exit code 3"), "{}", out.text);
        assert!(out.text.contains("hi 2"), "{}", out.text);
        let out = run("run_script", &json!({"shell": "cmd", "script": "echo one\necho two"}), &dir);
        assert!(out.ok, "{}", out.text);
        assert!(out.text.contains("one") && out.text.contains("two"), "{}", out.text);
        let out = run("run_script", &json!({"shell": "powershell", "script": "Start-Sleep 5", "timeout_seconds": 1}), &dir);
        assert!(!out.ok && out.text.contains("timed out"), "{}", out.text);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn powershell_errors_come_back_as_text() {
        let dir = temp_dir();
        let out = run(
            "run_script",
            &json!({"shell": "powershell", "script": "Write-Progress -Activity busy -Status x\nWrite-Output fine\n[Console]::Error.WriteLine('plain err')\nWrite-Error 'it broke'"}),
            &dir,
        );
        assert!(out.text.contains("fine"), "{}", out.text);
        assert!(out.text.contains("plain err"), "{}", out.text);
        assert!(out.text.contains("it broke"), "{}", out.text);
        assert!(!out.text.contains("CLIXML") && !out.text.contains("<Objs"), "{}", out.text);
    }

    #[test]
    fn clixml_is_decoded() {
        let raw = "#< CLIXML\r\n<Objs Version=\"1.1.0.1\" xmlns=\"x\"><Obj S=\"progress\" RefId=\"0\"><TN RefId=\"0\"><T>System.Management.Automation.PSCustomObject</T></TN></Obj><S S=\"Error\">it &amp; broke_x000D__x000A_</S><S S=\"Error\">line 2_x000D__x000A_</S></Objs>";
        assert_eq!(clixml_to_text(raw), "it & broke\nline 2\n");
        assert_eq!(clixml_to_text("plain error\n"), "plain error\n");
        assert_eq!(clixml_to_text("first\n#< CLIXML\n<Objs><S S=\"Error\">second</S></Objs>"), "first\nsecond");
        assert_eq!(clixml_to_text("#< CLIXML\n<Objs><S S=\"Error\">a_xZZ_b</S></Objs>"), "a_xZZ_b");
    }

    #[test]
    fn long_output_keeps_both_ends() {
        let text = format!("start{}end", "x".repeat(50_000));
        let short = truncate(&text);
        assert!(short.starts_with("start") && short.ends_with("end") && short.len() < 21_000);
    }
}
