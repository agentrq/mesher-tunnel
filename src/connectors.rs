// SPDX-License-Identifier: Apache-2.0

//! The connectors the machine serves, as `config.toml` lists them: their
//! tools for `hello` and `advertise`, and their calls. A local MCP server
//! starts when its tools are first listed and keeps running; one that
//! exits starts again at its next call. One reached at a URL is connected
//! to when its tools are first listed, and again at the next call when
//! that failed.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::Value;
use tokio::sync::Mutex;

use crate::cli_tool;
use crate::config::{Config, ConnectorConfig};
use crate::mcp::{McpProcess, START_TIMEOUT, call_tool, list_tools};
use crate::mcp_http::HttpMcp;
use crate::wire::{LocalConnector, LocalKind};

/// Why tools were not listed: the server took too long.
const LIST_LATE: &str = "the MCP server did not list its tools in time";

/// A session with an MCP server: a process of its own, or a server at a
/// URL.
#[derive(Debug)]
enum Session {
    Process(McpProcess),
    Http(HttpMcp),
}

impl Session {
    /// Starts the server `config` names, or connects to it.
    async fn start(config: &ConnectorConfig) -> Result<Self, String> {
        let Some(url) = config.mcp_url()? else {
            return McpProcess::start(config).await.map(Self::Process);
        };
        let late = format!("the MCP server at {url} did not answer initialize in time");
        let connected = tokio::time::timeout(START_TIMEOUT, HttpMcp::connect(url)).await;
        connected.or(Err(late))?.map(Self::Http)
    }

    /// Whether it is gone: a process that exited. A server at a URL is
    /// asked again at each call.
    fn is_closed(&self) -> bool {
        match self {
            Self::Process(process) => process.client.is_closed(),
            Self::Http(_) => false,
        }
    }

    async fn list_tools(&self) -> Result<Vec<Value>, String> {
        match self {
            Self::Process(process) => process.client.list_tools().await,
            Self::Http(http) => list_tools(http).await,
        }
    }

    async fn call_tool(&self, tool: &str, arguments: Value) -> Result<Value, String> {
        match self {
            Self::Process(process) => process.client.call_tool(tool, arguments).await,
            Self::Http(http) => call_tool(http, tool, arguments).await,
        }
    }
}

/// One connector.
#[derive(Debug)]
struct Local {
    config: ConnectorConfig,
    /// The session with its MCP server, once started.
    process: Mutex<Option<Arc<Session>>>,
    /// The names of the tools last advertised.
    tools: std::sync::Mutex<Vec<String>>,
}

impl Local {
    /// The running server, started (again) if need be.
    async fn process(&self) -> Result<Arc<Session>, String> {
        // An async lock, held while the server starts: calls meanwhile wait
        // for that one start rather than start their own.
        let mut process = self.process.lock().await;
        if let Some(running) = process.as_ref().filter(|p| !p.is_closed()) {
            return Ok(Arc::clone(running));
        }
        let started = Arc::new(Session::start(&self.config).await?);
        *process = Some(Arc::clone(&started));
        Ok(started)
    }

    /// Its tools, listed now.
    async fn list(&self) -> Result<Vec<Value>, String> {
        match self.config.kind {
            LocalKind::Cli => Ok(vec![cli_tool::tool(&self.config)]),
            LocalKind::Mcp => {
                let process = self.process().await?;
                let listing = tokio::time::timeout(START_TIMEOUT, process.list_tools());
                listing.await.or(Err(LIST_LATE))?
            }
        }
    }
}

/// Every connector of the configuration.
#[derive(Debug, Default)]
pub struct Connectors {
    locals: BTreeMap<String, Arc<Local>>,
    /// How many could not list their tools when last advertised.
    unlisted: AtomicUsize,
}

impl Connectors {
    /// The connectors `config` lists; nothing starts yet.
    #[must_use]
    pub fn new(config: &Config) -> Self {
        let locals = config
            .connectors
            .iter()
            .map(|config| {
                let local = Local {
                    config: config.clone(),
                    process: Mutex::default(),
                    tools: std::sync::Mutex::default(),
                };
                (config.name.clone(), Arc::new(local))
            })
            .collect();
        Self {
            locals,
            unlisted: AtomicUsize::new(0),
        }
    }

    /// How many connectors could not list their tools when last
    /// advertised: a server not up yet, say.
    #[must_use]
    pub fn unlisted(&self) -> usize {
        self.unlisted.load(Ordering::SeqCst)
    }

    /// What the machine advertises: each connector with its tools. One
    /// whose tools can't be listed is advertised without tools, saying
    /// why on stderr.
    pub async fn advertise(&self) -> Vec<LocalConnector> {
        let mut advertised = Vec::with_capacity(self.locals.len());
        let mut unlisted = 0;
        for (name, local) in &self.locals {
            let tools = local.list().await.unwrap_or_else(|error| {
                eprintln!("warning: the tools of {name} can't be listed: {error}");
                unlisted += 1;
                Vec::new()
            });
            let names = tools
                .iter()
                .filter_map(|tool| tool.get("name").and_then(Value::as_str))
                .map(str::to_owned)
                .collect();
            *local
                .tools
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = names;
            advertised.push(LocalConnector {
                name: name.clone(),
                kind: local.config.kind,
                title: local.config.title.clone(),
                description: local.config.description.clone(),
                tools,
            });
        }
        self.unlisted.store(unlisted, Ordering::SeqCst);
        advertised
    }

