// SPDX-License-Identifier: Apache-2.0

use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

use super::*;
use crate::config::Config;
use crate::config::tests::connector;
use crate::wire::LocalKind;

type Server = WebSocketStream<TcpStream>;

/// A mock mesher: each connection it accepts goes to the test, after the
/// token is checked; `refuse` answers the next handshakes 401.
struct Mock {
    accepted: mpsc::UnboundedReceiver<Server>,
    url: String,
    refuse: Arc<AtomicUsize>,
}

async fn mock() -> Mock {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (sender, accepted) = mpsc::unbounded_channel();
    let refuse = Arc::new(AtomicUsize::new(0));
    let refusing = Arc::clone(&refuse);
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let refusing = Arc::clone(&refusing);
            let check =
                move |request: &Request, response: Response| -> Result<Response, ErrorResponse> {
                    assert_eq!(request.uri().path(), TUNNEL_PATH);
                    let auth = request.headers()["authorization"].to_str().unwrap();
                    assert_eq!(auth, "Bearer mt_token");
                    if refusing.load(Ordering::SeqCst) > 0 {
                        refusing.fetch_sub(1, Ordering::SeqCst);
                        let mut refused = ErrorResponse::new(None);
                        *refused.status_mut() = StatusCode::UNAUTHORIZED;
                        return Err(refused);
                    }
                    Ok(response)
                };
            if let Ok(socket) = tokio_tungstenite::accept_hdr_async(stream, check).await {
                let _ = sender.send(socket);
            }
        }
    });
    Mock {
        accepted,
        url,
        refuse,
    }
}

async fn hear(server: &mut Server) -> Value {
    loop {
        match server.next().await.unwrap().unwrap() {
            Message::Text(text) => return serde_json::from_str(&text).unwrap(),
            Message::Close(_) => panic!("closed"),
            _ => {}
        }
    }
}

async fn say(server: &mut Server, frame: Value) {
    server.send(Message::text(frame.to_string())).await.unwrap();
}

async fn close(server: &mut Server, code: u16) {
    let frame = CloseFrame {
        code: CloseCode::from(code),
        reason: "bye".into(),
    };
    let _ = server.send(Message::Close(Some(frame))).await;
}

/// Takes the next connection's hello and welcomes it.
async fn welcome(mock: &mut Mock) -> (Server, Value) {
    let mut server = mock.accepted.recv().await.unwrap();
    let hello = hear(&mut server).await;
    say(&mut server, json!({"type": "later"})).await;
    say(
        &mut server,
        json!({"type": "welcome", "protocol": 1, "machine": {"id": "m1", "name": "laptop"}, "profiles": ["default"]}),
    )
    .await;
    (server, hello)
}

fn tunnel_of(
    server: &str,
    config: &Config,
    reload: Config,
) -> (Arc<Tunnel>, Arc<Mutex<Vec<String>>>) {
    let logged = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&logged);
    let tunnel = Tunnel {
        credentials: Credentials {
            server: server.to_owned(),
            token: "mt_token".into(),
            machine_id: "m1".into(),
            machine_name: "laptop".into(),
        },
        info: MachineInfo {
            hostname: "laptop.local".into(),
            os: "linux".into(),
            arch: "aarch64".into(),
        },
        connectors: Arc::new(RwLock::new(Arc::new(Connectors::new(config)))),
        reload: Box::new(move || {
            if reload.connectors.is_empty() {
                Err("broken config".into())
            } else {
                Ok(Connectors::new(&reload))
            }
        }),
        reloads: Arc::new(Notify::new()),
        backoff: Backoff {
            first: Duration::from_millis(5),
            most: Duration::from_millis(20),
        },
        welcome_timeout: Duration::from_millis(500),
        relist_after: Duration::from_millis(30),
        proxies: Matcher::builder().build(),
        log: Box::new(move |line| log.lock().unwrap().push(line.to_owned())),
    };
    (Arc::new(tunnel), logged)
}

fn cli(name: &str, program: &str, args: &[&str]) -> Config {
    let mut config = Config::default();
    let mut local = connector(name, LocalKind::Cli, program);
    local.args = args.iter().map(ToString::to_string).collect();
    config.add(local).unwrap();
    config
}

