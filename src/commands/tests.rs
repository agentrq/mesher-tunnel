// SPDX-License-Identifier: Apache-2.0

use serde_json::Value;

use super::*;

fn cli(args: &[&str]) -> Cli {
    let mut all = vec![OsString::from("mesher-tunnel")];
    all.extend(args.iter().map(OsString::from));
    parse(all).unwrap()
}

async fn ok(paths: &Paths, args: &[&str]) -> String {
    let outcome = run(cli(args), paths, &mut Vec::new()).await.unwrap();
    assert_eq!(outcome.code, 0);
    outcome.stdout
}

async fn fails(paths: &Paths, args: &[&str]) -> String {
    run(cli(args), paths, &mut Vec::new()).await.unwrap_err()
}

fn enrolled(paths: &Paths) {
    Credentials {
        server: "https://app.mesher.sh".into(),
        token: "mt_x".into(),
        machine_id: "m1".into(),
        machine_name: "laptop".into(),
    }
    .save(&paths.credentials())
    .unwrap();
}

#[tokio::test]
async fn connectors_are_added_listed_and_removed() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(dir.path());
    assert!(
        ok(&paths, &["connectors", "list"])
            .await
            .contains("No connectors yet")
    );
    let added = ok(
        &paths,
        &[
            "connectors",
            "add",
            "files",
            "--mcp",
            "--title",
            "Files",
            "--description",
            "Docs",
            "--env",
            "LOG=debug",
            "--cwd",
            "/tmp",
            "--",
            "npx",
            "-y",
            "server-filesystem",
            "~/Documents",
        ],
    )
    .await;
    assert!(added.contains("<machine>-files"), "{added}");
    enrolled(&paths);
    let added = ok(
        &paths,
        &["connectors", "add", "ffmpeg", "--cli", "--", "ffmpeg"],
    )
    .await;
    assert!(added.contains("laptop-ffmpeg"), "{added}");
    let url = "http://127.0.0.1:8080/mcp";
    let added = ok(&paths, &["connectors", "add", "mesher", "--url", url]).await;
    assert!(added.contains("laptop-mesher"), "{added}");
    let run = fails(
        &paths,
        &["connectors", "add", "x", "--url", url, "--", "npx"],
    )
    .await;
    assert!(run.contains("not run"), "{run}");
    let ftp = fails(&paths, &["connectors", "add", "x", "--url", "ftp://x"]).await;
    assert!(ftp.contains("not an http or https URL"), "{ftp}");
    let config = Config::load(&paths.config()).unwrap();
    let files = config.get("files").unwrap();
    assert_eq!(files.kind, LocalKind::Mcp);
    assert_eq!(files.command, "npx");
    assert_eq!(files.args, ["-y", "server-filesystem", "~/Documents"]);
    assert_eq!(files.env["LOG"], "debug");
    assert_eq!(files.cwd.as_deref(), Some(std::path::Path::new("/tmp")));
    let listed = ok(&paths, &["connectors", "list"]).await;
    assert_eq!(
        listed,
        "files\tmcp\tnpx -y server-filesystem ~/Documents\nffmpeg\tcli\tffmpeg\nmesher\tmcp\thttp://127.0.0.1:8080/mcp\n"
    );
    let listed: Value =
        serde_json::from_str(&ok(&paths, &["connectors", "list", "--json"]).await).unwrap();
    assert_eq!(
        listed["connectors"][0]["env"],
        serde_json::json!(["LOG"]),
        "values stay private"
    );
    assert_eq!(listed["connectors"][2]["url"], url);
    let taken = fails(&paths, &["connectors", "add", "files", "--cli", "--", "x"]).await;
    assert!(taken.contains("exists"));
    let bad_env = fails(
        &paths,
        &["connectors", "add", "x", "--cli", "--env", "=1", "--", "x"],
    )
    .await;
    assert!(bad_env.contains("KEY=VALUE"));
    assert!(
        ok(&paths, &["connectors", "remove", "files"])
            .await
            .contains("Removed files")
    );
    assert!(
        fails(&paths, &["connectors", "remove", "files"])
            .await
            .contains("no connector")
    );
}

#[test]
fn the_command_line_needs_a_kind_and_a_command() {
    let parse_args = |args: &[&str]| {
        let mut all = vec!["mesher-tunnel"];
        all.extend_from_slice(args);
        parse(all.into_iter().map(OsString::from))
    };
    assert!(parse_args(&["connectors", "add", "x", "--", "y"]).is_err());
    assert!(parse_args(&["connectors", "add", "x", "--mcp", "--cli", "--", "y"]).is_err());
    assert!(parse_args(&["connectors", "add", "x", "--mcp"]).is_err());
    assert!(parse_args(&["connectors", "add", "x", "--url", "http://h/mcp"]).is_ok());
    assert!(parse_args(&["connectors", "add", "x", "--cli", "--url", "http://h/mcp"]).is_err());
    assert!(parse_args(&["enroll"]).is_err());
    assert!(parse_args(&["version"]).is_ok());
}

