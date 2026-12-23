//! Tools in the window's chat: the instructions go out with the first message,
//! Copilot's tool calls show as cards to allow or deny, and the results go back
//! to Copilot by themselves until it answers without calling one.

use std::sync::Arc;

use api::tools::{self, ToolCall, ToolChoice, ToolResult};
use gpui::{
    Context, IntoElement, ParentElement as _, SharedString, Styled as _,
    div, prelude::FluentBuilder as _, px,
};
use gpui_component::{
    ActiveTheme as _, Disableable as _, Sizable as _, h_flex,
    button::{Button, ButtonVariants as _},
    v_flex,
};

use super::{ChatView, Role};
use crate::tools::{ToolOutput, Toolbox};

/// Most automatic rounds (tools run, results sent) for one message from you.
const MAX_ROUNDS: u32 = 20;
/// The line between the tool instructions and what you typed.
const USER_MARKER: &str = "\n---\n\nThe user's message:\n\n";
/// Between your first message and the tool instructions that follow it.
const TOOLS_MARKER: &str = "\n\n---\n\n";
const INSTRUCTIONS_START: &str = "You are working with an agent";
/// Most characters of a tool's output shown in its card.
const SHOWN_OUTPUT: usize = 4_000;

#[derive(Clone)]
pub(super) enum RunState {
    /// Waiting for you to allow it.
    Waiting,
    Running,
    Done(ToolOutput),
    Denied,
}

#[derive(Clone)]
pub(super) struct ToolRun {
    pub id: u64,
    /// The reply that asked for it.
    pub message_id: u64,
    pub call: ToolCall,
    pub state: RunState,
    /// Its result has gone to Copilot (or never will).
    pub settled: bool,
}

impl ToolRun {
    fn resolved(&self) -> bool {
        matches!(self.state, RunState::Done(_) | RunState::Denied)
    }
}

impl ChatView {
    /// Tools are on and loaded.
    fn tools_ready(&self) -> Option<&Arc<Toolbox>> {
        self.toolbox.as_ref().filter(|toolbox| self.tools_on && !toolbox.is_empty())
    }

