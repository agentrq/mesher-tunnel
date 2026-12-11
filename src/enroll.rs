// SPDX-License-Identifier: Apache-2.0

//! Enrolment with the OAuth 2.0 Device Authorization Grant (RFC 8628,
//! [`PROTOCOL.md`] §1): the machine shows a code, a person approves it
//! from a browser signed in to mesher, and the machine gets its token.
//!
//! [`PROTOCOL.md`]: https://github.com/agentrq/mesher-tunnel/blob/main/PROTOCOL.md

use std::io::Write;
use std::time::{Duration, Instant};

use serde::Deserialize;
use url::Url;

use crate::config::Credentials;
use crate::names::check_machine;
use crate::wire::MachineInfo;

/// The tunnel's OAuth client id.
pub const CLIENT_ID: &str = "mesher-tunnel";

/// The scope it asks for.
pub const SCOPE: &str = "tunnel";

/// The device code grant type.
pub const DEVICE_CODE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";

/// How long to wait between polls when the server names no interval.
const DEFAULT_INTERVAL: u64 = 5;

/// How long one request may take.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// How the device flow waits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pace {
    /// One second of the server's `interval` and `expires_in`.
    pub second: Duration,
}

impl Default for Pace {
    fn default() -> Self {
        Self {
            second: Duration::from_secs(1),
        }
    }
}

/// The server's answer to the device authorization request.
#[derive(Debug, Deserialize)]
struct DeviceAuthorization {
    device_code: String,
    user_code: String,
    verification_uri: String,
    #[serde(default)]
    verification_uri_complete: Option<String>,
    expires_in: u64,
    #[serde(default)]
    interval: Option<u64>,
}

/// The token response.
#[derive(Debug, Deserialize)]
#[allow(clippy::struct_field_names)] // RFC 6749's names.
struct Token {
    access_token: String,
    #[serde(default)]
    machine_id: String,
    #[serde(default)]
    machine_name: String,
}

/// An OAuth error response.
#[derive(Debug, Deserialize)]
struct OAuthError {
    error: String,
    #[serde(default)]
    error_description: Option<String>,
}

impl OAuthError {
    fn message(&self) -> String {
        match &self.error_description {
            Some(description) => format!("{} ({description})", self.error),
            None => self.error.clone(),
        }
    }
}

/// `server` as a base URL: `https://` (or `http://`), without a trailing
/// slash.
///
/// # Errors
///
/// It is not an http(s) URL.
pub fn server_url(server: &str) -> Result<Url, String> {
    let with_scheme = if server.contains("://") {
        server.to_owned()
    } else {
        format!("https://{server}")
    };
    let mut url =
        Url::parse(&with_scheme).map_err(|error| format!("{server} is not a URL: {error}"))?;
    if !matches!(url.scheme(), "https" | "http") || url.host_str().is_none() {
        return Err(format!("{server} is not an https:// URL"));
    }
    url.set_query(None);
    url.set_fragment(None);
    let path = url.path().trim_end_matches('/').to_owned();
    url.set_path(&path);
    Ok(url)
}

/// `base` with `path` after its own path.
fn endpoint(base: &Url, path: &str) -> String {
    format!("{}{path}", base.as_str().trim_end_matches('/'))
}

