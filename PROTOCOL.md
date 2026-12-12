# The mesher-tunnel protocol

How `mesher-tunnel` enrols with a mesher server and then carries tool calls
from the server to the machine it runs on. Protocol version **1**.

The server side lives in [agentrq/mesher](https://github.com/agentrq/mesher)
(`crates/domain/src/tunnel`). Both sides test against the example frames in
[`protocol/frames/`](protocol/frames), so a change to this file is a change to
those frames and to both test suites.

## 1. Enrolment: OAuth 2.0 Device Authorization Grant (RFC 8628)

The machine never sees a password and needs no browser: it shows a short
code, and the person approves it from any browser where they are signed in to
mesher.

1. **Device authorization request** ([RFC 8628 §3.1](https://www.rfc-editor.org/rfc/rfc8628#section-3.1)):

   ```http
   POST /oauth2/device_authorization
   Content-Type: application/x-www-form-urlencoded

   client_id=mesher-tunnel&scope=tunnel&machine_name=laptop&hostname=laptop.local&os=linux&arch=aarch64&version=0.1.0
   ```

   `client_id` is the fixed public client `mesher-tunnel`; `scope` is
   `tunnel`. `machine_name`, `hostname`, `os`, `arch` and `version` are
   extension parameters (§3.1 allows them): the approval page shows them so the
   person can tell which machine is asking. `machine_name` follows
   `^[a-z][a-z0-9-]{0,15}$`.

2. **Device authorization response** (§3.2):

   ```json
   {
     "device_code": "GmRhmhcxhwAzkoEqiMEg_DnyEysNkuNhszIySk9eS",
     "user_code": "WDJB-MJHT",
     "verification_uri": "https://app.mesher.sh/device",
     "verification_uri_complete": "https://app.mesher.sh/device?user_code=WDJB-MJHT",
     "expires_in": 600,
     "interval": 5
   }
   ```

   The user code is eight letters from `BCDFGHJKLMNPQRSTVWXZ` (no vowels, no
   look-alikes, §6.1), shown as `XXXX-XXXX`; the page accepts it in any case,
   with or without the dash.

3. **User interaction** (§3.3): the person opens `verification_uri` (or the
   complete URI), signs in, checks the machine and the code, picks the
   profiles that may use the machine's connectors, and approves or denies.

4. **Device access token request** (§3.4), every `interval` seconds:

   ```http
   POST /oauth2/token
   Content-Type: application/x-www-form-urlencoded

   grant_type=urn:ietf:params:oauth:grant-type:device_code&device_code=GmRhmhcxhwAzkoEqiMEg_DnyEysNkuNhszIySk9eS&client_id=mesher-tunnel
   ```

5. **Device access token response** (§3.5): until the person acts, a `400`
   with `{"error": "authorization_pending"}`; `slow_down` adds 5 seconds to the
   interval; `access_denied` and `expired_token` end the flow. On approval:

   ```json
   {
     "access_token": "mt_.....",
     "token_type": "Bearer",
     "scope": "tunnel",
     "machine_id": "0nS1kq3Fz9a",
     "machine_name": "laptop"
   }
   ```

   The access token is the **machine token**: opaque, without expiry, stored
   hashed by the server, and revoked by removing the machine. There is no
   refresh token. A device code is exchanged once.

## 2. The tunnel: one WebSocket

```http
GET /api/v1/tunnel
Upgrade: websocket
Authorization: Bearer mt_.....
```

Every frame is a WebSocket **text** message holding one JSON object with a
`type`. Unknown fields are ignored (a newer peer may send more); an unknown
`type` is ignored by the tunnel and answered with an error close by the
server. A frame is at most 16 MiB: a result
that would be larger is sent as an `error` instead.

The server answers a handshake without a valid machine token with HTTP
`401`; the tunnel treats that like close 4001.

### Tunnel → server

| `type` | When | Fields |
|---|---|---|
| `hello` | first frame, once | `protocol` (1), `version` (the tunnel's), `machine` `{hostname, os, arch}`, `connectors` |
| `advertise` | the local connectors changed: `config.toml` was edited, `mesher-tunnel reload` ran, or (Unix) `serve` got `SIGHUP` | `connectors` (replaces the whole list) |
| `result` | a call finished | `id`, then `result` (an MCP `CallToolResult`) **or** `error` `{message}` |

A **connector** is `{name, kind, title?, description?, tools}`:

- `name`: `^[a-z][a-z0-9-]{0,30}$`, unique on the machine. The server shows it
  as `<machine>-<name>` (e.g. `laptop-files`).
- `kind`: `mcp` (an MCP server: a local one over stdio, or one reached
  over HTTP at a URL) or `cli` (a local program).
- `tools`: MCP `Tool` objects as the local server listed them (`name`,
  `title`, `description`, `inputSchema`, `outputSchema`, `annotations`). A
  `cli` connector has one tool, `run`:
  `{"args": ["--version"], "stdin": "..."}` → a `CallToolResult` whose
  `structuredContent` is `{"exitCode": 0, "stdout": "...", "stderr": "..."}`,
  with the same JSON as its one text content, and `isError` set when
  `exitCode` is not 0. `exitCode` is -1 when a signal ended the program;
  `stdout` and `stderr` are cut at 1 MiB each, with a note saying so.
- A connector whose tools could not be listed (its MCP server would not
  start) is advertised with no tools, and advertised again on the next
  reload.

### Server → tunnel

| `type` | When | Fields |
|---|---|---|
| `welcome` | `hello` accepted | `protocol`, `machine` `{id, name}`, `profiles` (names) |
| `call` | run a tool | `id` (unique per connection), `connector`, `tool` (the name as advertised), `arguments`, `timeoutMs` |
| `cancel` | the caller gave up | `id` |

The tunnel answers every `call` with exactly one `result`, also after a
`cancel` (an `error` with the message `cancelled` then, which the server may
drop). Calls run concurrently. The tunnel enforces `timeoutMs` itself too: a
call still running then is stopped (a `cli` program is killed) and answered
with an `error`. Calls still running when the connection drops are stopped.

### Liveness

The server sends a WebSocket ping every 20 seconds; the WebSocket layer
answers. A machine is **online** from `welcome` until its socket closes or
60 seconds pass with nothing from it (a pong or any frame); then it is
**offline**, and the calls still open on it fail with "the machine serving
`<connector>` is offline".

The tunnel reconnects with a backoff doubling from 1 second up to 60, less up
to a quarter at random, forever, except after the close codes below that a
new connection cannot fix. A connection that got as far as `welcome` starts
the backoff over.

### Close codes

| Code | Meaning | The tunnel |
|---|---|---|
| 4001 | the machine token is unknown or the machine was removed | stops, exit code 3; enrol again |
| 4002 | another connection with this token took over | stops, exit code 4 |
| 4003 | protocol version not supported | stops, exit code 5; update mesher-tunnel |
| 4004 | a frame was not valid | reconnects |
| 1001 | the server is going away | reconnects |
| 1013 | the server could not read or write the machine just now (try again later) | reconnects |

## 3. What the server may ask

Only what the machine's config lists: the connectors in `hello`/`advertise`
and, for each, its advertised tools. A `call` for anything else is answered
with an `error`. A `cli` connector runs its configured program with the
`args` the call gives, without a shell. Anyone who can sign in to the account
that enrolled the machine, in a profile the machine is shared with, can
therefore run those programs on it as the user who runs `mesher-tunnel`.