    pub(super) fn load_toolbox(&mut self, cx: &mut Context<Self>) {
        if self.toolbox_loading {
            return;
        }
        self.toolbox_loading = true;
        let load = cx.background_executor().spawn(async move { Toolbox::load() });
        cx.spawn(async move |this, cx| {
            let toolbox = load.await;
            this.update(cx, |this, cx| {
                this.toolbox_loading = false;
                if !toolbox.problems.is_empty() {
                    this.push(
                        Role::Notice,
                        format!("Tools: {}", toolbox.problems.join("; ")),
                    );
                }
                log::info!("tools: {} loaded ({})", toolbox.specs().len(), toolbox.sources.join("; "));
                this.toolbox = Some(Arc::new(toolbox));
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub(super) fn toggle_tools(&mut self, cx: &mut Context<Self>) {
        self.tools_on = !self.tools_on;
        crate::settings::save_tools_enabled(self.tools_on);
        if self.tools_on && self.toolbox.is_none() {
            self.load_toolbox(cx);
        }
        cx.notify();
    }

    /// Read `tools.json` again and restart the MCP servers.
    pub(super) fn reload_tools(&mut self, cx: &mut Context<Self>) {
        if self.toolbox_loading {
            return;
        }
        self.toolbox = None;
        // The tool list may have changed: describe it again.
        self.tools_announced = false;
        self.load_toolbox(cx);
        cx.notify();
    }

    /// What goes to Copilot for a message you typed: the tool instructions
    /// first, the first time in a conversation.
    pub(super) fn outgoing_text(&mut self, text: String) -> String {
        self.tool_rounds = 0;
        self.tool_nudged = false;
        self.tools_halted = false;
        // Calls still waiting when you write again are dropped.
        for run in &mut self.tool_runs {
            if !run.resolved() {
                if matches!(run.state, RunState::Waiting) {
                    run.state = RunState::Denied;
                }
            }
            run.settled = true;
        }
        let Some(toolbox) = self.tools_ready() else {
            return text;
        };
        if self.tools_announced {
            return text;
        }
        let instructions = tools::instructions(&toolbox.specs(), &ToolChoice::Auto);
        self.tools_announced = true;
        // Your message first: Copilot names the conversation after how it starts.
        format!("{text}{TOOLS_MARKER}{instructions}")
    }

    /// A message you sent, as it should read: without the tool instructions.
    pub(super) fn shown_user_text(text: &SharedString) -> SharedString {
        if let Some(at) = text.find(TOOLS_MARKER) {
            if text[at + TOOLS_MARKER.len()..].starts_with(INSTRUCTIONS_START) {
                return text[..at].to_string().into();
            }
        }
        // Sent by version 0.3.0, which put the instructions first.
        match text.find(USER_MARKER) {
            Some(at) if text.starts_with(INSTRUCTIONS_START) => text[at + USER_MARKER.len()..].to_string().into(),
            _ => text.clone(),
        }
    }

    /// Stop pressed: nothing more goes to Copilot by itself.
    pub(super) fn halt_tools(&mut self) {
        self.tools_halted = true;
        for run in &mut self.tool_runs {
            if matches!(run.state, RunState::Waiting) {
                run.state = RunState::Denied;
            }
            run.settled = true;
        }
    }

    pub(super) fn reset_tools(&mut self) {
        self.tool_runs.clear();
        self.tools_announced = false;
        self.tool_rounds = 0;
        self.tool_nudged = false;
        self.tools_halted = false;
    }

    /// A reply has finished: run the tools it calls, or ask again if Copilot
    /// said it can't. Returns whether something went back to Copilot.
    pub(super) fn after_reply(&mut self, index: Option<usize>, cx: &mut Context<Self>) -> bool {
        if self.tools_halted || !self.tools_announced {
            return false;
        }
        let (Some(index), Some(toolbox)) = (index, self.tools_ready().cloned()) else {
            return false;
        };
        let Some(message) = self.messages.get_mut(index) else {
            return false;
        };
        let parsed = tools::parse(&message.text, &toolbox.specs());
        if parsed.calls.is_empty() {
            if !self.tool_nudged && tools::needs_nudge(&parsed, &ToolChoice::Auto) {
                self.tool_nudged = true;
                self.push(
                    Role::Notice,
                    "Copilot said it can't run tools; asking it to write the call for the app to run.",
                );
                self.send_quietly(tools::nudge(), cx);
                return true;
            }
            return false;
        }
        message.tool_text = Some(parsed.text.into());
        let message_id = message.id;
        let mut to_start = Vec::new();
        for call in parsed.calls {
            let id = self.next_run;
            self.next_run += 1;
            let allowed = self.is_allowed(&call.name);
            self.tool_runs.push(ToolRun {
                id,
                message_id,
                call,
                state: RunState::Waiting,
                settled: false,
            });
            if allowed {
                to_start.push(id);
            }
        }
        for id in to_start {
            self.start_run(id, cx);
        }
        self.scroll.scroll_to_bottom();
        cx.notify();
        false
    }

    fn run_mut(&mut self, id: u64) -> Option<&mut ToolRun> {
        self.tool_runs.iter_mut().find(|run| run.id == id)
    }

    fn approve(&mut self, id: u64, always: bool, cx: &mut Context<Self>) {
        if always {
            if let Some(name) = self.run_mut(id).map(|run| run.call.name.clone()) {
                // Saved for next time, and allowed now without reloading the tools.
                if let Err(error) = crate::tools::save_always_allow(&name) {
                    self.push(Role::Notice, format!("Couldn't save to tools.json: {error}"));
                }
                self.extra_allowed.push(name);
            }
        }
        self.start_run(id, cx);
        if always {
            // Other waiting calls of that tool go too.
            let waiting: Vec<u64> = self
                .tool_runs
                .iter()
                .filter(|run| matches!(run.state, RunState::Waiting) && self.is_allowed(&run.call.name))
                .map(|run| run.id)
                .collect();
            for id in waiting {
                self.start_run(id, cx);
            }
        }
    }

    fn is_allowed(&self, name: &str) -> bool {
        self.extra_allowed.iter().any(|n| n == name)
            || self.toolbox.as_ref().is_some_and(|t| t.always_allow.iter().any(|n| n == name))
    }

    fn deny(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some(run) = self.run_mut(id) else { return };
        if !matches!(run.state, RunState::Waiting) {
            return;
        }
        run.state = RunState::Denied;
        let message_id = run.message_id;
        self.send_results_if_done(message_id, cx);
        cx.notify();
    }

    fn start_run(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some(toolbox) = self.toolbox.clone() else { return };
        let Some(run) = self.run_mut(id) else { return };
        if !matches!(run.state, RunState::Waiting) {
            return;
        }
        run.state = RunState::Running;
        let call = run.call.clone();
        log::info!("tool {} starts", call.name);
        let task = cx.background_executor().spawn(async move { toolbox.run(&call) });
        cx.spawn(async move |this, cx| {
            let output = task.await;
            this.update(cx, |this, cx| {
                let Some(run) = this.run_mut(id) else { return };
                log::info!("tool {} finished ({})", run.call.name, if output.ok { "ok" } else { "failed" });
                run.state = RunState::Done(output);
                let message_id = run.message_id;
                this.send_results_if_done(message_id, cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Once every call in a reply is done or denied, send Copilot the results.
    fn send_results_if_done(&mut self, message_id: u64, cx: &mut Context<Self>) {
        let runs: Vec<&ToolRun> = self.tool_runs.iter().filter(|run| run.message_id == message_id).collect();
        if runs.is_empty() || runs.iter().any(|run| !run.resolved()) || runs.iter().all(|run| run.settled) {
            return;
        }
        let results: Vec<ToolResult> = runs
            .iter()
            .map(|run| ToolResult {
                name: run.call.name.clone(),
                content: match &run.state {
                    RunState::Done(output) if output.ok => output.text.clone(),
                    RunState::Done(output) => format!("(the tool failed)\n{}", output.text),
                    _ => "(the user declined to run this tool)".into(),
                },
            })
            .collect();
        for run in self.tool_runs.iter_mut().filter(|run| run.message_id == message_id) {
            run.settled = true;
        }
        // You stopped, or have written since: the results stay here.
        if self.tools_halted || self.streaming {
            return;
        }
        self.tool_rounds += 1;
        if self.tool_rounds > MAX_ROUNDS {
            self.push(
                Role::Notice,
                format!("Paused after {MAX_ROUNDS} rounds of tools. Send a message to carry on."),
            );
            return;
        }
        self.send_quietly(tools::render_results(&results), cx);
    }

    /// Send Copilot a message that doesn't show as yours (results, a nudge).
    fn send_quietly(&mut self, text: String, cx: &mut Context<Self>) {
        if self.streaming || self.connection != super::Connection::Ready {
            return;
        }
        self.streaming = true;
        self.pending_reply = None;
        self.suggestions.clear();
        self.progress = Some("Sending tool results…".into());
        let id = self.next_id;
        self.next_id += 1;
        self.send(id, text, Vec::new());
        cx.notify();
    }

    // ---- Drawing ---------------------------------------------------------------------

    pub(super) fn render_tool_runs(&self, message_id: u64, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let runs: Vec<&ToolRun> = self.tool_runs.iter().filter(|run| run.message_id == message_id).collect();
        if runs.is_empty() {
            return None;
        }
        Some(
            v_flex()
                .w_full()
                .max_w(px(760.))
                .gap_2()
                .children(runs.into_iter().map(|run| self.render_tool_run(run, cx)))
                .into_any_element(),
        )
    }

    fn render_tool_run(&self, run: &ToolRun, cx: &mut Context<Self>) -> gpui::AnyElement {
        let theme = cx.theme().clone();
        let id = run.id;
        let (status, color) = match &run.state {
            RunState::Waiting => ("Waiting for you".to_string(), theme.warning),
            RunState::Running => ("Running…".to_string(), theme.muted_foreground),
            RunState::Done(output) if output.ok => ("Done".to_string(), theme.success),
            RunState::Done(_) => ("Failed".to_string(), theme.danger),
            RunState::Denied => ("Not run".to_string(), theme.muted_foreground),
        };
        let arguments = serde_json::to_string_pretty(&run.call.arguments).unwrap_or_default();
        // Code blocks get ids far from the messages' own.
        let block_id = (1 << 32) + run.id * 2;
        let output = match &run.state {
            RunState::Done(output) => {
                let mut text = output.text.clone();
                if text.len() > SHOWN_OUTPUT {
                    let mut cut = SHOWN_OUTPUT;
                    while !text.is_char_boundary(cut) {
                        cut -= 1;
                    }
                    text.truncate(cut);
                    text.push_str("\n… (the rest went to Copilot)");
                }
                Some(self.render_code_block(block_id + 1, 1, "text", text, cx))
            }
            _ => None,
        };
        let waiting = matches!(run.state, RunState::Waiting);
        v_flex()
            .w_full()
            .p_3()
            .gap_2()
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .bg(theme.secondary)
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .items_center()
                    .child(div().text_sm().font_weight(gpui::FontWeight::SEMIBOLD).child(format!("Tool: {}", run.call.name)))
                    .child(div().flex_1())
                    .child(div().text_xs().text_color(color).child(status)),
            )
            .child(self.render_code_block(block_id, 1, "json", arguments, cx))
            .when(waiting, |this| {
                this.child(
                    h_flex()
                        .gap_2()
                        .child(
                            Button::new(("tool-allow", id as usize))
                                .primary()
                                .small()
                                .label("Allow")
                                .on_click(cx.listener(move |this, _, _, cx| this.approve(id, false, cx))),
                        )
                        .child(
                            Button::new(("tool-always", id as usize))
                                .outline()
                                .small()
                                .label("Always allow this tool")
                                .on_click(cx.listener(move |this, _, _, cx| this.approve(id, true, cx))),
                        )
                        .child(
                            Button::new(("tool-deny", id as usize))
                                .ghost()
                                .small()
                                .label("Deny")
                                .on_click(cx.listener(move |this, _, _, cx| this.deny(id, cx))),
                        ),
                )
            })
            .children(output)
            .into_any_element()
    }

    /// The Tools on/off button beside the mode picker.
    pub(super) fn render_tools_toggle(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let label = match (self.tools_on, self.toolbox_loading, self.toolbox.as_ref()) {
            (false, _, _) => "Tools off".to_string(),
            (true, true, _) => "Tools…".to_string(),
            (true, false, Some(toolbox)) => format!("Tools ({})", toolbox.specs().len()),
            (true, false, None) => "Tools".to_string(),
        };
        Button::new("tools-toggle")
            .ghost()
            .label(label)
            .tooltip("Let Copilot use tools on this PC (scripts, files, MCP servers). Each call asks first.")
            .disabled(self.streaming)
            .on_click(cx.listener(|this, _, _, cx| this.toggle_tools(cx)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn your_message_shows_without_the_instructions() {
        let new = SharedString::from(format!("Count the files{TOOLS_MARKER}{INSTRUCTIONS_START} that runs tools..."));
        assert_eq!(ChatView::shown_user_text(&new).as_ref(), "Count the files");
        let old = SharedString::from(format!("{INSTRUCTIONS_START} that runs tools...{USER_MARKER}Count the files"));
        assert_eq!(ChatView::shown_user_text(&old).as_ref(), "Count the files");
        let plain = SharedString::from(format!("a{TOOLS_MARKER}b"));
        assert_eq!(ChatView::shown_user_text(&plain), plain);
    }
}
