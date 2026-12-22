//! The running API server, which the settings page can move to another port.

use api::{ApiCall, ServerConfig, ServerHandle};

pub struct ApiServer {
    calls: flume::Sender<ApiCall>,
    handle: Option<ServerHandle>,
    /// Why the server isn't running, if it isn't.
    error: Option<String>,
    port: u16,
}

impl ApiServer {
    /// Start on `port`; a failure (port in use) is kept for the status line.
    pub fn start(port: u16, calls: flume::Sender<ApiCall>) -> Self {
        let mut server = Self {
            calls,
            handle: None,
            error: None,
            port,
        };
        if let Err(error) = server.listen(port) {
            log::error!("API server not started: {error}");
        }
        server
    }

    /// Port the server is on, or was asked to use.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Move to another port. The new port is opened before the old one closes,
    /// so a failure leaves the server where it was.
    pub fn listen(&mut self, port: u16) -> Result<(), String> {
        if self.handle.is_some() && self.port == port {
            return Ok(());
        }
        match api::spawn(ServerConfig::on_port(port), self.calls.clone()) {
            Ok(handle) => {
                if let Some(old) = self.handle.replace(handle) {
                    old.stop();
                }
                self.port = port;
                self.error = None;
                Ok(())
            }
            Err(error) => {
                let message = format!("{error:#}");
                if self.handle.is_none() {
                    self.port = port;
                    self.error = Some(message.clone());
                }
                Err(message)
            }
        }
    }

    /// The base URL clients use, when running.
    pub fn url(&self) -> Option<String> {
        let handle = self.handle.as_ref()?;
        Some(format!("http://{}/v1", handle.config.addr))
    }

    pub fn status(&self) -> String {
        match (&self.handle, &self.error) {
            (Some(handle), _) => {
                let key = if handle.config.api_key.is_some() { " (key required)" } else { "" };
                format!("API: http://{}/v1{key}", handle.config.addr)
            }
            (None, Some(error)) => format!("API not started: {error}"),
            (None, None) => "API not started".into(),
        }
    }
}