#[tokio::test]
async fn status_shows_the_enrolment_and_connectors() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(dir.path());
    let shown = ok(&paths, &["status"]).await;
    assert!(shown.contains("Not enrolled"), "{shown}");
    assert!(shown.contains("Connectors: 0"));
    let shown: Value = serde_json::from_str(&ok(&paths, &["status", "--json"]).await).unwrap();
    assert_eq!(
        (&shown["enrolled"], &shown["machine"]),
        (&Value::Bool(false), &Value::Null)
    );
    enrolled(&paths);
    ok(
        &paths,
        &[
            "connectors",
            "add",
            "git",
            "--cli",
            "--",
            "git",
            "-C",
            "/src",
        ],
    )
    .await;
    let shown = ok(&paths, &["status"]).await;
    assert!(
        shown.contains("Enrolled with https://app.mesher.sh as laptop (m1)"),
        "{shown}"
    );
    assert!(shown.contains("  git\tcli\tgit -C /src"), "{shown}");
    let shown: Value = serde_json::from_str(&ok(&paths, &["status", "--json"]).await).unwrap();
    assert_eq!(shown["machine"]["name"], "laptop");
    assert_eq!(shown["server"], "https://app.mesher.sh");
    assert_eq!(
        shown["connectors"][0]["args"],
        serde_json::json!(["-C", "/src"])
    );
    assert_eq!(shown["version"], crate::VERSION);
}

#[tokio::test]
async fn logout_version_and_reload() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(dir.path().join("home"));
    assert_eq!(
        ok(&paths, &["version"]).await,
        format!("mesher-tunnel {}\n", crate::VERSION)
    );
    assert!(ok(&paths, &["logout"]).await.contains("Not enrolled"));
    enrolled(&paths);
    assert!(ok(&paths, &["logout"]).await.contains("Logged out"));
    assert!(!paths.credentials().exists());
    assert!(ok(&paths, &["reload"]).await.contains("reloads"));
    assert!(paths.reload_stamp().exists());
}

#[tokio::test]
async fn enroll_and_serve_need_the_right_state() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(dir.path());
    let not_enrolled = fails(&paths, &["serve"]).await;
    assert!(not_enrolled.contains("not enrolled"));
    enrolled(&paths);
    let again = fails(&paths, &["enroll", "--server", "https://x"]).await;
    assert!(again.contains("already enrolled as laptop"), "{again}");
    // A broken configuration stops serve before it connects.
    std::fs::write(paths.config(), "[").unwrap();
    assert!(fails(&paths, &["serve"]).await.contains("config.toml"));
    Credentials::remove(&paths.credentials()).unwrap();
    let nowhere = enroll_command(
        &paths,
        "http://127.0.0.1:1",
        None,
        &mut Vec::new(),
        Pace::default(),
    )
    .await;
    assert!(nowhere.unwrap_err().contains("can't be reached"));
}

#[tokio::test]
async fn serve_stops_when_the_server_refuses_the_machine() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(dir.path());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = [0; 4096];
            let _ = tokio::io::AsyncReadExt::read(&mut stream, &mut buffer).await;
            let refused = b"HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\n\r\n";
            let _ = tokio::io::AsyncWriteExt::write_all(&mut stream, refused).await;
        }
    });
    Credentials {
        server: format!("http://{address}"),
        token: "mt_x".into(),
        machine_id: "m1".into(),
        machine_name: "laptop".into(),
    }
    .save(&paths.credentials())
    .unwrap();
    let mut err = Vec::new();
    let stopped = run(cli(&["serve"]), &paths, &mut err).await.unwrap();
    assert_eq!(
        stopped,
        Outcome {
            stdout: String::new(),
            code: 3
        }
    );
    let err = String::from_utf8(err).unwrap();
    assert!(err.contains("no connectors yet"), "{err}");
    assert!(
        err.contains("mesher-tunnel: the server no longer knows"),
        "{err}"
    );
    // With a connector there is nothing to warn about.
    ok(&paths, &["connectors", "add", "git", "--cli", "--", "git"]).await;
    let mut err = Vec::new();
    let stopped = run(cli(&["serve"]), &paths, &mut err).await.unwrap();
    assert_eq!(stopped.code, 3);
    assert!(
        !String::from_utf8(err)
            .unwrap()
            .contains("no connectors yet")
    );
}

