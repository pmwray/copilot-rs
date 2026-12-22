//! Pictures in replies, message actions (copy, try again, edit), suggested
//! follow-ups, and sending documents too long for one message in parts.

use std::sync::Arc;

use base64::Engine as _;
use gpui::{
    ClipboardItem, Context, ImageFormat, InteractiveElement as _, IntoElement, ObjectFit,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, StyledImage as _,
    Window, div, img, prelude::FluentBuilder as _, px,
};
use gpui_component::{
    ActiveTheme as _, Sizable as _, h_flex,
    button::{Button, ButtonVariants as _},
    tooltip::Tooltip,
    v_flex,
};
use protocol::TurnAssembler;
use webview::{ImageRef, SendOptions};

use super::{ChatView, Connection, LastSend, Message, Role};

/// Widest a picture is drawn in the transcript.
const MAX_IMAGE_WIDTH: f32 = 640.;

/// A picture in a reply.
pub(super) struct ReplyImage {
    /// The page's key for it (see `Tab::load_image`).
    key: String,
    alt: SharedString,
    state: ImageState,
}

#[derive(Clone)]
enum ImageState {
    Loading,
    Ready { image: Arc<gpui::Image>, width: f32, height: f32 },
    Failed(SharedString),
}

impl ChatView {
    // ---- Pictures --------------------------------------------------------------

    /// Add pictures to a message and ask the page for their bytes.
    pub(super) fn add_images(&mut self, index: usize, images: Vec<ImageRef>) {
        let Some(message) = self.messages.get_mut(index) else {
            return;
        };
        for image in images {
            if message.images.iter().any(|i| i.key == image.src) {
                continue;
            }
            self.page.load_image(&image.src);
            message.images.push(ReplyImage {
                key: image.src,
                alt: image.alt.into(),
                state: ImageState::Loading,
            });
        }
    }

    /// Pictures found under the latest reply after it finished.
    pub(super) fn on_reply_images(&mut self, images: Vec<ImageRef>) {
        let index = match self.messages.iter().rposition(|m| m.role != Role::Notice) {
            Some(i) if self.messages[i].role == Role::Assistant => i,
            _ => self.push(Role::Assistant, ""),
        };
        self.add_images(index, images);
        self.scroll.scroll_to_bottom();
    }

    pub(super) fn on_image_data(
        &mut self,
        key: String,
        mime: Option<String>,
        data: Option<String>,
        error: Option<String>,
    ) {
        let state = match decode_image(mime.as_deref(), data.as_deref(), error) {
            Ok((image, width, height)) => ImageState::Ready { image, width, height },
            Err(error) => {
                log::warn!("picture {key}: {error}");
                ImageState::Failed(error.into())
            }
        };
        for message in &mut self.messages {
            for image in &mut message.images {
                if image.key == key && matches!(image.state, ImageState::Loading) {
                    image.state = state.clone();
                }
            }
        }
    }

