// SPDX-License-Identifier: Apache-2.0

//! A client of an MCP server over Streamable HTTP: each message is sent
//! with a POST to the server's URL, which answers with one JSON message or an event
//! stream that carries the answer. A local mesher's `/mcp` is one.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use reqwest::StatusCode;
use reqwest::header::{ACCEPT, CONTENT_TYPE};
use serde_json::{Value, json};
use url::Url;

use crate::mcp::{PROTOCOL_VERSION, Rpc, answer_server, initialize_params, outcome};

/// The most bytes of one message from a server.
const MAX_MESSAGE: usize = 16 << 20;

/// The header that carries the session the server gave.
const SESSION: &str = "mcp-session-id";

/// The header that names the MCP version agreed on.
const VERSION: &str = "mcp-protocol-version";

/// What `Accept` says: either form of answer.
const ACCEPTS: &str = "application/json, text/event-stream";

/// The session's state: what `initialize` agreed on.
#[derive(Debug, Default)]
struct State {
    /// The session the server gave, if any.
    session: Option<String>,
    /// The MCP version agreed on.
    protocol: Option<String>,
}

/// Why a message got no answer.
#[derive(Debug)]
enum Fail {
    /// The server no longer knows the session: start another.
    Expired,
    /// Anything else, said for people.
    Other(String),
}