#[tokio::test]
async fn a_changed_config_or_stamp_asks_for_a_reload() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(dir.path());
    let reloads = Arc::new(Notify::new());
    // Files only: a SIGHUP another test sends must not count here.
    watch_files(
        paths.clone(),
        Arc::clone(&reloads),
        Duration::from_millis(10),
    );
    tokio::time::sleep(Duration::from_millis(30)).await;
    std::fs::write(paths.reload_stamp(), "x").unwrap();
    tokio::time::timeout(Duration::from_secs(5), reloads.notified())
        .await
        .unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn a_hangup_asks_for_a_reload() {
    let dir = tempfile::tempdir().unwrap();
    let reloads = Arc::new(Notify::new());
    // Listening, the process outlives the signal.
    let hour = Duration::from_secs(3600);
    watch(Paths::new(dir.path()), Arc::clone(&reloads), hour).unwrap();
    let me = std::process::id().to_string();
    let sent = std::process::Command::new("kill")
        .args(["-HUP", &me])
        .status();
    assert!(sent.unwrap().success());
    tokio::time::timeout(Duration::from_secs(5), reloads.notified())
        .await
        .unwrap();
}

/// Runs [`main`] as `root` or not, with its files in `paths`: its exit
/// code, stdout and stderr.
async fn main_of(args: &[&str], root: bool, paths: Result<Paths, String>) -> (u8, String, String) {
    let mut all = vec![OsString::from("mesher-tunnel")];
    all.extend(args.iter().map(OsString::from));
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = main(all, (root, None), paths, &mut out, &mut err).await;
    let text = |bytes| String::from_utf8(bytes).unwrap();
    (code, text(out), text(err))
}

#[tokio::test]
async fn main_says_what_happened_and_exits_with_its_code() {
    let dir = tempfile::tempdir().unwrap();
    let paths = || Ok(Paths::new(dir.path()));
    let (code, out, _) = main_of(&["--help"], false, paths()).await;
    assert_eq!((code, out.contains("enroll")), (0, true));
    let (code, _, err) = main_of(&["connectors", "add", "git"], false, paths()).await;
    assert_eq!((code, err.contains("--cli")), (2, true), "{err}");
    let (code, _, err) = main_of(&["status"], true, paths()).await;
    assert_eq!((code, err.contains(ALLOW_ROOT_ENV)), (1, true), "{err}");
    let (code, out, _) = main_of(&["version"], true, paths()).await;
    assert_eq!((code, out.starts_with("mesher-tunnel ")), (0, true));
    let nowhere = Err("no configuration directory".to_owned());
    let (code, _, err) = main_of(&["status"], false, nowhere).await;
    assert_eq!(err, "mesher-tunnel: no configuration directory\n");
    assert_eq!(code, 1);
}

#[tokio::test]
async fn an_approved_enrolment_is_kept() {
    use axum::routing::post;
    let approved = serde_json::json!({
        "access_token": "mt_x", "token_type": "Bearer", "machine_id": "m1", "machine_name": "laptop",
    });
    let device = serde_json::json!({
        "device_code": "d", "user_code": "BBBB-CCCC", "verification_uri": "http://x/device",
        "expires_in": 600, "interval": 1,
    });
    let router = axum::Router::new()
        .route(
            "/oauth2/device_authorization",
            post(|| async move { axum::Json(device) }),
        )
        .route(
            "/oauth2/token",
            post(|| async move { axum::Json(approved) }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await });
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(dir.path());
    let fast = Pace {
        second: Duration::from_millis(1),
    };
    let enrolled = enroll_command(&paths, &server, None, &mut Vec::new(), fast).await;
    assert!(
        enrolled
            .unwrap()
            .stdout
            .starts_with("Enrolled as laptop with http://127.0.0.1:")
    );
    let kept = Credentials::load(&paths.credentials()).unwrap().unwrap();
    assert_eq!(kept.token, "mt_x");
}

#[test]
fn root_is_refused_unless_allowed() {
    assert!(check_user(true, None).unwrap_err().contains(ALLOW_ROOT_ENV));
    assert!(check_user(true, Some("yes")).is_err());
    assert_eq!(check_user(true, Some("1")), Ok(()));
    assert_eq!(check_user(false, None), Ok(()));
    // The tests do not run as root.
    let _ = is_root();
}

#[tokio::test]
async fn the_served_tunnel_reloads_from_the_files_and_logs() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(dir.path());
    let credentials = Credentials {
        server: "https://app.mesher.sh".into(),
        token: "mt_x".into(),
        machine_id: "m1".into(),
        machine_name: "laptop".into(),
    };
    let served = tunnel(
        &paths,
        credentials,
        &Config::default(),
        Arc::new(Notify::new()),
    );
    assert_eq!(served.welcome_timeout, WELCOME_TIMEOUT);
    assert_eq!(served.relist_after, RELIST_AFTER);
    ok(&paths, &["connectors", "add", "git", "--cli", "--", "git"]).await;
    assert_eq!((served.reload)().unwrap().len(), 1);
    (served.log)("logged to stderr");
}

#[tokio::test]
async fn a_reload_that_can_not_be_asked_for_says_why() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("file");
    std::fs::write(&file, "").unwrap();
    assert_ne!(fails(&Paths::new(&file), &["reload"]).await, "");
    let blocked = Paths::new(dir.path());
    std::fs::create_dir(blocked.reload_stamp()).unwrap();
    assert_ne!(fails(&blocked, &["reload"]).await, "");
}
