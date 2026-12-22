//! Documents as Markdown, for pasting into a message when Copilot can't take an
//! upload. Structure is kept where the format records it: headings, bullet and
//! numbered lists (with nesting), bold/italic, links and tables in Word; titles,
//! bullets and tables in PowerPoint; every sheet as a table in Excel. PDFs only
//! give their text. Plain-text formats (Markdown, CSV, code...) pass through.

use std::collections::{BTreeMap, HashMap};
use std::io::{Cursor, Read as _};
use std::path::Path;

use anyhow::{Context as _, Result, anyhow, bail};
use roxmltree::{Document, Node};

/// Rows and columns kept per spreadsheet, so one huge sheet can't swamp a message.
const MAX_SHEET_ROWS: usize = 2000;
const MAX_SHEET_COLS: usize = 60;

/// The document as Markdown text, or `None` for formats that have no text
/// (images) or that we can't read (old binary .doc/.xls/.ppt, .rtf, .msg).
pub fn to_markdown(path: &Path, bytes: &[u8]) -> Option<Result<String>> {
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let result = match ext.as_str() {
        "docx" | "docm" => docx(bytes),
        "pptx" | "ppsx" | "pptm" => pptx(bytes),
        "xlsx" | "xlsm" => xlsx(bytes),
        "pdf" => pdf(bytes),
        "txt" | "log" | "ini" | "config" | "utf8" | "md" | "markdown" | "csv" | "tsv" | "html"
        | "htm" | "css" | "json" | "xml" | "yaml" | "yml" | "toml" | "js" | "jsx" | "ts" | "tsx"
        | "sql" | "rs" | "py" | "c" | "h" | "cpp" | "hpp" | "cs" | "java" | "kt" | "go" | "rb"
        | "sh" | "bash" | "ps1" | "lua" | "dart" | "php" | "pl" | "rst" | "tex" | "bat" | "cmd" => {
            plain_text(bytes)
        }
        _ => return None,
    };
    Some(result.map(|text| tidy(&text)))
}

// ---- Splitting across messages -----------------------------------------------------

/// Room kept in each part for the instructions around the content.
const PART_OVERHEAD: usize = 700;

/// Split a question and its documents into several messages, each within `limit`
/// characters. Every part but the last asks Copilot only to confirm it; the last
/// carries the question. Content is cut at line breaks where possible, so table
/// rows and bullets stay whole.
pub fn split_into_parts(question: &str, docs: &[(String, String)], limit: usize) -> Vec<String> {
    // Leave a margin: the editor counts line breaks its own way.
    let room = (limit * 97 / 100).saturating_sub(PART_OVERHEAD).max(1000);

    // Fill parts with document content.
    let mut bodies: Vec<String> = vec![String::new()];
    let push = |text: &str, bodies: &mut Vec<String>| {
        let mut rest = text;
        while !rest.is_empty() {
            let current = bodies.last_mut().expect("never empty");
            let space = room.saturating_sub(current.len());
            if rest.len() <= space {
                current.push_str(rest);
                return;
            }
            if space < 200 && !current.is_empty() {
                bodies.push(String::new());
                continue;
            }
            // Cut at the last line break that fits, or mid-line if a line is huge.
            let mut cut = floor_char_boundary(rest, space);
            if let Some(at) = rest[..cut].rfind('\n') {
                if at > space / 2 {
                    cut = at + 1;
                }
            }
            if cut == 0 {
                cut = rest.chars().next().map(char::len_utf8).unwrap_or(rest.len());
            }
            current.push_str(&rest[..cut]);
            rest = &rest[cut..];
            bodies.push(String::new());
        }
    };
    for (name, text) in docs {
        push(&format!("\n\n--- Start of document: {name} ---\n"), &mut bodies);
        push(text, &mut bodies);
        push(&format!("\n--- End of document: {name} ---"), &mut bodies);
    }
    bodies.retain(|b| !b.trim().is_empty());
    if bodies.is_empty() {
        return vec![question.to_string()];
    }

    let total = bodies.len();
    let names: Vec<&str> = docs.iter().map(|(name, _)| name.as_str()).collect();
    let what = names.join(", ");
    let question = question.trim();
    bodies
        .into_iter()
        .enumerate()
        .map(|(i, body)| {
            let n = i + 1;
            let body = body.trim();
            if n < total {
                format!(
                    "I'm sending you the content of {what} in {total} parts because it is too long \
                     for one message. This is part {n} of {total}. Don't answer yet: reply only with \
                     \"Received part {n} of {total}\".\n\n{body}"
                )
            } else {
                let ask = if question.is_empty() {
                    "Confirm you have all of it and summarise it briefly.".to_string()
                } else {
                    question.to_string()
                };
                format!(
                    "This is part {n} of {total}, the last part of {what}.\n\n{body}\n\n\
                     That was everything. Using all {total} parts, answer this:\n\n{ask}"
                )
            }
        })
        .collect()
}

