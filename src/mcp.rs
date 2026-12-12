// SPDX-License-Identifier: Apache-2.0

//! A client of a local MCP server over stdio: newline-delimited JSON-RPC
//! 2.0 on its stdin and stdout. [`Rpc`] is what every transport offers,
//! and [`list_tools`] and [`call_tool`] work over any of them.

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{
    AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, BufReader,
};
use tokio::process::{Child, Command};
use tokio::sync::oneshot;

use crate::config::ConnectorConfig;

/// The MCP version the client asks for.
pub const PROTOCOL_VERSION: &str = "2025-06-18";

/// How long a server may take to start and to list its tools.
pub const START_TIMEOUT: Duration = Duration::from_secs(30);

/// The most pages of tools read from one server.
const MAX_PAGES: usize = 100;

/// The most bytes of one message from a server.
const MAX_LINE: usize = 16 << 20;

type Waiting = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>;
type Writer = Arc<tokio::sync::Mutex<Box<dyn AsyncWrite + Send + Unpin>>>;

/// A JSON-RPC session with one MCP server.
pub struct McpClient {
    writer: Writer,
    waiting: Waiting,
    next: AtomicU64,
    closed: Arc<AtomicBool>,
}

impl std::fmt::Debug for McpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpClient")
            .field("closed", &self.is_closed())
            .finish_non_exhaustive()
    }
}

/// Writes one message as a line.
async fn send(writer: &Writer, message: &Value) -> Result<(), String> {
    let mut line = message.to_string().into_bytes();
    line.push(b'\n');
    // An async lock, held while writing: one message at a time.
    let mut writer = writer.lock().await;
    writer.write_all(&line).await.map_err(unwritable)?;
    writer.flush().await.map_err(unwritable)
}

/// Why a message was not written.
fn unwritable(error: impl std::fmt::Display) -> String {
    format!("the MCP server can't be written to: {error}")
}

/// A JSON-RPC session with an MCP server, over whatever carries it.
pub trait Rpc {
    /// Sends the request `method` and waits for its answer.
    fn request(
        &self,
        method: &str,
        params: Value,
    ) -> impl Future<Output = Result<Value, String>> + Send;
}

/// Every tool the server lists, page after page.
///
/// # Errors
///
/// The server refused, answered something that is not a tool list, or is
/// gone.
pub async fn list_tools(rpc: &impl Rpc) -> Result<Vec<Value>, String> {
    let mut tools = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..MAX_PAGES {
        let params = cursor.map_or_else(|| json!({}), |cursor| json!({"cursor": cursor}));
        let page = rpc.request("tools/list", params).await?;
        let Some(listed) = page.get("tools").and_then(Value::as_array) else {
            return Err("the MCP server's tool list has no tools".into());
        };
        tools.extend(listed.iter().filter(|tool| tool.is_object()).cloned());
        cursor = page
            .get("nextCursor")
            .and_then(Value::as_str)
            .filter(|next| !next.is_empty())
            .map(str::to_owned);
        if cursor.is_none() {
            return Ok(tools);
        }
    }
    Ok(tools)
}

/// Calls the tool `name` with `arguments`, and returns its `CallToolResult`.
///
/// # Errors
///
/// The server refused, or is gone.
pub async fn call_tool(rpc: &impl Rpc, name: &str, arguments: Value) -> Result<Value, String> {
    let arguments = if arguments.is_null() {
        json!({})
    } else {
        arguments
    };
    rpc.request("tools/call", json!({"name": name, "arguments": arguments}))
        .await
}

/// What `initialize` sends.
pub(crate) fn initialize_params() -> Value {
    json!({
        "protocolVersion": PROTOCOL_VERSION,
        "capabilities": {},
        "clientInfo": {"name": "mesher-tunnel", "version": crate::VERSION},
    })
}

/// The answer to a request the server sent: `ping` is answered, anything
/// else refused.
pub(crate) fn answer_server(id: &Value, method: &str) -> Value {
    if method == "ping" {
        json!({"jsonrpc": "2.0", "id": id, "result": {}})
    } else {
        let error = json!({"code": -32601, "message": "not supported by mesher-tunnel"});
        json!({"jsonrpc": "2.0", "id": id, "error": error})
    }
}

/// What a JSON-RPC answer comes to: its result, or its error.
pub(crate) fn outcome(mut message: Value) -> Result<Value, String> {
    // Taken, not cloned: a result may be large.
    let error = message.get("error").map(rpc_error);
    match (message.get_mut("result").map(Value::take), error) {
        (_, Some(error)) => Err(error),
        (Some(result), None) => Ok(result),
        (None, None) => Err("the MCP server answered nothing".into()),
    }
}

