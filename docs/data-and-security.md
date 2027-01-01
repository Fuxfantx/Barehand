# Data, Backup and Security

Barehand stores its state locally and keeps API secrets in Windows Credential Manager. This document
describes where data lives, how to back up and restore it safely, and what Barehand does — and does not —
protect you from.

## Data home and layout

The data root is `%USERPROFILE%\.barehand` by default (falling back to `HOME`, then `.`), or the directory
named by the environment variable `BAREHAND_HOME` when set to a non-empty value.

Set `BAREHAND_HOME` **before** launching Barehand to use a different data folder. This does not isolate the Windows account, environment, filesystem or credentials:

```powershell
$env:BAREHAND_HOME = Join-Path $env:TEMP ('barehand-test-' + [guid]::NewGuid())
.\barehand.exe
```

Note: the GUI single-instance mutex (`Local\Barehand.Gui.SingleInstance.v1`) is **not** keyed by `BAREHAND_HOME`. If a Barehand window is already open in your login session, a second launch focuses that existing window rather than opening a second profile window. Close the first window first, or use a separate Windows session for a parallel profile.

Directory layout (paths relative to `<Barehand home>`):

| Path | Purpose |
|---|---|
| `config.json` | Preferences, model connections, shortcuts, MCP servers, hooks and shell environment policy. Provider keys use Credential Manager or environment variables. Literal MCP headers, custom fields and commands can still contain secrets. |
| `config.backup.json` | Last known-readable `config.json`, refreshed after a readable load and after successful saves. |
| `mcp-oauth.json` / `mcp-oauth.lock` | OAuth access/refresh tokens and dynamic client credentials for signed-in remote HTTP MCP servers, plus the cross-process renewal lock. Protected by your Windows user profile ACL, not Windows Credential Manager. Delete entries via `barehand -u <SERVER> bu-logout` or **Settings → Tools → MCP Servers → Sign out** to forget them. |
| `config.invalid-<timestamp>.json` | Unreadable `config.json` preserved at startup before recovery is attempted. |
| `ui.json` | Last open conversation, project UI state and display names keyed by folder path. Removing a project from the menu keeps its alias for history search. |
| `drafts.json` | Text and file descriptions keyed by conversation ID, absolute project path for a new project chat, or an empty key for a new loose chat. Fresh image pastes are memory-only. Images returned from the queue or a rewind can refer to a stored file by its session-local name, not embedded pixels. |
| `sessions\<id>\session.json` | Session metadata: title, model/effort, working folder, project label, timestamps and the connection snapshot (base URL, wire API, extra request fields — not secrets). |
| `sessions\<id>\transcript.json` | **The model's context**: a JSON array, or an object containing an `items` array, that the model and external editors can rewrite. |
| `sessions\<id>\log\journal.jsonl` | **The human-visible history**: append-only event log (`user`, `step`, `assistant`, `tool_call`, `tool_result`, `turn_end`, `Changes`, etc.). |
| `sessions\<id>\log\outputs\` | Captured shell outputs referenced by tool results. |
| `sessions\<id>\.state\` | Run counters and the Responses instruction layout (`meta.json`), `transcript.last_good.json` (restore point), `transcript.accepted.json` (recovery baseline) and, during a provisional edit, `transcript-edit.json` (input and results to preserve if the edit is rejected). |
| `sessions\<id>\images\`, `audio\` | Stored attachments by content-safe names. |
| `sessions\<id>\reply-thumbnails\` | Local images displayed inline in replies, re-encoded as single-frame PNG previews (up to 384 px on the long edge). No original file, metadata or animation is copied. Small images can retain all visible pixels. These previews are separate from user attachments and are not sent to the model. |
| `sessions\<id>\snapshots.json` | This session's list of before/end checkpoint commits (the commit objects themselves are in `snapshots\`). New interactive checkpoints include `user_time`, the journal message timestamp, because the first background checkpoint can finish after the user message. Older entries remain readable. |
| `conversations\<id>\` | Managed working folders for non-project conversations. Project conversations work directly inside your project folders instead. |
| `snapshots\<name>-<key>\` | Barehand's private Git checkpoint repository shared by all sessions with the same normalized working folder. |
| `trash\<id>\` | Conversations deleted from the menu (moved here intact, restorable in **Settings → Trash**). |
| `side-chat\` | Temporary transcripts and scratch folders. Each worker removes its own directory. After an interruption a startup worker removes recognized directories only when their owning process is known to have exited. |
| `commands\` | Your personal Markdown slash commands (`~/.barehand/commands`). |
| `themes\` | Imported theme files. |
| `logs\` | Application logs. |
| `delegate.instances.json` | Live registry of running `-d` delegate instances for the headless instance cap and Activity view. |

### The three session files — do not mix them up

- **`session.json` is the index.** Menubar listings read it.
- **`journal.jsonl` is the display history.** The GUI renders the journal; exports (Markdown / self-contained HTML) read it. It is opened once per turn **without write sharing** on Windows so a model shell command running inside the session cannot overwrite the open journal file.
- **`transcript.json` is model context.** It is meant to change (model compaction, model self-editing, orchestrator edits). Truncating or summarizing `transcript.json` does not erase `journal.jsonl` or the visible chat.
- **Persistent reasoning:** stateless Responses requests can retain server-issued time records and opaque encrypted reasoning items in `transcript.json`. Barehand replays those items only for the same service identifier, endpoint and model, in Persistent mode. Other connections still receive the ordinary conversation and tool history if you switch models. A configuration update is a request, not a saved extension of the deadline.

Session and transcript IDs are validated as safe Windows path components (no separators, reserved names, wildcards, trailing dots/spaces, or over-128-char names), preventing a crafted session ID from escaping `sessions\`.

### Project `AGENTS.md` and trusted folders

Barehand distinguishes a **configured project folder** from a loose working folder:

- If a conversation's working folder is equal to or inside a configured project, the first-message `<context>` block reports whether the **project root's `AGENTS.md`** is readable and nonempty, alongside the folder, available journal and Git paths, OS, architecture and date.
- `AGENTS.md` contents are **not** injected into the prompt; the model is expected to read it with its shell or tools if instructed.
- Global agent files, `CLAUDE.md` and Skills directories are not read. Project-level MCP configs are not read.

## Config recovery and restoring from Trash

- **Settings schema:** The desktop app fills in missing defaults and drops unrecognized settings on load. It writes the current schema back only if the file still matches what it read. The active keys are `menubar_limits`, `show_menubar_provider`, `window.menubar_width`, `window.menubar_visible`, `window.workbench_width`, `shortcuts.menubar`, `shortcuts.workbench` and `connections.<id>.supports_websockets`. Old spellings are not aliases. Use `off`, `first-message` or `per-message` for `auto_titles`, and `off`, `inject-only` or `on` for `progress_updates`; old booleans now take the default mode. Named profiles, custom request fields, MCP headers and environment maps are still user-defined. Back up hand-edited settings before switching versions.
- **Unreadable `config.json` at startup:** Barehand renames it to `config.invalid-<timestamp>.json`, restores `config.backup.json` if it parses, and otherwise starts with defaults while keeping the broken file for inspection. **Settings → About** reports what happened and offers a copyable plain-text diagnostic report.
- **Recovering a corrupt transcript:**
  1. Stop Barehand (or the `-d` process) so no writer is active.
     If a pending-edit record cannot be read, Barehand stops before accepting new input. Back up the entire session, including `.state\`, before repairing it. Do not replace a damaged recovery record with an empty array: it may contain unsent recovery data.
   2. Check `sessions\<id>\.state\transcript.last_good.json`. The turn runtime links this to the accepted baseline, not to an unconfirmed offline edit. Older checkpoints may still be hard links to the working transcript. Copy the file bytes somewhere safe before editing; do not edit the recovery files in place.
  3. Restore or fix `transcript.json` as **UTF-8 without a BOM**. In Windows PowerShell 5.1, `-Encoding utf8` adds a BOM. Write to a new file using `[IO.File]::WriteAllText($path, $text)`, validate its contents, then replace the original rather than editing the hard link in place.
- **Trash:** Deleting a session moves it to `trash\<id>`. An existing entry with the same ID is not overwritten. Removing a project from the menu does not delete the project folder. Permanent deletion in **Settings → Trash** requires the session ID and can remove a managed working folder if no other conversation uses it.

## Backing up and restoring your data

### Full backup (recommended)

1. **Exit Barehand completely.** If any turn, Side Chat or `-d` delegate is running, wait for it to finish or close it and confirm; also make sure no other Barehand processes are writing to the same `BAREHAND_HOME`.
2. Copy these items to your backup destination:
   - `%USERPROFILE%\.barehand\` (or your `BAREHAND_HOME` folder), **including** `config.json`, `sessions\`, `trash\`, `conversations\` (if you want non-project working files), `commands\` and `snapshots\` (if you want file-undo history to remain usable).
   - **Credentials separately:** copying this directory does not migrate Windows Credential Manager or environment variables. On a new machine, re-enter API keys or sign in again in **Settings → Models**. Treat the backup as sensitive even if it does not contain your provider key.

### Partial / portable backup

- **Just settings:** copy `config.json` (keep `config.backup.json` alongside or rename it to `config.json` on restore). Do not copy secrets into `config.json` expecting Barehand to read them from there unless the connection specifies an environment variable name.
- **Just conversations (not workspace files):** copy `sessions\` and `trash\`. Keep each session's folder ID unchanged. If `session.json` references a `cwd` that does not exist on the new machine, update the project path in Barehand or recreate the folder before running shell commands there.
- **Note on project folders:** Barehand never copies your project repositories into `<Barehand home>`. Back up your real project folders (and their `.git`) separately with your normal source-control or backup workflow.

### Restoring

1. Quit Barehand on the target machine.
2. Place `config.json`, `sessions\`, `trash\` (and optionally `conversations\`, `snapshots\`, `commands\`) under the target `BAREHAND_HOME`.
3. Launch Barehand and re-enter credentials in **Settings → Models** if Credential Manager is empty. Verify the model connection and working folder of one restored session before starting a turn.

## Security model and safety boundaries

Barehand is a developer agent harness. It deliberately keeps the model's toolset small (one PowerShell
shell tool), but **PowerShell is not a sandbox**. Understanding the boundaries below matters.

### Credentials and network

- **Credentials:** model credentials use Windows Credential Manager or a configured environment variable. A non-empty API-key environment variable takes precedence over the stored key. ChatGPT token rotation is serialized per profile within the running process. Remote MCP OAuth tokens live in `<Barehand home>\mcp-oauth.json` (protected by the Windows user profile ACL) and their refresh is serialized across processes by `mcp-oauth.lock`.
- **What can leave the computer:** the selected provider receives the model context and supported attachments. Tool output can include file contents or credentials. Configured MCP servers, Git remotes, sign-in services and browser tabs can also use the network. Treat transcripts, journals, exports, custom configuration and backups as sensitive. Inspect them before sharing.
- **Transport and certificates:** `barehand-http` uses Windows **WinHTTP** (the OS TLS stack and Windows certificate store, with system proxy settings). Barehand ships no OpenSSL/rustls TLS stack. Standard Windows CA trust applies — Barehand **never** asks you to install a root certificate to connect to model APIs, and you should not install any certificate to use Barehand itself.
- **Redirects are not followed:** Model calls, model-list fetches, OAuth sign-in/token exchanges and MCP HTTP requests do **not** follow HTTP redirects. A redirect is reported with a message asking you to configure the final API URL, preventing a compromised endpoint from redirecting your `Authorization` header to another host.
- **Links:** HTTP(S) links offer the Workbench or the default browser. Local file menus check a file header (up to 4 KiB) on a worker before offering a preview. File links and image references can access shared paths within the configured roots. Outside those roots, inline images in replies may automatically read an explicitly named absolute image on a local drive and cache its preview. This exception excludes network drives, UNC and device paths, alternate streams, parent traversal and redirected targets. It does not extend Workbench Markdown or the file action menu. Review the target before opening a file in its associated Windows application.

### Shell execution — what is and is not protected

- **No per-command approval in GUI / `-d`:** In the desktop window and `barehand -d`, model shell commands execute directly (tracked in a Windows Job Object so Stop/close kills the whole process tree). Only the **ACP** mode asks the editor user via `session/request_permission` before each shell command.
- **No elapsed-time limit on shell commands:** A hung command keeps running until you press Stop, close the window, or it exits on its own. Output entering the transcript is bounded; larger outputs are also written under `log/outputs\`.
- **Working directory and trust:** Model shell commands start in the session's working folder, but a PowerShell process can access anything your Windows user account can access (other drives, network shares, user files). Only open projects and loose folders you trust. Writable-roots path restrictions are intentionally not enforced.
- **`shell_environment_policy` (global `config.json` only):** You can filter which environment variables model shell commands inherit:

  ```json
  {
    "shell_environment_policy": {
      "inherit": "core",
      "ignore_default_excludes": false,
      "exclude": ["*_API_KEY", "AWS_*"],
      "include_only": [],
      "set": { "MY_FLAG": "1" }
    }
  }
  ```

  - `inherit`: `"all"` (default), `"core"` (Windows/system variables PowerShell needs, plus `BAREHAND_HOME`, `BAREHAND_SESSION`, `BAREHAND_SHELL`), or `"none"`.
  - Default secret-looking patterns `*KEY*`, `*SECRET*`, `*TOKEN*` are excluded **only** when `ignore_default_excludes` is `false` (default is `true`, i.e. keep them — note that `set` entries and `BAREHAND_*` overrides are applied afterwards).
  - Patterns match case-insensitively with `*`, `?` and `[...]`. `shell_environment_policy` is read at startup (restart required to pick up edits).
  - When set, model shell commands run in **separate filtered PowerShell processes** rather than the shared Workbench Terminal, and the Terminal keeps its unfiltered environment. This is an environment-variable filter, **not** filesystem or process isolation.

### Lifecycle hooks (global `config.json` only)

`hooks` in global `config.json` run arbitrary shell commands on lifecycle events. Project files can never configure hooks. Hooks are read at startup (restart to reload) and run through **`cmd.exe /C`**, not PowerShell:

```json
{
  "hooks": {
    "pre_bash": [{ "command": "exit /b 0", "timeout_s": 10 }],
    "post_bash": "echo done",
    "on_session_start": [],
    "post_turn": []
  }
}
```

| Event | Timing | Blocking? |
|---|---|---|
| `on_session_start` | When a conversation is first opened in a GUI run (background thread), or synchronously at the start of `-d`. | No (observational). |
| `pre_bash` (name kept from upstream; guards the PowerShell shell tool) | Before each shell-tool command. | **Yes:** non-zero exit or timeout blocks that command and returns stderr/stdout (up to 1000 chars) or the failure reason as the refusal reason. |
| `post_bash` | After each shell-tool command attempt (payload includes `exit_code`, `duration_s`). | No. |
| `post_turn` | After a turn finishes (payload includes `status`, `elapsed_s`). | No. |

Each hook receives a JSON line on stdin, for example `{"event":"pre_bash","session":"s_12","cwd":"C:\\work","command":"git status"}`.
`timeout_s` defaults to `15` and is limited to 1–120 seconds. Do not write credentials to hook output: an error or refusal can be shown to the user or model.

### Workbench Git, Terminal and WebView2

- **Git:** Uses system `git` on `PATH` with your normal Git configuration. Commit/pull/push actions prompt for confirmation in the Git panel; repository hooks and GPG/SSH signing are **not** disabled. Background pushes disable interactive credential prompts (`credential.interactive=false`) and use an explicit single refspec for the current branch.
- **Shared terminal:** Without `shell_environment_policy`, the desktop shell tool normally shares a ConPTY PowerShell session with the Shell tab. It starts on demand and can keep running while hidden. Keystrokes affect running commands. If the shared terminal cannot start, the tool can use a separate process instead.
- **WebView2 browser tabs:** Barehand uses a separate, persistent profile. Cookies and cache remain on disk. Only two pages stay live; other tabs reload when selected. Browser supports local files and system URI handlers, subject to WebView2 and Windows policy. Only user-initiated popups are accepted. Treat pages as web content, not trusted application controls.
- **Local Markdown previews:** The session HTML renderer handles UTF-8 Markdown (up to 2 MiB of source and 8 MiB of rendered HTML) on a worker. The sandboxed page escapes raw HTML, omits linked images and embeds math locally. Opening external links is a separate navigation.
- **Local Office previews:** Windows OPC and XmlLite read Open XML parts on a worker. Escaped text is served from memory at the original file URL. No cloud viewer, extracted files or macros are used. External package relationships and DTDs are not resolved. UNC files still require access to their file server. Encrypted, malformed or oversized documents may not preview.