#[tokio::test]
async fn hello_welcome_calls_and_results() {
    let mut mock = mock().await;
    let (tunnel, logged) = tunnel_of(
        &mock.url,
        &cli("tool", "/nonexistent/tool", &[]),
        Config::default(),
    );
    let running = tokio::spawn({
        let tunnel = Arc::clone(&tunnel);
        async move { tunnel.run().await }
    });
    let (mut server, hello) = welcome(&mut mock).await;
    assert_eq!(hello["type"], "hello");
    assert_eq!(hello["protocol"], 1);
    assert_eq!(hello["version"], crate::VERSION);
    assert_eq!(hello["machine"]["hostname"], "laptop.local");
    assert_eq!(hello["connectors"][0]["name"], "tool");
    assert_eq!(hello["connectors"][0]["tools"][0]["name"], "run");
    say(&mut server, json!({"type": "call", "id": "c1", "connector": "git", "tool": "run", "arguments": {}, "timeoutMs": 1000})).await;
    let result = hear(&mut server).await;
    assert_eq!(
        result,
        json!({"type": "result", "id": "c1", "error": {"message": "no connector called \"git\" on this machine"}})
    );
    say(
        &mut server,
        json!({"type": "call", "id": "c2", "connector": "tool", "tool": "run", "timeoutMs": 1000}),
    )
    .await;
    let result = hear(&mut server).await;
    assert!(
        result["error"]["message"]
            .as_str()
            .unwrap()
            .contains("can't start")
    );
    // A cancel for a call that ended, a binary frame and another welcome
    // are ignored.
    say(&mut server, json!({"type": "cancel", "id": "c2"})).await;
    server.send(Message::binary(vec![1])).await.unwrap();
    say(
        &mut server,
        json!({"type": "welcome", "protocol": 1, "machine": {"id": "m1", "name": "laptop"}}),
    )
    .await;
    close(&mut server, CLOSE_UNAUTHORIZED).await;
    assert_eq!(running.await.unwrap(), Stopped::Revoked);
    let logged = logged.lock().unwrap();
    assert!(
        logged[0].contains("connected to") && logged[0].contains("profiles: default"),
        "{logged:?}"
    );
}

#[tokio::test]
async fn it_connects_again_after_a_drop_and_stops_on_closes_it_cannot_fix() {
    for (code, stopped) in [
        (CLOSE_REPLACED, Stopped::Replaced),
        (
            CLOSE_PROTOCOL,
            Stopped::Protocol(format!("close {CLOSE_PROTOCOL}")),
        ),
    ] {
        let mut mock = mock().await;
        let (tunnel, logged) = tunnel_of(&mock.url, &Config::default(), Config::default());
        let running = tokio::spawn({
            let tunnel = Arc::clone(&tunnel);
            async move { tunnel.run().await }
        });
        // Dropped after welcome, then closed 4004 before welcome: both
        // connect again.
        let (server, _) = welcome(&mut mock).await;
        drop(server);
        let mut server = mock.accepted.recv().await.unwrap();
        hear(&mut server).await;
        close(&mut server, 4004).await;
        drop(server);
        let mut server = mock.accepted.recv().await.unwrap();
        hear(&mut server).await;
        close(&mut server, code).await;
        assert_eq!(running.await.unwrap(), stopped);
        let logged = logged.lock().unwrap();
        assert!(
            logged.iter().any(|line| line.contains("(4004)")),
            "{logged:?}"
        );
        assert!(logged.iter().any(|line| line.contains("connecting again")));
    }
}