impl From<String> for Fail {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

impl Fail {
    fn message(self) -> String {
        match self {
            Self::Expired => "the MCP server forgot the session".into(),
            Self::Other(message) => message,
        }
    }
}

/// A session with an MCP server at a URL. Clones share it.
#[derive(Debug, Clone)]
pub struct HttpMcp {
    http: reqwest::Client,
    url: Url,
    state: Arc<Mutex<State>>,
    next: Arc<AtomicU64>,
}

/// What the deepest cause of `error` says: for a refused connection, the
/// operating system's words rather than reqwest's.
fn cause(error: &(dyn std::error::Error + 'static)) -> String {
    let mut deepest = error;
    while let Some(source) = deepest.source() {
        deepest = source;
    }
    deepest.to_string()
}

/// Tells the server about a request given up, once dropped unanswered.
struct Pending {
    client: HttpMcp,
    id: u64,
    answered: bool,
}

impl Drop for Pending {
    fn drop(&mut self) {
        if self.answered {
            return;
        }
        let client = self.client.clone();
        let params = json!({"requestId": self.id, "reason": "the caller gave up"});
        // Without a runtime the process is ending: nobody is told.
        let _ = tokio::runtime::Handle::try_current().map(|runtime| {
            runtime.spawn(async move {
                // A server gone meanwhile has nothing to cancel.
                let _ = client.notify("notifications/cancelled", params).await;
            })
        });
    }
}

impl HttpMcp {
    /// A client of the server at `url`; nothing is sent yet.
    ///
    /// # Errors
    ///
    /// No HTTP client can be built.
    pub fn new(url: Url) -> Result<Self, String> {
        crate::install_tls();
        let mut builder =
            reqwest::Client::builder().user_agent(format!("mesher-tunnel/{}", crate::VERSION));
        // A server on this machine is reached directly, whatever proxy the
        // environment names.
        let local = url.host_str().is_some_and(|host| {
            let host = host.trim_start_matches('[').trim_end_matches(']');
            host == "localhost"
                || host
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        });
        if local {
            builder = builder.no_proxy();
        }
        // Building fails only without a TLS provider, installed just above.
        let http = builder.build().map_err(crate::message)?;
        Ok(Self {
            http,
            url,
            state: Arc::default(),
            next: Arc::new(AtomicU64::new(1)),
        })
    }

    /// A client of the server at `url`, its session started.
    ///
    /// # Errors
    ///
    /// The server can't be reached, or refused `initialize`.
    pub async fn connect(url: Url) -> Result<Self, String> {
        let client = Self::new(url)?;
        client.initialize().await?;
        Ok(client)
    }

    /// Starts a session: `initialize`, then `notifications/initialized`.
    ///
    /// # Errors
    ///
    /// The server can't be reached, or refused.
    pub async fn initialize(&self) -> Result<Value, String> {
        *self.state() = State::default();
        let server = self
            .exchange("initialize", initialize_params())
            .await
            .map_err(Fail::message)?;
        let agreed = server.get("protocolVersion").and_then(Value::as_str);
        self.state().protocol = Some(agreed.unwrap_or(PROTOCOL_VERSION).to_owned());
        self.notify("notifications/initialized", json!({})).await?;
        Ok(server)
    }

    /// Sends the notification `method`.
    ///
    /// # Errors
    ///
    /// The server can't be reached, or refused it.
    pub async fn notify(&self, method: &str, params: Value) -> Result<(), String> {
        let notification = json!({"jsonrpc": "2.0", "method": method, "params": params});
        self.post(&notification).await.map_err(Fail::message)?;
        Ok(())
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// POSTs `message`, and returns the response once it is a success.
    async fn post(&self, message: &Value) -> Result<reqwest::Response, Fail> {
        let mut request = self
            .http
            .post(self.url.clone())
            .header(ACCEPT, ACCEPTS)
            .json(message);
        let session = {
            let state = self.state();
            if let Some(protocol) = &state.protocol {
                request = request.header(VERSION, protocol);
            }
            state.session.clone()
        };
        if let Some(session) = &session {
            request = request.header(SESSION, session);
        }
        let url = &self.url;
        let response = request.send().await.map_err(|error| {
            format!(
                "the MCP server at {url} can't be reached: {}",
                cause(&error)
            )
        })?;
        let status = response.status();
        if status == StatusCode::NOT_FOUND && session.is_some() {
            return Err(Fail::Expired);
        }
        if !status.is_success() {
            return Err(Fail::Other(format!(
                "the MCP server at {url} answered HTTP {status}"
            )));
        }
        let given = response.headers().get(SESSION);
        if let Some(given) = given.and_then(|value| value.to_str().ok()) {
            self.state().session = Some(given.to_owned());
        }
        Ok(response)
    }

    /// Sends the request `method` and reads its answer.
    async fn exchange(&self, method: &str, params: Value) -> Result<Value, Fail> {
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        let mut pending = Pending {
            client: self.clone(),
            id,
            answered: false,
        };
        let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let answer = match self.post(&request).await {
            Ok(response) => self.answer(response, id).await,
            Err(fail) => Err(fail),
        };
        pending.answered = true;
        answer
    }

    /// The answer to the request `id`, from `response`'s JSON or event
    /// stream.
    async fn answer(&self, mut response: reqwest::Response, id: u64) -> Result<Value, Fail> {
        let streamed = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("text/event-stream"));
        let mut events = Events::default();
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| format!("the MCP server's answer broke off: {}", cause(&error)))?
        {
            if !streamed {
                body.extend_from_slice(&chunk);
                if body.len() > MAX_MESSAGE {
                    return Err(Fail::Other("the MCP server's answer is too large".into()));
                }
                continue;
            }
            for data in events.feed(&chunk)? {
                if let Some(answer) = self.event(&data, id) {
                    return Ok(answer?);
                }
            }
        }
        if streamed {
            let last = events.finish();
            return match last.and_then(|data| self.event(&data, id)) {
                Some(answer) => Ok(answer?),
                None => Err(Fail::Other(
                    "the MCP server ended its answer without one".into(),
                )),
            };
        }
        let message: Value = serde_json::from_slice(&body)
            .map_err(|_| Fail::Other("the MCP server's answer is not JSON".into()))?;
        // A batch answers several requests: this one's is among them.
        let message = match message {
            Value::Array(batch) => batch
                .into_iter()
                .find(|message| message.get("id").and_then(Value::as_u64) == Some(id))
                .unwrap_or(Value::Null),
            message => message,
        };
        Ok(outcome(message)?)
    }

    /// What one event of a stream says about the request `id`: its answer,
    /// or nothing for anything else. A request of the server's own is
    /// answered on the side.
    fn event(&self, data: &str, id: u64) -> Option<Result<Value, String>> {
        let message: Value = serde_json::from_str(data).ok()?;
        if let Some(method) = message.get("method").and_then(Value::as_str) {
            if let Some(asked) = message.get("id") {
                let answer = answer_server(asked, method);
                let client = self.clone();
                tokio::spawn(async move {
                    // A server gone meanwhile asked nothing more.
                    let _ = client.post(&answer).await;
                });
            }
            return None;
        }
        (message.get("id").and_then(Value::as_u64) == Some(id)).then(|| outcome(message))
    }
}

impl Rpc for HttpMcp {
    async fn request(&self, method: &str, params: Value) -> Result<Value, String> {
        match self.exchange(method, params.clone()).await {
            // The server restarted, say: a new session, and once more.
            Err(Fail::Expired) => {
                self.initialize().await?;
                self.exchange(method, params).await.map_err(Fail::message)
            }
            answer => answer.map_err(Fail::message),
        }
    }
}

/// Server-sent events, read from chunks as they come: the `data` of each.
#[derive(Debug, Default)]
struct Events {
    /// What came after the last full line.
    partial: Vec<u8>,
    /// The data lines of the event being read.
    data: Option<String>,
}

impl Events {
    /// Takes `chunk` and returns the data of every event it completes.
    fn feed(&mut self, chunk: &[u8]) -> Result<Vec<String>, Fail> {
        self.partial.extend_from_slice(chunk);
        let mut complete = Vec::new();
        while let Some(end) = self.partial.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = self.partial.drain(..=end).collect();
            let line = String::from_utf8_lossy(&line);
            let line = line.trim_end_matches(['\n', '\r']);
            if line.is_empty() {
                complete.extend(self.data.take());
            } else if let Some(value) = line.strip_prefix("data:") {
                let value = value.strip_prefix(' ').unwrap_or(value);
                let data = self.data.get_or_insert_with(String::new);
                if !data.is_empty() {
                    data.push('\n');
                }
                data.push_str(value);
            }
            // Other fields (event, id, retry) and comments change nothing.
        }
        let held = self.partial.len() + self.data.as_ref().map_or(0, String::len);
        if held > MAX_MESSAGE {
            return Err(Fail::Other("the MCP server's answer is too large".into()));
        }
        Ok(complete)
    }

    /// The data of an event the stream ended in, without its blank line or
    /// even its last newline.
    fn finish(mut self) -> Option<String> {
        let ended = self.feed(b"\n").ok()?;
        ended.into_iter().next().or(self.data)
    }
}

#[cfg(test)]
pub(crate) mod tests;
