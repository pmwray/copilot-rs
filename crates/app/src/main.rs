//! Native Copilot client: GPUI front end over hidden WebView2 copilot.com pages.

mod api_tabs;
mod attachments;
mod chat;
mod theme;

use std::time::Duration;

use gpui::{AppContext as _, Bounds, TitlebarOptions, WindowBounds, WindowOptions, px, size};
use gpui_component::Root;

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    let host = match webview::spawn() {
        Ok(host) => host,
        Err(error) => {
            eprintln!("Could not start the Copilot web session: {error:#}");
            std::process::exit(1);
        }
    };
    let (page, page_events) = host.open_tab("Copilot — sign in", false);

    // Local OpenAI-compatible API (set COPILOT_API=0 to turn it off). Chat
    // requests run in their own hidden tabs; conversation-list requests come to
    // the window, which owns the sidebar list.
    let (main_ops, api_control, api_status) = if std::env::var("COPILOT_API").as_deref() == Ok("0") {
        (None, None, "API off".to_string())
    } else {
        let config = api::ServerConfig::from_env();
        match api::spawn(config.clone()) {
            Ok(calls) => {
                let (ops_tx, ops_rx) = flume::unbounded();
                let control = api_tabs::spawn(host.clone(), calls, ops_tx);
                let key = if config.api_key.is_some() { " (key required)" } else { "" };
                (Some(ops_rx), Some(control), format!("API: http://{}/v1{key}", config.addr))
            }
            Err(error) => {
                log::error!("API server not started: {error:#}");
                (None, None, format!("API not started: {error:#}"))
            }
        }
    };

    let shutdown_host = host.clone();
    gpui_platform::application().run(move |cx| {
        gpui_component::init(cx);
        theme::init(cx);

        let bounds = Bounds::centered(None, size(px(1000.), px(760.)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some("Copilot".into()),
                    ..Default::default()
                }),
                app_id: Some("copilot-rs".into()),
                ..Default::default()
            },
            move |window, cx| {
                let view = cx.new(|cx| {
                    chat::ChatView::new(
                        page,
                        page_events,
                        main_ops,
                        api_control,
                        api_status.into(),
                        window,
                        cx,
                    )
                });
                cx.new(|cx| Root::new(view, window, cx))
            },
        )
        .detach();
        cx.on_window_closed(move |cx, _| {
            if cx.windows().is_empty() {
                // Close the pages cleanly first so WebView2 saves cookies and storage.
                shutdown_host.shutdown(Duration::from_secs(3));
                cx.quit();
            }
        })
        .detach();
    });
}