#[tokio::test]
async fn a_refused_token_stops_and_a_closed_server_is_retried() {
    let mut mock = mock().await;
    mock.refuse.store(1, Ordering::SeqCst);
    let (tunnel, _) = tunnel_of(&mock.url, &Config::default(), Config::default());
    assert_eq!(tunnel.run().await, Stopped::Revoked);

    // Nothing listening at first: it keeps trying.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let (tunnel, logged) = tunnel_of(
        &format!("http://{address}"),
        &Config::default(),
        Config::default(),
    );
    let running = tokio::spawn({
        let tunnel = Arc::clone(&tunnel);
        async move { tunnel.run().await }
    });
    // Windows takes about two seconds to refuse a connection.
    let retried = async {
        while logged.lock().unwrap().len() < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(30), retried)
        .await
        .unwrap();
    running.abort();

    let (tunnel, _) = tunnel_of("ftp://nowhere", &Config::default(), Config::default());
    assert!(matches!(tunnel.run().await, Stopped::Protocol(_)));
    drop(mock.accepted.try_recv());
}

#[tokio::test]
async fn a_reload_advertises_the_new_connectors() {
    let mut mock = mock().await;
    let (tunnel, logged) = tunnel_of(&mock.url, &Config::default(), cli("tool", "tool", &[]));
    let running = tokio::spawn({
        let tunnel = Arc::clone(&tunnel);
        async move { tunnel.run().await }
    });
    let (mut server, hello) = welcome(&mut mock).await;
    assert_eq!(hello["connectors"], json!([]));
    tunnel.reloads.notify_one();
    let advertise = hear(&mut server).await;
    assert_eq!(advertise["type"], "advertise");
    assert_eq!(advertise["connectors"][0]["name"], "tool");
    close(&mut server, CLOSE_UNAUTHORIZED).await;
    running.await.unwrap();
    assert!(
        logged
            .lock()
            .unwrap()
            .iter()
            .any(|line| line == "advertising 1 connectors")
    );

    // A broken configuration is not reloaded.
    let mut mock = mock_again().await;
    let (tunnel, logged) = tunnel_of(&mock.url, &Config::default(), Config::default());
    let running = tokio::spawn({
        let tunnel = Arc::clone(&tunnel);
        async move { tunnel.run().await }
    });
    let (mut server, _) = welcome(&mut mock).await;
    tunnel.reloads.notify_one();
    tokio::time::sleep(Duration::from_millis(50)).await;
    close(&mut server, CLOSE_UNAUTHORIZED).await;
    running.await.unwrap();
    assert!(
        logged
            .lock()
            .unwrap()
            .iter()
            .any(|line| line.contains("not reloaded: broken config"))
    );
}

async fn mock_again() -> Mock {
    mock().await
}