fn floor_char_boundary(text: &str, mut index: usize) -> usize {
    if index >= text.len() {
        return text.len();
    }
    while !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

// ---- Plain text and PDF ------------------------------------------------------------

fn plain_text(bytes: &[u8]) -> Result<String> {
    // UTF-16 with a byte-order mark (Notepad's "Unicode").
    if bytes.len() >= 2 && (bytes[..2] == [0xFF, 0xFE] || bytes[..2] == [0xFE, 0xFF]) {
        let little = bytes[0] == 0xFF;
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| if little { u16::from_le_bytes([c[0], c[1]]) } else { u16::from_be_bytes([c[0], c[1]]) })
            .collect();
        return Ok(String::from_utf16_lossy(&units));
    }
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    if bytes.iter().take(8000).filter(|b| **b == 0).count() > 0 {
        bail!("it looks like a binary file, not text");
    }
    Ok(String::from_utf8_lossy(bytes).into_owned())
}

fn pdf(bytes: &[u8]) -> Result<String> {
    let bytes = bytes.to_vec();
    // The PDF parser can panic on unusual files; treat that as unreadable.
    let text = std::panic::catch_unwind(move || pdf_extract::extract_text_from_mem(&bytes))
        .map_err(|_| anyhow!("the PDF couldn't be read"))?
        .context("reading the PDF")?;
    if text.trim().is_empty() {
        bail!("the PDF has no text (it may be scanned images)");
    }
    Ok(text)
}

/// Trim trailing spaces and collapse runs of blank lines.
fn tidy(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut blank = 0;
    for line in text.replace("\r\n", "\n").replace('\r', "\n").lines() {
        let line = line.trim_end();
        if line.is_empty() {
            blank += 1;
            if blank > 1 {
                continue;
            }
        } else {
            blank = 0;
        }
        out.push_str(line);
        out.push('\n');
    }
    out.trim().to_string()
}

// ---- Office packages ------------------------------------------------------------

struct Package {
    zip: zip::ZipArchive<Cursor<Vec<u8>>>,
}

impl Package {
    fn open(bytes: &[u8]) -> Result<Self> {
        let zip = zip::ZipArchive::new(Cursor::new(bytes.to_vec()))
            .context("not an Office document (it isn't a zip package)")?;
        Ok(Self { zip })
    }

    fn read(&mut self, path: &str) -> Option<String> {
        let mut file = self.zip.by_name(path.trim_start_matches('/')).ok()?;
        let mut text = String::new();
        file.read_to_string(&mut text).ok()?;
        Some(text)
    }

    /// Relationship id -> target, resolved against `dir` (the part's folder).
    fn rels(&mut self, rels_path: &str, dir: &str) -> HashMap<String, String> {
        let Some(xml) = self.read(rels_path) else {
            return HashMap::new();
        };
        let Ok(doc) = Document::parse(&xml) else {
            return HashMap::new();
        };
        doc.descendants()
            .filter(|n| n.has_tag_name_local("Relationship"))
            .filter_map(|n| {
                let id = attr(n, "Id")?;
                let target = attr(n, "Target")?;
                let resolved = if attr(n, "TargetMode") == Some("External") {
                    target.to_string()
                } else {
                    resolve(dir, target)
                };
                Some((id.to_string(), resolved))
            })
            .collect()
    }
}

/// `target` relative to `dir` ("ppt/" + "slides/slide1.xml"), or absolute ("/xl/...").
fn resolve(dir: &str, target: &str) -> String {
    if let Some(absolute) = target.strip_prefix('/') {
        return absolute.to_string();
    }
    let mut parts: Vec<&str> = dir.split('/').filter(|p| !p.is_empty()).collect();
    for piece in target.split('/') {
        match piece {
            ".." => {
                parts.pop();
            }
            "." | "" => {}
            piece => parts.push(piece),
        }
    }
    parts.join("/")
}

trait LocalName {
    fn has_tag_name_local(&self, name: &str) -> bool;
}

impl LocalName for Node<'_, '_> {
    fn has_tag_name_local(&self, name: &str) -> bool {
        self.is_element() && self.tag_name().name() == name
    }
}

/// An attribute by local name, whatever its namespace prefix.
fn attr<'a>(node: Node<'a, '_>, name: &str) -> Option<&'a str> {
    node.attributes().find(|a| a.name() == name).map(|a| a.value())
}

/// A relationship id attribute (`r:id`, `r:embed`...), as opposed to a plain `id`.
fn rel_attr<'a>(node: Node<'a, '_>, name: &str) -> Option<&'a str> {
    node.attributes()
        .find(|a| a.name() == name && a.namespace().is_some_and(|ns| ns.contains("relationships")))
        .map(|a| a.value())
}

fn child<'a, 'i>(node: Node<'a, 'i>, name: &str) -> Option<Node<'a, 'i>> {
    node.children().find(|c| c.has_tag_name_local(name))
}

fn children<'a, 'i>(node: Node<'a, 'i>, name: &'static str) -> impl Iterator<Item = Node<'a, 'i>> {
    node.children().filter(move |c| c.has_tag_name_local(name))
}

/// A paragraph's left indent in twips (`<w:ind w:left=..>` or `w:start`), or 0.
fn left_indent(props: Node) -> i64 {
    child(props, "ind")
        .and_then(|ind| attr(ind, "left").or_else(|| attr(ind, "start")))
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
}