/// What a JSON-RPC error says.
fn rpc_error(error: &Value) -> String {
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("no message");
    match error.get("code").and_then(Value::as_i64) {
        Some(code) => format!("the MCP server answered error {code}: {message}"),
        None => format!("the MCP server answered an error: {message}"),
    }
}

/// Reads the server's messages until it closes its output: answers go to
/// the calls waiting for them; requests are refused, but for `ping`.
async fn read_loop(
    reader: impl AsyncRead + Send + Unpin,
    writer: Writer,
    waiting: Waiting,
    closed: Arc<AtomicBool>,
) {
    let mut reader = BufReader::new(reader);
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = (&mut reader)
            .take(MAX_LINE as u64 + 1)
            .read_until(b'\n', &mut line)
            .await;
        match read {
            Ok(0) | Err(_) => break,
            Ok(n) if n > MAX_LINE => break,
            Ok(_) => {}
        }
        let Ok(message) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        let id = message.get("id").cloned();
        if let Some(method) = message.get("method").and_then(Value::as_str) {
            // A request from the server, or a notification.
            if let Some(id) = id {
                // A server gone meanwhile ends this loop at the next read.
                let _ = send(&writer, &answer_server(&id, method)).await;
            }
            continue;
        }
        let Some(id) = id.as_ref().and_then(Value::as_u64) else {
            continue;
        };
        let answer = outcome(message);
        let sender = waiting
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id);
        if let Some(sender) = sender {
            // A caller that gave up meanwhile drops its answer.
            let _ = sender.send(answer);
        }
    }
    closed.store(true, Ordering::SeqCst);
    // The calls still waiting learn the server is gone.
    waiting
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clear();
}

/// Removes a request's waiting entry once it is answered or dropped, and
/// tells the server about a request given up.
struct Pending {
    id: u64,
    waiting: Waiting,
    writer: Writer,
    answered: bool,
}

impl Drop for Pending {
    fn drop(&mut self) {
        let removed = self
            .waiting
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.id);
        if removed.is_some() && !self.answered {
            let writer = Arc::clone(&self.writer);
            let cancelled = json!({
                "jsonrpc": "2.0",
                "method": "notifications/cancelled",
                "params": {"requestId": self.id, "reason": "the caller gave up"},
            });
            // Without a runtime the process is ending: nobody is told.
            let _ = tokio::runtime::Handle::try_current().map(|runtime| {
                runtime.spawn(async move {
                    // A server gone meanwhile has nothing to cancel.
                    let _ = send(&writer, &cancelled).await;
                })
            });
        }
    }
}

impl McpClient {
    /// A session over the server's output `reader` and input `writer`.
    pub fn new(
        reader: impl AsyncRead + Send + Unpin + 'static,
        writer: impl AsyncWrite + Send + Unpin + 'static,
    ) -> Self {
        let writer: Writer = Arc::new(tokio::sync::Mutex::new(Box::new(writer)));
        let waiting = Waiting::default();
        let closed = Arc::new(AtomicBool::new(false));
        tokio::spawn(read_loop(
            reader,
            Arc::clone(&writer),
            Arc::clone(&waiting),
            Arc::clone(&closed),
        ));
        Self {
            writer,
            waiting,
            next: AtomicU64::new(1),
            closed,
        }
    }

    /// Whether the server closed its output.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// Sends the request `method` and waits for its answer.
    ///
    /// # Errors
    ///
    /// The server answered an error, or is gone.
    pub async fn send_request(&self, method: &str, params: Value) -> Result<Value, String> {
        if self.is_closed() {
            return Err("the MCP server exited".into());
        }
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        let (answer, answered) = oneshot::channel();
        self.waiting
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id, answer);
        let mut pending = Pending {
            id,
            waiting: Arc::clone(&self.waiting),
            writer: Arc::clone(&self.writer),
            answered: false,
        };
        let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        if let Err(error) = send(&self.writer, &request).await {
            pending.answered = true;
            return Err(error);
        }
        let outcome = answered.await;
        pending.answered = true;
        outcome.unwrap_or_else(|_| Err("the MCP server exited".into()))
    }

    /// Sends the notification `method`.
    ///
    /// # Errors
    ///
    /// The server can't be written to.
    pub async fn notify(&self, method: &str, params: Value) -> Result<(), String> {
        let notification = json!({"jsonrpc": "2.0", "method": method, "params": params});
        send(&self.writer, &notification).await
    }

    /// Starts the session: `initialize`, then `notifications/initialized`.
    ///
    /// # Errors
    ///
    /// The server refused, or is gone.
    pub async fn initialize(&self) -> Result<Value, String> {
        let server = self.send_request("initialize", initialize_params()).await?;
        self.notify("notifications/initialized", json!({})).await?;
        Ok(server)
    }

    /// Every tool the server lists, page after page: [`list_tools`].
    ///
    /// # Errors
    ///
    /// The server refused, answered something that is not a tool list, or
    /// is gone.
    pub async fn list_tools(&self) -> Result<Vec<Value>, String> {
        list_tools(self).await
    }

    /// Calls the tool `name` with `arguments`: [`call_tool`].
    ///
    /// # Errors
    ///
    /// The server refused, or is gone.
    pub async fn call_tool(&self, name: &str, arguments: Value) -> Result<Value, String> {
        call_tool(self, name, arguments).await
    }
}