/// Enrols this machine with `server`, as `name` if given (else the server
/// picks one from the host name), writing what the person must do to
/// `out`, and returns the credentials to keep.
///
/// # Errors
///
/// The name is not valid, the server can't be reached or refuses, the
/// person denied it, or the code expired.
pub async fn enroll(
    server: &str,
    name: Option<&str>,
    info: &MachineInfo,
    out: &mut (impl Write + Send),
    pace: Pace,
) -> Result<Credentials, String> {
    if let Some(name) = name {
        check_machine(name)?;
    }
    let base = server_url(server)?;
    crate::install_tls();
    let builder = reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .user_agent(format!("mesher-tunnel/{}", crate::VERSION));
    // Building fails only without a TLS provider, installed just above.
    let http = builder.build().map_err(crate::message)?;
    let mut form = vec![
        ("client_id", CLIENT_ID),
        ("scope", SCOPE),
        ("hostname", info.hostname.as_str()),
        ("os", info.os.as_str()),
        ("arch", info.arch.as_str()),
        ("version", crate::VERSION),
    ];
    if let Some(name) = name {
        form.push(("machine_name", name));
    }
    let unreachable = |error: reqwest::Error| format!("{base} can't be reached: {error}");
    let response = http
        .post(endpoint(&base, "/oauth2/device_authorization"))
        .form(&form)
        .send()
        .await
        .map_err(unreachable)?;
    let status = response.status();
    let body = response.bytes().await.map_err(unreachable)?;
    if !status.is_success() {
        return Err(match serde_json::from_slice::<OAuthError>(&body) {
            Ok(error) => format!("{base} refused to enrol a machine: {}", error.message()),
            Err(_) => {
                format!("{base} refused to enrol a machine ({status}): is it a mesher server?")
            }
        });
    }
    let device: DeviceAuthorization = serde_json::from_slice(&body)
        .map_err(|error| format!("{base} answered something unexpected: {error}"))?;
    let open = device
        .verification_uri_complete
        .as_deref()
        .unwrap_or(&device.verification_uri);
    // The prompt is best effort: the approval does not depend on it.
    let _ = writeln!(
        out,
        "To enrol this machine, open this page in a browser signed in to mesher:\n\n    {open}\n\n\
         check that it shows the code {} and approve it.\nWaiting for approval...",
        device.user_code
    );
    // Best effort too.
    let _ = out.flush();

    let started = Instant::now();
    let expires = pace.second * u32::try_from(device.expires_in).unwrap_or(u32::MAX);
    let mut interval = device.interval.unwrap_or(DEFAULT_INTERVAL);
    let token_url = endpoint(&base, "/oauth2/token");
    loop {
        tokio::time::sleep(pace.second * u32::try_from(interval).unwrap_or(u32::MAX)).await;
        if started.elapsed() > expires {
            return Err("the code expired before it was approved: run enroll again".into());
        }
        let form = [
            ("grant_type", DEVICE_CODE_GRANT),
            ("device_code", device.device_code.as_str()),
            ("client_id", CLIENT_ID),
        ];
        let response = http.post(&token_url).form(&form).send().await;
        // A network blip: try again at the next poll.
        let Ok(response) = response else { continue };
        let status = response.status();
        let body = response.bytes().await.unwrap_or_default();
        if status.is_success() {
            let token: Token = serde_json::from_slice(&body)
                .map_err(|error| format!("{base} answered something unexpected: {error}"))?;
            return Ok(Credentials {
                server: base.as_str().trim_end_matches('/').to_owned(),
                token: token.access_token,
                machine_id: token.machine_id,
                machine_name: token.machine_name,
            });
        }
        let Ok(error) = serde_json::from_slice::<OAuthError>(&body) else {
            // A server error without an OAuth answer: try again.
            continue;
        };
        match error.error.as_str() {
            "authorization_pending" => {}
            "slow_down" => interval += 5,
            "access_denied" => return Err("the enrolment was denied".into()),
            "expired_token" => {
                return Err("the code expired before it was approved: run enroll again".into());
            }
            _ => return Err(format!("{base} refused: {}", error.message())),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use axum::extract::{Form, State};
    use axum::http::StatusCode;
    use axum::response::{IntoResponse, Response};
    use axum::routing::post;
    use axum::{Json, Router};
    use serde_json::json;

    use super::*;

    /// What the mock server answers to each token poll, in turn, and what it
    /// was sent.
    #[derive(Default)]
    struct Mock {
        polls: Mutex<Vec<(StatusCode, serde_json::Value)>>,
        authorize: Mutex<Option<(StatusCode, String)>>,
        seen: Mutex<Vec<HashMap<String, String>>>,
    }

    async fn authorize(
        State(mock): State<Arc<Mock>>,
        Form(form): Form<HashMap<String, String>>,
    ) -> Response {
        mock.seen.lock().unwrap().push(form);
        if let Some((status, body)) = mock.authorize.lock().unwrap().clone() {
            return (status, body).into_response();
        }
        Json(json!({
            "device_code": "BBBBCCCC.secret",
            "user_code": "BBBB-CCCC",
            "verification_uri": "http://x/device",
            "verification_uri_complete": "http://x/device?user_code=BBBB-CCCC",
            "expires_in": 600,
            "interval": 1,
        }))
        .into_response()
    }

    async fn token(
        State(mock): State<Arc<Mock>>,
        Form(form): Form<HashMap<String, String>>,
    ) -> Response {
        mock.seen.lock().unwrap().push(form);
        let mut polls = mock.polls.lock().unwrap();
        // Pending once the answers given run out.
        let next = (!polls.is_empty()).then(|| polls.remove(0));
        let (status, body) = next.unwrap_or_else(pending);
        (status, Json(body)).into_response()
    }

    async fn serve(mock: &Arc<Mock>) -> String {
        let router = Router::new()
            .route("/base/oauth2/device_authorization", post(authorize))
            .route("/base/oauth2/token", post(token))
            .with_state(Arc::clone(mock));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await });
        format!("http://{address}/base/")
    }

    fn pending() -> (StatusCode, serde_json::Value) {
        (
            StatusCode::BAD_REQUEST,
            json!({"error": "authorization_pending"}),
        )
    }

    const FAST: Pace = Pace {
        second: Duration::from_millis(1),
    };

    fn info() -> MachineInfo {
        MachineInfo {
            hostname: "laptop.local".into(),
            os: "linux".into(),
            arch: "aarch64".into(),
        }
    }

    #[tokio::test]
    async fn an_approved_machine_keeps_its_token() {
        let mock = Arc::new(Mock::default());
        *mock.polls.lock().unwrap() = vec![
            pending(),
            (StatusCode::BAD_REQUEST, json!({"error": "slow_down"})),
            (StatusCode::INTERNAL_SERVER_ERROR, json!("oops")),
            (
                StatusCode::OK,
                json!({"access_token": "mt_x", "token_type": "Bearer", "scope": "tunnel",
                       "machine_id": "0nS1kq3Fz9a", "machine_name": "laptop"}),
            ),
        ];
        let server = serve(&mock).await;
        let mut out = Vec::new();
        let credentials = enroll(&server, Some("laptop"), &info(), &mut out, FAST)
            .await
            .unwrap();
        assert_eq!(credentials.token, "mt_x");
        assert_eq!(credentials.server, server.trim_end_matches('/'));
        assert_eq!(
            (
                credentials.machine_id.as_str(),
                credentials.machine_name.as_str()
            ),
            ("0nS1kq3Fz9a", "laptop")
        );
        let shown = String::from_utf8(out).unwrap();
        assert!(shown.contains("/device?user_code=BBBB-CCCC"), "{shown}");
        assert!(shown.contains("code BBBB-CCCC"));
        let seen = mock.seen.lock().unwrap();
        let asked = &seen[0];
        assert_eq!(asked["client_id"], CLIENT_ID);
        assert_eq!(asked["scope"], SCOPE);
        assert_eq!(asked["machine_name"], "laptop");
        assert_eq!(asked["hostname"], "laptop.local");
        assert_eq!(asked["version"], crate::VERSION);
        assert_eq!(seen[1]["grant_type"], DEVICE_CODE_GRANT);
        assert_eq!(seen[1]["device_code"], "BBBBCCCC.secret");
    }

    #[tokio::test]
    async fn a_denied_expired_or_refused_enrolment_says_so() {
        for (answer, says) in [
            (json!({"error": "access_denied"}), "denied"),
            (json!({"error": "expired_token"}), "expired"),
            (
                json!({"error": "invalid_grant", "error_description": "used"}),
                "invalid_grant (used)",
            ),
        ] {
            let mock = Arc::new(Mock::default());
            *mock.polls.lock().unwrap() = vec![(StatusCode::BAD_REQUEST, answer)];
            let server = serve(&mock).await;
            let failed = enroll(&server, None, &info(), &mut Vec::new(), FAST)
                .await
                .unwrap_err();
            assert!(failed.contains(says), "{failed}");
            assert!(!mock.seen.lock().unwrap()[0].contains_key("machine_name"));
        }
        let mock = Arc::new(Mock::default());
        *mock.polls.lock().unwrap() = vec![(StatusCode::OK, json!({"nope": 1}))];
        let server = serve(&mock).await;
        let odd = enroll(&server, None, &info(), &mut Vec::new(), FAST).await;
        assert!(odd.unwrap_err().contains("unexpected"));
    }

    #[tokio::test]
    async fn a_code_nobody_approves_expires() {
        let mock = Arc::new(Mock::default());
        let server = serve(&mock).await;
        // 600 "seconds" of 1 µs each pass while polling every 1.
        let pace = Pace {
            second: Duration::from_micros(10),
        };
        let failed = enroll(&server, None, &info(), &mut Vec::new(), pace).await;
        assert!(failed.unwrap_err().contains("expired"));
    }

    #[tokio::test]
    async fn a_server_that_will_not_enrol_is_reported() {
        let mock = Arc::new(Mock::default());
        let server = serve(&mock).await;
        let cases = [
            (
                (StatusCode::BAD_REQUEST, r#"{"error":"invalid_scope"}"#),
                "invalid_scope",
            ),
            ((StatusCode::NOT_FOUND, "no"), "is it a mesher server"),
            ((StatusCode::OK, "{}"), "unexpected"),
        ];
        for ((status, body), says) in cases {
            *mock.authorize.lock().unwrap() = Some((status, body.to_owned()));
            let failed = enroll(&server, None, &info(), &mut Vec::new(), FAST)
                .await
                .unwrap_err();
            assert!(failed.contains(says), "{failed}");
        }
        let bad_name = enroll(&server, Some("Bad Name"), &info(), &mut Vec::new(), FAST).await;
        assert!(bad_name.unwrap_err().contains("lowercase"));
        let nowhere = enroll("http://127.0.0.1:1", None, &info(), &mut Vec::new(), FAST).await;
        assert!(nowhere.unwrap_err().contains("can't be reached"));
    }

    #[test]
    fn servers_are_https_base_urls() {
        assert_eq!(
            server_url("app.mesher.sh").unwrap().as_str(),
            "https://app.mesher.sh/"
        );
        let url = server_url("https://mesher.example.com/sub/?x=1#y").unwrap();
        assert_eq!(url.as_str(), "https://mesher.example.com/sub");
        assert_eq!(
            endpoint(&url, "/oauth2/token"),
            "https://mesher.example.com/sub/oauth2/token"
        );
        assert!(server_url("ftp://x").is_err());
        assert!(server_url("https://").is_err());
        assert!(server_url("file:///etc").is_err());
        assert_eq!(Pace::default().second, Duration::from_secs(1));
    }
}