/// On/off properties such as `<w:b/>` or `<w:b w:val="0"/>`.
fn flag(props: Option<Node>, name: &str) -> bool {
    props
        .and_then(|p| child(p, name))
        .is_some_and(|n| !matches!(attr(n, "val"), Some("0" | "false" | "off" | "none")))
}

// ---- Inline text with bold/italic ------------------------------------------------

#[derive(Default)]
struct Inline {
    spans: Vec<(String, bool, bool)>,
}

impl Inline {
    fn push(&mut self, text: &str, bold: bool, italic: bool) {
        if text.is_empty() {
            return;
        }
        match self.spans.last_mut() {
            Some(last) if last.1 == bold && last.2 == italic => last.0.push_str(text),
            _ => self.spans.push((text.to_string(), bold, italic)),
        }
    }

    fn render(&self) -> String {
        let mut out = String::new();
        for (text, bold, italic) in &self.spans {
            let marker = match (bold, italic) {
                (true, true) => "***",
                (true, false) => "**",
                (false, true) => "*",
                (false, false) => "",
            };
            let core = text.trim();
            if marker.is_empty() || core.is_empty() {
                out.push_str(text);
                continue;
            }
            // Markers must hug the text: keep surrounding spaces outside them.
            let lead = &text[..text.len() - text.trim_start().len()];
            let trail = &text[text.trim_end().len()..];
            out.push_str(lead);
            out.push_str(marker);
            out.push_str(core);
            out.push_str(marker);
            out.push_str(trail);
        }
        out
    }
}

// ---- Markdown blocks ----------------------------------------------------------------

enum Block {
    Para(String),
    Item(String),
    Table(String),
}

fn join_blocks(blocks: &[Block]) -> String {
    let mut out = String::new();
    for (i, block) in blocks.iter().enumerate() {
        if i > 0 {
            let tight = matches!((&blocks[i - 1], block), (Block::Item(_), Block::Item(_)));
            out.push_str(if tight { "\n" } else { "\n\n" });
        }
        match block {
            Block::Para(text) | Block::Item(text) | Block::Table(text) => out.push_str(text),
        }
    }
    out
}

/// A Markdown table; the first row is the header.
fn markdown_table(rows: &[Vec<String>]) -> Option<String> {
    let width = rows.iter().map(Vec::len).max().unwrap_or(0);
    if width == 0 || rows.iter().all(|r| r.iter().all(|c| c.trim().is_empty())) {
        return None;
    }
    let cell = |text: &str| {
        text.trim()
            .replace('|', "\\|")
            .replace("\r\n", "<br>")
            .replace('\n', "<br>")
    };
    let line = |row: &Vec<String>| {
        let cells: Vec<String> = (0..width)
            .map(|i| cell(row.get(i).map(String::as_str).unwrap_or("")))
            .collect();
        format!("| {} |", cells.join(" | "))
    };
    let mut out = vec![line(&rows[0]), format!("|{}", " --- |".repeat(width))];
    out.extend(rows[1..].iter().map(line));
    Some(out.join("\n"))
}

// ---- Word ------------------------------------------------------------------------------

struct Word {
    /// Style id -> lower-case style name ("heading 1", "list bullet"...).
    styles: HashMap<String, String>,
    /// numId -> (level -> (numbered rather than bulleted, left indent in twips)).
    numbering: HashMap<String, HashMap<String, (bool, i64)>>,
    links: HashMap<String, String>,
}

fn docx(bytes: &[u8]) -> Result<String> {
    let mut pkg = Package::open(bytes)?;
    let xml = pkg.read("word/document.xml").context("not a Word document")?;
    let doc = Document::parse(&xml).context("reading the Word document")?;

    let mut styles = HashMap::new();
    if let Some(xml) = pkg.read("word/styles.xml") {
        if let Ok(styles_doc) = Document::parse(&xml) {
            for style in styles_doc.descendants().filter(|n| n.has_tag_name_local("style")) {
                if let (Some(id), Some(name)) = (attr(style, "styleId"), child(style, "name").and_then(|n| attr(n, "val"))) {
                    styles.insert(id.to_string(), name.to_ascii_lowercase());
                }
            }
        }
    }

    let mut numbering = HashMap::new();
    if let Some(xml) = pkg.read("word/numbering.xml") {
        if let Ok(num_doc) = Document::parse(&xml) {
            let mut abstracts: HashMap<String, HashMap<String, (bool, i64)>> = HashMap::new();
            for abs in num_doc.descendants().filter(|n| n.has_tag_name_local("abstractNum")) {
                let Some(id) = attr(abs, "abstractNumId") else { continue };
                let levels = children(abs, "lvl")
                    .filter_map(|lvl| {
                        let level = attr(lvl, "ilvl")?.to_string();
                        let format = child(lvl, "numFmt").and_then(|f| attr(f, "val")).unwrap_or("bullet");
                        let indent = child(lvl, "pPr").map(left_indent).unwrap_or(0);
                        Some((level, (!matches!(format, "bullet" | "none"), indent)))
                    })
                    .collect();
                abstracts.insert(id.to_string(), levels);
            }
            for num in num_doc.descendants().filter(|n| n.has_tag_name_local("num")) {
                let (Some(id), Some(abs)) = (attr(num, "numId"), child(num, "abstractNumId").and_then(|n| attr(n, "val"))) else {
                    continue;
                };
                if let Some(levels) = abstracts.get(abs) {
                    numbering.insert(id.to_string(), levels.clone());
                }
            }
        }
    }

    let links = pkg.rels("word/_rels/document.xml.rels", "word/");
    let word = Word { styles, numbering, links };
    let body = doc
        .descendants()
        .find(|n| n.has_tag_name_local("body"))
        .context("the Word document has no body")?;
    let mut blocks = Vec::new();
    word.blocks(body, &mut blocks);
    Ok(join_blocks(&blocks))
}

