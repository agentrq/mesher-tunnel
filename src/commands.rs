// SPDX-License-Identifier: Apache-2.0

//! The command line.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use clap::{Args, Parser, Subcommand};
use serde_json::json;
use tokio::sync::{Notify, RwLock};

use crate::config::{Config, ConnectorConfig, Credentials, Paths};
use crate::connectors::Connectors;
use crate::enroll::{Pace, enroll};
use crate::tunnel::{Backoff, RELIST_AFTER, Tunnel, WELCOME_TIMEOUT};
use crate::wire::{LocalKind, MachineInfo};

/// The variable that lets the tunnel run as root.
pub const ALLOW_ROOT_ENV: &str = "MESHER_TUNNEL_ALLOW_ROOT";

/// How often `serve` looks for a changed configuration.
const WATCH_EVERY: Duration = Duration::from_secs(2);

/// Connects the MCP servers and command-line tools on this machine to
/// mesher.
#[derive(Debug, Parser)]
#[command(name = "mesher-tunnel", version, about)]
pub struct Cli {
    /// What to do.
    #[command(subcommand)]
    pub command: Command,
}

/// A command.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Enrol this machine with a mesher server (you approve it in a browser).
    Enroll {
        /// The mesher server, like `https://app.mesher.sh`.
        #[arg(long)]
        server: String,
        /// The machine's name in mesher (default: from the host name).
        #[arg(long)]
        name: Option<String>,
    },
    /// Connect to mesher and serve the connectors until stopped.
    Serve,
    /// Show the enrolment and the connectors.
    Status {
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Add, list or remove the connectors this machine serves.
    #[command(subcommand)]
    Connectors(ConnectorsCommand),
    /// Make a running `serve` read the connectors again and advertise them.
    Reload,
    /// Forget this machine's token (remove the machine in mesher too).
    Logout,
    /// Print the version.
    Version,
}

/// A connectors command.
#[derive(Debug, Subcommand)]
pub enum ConnectorsCommand {
    /// Add a connector: a local MCP server (--mcp, or --url over HTTP) or a
    /// program (--cli).
    Add(AddArgs),
    /// List the connectors.
    List {
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Remove a connector.
    Remove {
        /// Its name.
        name: String,
    },
}

/// `connectors add`.
#[derive(Debug, Args)]
#[command(group = clap::ArgGroup::new("kind").required(true).args(["mcp", "cli", "url"]))]
pub struct AddArgs {
    /// Its name: lowercase letters, digits and dashes; mesher shows it as
    /// <machine>-<name>.
    pub name: String,
    /// A local MCP server, spoken to over stdio.
    #[arg(long)]
    pub mcp: bool,
    /// A program, offered as one tool, `run`, without a shell.
    #[arg(long)]
    pub cli: bool,
    /// An MCP server spoken to over HTTP at this URL, such as a local
    /// mesher's `/mcp` on 127.0.0.1:8080; nothing is run.
    #[arg(long, value_name = "URL")]
    pub url: Option<String>,
    /// A title for screens.
    #[arg(long)]
    pub title: Option<String>,
    /// What it is for.
    #[arg(long)]
    pub description: Option<String>,
    /// A variable to set for it, as KEY=VALUE (repeatable).
    #[arg(long = "env", value_name = "KEY=VALUE")]
    pub env: Vec<String>,
    /// The directory it runs in.
    #[arg(long)]
    pub cwd: Option<PathBuf>,
    /// The command and its arguments, after `--`; none with --url.
    #[arg(last = true, required_unless_present = "url", num_args = 1..)]
    pub command: Vec<String>,
}

/// What a command printed and how it ended.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    /// For stdout.
    pub stdout: String,
    /// The exit code.
    pub code: i32,
}

impl Outcome {
    fn ok(stdout: impl Into<String>) -> Self {
        Self {
            stdout: stdout.into(),
            code: 0,
        }
    }
}