impl Rpc for McpClient {
    async fn request(&self, method: &str, params: Value) -> Result<Value, String> {
        self.send_request(method, params).await
    }
}

/// A local MCP server: its process and the session with it. The process
/// is killed when this is dropped.
#[derive(Debug)]
pub struct McpProcess {
    /// The session.
    pub client: McpClient,
    _child: Child,
}

impl McpProcess {
    /// Starts the server `config` names and its session.
    ///
    /// # Errors
    ///
    /// It can't be started, or does not answer `initialize` in time.
    pub async fn start(config: &ConnectorConfig) -> Result<Self, String> {
        let mut command = Command::new(&config.command);
        command
            .args(&config.args)
            .envs(&config.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);
        if let Some(cwd) = &config.cwd {
            command.current_dir(cwd);
        }
        let mut child = command
            .spawn()
            .map_err(|error| format!("{} can't start: {error}", config.command))?;
        // Both are piped, so both are there.
        let (stdin, stdout) = (child.stdin.take())
            .zip(child.stdout.take())
            .ok_or("no stdio")?;
        let client = McpClient::new(stdout, stdin);
        let late = format!("{} did not answer initialize in time", config.command);
        let started = tokio::time::timeout(START_TIMEOUT, client.initialize()).await;
        started.or(Err(late))??;
        Ok(Self {
            client,
            _child: child,
        })
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{DuplexStream, duplex};

    use super::*;

    /// A fake server's side: what the client wrote, and where to answer.
    struct Server {
        lines: tokio::io::Lines<BufReader<DuplexStream>>,
        out: DuplexStream,
    }

    impl Server {
        async fn next(&mut self) -> Value {
            let line = self.lines.next_line().await.unwrap().unwrap();
            serde_json::from_str(&line).unwrap()
        }

        async fn say(&mut self, message: &Value) {
            let mut line = message.to_string();
            line.push('\n');
            self.out.write_all(line.as_bytes()).await.unwrap();
        }

        async fn answer(&mut self, result: Value) -> Value {
            let request = self.next().await;
            let id = request["id"].clone();
            self.say(&json!({"jsonrpc": "2.0", "id": id, "result": result}))
                .await;
            request
        }
    }

    fn connected() -> (Arc<McpClient>, Server) {
        let (client_in, server_out) = duplex(1 << 16);
        let (server_in, client_out) = duplex(1 << 16);
        let client = Arc::new(McpClient::new(client_in, client_out));
        let server = Server {
            lines: BufReader::new(server_in).lines(),
            out: server_out,
        };
        (client, server)
    }

    #[tokio::test]
    async fn it_initializes_lists_every_page_and_calls() {
        let (client, mut server) = connected();
        let init = tokio::spawn({
            let client = Arc::clone(&client);
            async move { client.initialize().await }
        });
        let request = server
            .answer(json!({"serverInfo": {"name": "files"}}))
            .await;
        assert_eq!(request["method"], "initialize");
        assert_eq!(request["params"]["protocolVersion"], PROTOCOL_VERSION);
        assert_eq!(request["params"]["clientInfo"]["name"], "mesher-tunnel");
        let initialized = server.next().await;
        assert_eq!(initialized["method"], "notifications/initialized");
        assert!(initialized.get("id").is_none());
        assert_eq!(init.await.unwrap().unwrap()["serverInfo"]["name"], "files");

        let list = tokio::spawn({
            let client = Arc::clone(&client);
            async move { client.list_tools().await }
        });
        let first = server
            .answer(json!({"tools": [{"name": "a"}, "junk"], "nextCursor": "2"}))
            .await;
        assert_eq!(first["params"], json!({}));
        let second = server
            .answer(json!({"tools": [{"name": "b"}], "nextCursor": ""}))
            .await;
        assert_eq!(second["params"], json!({"cursor": "2"}));
        let tools = list.await.unwrap().unwrap();
        assert_eq!(tools, [json!({"name": "a"}), json!({"name": "b"})]);

        // A server that pages forever is read MAX_PAGES pages deep.
        let list = tokio::spawn({
            let client = Arc::clone(&client);
            async move { client.list_tools().await }
        });
        for page in 0..MAX_PAGES {
            server
                .answer(json!({"tools": [{"name": format!("t{page}")}], "nextCursor": "more"}))
                .await;
        }
        assert_eq!(list.await.unwrap().unwrap().len(), MAX_PAGES);

        let call = tokio::spawn({
            let client = Arc::clone(&client);
            async move { client.call_tool("a", Value::Null).await }
        });
        let request = server.answer(json!({"content": []})).await;
        assert_eq!(request["params"], json!({"name": "a", "arguments": {}}));
        assert_eq!(call.await.unwrap().unwrap(), json!({"content": []}));
        assert!(format!("{client:?}").contains("closed: false"));
    }

    #[tokio::test]
    async fn the_servers_errors_and_requests_are_handled() {
        let (client, mut server) = connected();
        let call = tokio::spawn({
            let client = Arc::clone(&client);
            async move { client.call_tool("a", json!({"x": 1})).await }
        });
        let request = server.next().await;
        // Noise first: not JSON, a notification, an answer to nobody, a
        // request of the server's own.
        server.out.write_all(b"not json\n").await.unwrap();
        server
            .say(&json!({"jsonrpc": "2.0", "method": "notifications/message"}))
            .await;
        server
            .say(&json!({"jsonrpc": "2.0", "id": 999, "result": {}}))
            .await;
        server.say(&json!({"jsonrpc": "2.0", "id": "s"})).await;
        server
            .say(&json!({"jsonrpc": "2.0", "id": "p1", "method": "ping"}))
            .await;
        assert_eq!(
            server.next().await,
            json!({"jsonrpc": "2.0", "id": "p1", "result": {}})
        );
        server
            .say(&json!({"jsonrpc": "2.0", "id": "r1", "method": "roots/list"}))
            .await;
        assert_eq!(server.next().await["error"]["code"], -32601);
        let error = json!({"code": -32602, "message": "bad path"});
        server
            .say(&json!({"jsonrpc": "2.0", "id": request["id"], "error": error}))
            .await;
        let failed = call.await.unwrap().unwrap_err();
        assert_eq!(failed, "the MCP server answered error -32602: bad path");

        let call = tokio::spawn({
            let client = Arc::clone(&client);
            async move { client.send_request("x", json!({})).await }
        });
        let request = server.next().await;
        server
            .say(&json!({"jsonrpc": "2.0", "id": request["id"]}))
            .await;
        assert!(call.await.unwrap().unwrap_err().contains("nothing"));
        assert_eq!(
            rpc_error(&json!({})),
            "the MCP server answered an error: no message"
        );

        let list = tokio::spawn({
            let client = Arc::clone(&client);
            async move { client.list_tools().await }
        });
        server.answer(json!({"nope": []})).await;
        assert!(list.await.unwrap().unwrap_err().contains("no tools"));
    }

    #[tokio::test]
    async fn a_call_given_up_is_cancelled_and_a_gone_server_fails_calls() {
        let (client, mut server) = connected();
        let call = tokio::spawn({
            let client = Arc::clone(&client);
            async move { client.call_tool("slow", json!({})).await }
        });
        let request = server.next().await;
        call.abort();
        let cancelled = server.next().await;
        assert_eq!(cancelled["method"], "notifications/cancelled");
        assert_eq!(cancelled["params"]["requestId"], request["id"]);

        let call = tokio::spawn({
            let client = Arc::clone(&client);
            async move { client.call_tool("slow", json!({})).await }
        });
        server.next().await;
        drop(server);
        assert_eq!(call.await.unwrap().unwrap_err(), "the MCP server exited");
        tokio::task::yield_now().await;
        assert!(client.is_closed());
        let after = client.send_request("x", json!({})).await;
        assert_eq!(after.unwrap_err(), "the MCP server exited");
    }

    #[tokio::test]
    async fn a_server_that_cannot_be_written_to_fails_at_once() {
        let (client_in, _server_out) = duplex(64);
        let (server_in, client_out) = duplex(64);
        drop(server_in);
        let client = McpClient::new(client_in, client_out);
        let failed = client.send_request("x", json!({})).await.unwrap_err();
        assert!(failed.contains("can't be written"), "{failed}");
        assert!(client.notify("x", json!({})).await.is_err());
    }

    #[tokio::test]
    async fn a_missing_program_does_not_start() {
        let config = crate::config::tests::connector(
            "x",
            crate::wire::LocalKind::Mcp,
            "/nonexistent/mcp-server",
        );
        let failed = McpProcess::start(&config).await.unwrap_err();
        assert!(failed.contains("can't start"), "{failed}");
    }
}
