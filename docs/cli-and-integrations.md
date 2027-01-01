# CLI and Integrations

The `barehand.exe` binary is a Windows GUI-subsystem executable. It attaches to the parent console only
when a console mode is requested. The complete help text and locally resolved model list come from one
entry: `barehand -h` (or `--help`).

## Command summary

```text
barehand
barehand -d <TRANSCRIPT> [-i <ID>] [-m <CONNECTION>/<MODEL>] [-e <LEVEL>]  (also --delegate)
barehand --acp [-m <CONNECTION>/<MODEL>] [-e <LEVEL>]              (also -a)
barehand -u <SERVER> [TOOL] [JSON] [-t <SECONDS>]                  (also --use)
barehand -h                                                        (also --help)
```

Rules enforced by the parser (`crates/barehand-app/src/cli.rs`):

- No arguments opens the desktop window. `-m` and `-e` apply only to `-d` and `--acp`.
- `-d` requires a non-empty transcript path; passing `-d` alone is a usage error. `--acp` accepts only
  `-m` and `-e`. `-u` must be the first argument and does not accept its own `-h` — run `barehand -h`.
- `--model` must be `<CONNECTION>/<MODEL>` (for example `my-server/local-model` or `chatgpt/<model-id>`). Use
  `barehand -h` to print the connections and models Barehand currently resolves, including saved and
  fetched catalogues, excluding models with **Delegate Allowed** turned off. A connected provider with no local catalogue is listed separately with a hint to pass an explicit model ID.
  Local servers are not preconfigured. Add a **Custom API** connection with its own ID and base URL.
  Leave the key blank for an unauthenticated server. To read a key from the environment, set
  `api_key_env` on that connection; custom URLs do not inherit a global API key.

## Headless delegate: `barehand -d`

### Delegate attribution and model policy

Pass `-i <SESSION-ID>` (or `--id`) to show the delegate under its parent in Activity. Use a session ID,
not a path. This does not make an arbitrary transcript a managed session or change transcript ownership.

**Delegate Allowed** defaults to on. Turn it off in the model editor to omit that model from `barehand -h`.
If `-d` selects it explicitly or as the default, Barehand reports a configuration error (exit `4`). The
model remains available for interactive use.

`barehand -d <TRANSCRIPT>` runs **one headless turn** with the same agent runtime as the GUI, but without
a window or a session in the menu. It is intended for orchestrators (including another Barehand conversation).

In builds with the optional `fiatlux` feature, `barehand -d task.json -m fiatlux/default` is an **experimental loader**, not a working inference backend. It scans the configured Model path, uses the same default as Settings → Fiatlux, and opens the selected GGUF (including all shards). No other local model ID or file path is accepted. Missing or invalid models fail with exit `4`; successful loading currently stops with exit `5` because generation is not implemented. The transcript is unchanged and no request is forwarded to a network service. The normal build does not include Fiatlux.

### Try a task

Configure a default model in the desktop app first. Run this example from a trusted project with `barehand.exe` on `PATH`. It writes a new task into a unique directory, leaving the shell's working folder unchanged. Use a separate directory per concurrent task: transcripts in one directory share a journal and run state.

```powershell
$dir = New-Item -ItemType Directory -Path (Join-Path $env:TEMP ('barehand-' + [guid]::NewGuid()))
$task = Join-Path $dir.FullName 'task.json'
$message = @{ type = 'message'; role = 'user'; content = 'Summarize the README. Do not change files.' }
[IO.File]::WriteAllText($task, (@{ items = @($message) } | ConvertTo-Json -Depth 5))
barehand.exe -d $task | Out-Null
if ($LASTEXITCODE -ne 0) { throw "Barehand exited with $LASTEXITCODE" }
Get-Content -Raw -Encoding UTF8 $task
```

The instruction not to change files is a request to the model, not an access restriction.

### What it does

1. Takes a headless instance lease (default cap **8**, clamped to `1..=256`; adjust with `"headless_max_instances"`
   in `config.json` or **Settings → Headless maximum instances**). If the cap is reached, the process exits with code `6` **before touching your transcript**.