impl Word {
    fn blocks(&self, parent: Node, out: &mut Vec<Block>) {
        for node in parent.children().filter(Node::is_element) {
            match node.tag_name().name() {
                "p" => {
                    if let Some(block) = self.paragraph(node) {
                        out.push(block);
                    }
                }
                "tbl" => {
                    if let Some(table) = self.table(node) {
                        out.push(Block::Table(table));
                    }
                }
                "sdt" | "sdtContent" | "customXml" | "smartTag" | "ins" => self.blocks(node, out),
                _ => {}
            }
        }
    }

    fn paragraph(&self, p: Node) -> Option<Block> {
        let props = child(p, "pPr");
        let style = props
            .and_then(|pp| child(pp, "pStyle"))
            .and_then(|s| attr(s, "val"))
            .map(|id| self.styles.get(id).map(String::as_str).unwrap_or(id).to_ascii_lowercase())
            .unwrap_or_default();

        let mut inline = Inline::default();
        self.inline(p, &mut inline);
        let text = inline.render();
        if text.trim().is_empty() {
            return None;
        }
        let text = text.trim().to_string();

        if style == "title" {
            return Some(Block::Para(format!("# {}", strip_markers(&text))));
        }
        if let Some(level) = style.strip_prefix("heading ").and_then(|n| n.trim().parse::<usize>().ok()) {
            return Some(Block::Para(format!("{} {}", "#".repeat(level.clamp(1, 6)), strip_markers(&text))));
        }
        if style == "subtitle" {
            return Some(Block::Para(format!("*{}*", strip_markers(&text))));
        }

        let num = props.and_then(|pp| child(pp, "numPr"));
        let list = match num {
            Some(num) => {
                let id = child(num, "numId").and_then(|n| attr(n, "val")).unwrap_or("0");
                let level = child(num, "ilvl").and_then(|n| attr(n, "val")).unwrap_or("0");
                (id != "0").then(|| {
                    let (ordered, base) = self
                        .numbering
                        .get(id)
                        .and_then(|levels| levels.get(level))
                        .copied()
                        .unwrap_or((false, 0));
                    // Some documents nest items by indenting the paragraph rather
                    // than changing its list level: count each extra quarter inch.
                    let own = props.map(left_indent).unwrap_or(0);
                    let extra = if base > 0 && own > base { ((own - base + 180) / 360) as usize } else { 0 };
                    (level.parse::<usize>().unwrap_or(0) + extra, ordered)
                })
            }
            None if style.starts_with("list bullet") => Some((0, false)),
            None if style.starts_with("list number") => Some((0, true)),
            None => None,
        };
        Some(match list {
            Some((level, ordered)) => {
                let indent = "  ".repeat(level.min(8));
                let marker = if ordered { "1." } else { "-" };
                Block::Item(format!("{indent}{marker} {}", text.replace('\n', " ")))
            }
            None => Block::Para(text),
        })
    }

    fn inline(&self, parent: Node, out: &mut Inline) {
        for node in parent.children().filter(Node::is_element) {
            match node.tag_name().name() {
                "r" => run(node, out),
                "hyperlink" => {
                    let mut inner = Inline::default();
                    self.inline(node, &mut inner);
                    let text = inner.render();
                    match rel_attr(node, "id").and_then(|id| self.links.get(id)) {
                        Some(url) if !text.trim().is_empty() => {
                            out.push(&format!("[{}]({url})", text.trim()), false, false)
                        }
                        _ => out.push(&text, false, false),
                    }
                }
                "ins" | "smartTag" | "fldSimple" | "sdt" | "sdtContent" | "customXml" => {
                    self.inline(node, out)
                }
                _ => {}
            }
        }
    }

    fn table(&self, tbl: Node) -> Option<String> {
        let mut rows = Vec::new();
        for tr in children(tbl, "tr") {
            let mut row = Vec::new();
            for tc in children(tr, "tc") {
                let mut parts = Vec::new();
                for node in tc.children().filter(Node::is_element) {
                    match node.tag_name().name() {
                        "p" => {
                            if let Some(Block::Para(t) | Block::Item(t)) = self.paragraph(node) {
                                parts.push(t);
                            }
                        }
                        "tbl" => {
                            // A table inside a cell: flatten it to text.
                            if let Some(inner) = self.table(node) {
                                parts.push(inner.replace('\n', " ").replace("| --- ", ""));
                            }
                        }
                        _ => {}
                    }
                }
                row.push(parts.join("<br>"));
                let span = child(tc, "tcPr")
                    .and_then(|p| child(p, "gridSpan"))
                    .and_then(|s| attr(s, "val"))
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(1);
                for _ in 1..span.min(50) {
                    row.push(String::new());
                }
            }
            rows.push(row);
        }
        markdown_table(&rows)
    }
}

