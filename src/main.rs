// SPDX-License-Identifier: Apache-2.0

//! The `mesher-tunnel` command.

use std::process::ExitCode;

use mesher_tunnel::commands::{self, ALLOW_ROOT_ENV};
use mesher_tunnel::config::Paths;

#[tokio::main]
async fn main() -> ExitCode {
    mesher_tunnel::install_tls();
    let allow = std::env::var(ALLOW_ROOT_ENV).ok();
    let user = (commands::is_root(), allow.as_deref());
    let (mut out, mut err) = (std::io::stdout(), std::io::stderr());
    let args = std::env::args_os();
    ExitCode::from(commands::main(args, user, Paths::from_env(), &mut out, &mut err).await)
}