2. Resolves the transcript path, verifies it is a regular writable file and parses as JSON without a UTF-8 BOM.
3. Resolves the model from `-m`, then `config.json`'s `default_model`, then the first available connected model; effort comes from `-e`, connection default, or global default.
4. Runs in the **current working directory** (the shell starts in `cwd` of the caller's process). A `<context>` block (environment, transcript-adjacent journal path, `AGENTS.md` presence for a containing configured project, date) is added to the first user message if it does not already have one.
5. Writes progress/activity to the Barehand lease registry (`delegate.instances.json` under the data root, reflected in the GUI's Activity view) and streams results into the transcript and `log/journal.jsonl` **beside the transcript**. Stdout stays **empty** on success; the final model reply is in the transcript (and journal).
6. Loads global `hooks` and `shell_environment_policy` from `config.json` (see [Data, backup and security](data-and-security.md)).

For a fresh transcript with one user task, Barehand records the task before adding its environment context to the model input. The journal entry and file checkpoint share a timestamp for rewind. Resuming the same transcript does not add a second copy of the task.

### Exit codes

| Code | Constant | Meaning |
|---|---|---|
| `0` | `EXIT_OK` | Turn completed normally (`TurnStatus::Replied`), or `-h` help printed. |
| `2` | `EXIT_USAGE` | Invalid command-line arguments (bad flags, missing `-d` transcript, malformed `-m` reference). (`-u` also uses `2` for bad arguments or an unknown server.) |
| `3` | `EXIT_TRANSCRIPT` | Transcript is missing, not a regular file, unreadable/unwritable, malformed JSON or starts with a UTF-8 BOM. |
| `4` | `EXIT_CONFIG` | Configuration, credentials, model resolution, sign-in refresh or PowerShell discovery failed (also returned if `-h` cannot write stdout). |
| `5` | `EXIT_RUN` | Provider, transport, turn error, context-full or refusal ended the run. Diagnostic line on stderr. |
| `6` | `EXIT_LIMIT` | Headless instance cap reached or lease registry could not be updated. Transcript untouched. |
| `130` | `EXIT_INTERRUPTED` | Run interrupted by a person (console Ctrl+C / cancel handler). Exit code `1` is deliberately unused by `-d`. |

When `-d`, `-u` or `-a` fails and exits non-zero, Barehand still keeps its full diagnostic on **stderr** and also writes
one short flattened plain-text line to **stdout** immediately before reporting the exit code, so callers that only read
stdout (or discard stderr) get a brief reason. Success (`0`) never writes that failure line: `-d` keeps stdout empty on
success and `-a` never writes non-protocol bytes to stdout while serving JSON-RPC.

### Transcript format and live external edits

A transcript is UTF-8 JSON **without a BOM**, either an object containing an `items` array or a bare array of items.
Barehand writes it indented with **one tab** per level, preserving unknown top-level keys and unknown
fields on items.

For example, a transcript can contain a user message followed by a shell call and its result:

```json
[
  {"type":"message","role":"user","content":[{"type":"input_text","text":"Which branch is active?"}]},
  {"type":"function_call","call_id":"b1","name":"shell","arguments":"{\"command\":\"git branch --show-current\",\"description\":\"Check the current branch\"}"},
  {"type":"function_call_output","call_id":"b1","output":"main"}
]
```

- Calls and outputs pair by `call_id`, not by position. On the wire, Barehand's provider adapter maps them to short request-local IDs (`c1`, `c2`, …) without rewriting your transcript IDs.
- There is **no legacy-schema normalization** on load. Write the shape above.

**Live orchestrator edits:** The transcript remains editable during a turn. The adjacent journal, by contrast, permits one active writer. If another turn holds it, let that turn finish or use a different task directory.
Barehand's own writes are atomic temp-file-plus-rename (same directory, `sync_all` before rename).
Before building the next model request, the runtime compares the file's bytes with what it last wrote;
if an orchestrator rewrote the file, Barehand adopts the edit (journaling an `Edit` event with item/token
deltas). A partial or malformed edit is reported and the last good context is kept — write edits atomically
(write a temp file, then `Move-Item -Force` / rename over it) to avoid mid-write reads.

### System prompt and model context

Unlike arbitrary transcript prompts, the first system entry is derived state: at turn start and before
each model step Barehand rewrites the first system message with the canonical prompt for the current model
(context size, transcript path, modality tier), removes any extra system entries after the first, and
inserts one at the beginning if missing. The first existing system message keeps its position. Write your task in a **user** message.
If the model still overflows its context window, older tool calls in the transcript are summarized on a
trial copy first; if an external edit lands while that trial is prepared, the external edit wins.

## ACP agent: `barehand --acp`

`barehand --acp` (or `-a`) serves **Agent Client Protocol** version `1` as newline-delimited JSON-RPC 2.0
over stdin/stdout. While serving, stdout carries **only** protocol frames; diagnostics go to stderr. Only if startup or
the server loop fails before returning a non-zero exit code does it write one short plain error line to stdout as well.
Configure your
editor's ACP command to point to `barehand.exe` with argument `--acp` (optionally `-m connection/model` and `-e effort`).

Credentials come from Barehand's own `config.json` and Windows Credential Manager (`authenticate` is
accepted as a no-op); `session/new` creates real sessions in Barehand's store, so ACP conversations appear in the Barehand GUI too.

Supported client → agent methods:

| Method | Notes |
|---|---|
| `initialize` | Protocol version `1`, `loadSession: true`, image & embedded-context prompt capabilities (`audio: false`), session `list`/`resume`/`close` capabilities, streamable HTTP MCP (SSE off). |
| `authenticate` | Returns `{}`. |
| `session/new` | Creates a session with `cwd` (honours optional `model`/`effort` parameters). `mcpServers` passed in the request are probed for tools, which are added to that session as `mcp_<server>_<tool>` (each call reopens the server; a failing server is reported on stderr and skipped). Returns `modes` (`agent` only) and `configOptions` (`model`, `effort`). |
| `session/prompt` | Accepts text, embedded text resources, resource links and base64 image blocks (`mimeType`); images are saved under the session's `images/` folder and sent as data URLs. Uses the session's saved model/effort and saved connection snapshot (re-snapshotted on model switch, like the GUI). Returns a stop reason. |
| `session/cancel` | Notification; cancels the running turn (`stopReason: "cancelled"`). |
| `session/list` | Newest first, requires absolute `cwd`, 50 per page with opaque `nextCursor`. |
| `session/resume` / `session/load` | Reopens a session (checking `cwd` matches) and restores its saved model and effort. MCP servers are restored from `params.mcpServers` when supplied, otherwise reused from the live session in this process. `load` also replays user text and image chunks (`image` blocks with `mimeType`/`data`) and assistant messages. |
| `session/close` | Cancels the active turn for that session, then forgets its in-memory handle. The session stays on disk. |
| `session/set_title` | Stores a trimmed whitespace-collapsed title (max 120 chars), disables auto-title, returns `session_info_update` if active. |
| `session/delete` | Moves the session to Barehand's Trash (recoverable in the GUI). Unknown session IDs succeed silently. |
| `session/set_mode` | Accepts only `agent`. |
| `session/set_config_option` | `model` (`<connection>/<model>`) switches model between turns with the GUI's rules (persists to `session.json` with a fresh connection snapshot, keeps a compatible effort or fits it to the new model's offered levels), and emits `config_option_update`. `effort` sets an offered level (`default` clears to the connection/model default); Responses models whose reasoning efforts include `persistent` also offer `persistent` (shown as `∞`; Chat/Anthropic models do not). |

