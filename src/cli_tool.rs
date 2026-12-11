// SPDX-License-Identifier: Apache-2.0

//! A `cli` connector: one program, one tool, `run`, which runs it with
//! the call's arguments after its configured ones, without a shell.

use std::process::Stdio;

use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _};
use tokio::process::Command;

use crate::config::ConnectorConfig;

/// The tool's name.
pub const RUN: &str = "run";

/// The most bytes of stdout, and of stderr, a call returns.
pub const OUTPUT_MAX: usize = 1 << 20;

/// The `run` tool of `config`, as an MCP `Tool`.
#[must_use]
pub fn tool(config: &ConnectorConfig) -> Value {
    let title = config.title.as_deref().unwrap_or(&config.command);
    json!({
        "name": RUN,
        "title": format!("Run {title}"),
        "description": format!(
            "Runs {} with the given arguments, without a shell, and returns its exit code and output.",
            config.command
        ),
        "inputSchema": {
            "type": "object",
            "properties": {
                "args": {"type": "array", "items": {"type": "string"}},
                "stdin": {"type": "string"},
            },
            "additionalProperties": false,
        },
        "outputSchema": {
            "type": "object",
            "properties": {
                "exitCode": {"type": "integer"},
                "stdout": {"type": "string"},
                "stderr": {"type": "string"},
            },
            "required": ["exitCode", "stdout", "stderr"],
        },
    })
}

/// What a call gives: its arguments and its input.
fn input(arguments: &Value) -> Result<(Vec<String>, Option<String>), String> {
    let object = match arguments {
        Value::Null => return Ok((Vec::new(), None)),
        Value::Object(object) => object,
        _ => return Err("the arguments are not an object".into()),
    };
    if let Some(unknown) = object.keys().find(|key| *key != "args" && *key != "stdin") {
        return Err(format!(
            "unknown argument {unknown}: run takes args and stdin"
        ));
    }
    let args = match object.get("args") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(args)) => args
            .iter()
            .map(|arg| arg.as_str().map(str::to_owned))
            .collect::<Option<_>>()
            .ok_or("args must be strings")?,
        Some(_) => return Err("args must be a list of strings".into()),
    };
    let stdin = match object.get("stdin") {
        None | Some(Value::Null) => None,
        Some(Value::String(stdin)) => Some(stdin.clone()),
        Some(_) => return Err("stdin must be a string".into()),
    };
    Ok((args, stdin))
}

/// Reads all of `stream`, keeping the first [`OUTPUT_MAX`] bytes.
async fn capped(mut stream: impl AsyncRead + Unpin) -> String {
    let mut kept = Vec::new();
    let mut cut = false;
    let mut buffer = vec![0; 64 * 1024];
    loop {
        match stream.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let room = OUTPUT_MAX.saturating_sub(kept.len());
                kept.extend_from_slice(&buffer[..n.min(room)]);
                cut |= n > room;
            }
        }
    }
    let mut text = String::from_utf8_lossy(&kept).into_owned();
    if cut {
        text.push_str("\n[mesher-tunnel: output cut at 1 MiB]");
    }
    text
}