    /// Calls the tool `tool` of the connector `connector`: only one the
    /// configuration lists, with a tool it advertised.
    ///
    /// # Errors
    ///
    /// There is no such connector or tool, or the call failed.
    pub async fn call(
        &self,
        connector: &str,
        tool: &str,
        arguments: Value,
    ) -> Result<Value, String> {
        let local = self
            .locals
            .get(connector)
            .ok_or_else(|| format!("no connector called \"{connector}\" on this machine"))?;
        let advertised = local
            .tools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .any(|name| name == tool);
        if !advertised {
            return Err(format!("{connector} has no tool called \"{tool}\""));
        }
        match local.config.kind {
            LocalKind::Cli => cli_tool::run(&local.config, &arguments).await,
            LocalKind::Mcp => {
                let process = local.process().await?;
                process.call_tool(tool, arguments).await
            }
        }
    }

    /// How many there are.
    #[must_use]
    pub fn len(&self) -> usize {
        self.locals.len()
    }

    /// Whether there are none.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.locals.is_empty()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use serde_json::json;

    use super::*;
    use crate::config::tests::connector;

    /// A tiny MCP server in Python: it lists `echo` and answers it, and
    /// exits on `quit`.
    #[cfg(unix)]
    const PY_SERVER: &str = r#"
import json, sys
for line in sys.stdin:
    m = json.loads(line)
    if "id" not in m:
        continue
    if m["method"] == "initialize":
        r = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "py"}}
    elif m["method"] == "tools/list":
        r = {"tools": [{"name": "echo", "inputSchema": {"type": "object"}}, {"name": "quit", "inputSchema": {"type": "object"}}]}
    elif m["params"]["name"] == "quit":
        sys.exit(0)
    else:
        r = {"content": [{"type": "text", "text": json.dumps(m["params"]["arguments"])}]}
    print(json.dumps({"jsonrpc": "2.0", "id": m["id"], "result": r}), flush=True)
"#;

    /// A local MCP server named `name`, in python3.
    #[cfg(unix)]
    fn python(name: &str) -> ConnectorConfig {
        let mut config = connector(name, LocalKind::Mcp, "python3");
        config.args = vec!["-c".into(), PY_SERVER.into()];
        config
    }

    #[tokio::test]
    async fn only_listed_connectors_and_advertised_tools_are_called() {
        let mut config = Config::default();
        config
            .add(connector("broken", LocalKind::Mcp, "/nonexistent/server"))
            .unwrap();
        let mut cli = connector("tool", LocalKind::Cli, "/nonexistent/tool");
        cli.title = Some("Tool".into());
        config.add(cli).unwrap();
        let connectors = Connectors::new(&config);
        assert_eq!((connectors.len(), connectors.is_empty()), (2, false));
        assert!(Connectors::default().is_empty());
        let advertised = connectors.advertise().await;
        assert_eq!(advertised[0].name, "broken");
        assert!(advertised[0].tools.is_empty(), "its tools can't be listed");
        assert_eq!(advertised[1].title.as_deref(), Some("Tool"));
        assert_eq!(advertised[1].tools[0]["name"], "run");
        let unknown = connectors.call("git", "run", json!({})).await.unwrap_err();
        assert_eq!(unknown, "no connector called \"git\" on this machine");
        let no_tool = connectors.call("tool", "rm", json!({})).await.unwrap_err();
        assert!(no_tool.contains("no tool called \"rm\""));
        let failed = connectors.call("tool", "run", json!({})).await.unwrap_err();
        assert!(failed.contains("can't start"));
    }

    #[tokio::test]
    async fn a_server_at_a_url_is_connected_to_when_it_is_up() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let mut config = Config::default();
        let mut local = connector("mesher", LocalKind::Mcp, "");
        local.url = Some(format!("http://{address}/mcp"));
        config.add(local).unwrap();
        let connectors = Connectors::new(&config);
        // Nothing listens yet.
        let advertised = connectors.advertise().await;
        assert_eq!(advertised[0].tools.len(), 0);
        assert_eq!(connectors.unlisted(), 1);
        let mock = std::sync::Arc::new(crate::mcp_http::tests::Mock::default());
        let listener = tokio::net::TcpListener::bind(address).await.unwrap();
        crate::mcp_http::tests::serve_on(listener, mock);
        let advertised = connectors.advertise().await;
        assert_eq!(advertised[0].tools, [json!({"name": "echo"})]);
        assert_eq!(connectors.unlisted(), 0);
        let called = connectors.call("mesher", "echo", json!({})).await.unwrap();
        assert_eq!(called["tool"], "echo");
        // The session is kept: a second call needs no new one.
        connectors.call("mesher", "echo", json!({})).await.unwrap();
    }

    // Unix machines, CI's among them, have python3.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_local_mcp_server_starts_once_and_again_after_it_exits() {
        let mut config = Config::default();
        let mut py = python("py");
        py.cwd = Some(std::env::temp_dir());
        config.add(py).unwrap();
        let connectors = Connectors::new(&config);
        let advertised = connectors.advertise().await;
        assert_eq!(advertised[0].tools.len(), 2);
        let echoed = connectors
            .call("py", "echo", json!({"a": 1}))
            .await
            .unwrap();
        assert_eq!(echoed["content"][0]["text"], "{\"a\": 1}");
        let quit = connectors.call("py", "quit", json!({})).await.unwrap_err();
        assert_eq!(quit, "the MCP server exited");
        let again = connectors
            .call("py", "echo", json!({"b": 2}))
            .await
            .unwrap();
        assert_eq!(again["content"][0]["text"], "{\"b\": 2}");
    }
}