fn run(r: Node, out: &mut Inline) {
    let props = child(r, "rPr");
    let bold = flag(props, "b");
    let italic = flag(props, "i");
    for node in r.children().filter(Node::is_element) {
        match node.tag_name().name() {
            "t" => out.push(node.text().unwrap_or(""), bold, italic),
            "tab" => out.push("\t", false, false),
            "br" | "cr" => out.push("\n", false, false),
            "noBreakHyphen" => out.push("-", bold, italic),
            _ => {}
        }
    }
}

/// Headings are bold already; drop emphasis markers inside them.
fn strip_markers(text: &str) -> String {
    text.replace("***", "").replace("**", "")
}

// ---- PowerPoint ------------------------------------------------------------------------

fn pptx(bytes: &[u8]) -> Result<String> {
    let mut pkg = Package::open(bytes)?;
    let xml = pkg.read("ppt/presentation.xml").context("not a PowerPoint presentation")?;
    let doc = Document::parse(&xml).context("reading the presentation")?;
    let rels = pkg.rels("ppt/_rels/presentation.xml.rels", "ppt/");
    let slides: Vec<String> = doc
        .descendants()
        .filter(|n| n.has_tag_name_local("sldId"))
        .filter_map(|n| rel_attr(n, "id").and_then(|id| rels.get(id)).cloned())
        .collect();

    let mut out = Vec::new();
    for (index, path) in slides.iter().enumerate() {
        let Some(xml) = pkg.read(path) else { continue };
        let Ok(slide) = Document::parse(&xml) else { continue };
        let mut title = None;
        let mut blocks = Vec::new();
        if let Some(tree) = slide.descendants().find(|n| n.has_tag_name_local("spTree")) {
            slide_shapes(tree, &mut title, &mut blocks);
        }
        let heading = match &title {
            Some(title) => format!("## Slide {}: {title}", index + 1),
            None => format!("## Slide {}", index + 1),
        };
        let body = join_blocks(&blocks);
        out.push(if body.is_empty() { heading } else { format!("{heading}\n\n{body}") });
    }
    if out.is_empty() {
        bail!("the presentation has no slides with text");
    }
    Ok(out.join("\n\n"))
}

fn slide_shapes(parent: Node, title: &mut Option<String>, blocks: &mut Vec<Block>) {
    for shape in parent.children().filter(Node::is_element) {
        match shape.tag_name().name() {
            "sp" => {
                let placeholder = shape
                    .descendants()
                    .find(|n| n.has_tag_name_local("ph"));
                let kind = placeholder.map(|ph| attr(ph, "type").unwrap_or("body"));
                let Some(body) = child(shape, "txBody") else { continue };
                if matches!(kind, Some("title" | "ctrTitle")) && title.is_none() {
                    let text = drawing_paragraphs(body)
                        .into_iter()
                        .map(|(text, ..)| strip_markers(&text))
                        .collect::<Vec<_>>()
                        .join(" ");
                    if !text.trim().is_empty() {
                        *title = Some(text.trim().to_string());
                    }
                    continue;
                }
                let bulleted_by_default = matches!(kind, Some("body" | "obj"));
                for (text, level, bullet) in drawing_paragraphs(body) {
                    let bullet = bullet.unwrap_or(if bulleted_by_default { Bullet::Dot } else { Bullet::None });
                    blocks.push(match bullet {
                        Bullet::None => Block::Para(text),
                        Bullet::Dot => Block::Item(format!("{}- {text}", "  ".repeat(level))),
                        Bullet::Number => Block::Item(format!("{}1. {text}", "  ".repeat(level))),
                    });
                }
            }
            "graphicFrame" => {
                if let Some(tbl) = shape.descendants().find(|n| n.has_tag_name_local("tbl")) {
                    let rows: Vec<Vec<String>> = children(tbl, "tr")
                        .map(|tr| {
                            children(tr, "tc")
                                .map(|tc| {
                                    child(tc, "txBody")
                                        .map(|b| {
                                            drawing_paragraphs(b)
                                                .into_iter()
                                                .map(|(t, ..)| t)
                                                .collect::<Vec<_>>()
                                                .join("<br>")
                                        })
                                        .unwrap_or_default()
                                })
                                .collect()
                        })
                        .collect();
                    if let Some(table) = markdown_table(&rows) {
                        blocks.push(Block::Table(table));
                    }
                }
            }
            "grpSp" => slide_shapes(shape, title, blocks),
            _ => {}
        }
    }
}

#[derive(Clone, Copy)]
enum Bullet {
    None,
    Dot,
    Number,
}