/// Whether this process runs as root on a Unix.
#[must_use]
pub fn is_root() -> bool {
    #[cfg(unix)]
    {
        // SAFETY: geteuid has no preconditions and cannot fail.
        #[allow(unsafe_code)]
        let uid = unsafe { libc::geteuid() };
        uid == 0
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// Refuses root, unless [`ALLOW_ROOT_ENV`] is `1`.
///
/// # Errors
///
/// It is root.
pub fn check_user(root: bool, allow: Option<&str>) -> Result<(), String> {
    if root && allow != Some("1") {
        return Err(format!(
            "mesher-tunnel runs programs for mesher: run it as your own user, not root \
             (set {ALLOW_ROOT_ENV}=1 to run it as root anyway)"
        ));
    }
    Ok(())
}

/// The whole program: parses `args`, refuses `root` unless `allow` is
/// `1`, and runs the command with its files in `paths`; returns the exit
/// code.
pub async fn main(
    args: impl IntoIterator<Item = OsString>,
    (root, allow): (bool, Option<&str>),
    paths: Result<Paths, String>,
    out: &mut (impl Write + Send),
    err: &mut (impl Write + Send),
) -> u8 {
    let cli = match parse(args) {
        Ok(cli) => cli,
        Err(error) => {
            // --help and --version are "errors" for stdout. A closed
            // terminal leaves only the exit code to say what happened.
            let _ = if error.use_stderr() {
                write!(err, "{}", error.render())
            } else {
                write!(out, "{}", error.render())
            };
            return u8::try_from(error.exit_code()).unwrap_or(2);
        }
    };
    let checked = if matches!(cli.command, Command::Version) {
        Ok(())
    } else {
        check_user(root, allow)
    };
    let ran = match checked.and(paths) {
        Ok(paths) => run(cli, &paths, err).await,
        Err(error) => Err(error),
    };
    // Like the prompt, the output is best effort: the exit code says how
    // it ended.
    match ran {
        Ok(outcome) => {
            let _ = write!(out, "{}", outcome.stdout);
            u8::try_from(outcome.code).unwrap_or(1)
        }
        Err(error) => {
            let _ = writeln!(err, "mesher-tunnel: {error}");
            1
        }
    }
}

/// Runs the command `cli`, with its files in `paths`; what it says while
/// it runs goes to `err`.
///
/// # Errors
///
/// What went wrong, for stderr.
pub async fn run(
    cli: Cli,
    paths: &Paths,
    err: &mut (impl Write + Send),
) -> Result<Outcome, String> {
    match cli.command {
        Command::Version => Ok(Outcome::ok(format!("mesher-tunnel {}\n", crate::VERSION))),
        Command::Enroll { server, name } => {
            enroll_command(paths, &server, name.as_deref(), err, Pace::default()).await
        }
        Command::Serve => serve(paths, err).await,
        Command::Status { json } => status(paths, json),
        Command::Connectors(ConnectorsCommand::Add(add)) => add_connector(paths, add),
        Command::Connectors(ConnectorsCommand::List { json }) => list(paths, json),
        Command::Connectors(ConnectorsCommand::Remove { name }) => {
            let mut config = Config::load(&paths.config())?;
            config.remove(&name)?;
            config.save(&paths.config())?;
            Ok(Outcome::ok(format!("Removed {name}. {}\n", reload_hint())))
        }
        Command::Reload => {
            let stamp = format!("{:?}\n", SystemTime::now());
            std::fs::create_dir_all(&paths.dir).map_err(crate::message)?;
            std::fs::write(paths.reload_stamp(), stamp).map_err(crate::message)?;
            Ok(Outcome::ok(
                "A running `mesher-tunnel serve` reloads within seconds.\n",
            ))
        }
        Command::Logout => {
            let removed = Credentials::remove(&paths.credentials())?;
            Ok(Outcome::ok(if removed {
                "Logged out: this machine's token is forgotten. Remove the machine in mesher too.\n"
            } else {
                "Not enrolled.\n"
            }))
        }
    }
}

fn reload_hint() -> &'static str {
    "A running `mesher-tunnel serve` picks this up within seconds."
}

/// Parses `args` (the program name first).
///
/// # Errors
///
/// clap's error, which prints itself.
pub fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Cli, clap::Error> {
    Cli::try_parse_from(args)
}

async fn enroll_command(
    paths: &Paths,
    server: &str,
    name: Option<&str>,
    err: &mut (impl Write + Send),
    pace: Pace,
) -> Result<Outcome, String> {
    if let Some(enrolled) = Credentials::load(&paths.credentials())? {
        return Err(format!(
            "already enrolled as {} with {}: run `mesher-tunnel logout` first",
            enrolled.machine_name, enrolled.server
        ));
    }
    let credentials = enroll(server, name, &MachineInfo::current(), err, pace).await?;
    credentials.save(&paths.credentials())?;
    Ok(Outcome::ok(format!(
        "Enrolled as {} with {}.\nNext: add a connector with `mesher-tunnel connectors add`, \
         then run `mesher-tunnel serve`.\n",
        credentials.machine_name, credentials.server
    )))
}

fn add_connector(paths: &Paths, add: AddArgs) -> Result<Outcome, String> {
    let mut env = BTreeMap::new();
    for pair in &add.env {
        let Some((key, value)) = pair.split_once('=').filter(|(key, _)| !key.is_empty()) else {
            return Err(format!("--env {pair}: expected KEY=VALUE"));
        };
        env.insert(key.to_owned(), value.to_owned());
    }
    let mut command = add.command.into_iter();
    let program = command.next().unwrap_or_default();
    let connector = ConnectorConfig {
        name: add.name,
        kind: if add.cli {
            LocalKind::Cli
        } else {
            LocalKind::Mcp
        },
        command: program,
        url: add.url,
        args: command.collect(),
        title: add.title,
        description: add.description,
        env,
        cwd: add.cwd,
    };
    let mut config = Config::load(&paths.config())?;
    let name = connector.name.clone();
    config.add(connector)?;
    config.save(&paths.config())?;
    let shown = Credentials::load(&paths.credentials())?.map_or_else(
        || format!("<machine>-{name}"),
        |credentials| format!("{}-{name}", credentials.machine_name),
    );
    Ok(Outcome::ok(format!(
        "Added {name}: mesher shows it as {shown}. {}\n",
        reload_hint()
    )))
}

fn connector_json(connector: &ConnectorConfig) -> serde_json::Value {
    json!({
        "name": connector.name,
        "kind": connector.kind.as_str(),
        "command": connector.command,
        "url": connector.url,
        "args": connector.args,
        "title": connector.title,
        "description": connector.description,
        "env": connector.env.keys().collect::<Vec<_>>(),
        "cwd": connector.cwd,
    })
}

fn connector_line(connector: &ConnectorConfig) -> String {
    let mut line = format!(
        "{}\t{}\t{}",
        connector.name,
        connector.kind.as_str(),
        connector.url.as_deref().unwrap_or(&connector.command)
    );
    for arg in &connector.args {
        line.push(' ');
        line.push_str(arg);
    }
    line.push('\n');
    line
}

fn list(paths: &Paths, as_json: bool) -> Result<Outcome, String> {
    let config = Config::load(&paths.config())?;
    if as_json {
        let all: Vec<_> = config.connectors.iter().map(connector_json).collect();
        return Ok(Outcome::ok(format!("{}\n", json!({ "connectors": all }))));
    }
    if config.connectors.is_empty() {
        return Ok(Outcome::ok(
            "No connectors yet: add one with `mesher-tunnel connectors add`.\n",
        ));
    }
    Ok(Outcome::ok(
        config
            .connectors
            .iter()
            .map(connector_line)
            .collect::<String>(),
    ))
}

fn status(paths: &Paths, as_json: bool) -> Result<Outcome, String> {
    let credentials = Credentials::load(&paths.credentials())?;
    let config = Config::load(&paths.config())?;
    if as_json {
        let all: Vec<_> = config.connectors.iter().map(connector_json).collect();
        let machine = credentials
            .as_ref()
            .map(|c| json!({"id": c.machine_id, "name": c.machine_name}));
        let value = json!({
            "version": crate::VERSION,
            "directory": paths.dir,
            "enrolled": credentials.is_some(),
            "server": credentials.as_ref().map(|c| c.server.clone()),
            "machine": machine,
            "connectors": all,
        });
        return Ok(Outcome::ok(format!("{value}\n")));
    }
    let mut out = format!(
        "mesher-tunnel {}\nFiles: {}\n",
        crate::VERSION,
        paths.dir.display()
    );
    match &credentials {
        Some(c) => {
            // Writing to a String can't fail.
            let _ = writeln!(
                out,
                "Enrolled with {} as {} ({})",
                c.server, c.machine_name, c.machine_id
            );
        }
        None => out.push_str("Not enrolled: run `mesher-tunnel enroll --server <url>`\n"),
    }
    // Writing to a String can't fail.
    let _ = writeln!(out, "Connectors: {}", config.connectors.len());
    for connector in &config.connectors {
        out.push_str("  ");
        out.push_str(&connector_line(connector));
    }
    Ok(Outcome::ok(out))
}

/// The modification times of the files whose change means a reload.
fn stamps(paths: &Paths) -> [Option<SystemTime>; 2] {
    let modified = |path: PathBuf| std::fs::metadata(path).and_then(|m| m.modified()).ok();
    [modified(paths.config()), modified(paths.reload_stamp())]
}

/// Notifies `reloads` whenever the configuration or the reload stamp
/// changes, or (on Unix) on SIGHUP.
///
/// # Errors
///
/// SIGHUP can't be listened for.
// Only SIGHUP, on Unix, can fail to be listened for.
#[cfg_attr(not(unix), allow(clippy::unnecessary_wraps))]
fn watch(paths: Paths, reloads: Arc<Notify>, every: Duration) -> Result<(), String> {
    #[cfg(unix)]
    {
        use futures_util::StreamExt as _;
        use tokio::signal::unix::{SignalKind, signal};
        let mut hangups = signal(SignalKind::hangup()).map_err(crate::message)?;
        let hangups = futures_util::stream::poll_fn(move |cx| hangups.poll_recv(cx));
        let notify = Arc::clone(&reloads);
        tokio::spawn(hangups.for_each(move |()| {
            notify.notify_one();
            std::future::ready(())
        }));
    }
    watch_files(paths, reloads, every);
    Ok(())
}

/// Notifies `reloads` whenever the configuration or the reload stamp
/// changes, looking every `every`.
fn watch_files(paths: Paths, reloads: Arc<Notify>, every: Duration) {
    tokio::spawn(async move {
        let mut last = stamps(&paths);
        loop {
            tokio::time::sleep(every).await;
            let now = stamps(&paths);
            if now != last {
                last = now;
                reloads.notify_one();
            }
        }
    });
}

/// The tunnel of `credentials` serving `config`, reloaded from `paths`
/// when `reloads` is notified, and logging to stderr.
fn tunnel(
    paths: &Paths,
    credentials: Credentials,
    config: &Config,
    reloads: Arc<Notify>,
) -> Tunnel {
    let config_file = paths.config();
    Tunnel {
        credentials,
        info: MachineInfo::current(),
        connectors: Arc::new(RwLock::new(Arc::new(Connectors::new(config)))),
        reload: Box::new(move || Config::load(&config_file).map(|config| Connectors::new(&config))),
        reloads,
        backoff: Backoff::default(),
        welcome_timeout: WELCOME_TIMEOUT,
        relist_after: RELIST_AFTER,
        proxies: hyper_util::client::proxy::matcher::Matcher::from_env(),
        log: Box::new(|line| eprintln!("{line}")),
    }
}

async fn serve(paths: &Paths, err: &mut (impl Write + Send)) -> Result<Outcome, String> {
    let Some(credentials) = Credentials::load(&paths.credentials())? else {
        return Err("not enrolled: run `mesher-tunnel enroll --server <url>` first".into());
    };
    let config = Config::load(&paths.config())?;
    if config.connectors.is_empty() {
        // Advice only: serve goes on without it.
        let _ = writeln!(
            err,
            "warning: no connectors yet: add one with `mesher-tunnel connectors add`"
        );
    }
    let reloads = Arc::new(Notify::new());
    watch(paths.clone(), Arc::clone(&reloads), WATCH_EVERY)?;
    let stopped = tunnel(paths, credentials, &config, reloads).run().await;
    // The exit code says it too.
    let _ = writeln!(err, "mesher-tunnel: {stopped}");
    Ok(Outcome {
        stdout: String::new(),
        code: stopped.exit_code(),
    })
}

#[cfg(test)]
mod tests;