    /// Open a picture in the system's viewer (via a temporary file).
    fn open_image(&self, image: &gpui::Image, cx: &mut Context<Self>) {
        let ext = match image.format {
            ImageFormat::Png => "png",
            ImageFormat::Jpeg => "jpg",
            ImageFormat::Webp => "webp",
            ImageFormat::Gif => "gif",
            ImageFormat::Svg => "svg",
            ImageFormat::Bmp => "bmp",
            ImageFormat::Tiff => "tiff",
            ImageFormat::Ico => "ico",
            ImageFormat::Pnm => "pnm",
        };
        let dir = std::env::temp_dir().join("copilot-rs-images");
        let path = dir.join(format!("copilot-image-{}.{ext}", image.id));
        let written = std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(&path, &image.bytes));
        match written {
            Ok(()) => cx.open_with_system(&path),
            Err(error) => log::warn!("couldn't save picture to {}: {error}", path.display()),
        }
    }

    /// Pictures that have no place marked in the reply's text go under it.
    pub(super) fn render_images(&self, message: &Message, cx: &mut Context<Self>) -> impl IntoElement {
        let placed: Vec<&str> = webview::split_image_markers(&message.text)
            .into_iter()
            .filter_map(|s| match s {
                webview::Segment::Image(key) => Some(key),
                webview::Segment::Text(_) => None,
            })
            .collect();
        v_flex().gap_2().children(
            message
                .images
                .iter()
                .enumerate()
                .filter(|(_, image)| !placed.contains(&image.key.as_str()))
                .map(|(n, _)| self.render_image(message, n, cx)),
        )
    }

    /// The `n`th picture of a message, or nothing if it isn't one.
    pub(super) fn render_image_by_key(
        &self,
        message: &Message,
        key: &str,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let n = message.images.iter().position(|i| i.key == key)?;
        Some(self.render_image(message, n, cx))
    }

    fn render_image(&self, message: &Message, n: usize, cx: &mut Context<Self>) -> gpui::AnyElement {
        let theme = cx.theme().clone();
        let image = &message.images[n];
        {
            let id = ("reply-image", (message.id as usize) * 1000 + n);
            match &image.state {
                ImageState::Ready { image: data, width, height } => {
                    let scale = (MAX_IMAGE_WIDTH / width).min(1.0);
                    // Small pixel art is easier to see a little bigger.
                    let scale = if *width <= 256. && *height <= 256. { 2.0 } else { scale };
                    let data_for_open = data.clone();
                    div()
                        .id(id)
                        .cursor_pointer()
                        .rounded_md()
                        .overflow_hidden()
                        .border_1()
                        .border_color(theme.border)
                        .w(px(width * scale))
                        .h(px(height * scale))
                        .child(
                            img(data.clone())
                                .size_full()
                                .object_fit(ObjectFit::Contain),
                        )
                        .tooltip({
                            let tip: SharedString = if image.alt.is_empty() {
                                "Click to open".into()
                            } else {
                                format!("{} (click to open)", image.alt).into()
                            };
                            move |window, cx| Tooltip::new(tip.clone()).build(window, cx)
                        })
                        .on_click(cx.listener(move |this, _, _, cx| this.open_image(&data_for_open, cx)))
                        .into_any_element()
                }
                ImageState::Loading => div()
                    .id(id)
                    .text_sm()
                    .italic()
                    .text_color(theme.muted_foreground)
                    .child(format!("Loading picture{}…", alt_suffix(&image.alt)))
                    .into_any_element(),
                ImageState::Failed(error) => div()
                    .id(id)
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(format!("Couldn't show picture{}: {error}", alt_suffix(&image.alt)))
                    .into_any_element(),
            }
        }
    }

    // ---- Copy, try again, edit -------------------------------------------------

    fn copy_text(&mut self, text: SharedString, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(webview::strip_image_markers(&text)));
        self.copied = Some(text);
        cx.notify();
    }

    /// Put an earlier message back in the box to change and send again.
    fn edit_message(&mut self, text: SharedString, window: &mut Window, cx: &mut Context<Self>) {
        self.composer.update(cx, |state, cx| {
            state.set_value(text.to_string(), window, cx);
            state.focus(window, cx);
        });
        cx.notify();
    }

    /// Ask Copilot to answer the last message again; the new reply replaces the old.
    fn try_again(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.streaming || self.connection != Connection::Ready {
            return;
        }
        if let Some(message) = self.messages.get_mut(index) {
            message.images.clear();
        }
        self.streaming = true;
        self.pending_reply = Some(index);
        self.progress = Some("Trying again…".into());
        self.suggestions.clear();
        self.assembler = TurnAssembler::new();
        self.last_send = None;
        self.page.regenerate();
        cx.notify();
    }

    pub(super) fn on_regenerate_result(&mut self, ok: bool, error: Option<String>) {
        if ok || !self.streaming {
            return;
        }
        self.streaming = false;
        self.pending_reply = None;
        self.progress = None;
        self.push(
            Role::Notice,
            format!("Couldn't try again: {}", error.unwrap_or_else(|| "unknown error".into())),
        );
    }

    /// The small buttons under a message.
    pub(super) fn render_message_actions(
        &self,
        index: usize,
        message: &Message,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        // What you typed, without the tool instructions sent along with it.
        let text = if message.role == Role::User {
            Self::shown_user_text(&message.text)
        } else {
            message.text.clone()
        };
        let id = message.id as usize;
        let copied = self.copied.as_ref() == Some(&text) && !text.is_empty();
        let last_reply = message.role == Role::Assistant
            && self.messages[index + 1..].iter().all(|m| m.role == Role::Notice);
        let can_retry = last_reply && !self.streaming && self.connection == Connection::Ready;
        let can_edit = message.role == Role::User && !self.streaming;
        let copy_text = text.clone();
        let edit_text = text.clone();
        h_flex()
            .gap_1()
            .when(!text.is_empty(), |this| {
                this.child(
                    Button::new(("copy", id))
                        .ghost()
                        .xsmall()
                        .label(if copied { "Copied" } else { "Copy" })
                        .tooltip(if message.role == Role::Assistant {
                            "Copy the reply as Markdown"
                        } else {
                            "Copy the message"
                        })
                        .on_click(cx.listener(move |this, _, _, cx| this.copy_text(copy_text.clone(), cx))),
                )
            })
            .when(can_edit, |this| {
                this.child(
                    Button::new(("edit", id))
                        .ghost()
                        .xsmall()
                        .label("Edit")
                        .tooltip("Put this message back in the box to change and send again")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.edit_message(edit_text.clone(), window, cx)
                        })),
                )
            })
            .when(can_retry, |this| {
                this.child(
                    Button::new(("try-again", id))
                        .ghost()
                        .xsmall()
                        .label("Try again")
                        .tooltip("Ask Copilot for a new answer (uses a message)")
                        .on_click(cx.listener(move |this, _, _, cx| this.try_again(index, cx))),
                )
            })
    }

    // ---- Suggested follow-ups --------------------------------------------------

    fn send_suggestion(&mut self, text: SharedString, window: &mut Window, cx: &mut Context<Self>) {
        if self.streaming {
            return;
        }
        self.composer
            .update(cx, |state, cx| state.set_value(text.to_string(), window, cx));
        self.submit(window, cx);
    }

    pub(super) fn render_suggestions(&self, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .w_full()
            .max_w(px(760.))
            .flex_wrap()
            .gap_2()
            .children(self.suggestions.iter().enumerate().map(|(n, text)| {
                let send = text.clone();
                Button::new(("suggestion", n))
                    .outline()
                    .small()
                    .label(text.clone())
                    .tooltip("Send this")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.send_suggestion(send.clone(), window, cx)
                    }))
            }))
    }

    // ---- Documents in parts ----------------------------------------------------

    /// The page found the documents too long for one message: split them and
    /// send the parts one after another, the question with the last.
    pub(super) fn start_parts(&mut self, limit: usize, cx: &mut Context<Self>) {
        let Some(last) = self.last_send.take() else {
            return;
        };
        let docs: Vec<(String, String)> = last
            .files
            .iter()
            .filter_map(|f| f.text.as_ref().map(|text| (f.name.clone(), text.clone())))
            .collect();
        self.parts_files = last.files.iter().filter(|f| f.text.is_none()).cloned().collect();
        let parts = crate::documents::split_into_parts(&last.text, &docs, limit);
        self.parts_total = parts.len();
        self.parts_message = last.id;
        self.parts = parts.into();
        log::info!("documents too long for one message; sending {} parts", self.parts_total);
        self.push(
            Role::Notice,
            format!(
                "The documents are too long for one message ({} characters at most), so they go to \
                 Copilot in {} parts. Its replies to the first {} only confirm each part arrived.",
                limit,
                self.parts_total,
                self.parts_total - 1
            ),
        );
        self.send_next_part(cx);
    }

    pub(super) fn send_next_part(&mut self, cx: &mut Context<Self>) {
        let Some(part) = self.parts.pop_front() else {
            return;
        };
        let number = self.parts_total - self.parts.len();
        let files = if self.parts.is_empty() {
            std::mem::take(&mut self.parts_files)
        } else {
            Vec::new()
        };
        self.streaming = true;
        self.pending_reply = None;
        self.assembler = TurnAssembler::new();
        self.progress = Some(format!("Sending part {number} of {}…", self.parts_total).into());
        let options = SendOptions {
            split_if_too_long: false,
            ..self.send_options()
        };
        let id = self.parts_message;
        self.page.send_message(id, &part, &files, &options);
        self.last_send = Some(LastSend {
            id,
            text: part,
            files,
            retried: false,
            got_text: false,
        });
        cx.notify();
    }

    /// Forget any parts still to send (on stop, a new chat, or a failure).
    pub(super) fn cancel_parts(&mut self) {
        self.parts.clear();
        self.parts_files.clear();
        self.parts_total = 0;
    }
}

fn alt_suffix(alt: &str) -> String {
    if alt.is_empty() || alt == "Generated image" {
        String::new()
    } else {
        format!(" \u{201c}{alt}\u{201d}")
    }
}

fn decode_image(
    mime: Option<&str>,
    data: Option<&str>,
    error: Option<String>,
) -> Result<(Arc<gpui::Image>, f32, f32), String> {
    if let Some(error) = error {
        return Err(error);
    }
    let data = data.ok_or("no picture data")?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|e| format!("bad picture data: {e}"))?;
    let format = mime
        .and_then(ImageFormat::from_mime_type)
        .ok_or_else(|| format!("unsupported picture type {}", mime.unwrap_or("(none)")))?;
    let size = imagesize::blob_size(&bytes).map_err(|e| format!("unreadable picture: {e}"))?;
    if size.width == 0 || size.height == 0 {
        return Err("empty picture".into());
    }
    Ok((
        Arc::new(gpui::Image::from_bytes(format, bytes)),
        size.width as f32,
        size.height as f32,
    ))
}
