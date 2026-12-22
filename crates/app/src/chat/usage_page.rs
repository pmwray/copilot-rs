//! The usage page (from the cog menu) and the status bar under the chat.

use gpui::{
    Context, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, div, prelude::FluentBuilder as _, px, relative,
};
use gpui_component::{
    ActiveTheme as _, h_flex,
    button::{Button, ButtonVariants as _},
    v_flex,
};

use super::ChatView;
use crate::usage::{Meter, estimate_tokens, now, reset_text, short_count};

/// Meters shown in the status bar, most important first.
const STATUS_METERS: [&str; 3] = ["CostQuota", "TotalTurnUsage", "FileReference"];

impl ChatView {
    pub(super) fn open_usage(&mut self, cx: &mut Context<Self>) {
        self.usage_open = true;
        self.settings_open = false;
        self.page.refresh_usage();
        cx.notify();
    }

    fn context_line(&self) -> String {
        let chars = self.context_chars();
        format!(
            "≈{} tokens ({} characters)",
            short_count(estimate_tokens(chars)),
            short_count(chars)
        )
    }

    fn turns_line(&self) -> Option<String> {
        self.turns
            .map(|(used, max)| format!("{used} of {max} messages in this chat"))
    }

    pub(super) fn render_status_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let time = now();
        let sep = || div().text_color(theme.border).child("|");
        let item = |meter: &Meter| {
            let color = if meter.is_low() { theme.danger } else { theme.muted_foreground };
            let mut text = format!("{} {}/{}", meter.label, meter.remaining.max(0), meter.total);
            if meter.is_low() {
                if let Some(at) = meter.reset_at {
                    text.push_str(&format!(", {}", reset_text(at, time)));
                }
            }
            div().text_color(color).child(text)
        };

        let mut usage_items = h_flex().gap_2().items_center();
        match &self.usage {
            Some(usage) => {
                let mut first = true;
                for meter in STATUS_METERS.iter().filter_map(|r| usage.meter(r)) {
                    if !first {
                        usage_items = usage_items.child(sep());
                    }
                    first = false;
                    usage_items = usage_items.child(item(meter));
                }
            }
            None => usage_items = usage_items.child("Usage: waiting for Copilot"),
        }

        h_flex()
            .w_full()
            .flex_none()
            .px_4()
            .py_1()
            .gap_4()
            .justify_between()
            .border_t_1()
            .border_color(theme.border)
            .text_xs()
            .text_color(theme.muted_foreground)
            .overflow_hidden()
            .child(
                div()
                    .id("status-usage")
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .cursor_pointer()
                    .hover(|style| style.text_color(theme.foreground))
                    .child(usage_items)
                    .on_click(cx.listener(|this, _, _, cx| this.open_usage(cx))),
            )
            .child(
                h_flex()
                    .flex_none()
                    .whitespace_nowrap()
                    .gap_2()
                    .items_center()
                    .when_some(self.turns_line(), |this, line| this.child(line).child(sep()))
                    .child(format!("Context {}", self.context_line())),
            )
    }

    pub(super) fn render_usage_page(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let time = now();
        let help = |text: SharedString| div().text_xs().text_color(theme.muted_foreground).child(text);

        let meter_row = |meter: &Meter| {
            let fraction = if meter.total > 0 {
                (meter.remaining.max(0) as f32 / meter.total as f32).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let color = if meter.is_low() { theme.danger } else { theme.primary };
            h_flex()
                .w_full()
                .gap_4()
                .items_center()
                .child(div().w(px(150.)).text_sm().child(meter.label.clone()))
                .child(
                    div()
                        .w(px(220.))
                        .h(px(8.))
                        .rounded_full()
                        .bg(theme.muted)
                        .child(div().h_full().w(relative(fraction)).rounded_full().bg(color)),
                )
                .child(
                    div()
                        .w(px(110.))
                        .text_sm()
                        .text_color(if meter.is_low() { theme.danger } else { theme.foreground })
                        .child(meter.summary()),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(meter.reset_at.map(|at| reset_text(at, time)).unwrap_or_default()),
                )
        };

        let allowances = match &self.usage {
            Some(usage) => {
                let age = (time - usage.read_at).max(0);
                let read = if age < 60 {
                    "Read from Copilot just now.".to_string()
                } else {
                    format!("Read from Copilot {} min ago.", age / 60)
                };
                v_flex()
                    .gap_3()
                    .children(usage.meters.iter().map(meter_row))
                    .when_some(usage.storage, |this, (used, total)| {
                        this.child(
                            h_flex()
                                .gap_4()
                                .child(div().w(px(150.)).text_sm().child("OneDrive storage"))
                                .child(div().text_sm().child(format!(
                                    "{} of {} used",
                                    crate::attachments::human_size(used),
                                    crate::attachments::human_size(total)
                                ))),
                        )
                    })
                    .child(help(read.into()))
            }
            None => v_flex().child(help(
                "Copilot hasn't reported usage yet. It does when its page loads and after each reply."
                    .into(),
            )),
        };

        v_flex()
            .id("usage-page")
            .size_full()
            .overflow_y_scroll()
            .p_6()
            .gap_6()
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .child(div().text_xl().font_weight(gpui::FontWeight::SEMIBOLD).child("Usage"))
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Button::new("refresh-usage")
                                    .ghost()
                                    .label("Refresh")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.page.refresh_usage();
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("close-usage")
                                    .ghost()
                                    .label("Back to chat")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.usage_open = false;
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .child(
                v_flex()
                    .gap_3()
                    .child(div().text_lg().child("Allowances"))
                    .child(help(
                        "Copilot's limits for this account. When one runs out Copilot turns that \
                         feature off until it resets (the daily allowance blocks chatting)."
                            .into(),
                    ))
                    .child(allowances),
            )
            .child(
                v_flex()
                    .gap_2()
                    .child(div().text_lg().child("This conversation"))
                    .child(div().text_sm().child(
                        self.turns_line()
                            .unwrap_or_else(|| "Message limit: shown after Copilot's next reply.".into()),
                    ))
                    .child(div().text_sm().child(format!("Context {}", self.context_line())))
                    .child(help(
                        "Copilot doesn't report tokens. This estimate counts what was sent and \
                         received in this window, documents pasted as text included, at about \
                         four characters a token."
                            .into(),
                    )),
            )
    }
}
