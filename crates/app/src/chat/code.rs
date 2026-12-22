//! Code blocks in replies: a header with the language, Copy and a line-number
//! toggle, and the highlighted code (by the Markdown view) beside an optional
//! gutter of line numbers.

use gpui::{
    ClipboardItem, Context, DefiniteLength, InteractiveElement as _, IntoElement, Overflow,
    ParentElement as _, SharedString, StyleRefinement,
    Styled as _, WhiteSpace, div, px, relative,
};
use gpui_component::{
    ActiveTheme as _, Icon, Sizable as _, h_flex,
    button::{Button, ButtonVariants as _},
    text::{TextView, TextViewStyle},
    v_flex,
};

use super::ChatView;

/// Line height of code, as a multiple of its font size.
const CODE_LINE_HEIGHT: f32 = 1.6;
/// The Markdown view's padding above the first line of a block, plus its border.
const CODE_TOP: f32 = 14. + 1.;

/// A piece of reply text: Markdown, or a fenced code block.
#[derive(Debug, PartialEq)]
pub(super) enum Part<'a> {
    Markdown(&'a str),
    Code { lang: &'a str, code: String },
}

/// Split Markdown at its fenced code blocks (``` or ~~~, indented at most three
/// spaces, as CommonMark has it). A fence that isn't closed yet (a reply still
/// streaming) runs to the end.
pub(super) fn split_code_blocks(text: &str) -> Vec<Part<'_>> {
    let mut parts = Vec::new();
    // Byte offset where the current run of Markdown began.
    let mut markdown_start = 0;
    let mut offset = 0;
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let Some((indent, fence_char, fence_len, info)) = opening_fence(line) else {
            offset += line.len();
            i += 1;
            continue;
        };
        // Markdown up to the fence.
        let before = text[markdown_start..offset].trim();
        if !before.is_empty() {
            parts.push(Part::Markdown(before));
        }
        // The code, up to a closing fence or the end.
        let mut body = Vec::new();
        let mut j = i + 1;
        let mut closed = false;
        while j < lines.len() {
            if is_closing_fence(lines[j], fence_char, fence_len) {
                closed = true;
                break;
            }
            body.push(strip_indent(lines[j], indent));
            j += 1;
        }
        let code = body.concat();
        let code = code.strip_suffix('\n').unwrap_or(&code);
        let code = code.strip_suffix('\r').unwrap_or(code).to_string();
        let lang = info.split_whitespace().next().unwrap_or("");
        parts.push(Part::Code { lang, code });
        // Move past the block.
        let end = if closed { j + 1 } else { j };
        for line in &lines[i..end] {
            offset += line.len();
        }
        markdown_start = offset;
        i = end;
    }
    let rest = text[markdown_start..].trim();
    if !rest.is_empty() {
        parts.push(Part::Markdown(rest));
    }
    parts
}

/// `(indent, fence char, fence length, info string)` for an opening fence line.
fn opening_fence(line: &str) -> Option<(usize, char, usize, &str)> {
    let trimmed = line.trim_start_matches(' ');
    let indent = line.len() - trimmed.len();
    if indent > 3 {
        return None;
    }
    let fence_char = trimmed.chars().next().filter(|c| *c == '`' || *c == '~')?;
    let fence_len = trimmed.chars().take_while(|c| *c == fence_char).count();
    if fence_len < 3 {
        return None;
    }
    let info = trimmed[fence_len..].trim();
    // A backtick fence's info string can't contain backticks (that's inline code).
    if fence_char == '`' && info.contains('`') {
        return None;
    }
    Some((indent, fence_char, fence_len, info))
}

fn is_closing_fence(line: &str, fence_char: char, fence_len: usize) -> bool {
    let trimmed = line.trim_start_matches(' ');
    if line.len() - trimmed.len() > 3 {
        return false;
    }
    let run = trimmed.chars().take_while(|c| *c == fence_char).count();
    run >= fence_len && trimmed[run..].trim().is_empty()
}

/// Remove up to `indent` leading spaces (the opening fence's indentation).
fn strip_indent(line: &str, indent: usize) -> &str {
    let spaces = line.chars().take(indent).take_while(|c| *c == ' ').count();
    &line[spaces..]
}

impl ChatView {
    pub(super) fn toggle_line_numbers(&mut self, cx: &mut Context<Self>) {
        self.line_numbers = !self.line_numbers;
        crate::settings::save_line_numbers(self.line_numbers);
        cx.notify();
    }

