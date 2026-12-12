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
use hyper_util::client::proxy::matcher::Matcher;
use tokio::sync::{Notify, RwLock, mpsc};
use tokio::task::AbortHandle;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::http::{HeaderValue, StatusCode};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use url::Url;

use crate::config::Credentials;
use crate::connectors::Connectors;
use crate::enroll::server_url;
use crate::wire::{
    CLOSE_PROTOCOL, CLOSE_REPLACED, CLOSE_UNAUTHORIZED, LocalConnector, MAX_FRAME, MachineInfo,
    PROTOCOL, ServerFrame, TunnelFrame, WelcomeMachine,
};

/// The tunnel's path on the server.
pub const TUNNEL_PATH: &str = "/api/v1/tunnel";

/// How long the server may take to answer `hello`.
pub const WELCOME_TIMEOUT: Duration = Duration::from_secs(30);

/// How long the tunnel waits to list again the tools of connectors that
/// could not list them: a local server not up yet, say.
pub const RELIST_AFTER: Duration = Duration::from_secs(30);

/// How many results may wait to be sent: a call that finds the queue full
/// waits for room.
const QUEUE: usize = 64;

/// The tunnel's side of the connection.
type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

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
    // From http(s) to ws(s), special schemes both: always allowed.
    let switched = url.set_scheme(scheme);
    debug_assert!(switched.is_ok(), "{server} has no WebSocket URL");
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
    /// How long the server may take to answer `hello`: [`WELCOME_TIMEOUT`].
    pub welcome_timeout: Duration,
    /// How long it waits to list tools again: [`RELIST_AFTER`].
    pub relist_after: Duration,
    /// The proxies the environment names: `Matcher::from_env()`.
    pub proxies: Matcher,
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
        let mut socket = match self.handshake(url).await {
            Ok(socket) => socket,
            Err(ended) => return ended,
        };
        match self.serve(&mut socket).await {
            Ended::Again { why, .. } => Ended::Again {
                welcomed: true,
                why,
            },
            stop @ Ended::Stop(_) => stop,
        }
    }

    /// Connects, says `hello` and waits for `welcome`.
    async fn handshake(&self, url: &Url) -> Result<Socket, Ended> {
        let mut request = url.as_str().into_client_request().map_err(mismatch)?;
        // A token that can't be a header is not one mesher issued.
        let bearer = format!("Bearer {}", self.credentials.token);
        let bearer = bearer.parse().map_err(|_| Ended::Stop(Stopped::Revoked))?;
        let headers = request.headers_mut();
        headers.insert("authorization", bearer);
        let agent = concat!("mesher-tunnel/", env!("CARGO_PKG_VERSION"));
        headers.insert("user-agent", HeaderValue::from_static(agent));
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_FRAME))
            .max_frame_size(Some(MAX_FRAME));
        let connected = match crate::proxy::for_tunnel(&self.proxies, url).map_err(again)? {
            None => {
                tokio_tungstenite::connect_async_with_config(request, Some(config), false).await
            }
            Some(proxy) => {
                let host = url.host_str().unwrap_or_default();
                let port = url.port_or_known_default().unwrap_or(443);
                let stream = crate::proxy::connect(&proxy, host, port).await;
                let stream = stream.map_err(again)?;
                tokio_tungstenite::client_async_tls_with_config(request, stream, Some(config), None)
                    .await
            }
        };
        let mut socket = match connected {
            Ok((socket, _)) => socket,
            Err(WsError::Http(response)) if response.status() == StatusCode::UNAUTHORIZED => {
                return Err(Ended::Stop(Stopped::Revoked));
            }
            Err(error) => return Err(again(error)),
        };
        let hello = TunnelFrame::Hello {
            protocol: PROTOCOL,
            version: crate::VERSION.to_owned(),
            machine: self.info.clone(),
            connectors: self.advertised().await,
        };
        send(&mut socket, &hello).await?;
        let waited = tokio::time::timeout(self.welcome_timeout, welcome(&mut socket)).await;
        let Ok(welcomed) = waited else {
            return Err(again("the server did not answer hello"));
        };
        let (machine, profiles) = welcomed?;
        (self.log)(&format!(
            "connected to {} as {} (profiles: {})",
            self.credentials.server,
            machine.name,
            profiles.join(", ")
        ));
        Ok(socket)
    }

    /// Carries frames both ways until the connection ends.
    async fn serve<S>(&self, socket: &mut S) -> Ended
    where
        S: futures_util::Stream<Item = Result<Message, WsError>>
            + futures_util::Sink<Message, Error = WsError>
            + Unpin,
    {
        let (results, mut outgoing) = mpsc::channel::<TunnelFrame>(QUEUE);
        let running = Running::default();
        let mut relist = self.relist_due().await;
        let ended = loop {
            let stepped = (self.step(socket, &mut outgoing, &results, &running, &mut relist)).await;
            if let Err(ended) = stepped {
                break ended;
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

    /// When to list tools again: some time from now if a connector could
    /// not list them, else never.
    async fn relist_due(&self) -> Option<Instant> {
        let unlisted = self.connectors.read().await.unlisted();
        (unlisted > 0).then(|| Instant::now() + self.relist_after)
    }

    /// Takes the next frame from the server, sends the next result,
    /// reloads, or lists tools again, whichever comes first.
    ///
    /// Every branch is cancel-safe, as `select!` drops the ones that lose:
    /// a stream's `next` and a channel's `recv` lose nothing, and a
    /// `Notified` dropped after its notification passes it on.
    async fn step<S>(
        &self,
        socket: &mut S,
        outgoing: &mut mpsc::Receiver<TunnelFrame>,
        results: &mpsc::Sender<TunnelFrame>,
        running: &Running,
        relist: &mut Option<Instant>,
    ) -> Result<(), Ended>
    where
        S: futures_util::Stream<Item = Result<Message, WsError>>
            + futures_util::Sink<Message, Error = WsError>
            + Unpin,
    {
        let due = relist.unwrap_or_else(Instant::now);
        tokio::select! {
            message = next(socket) => match message.map_err(again)? {
                // A frame of a newer server is ignored.
                Message::Text(text) => match serde_json::from_str::<ServerFrame>(&text) {
                    Ok(frame) => self.take(frame, results, running, socket).await,
                    Err(_) => Ok(()),
                },
                Message::Close(frame) => Err(closed(frame.map(|f| u16::from(f.code)))),
                _ => Ok(()),
            },
            // The tunnel holds a sender, so this always yields a frame.
            Some(frame) = outgoing.recv() => send(socket, &frame).await,
            () = self.reloads.notified() => self.reload(socket, relist).await,
            () = tokio::time::sleep_until(due), if relist.is_some() => {
                self.relist(socket, relist).await
            }
        }
    }

    /// Lists every connector's tools again, and advertises them when more
    /// connectors listed theirs than before.
    async fn relist<S>(&self, socket: &mut S, relist: &mut Option<Instant>) -> Result<(), Ended>
    where
        S: futures_util::Sink<Message, Error = WsError> + Unpin,
    {
        let connectors = Arc::clone(&*self.connectors.read().await);
        let before = connectors.unlisted();
        let advertised = connectors.advertise().await;
        *relist = self.relist_due().await;
        if connectors.unlisted() >= before {
            return Ok(());
        }
        (self.log)(&format!(
            "listed tools again: advertising {} connectors",
            advertised.len()
        ));
        let frame = TunnelFrame::Advertise {
            connectors: advertised,
        };
        send(socket, &frame).await
    }

    /// Builds the connectors anew and advertises them; a configuration
    /// that does not load keeps the old ones.
    async fn reload<S>(&self, socket: &mut S, relist: &mut Option<Instant>) -> Result<(), Ended>
    where
        S: futures_util::Sink<Message, Error = WsError> + Unpin,
    {
        match (self.reload)() {
            Ok(connectors) => {
                *self.connectors.write().await = Arc::new(connectors);
                let connectors = self.advertised().await;
                *relist = self.relist_due().await;
                (self.log)(&format!("advertising {} connectors", connectors.len()));
                send(socket, &TunnelFrame::Advertise { connectors }).await
            }
            Err(error) => {
                (self.log)(&format!("not reloaded: {error}"));
                Ok(())
            }
        }
    }

    /// Acts on a frame from the server: starts a call, whose result is
    /// queued on `results`, or cancels one, answering on `socket` at once.
    async fn take<S>(
        &self,
        frame: ServerFrame,
        results: &mpsc::Sender<TunnelFrame>,
        running: &Running,
        socket: &mut S,
    ) -> Result<(), Ended>
    where
        S: futures_util::Sink<Message, Error = WsError> + Unpin,
    {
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
                // A std lock, held across no await: the task is only
                // spawned under it, so it can't finish before it is listed.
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
                    // The connection is gone, and the server learnt the call
                    // failed when it went.
                    let _ = results
                        .send(sized(TunnelFrame::result(call_id, outcome)))
                        .await;
                });
                calls.insert(id, task.abort_handle());
                Ok(())
            }
            ServerFrame::Cancel { id } => {
                let call = running
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&id);
                match call {
                    Some(call) => {
                        call.abort();
                        send(socket, &TunnelFrame::result(id, Err("cancelled".into()))).await
                    }
                    None => Ok(()),
                }
            }
            ServerFrame::Welcome { .. } => Ok(()),
        }
    }
}

