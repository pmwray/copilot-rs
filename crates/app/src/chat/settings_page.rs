//! The settings cog menu and the settings page.

use gpui::{
    Anchor, Context, IntoElement, ParentElement as _, SharedString, Styled as _, Window, div,
    prelude::FluentBuilder as _, px,
};
use gpui_component::{
    ActiveTheme as _, Icon, Sizable as _, h_flex,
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
            .size_full()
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
    }
}
