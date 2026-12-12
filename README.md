# mesher-tunnel

`mesher-tunnel` puts the MCP servers and command-line tools on your own
machine behind [mesher](https://github.com/agentrq/mesher). You enrol the
machine once, from a browser where you are signed in to mesher, and list the
connectors it serves. `mesher-tunnel serve` then keeps one outgoing WebSocket
open to the server, so nothing listens on your machine. mesher shows each
connector as `<machine>-<name>`, `laptop-files` for example, to the profiles
you shared the machine with, and the calls their agents make run here, as you.

Each connector is one of three kinds:

- **`--mcp`**: a local MCP server spoken to over stdio. Its tools are offered
  as they are.
- **`--url`**: an MCP server already running, spoken to over HTTP
  (Streamable HTTP) at its URL, such as a local mesher's `/mcp`. Its tools
  are offered as they are, and nothing is run.
- **`--cli`**: a program, offered as one tool, `run`. A call gives its
  arguments and, optionally, its stdin; there is no shell.

## Install

Linux and macOS:

```sh
curl -fsSL https://raw.githubusercontent.com/agentrq/mesher-tunnel/main/setup/install.sh | sh
```

Windows, from a regular (not elevated) PowerShell window:

```powershell
irm https://raw.githubusercontent.com/agentrq/mesher-tunnel/main/setup/install.ps1 | iex
```

Both download the release for your machine from
[GitHub Releases](https://github.com/agentrq/mesher-tunnel/releases). They
refuse to install anything that does not match the release's
`checksums.txt`, and run again to update. The binary goes to `~/.local/bin`,
or `%LOCALAPPDATA%\Programs\mesher-tunnel` on Windows. Neither script needs
root, enrols the machine or starts anything.

You can set these before running a script:

- `MESHER_TUNNEL_VERSION` (for example `0.1.0`) installs that release
  instead of the latest.
- `MESHER_TUNNEL_INSTALL_DIR` installs somewhere else.

To build from source instead, run `cargo install --git https://github.com/agentrq/mesher-tunnel`.

## Walkthrough

**1. Enrol the machine.**

```sh
mesher-tunnel enroll --server https://app.mesher.sh
```

It prints a link and a code like `WDJB-MJHT`. Open the link in a browser
where you are signed in to mesher (`/device`; on another device, type the
code there). Check that the machine and the code are the ones on your
screen, pick the profiles that may use this machine's connectors, and
approve. The command waits for you, then saves the machine's token.

Without `--name`, mesher picks the machine's name from its host name. Use
`--name laptop` to choose it yourself: lowercase letters, digits and dashes,
at most 16 characters.

**2. Add connectors.**

The first example below serves a folder through the reference filesystem MCP
server. The second offers ffmpeg as a program. The third reaches an MCP
server that is already running on this machine:

```sh
mesher-tunnel connectors add files --mcp -- npx -y @modelcontextprotocol/server-filesystem ~/Documents
mesher-tunnel connectors add ffmpeg --cli --title FFmpeg --description "Convert audio and video" -- ffmpeg -hide_banner
mesher-tunnel connectors add mesher --url http://127.0.0.1:8080/mcp
```

For `--mcp` and `--cli`, everything after `--` is the command and its first
arguments. For `--cli`,
the arguments a call gives come after those. The other options are:

- `--env KEY=VALUE` sets a variable for the connector. You can repeat it.
- `--cwd <dir>` sets the directory it runs in.

`--url` takes neither, nor a command: it takes an `http` or `https` URL. A
server that is not up yet is asked again every 30 seconds while `serve`
runs, and its tools are advertised once it answers.
- `--title` and `--description` set what mesher shows.

Names are lowercase letters, digits and dashes, up to 31 characters.

To see or remove connectors, run `mesher-tunnel connectors list` and
`mesher-tunnel connectors remove ffmpeg`.

**3. Serve.**

```sh
mesher-tunnel serve
```

It connects and logs the profiles that can see the machine, then answers
calls until you stop it. When the connection drops it reconnects, waiting
from 1 s up to 60 s between attempts. Changing the connectors while `serve`
runs is picked up within seconds. You can also force a reload with
`mesher-tunnel reload`, or with `SIGHUP` on Unix.

**4. Use it from mesher.** In a profile you picked, the connectors appear as
`laptop-files` and `laptop-ffmpeg`. Their tools work like any other
connector's. A call to `laptop-ffmpeg`'s `run` with
`{"args": ["-i", "in.mov", "out.mp4"]}` runs
`ffmpeg -hide_banner -i in.mov out.mp4` on this machine. It returns
`{exitCode, stdout, stderr}`.

These commands help along the way:

| Command | What it does |
|---|---|
| `mesher-tunnel status` | Shows the enrolment and the connectors. Add `--json` for JSON. |
| `mesher-tunnel logout` | Forgets the token. Also remove the machine in mesher, which revokes the token on the server. |
| `mesher-tunnel version` | Prints the version. |

### Example: your local mesher, used from a remote one

A `mesher serve` on your laptop can be one connector of a remote mesher. Its
connectors, profiles and sign-ins stay on the laptop. The remote mesher's
agents reach all of them through one tool, and the calls run on the laptop.

The tunnel reaches the local mesher at its URL, so nothing else is needed:

```sh
mesher serve      # on the laptop: MCP at http://127.0.0.1:8080/mcp, no auth on loopback
mesher-tunnel enroll --server https://mesher.example.com --name laptop
mesher-tunnel connectors add mesher --url http://127.0.0.1:8080/mcp --title "Laptop mesher"
mesher-tunnel serve
```

The two can start in either order: if the local mesher is not up yet,
the tunnel lists its tools once it is.

The remote mesher shows `laptop-mesher` with one tool, `callTool`: the local
mesher's own entry point. Its `command` is a command for the local mesher,
and its `body` is the body for that command:

```callTool
laptop-mesher.tools callTool -b '{"command": "connectors"}'
laptop-mesher.tools callTool -b '{"command": "hash.tools hash", "body": {"input": "hello", "algorithm": "sha256"}}'
```

Every profile you approved the machine for can then use everything the
local mesher can, with the laptop's sign-ins. Pick those profiles with
that in mind.

While the local mesher is down, the machine stays online and a call comes
back at once as a tool error saying the server can't be reached. Once
`mesher serve` is back, calls work again without restarting the tunnel.

### Files

`mesher-tunnel` keeps two files: `config.toml`, which lists the connectors
and which you may edit by hand, and `credentials.json`, which holds the
machine's token, mode 0600. They live in:

| System | Directory |
|---|---|
| Linux | `~/.config/mesher-tunnel` |
| macOS | `~/Library/Application Support/mesher-tunnel` |
| Windows | `%APPDATA%\mesher-tunnel` |

Set `MESHER_TUNNEL_HOME` to use another directory.

```toml
[[connector]]
name = "files"
kind = "mcp"
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "/home/me/Documents"]

[[connector]]
name = "ffmpeg"
kind = "cli"
command = "ffmpeg"
args = ["-hide_banner"]
title = "FFmpeg"

[[connector]]
name = "mesher"
kind = "mcp"
url = "http://127.0.0.1:8080/mcp"
```

### Behind a proxy

`mesher-tunnel` reads the usual proxy variables: `HTTPS_PROXY` for an
`https://` server, `HTTP_PROXY` for an `http://` one, `ALL_PROXY` for
either, and `NO_PROXY` for the hosts reached directly. Lowercase names
work too. `enroll`, `serve` and `--url` connectors all follow them.

```sh
HTTPS_PROXY=http://proxy.corp:3128 mesher-tunnel serve
```

`serve` opens its WebSocket through the proxy with `CONNECT`, so TLS stays
end to end with the server and the proxy sees only the server's name. Only
`http://` proxies are supported. A proxy that asks for credentials takes
them from its URL (`http://user:password@proxy.corp:3128`). A `--url`
connector on loopback (`127.0.0.1`, `::1`, `localhost`) is always reached
directly.

## Running it as a service

`serve` exits with code 3 when the machine was removed or its token
revoked, 4 when another `mesher-tunnel` took over as this machine, and 5
when the server needs a newer `mesher-tunnel`. A service should not restart
it after any of these, because a restart cannot fix them. On any other error
it exits with 1.

### Linux: a systemd user unit

Save this as `~/.config/systemd/user/mesher-tunnel.service`:

```ini
[Unit]
Description=mesher-tunnel
After=network-online.target

[Service]
ExecStart=%h/.local/bin/mesher-tunnel serve
Restart=on-failure
RestartSec=10
RestartPreventExitStatus=3 4 5

[Install]
WantedBy=default.target
```

Then start it:

```sh
systemctl --user daemon-reload
systemctl --user enable --now mesher-tunnel
loginctl enable-linger "$USER"     # keep it running while you are logged out
journalctl --user -u mesher-tunnel -f
```

Connectors started by a service see the service's environment, not your
shell's. Set `PATH`, for `npx` say, with `Environment=PATH=...` or with
`--env` on the connector. A proxy goes there too:
`Environment=HTTPS_PROXY=http://proxy.corp:3128`.

### macOS: a launchd agent

Save this as `~/Library/LaunchAgents/sh.mesher.tunnel.plist`, with your user
name in the paths:

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>sh.mesher.tunnel</string>
  <key>ProgramArguments</key>
  <array>
    <string>/Users/you/.local/bin/mesher-tunnel</string>
    <string>serve</string>
  </array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>PATH</key><string>/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin</string>
  </dict>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>
  <key>ThrottleInterval</key><integer>10</integer>
  <key>StandardErrorPath</key><string>/Users/you/Library/Logs/mesher-tunnel.log</string>
</dict>
</plist>
```

Then load it:

```sh
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/sh.mesher.tunnel.plist
```

launchd cannot skip particular exit codes. If the log says the machine was
removed or replaced, stop the agent with
`launchctl bootout gui/$(id -u)/sh.mesher.tunnel`.

### Windows: a scheduled task

This registers a task that starts at logon, without a console window:

```powershell
$exe = Join-Path $env:LOCALAPPDATA 'Programs\mesher-tunnel\mesher-tunnel.exe'
$action = New-ScheduledTaskAction -Execute 'conhost.exe' -Argument "--headless `"$exe`" serve"
$trigger = New-ScheduledTaskTrigger -AtLogOn -User $env:USERNAME
$settings = New-ScheduledTaskSettingsSet -RestartCount 999 -RestartInterval (New-TimeSpan -Minutes 1) -ExecutionTimeLimit 0
Register-ScheduledTask -TaskName 'mesher-tunnel' -Action $action -Trigger $trigger -Settings $settings
Start-ScheduledTask -TaskName 'mesher-tunnel'
```

To stop it, run `Unregister-ScheduledTask mesher-tunnel`.

## Security

- **What you list is what can run.** The server can call only the connectors
  in `config.toml` and the tools they advertised. Anyone who can use a
  profile you shared the machine with can run them, as the user who runs
  `mesher-tunnel`, with that user's files and network. Share a machine only
  with profiles you trust that far, and prefer narrow connectors. A
  filesystem server limited to one folder is narrow; a `--cli` connector for
  `sh` is not.
- **No shell.** A `--cli` connector runs its program directly. `;`, `|` and
  `$(...)` in a call's arguments reach it as plain text. The program still
  decides what its arguments mean: `find -exec` or `git -c` can run other
  commands.
- **Bounded calls.** Each call has the server's time limit. A call that runs
  past it, or that the caller cancels, is killed. Output is cut at 1 MiB per
  stream.
- **Not root.** `mesher-tunnel` refuses to run as root unless
  `MESHER_TUNNEL_ALLOW_ROOT=1` is set. The installers refuse to run as root,
  or as Administrator on Windows.
- **The token** in `credentials.json` is the machine's only credential.
  Anyone who holds it can serve as this machine, so it is written
  owner-only. It does not expire: removing the machine in mesher revokes it,
  and `serve` then stops with exit code 3.
- **Outgoing only.** `serve` makes one outgoing TLS WebSocket to the server
  you enrolled with, through the proxy the environment names if any, and
  opens no port. Plain `http://` servers are accepted,
  for local development only.
- **Verified installs.** The installers check every download against the
  release's SHA-256 checksums, and there is no option to skip the check.

The protocol, from enrolment to close codes, is in
[PROTOCOL.md](PROTOCOL.md).

## Development

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

Pushing a tag `v<version>` that matches `Cargo.toml` builds all six targets
and publishes the release with its `checksums.txt`. The six targets are Linux
musl, macOS and Windows, each on x86_64 and aarch64.

## License

Apache-2.0. See [LICENSE](LICENSE).