/// DrawingML paragraphs: (text, level, explicit bullet setting).
fn drawing_paragraphs(body: Node) -> Vec<(String, usize, Option<Bullet>)> {
    children(body, "p")
        .filter_map(|p| {
            let props = child(p, "pPr");
            let level = props
                .and_then(|pp| attr(pp, "lvl"))
                .and_then(|l| l.parse::<usize>().ok())
                .unwrap_or(0)
                .min(8);
            let bullet = props.and_then(|pp| {
                if child(pp, "buNone").is_some() {
                    Some(Bullet::None)
                } else if child(pp, "buAutoNum").is_some() {
                    Some(Bullet::Number)
                } else if child(pp, "buChar").is_some() || child(pp, "buBlip").is_some() {
                    Some(Bullet::Dot)
                } else {
                    None
                }
            });
            let mut inline = Inline::default();
            for node in p.children().filter(Node::is_element) {
                match node.tag_name().name() {
                    "r" | "fld" => {
                        let rp = child(node, "rPr");
                        let on = |name| rp.and_then(|r| attr(r, name)).is_some_and(|v| v == "1" || v == "true");
                        let text = child(node, "t").and_then(|t| t.text()).unwrap_or("");
                        inline.push(text, on("b"), on("i"));
                    }
                    "br" => inline.push("\n", false, false),
                    _ => {}
                }
            }
            let text = inline.render().trim().to_string();
            (!text.is_empty()).then_some((text, level, bullet))
        })
        .collect()
}

// ---- Excel -------------------------------------------------------------------------------

fn xlsx(bytes: &[u8]) -> Result<String> {
    let mut pkg = Package::open(bytes)?;
    let xml = pkg.read("xl/workbook.xml").context("not an Excel workbook")?;
    let doc = Document::parse(&xml).context("reading the workbook")?;
    let rels = pkg.rels("xl/_rels/workbook.xml.rels", "xl/");

    let shared: Vec<String> = match pkg.read("xl/sharedStrings.xml") {
        Some(xml) => {
            let doc = Document::parse(&xml).context("reading the workbook's text")?;
            doc.descendants()
                .filter(|n| n.has_tag_name_local("si"))
                .map(|si| {
                    si.descendants()
                        .filter(|n| n.has_tag_name_local("t"))
                        // Skip phonetic guides (rPh) in East Asian text.
                        .filter(|t| !t.ancestors().any(|a| a.has_tag_name_local("rPh")))
                        .filter_map(|t| t.text())
                        .collect::<String>()
                })
                .collect()
        }
        None => Vec::new(),
    };

    let sheets: Vec<(String, String)> = doc
        .descendants()
        .filter(|n| n.has_tag_name_local("sheet"))
        .filter_map(|n| {
            let name = attr(n, "name")?.to_string();
            let path = rel_attr(n, "id").and_then(|id| rels.get(id))?.clone();
            Some((name, path))
        })
        .collect();

    let mut out = Vec::new();
    for (name, path) in sheets {
        let Some(xml) = pkg.read(&path) else { continue };
        let Ok(sheet) = Document::parse(&xml) else { continue };
        let mut grid: BTreeMap<usize, BTreeMap<usize, String>> = BTreeMap::new();
        let mut truncated = false;
        for row in sheet.descendants().filter(|n| n.has_tag_name_local("row")) {
            for c in children(row, "c") {
                let Some((col, row_index)) = attr(c, "r").and_then(cell_ref) else { continue };
                if row_index >= MAX_SHEET_ROWS || col >= MAX_SHEET_COLS {
                    truncated = true;
                    continue;
                }
                let value = child(c, "v").and_then(|v| v.text()).unwrap_or("");
                let text = match attr(c, "t") {
                    Some("s") => value.parse::<usize>().ok().and_then(|i| shared.get(i)).cloned().unwrap_or_default(),
                    Some("inlineStr") => child(c, "is")
                        .map(|is| is.descendants().filter(|n| n.has_tag_name_local("t")).filter_map(|t| t.text()).collect())
                        .unwrap_or_default(),
                    Some("b") => if value == "1" { "TRUE".into() } else { "FALSE".into() },
                    _ => value.to_string(),
                };
                if !text.trim().is_empty() {
                    grid.entry(row_index).or_default().insert(col, text);
                }
            }
        }
        if grid.is_empty() {
            continue;
        }
        let first_col = grid.values().filter_map(|r| r.keys().next()).min().copied().unwrap_or(0);
        let last_col = grid.values().filter_map(|r| r.keys().last()).max().copied().unwrap_or(0);
        let rows: Vec<Vec<String>> = grid
            .values()
            .map(|r| (first_col..=last_col).map(|c| r.get(&c).cloned().unwrap_or_default()).collect())
            .collect();
        if let Some(table) = markdown_table(&rows) {
            let note = if truncated {
                format!("\n\n*(Only the first {MAX_SHEET_ROWS} rows and {MAX_SHEET_COLS} columns are included.)*")
            } else {
                String::new()
            };
            out.push(format!("## Sheet: {name}\n\n{table}{note}"));
        }
    }
    if out.is_empty() {
        bail!("the workbook has no data");
    }
    Ok(out.join("\n\n"))
}