/// Reads until `welcome`: the machine as the server knows it, and its
/// profiles.
async fn welcome<S>(socket: &mut S) -> Result<(WelcomeMachine, Vec<String>), Ended>
where
    S: futures_util::Stream<Item = Result<Message, WsError>> + Unpin,
{
    loop {
        match next(socket).await.map_err(again)? {
            Message::Text(text) => {
                if let Ok(ServerFrame::Welcome {
                    machine, profiles, ..
                }) = serde_json::from_str(&text)
                {
                    return Ok((machine, profiles));
                }
            }
            Message::Close(frame) => return Err(closed(frame.map(|f| u16::from(f.code)))),
            _ => {}
        }
    }
}

/// The next message: the stream's end is a closed connection.
async fn next<S>(socket: &mut S) -> Result<Message, WsError>
where
    S: futures_util::Stream<Item = Result<Message, WsError>> + Unpin,
{
    socket
        .next()
        .await
        .unwrap_or(Err(WsError::ConnectionClosed))
}

/// Sends `frame` as a text message.
async fn send<S>(socket: &mut S, frame: &TunnelFrame) -> Result<(), Ended>
where
    S: futures_util::Sink<Message, Error = WsError> + Unpin,
{
    socket.send(text(frame)).await.map_err(again)
}

/// A connection that ended in a way the next one may not.
fn again(why: impl std::fmt::Display) -> Ended {
    Ended::Again {
        welcomed: false,
        why: why.to_string(),
    }
}

/// A server that speaks another protocol: no connection will do.
fn mismatch(why: impl std::fmt::Display) -> Ended {
    Ended::Stop(Stopped::Protocol(why.to_string()))
}

/// How a close with `code` ends the tunnel.
fn closed(code: Option<u16>) -> Ended {
    match code {
        Some(CLOSE_UNAUTHORIZED) => Ended::Stop(Stopped::Revoked),
        Some(CLOSE_REPLACED) => Ended::Stop(Stopped::Replaced),
        Some(CLOSE_PROTOCOL) => mismatch(format_args!("close {CLOSE_PROTOCOL}")),
        Some(code) => again(format_args!("the server closed the connection ({code})")),
        None => again("the server closed the connection"),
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
