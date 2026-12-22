//! The composer's response-mode picker and its Send/Stop button.

use gpui::{Anchor, Context, IntoElement, Window, px};
use gpui_component::{
    Disableable as _,
    button::{Button, ButtonVariants as _},
    menu::{DropdownMenu as _, PopupMenuItem},
};
use webview::Mode;

use super::{ChatView, Role};

impl ChatView {
    fn set_mode(&mut self, mode: Mode, cx: &mut Context<Self>) {
        self.mode = mode;
        crate::settings::save_mode(mode);
        cx.notify();
    }

    /// Stop the reply being written. What arrived so far stays in the transcript.
    pub(super) fn stop(&mut self, cx: &mut Context<Self>) {
        if !self.streaming || self.stopping {
            return;
        }
        // Stopping also stops a document going in parts, and tool results
        // going back to Copilot by themselves.
        self.cancel_parts();
        self.halt_tools();
        if self.retry_pending {
            // Nothing is being written yet: just give up on the resend.
            self.retry_pending = false;
            self.streaming = false;
            self.progress = None;
            self.push(Role::Notice, "Stopped.");
            cx.notify();
            return;
        }
        self.stopping = true;
        self.progress = Some("Stopping…".into());
        self.page.stop_generating();
        cx.notify();
    }

    pub(super) fn on_stopped(&mut self, ok: bool, error: Option<String>, cx: &mut Context<Self>) {
        self.stopping = false;
        if !self.streaming {
            // The reply finished on its own first.
            return;
        }
        if ok {
            self.streaming = false;
            self.pending_reply = None;
            self.progress = None;
            self.push(Role::Notice, error.unwrap_or_else(|| "Stopped.".into()));
            // Copilot counts a stopped turn too.
            self.schedule_history_refresh(cx);
            self.schedule_usage_refresh(cx);
        } else {
            self.progress = Some("Waiting for Copilot…".into());
            self.push(
                Role::Notice,
                format!("Couldn't stop: {}", error.unwrap_or_else(|| "no reason given".into())),
            );
        }
    }

    pub(super) fn render_mode_picker(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.entity().downgrade();
        let current = self.mode;
        Button::new("mode-picker")
            .ghost()
            .label(current.label())
            .tooltip("Response mode")
            .disabled(self.streaming)
            .dropdown_menu_with_anchor(Anchor::BottomLeft, move |menu, _: &mut Window, _| {
                Mode::ALL.iter().fold(menu.min_w(px(260.)), |menu, &mode| {
                    let view = view.clone();
                    menu.item(
                        PopupMenuItem::new(format!("{} — {}", mode.label(), mode.description()))
                            .checked(mode == current)
                            .on_click(move |_, _, cx| {
                                let _ = view.update(cx, |this, cx| this.set_mode(mode, cx));
                            }),
                    )
                })
            })
    }

    pub(super) fn render_send_or_stop(&self, cx: &mut Context<Self>) -> impl IntoElement {
        if self.streaming {
            Button::new("stop")
                .danger()
                .label(if self.stopping { "Stopping…" } else { "Stop" })
                .tooltip("Stop the reply (Esc)")
                .disabled(self.stopping)
                .on_click(cx.listener(|this, _, _, cx| this.stop(cx)))
        } else {
            Button::new("send")
                .primary()
                .label("Send")
                .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx)))
        }
    }
}
