// SPDX-License-Identifier: Apache-2.0

//! The tunnel ([`PROTOCOL.md`] §2): one WebSocket to the server, held open
//! and opened again after it drops, that carries calls to the local
//! connectors and their results back.
//!
//! [`PROTOCOL.md`]: https://github.com/agentrq/mesher-tunnel/blob/main/PROTOCOL.md

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures_util::{SinkExt as _, StreamExt as _};
use tokio::sync::{Notify, RwLock, mpsc};
use tokio::task::AbortHandle;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::http::StatusCode;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use url::Url;

use crate::config::Credentials;
use crate::connectors::Connectors;
use crate::enroll::server_url;
use crate::wire::{
    CLOSE_PROTOCOL, CLOSE_REPLACED, CLOSE_UNAUTHORIZED, LocalConnector, MAX_FRAME, MachineInfo,
    PROTOCOL, ServerFrame, TunnelFrame,
};

/// The tunnel's path on the server.
pub const TUNNEL_PATH: &str = "/api/v1/tunnel";

/// How long the server may take to answer `hello`.
const WELCOME_TIMEOUT: Duration = Duration::from_secs(30);

/// How long the tunnel waits between connections.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Backoff {
    /// After the first failure.
    pub first: Duration,
    /// At most.
    pub most: Duration,
}

impl Default for Backoff {
    fn default() -> Self {
        Self {
            first: Duration::from_secs(1),
            most: Duration::from_secs(60),
        }
    }
}

impl Backoff {
    /// The wait after `failures` failures in a row: doubling from
    /// [`Self::first`] up to [`Self::most`], then up to a quarter less, at
    /// random.
    #[must_use]
    pub fn wait(&self, failures: u32) -> Duration {
        let doubled = self
            .first
            .saturating_mul(1 << failures.saturating_sub(1).min(16));
        let wait = doubled.min(self.most);
        wait.mul_f64(1.0 - rand::random_range(0.0..0.25))
    }
}

/// Why the tunnel stopped for good.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stopped {
    /// The server no longer knows the machine.
    Revoked,
    /// Another connection of this machine took over.
    Replaced,
    /// The server does not speak this protocol.
    Protocol(String),
}

impl Stopped {
    /// The exit code of `serve` when the tunnel stops this way: distinct, so
    /// a service manager can be told not to start it again
    /// (`RestartPreventExitStatus=3 4 5`).
    #[must_use]
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Revoked => 3,
            Self::Replaced => 4,
            Self::Protocol(_) => 5,
        }
    }
}

impl std::fmt::Display for Stopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Revoked => f.write_str(
                "the server no longer knows this machine: it was removed, or its token revoked. \
                 Run `mesher-tunnel logout`, then `mesher-tunnel enroll` again",
            ),
            Self::Replaced => f.write_str(
                "another mesher-tunnel connected as this machine and took over; this one stops",
            ),
            Self::Protocol(reason) => write!(
                f,
                "the server does not speak this version of mesher-tunnel's protocol ({reason}): \
                 update mesher-tunnel"
            ),
        }
    }
}

/// The tunnel's WebSocket URL on `server`.
///
/// # Errors
///
/// `server` is not an http(s) URL.
pub fn tunnel_url(server: &str) -> Result<Url, String> {
    let base = server_url(server)?;
    let scheme = if base.scheme() == "http" { "ws" } else { "wss" };
    let mut url = base.clone();
    url.set_scheme(scheme)
        .map_err(|()| format!("{server} has no WebSocket URL"))?;
    let path = format!("{}{TUNNEL_PATH}", base.path().trim_end_matches('/'));
    url.set_path(&path);
    Ok(url)
}

/// What the tunnel serves and how.
pub struct Tunnel {
    /// The machine and its token.
    pub credentials: Credentials,
    /// What it says about itself.
    pub info: MachineInfo,
    /// The connectors it serves; replaced on reload.
    pub connectors: Arc<RwLock<Arc<Connectors>>>,
    /// Builds the connectors anew, for a reload.
    pub reload: Box<dyn Fn() -> Result<Connectors, String> + Send + Sync>,
    /// Notified to reload.
    pub reloads: Arc<Notify>,
    /// Waits between connections.
    pub backoff: Backoff,
    /// Where it says what happens.
    pub log: Box<dyn Fn(&str) + Send + Sync>,
}

