// SPDX-License-Identifier: Apache-2.0

//! The `mesher-tunnel` command.

use std::process::ExitCode;

use mesher_tunnel::commands::{self, ALLOW_ROOT_ENV, Command};
use mesher_tunnel::config::Paths;

#[tokio::main]
async fn main() -> ExitCode {
    mesher_tunnel::install_tls();
    let cli = match commands::parse(std::env::args_os()) {
        Ok(cli) => cli,
        Err(error) => {
            let _ = error.print();
            return ExitCode::from(u8::try_from(error.exit_code()).unwrap_or(2));
        }
    };
    if !matches!(cli.command, Command::Version) {
        let allow = std::env::var(ALLOW_ROOT_ENV).ok();
        if let Err(error) = commands::check_user(commands::is_root(), allow.as_deref()) {
            eprintln!("mesher-tunnel: {error}");
            return ExitCode::from(1);
        }
    }
    let paths = match Paths::from_env() {
        Ok(paths) => paths,
        Err(error) => {
            eprintln!("mesher-tunnel: {error}");
            return ExitCode::from(1);
        }
    };
    match commands::run(cli, &paths, &mut std::io::stderr()).await {
        Ok(outcome) => {
            print!("{}", outcome.stdout);
            ExitCode::from(u8::try_from(outcome.code).unwrap_or(1))
        }
        Err(error) => {
            eprintln!("mesher-tunnel: {error}");
            ExitCode::from(1)
        }
    }
}
