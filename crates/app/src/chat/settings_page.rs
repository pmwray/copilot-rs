//! The settings cog menu and the settings page.

use gpui::{
    Anchor, Context, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, Window, div, prelude::FluentBuilder as _, px,
};
use gpui_component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, h_flex,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    input::Input,
    menu::{DropdownMenu as _, PopupMenuItem},
    v_flex,
};

use super::{ChatView, Connection};
use crate::assets::SETTINGS_ICON;

impl ChatView {
    /// The cog in the sidebar header: theme, the web page, reload, settings.
    pub(super) fn render_settings_menu(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.entity().downgrade();
        let page_visible = self.page_visible;
        Button::new("settings-menu")
            .ghost()
            .small()
            .icon(Icon::empty().path(SETTINGS_ICON))
            .tooltip("Settings")
            .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, window, cx| {
                let current = crate::theme::current(cx);
                let names = crate::theme::names(cx);
                let (toggle, reload, settings, usage) =
                    (view.clone(), view.clone(), view.clone(), view.clone());
                menu.min_w(px(200.))
                    .submenu("Theme", window, cx, move |menu, _, _| {
                        names.iter().fold(menu, |menu, name| {
                            let name = name.clone();
                            menu.item(
                                PopupMenuItem::new(name.clone())
                                    .checked(name == current)
                                    .on_click(move |_, _, cx| crate::theme::choose(&name, cx)),
                            )
                        })
                    })
                    .item(
                        PopupMenuItem::new(if page_visible {
                            "Hide web page"
                        } else {
                            "Show web page"
                        })
                        .on_click(move |_, _, cx| {
                            let _ = toggle.update(cx, |this, cx| {
                                let visible = !this.page_visible;
                                this.set_page_visible(visible);
                                cx.notify();
                            });
                        }),
                    )
                    .item(PopupMenuItem::new("Reload session").on_click(move |_, _, cx| {
                        let _ = reload.update(cx, |this, cx| {
                            this.connection = Connection::Starting;
                            this.page.reload();
                            cx.notify();
                        });
                    }))
                    .separator()
                    .item(PopupMenuItem::new("Usage…").on_click(move |_, _, cx| {
                        let _ = usage.update(cx, |this, cx| this.open_usage(cx));
                    }))
                    .item(PopupMenuItem::new("Settings…").on_click(move |_, window, cx| {
                        let _ = settings.update(cx, |this, cx| this.open_settings(window, cx));
                    }))
            })
    }

    fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.settings_open = true;
        self.usage_open = false;
        self.settings_note = None;
        let port = match &self.api_server {
            Some(server) => server.port(),
            None => crate::settings::api_port(),
        };
        self.port_input
            .update(cx, |state, cx| state.set_value(port.to_string(), window, cx));
        cx.notify();
    }

    fn save_settings(&mut self, cx: &mut Context<Self>) {
        let text = self.port_input.read(cx).value().to_string();
        let port = match crate::settings::parse_port(&text) {
            Ok(port) => port,
            Err(message) => {
                self.settings_note = Some((false, message.into()));
                cx.notify();
                return;
            }
        };
        let note = match &mut self.api_server {
            None => {
                crate::settings::save_api_port(port);
                (true, "Saved. The API is turned off (COPILOT_API=0) for this run.".to_string())
            }
            Some(server) => match server.listen(port) {
                Ok(()) => {
                    crate::settings::save_api_port(port);
                    let url = server.url().unwrap_or_default();
                    (true, format!("The API is now on {url}. Point your apps at the new address."))
                }
                Err(error) => (false, format!("Couldn't use port {port}: {error}")),
            },
        };
        self.settings_note = Some((note.0, note.1.into()));
        cx.notify();
    }

    pub(super) fn render_settings_page(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let env_port = api::ServerConfig::port_from_env();
        let url = self.api_server.as_ref().and_then(|s| s.url());
        let field_label = |text: &'static str| {
            div().text_sm().font_weight(gpui::FontWeight::SEMIBOLD).child(text)
        };
        let help = |text: SharedString| div().text_xs().text_color(theme.muted_foreground).child(text);

        v_flex()
            .id("settings-page")
            .size_full()
            .overflow_y_scroll()
            .p_6()
            .gap_6()
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .child(div().text_xl().font_weight(gpui::FontWeight::SEMIBOLD).child("Settings"))
                    .child(
                        Button::new("close-settings")
                            .ghost()
                            .label("Back to chat")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.settings_open = false;
                                cx.notify();
                            })),
                    ),
            )
            .child(self.render_service_settings(cx))
            .child(
                v_flex()
                    .gap_2()
                    .max_w(px(520.))
                    .child(div().text_lg().child("API server"))
                    .child(help(
                        "Other apps reach Copilot through an OpenAI-compatible API on this computer."
                            .into(),
                    ))
                    .child(field_label("Port"))
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(div().w(px(140.)).child(Input::new(&self.port_input)))
                            .child(
                                Button::new("save-settings")
                                    .primary()
                                    .label("Save")
                                    .on_click(cx.listener(|this, _, _, cx| this.save_settings(cx))),
                            ),
                    )
                    .child(help(match &url {
                        Some(url) => format!("Running at {url}").into(),
                        None => "Not running.".into(),
                    }))
                    .when_some(env_port, |this, port| {
                        this.child(help(
                            format!(
                                "COPILOT_API_PORT={port} chose the port for this run; \
                                 a port saved here is used when it isn't set."
                            )
                            .into(),
                        ))
                    })
                    .when_some(self.settings_note.clone(), |this, (ok, message)| {
                        this.child(
                            div()
                                .text_sm()
                                .text_color(if ok { theme.success } else { theme.danger })
                                .child(message),
                        )
                    }),
            )
            .child(
                v_flex()
                    .gap_2()
                    .max_w(px(520.))
                    .child(div().text_lg().child("Attachments"))
                    .child(
                        Checkbox::new("files-as-text")
                            .label("Paste documents into the message as text")
                            .checked(crate::settings::files_as_text())
                            .on_click(|checked, window, _| {
                                crate::settings::save_files_as_text(*checked);
                                window.refresh();
                            }),
                    )
                    .child(help(
                        "Word, PowerPoint, Excel, PDF and text files are turned into Markdown, \
                         keeping headings, bullet points and tables. This happens anyway when \
                         Copilot's upload is unavailable. Images are always uploaded. A message \
                         holds about 128,000 characters, so long documents are cut short."
                            .into(),
                    )),
            )
            .child(self.render_window_settings(cx))
            .child(self.render_tools_settings(cx))
    }

    fn render_service_settings(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let help = |text: SharedString| div().text_xs().text_color(theme.muted_foreground).child(text);
        let running = webview::site();
        let saved_site = crate::settings::site();
        let saved_capture = crate::settings::capture();
        let restart = saved_site != running;
        v_flex()
            .gap_2()
            .max_w(px(620.))
            .child(div().text_lg().child("Copilot service"))
            .child(help(format!("Using {}.", running.label()).into()))
            .child(
                Checkbox::new("site-m365")
                    .label("Use Microsoft 365 Copilot (work account) — experimental")
                    .checked(saved_site == webview::Site::M365)
                    .on_click(|checked, window, _| {
                        crate::settings::save_site(if *checked { webview::Site::M365 } else { webview::Site::Consumer });
                        window.refresh();
                    }),
            )
            .child(help(
                "Opens copilot.cloud.microsoft instead of copilot.com; sign in with your work \
                 account when its page appears. Built without access to M365 Copilot, so sending \
                 and reading replies are a best guess: replies are read from the page. History, \
                 usage, modes and rename/delete may not work. Check your organisation allows \
                 tools like this before using it."
                    .into(),
            ))
            .child(
                Checkbox::new("capture")
                    .label("Record a capture (socket and request traffic, tokens removed)")
                    .checked(saved_capture)
                    .on_click(|checked, window, _| {
                        crate::settings::save_capture(*checked);
                        window.refresh();
                    }),
            )
            .child(help(
                format!(
                    "Writes {} so the M365 protocol can be worked out. It holds the text of the \
                     messages sent while it records, so record only a harmless test chat, and \
                     check it before sharing it. Turn it off afterwards.",
                    webview::capture_path().display()
                )
                .into(),
            ))
            .child(
                h_flex().gap_2().child(
                    Button::new("open-capture-folder")
                        .label("Open the capture folder")
                        .on_click(|_, _, cx| cx.open_with_system(&webview::app_data_dir())),
                ),
            )
            .when(restart || saved_capture != webview::capturing(), |this| {
                this.child(
                    div()
                        .text_sm()
                        .text_color(theme.warning)
                        .child("Restart the app for this to take effect."),
                )
            })
    }

    fn render_window_settings(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let help = |text: SharedString| div().text_xs().text_color(theme.muted_foreground).child(text);
        let taken = crate::tray::shortcut_state() == crate::tray::ShortcutState::Taken;
        v_flex()
            .gap_2()
            .max_w(px(620.))
            .child(div().text_lg().child("Tray and floating window"))
            .child(help(
                "Closing the window hides it in the tray (next to the clock); click the tray icon \
                 for the small floating window, or right-click it to quit."
                    .into(),
            ))
            .child(
                Checkbox::new("global-shortcut")
                    .label("Alt+Space opens the floating window from any app")
                    .checked(crate::settings::global_shortcut())
                    .on_click(|checked, window, _| {
                        crate::settings::save_global_shortcut(*checked);
                        crate::tray::set_shortcut(*checked);
                        window.refresh();
                    }),
            )
            .child(help(
                "While this is on, Alt+Space no longer opens the window menu (move, size, close) \
                 in other apps."
                    .into(),
            ))
            .when(taken, |this| {
                this.child(
                    div()
                        .text_sm()
                        .text_color(theme.danger)
                        .child("Another program already uses Alt+Space (PowerToys Run, for example), so it isn't available."),
                )
            })
    }

    fn render_tools_settings(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let help = |text: SharedString| div().text_xs().text_color(theme.muted_foreground).child(text);
        let view = cx.entity().downgrade();
        let status: Vec<SharedString> = match (&self.toolbox, self.toolbox_loading) {
            (_, true) => vec!["Loading tools…".into()],
            (None, false) => vec!["Not loaded (tools are off).".into()],
            (Some(toolbox), false) => std::iter::once(format!("Workspace folder: {}", toolbox.workspace.display()))
                .chain(toolbox.sources.iter().cloned())
                .map(SharedString::from)
                .collect(),
        };
        let problems: Vec<SharedString> = self
            .toolbox
            .as_ref()
            .map(|t| t.problems.iter().cloned().map(SharedString::from).collect())
            .unwrap_or_default();
        v_flex()
            .gap_2()
            .max_w(px(620.))
            .child(div().text_lg().child("Tools"))
            .child(
                Checkbox::new("tools-on")
                    .label("Let Copilot use tools in this window's chat")
                    .checked(self.tools_on)
                    .on_click(move |_, _, cx| {
                        let _ = view.update(cx, |this, cx| this.toggle_tools(cx));
                    }),
            )
            .child(help(
                "Copilot can run PowerShell, cmd and bash scripts, read and edit files, and use the \
                 MCP servers and command-line programs listed in tools.json. Every call shows in the \
                 chat and waits for Allow, unless you chose \"Always allow\" for that tool. Each round \
                 of results is another Copilot message."
                    .into(),
            ))
            .children(status.into_iter().map(|line| div().text_sm().child(line)))
            .children(problems.into_iter().map(|line| div().text_sm().text_color(theme.danger).child(line)))
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("open-tools-json")
                            .outline()
                            .label("Open tools.json")
                            .on_click(cx.listener(|this, _, _, cx| match crate::tools::ensure_config() {
                                Ok(path) => cx.open_with_system(&path),
                                Err(error) => {
                                    this.settings_note = Some((false, format!("Couldn't create tools.json: {error}").into()));
                                    cx.notify();
                                }
                            })),
                    )
                    .child(
                        Button::new("reload-tools")
                            .outline()
                            .label("Reload tools")
                            .disabled(!self.tools_on || self.toolbox_loading)
                            .on_click(cx.listener(|this, _, _, cx| this.reload_tools(cx))),
                    ),
            )
            .child(help(
                "tools.json: \"workspace\" (where relative paths start; default your user folder), \
                 \"builtin\" (true/false), \"alwaysAllow\" (tool names), \"mcpServers\" (the same format \
                 as Claude and VS Code) and \"commands\" (programs with {placeholders} in their args). \
                 Reload after editing it."
                    .into(),
            ))
    }
}