/// How a connection ended.
enum Ended {
    /// The tunnel stops for good.
    Stop(Stopped),
    /// It connects again; `welcomed` says whether this one got that far.
    Again { welcomed: bool, why: String },
}

/// The calls running, by id, to cancel.
type Running = Arc<Mutex<HashMap<String, AbortHandle>>>;

impl Tunnel {
    /// Connects, serves, and connects again after each drop, until a close
    /// that a new connection can't fix.
    pub async fn run(&self) -> Stopped {
        crate::install_tls();
        let url = match tunnel_url(&self.credentials.server) {
            Ok(url) => url,
            Err(error) => return Stopped::Protocol(error),
        };
        let mut failures = 0;
        loop {
            match self.connection(&url).await {
                Ended::Stop(stopped) => return stopped,
                Ended::Again { welcomed, why } => {
                    failures = if welcomed { 1 } else { failures + 1 };
                    let wait = self.backoff.wait(failures);
                    (self.log)(&format!(
                        "disconnected ({why}); connecting again in {:.1}s",
                        wait.as_secs_f64()
                    ));
                    tokio::time::sleep(wait).await;
                }
            }
        }
    }

    /// What the connectors advertise now.
    async fn advertised(&self) -> Vec<LocalConnector> {
        let connectors = Arc::clone(&*self.connectors.read().await);
        connectors.advertise().await
    }

    /// One connection, from the handshake until it ends.
    async fn connection(&self, url: &Url) -> Ended {
        let again = |why: String| Ended::Again {
            welcomed: false,
            why,
        };
        let mut request = match url.as_str().into_client_request() {
            Ok(request) => request,
            Err(error) => return Ended::Stop(Stopped::Protocol(error.to_string())),
        };
        let headers = request.headers_mut();
        let bearer = format!("Bearer {}", self.credentials.token);
        let agent = format!("mesher-tunnel/{}", crate::VERSION);
        for (name, value) in [("authorization", bearer), ("user-agent", agent)] {
            match value.parse() {
                Ok(value) => {
                    headers.insert(name, value);
                }
                Err(_) => return Ended::Stop(Stopped::Revoked),
            }
        }
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_FRAME))
            .max_frame_size(Some(MAX_FRAME));
        let connected =
            tokio_tungstenite::connect_async_with_config(request, Some(config), false).await;
        let mut socket = match connected {
            Ok((socket, _)) => socket,
            Err(WsError::Http(response)) if response.status() == StatusCode::UNAUTHORIZED => {
                return Ended::Stop(Stopped::Revoked);
            }
            Err(error) => return again(error.to_string()),
        };
        let hello = TunnelFrame::Hello {
            protocol: PROTOCOL,
            version: crate::VERSION.to_owned(),
            machine: self.info.clone(),
            connectors: self.advertised().await,
        };
        if let Err(error) = socket.send(text(&hello)).await {
            return again(error.to_string());
        }
        let welcome = tokio::time::timeout(WELCOME_TIMEOUT, async {
            loop {
                match socket.next().await {
                    Some(Ok(Message::Text(text))) => {
                        if let Ok(frame @ ServerFrame::Welcome { .. }) = serde_json::from_str(&text)
                        {
                            return Ok(frame);
                        }
                    }
                    Some(Ok(Message::Close(frame))) => {
                        return Err(closed(frame.map(|f| u16::from(f.code))));
                    }
                    Some(Ok(_)) => {}
                    Some(Err(error)) => return Err(again(error.to_string())),
                    None => return Err(again("the server closed the connection".into())),
                }
            }
        })
        .await;
        let welcome = match welcome {
            Ok(Ok(welcome)) => welcome,
            Ok(Err(ended)) => return ended,
            Err(_) => return again("the server did not answer hello".into()),
        };
        if let ServerFrame::Welcome {
            machine, profiles, ..
        } = &welcome
        {
            (self.log)(&format!(
                "connected to {} as {} (profiles: {})",
                self.credentials.server,
                machine.name,
                profiles.join(", ")
            ));
        }
        let ended = self.serve(&mut socket).await;
        match ended {
            Ended::Again { why, .. } => Ended::Again {
                welcomed: true,
                why,
            },
            stop @ Ended::Stop(_) => stop,
        }
    }

    /// Carries frames both ways until the connection ends.
    async fn serve<S>(&self, socket: &mut S) -> Ended
    where
        S: futures_util::Stream<Item = Result<Message, WsError>>
            + futures_util::Sink<Message, Error = WsError>
            + Unpin,
    {
        let (results, mut outgoing) = mpsc::unbounded_channel::<TunnelFrame>();
        let running = Running::default();
        let again = |why: String| Ended::Again {
            welcomed: true,
            why,
        };
        let ended = loop {
            tokio::select! {
                message = socket.next() => match message {
                    Some(Ok(Message::Text(text))) => {
                        let Ok(frame) = serde_json::from_str::<ServerFrame>(&text) else {
                            // A frame of a newer server: ignored.
                            continue;
                        };
                        self.take(frame, &results, &running).await;
                    }
                    Some(Ok(Message::Close(frame))) => {
                        break closed(frame.map(|f| u16::from(f.code)));
                    }
                    Some(Ok(_)) => {}
                    Some(Err(error)) => break again(error.to_string()),
                    None => break again("the server closed the connection".into()),
                },
                Some(frame) = outgoing.recv() => {
                    if let Err(error) = socket.send(text(&frame)).await {
                        break again(error.to_string());
                    }
                }
                () = self.reloads.notified() => {
                    match (self.reload)() {
                        Ok(connectors) => {
                            *self.connectors.write().await = Arc::new(connectors);
                            let connectors = self.advertised().await;
                            (self.log)(&format!("advertising {} connectors", connectors.len()));
                            let advertise = TunnelFrame::Advertise { connectors };
                            if let Err(error) = socket.send(text(&advertise)).await {
                                break again(error.to_string());
                            }
                        }
                        Err(error) => (self.log)(&format!("not reloaded: {error}")),
                    }
                }
            }
        };
        // The calls still running end with the connection.
        for (_, call) in running
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain()
        {
            call.abort();
        }
        ended
    }

    /// Acts on a frame from the server.
    async fn take(
        &self,
        frame: ServerFrame,
        results: &mpsc::UnboundedSender<TunnelFrame>,
        running: &Running,
    ) {
        match frame {
            ServerFrame::Call {
                id,
                connector,
                tool,
                arguments,
                timeout_ms,
            } => {
                let connectors = Arc::clone(&*self.connectors.read().await);
                let (results, done) = (results.clone(), Arc::clone(running));
                let call_id = id.clone();
                let mut calls = running.lock().unwrap_or_else(PoisonError::into_inner);
                let task = tokio::spawn(async move {
                    let call = connectors.call(&connector, &tool, arguments);
                    let limit = Duration::from_millis(timeout_ms);
                    let outcome = tokio::time::timeout(limit, call).await.unwrap_or_else(|_| {
                        Err(format!("the call took longer than {timeout_ms} ms"))
                    });
                    done.lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .remove(&call_id);
                    let _ = results.send(sized(TunnelFrame::result(call_id, outcome)));
                });
                calls.insert(id, task.abort_handle());
            }
            ServerFrame::Cancel { id } => {
                let call = running
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&id);
                if let Some(call) = call {
                    call.abort();
                    let cancelled = TunnelFrame::result(id, Err("cancelled".into()));
                    let _ = results.send(cancelled);
                }
            }
            ServerFrame::Welcome { .. } => {}
        }
    }
}

