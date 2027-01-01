//! Native Copilot client: GPUI front end over hidden WebView2 copilot.com pages.

mod api_server;
mod api_tabs;
mod assets;
mod attachments;
mod chat;
mod documents;
mod settings;
mod theme;
mod tools;
mod tray;
mod usage;

use std::time::Duration;

use gpui::{AppContext as _, Bounds, TitlebarOptions, WindowBounds, WindowOptions, px, size};
use gpui_component::Root;

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    let site = settings::site();
    let capture = settings::capture();
    webview::configure(site, capture);
    log::info!("using {}{}", site.label(), if capture { "; recording a capture" } else { "" });
    if capture {
        log::info!("capture file: {}", webview::capture_path().display());
    }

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
    // the window, which owns the sidebar list. The tab manager outlives the
    // server, so the settings page can move the server to another port.
    let api = if std::env::var("COPILOT_API").as_deref() == Ok("0") {
        None
    } else {
        let (calls_tx, calls_rx) = flume::unbounded();
        let (ops_tx, ops_rx) = flume::unbounded();
        let control = api_tabs::spawn(host.clone(), calls_rx, ops_tx);
        let server = api_server::ApiServer::start(settings::api_port(), calls_tx);
        Some(chat::Api {
            server,
            main_ops: ops_rx,
            control,
        })
    };

    let shutdown_host = host.clone();
    gpui_platform::application()
        .with_assets(assets::Assets)
        .run(move |cx| {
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
                    let view = cx.new(|cx| chat::ChatView::new(page, page_events, api, window, cx));
                    cx.new(|cx| Root::new(view, window, cx))
                },
            )
            .detach();
            cx.on_window_closed(move |cx, _| {
                if cx.windows().is_empty() {
                    tray::shutdown();
                    // Close the pages cleanly first so WebView2 saves cookies and storage.
                    shutdown_host.shutdown(Duration::from_secs(3));
                    cx.quit();
                }
            })
            .detach();
        });
}
