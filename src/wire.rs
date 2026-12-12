// SPDX-License-Identifier: Apache-2.0

//! The frames of the tunnel's WebSocket ([`PROTOCOL.md`] §2): one JSON
//! object per text message, told apart by `type`. Unknown fields are
//! ignored, so an older or newer peer still talks to this one.
//!
//! [`PROTOCOL.md`]: https://github.com/agentrq/mesher-tunnel/blob/main/PROTOCOL.md

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The protocol version this tunnel speaks.
pub const PROTOCOL: u32 = 1;

/// The largest frame either side sends or takes: 16 MiB.
pub const MAX_FRAME: usize = 16 << 20;

/// Close code: the machine token is unknown, or the machine was removed.
pub const CLOSE_UNAUTHORIZED: u16 = 4001;
/// Close code: another connection with the same token took over.
pub const CLOSE_REPLACED: u16 = 4002;
/// Close code: the tunnel's protocol version is not spoken by the server.
pub const CLOSE_PROTOCOL: u16 = 4003;
/// Close code: a frame was not valid.
pub const CLOSE_INVALID: u16 = 4004;

/// What kind of local connector it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LocalKind {
    /// An MCP server: a local one over stdio, or one at a URL over HTTP.
    Mcp,
    /// A local program, with the one tool `run`.
    Cli,
}

impl LocalKind {
    /// Its name in frames, files and on screens.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Mcp => "mcp",
            Self::Cli => "cli",
        }
    }
}

/// A connector configured on the machine, as it advertises it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalConnector {
    /// Its name on the machine.
    pub name: String,
    /// What runs it.
    pub kind: LocalKind,
    /// A title for screens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// What it is for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Its tools, as MCP `Tool` objects.
    #[serde(default)]
    pub tools: Vec<Value>,
}

/// What the machine says about itself.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct MachineInfo {
    /// Its host name.
    #[serde(default)]
    pub hostname: String,
    /// Its operating system: `linux`, `macos`, `windows`.
    #[serde(default)]
    pub os: String,
    /// Its CPU architecture: `x86_64`, `aarch64`.
    #[serde(default)]
    pub arch: String,
}

impl MachineInfo {
    /// This machine.
    #[must_use]
    pub fn current() -> Self {
        Self {
            hostname: gethostname::gethostname().to_string_lossy().into_owned(),
            os: std::env::consts::OS.to_owned(),
            arch: std::env::consts::ARCH.to_owned(),
        }
    }
}

/// A failed call, as the tunnel reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireError {
    /// What went wrong, for a person.
    pub message: String,
}

/// A frame the tunnel sends.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum TunnelFrame {
    /// The first frame: who is calling and what it offers.
    Hello {
        /// The protocol version it speaks.
        protocol: u32,
        /// Its own version.
        #[serde(default)]
        version: String,
        /// The machine.
        #[serde(default)]
        machine: MachineInfo,
        /// Its connectors.
        #[serde(default)]
        connectors: Vec<LocalConnector>,
    },
    /// Its connectors changed: the whole new list.
    Advertise {
        /// Its connectors.
        connectors: Vec<LocalConnector>,
    },
    /// A call finished.
    Result {
        /// The call's id.
        id: String,
        /// The MCP `CallToolResult`, when it ran.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<Value>,
        /// Why it could not run.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<WireError>,
    },
}

impl TunnelFrame {
    /// The result of the call `id`: what it returned, or why it failed.
    #[must_use]
    pub fn result(id: String, outcome: Result<Value, String>) -> Self {
        match outcome {
            Ok(result) => Self::Result {
                id,
                result: Some(result),
                error: None,
            },
            Err(message) => Self::Result {
                id,
                result: None,
                error: Some(WireError { message }),
            },
        }
    }
}

/// A machine as the server names it in `welcome`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WelcomeMachine {
    /// Its id.
    pub id: String,
    /// Its name.
    pub name: String,
}

/// A frame the server sends.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ServerFrame {
    /// The `hello` was taken.
    Welcome {
        /// The protocol version the server speaks.
        protocol: u32,
        /// The machine, as enrolled.
        machine: WelcomeMachine,
        /// The profiles that may use it.
        #[serde(default)]
        profiles: Vec<String>,
    },
    /// Run a tool.
    #[serde(rename_all = "camelCase")]
    Call {
        /// The call's id, unique on the connection.
        id: String,
        /// The local connector.
        connector: String,
        /// The tool, by the name the machine advertised.
        tool: String,
        /// Its arguments.
        #[serde(default)]
        arguments: Value,
        /// How long the server waits for it.
        timeout_ms: u64,
    },
    /// The caller gave up on a call.
    Cancel {
        /// The call's id.
        id: String,
    },
}