Agent → client traffic:

- `session/update` notifications: `agent_message_chunk`, `agent_thought_chunk` (reasoning / summaries), `tool_call` / `tool_call_update` (shell tool, `kind: "execute"`) and `usage_update`.
- `session/request_permission`: identifies the pending tool call by `toolCallId`. `allow_once` and `reject_once` apply only to that call, even if another call repeats its arguments. `allow_always` and `reject_always` apply to the rest of that turn. Cancellation, a missing selection or a disconnected client does not grant permission. In the desktop GUI, shell commands run directly — see [Data, backup and security](data-and-security.md).
- Optional client capabilities:
  - `fs.readTextFile` → adds a `read_file` tool over `fs/read_text_file` (60 s timeout).
  - `fs.writeTextFile` → adds a `write_file` tool over `fs/write_text_file` (60 s timeout).
  - `terminal` → adds a `terminal` tool over the client's `terminal/create`, `wait_for_exit`, `output` and `release`. Arguments run directly without an intervening shell. On cancellation or a failed wait, Barehand requests `kill` and `release` for a known terminal id, with a one-second response budget for each. Cleanup is best-effort if the client disconnects or never returns an id.
- Stop reasons: `end_turn`, `cancelled`, `refusal`, `max_tokens`, or JSON-RPC `-32603` with a sanitized error for provider/transport failures.

Limitations: one `agent` mode, `model`/`effort` config options only, and no audio prompt blocks.

## MCP helper: `barehand -u` and global MCP servers