#[tokio::test]
async fn the_tunnel_goes_through_the_proxy_the_environment_names() {
    use crate::proxy::tests::{Answer, proxy};
    let mut mock = mock().await;
    let (heads, address) = proxy(Answer::Tunnel).await;
    let (tunnel, _) = tunnel_of(&mock.url, &Config::default(), Config::default());
    let mut tunnel = Arc::into_inner(tunnel).unwrap();
    tunnel.proxies = Matcher::builder()
        .http(format!("http://ada:secret@{address}"))
        .build();
    let tunnel = Arc::new(tunnel);
    let running = tokio::spawn({
        let tunnel = Arc::clone(&tunnel);
        async move { tunnel.run().await }
    });
    let (mut server, hello) = welcome(&mut mock).await;
    assert_eq!(hello["type"], "hello");
    close(&mut server, CLOSE_UNAUTHORIZED).await;
    assert_eq!(running.await.unwrap(), Stopped::Revoked);
    let target = mock.url.trim_start_matches("http://");
    let head = heads.lock().unwrap()[0].clone();
    assert!(
        head.starts_with(&format!("CONNECT {target} HTTP/1.1\r\n")),
        "{head}"
    );
    assert!(
        head.contains("Proxy-Authorization: Basic YWRhOnNlY3JldA==\r\n"),
        "{head}"
    );

    // A proxy that refuses, and one the tunnel can't speak to, are said
    // and tried again.
    for (proxies, says) in [
        (
            format!(
                "http://{}",
                proxy(Answer::Refuse("HTTP/1.1 403 Forbidden")).await.1
            ),
            "403 Forbidden",
        ),
        ("socks5://127.0.0.1:1080".to_owned(), "only http:// proxies"),
    ] {
        let (tunnel, logged) = tunnel_of(&mock.url, &Config::default(), Config::default());
        let mut tunnel = Arc::into_inner(tunnel).unwrap();
        tunnel.proxies = Matcher::builder().http(proxies).build();
        let running = tokio::spawn(async move { tunnel.run().await });
        loop {
            let found = logged
                .lock()
                .unwrap()
                .iter()
                .any(|line| line.contains(says));
            if found {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        running.abort();
    }
}

#[tokio::test]
async fn tools_not_listed_yet_are_listed_again_and_advertised() {
    let mut mock = mock().await;
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = free.local_addr().unwrap();
    drop(free);
    let mut config = Config::default();
    let mut local = connector("mesher", LocalKind::Mcp, "");
    local.url = Some(format!("http://{address}/mcp"));
    config.add(local).unwrap();
    let (tunnel, logged) = tunnel_of(&mock.url, &config, Config::default());
    let running = tokio::spawn({
        let tunnel = Arc::clone(&tunnel);
        async move { tunnel.run().await }
    });
    let (mut server, hello) = welcome(&mut mock).await;
    assert_eq!(hello["connectors"][0]["tools"], json!([]));
    // Still down at the next tries: nothing new is advertised.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let listener = tokio::net::TcpListener::bind(address).await.unwrap();
    let mcp = Arc::new(crate::mcp_http::tests::Mock::default());
    crate::mcp_http::tests::serve_on(listener, mcp);
    let advertise = hear(&mut server).await;
    assert_eq!(advertise["type"], "advertise");
    assert_eq!(advertise["connectors"][0]["tools"][0]["name"], "echo");
    close(&mut server, CLOSE_UNAUTHORIZED).await;
    running.await.unwrap();
    let logged = logged.lock().unwrap();
    let relisted = "listed tools again: advertising 1 connectors";
    assert_eq!(logged.iter().filter(|line| *line == relisted).count(), 1);
}

#[cfg(unix)]
#[tokio::test]
async fn calls_run_concurrently_and_are_cancelled_or_timed_out() {
    let mut mock = mock().await;
    let mut config = cli("sleep", "sleep", &[]);
    config
        .add(connector("echo", LocalKind::Cli, "echo"))
        .unwrap();
    let (tunnel, _) = tunnel_of(&mock.url, &config, Config::default());
    let running = tokio::spawn({
        let tunnel = Arc::clone(&tunnel);
        async move { tunnel.run().await }
    });
    let (mut server, _) = welcome(&mut mock).await;
    let call = |id: &str, connector: &str, args: &[&str], timeout: u64| {
        json!({"type": "call", "id": id, "connector": connector, "tool": "run",
               "arguments": {"args": args}, "timeoutMs": timeout})
    };
    say(&mut server, call("slow", "sleep", &["30"], 60_000)).await;
    say(&mut server, call("late", "sleep", &["30"], 50)).await;
    say(&mut server, call("fast", "echo", &["hi"], 60_000)).await;
    // Either may come first: a slow machine can take 50 ms to start echo.
    let (first, second) = (hear(&mut server).await, hear(&mut server).await);
    let (fast, late) = if first["id"] == "fast" {
        (first, second)
    } else {
        (second, first)
    };
    assert_eq!(
        (&fast["id"], &fast["result"]["structuredContent"]["stdout"]),
        (&json!("fast"), &json!("hi\n"))
    );
    assert_eq!(late["id"], "late");
    assert_eq!(late["error"]["message"], "the call took longer than 50 ms");
    say(&mut server, json!({"type": "cancel", "id": "slow"})).await;
    let cancelled = hear(&mut server).await;
    assert_eq!(
        cancelled,
        json!({"type": "result", "id": "slow", "error": {"message": "cancelled"}})
    );
    // Calls still running when the connection ends are stopped.
    say(&mut server, call("left", "sleep", &["30"], 60_000)).await;
    close(&mut server, CLOSE_UNAUTHORIZED).await;
    assert_eq!(running.await.unwrap(), Stopped::Revoked);
}

#[test]
fn the_backoff_doubles_up_to_its_most_with_jitter() {
    let backoff = Backoff::default();
    for (failures, most) in [(1, 1.0), (2, 2.0), (3, 4.0), (7, 60.0), (40, 60.0)] {
        let wait = backoff.wait(failures).as_secs_f64();
        assert!(wait <= most && wait > most * 0.74, "{failures}: {wait}");
    }
}

#[test]
fn the_tunnel_url_is_the_servers_websocket() {
    assert_eq!(
        tunnel_url("https://app.mesher.sh").unwrap().as_str(),
        "wss://app.mesher.sh/api/v1/tunnel"
    );
    assert_eq!(
        tunnel_url("http://127.0.0.1:8080/sub/").unwrap().as_str(),
        "ws://127.0.0.1:8080/sub/api/v1/tunnel"
    );
    assert!(tunnel_url("ftp://x").is_err());
}

#[test]
fn a_result_too_large_for_a_frame_becomes_an_error() {
    let big = TunnelFrame::result("c1".into(), Ok(json!({"text": "a".repeat(MAX_FRAME)})));
    let TunnelFrame::Result { error, result, .. } = sized(big) else {
        panic!("not a result");
    };
    assert!(result.is_none());
    assert!(error.unwrap().message.contains("16 MiB"));
    let small = TunnelFrame::result("c1".into(), Ok(json!({})));
    assert_eq!(sized(small.clone()), small);
    let advertise = TunnelFrame::Advertise {
        connectors: Vec::new(),
    };
    assert_eq!(sized(advertise.clone()), advertise);
}

#[test]
fn every_stop_says_what_to_do() {
    assert!(Stopped::Revoked.to_string().contains("enroll"));
    let codes = [
        Stopped::Revoked,
        Stopped::Replaced,
        Stopped::Protocol(String::new()),
    ]
    .map(|s| s.exit_code());
    assert_eq!(codes, [3, 4, 5]);
    assert!(Stopped::Replaced.to_string().contains("took over"));
    assert!(
        Stopped::Protocol("x".into())
            .to_string()
            .contains("update mesher-tunnel")
    );
}

#[tokio::test]
async fn the_handshake_tries_again_until_welcome() {
    let mut mock = mock().await;
    let (tunnel, logged) = tunnel_of(&mock.url, &Config::default(), Config::default());
    let running = tokio::spawn({
        let tunnel = Arc::clone(&tunnel);
        async move { tunnel.run().await }
    });
    // A ping, then a close with no code, before welcome.
    let mut server = mock.accepted.recv().await.unwrap();
    hear(&mut server).await;
    server.send(Message::Ping(vec![1].into())).await.unwrap();
    server.send(Message::Close(None)).await.unwrap();
    drop(server);
    // The server's store failed: 1013, try again later.
    let mut server = mock.accepted.recv().await.unwrap();
    hear(&mut server).await;
    close(&mut server, 1013).await;
    drop(server);
    // Gone without a close.
    let mut server = mock.accepted.recv().await.unwrap();
    hear(&mut server).await;
    drop(server);
    // Silent until the tunnel gives up waiting.
    let mut silent = mock.accepted.recv().await.unwrap();
    hear(&mut silent).await;
    // Welcomed at last; a frame of a newer server is ignored.
    let (mut server, _) = welcome(&mut mock).await;
    say(&mut server, json!({"type": "later"})).await;
    close(&mut server, CLOSE_UNAUTHORIZED).await;
    assert_eq!(running.await.unwrap(), Stopped::Revoked);
    drop(silent);
    let logged = logged.lock().unwrap();
    let said = |what: &str| logged.iter().any(|line| line.contains(what));
    assert!(said("(the server closed the connection)"), "{logged:?}");
    assert!(
        said("the server closed the connection (1013)"),
        "{logged:?}"
    );
    assert!(said("did not answer hello"), "{logged:?}");
    assert!(said("connected to"), "{logged:?}");
}

#[tokio::test]
async fn a_token_that_is_no_header_was_revoked() {
    let (tunnel, _) = tunnel_of("http://127.0.0.1:1", &Config::default(), Config::default());
    let mut tunnel = Arc::try_unwrap(tunnel).ok().unwrap();
    tunnel.credentials.token = "mt_\n".into();
    assert_eq!(tunnel.run().await, Stopped::Revoked);
}
