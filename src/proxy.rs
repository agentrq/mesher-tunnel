// SPDX-License-Identifier: Apache-2.0

//! The tunnel's way through an HTTP proxy: the environment names it as it
//! does for `enroll` (`HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY`, `NO_PROXY`,
//! read by the same matcher reqwest uses), and the WebSocket goes through a
//! `CONNECT` tunnel, so TLS stays end to end with the server.

use hyper_util::client::proxy::matcher::Matcher;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::http::Uri;
use url::Url;

/// The most bytes of a proxy's answer to `CONNECT`, up to its blank line.
const MAX_HEAD: usize = 16 << 10;

/// A proxy to go through.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proxy {
    /// Its `host:port`.
    pub address: String,
    /// The `Proxy-Authorization` its URL's credentials make, if any.
    pub authorization: Option<String>,
}

/// The proxy `matcher` names for the tunnel's WebSocket URL `tunnel`, if
/// any: the one for `https` when it is `wss`, for `http` when `ws`.
///
/// # Errors
///
/// The proxy is not an `http://` one.
pub fn for_tunnel(matcher: &Matcher, tunnel: &Url) -> Result<Option<Proxy>, String> {
    let mut server = tunnel.clone();
    let scheme = if tunnel.scheme() == "wss" {
        "https"
    } else {
        "http"
    };
    // ws and wss are special schemes, as http and https are: the switch is
    // allowed.
    let _ = server.set_scheme(scheme);
    let uri: Uri = server.as_str().parse().map_err(crate::message)?;
    let Some(intercept) = matcher.intercept(&uri) else {
        return Ok(None);
    };
    let proxy = intercept.uri();
    let host = proxy.host().filter(|_| proxy.scheme_str() == Some("http"));
    let Some(host) = host else {
        return Err(format!("only http:// proxies are supported, not {proxy}"));
    };
    let port = proxy.port_u16().unwrap_or(80);
    let authorization = intercept.basic_auth();
    Ok(Some(Proxy {
        address: format!("{host}:{port}"),
        authorization: authorization.and_then(|value| value.to_str().ok().map(str::to_owned)),
    }))
}

/// A connection to `host:port` through `proxy`, once it said yes to
/// `CONNECT`.
///
/// # Errors
///
/// The proxy can't be reached, refused, or did not answer as HTTP.
pub async fn connect(proxy: &Proxy, host: &str, port: u16) -> Result<TcpStream, String> {
    let address = &proxy.address;
    let mut stream = TcpStream::connect(address)
        .await
        .map_err(|error| format!("the proxy {address} can't be reached: {error}"))?;
    let target = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    let mut request = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n");
    if let Some(authorization) = &proxy.authorization {
        request.push_str("Proxy-Authorization: ");
        request.push_str(authorization);
        request.push_str("\r\n");
    }
    request.push_str("\r\n");
    let broke = |error: std::io::Error| format!("the proxy {address} broke off: {error}");
    stream.write_all(request.as_bytes()).await.map_err(broke)?;
    // Read byte by byte: nothing past the blank line may be taken from what
    // the server sends next.
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() > MAX_HEAD {
            return Err(format!(
                "the proxy {address} answered CONNECT with too much"
            ));
        }
        let byte = stream.read_u8().await.map_err(broke)?;
        head.push(byte);
    }
    let head = String::from_utf8_lossy(&head);
    let status = head.lines().next().unwrap_or_default();
    let code = status
        .split(' ')
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok());
    if !code.is_some_and(|code| (200..300).contains(&code)) {
        return Err(format!(
            "the proxy {address} refused to connect to {target}: {status}"
        ));
    }
    Ok(stream)
}

#[cfg(test)]
pub(crate) mod tests;
