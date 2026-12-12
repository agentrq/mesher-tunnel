// SPDX-License-Identifier: Apache-2.0

use std::sync::{Arc, Mutex};

use tokio::io::{AsyncBufReadExt as _, BufReader};
use tokio::net::TcpListener;

use super::*;

/// How a test proxy answers `CONNECT`.
#[derive(Clone, Copy)]
pub(crate) enum Answer {
    /// Yes: it connects and carries bytes both ways.
    Tunnel,
    /// No, with this status line.
    Refuse(&'static str),
    /// It hangs up before answering.
    HangUp,
    /// An endless head.
    Endless,
}

/// A test HTTP proxy: the heads of the `CONNECT`s it was sent, and its
/// address.
pub(crate) async fn proxy(answer: Answer) -> (Arc<Mutex<Vec<String>>>, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let heads = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&heads);
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let seen = Arc::clone(&seen);
            tokio::spawn(async move {
                let mut reader = BufReader::new(stream);
                let mut head = String::new();
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).await.unwrap();
                    head.push_str(&line);
                    if line == "\r\n" {
                        break;
                    }
                }
                seen.lock().unwrap().push(head.clone());
                let mut client = reader.into_inner();
                match answer {
                    Answer::Tunnel => {
                        let target = head.split(' ').nth(1).unwrap().to_owned();
                        let mut server = TcpStream::connect(target).await.unwrap();
                        client
                            .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                            .await
                            .unwrap();
                        let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
                    }
                    Answer::Refuse(status) => {
                        let answer = format!("{status}\r\ncontent-length: 0\r\n\r\n");
                        let _ = client.write_all(answer.as_bytes()).await;
                    }
                    Answer::HangUp => {}
                    Answer::Endless => {
                        let _ = client.write_all(&vec![b'x'; MAX_HEAD + 2]).await;
                    }
                }
            });
        }
    });
    (heads, address)
}

#[test]
fn the_environments_proxy_is_found_for_the_tunnel() {
    let matcher = |https: &str| {
        Matcher::builder()
            .https(https)
            .http("http://plain.corp:8080")
            .no("internal.corp")
            .build()
    };
    let wss: Url = "wss://mesher.example.com/api/v1/tunnel".parse().unwrap();
    let ws: Url = "ws://mesher.example.com/api/v1/tunnel".parse().unwrap();
    let inside: Url = "wss://mesher.internal.corp/api/v1/tunnel".parse().unwrap();
    let corp = matcher("http://ada:secret@proxy.corp:3128");
    let found = for_tunnel(&corp, &wss).unwrap().unwrap();
    assert_eq!(found.address, "proxy.corp:3128");
    assert_eq!(
        found.authorization.as_deref(),
        Some("Basic YWRhOnNlY3JldA==")
    );
    let plain = for_tunnel(&corp, &ws).unwrap().unwrap();
    assert_eq!(
        (plain.address.as_str(), plain.authorization),
        ("plain.corp:8080", None)
    );
    assert_eq!(for_tunnel(&corp, &inside), Ok(None));
    let default_port = for_tunnel(&matcher("http://proxy.corp"), &wss).unwrap();
    assert_eq!(default_port.unwrap().address, "proxy.corp:80");
    let socks = for_tunnel(&matcher("socks5://proxy.corp:1080"), &wss).unwrap_err();
    assert!(socks.contains("only http:// proxies"), "{socks}");
    assert_eq!(for_tunnel(&Matcher::builder().build(), &wss), Ok(None));
}

#[tokio::test]
async fn connect_goes_through_a_proxy_that_says_yes() {
    let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = target.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (mut stream, _) = target.accept().await.unwrap();
        stream.write_all(b"hello").await.unwrap();
    });
    let (heads, address) = proxy(Answer::Tunnel).await;
    let proxy = Proxy {
        address,
        authorization: Some("Basic YWRhOnNlY3JldA==".into()),
    };
    let mut stream = connect(&proxy, "127.0.0.1", port).await.unwrap();
    let mut said = String::new();
    stream.read_to_string(&mut said).await.unwrap();
    assert_eq!(said, "hello");
    let head = heads.lock().unwrap()[0].clone();
    assert_eq!(
        head,
        format!(
            "CONNECT 127.0.0.1:{port} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nProxy-Authorization: Basic YWRhOnNlY3JldA==\r\n\r\n"
        )
    );
}

#[tokio::test]
async fn a_proxy_that_says_no_or_nothing_is_reported() {
    let refused = |answer| async move {
        let (heads, address) = proxy(answer).await;
        let proxy = Proxy {
            address,
            authorization: None,
        };
        let error = connect(&proxy, "::1", 443).await.unwrap_err();
        (heads.lock().unwrap()[0].clone(), error)
    };
    let (head, error) = refused(Answer::Refuse("HTTP/1.1 407 Proxy Authentication Required")).await;
    assert!(head.starts_with("CONNECT [::1]:443 HTTP/1.1\r\n"), "{head}");
    assert!(
        error.ends_with(
            "refused to connect to [::1]:443: HTTP/1.1 407 Proxy Authentication Required"
        ),
        "{error}"
    );
    let (_, error) = refused(Answer::Refuse("nonsense")).await;
    assert!(error.ends_with(": nonsense"), "{error}");
    let (_, error) = refused(Answer::HangUp).await;
    assert!(error.contains("broke off"), "{error}");
    let (_, error) = refused(Answer::Endless).await;
    assert!(error.contains("too much"), "{error}");

    let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = closed.local_addr().unwrap().to_string();
    drop(closed);
    let gone = Proxy {
        address,
        authorization: None,
    };
    let error = connect(&gone, "[::1]", 443).await.unwrap_err();
    assert!(error.contains("can't be reached"), "{error}");
}