MCP servers are configured **globally** in `config.json` (`mcp_servers` object) or in **Settings → Tools → MCP Servers**. Project files cannot add MCP servers.

Each entry has either `command` (+ `args`, optional `env` and `cwd`) for stdio servers or `url` (+ `headers`) for streamable-HTTP servers. In `env` and `headers`, `${NAME}` expands from the parent process environment. Both transports run with a request timeout (default **120 s**, `-t` accepts `1..=86400` seconds for the `-u` helper); HTTP MCP requests do not follow redirects.

CLI usage:

```powershell
# List tools, descriptions and JSON input schemas of a configured server
barehand -u files

# Call a tool with inline JSON
barehand -u files read_file '{"path":"README.md"}' -t 30

# Pipe JSON arguments from stdin (use `-` in place of JSON)
'{"path":"README.md"}' | barehand -u files read_file -

# Sign in to / sign out of a remote MCP server that requires OAuth
barehand -u docs bu-login
barehand -u docs bu-login '{"port":8484,"no_browser":false}'   # pin callback port and do not open a browser
barehand -u docs bu-logout
```

### Remote MCP OAuth sign-in and renewal

A streamable-HTTP MCP server that answers `401` with `WWW-Authenticate: Bearer resource_metadata=...` can be used without
any token header: the first call that gets that `401` opens your browser (and prints the sign-in link on **stderr**, so
a command run by the model still shows it) to complete OAuth Authorization Code + PKCE (S256) over a loopback callback.
Barehand follows RFC 9728 (protected-resource metadata), RFC 8414 / OIDC discovery, RFC 7591 dynamic client registration,
and RFC 7636 PKCE. Tokens are stored in `<Barehand home>\mcp-oauth.json` (e.g. `%USERPROFILE%\.barehand\mcp-oauth.json`) and
renewed automatically from the refresh token before expiry or after a `401` (concurrent renewals share one refresh via a
cross-process lock; a still-unexpired token is kept if a proactive refresh fails). Sign-in links and progress go to stderr.

- **Settings → Tools → MCP Servers** also offers **Sign in** / **Sign out** buttons on HTTP servers (and shows the live
  sign-in link while waiting). Removing a server from Settings forgets its saved OAuth tokens too.
- `bu-login` and `bu-logout` are built-in Barehand tools of `barehand -u`, handled locally (never sent to the MCP server,
  and shadowing any server tool with the same name). They are listed alongside the server's tools when `-u <server>` runs
  on an OAuth-eligible HTTP server.
  - `barehand -u <server> bu-login [JSON]` signs in on request (e.g. to switch accounts). `JSON` is an optional object with
    `"port"` (integer `0..=65535`, default `0` = pick any free port) and `"no_browser"` (boolean, default `false`; `true` only
    prints the link on stderr). Login waits 300 seconds for the browser by default (`-t` overrides it, same 1–86400 second range).
  - `barehand -u <server> bu-logout` forgets the saved login (takes no arguments; omit JSON or pass `{}`).
- Set `BAREHAND_MCP_AUTOLOGIN=0` to disable automatic browser sign-in on a `401` — calls then ask you to run `barehand -u <server> bu-login`.
- For a server that disallows dynamic client registration, add `"oauth": {"client_id": "...", "client_secret": "${SECRET}", "scope": "..."}`
  under its `mcp_servers` entry in `config.json`. OAuth URLs must be HTTPS except on `127.0.0.1` / `[::1]`, and no redirect
  responses are followed.
- A server with your own `Authorization` header configured never uses OAuth — your header wins. stdio MCP servers do not use OAuth.

- `barehand -u <server>` prints each tool's name, description and pretty-printed `inputSchema`, or `<server> offers no tools.`
- `barehand -u <server> <tool>` defaults arguments to `{}` when JSON is omitted.
- Exit codes for `-u`: `0` on success, `2` for argument/JSON/server errors (including `-h`), `1` when opening the client, listing tools or calling the tool fails. Failures write a short plain summary to stdout in addition to stderr.

**How MCP reaches models in normal conversations:**
The GUI and headless `-d` agent loop gives the model **only the `shell` tool** and does **not** put MCP
server names or schemas into the first-message `<context>` block. The model can discover configured
servers by running `barehand -u <server>` from its shell tool (or reading `config.json`), then call tools
through `barehand -u`. In **ACP** sessions, by contrast, `session/new`'s `mcpServers` are exposed
directly as `mcp_<server>_<tool>` tools alongside shell.
