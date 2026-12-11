// SPDX-License-Identifier: Apache-2.0

//! The `mesher-tunnel` binary, run as a person would.

use std::process::{Command, Output};

fn mesher_tunnel(home: &std::path::Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_mesher-tunnel"))
        .args(args)
        .env("MESHER_TUNNEL_HOME", home)
        .env("MESHER_TUNNEL_ALLOW_ROOT", "1")
        .output()
        .unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn it_prints_its_version_and_keeps_its_files_where_told() {
    let home = tempfile::tempdir().unwrap();
    let version = mesher_tunnel(home.path(), &["version"]);
    assert!(version.status.success());
    assert_eq!(
        stdout(&version),
        format!("mesher-tunnel {}\n", env!("CARGO_PKG_VERSION"))
    );
    let added = mesher_tunnel(
        home.path(),
        &["connectors", "add", "git", "--cli", "--", "git"],
    );
    assert!(added.status.success(), "{}", stderr(&added));
    assert!(home.path().join("config.toml").exists());
    let status = mesher_tunnel(home.path(), &["status"]);
    assert!(stdout(&status).contains("Not enrolled"));
}

#[test]
fn mistakes_exit_non_zero_and_say_why() {
    let home = tempfile::tempdir().unwrap();
    let usage = mesher_tunnel(home.path(), &["connectors", "add", "git"]);
    assert_eq!(usage.status.code(), Some(2));
    let serve = mesher_tunnel(home.path(), &["serve"]);
    assert_eq!(serve.status.code(), Some(1));
    assert!(
        stderr(&serve).contains("mesher-tunnel: not enrolled"),
        "{}",
        stderr(&serve)
    );
    let help = mesher_tunnel(home.path(), &["--help"]);
    assert_eq!(help.status.code(), Some(0));
    assert!(stdout(&help).contains("enroll"));
}
