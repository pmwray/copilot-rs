//! Reading local files into attachments the page can upload.

use anyhow::{Context as _, Result, bail};
use base64::Engine as _;
use std::path::{Path, PathBuf};
use webview::Attachment;

/// Copilot rejects large files anyway; keep the IPC payload sane.
pub const MAX_BYTES: u64 = 25 * 1024 * 1024;

/// A file the user picked, waiting to be sent with the next message.
#[derive(Clone)]
pub struct PendingAttachment {
    pub path: PathBuf,
    pub name: String,
    pub size: u64,
}

impl PendingAttachment {
    pub fn from_path(path: PathBuf) -> Result<Self> {
        let meta = std::fs::metadata(&path).with_context(|| format!("reading {}", path.display()))?;
        if !meta.is_file() {
            bail!("{} is not a file", path.display());
        }
        if meta.len() > MAX_BYTES {
            bail!(
                "{} is {}; the limit is {}",
                display_name(&path),
                human_size(meta.len()),
                human_size(MAX_BYTES)
            );
        }
        Ok(Self {
            name: display_name(&path),
            size: meta.len(),
            path,
        })
    }

    /// Read and encode the file. Call off the UI thread.
    pub fn load(&self) -> Result<Attachment> {
        let bytes = std::fs::read(&self.path)
            .with_context(|| format!("reading {}", self.path.display()))?;
        // A Markdown copy, for when the page can't take the upload. A document we
        // can't convert still uploads; the page reports it if it can't.
        let text = match crate::documents::to_markdown(&self.path, &bytes) {
            Some(Ok(text)) => Some(text),
            Some(Err(error)) => {
                log::warn!("no text copy of {}: {error:#}", self.name);
                None
            }
            None => None,
        };
        Ok(Attachment {
            name: self.name.clone(),
            mime: mime_for(&self.path).to_string(),
            data: base64::engine::general_purpose::STANDARD.encode(bytes),
            text,
        })
    }
}

/// A document another program sent through the API (base64 data). The type is
/// taken from the file name when the sender didn't give a useful one.
pub fn from_api(name: &str, mime: &str, data_base64: &str) -> Result<Attachment> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data_base64.trim())
        .with_context(|| format!("{name}: file_data isn't valid base64"))?;
    if bytes.len() as u64 > MAX_BYTES {
        bail!("{name} is {}; the limit is {}", human_size(bytes.len() as u64), human_size(MAX_BYTES));
    }
    let path = Path::new(name);
    let text = match crate::documents::to_markdown(path, &bytes) {
        Some(Ok(text)) => Some(text),
        Some(Err(error)) => {
            log::warn!("no text copy of {name}: {error:#}");
            None
        }
        None => None,
    };
    let by_name = mime_for(path);
    let mime = if mime.is_empty() || mime == "application/octet-stream" { by_name } else { mime };
    Ok(Attachment {
        name: name.to_string(),
        mime: mime.to_string(),
        data: base64::engine::general_purpose::STANDARD.encode(&bytes),
        text,
    })
}

fn display_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// MIME types for what Copilot's upload control accepts.
pub fn mime_for(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" | "jfif" | "pjpeg" | "pjp" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "pdf" => "application/pdf",
        "txt" | "log" | "ini" | "config" | "utf8" => "text/plain",
        "md" => "text/markdown",
        "csv" => "text/csv",
        "tsv" => "text/tab-separated-values",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "json" => "application/json",
        "xml" => "application/xml",
        "yaml" | "yml" => "application/yaml",
        "js" | "jsx" => "application/javascript",
        "sql" => "application/sql",
        "rtf" => "application/rtf",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "eml" => "message/rfc822",
        "msg" => "application/vnd.ms-outlook",
        // Source files Copilot accepts by extension.
        "rs" | "py" | "c" | "h" | "cpp" | "cs" | "java" | "ts" | "tsx" | "sh" | "bash" | "lua"
        | "dart" | "php" | "pl" => "text/plain",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_read_well() {
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(2048), "2.0 KB");
        assert_eq!(human_size(5 * 1024 * 1024), "5.0 MB");
    }

    #[test]
    fn mime_by_extension() {
        assert_eq!(mime_for(Path::new("a/B.PNG")), "image/png");
        assert_eq!(mime_for(Path::new("notes.md")), "text/markdown");
        assert_eq!(mime_for(Path::new("main.rs")), "text/plain");
        assert_eq!(mime_for(Path::new("blob")), "application/octet-stream");
    }
}