/// "B12" -> (column 1, row 11), zero-based.
fn cell_ref(reference: &str) -> Option<(usize, usize)> {
    let letters: String = reference.chars().take_while(|c| c.is_ascii_alphabetic()).collect();
    let digits = &reference[letters.len()..];
    if letters.is_empty() {
        return None;
    }
    let col = letters
        .to_ascii_uppercase()
        .bytes()
        .fold(0usize, |acc, b| acc * 26 + (b - b'A' + 1) as usize)
        - 1;
    let row = digits.parse::<usize>().ok()?.checked_sub(1)?;
    Some((col, row))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    fn package(files: &[(&str, &str)]) -> Vec<u8> {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default();
        for (name, body) in files {
            zip.start_file(*name, options).unwrap();
            zip.write_all(body.as_bytes()).unwrap();
        }
        zip.finish().unwrap().into_inner()
    }

    const W: &str = r#"xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships""#;

    #[test]
    fn word_keeps_headings_lists_tables_and_emphasis() {
        let document = format!(
            r#"<w:document {W}><w:body>
              <w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:t>Plan</w:t></w:r></w:p>
              <w:p><w:r><w:t xml:space="preserve">Ship </w:t></w:r><w:r><w:rPr><w:b/></w:rPr><w:t>today</w:t></w:r><w:r><w:t>, see </w:t></w:r><w:hyperlink r:id="rId9"><w:r><w:t>docs</w:t></w:r></w:hyperlink></w:p>
              <w:p><w:pPr><w:numPr><w:ilvl w:val="0"/><w:numId w:val="1"/></w:numPr></w:pPr><w:r><w:t>First</w:t></w:r></w:p>
              <w:p><w:pPr><w:numPr><w:ilvl w:val="1"/><w:numId w:val="1"/></w:numPr></w:pPr><w:r><w:t>Nested</w:t></w:r></w:p>
              <w:p><w:pPr><w:numPr><w:ilvl w:val="0"/><w:numId w:val="2"/></w:numPr></w:pPr><w:r><w:t>Step one</w:t></w:r></w:p>
              <w:tbl>
                <w:tr><w:tc><w:p><w:r><w:t>Name</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>Qty</w:t></w:r></w:p></w:tc></w:tr>
                <w:tr><w:tc><w:p><w:r><w:t>A|B</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>2</w:t></w:r></w:p></w:tc></w:tr>
              </w:tbl>
            </w:body></w:document>"#
        );
        let styles = format!(r#"<w:styles {W}><w:style w:styleId="Heading1"><w:name w:val="heading 1"/></w:style></w:styles>"#);
        let numbering = format!(
            r#"<w:numbering {W}>
              <w:abstractNum w:abstractNumId="0"><w:lvl w:ilvl="0"><w:numFmt w:val="bullet"/></w:lvl><w:lvl w:ilvl="1"><w:numFmt w:val="bullet"/></w:lvl></w:abstractNum>
              <w:abstractNum w:abstractNumId="1"><w:lvl w:ilvl="0"><w:numFmt w:val="decimal"/></w:lvl></w:abstractNum>
              <w:num w:numId="1"><w:abstractNumId w:val="0"/></w:num>
              <w:num w:numId="2"><w:abstractNumId w:val="1"/></w:num>
            </w:numbering>"#
        );
        let rels = r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId9" Target="https://example.com/docs" TargetMode="External"/></Relationships>"#;
        let bytes = package(&[
            ("word/document.xml", &document),
            ("word/styles.xml", &styles),
            ("word/numbering.xml", &numbering),
            ("word/_rels/document.xml.rels", rels),
        ]);
        let md = to_markdown(Path::new("plan.docx"), &bytes).unwrap().unwrap();
        assert_eq!(
            md,
            "# Plan\n\nShip **today**, see [docs](https://example.com/docs)\n\n- First\n  - Nested\n1. Step one\n\n| Name | Qty |\n| --- | --- |\n| A\\|B | 2 |"
        );
    }

    #[test]
    fn powerpoint_keeps_titles_bullets_and_tables() {
        const P: &str = r#"xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships""#;
        let presentation = format!(r#"<p:presentation {P}><p:sldIdLst><p:sldId id="256" r:id="rId2"/></p:sldIdLst></p:presentation>"#);
        let rels = r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId2" Target="slides/slide1.xml"/></Relationships>"#;
        let slide = format!(
            r#"<p:sld {P}><p:cSld><p:spTree>
              <p:sp><p:nvSpPr><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr><p:txBody><a:p><a:r><a:t>Results</a:t></a:r></a:p></p:txBody></p:sp>
              <p:sp><p:nvSpPr><p:nvPr><p:ph idx="1"/></p:nvPr></p:nvSpPr><p:txBody>
                <a:p><a:r><a:t>Up 10%</a:t></a:r></a:p>
                <a:p><a:pPr lvl="1"/><a:r><a:rPr b="1"/><a:t>Europe</a:t></a:r></a:p>
              </p:txBody></p:sp>
              <p:graphicFrame><a:graphic><a:graphicData><a:tbl>
                <a:tr><a:tc><a:txBody><a:p><a:r><a:t>Q</a:t></a:r></a:p></a:txBody></a:tc><a:tc><a:txBody><a:p><a:r><a:t>Sales</a:t></a:r></a:p></a:txBody></a:tc></a:tr>
                <a:tr><a:tc><a:txBody><a:p><a:r><a:t>1</a:t></a:r></a:p></a:txBody></a:tc><a:tc><a:txBody><a:p><a:r><a:t>5</a:t></a:r></a:p></a:txBody></a:tc></a:tr>
              </a:tbl></a:graphicData></a:graphic></p:graphicFrame>
            </p:spTree></p:cSld></p:sld>"#
        );
        let bytes = package(&[
            ("ppt/presentation.xml", &presentation),
            ("ppt/_rels/presentation.xml.rels", rels),
            ("ppt/slides/slide1.xml", &slide),
        ]);
        let md = to_markdown(Path::new("deck.pptx"), &bytes).unwrap().unwrap();
        assert_eq!(
            md,
            "## Slide 1: Results\n\n- Up 10%\n  - **Europe**\n\n| Q | Sales |\n| --- | --- |\n| 1 | 5 |"
        );
    }

    #[test]
    fn excel_sheets_become_tables() {
        const S: &str = r#"xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships""#;
        let workbook = format!(r#"<workbook {S}><sheets><sheet name="Budget" sheetId="1" r:id="rId1"/></sheets></workbook>"#);
        let rels = r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Target="worksheets/sheet1.xml"/></Relationships>"#;
        let shared = format!(r#"<sst {S}><si><t>Item</t></si><si><t>Cost</t></si><si><r><t>Ren</t></r><r><t>t</t></r></si></sst>"#);
        let sheet = format!(
            r#"<worksheet {S}><sheetData>
              <row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1" t="s"><v>1</v></c></row>
              <row r="2"><c r="A2" t="s"><v>2</v></c><c r="B2"><v>1200</v></c></row>
              <row r="4"><c r="A4" t="inlineStr"><is><t>Paid</t></is></c><c r="B4" t="b"><v>1</v></c></row>
            </sheetData></worksheet>"#
        );
        let bytes = package(&[
            ("xl/workbook.xml", &workbook),
            ("xl/_rels/workbook.xml.rels", rels),
            ("xl/sharedStrings.xml", &shared),
            ("xl/worksheets/sheet1.xml", &sheet),
        ]);
        let md = to_markdown(Path::new("budget.xlsx"), &bytes).unwrap().unwrap();
        assert_eq!(
            md,
            "## Sheet: Budget\n\n| Item | Cost |\n| --- | --- |\n| Rent | 1200 |\n| Paid | TRUE |"
        );
    }

    #[test]
    fn text_files_pass_through_and_images_have_no_text() {
        let md = to_markdown(Path::new("notes.md"), "# Title\r\n\r\n\r\n- a\n".as_bytes()).unwrap().unwrap();
        assert_eq!(md, "# Title\n\n- a");
        let utf16: Vec<u8> = [0xFF, 0xFE].into_iter().chain("hi".encode_utf16().flat_map(u16::to_le_bytes)).collect();
        assert_eq!(to_markdown(Path::new("a.txt"), &utf16).unwrap().unwrap(), "hi");
        assert!(to_markdown(Path::new("photo.png"), b"\x89PNG").is_none());
        assert!(to_markdown(Path::new("old.doc"), b"\xD0\xCF").is_none());
    }

    #[test]
    fn long_documents_split_into_parts() {
        let rows: String = (0..3000).map(|i| format!("| row {i} | {} |\n", "x".repeat(40))).collect();
        let docs = vec![("big.xlsx".to_string(), rows.clone()), ("notes.md".to_string(), "- one\n- two".to_string())];
        let parts = split_into_parts("What is the total?", &docs, 50_000);
        assert!(parts.len() >= 4, "{} parts", parts.len());
        for (i, part) in parts.iter().enumerate() {
            assert!(part.len() <= 50_000, "part {i} is {} long", part.len());
        }
        let n = parts.len();
        assert!(parts[0].contains(&format!("This is part 1 of {n}")));
        assert!(parts[0].contains(&format!("reply only with \"Received part 1 of {n}\"")));
        let last = parts.last().unwrap();
        assert!(last.ends_with("What is the total?"));
        assert!(last.contains("--- End of document: notes.md ---"));
        // Every row arrives exactly once, and no row is split between parts.
        let all: String = parts.join("\n");
        for i in [0, 1234, 2999] {
            assert_eq!(all.matches(&format!("| row {i} |")).count(), 1);
        }
        for part in &parts[..n - 1] {
            assert!(part.trim_end().ends_with('|'), "part ends mid-row");
        }
    }

    #[test]
    fn short_input_is_one_part() {
        let docs = vec![("a.md".to_string(), "# Hi".to_string())];
        let parts = split_into_parts("Summarise", &docs, 128_000);
        assert_eq!(parts.len(), 1);
        assert!(parts[0].contains("# Hi") && parts[0].ends_with("Summarise"));
    }

    #[test]
    fn cell_references() {
        assert_eq!(cell_ref("A1"), Some((0, 0)));
        assert_eq!(cell_ref("AB12"), Some((27, 11)));
        assert_eq!(cell_ref("12"), None);
    }
}