    fn copy_code(&mut self, key: (u64, usize), code: SharedString, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(code.to_string()));
        self.copied_code = Some(key);
        cx.notify();
    }

    /// A code block: header (language, Lines, Copy), then the code.
    pub(super) fn render_code_block(
        &self,
        message_id: u64,
        n: usize,
        lang: &str,
        code: String,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let theme = cx.theme().clone();
        let key = (message_id, n);
        let element_index = message_id as usize * 64 + n;
        let font_size = theme.mono_font_size;
        let line_height = font_size * CODE_LINE_HEIGHT;

        // The Markdown view draws and highlights the block. Lines don't wrap
        // (long ones scroll sideways) so the gutter's numbers stay level with
        // them, and the size is fixed so the gutter can match it.
        let fence = if code.contains("```") { "````" } else { "```" };
        let source = format!("{fence}{lang}\n{code}\n{fence}");
        let mut block = StyleRefinement::default();
        block.overflow.x = Some(Overflow::Scroll);
        block.text.white_space = Some(WhiteSpace::Nowrap);
        block.text.font_size = Some(font_size.into());
        block.text.line_height = Some(DefiniteLength::from(relative(CODE_LINE_HEIGHT)));
        let view = TextView::markdown(("code", element_index), source)
            .selectable(true)
            .style(TextViewStyle::default().code_block(block))
            // An empty corner: the header below shows the language instead.
            .code_block_actions(|_, _, _| div());

        let lines = code.split('\n').count().max(1);
        let copied = self.copied_code == Some(key);
        let copy_text: SharedString = code.into();
        let gutter = self.line_numbers.then(|| {
            v_flex()
                .flex_none()
                .pt(px(CODE_TOP))
                .pr_2()
                .items_end()
                .font_family(theme.mono_font_family.clone())
                .text_size(font_size)
                .line_height(line_height)
                .text_color(theme.muted_foreground)
                .children((1..=lines).map(|n| div().child(n.to_string())))
        });

        v_flex()
            .w_full()
            .min_w_0()
            .gap_1()
            .child(
                h_flex()
                    .w_full()
                    .gap_1()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(if lang.is_empty() { "code".to_string() } else { lang.to_string() }),
                    )
                    .child(
                        Button::new(("code-lines", element_index))
                            .ghost()
                            .xsmall()
                            .label(if self.line_numbers { "Hide lines" } else { "Lines" })
                            .tooltip("Show or hide line numbers in code blocks")
                            .on_click(cx.listener(|this, _, _, cx| this.toggle_line_numbers(cx))),
                    )
                    .child(
                        Button::new(("code-copy", element_index))
                            .ghost()
                            .xsmall()
                            .icon(Icon::empty().path(if copied {
                                crate::assets::CHECK_ICON
                            } else {
                                crate::assets::COPY_ICON
                            }))
                            .tooltip(if copied { "Copied" } else { "Copy code" })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.copy_code(key, copy_text.clone(), cx)
                            })),
                    ),
            )
            .child(
                h_flex()
                    .id(("code-body", element_index))
                    .w_full()
                    .min_w_0()
                    .items_start()
                    .children(gutter)
                    .child(div().flex_1().min_w_0().child(view)),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fences_split_out() {
        let text = "Intro:\n\n```json\n{\n  \"a\": 1\n}\n```\n\nThen:\n\n~~~\nplain\n~~~\nEnd.";
        assert_eq!(
            split_code_blocks(text),
            vec![
                Part::Markdown("Intro:"),
                Part::Code { lang: "json", code: "{\n  \"a\": 1\n}".into() },
                Part::Markdown("Then:"),
                Part::Code { lang: "", code: "plain".into() },
                Part::Markdown("End."),
            ]
        );
    }

    #[test]
    fn longer_fences_hold_shorter_ones_and_unclosed_run_to_the_end() {
        let text = "````md\n```rust\nfn main() {}\n```\n````\nafter\n```py\nprint(1)";
        assert_eq!(
            split_code_blocks(text),
            vec![
                Part::Code { lang: "md", code: "```rust\nfn main() {}\n```".into() },
                Part::Markdown("after"),
                Part::Code { lang: "py", code: "print(1)".into() },
            ]
        );
    }

    #[test]
    fn indented_fences_and_plain_text() {
        assert_eq!(split_code_blocks("just text"), vec![Part::Markdown("just text")]);
        assert_eq!(
            split_code_blocks("  ```sh\n  ls\n   -la\n  ```"),
            vec![Part::Code { lang: "sh", code: "ls\n -la".into() }]
        );
        // Inline code and four-space indents are not fences.
        assert_eq!(split_code_blocks("use ```x``` here"), vec![Part::Markdown("use ```x``` here")]);
        assert_eq!(split_code_blocks("    ```\n    x"), vec![Part::Markdown("```\n    x")]);
    }
}