/// How a close with `code` ends the tunnel.
fn closed(code: Option<u16>) -> Ended {
    match code {
        Some(CLOSE_UNAUTHORIZED) => Ended::Stop(Stopped::Revoked),
        Some(CLOSE_REPLACED) => Ended::Stop(Stopped::Replaced),
        Some(CLOSE_PROTOCOL) => Ended::Stop(Stopped::Protocol(format!("close {CLOSE_PROTOCOL}"))),
        Some(code) => Ended::Again {
            welcomed: false,
            why: format!("the server closed the connection ({code})"),
        },
        None => Ended::Again {
            welcomed: false,
            why: "the server closed the connection".into(),
        },
    }
}

/// `frame`, or an error in its place when it would be larger than a frame
/// may be.
fn sized(frame: TunnelFrame) -> TunnelFrame {
    match &frame {
        TunnelFrame::Result { id, .. }
            if serde_json::to_vec(&frame).map_or(0, |bytes| bytes.len()) > MAX_FRAME =>
        {
            TunnelFrame::result(id.clone(), Err("the result is larger than 16 MiB".into()))
        }
        _ => frame,
    }
}

/// `frame` as a text message.
fn text(frame: &TunnelFrame) -> Message {
    Message::text(serde_json::to_string(frame).unwrap_or_default())
}

#[cfg(test)]
mod tests;