/// Runs `config`'s program with `arguments`, and returns its
/// `CallToolResult`. Dropping the future kills the program.
///
/// # Errors
///
/// The arguments are not `run`'s, or the program can't be started.
pub async fn run(config: &ConnectorConfig, arguments: &Value) -> Result<Value, String> {
    let (args, stdin) = input(arguments)?;
    let mut command = Command::new(&config.command);
    command
        .args(&config.args)
        .args(&args)
        .envs(&config.env)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(cwd) = &config.cwd {
        command.current_dir(cwd);
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("{} can't start: {error}", config.command))?;
    if let (Some(text), Some(mut pipe)) = (stdin, child.stdin.take()) {
        tokio::spawn(async move {
            // A program that stops reading early just loses the rest.
            let _ = pipe.write_all(text.as_bytes()).await;
        });
    }
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    let (stdout, stderr) = tokio::join!(
        async move {
            match stdout {
                Some(stdout) => capped(stdout).await,
                None => String::new(),
            }
        },
        async move {
            match stderr {
                Some(stderr) => capped(stderr).await,
                None => String::new(),
            }
        },
    );
    let status = child
        .wait()
        .await
        .map_err(|error| format!("{} did not finish: {error}", config.command))?;
    // A program killed by a signal has no exit code.
    let exit_code = status.code().unwrap_or(-1);
    let structured = json!({"exitCode": exit_code, "stdout": stdout, "stderr": stderr});
    Ok(json!({
        "content": [{"type": "text", "text": structured.to_string()}],
        "structuredContent": structured,
        "isError": exit_code != 0,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::tests::connector;
    use crate::wire::LocalKind;

    #[test]
    fn its_tool_takes_args_and_stdin() {
        let mut config = connector("ffmpeg", LocalKind::Cli, "ffmpeg");
        assert_eq!(tool(&config)["title"], "Run ffmpeg");
        config.title = Some("FFmpeg".into());
        let tool = tool(&config);
        assert_eq!(tool["name"], RUN);
        assert_eq!(tool["title"], "Run FFmpeg");
        assert_eq!(tool["inputSchema"]["additionalProperties"], false);
    }

    #[test]
    fn its_input_is_checked() {
        assert_eq!(input(&Value::Null), Ok((Vec::new(), None)));
        let given = json!({"args": ["-v"], "stdin": "x"});
        assert_eq!(input(&given), Ok((vec!["-v".into()], Some("x".into()))));
        assert_eq!(
            input(&json!({"args": null, "stdin": null})),
            Ok((Vec::new(), None))
        );
        for (bad, says) in [
            (json!([1]), "not an object"),
            (json!({"cmd": "rm"}), "unknown argument cmd"),
            (json!({"args": [1]}), "strings"),
            (json!({"args": "-v"}), "list of strings"),
            (json!({"stdin": 1}), "stdin must be"),
        ] {
            assert!(input(&bad).unwrap_err().contains(says), "{bad}");
        }
    }

    #[tokio::test]
    async fn output_past_the_cap_is_cut_and_says_so() {
        let big = vec![b'a'; OUTPUT_MAX + 10];
        let text = capped(&big[..]).await;
        assert!(text.ends_with("[mesher-tunnel: output cut at 1 MiB]"));
        assert_eq!(
            text.len(),
            OUTPUT_MAX + "\n[mesher-tunnel: output cut at 1 MiB]".len()
        );
        assert_eq!(capped(&b"hi"[..]).await, "hi");
    }

    #[tokio::test]
    async fn a_missing_program_does_not_start() {
        let config = connector("x", LocalKind::Cli, "/nonexistent/program");
        assert!(
            run(&config, &json!({}))
                .await
                .unwrap_err()
                .contains("can't start")
        );
        assert!(run(&config, &json!(1)).await.is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn it_runs_the_program_without_a_shell() {
        let mut config = connector("echo", LocalKind::Cli, "echo");
        config.args = vec!["fixed".into()];
        let result = run(&config, &json!({"args": ["$HOME", "a b"]}))
            .await
            .unwrap();
        let structured = &result["structuredContent"];
        assert_eq!(structured["stdout"], "fixed $HOME a b\n");
        assert_eq!(
            (&structured["exitCode"], &result["isError"]),
            (&json!(0), &json!(false))
        );
        let text: Value =
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(&text, structured);

        let mut cat = connector("cat", LocalKind::Cli, "cat");
        cat.cwd = Some(std::env::temp_dir());
        cat.env.insert("X".into(), "1".into());
        let result = run(&cat, &json!({"stdin": "piped"})).await.unwrap();
        assert_eq!(result["structuredContent"]["stdout"], "piped");

        let fails = connector("false", LocalKind::Cli, "false");
        let result = run(&fails, &Value::Null).await.unwrap();
        assert_eq!(
            (&result["structuredContent"]["exitCode"], &result["isError"]),
            (&json!(1), &json!(true))
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_program_killed_has_no_exit_code_and_a_dropped_call_kills_it() {
        let mut sleeper = connector("sleep", LocalKind::Cli, "sleep");
        sleeper.args = vec!["30".into()];
        let started = std::time::Instant::now();
        let call = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            run(&sleeper, &Value::Null),
        );
        assert!(call.await.is_err());
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        // A program that kills itself.
        let mut killed = connector("kill", LocalKind::Cli, "sh");
        killed.args = vec!["-c".into(), "kill -9 $$".into()];
        let result = run(&killed, &Value::Null).await.unwrap();
        assert_eq!(result["structuredContent"]["exitCode"], -1);
    }
}
