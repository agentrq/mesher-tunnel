// SPDX-License-Identifier: Apache-2.0

//! mesher-tunnel connects the MCP servers and command-line tools on a
//! machine to a mesher server: it enrols with the OAuth 2.0 Device
//! Authorization Grant, holds a WebSocket open to the server, and runs
//! the calls the server sends to the connectors its configuration lists.
//! `PROTOCOL.md` describes the wire.

pub mod cli_tool;
pub mod commands;
pub mod config;
pub mod connectors;
pub mod enroll;
pub mod mcp;
pub mod mcp_http;
pub mod names;
pub mod proxy;
pub mod tunnel;
pub mod wire;

/// This tunnel's version.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// What `error` says: for `map_err`, where an error becomes the message
/// the command prints.
pub(crate) fn message(error: impl std::fmt::Display) -> String {
    error.to_string()
}

/// Makes ring the TLS provider of the process, once. ring, not aws-lc-rs:
/// it builds for every release target without a C toolchain beyond `cc`.
#[allow(deprecated)]
pub fn install_tls() {
    // It fails only when a provider is installed already: this one, by an
    // earlier call.
    let _ = rustls::crypto::ring::default_provider().install_default();
}