#[cfg(test)]
mod tests {
    use serde::de::DeserializeOwned;
    use serde_json::json;

    use super::*;

    /// The example frames of `protocol/frames`, by name.
    const FRAMES: [(&str, &str); 8] = [
        ("hello", include_str!("../protocol/frames/hello.json")),
        (
            "advertise",
            include_str!("../protocol/frames/advertise.json"),
        ),
        (
            "result-ok",
            include_str!("../protocol/frames/result-ok.json"),
        ),
        (
            "result-cli",
            include_str!("../protocol/frames/result-cli.json"),
        ),
        (
            "result-error",
            include_str!("../protocol/frames/result-error.json"),
        ),
        ("welcome", include_str!("../protocol/frames/welcome.json")),
        ("call", include_str!("../protocol/frames/call.json")),
        ("cancel", include_str!("../protocol/frames/cancel.json")),
    ];

    fn frame(name: &str) -> &'static str {
        let found = FRAMES.iter().find(|(frame, _)| *frame == name);
        found.map(|(_, text)| *text).expect("an example frame")
    }

    /// Parses an example frame and checks it prints back the same.
    fn round_trip<T: DeserializeOwned + Serialize>(name: &str) -> T {
        let text = frame(name);
        let parsed: T = serde_json::from_str(text).unwrap();
        let printed = serde_json::to_value(&parsed).unwrap();
        let original: Value = serde_json::from_str(text).unwrap();
        assert_eq!(printed, original, "{name} does not print back the same");
        parsed
    }

    #[test]
    fn the_tunnels_frames_parse_and_print_back() {
        assert!(matches!(
            round_trip::<TunnelFrame>("hello"),
            TunnelFrame::Hello { protocol, machine, connectors, .. }
                if protocol == PROTOCOL
                    && machine.os == "linux"
                    && connectors[1].kind == LocalKind::Cli
                    && connectors[1].tools[0]["name"] == "run"
        ));
        assert!(matches!(
            round_trip::<TunnelFrame>("advertise"),
            TunnelFrame::Advertise { connectors } if connectors.len() == 1
        ));
        for name in ["result-ok", "result-cli"] {
            assert!(matches!(
                round_trip::<TunnelFrame>(name),
                TunnelFrame::Result {
                    result: Some(_),
                    error: None,
                    ..
                }
            ));
        }
        assert!(matches!(
            round_trip::<TunnelFrame>("result-error"),
            TunnelFrame::Result { id, error: Some(error), .. }
                if id == "c3" && error.message.contains("git")
        ));
    }

    #[test]
    fn the_servers_frames_parse_and_print_back() {
        assert!(matches!(
            round_trip::<ServerFrame>("welcome"),
            ServerFrame::Welcome { machine, profiles, .. }
                if machine.name == "laptop" && profiles == ["default", "work"]
        ));
        assert!(matches!(
            round_trip::<ServerFrame>("call"),
            ServerFrame::Call { connector, tool, timeout_ms, .. }
                if connector == "files" && tool == "read_file" && timeout_ms == 600_000
        ));
        assert!(
            matches!(round_trip::<ServerFrame>("cancel"), ServerFrame::Cancel { id } if id == "c1")
        );
    }

    #[test]
    fn results_say_what_ran_or_why_not() {
        let ok = TunnelFrame::result("c1".into(), Ok(json!({"content": []})));
        assert_eq!(
            serde_json::to_value(ok).unwrap(),
            json!({"type": "result", "id": "c1", "result": {"content": []}})
        );
        let failed = TunnelFrame::result("c2".into(), Err("no".into()));
        assert_eq!(
            serde_json::to_value(failed).unwrap(),
            json!({"type": "result", "id": "c2", "error": {"message": "no"}})
        );
    }

    #[test]
    fn this_machine_describes_itself() {
        let info = MachineInfo::current();
        assert_eq!(info.os, std::env::consts::OS);
        assert_eq!(info.arch, std::env::consts::ARCH);
        assert_ne!(info.hostname, "");
        assert_eq!(
            (LocalKind::Mcp.as_str(), LocalKind::Cli.as_str()),
            ("mcp", "cli")
        );
    }

    #[test]
    fn unknown_fields_are_ignored() {
        let call: ServerFrame = serde_json::from_value(json!({
            "type": "call", "id": "c9", "connector": "x", "tool": "y",
            "timeoutMs": 5, "future": true,
        }))
        .unwrap();
        assert!(matches!(
            call,
            ServerFrame::Call {
                arguments: Value::Null,
                ..
            }
        ));
        let unknown = serde_json::from_value::<ServerFrame>(json!({"type": "later"}));
        assert!(unknown.is_err());
    }
}
