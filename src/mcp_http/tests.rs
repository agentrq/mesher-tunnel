// SPDX-License-Identifier: Apache-2.0

use std::sync::atomic::AtomicUsize;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::State as Extract;
use axum::http::{HeaderMap, HeaderValue, StatusCode as Status, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;

use super::*;
use crate::mcp::{call_tool, list_tools};

/// A message the mock was sent: the session and version it carried, and
/// itself.
type Seen = (Option<String>, Option<String>, Value);

/// A mock MCP server: it notes what it is sent and answers by method, and
/// for `tools/call` by the tool's name.
#[derive(Default)]
pub(crate) struct Mock {
    /// Each message: the session and version it carried, and itself.
    seen: Mutex<Vec<Seen>>,
    /// How many of the next messages that carry a session answer 404.
    forget: AtomicUsize,
    /// How many sessions it gave.
    sessions: AtomicUsize,
    /// Whether it gives no session at all.
    sessionless: bool,
}

impl Mock {
    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    /// Waits until a message `matches`, and returns it.
    async fn awaits(&self, matches: impl Fn(&Value) -> bool) -> Value {
        loop {
            let found = self.seen().into_iter().find(|(_, _, m)| matches(m));
            if let Some((_, _, message)) = found {
                return message;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

fn sse(body: impl Into<Body>) -> Response {
    ([(header::CONTENT_TYPE, "text/event-stream")], body.into()).into_response()
}

fn json_answer(id: &Value, result: &Value) -> Response {
    let body = json!({"jsonrpc": "2.0", "id": id, "result": result});
    (
        [(header::CONTENT_TYPE, "application/json")],
        body.to_string(),
    )
        .into_response()
}

async fn handle(Extract(mock): Extract<Arc<Mock>>, headers: HeaderMap, body: Bytes) -> Response {
    let message: Value = serde_json::from_slice(&body).unwrap();
    let read = |name: &str| {
        headers
            .get(name)
            .map(|value| value.to_str().unwrap().to_owned())
    };
    let session = read(SESSION);
    assert_eq!(read("accept").as_deref(), Some(ACCEPTS));
    mock.seen
        .lock()
        .unwrap()
        .push((session.clone(), read(VERSION), message.clone()));
    if session.is_some() && mock.forget.load(Ordering::SeqCst) > 0 {
        mock.forget.fetch_sub(1, Ordering::SeqCst);
        return Status::NOT_FOUND.into_response();
    }
    let (Some(method), Some(id)) = (message["method"].as_str(), message.get("id")) else {
        // A notification, or an answer to the server's own request.
        return Status::ACCEPTED.into_response();
    };
    match method {
        "initialize" => {
            let given = mock.sessions.fetch_add(1, Ordering::SeqCst) + 1;
            let mut answer = json_answer(id, &json!({"protocolVersion": "2025-03-26"}));
            if !mock.sessionless {
                let session = HeaderValue::from_str(&format!("s{given}")).unwrap();
                answer.headers_mut().insert(SESSION, session);
            }
            answer
        }
        "tools/list" => json_answer(id, &json!({"tools": [{"name": "echo"}]})),
        _ => call(id, message["params"]["name"].as_str().unwrap()).await,
    }
}

/// The answer to a `tools/call` of the tool `name`.
async fn call(id: &Value, name: &str) -> Response {
    let answer = json!({"jsonrpc": "2.0", "id": id, "result": {"content": [], "tool": name}});
    match name {
        // Noise around the answer: a comment, an event name, a
        // notification, a ping, another request's answer, not JSON; then
        // the answer, over two data lines.
        "echo" => {
            let text = answer.to_string();
            // Split where JSON may take a newline: after a comma.
            let (head, tail) = text.split_at(text.find(',').unwrap() + 1);
            sse(format!(
                ": hi\n\nevent: message\ndata: {}\n\ndata: {}\n\nid: 7\ndata: {}\n\ndata: nope\n\ndata:{head}\r\ndata: {tail}\n\n",
                json!({"jsonrpc": "2.0", "method": "notifications/progress"}),
                json!({"jsonrpc": "2.0", "id": "p1", "method": "ping"}),
                json!({"jsonrpc": "2.0", "id": 999, "result": {}}),
            ))
        }
        // The answer is the stream's last event, without its blank line
        // or even its newline.
        "last" => sse(format!("data: {answer}")),
        "none" => sse("data: {\"jsonrpc\": \"2.0\", \"method\": \"x\"}\n\n"),
        "fail" => {
            let error =
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32602, "message": "bad"}});
            (
                [(header::CONTENT_TYPE, "application/json")],
                error.to_string(),
            )
                .into_response()
        }
        "batch" => {
            let batch = json!([{"jsonrpc": "2.0", "id": 999, "result": {}}, answer]);
            (
                [(header::CONTENT_TYPE, "application/json")],
                batch.to_string(),
            )
                .into_response()
        }
        "garbage" => ([(header::CONTENT_TYPE, "application/json")], "nope").into_response(),
        "boom" => Status::INTERNAL_SERVER_ERROR.into_response(),
        "huge" => " ".repeat(MAX_MESSAGE + 1).into_response(),
        "huge-sse" => sse(format!("data: {}", " ".repeat(MAX_MESSAGE + 1))),
        "broken" => {
            use futures_util::StreamExt as _;
            // Cut off once the head and a first part are on their way.
            let first = futures_util::stream::iter([Ok(Bytes::from_static(b"data: {"))]);
            let cut = futures_util::stream::once(async {
                tokio::time::sleep(Duration::from_millis(50)).await;
                Err(std::io::Error::other("cut"))
            });
            sse(Body::from_stream(first.chain(cut)))
        }
        _ => std::future::pending().await,
    }
}

/// Serves `mock` at `/mcp`; returns its URL.
pub(crate) async fn serve(mock: Arc<Mock>) -> Url {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    serve_on(listener, mock);
    url.parse().unwrap()
}

/// Serves `mock` at `/mcp` on `listener`.
pub(crate) fn serve_on(listener: tokio::net::TcpListener, mock: Arc<Mock>) {
    let router = Router::new().route("/mcp", post(handle)).with_state(mock);
    tokio::spawn(async move { axum::serve(listener, router).await });
}

#[tokio::test]
async fn it_initializes_lists_and_calls_over_json_and_streams() {
    let mock = Arc::new(Mock::default());
    let client = HttpMcp::connect(serve(Arc::clone(&mock)).await)
        .await
        .unwrap();
    let tools = list_tools(&client).await.unwrap();
    assert_eq!(tools, [json!({"name": "echo"})]);
    let echoed = call_tool(&client, "echo", json!({"a": 1})).await.unwrap();
    assert_eq!(echoed["tool"], "echo");
    let last = call_tool(&client, "last", Value::Null).await.unwrap();
    assert_eq!(last["tool"], "last");
    let batch = call_tool(&client, "batch", json!({})).await.unwrap();
    assert_eq!(batch["tool"], "batch");

    // The server's ping is answered with a message of its own.
    let pong = mock.awaits(|m| m["id"] == "p1").await;
    assert_eq!(pong, json!({"jsonrpc": "2.0", "id": "p1", "result": {}}));
    let seen = mock.seen();
    let (session, version, first) = &seen[0];
    assert_eq!((session, version), (&None, &None));
    assert_eq!(first["method"], "initialize");
    assert_eq!(first["params"]["clientInfo"]["name"], "mesher-tunnel");
    // Everything after carries the session and the version agreed on.
    for (session, version, message) in &seen[1..] {
        assert_eq!(session.as_deref(), Some("s1"), "{message}");
        assert_eq!(version.as_deref(), Some("2025-03-26"), "{message}");
    }
    assert_eq!(seen[1].2["method"], "notifications/initialized");
}

#[tokio::test]
async fn a_forgotten_session_is_started_again_once() {
    let mock = Arc::new(Mock::default());
    let client = HttpMcp::connect(serve(Arc::clone(&mock)).await)
        .await
        .unwrap();
    mock.forget.store(1, Ordering::SeqCst);
    let echoed = call_tool(&client, "batch", json!({})).await.unwrap();
    assert_eq!(echoed["tool"], "batch");
    assert_eq!(mock.sessions.load(Ordering::SeqCst), 2);
    let (session, _, _) = mock.seen().pop().unwrap();
    assert_eq!(session.as_deref(), Some("s2"));

    // Forgotten again right away: the call fails.
    mock.forget.store(2, Ordering::SeqCst);
    let failed = call_tool(&client, "batch", json!({})).await.unwrap_err();
    assert_eq!(failed, "the MCP server forgot the session");
}

#[tokio::test]
async fn a_server_without_sessions_sends_none() {
    let mock = Arc::new(Mock {
        sessionless: true,
        ..Mock::default()
    });
    let client = HttpMcp::connect(serve(Arc::clone(&mock)).await)
        .await
        .unwrap();
    // Without a session, 404 is no expiry: there is nothing to forget.
    mock.forget.store(1, Ordering::SeqCst);
    call_tool(&client, "batch", json!({})).await.unwrap();
    assert!(mock.seen().iter().all(|(session, _, _)| session.is_none()));
}

#[tokio::test]
async fn failures_say_what_went_wrong() {
    let mock = Arc::new(Mock::default());
    let url = serve(Arc::clone(&mock)).await;
    let client = HttpMcp::connect(url.clone()).await.unwrap();
    let failed = |tool: &'static str| {
        let client = client.clone();
        async move { call_tool(&client, tool, json!({})).await.unwrap_err() }
    };
    assert_eq!(
        failed("fail").await,
        "the MCP server answered error -32602: bad"
    );
    assert_eq!(
        failed("garbage").await,
        "the MCP server's answer is not JSON"
    );
    assert_eq!(
        failed("boom").await,
        format!("the MCP server at {url} answered HTTP 500 Internal Server Error")
    );
    assert_eq!(
        failed("none").await,
        "the MCP server ended its answer without one"
    );
    assert_eq!(failed("huge").await, "the MCP server's answer is too large");
    assert_eq!(
        failed("huge-sse").await,
        "the MCP server's answer is too large"
    );
    let broken = failed("broken").await;
    assert!(
        broken.starts_with("the MCP server's answer broke off: "),
        "{broken}"
    );
    let other = json!({"jsonrpc": "2.0", "id": 2, "result": {}});
    assert_eq!(client.event(&other.to_string(), 1), None);

    // A port nothing listens on.
    let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gone: Url = format!("http://{}/mcp", closed.local_addr().unwrap())
        .parse()
        .unwrap();
    drop(closed);
    let unreachable = HttpMcp::connect(gone.clone()).await.unwrap_err();
    let said = format!("the MCP server at {gone} can't be reached: ");
    assert!(unreachable.starts_with(&said), "{unreachable}");
}

#[tokio::test]
async fn a_call_given_up_is_cancelled() {
    let mock = Arc::new(Mock::default());
    let client = HttpMcp::connect(serve(Arc::clone(&mock)).await)
        .await
        .unwrap();
    let call = tokio::spawn({
        let client = client.clone();
        async move { call_tool(&client, "slow", json!({})).await }
    });
    let request = mock.awaits(|m| m["params"]["name"] == "slow").await;
    call.abort();
    let cancelled = mock
        .awaits(|m| m["method"] == "notifications/cancelled")
        .await;
    assert_eq!(cancelled["params"]["requestId"], request["id"]);
}

#[test]
fn a_client_is_made_for_any_url_and_dropped_without_a_runtime() {
    for url in [
        "http://localhost:8080/mcp",
        "http://127.0.0.1:8080/mcp",
        "http://[::1]:8080/mcp",
        "https://mcp.example.com/mcp",
    ] {
        HttpMcp::new(url.parse().unwrap()).unwrap();
    }
    let client = HttpMcp::new("http://127.0.0.1:1/mcp".parse().unwrap()).unwrap();
    // Given up outside a runtime: nobody to tell.
    drop(Pending {
        client,
        id: 1,
        answered: false,
    });
}

#[test]
fn events_are_read_across_chunks() {
    let mut events = Events::default();
    assert_eq!(events.feed(b"data: a").unwrap(), Vec::<String>::new());
    assert_eq!(events.feed(b"b\ndata: c\n").unwrap(), Vec::<String>::new());
    assert_eq!(events.feed(b"\n\ndata: d\n\n").unwrap(), ["ab\nc", "d"]);
    assert_eq!(events.finish(), None);
    let mut big = Events::default();
    assert!(big.feed(&vec![b'x'; MAX_MESSAGE + 1]).is_err());
}
