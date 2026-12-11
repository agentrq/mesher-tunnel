// SPDX-License-Identifier: Apache-2.0

//! The connectors the machine serves, as `config.toml` lists them: their
//! tools for `hello` and `advertise`, and their calls. A local MCP server
//! starts when its tools are first listed and keeps running; one that
//! exits starts again at its next call.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::Value;
use tokio::sync::Mutex;

use crate::cli_tool;
use crate::config::{Config, ConnectorConfig};
use crate::mcp::{McpProcess, START_TIMEOUT};
use crate::wire::{LocalConnector, LocalKind};

/// One connector.
/// Why tools were not listed: the server took too long.
const LIST_LATE: &str = "the MCP server did not list its tools in time";

#[derive(Debug)]
struct Local {
    config: ConnectorConfig,
    /// A local MCP server's process, once started.
    process: Mutex<Option<Arc<McpProcess>>>,
    /// The names of the tools last advertised.
    tools: std::sync::Mutex<Vec<String>>,
}

impl Local {
    /// The running server, started (again) if need be.
    async fn process(&self) -> Result<Arc<McpProcess>, String> {
        // An async lock, held while the server starts: calls meanwhile wait
        // for that one start rather than start their own.
        let mut process = self.process.lock().await;
        if let Some(running) = process.as_ref().filter(|p| !p.client.is_closed()) {
            return Ok(Arc::clone(running));
        }
        let started = Arc::new(McpProcess::start(&self.config).await?);
        *process = Some(Arc::clone(&started));
        Ok(started)
    }

    /// Its tools, listed now.
    async fn list(&self) -> Result<Vec<Value>, String> {
        match self.config.kind {
            LocalKind::Cli => Ok(vec![cli_tool::tool(&self.config)]),
            LocalKind::Mcp => {
                let process = self.process().await?;
                let listing = tokio::time::timeout(START_TIMEOUT, process.client.list_tools());
                listing.await.or(Err(LIST_LATE))?
            }
        }
    }
}

/// Every connector of the configuration.
#[derive(Debug, Default)]
pub struct Connectors {
    locals: BTreeMap<String, Arc<Local>>,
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
        Self { locals }
    }

    /// What the machine advertises: each connector with its tools. One
    /// whose tools can't be listed is advertised without tools, saying
    /// why on stderr.
    pub async fn advertise(&self) -> Vec<LocalConnector> {
        let mut advertised = Vec::with_capacity(self.locals.len());
        for (name, local) in &self.locals {
            let tools = local.list().await.unwrap_or_else(|error| {
                eprintln!("warning: the tools of {name} can't be listed: {error}");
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
                process.client.call_tool(tool, arguments).await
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
